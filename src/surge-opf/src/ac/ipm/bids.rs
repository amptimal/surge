// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Condense parallel, affine demand columns in the joint Newton system.
//! A bid keeps its own cost, bounds, slacks and complementarity equations.
//! Only the linear solve uses a single displacement per group.
use super::kkt::AugmentedKkt;
use std::ops::Range;

const SKIP: usize = usize::MAX;

#[derive(Clone)]
pub(super) struct Group {
    columns: Range<usize>,
    regularize: bool,
    pivot: usize,
    diagonal: usize,
    effective_diagonal: f64,
    offset: f64,
}

impl Group {
    pub(super) fn savings(&self) -> usize {
        self.columns.len() - 1
    }
}

/// The horizon's demand columns occur only in affine rows. Include even
/// screened ramps in this comparison so that separating a row is safe.
/// Restrict to adjacent columns with finite bounds and diagonal curvature.
pub(super) fn groups(
    ranges: &[Range<usize>],
    lo: &[f64],
    hi: &[f64],
    jac: (&[i32], &[i32], &[f64]),
    hess: (&[i32], &[i32]),
) -> Vec<Group> {
    let Some(end) = ranges.last().map(|r| r.end) else {
        return Vec::new();
    };
    let mut eligible = vec![false; end];
    for range in ranges {
        for j in range.clone() {
            eligible[j] = lo[j] > -1e19 && hi[j] < 1e19 && lo[j] < hi[j];
        }
    }
    let mut curved = vec![false; end];
    for (&r, &c) in hess.0.iter().zip(hess.1) {
        let (i, j) = (r as usize, c as usize);
        if i == j {
            if i < end {
                curved[i] = true;
            }
        } else {
            if i < end {
                eligible[i] = false;
            }
            if j < end {
                eligible[j] = false;
            }
        }
    }
    // Store only triplet indices. A large horizon has hundreds of
    // thousands of blocks, so avoid a heap allocation for each one.
    let (rows, cols, values) = jac;
    let mut offsets = vec![0usize; end + 1];
    for &c in cols {
        let j = c as usize;
        if j < end && eligible[j] {
            offsets[j] += 1;
        }
    }
    for j in 1..=end {
        offsets[j] += offsets[j - 1];
    }
    let mut order = vec![0; offsets[end]];
    for (k, &c) in cols.iter().enumerate() {
        let j = c as usize;
        if j < end && eligible[j] {
            offsets[j] -= 1;
            order[offsets[j]] = k;
        }
    }
    let column = |j: usize| {
        order[offsets[j]..offsets[j + 1]]
            .iter()
            .map(|&k| (rows[k], values[k]))
    };
    let mut result = Vec::new();
    let mut shared_rows = false;
    for range in ranges {
        let mut j = range.start;
        while j < range.end {
            let first = j;
            j += 1;
            if offsets[first] == offsets[first + 1] {
                continue;
            }
            while j < range.end && curved[j] == curved[first] && column(j).eq(column(first)) {
                j += 1;
            }
            if j - first > 1 {
                shared_rows |= offsets[first + 1] - offsets[first] > 1;
                result.push(Group {
                    columns: first..j,
                    regularize: curved[first],
                    pivot: first,
                    diagonal: 0,
                    effective_diagonal: 0.,
                    offset: 0.,
                });
            }
        }
    }
    // A collection of pure leaves introduces no fill in sparse
    // elimination. Keep the original ordering on those horizons. Once
    // multiple rows share a bid group, pack both P and Q columns.
    if !shared_rows {
        return Vec::new();
    }
    result
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Factorization {
    Ready,
    Retry,
    Expand,
}

pub(super) struct JointKkt {
    inner: AugmentedKkt,
    groups: Vec<Group>,
    inverse: Vec<f64>,
    diagonal: Vec<f64>,
    // Triplet indices for the retained matrix and grouped Hessian diagonal.
    jac: Vec<usize>,
    hess: Vec<usize>,
    curvature: Vec<(usize, usize)>,
}

impl JointKkt {
    pub(super) fn new(
        n: usize,
        dim: usize,
        jac: &[(usize, usize, usize)],
        hess: &[usize],
        hr: &[i32],
        hc: &[i32],
        mut groups: Vec<Group>,
    ) -> Result<Self, String> {
        if groups.is_empty() {
            // Keep the ordinary seed, repair and non-market solves free
            // of additional triplet indices or variable maps.
            let entries: Vec<_> = jac
                .iter()
                .map(|&(_, i, j)| (n + i, j))
                .chain(hess.iter().map(|&k| (hr[k] as usize, hc[k] as usize)))
                .collect();
            return Ok(Self {
                inner: AugmentedKkt::new(n, dim, &entries)?,
                groups,
                inverse: Vec::new(),
                diagonal: Vec::new(),
                jac: Vec::new(),
                hess: Vec::new(),
                curvature: Vec::new(),
            });
        }
        let mut map = vec![0; n];
        for g in &groups {
            map[g.columns.start + 1..g.columns.end].fill(SKIP);
        }
        let mut full = Vec::with_capacity(n);
        for (j, slot) in map.iter_mut().enumerate() {
            if *slot != SKIP {
                *slot = full.len();
                full.push(j);
            }
        }
        let reduced = full.len();
        let mut entries = Vec::with_capacity(jac.len() + hess.len());
        let mut kept_j = Vec::new();
        for &(k, i, j) in jac {
            if map[j] != SKIP {
                entries.push((reduced + i, map[j]));
                kept_j.push(k);
            }
        }
        let mut curvature = Vec::new();
        for g in &groups {
            map[g.columns.start] = SKIP;
        }
        let mut kept_h = Vec::new();
        for &k in hess {
            let (i, j) = (hr[k] as usize, hc[k] as usize);
            if map[i] == SKIP {
                debug_assert_eq!(i, j);
                curvature.push((i, k));
            } else {
                entries.push((map[i], map[j]));
                kept_h.push(k);
            }
        }
        drop(map);
        let mut inner = AugmentedKkt::new(reduced, dim - n + reduced, &entries)?;
        let positions = inner.restore_indices(n, &full);
        for g in &mut groups {
            g.diagonal = positions[g.columns.start];
        }
        let len = groups.last().map_or(0, |g| g.columns.end);
        Ok(Self {
            inner,
            groups,
            inverse: vec![0.; len],
            diagonal: vec![0.; len],
            jac: kept_j,
            hess: kept_h,
            curvature,
        })
    }

    pub(super) fn into_groups(self) -> Vec<Group> {
        self.groups
    }

    pub(super) fn assemble(
        &mut self,
        diag: &[f64],
        jval: &[f64],
        hval: &[f64],
        jac: &[(usize, usize, usize)],
        hess: &[usize],
    ) {
        if self.groups.is_empty() {
            self.inner.assemble(
                diag,
                jac.iter()
                    .map(|&(k, _, _)| jval[k])
                    .chain(hess.iter().map(|&k| hval[k])),
            );
            return;
        }
        self.inner.assemble(
            diag,
            self.jac
                .iter()
                .map(|&k| jval[k])
                .chain(self.hess.iter().map(|&k| hval[k])),
        );
        for g in &self.groups {
            self.diagonal[g.columns.clone()].copy_from_slice(&diag[g.columns.clone()]);
        }
        for &(i, k) in &self.curvature {
            self.diagonal[i] += hval[k];
        }
    }

    // For identical columns a, D_i dx_i + a' dλ = b_i. Eliminate all
    // differences and solve for sum(dx_i) with D* = 1 / sum(1/D_i).
    // Recompute D* on every inertia retry using the original IPM shifts.
    pub(super) fn factorize(&mut self, reg: f64) -> Factorization {
        for g in &mut self.groups {
            let shift = if g.regularize { reg } else { reg.min(1e-9) };
            let mut sum = 0.;
            g.pivot = g.columns.start;
            for j in g.columns.clone() {
                let d = self.diagonal[j] + shift;
                if d <= 0. || !d.is_finite() {
                    return Factorization::Expand;
                }
                let inv = d.recip();
                self.inverse[j] = inv;
                if inv > self.inverse[g.pivot] {
                    g.pivot = j;
                }
                sum += inv;
            }
            if !sum.is_finite() || !sum.recip().is_finite() {
                return Factorization::Expand;
            }
            g.effective_diagonal = sum.recip();
        }
        if self.inner.factorize_with(
            reg,
            0.,
            self.groups
                .iter()
                .map(|g| (g.diagonal, g.effective_diagonal)),
        ) {
            Factorization::Ready
        } else {
            Factorization::Retry
        }
    }

    pub(super) fn solve(&mut self, rhs: &mut [f64]) {
        for g in &mut self.groups {
            // Center at the softest block to avoid cancellation when
            // one bid is interior and its neighbours are at bounds.
            let origin = rhs[g.pivot];
            let delta = g
                .columns
                .clone()
                .map(|j| (rhs[j] - origin) * self.inverse[j])
                .sum::<f64>()
                * g.effective_diagonal;
            for j in g.columns.clone() {
                rhs[j] = (rhs[j] - origin) - delta;
            }
            g.offset = rhs[g.columns.start];
            rhs[g.columns.start] = origin + delta;
        }
        self.inner.solve(rhs);
        for g in &self.groups {
            let total = rhs[g.columns.start];
            rhs[g.columns.start] = g.offset;
            let mut remaining = total;
            for j in g.columns.clone() {
                if j != g.pivot {
                    rhs[j] = (rhs[j] + g.effective_diagonal * total) * self.inverse[j];
                    remaining -= rhs[j];
                }
            }
            rhs[g.pivot] = remaining;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn individual_prices_and_capacity_survive_a_late_ramp() {
        use crate::nlp::{NlpOptions, NlpProblem};
        struct Demand;
        const TARGETS: [f64; 4] = [0., 1., 7., 10.];
        impl NlpProblem for Demand {
            fn n_vars(&self) -> usize {
                4
            }
            fn n_constraints(&self) -> usize {
                1
            }
            fn coupling_rows(&self) -> Range<usize> {
                0..1
            }
            fn var_bounds(&self) -> (Vec<f64>, Vec<f64>) {
                (vec![0.; 4], vec![2., 10., 10., 10.])
            }
            fn constraint_bounds(&self) -> (Vec<f64>, Vec<f64>) {
                (vec![-2.], vec![2.])
            }
            fn initial_point(&self) -> Vec<f64> {
                vec![1., 4., 2.5, 2.5]
            }
            fn eval_objective(&self, x: &[f64]) -> f64 {
                x.iter()
                    .zip(TARGETS)
                    .map(|(v, t)| 0.5 * (v - t).powi(2))
                    .sum()
            }
            fn eval_gradient(&self, x: &[f64], g: &mut [f64]) {
                for i in 0..4 {
                    g[i] = x[i] - TARGETS[i];
                }
            }
            fn eval_constraints(&self, x: &[f64], g: &mut [f64]) {
                g[0] = x[2] + x[3] - x[0] - x[1];
            }
            fn jacobian_structure(&self) -> (Vec<i32>, Vec<i32>) {
                (vec![0; 4], vec![0, 1, 2, 3])
            }
            fn eval_jacobian(&self, _: &[f64], a: &mut [f64]) {
                a.copy_from_slice(&[-1., -1., 1., 1.]);
            }
            fn has_hessian(&self) -> bool {
                true
            }
            fn hessian_structure(&self) -> (Vec<i32>, Vec<i32>) {
                (vec![0, 1, 2, 3], vec![0, 1, 2, 3])
            }
            fn eval_hessian(&self, _: &[f64], scale: f64, _: &[f64], h: &mut [f64]) {
                h.fill(scale);
            }
        }
        let opts = NlpOptions {
            tolerance: 1e-9,
            ..Default::default()
        };
        for ranges in [&[][..], &[0..2, 2..4][..]] {
            let sol = crate::ac::ipm::solve_refinement(&Demand, &opts, 0, ranges).unwrap();
            for (x, expected) in sol.x.iter().zip([2., 5., 3., 6.]) {
                assert!((x - expected).abs() < 1e-7);
            }
            assert!((sol.lambda[0] - 4.).abs() < 1e-7);
            assert!((sol.z_upper[0] - 2.).abs() < 1e-7);
        }
    }

    #[test]
    fn fixed_cross_curved_or_different_columns_stay_separate() {
        let lo = [0.; 10];
        let mut hi = [1.; 10];
        hi[2] = 0.;
        let r = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 2];
        let c = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 6, 0, 1];
        let a = [1., 1., 1., 1., 1., 1., 1., 1., 1., 1.5, -1., -1., -1.];
        assert!(
            groups(
                &[0..5, 5..10],
                &lo,
                &hi,
                (&r[..11], &c[..11], &a[..11]),
                (&[4], &[3])
            )
            .is_empty()
        );
        let pairs = groups(&[0..5, 5..10], &lo, &hi, (&r, &c, &a), (&[4], &[3]));
        assert_eq!(
            pairs.iter().map(|g| g.columns.clone()).collect::<Vec<_>>(),
            [0..2, 7..9]
        );
    }

    #[test]
    fn condensed_steps_match_full_solve_across_ramp_activation_and_regularization() {
        // Three demand blocks with unequal price RHS and curvature, a
        // second period with two linear blocks, and a non-demand column.
        let r = [0, 0, 0, 0, 1, 1, 2, 2, 2, 2, 2];
        let c = [0, 1, 2, 3, 4, 5, 1, 2, 3, 4, 5];
        let a = [-1., 1., 1., 1., 1., 1., -1., -1., -1., 1., 1.];
        let h = [0, 1, 2, 3];
        let hv = [0.4, 1., 0.02, 0.2];
        let diag = [3., 2., 0.03, 1e7, 1.5, 0.12, -1e-6, -1e-6, -0.1];
        let cols = groups(&[1..4, 4..6], &[0.; 6], &[1.; 6], (&r, &c, &a), (&h, &h));
        assert_eq!(cols.len(), 2);
        for count in [6, a.len()] {
            let jac = (0..count)
                .map(|k| (k, r[k] as usize, c[k] as usize))
                .collect::<Vec<_>>();
            let hess = [0, 1, 2, 3];
            let make = |g| JointKkt::new(6, 9, &jac, &hess, &h, &h, g).unwrap();
            let mut indefinite = make(cols.clone());
            indefinite.assemble(&diag, &a, &[0.4, 1., -1., 0.2], &jac, &hess);
            assert_eq!(indefinite.factorize(0.), Factorization::Expand);
            let mut full = make(Vec::new());
            let mut reduced = make(cols.clone());
            for system in [&mut full, &mut reduced] {
                system.assemble(&diag, &a, &hv, &jac, &hess);
            }
            for reg in [0., 1e-7, 0.6, 8.] {
                assert_eq!(full.factorize(reg), Factorization::Ready);
                assert_eq!(reduced.factorize(reg), Factorization::Ready);
                for b in [
                    [1., 4., 3., 2., -1., 20., 0.5, -0.5, 0.3],
                    [-5., -3., 2., 6., -1., -3., 1., 2., 0.],
                ] {
                    let mut x = b;
                    let mut y = b;
                    full.solve(&mut x);
                    reduced.solve(&mut y);
                    for (u, v) in x.into_iter().zip(y) {
                        assert!(
                            (u - v).abs() < 1e-8 * (1. + u.abs()),
                            "reg={reg} full={u} condensed={v}"
                        );
                    }
                }
            }
        }
    }
}
