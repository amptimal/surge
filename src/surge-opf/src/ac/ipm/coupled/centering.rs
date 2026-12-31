// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Optional multiple centrality correction for blocked economic steps.
//! The correction has zero primal and stationarity right-hand sides.
//! It changes only complementarity, using the factors already in memory.
use super::{Side, bids, limit};

#[derive(Default)]
pub(super) struct Monitor {
    blocked: bool,
}

impl Monitor {
    // A single small step is normal at a bid kink. Require repeated
    // blocking and allow a normal iteration between extra solves.
    pub(super) fn request(&mut self, eligible: bool, step: f64) -> bool {
        let short = eligible && step < 0.2;
        let retry = short && self.blocked;
        self.blocked = short && !retry;
        retry
    }
}

pub(super) struct Direction<'a> {
    pub n: usize,
    pub sides: &'a mut [Side],
    pub rhs: &'a mut [f64],
    pub dv: &'a mut [f64],
    pub jac: &'a [(usize, usize, usize)],
    pub jval: &'a [f64],
}

impl Direction<'_> {
    pub(super) fn improve(
        &mut self,
        step: (f64, f64),
        target: f64,
        kkt: &mut bids::JointKkt,
        trial: &mut [f64],
        diag: &mut [f64],
    ) -> Option<(f64, f64)> {
        let (ap, ad) = step;
        // Probe a slightly longer step and project the products into a
        // neighborhood of the current target. Limit negative corrections
        // for outliers so one row cannot dominate the entire solve.
        let a = (1.2 * ap + 0.05).min(1.);
        let b = (1.2 * ad + 0.05).min(1.);
        let central = |s: &Side| {
            let product = (s.s + a * s.ds) * (s.z + b * s.dz);
            let change = product.clamp(0.1 * target, 10. * target) - product;
            change.max(-10. * target) / s.s
        };
        trial.fill(0.);
        for s in self.sides.iter() {
            let i = s.index;
            trial[i] += s.sign * central(s) * if i < self.n { 1. } else { -diag[i] };
        }
        if trial.iter().any(|x| !x.is_finite()) {
            return None;
        }
        kkt.solve(trial);
        // The barrier diagonal is no longer needed after assembly.
        // Reuse it for [δx, J δx] instead of allocating horizon vectors.
        diag[..self.n].copy_from_slice(&trial[..self.n]);
        diag[self.n..].fill(0.);
        for &(k, i, j) in self.jac {
            diag[self.n + i] += self.jval[k] * trial[j];
        }
        for i in 0..self.dv.len() {
            if !(self.rhs[i] + trial[i]).is_finite() || !(self.dv[i] + diag[i]).is_finite() {
                return None;
            }
        }
        let increments = |s: &Side| {
            let ds = s.sign * diag[s.index];
            (ds, central(s) - s.z * ds / s.s)
        };
        let (mut primal, mut dual) = (1., 1.);
        for s in self.sides.iter() {
            let (ds, dz) = increments(s);
            if !(s.ds + ds).is_finite() || !(s.dz + dz).is_finite() {
                return None;
            }
            primal = limit(primal, s.s, s.ds + ds, 0.995);
            dual = limit(dual, s.z, s.dz + dz, 0.995);
        }
        // Preserve both original step lengths. Commit atomically only
        // when the more constrained step gains at least twenty percent.
        if primal < ap || dual < ad || primal.min(dual) <= 1.2 * ap.min(ad) {
            return None;
        }
        for s in self.sides.iter_mut() {
            let (ds, dz) = increments(s);
            s.ds += ds;
            s.dz += dz;
        }
        for i in 0..self.dv.len() {
            self.rhs[i] += trial[i];
            self.dv[i] += diag[i];
        }
        Some((primal, dual))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_repeated_stalls_trigger_corrections() {
        let mut m = Monitor::default();
        for (eligible, alpha, expected) in [
            (true, 0.05, false),
            (false, 0.04, false),
            (true, 0.02, false),
            (true, 0.7, false),
            (true, 0.1, false),
            (true, 0.12, true),
            (true, 0.1, false),
            (true, 0.15, true),
        ] {
            assert_eq!(m.request(eligible, alpha), expected);
        }
    }

    #[test]
    fn correction_reuses_the_factors_and_preserves_stationarity() {
        // [1 2; 2 -1] maps a correction in the constraint equation
        // to dx=0.4*c, d_lambda=-0.2*c. J dx and the two side signs
        // must agree with the recovered primal and dual directions.
        let jac = [(0, 0, 0)];
        let mut kkt = bids::JointKkt::new(1, 2, &jac, &[], &[], &[], vec![]).unwrap();
        let diag = [1., -1.];
        kkt.assemble(&diag, &[2.], &[], &jac, &[]);
        assert_eq!(kkt.factorize(0.), bids::Factorization::Ready);
        for sign in [-1., 1.] {
            let mut sides = [Side {
                index: 1,
                sign,
                bound: 0.,
                s: 1.,
                z: 1.,
                ds: -10.,
                dz: 3.,
            }];
            let mut rhs = [-5. * sign, -3. * sign];
            let mut dv = [rhs[0], 2. * rhs[0]];
            let before = rhs;
            let ap = limit(1., 1., -10., 0.995);
            let (p, d) = Direction {
                n: 1,
                sides: &mut sides,
                rhs: &mut rhs,
                dv: &mut dv,
                jac: &jac,
                jval: &[2.],
            }
            .improve((ap, 1.), 1., &mut kkt, &mut [0.; 2], &mut [1., -1.])
            .unwrap();
            assert!(p > 1.2 * ap && d == 1.);
            assert!((rhs[0] - before[0] + 2. * (rhs[1] - before[1])).abs() < 1e-12);
            assert!((sides[0].dz + sign * rhs[1]).abs() < 1e-12);
            assert!((sides[0].ds - sign * dv[1]).abs() < 1e-12);
            assert!(1. + p * sides[0].ds > 0. && 1. + d * sides[0].dz > 0.);
        }
    }

    #[test]
    fn insufficient_gain_leaves_both_directions_intact() {
        let mut kkt = bids::JointKkt::new(1, 1, &[], &[], &[], &[], vec![]).unwrap();
        kkt.assemble(&[1.], &[], &[], &[], &[]);
        assert_eq!(kkt.factorize(0.), bids::Factorization::Ready);
        let mut sides = [Side {
            index: 0,
            sign: 1.,
            bound: 0.,
            s: 1.,
            z: 1.,
            ds: -10.,
            dz: 0.,
        }];
        let mut rhs = [-10.];
        let mut dv = rhs;
        let step = Direction {
            n: 1,
            sides: &mut sides,
            rhs: &mut rhs,
            dv: &mut dv,
            jac: &[],
            jval: &[],
        }
        .improve((0.0995, 1.), 1., &mut kkt, &mut [0.], &mut [1.]);
        assert!(step.is_none());
        assert_eq!(rhs, [-10.]);
        assert_eq!(dv, rhs);
        assert_eq!((sides[0].ds, sides[0].dz), (-10., 0.));
    }
}
