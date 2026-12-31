// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Short primal-dual active-set crossover for a nearly complementary
//! dispatch. Variables at predicted bounds leave the Newton system.
//! Every iteration reconsiders their signs and every original row.
use super::kkt::AugmentedKkt;
use crate::nlp::{NlpProblem, NlpSolution};

const OMITTED: usize = usize::MAX;

fn target(value: f64, multiplier: f64, lo: f64, hi: f64) -> Option<f64> {
    // Signed multiplier is negative at a lower bound. An incorrect
    // sign releases a bound even when the variable is exactly on it.
    if lo == hi || (lo > -1e19 && value + multiplier < lo) {
        Some(lo)
    } else if hi < 1e19 && value + multiplier > hi {
        Some(hi)
    } else {
        None
    }
}

pub(super) struct Start<'a> {
    pub x: &'a [f64],
    pub lambda: &'a [f64],
    pub scale: f64,
    pub iterations: u32,
    pub budget: u32,
    pub tolerance: f64,
    pub trace: bool,
}

pub(super) fn solve(
    p: &dyn NlpProblem,
    start: Start<'_>,
    expired: impl Fn() -> bool,
) -> Result<NlpSolution, String> {
    let (n, m) = (p.n_vars(), p.n_constraints());
    let mut x = start.x.to_vec();
    let mut lambda = start.lambda.to_vec();
    let scale = start.scale;
    let tol = start.tolerance;
    let (mut lo, mut hi) = p.var_bounds();
    let (gl, gu) = p.constraint_bounds();
    lo.extend(gl);
    hi.extend(gu);
    let (jr, jc) = p.jacobian_structure();
    let (hr, hc) = p.hessian_structure();
    let mut jac = vec![0.; jr.len()];
    let mut hess = vec![0.; hr.len()];
    let mut g = vec![0.; m];
    let mut grad = vec![0.; n];
    let mut reduced = vec![0.; n];
    let mut last = f64::INFINITY;
    let mut stalled = false;
    for step in 0..=start.budget {
        if expired() {
            return Err("polish deadline".into());
        }
        p.eval_constraints(&x, &mut g);
        grad.fill(0.);
        p.eval_gradient(&x, &mut grad);
        p.eval_jacobian(&x, &mut jac);
        for (r, d) in reduced.iter_mut().zip(&grad) {
            *r = scale * d;
        }
        for (k, &a) in jac.iter().enumerate() {
            reduced[jc[k] as usize] += lambda[jr[k] as usize] * a;
        }
        let mut map = vec![OMITTED; n + m];
        let mut dx = vec![0.; n];
        let mut rhs = Vec::with_capacity(n + m);
        let mut pr = 0_f64;
        let mut du = 0_f64;
        let mut comp = 0_f64;
        let mut nf = 0;
        for i in 0..n + m {
            if i == n {
                nf = rhs.len();
            }
            let (value, z) = if i < n {
                (x[i], -reduced[i])
            } else {
                (g[i - n], lambda[i - n])
            };
            if !value.is_finite() || !z.is_finite() {
                return Err("nonfinite crossover".into());
            }
            pr = pr.max(lo[i] - value).max(value - hi[i]);
            let bound = target(value, z, lo[i], hi[i]);
            if let Some(b) = bound {
                let delta = b - value;
                pr = pr.max(delta.abs());
                if lo[i] != hi[i] {
                    du = du.max(if b == lo[i] { z } else { -z });
                    comp = comp.max((z * delta).abs());
                }
                if i < n {
                    dx[i] = delta;
                } else {
                    map[i] = rhs.len();
                    rhs.push(delta);
                }
            } else {
                du = du.max(z.abs());
                if i < n {
                    map[i] = rhs.len();
                    rhs.push(-scale * grad[i]);
                }
            }
        }
        if m == 0 {
            nf = rhs.len();
        }
        if start.trace {
            eprintln!(
                "Surge-IPM active set step={step} free={nf}/{n} rows={}/{} pr={pr:.2e} du={du:.2e} comp={comp:.2e}",
                rhs.len() - nf,
                m
            );
        }
        let merit = pr.max(du).max(comp);
        if merit <= tol {
            // Certify the exact multipliers we return. Dropping even a
            // small inactive price can matter for a large Jacobian entry.
            for (j, l) in lambda.iter_mut().enumerate() {
                let i = n + j;
                if map[i] == OMITTED
                    || (lo[i] != hi[i]
                        && ((*l < 0. && (g[j] - lo[i]).abs() > tol)
                            || (*l > 0. && (g[j] - hi[i]).abs() > tol)))
                {
                    *l = 0.;
                }
            }
            for (r, d) in reduced.iter_mut().zip(&grad) {
                *r = scale * d;
            }
            for (k, &a) in jac.iter().enumerate() {
                reduced[jc[k] as usize] += lambda[jr[k] as usize] * a;
            }
            let mut zl = vec![0.; n];
            let mut zu = vec![0.; n];
            du = 0.;
            for i in 0..n {
                let r = reduced[i];
                if !r.is_finite() {
                    return Err("nonfinite stationarity".into());
                }
                if r > 0. && (x[i] - lo[i]).abs() <= tol {
                    zl[i] = r / scale;
                    comp = comp.max((r * (x[i] - lo[i])).abs());
                } else if r < 0. && (x[i] - hi[i]).abs() <= tol {
                    zu[i] = -r / scale;
                    comp = comp.max((r * (x[i] - hi[i])).abs());
                } else {
                    du = du.max(r.abs());
                }
            }
            if du.max(comp) > tol {
                return Err("polished multipliers fail KKT check".into());
            }
            for l in &mut lambda {
                *l /= scale;
            }
            let objective = p.eval_objective(&x);
            if !objective.is_finite() || expired() {
                return Err("invalid or late polished objective".into());
            }
            return Ok(NlpSolution {
                x,
                lambda,
                z_lower: zl,
                z_upper: zu,
                objective,
                iterations: Some(start.iterations + step),
                converged: true,
                trace: Some(surge_solution::NlpTrace {
                    n_vars: n as u32,
                    n_constraints: m as u32,
                    jac_nnz: jac.len() as u32,
                    hess_nnz: hess.len() as u32,
                    status_code: Some(0),
                    status_label: Some("Surge-IPM active set converged".into()),
                    iterations: start.iterations + step,
                    objective,
                    final_primal_inf: Some(pr),
                    final_dual_inf: Some(du),
                    final_mu: None,
                    converged: true,
                }),
            });
        }
        // A pivot can expose a previously slack ramp. Give the
        // updated working set one Newton step to resolve it.
        if step == start.budget || (stalled && merit >= last) {
            break;
        }
        stalled = merit >= last;
        last = merit;
        if nf == 0 {
            for (xi, delta) in x.iter_mut().zip(dx) {
                *xi += delta;
            }
            lambda.fill(0.);
            continue;
        }
        hess.fill(0.);
        p.eval_hessian(&x, scale, &lambda, &mut hess);
        let mut entries = Vec::new();
        let mut values = Vec::new();
        // Substitute bound displacements into both the active constraints
        // and the free stationarity equations, including cross derivatives.
        for (k, &a) in jac.iter().enumerate() {
            let i = map[n + jr[k] as usize];
            if i == OMITTED {
                continue;
            }
            let j = jc[k] as usize;
            if map[j] == OMITTED {
                rhs[i] -= a * dx[j];
            } else {
                entries.push((i, map[j]));
                values.push(a);
            }
        }
        for (k, &a) in hess.iter().enumerate() {
            let (i, j) = (hr[k] as usize, hc[k] as usize);
            match (map[i], map[j]) {
                (OMITTED, OMITTED) => (),
                (OMITTED, c) => rhs[c] -= a * dx[i],
                (r, OMITTED) => rhs[r] -= a * dx[j],
                (r, c) => {
                    entries.push((r, c));
                    values.push(a);
                }
            }
        }
        if expired() {
            return Err("polish deadline".into());
        }
        let mut kkt = AugmentedKkt::new(nf, rhs.len(), &entries)?;
        drop(entries);
        // Small proximal terms stabilize redundant reserve rows. The
        // convergence test always uses the original, unshifted system.
        let shift = tol.min(1e-6);
        let mut diag = vec![shift; rhs.len()];
        diag[nf..].fill(-shift);
        for (i, &l) in lambda.iter().enumerate() {
            let r = map[n + i];
            if r != OMITTED {
                rhs[r] -= shift * l;
            }
        }
        kkt.assemble(&diag, values.into_iter());
        let mut reg = 0.;
        loop {
            if expired() {
                return Err("polish deadline".into());
            }
            if kkt.factorize(reg, 0.) {
                break;
            }
            reg = if reg == 0. { 1e-5 } else { reg * 10. };
            if reg > 10. {
                return Err("polish inertia".into());
            }
        }
        kkt.solve(&mut rhs);
        if rhs.iter().any(|x| !x.is_finite()) {
            break;
        }
        for i in 0..n {
            let delta = if map[i] == OMITTED {
                dx[i]
            } else {
                rhs[map[i]]
            };
            x[i] = (x[i] + delta).clamp(lo[i], hi[i]);
        }
        for (i, l) in lambda.iter_mut().enumerate() {
            let r = map[n + i];
            *l = if r == OMITTED { 0. } else { rhs[r] };
        }
    }
    Err("active set did not converge".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_price_releases_a_bound_and_fixed_variables_stay_fixed() {
        assert_eq!(target(0., -0.1, 0., 1.), Some(0.));
        assert_eq!(target(0., 0.1, 0., 1.), None);
        assert_eq!(target(1., -0.1, 0., 1.), None);
        assert_eq!(target(1., 0.1, 0., 1.), Some(1.));
        assert_eq!(target(1., -1., 1., 1.), Some(1.));
    }
}
