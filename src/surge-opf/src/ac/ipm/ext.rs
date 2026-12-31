// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Extended AC-OPF controls and bordered-Schur coupling constraints for `Surge-IPM`.
//!
//! Provides full feature parity with `AcOpfProblem`:
//! - **Category A (zero extra KKT fill-in, locally eliminated):**
//!   - Continuous transformer tap changers (`optimize_taps`)
//!   - Continuous phase-shifting transformers (`optimize_phase_shifters`)
//!   - Series TCSC reactance compensation (`optimize_tcsc`)
//!   - Shunt SVC/STATCOM susceptance (`optimize_svc`)
//!   - Soft voltage-magnitude slacks (`voltage_magnitude_slack_penalty_per_pu`)
//!   - Soft angle-difference slacks (`angle_difference_slack_penalty_per_rad`)
//!   - Point-to-point variable-P HVDC links (`hvdc_p2p`, via extra bus edge)
//! - **Category B (exact bordered Schur complement `S = B - U^T K_4N^{-1} U`):**
//!   - Flowgate & interface (nomogram) constraints (`enforce_flowgates`)
//!   - Benders decomposition cuts (`context.benders_cuts`)
//!   - Zonal reactive reserves (`ReserveKind::Reactive` + `4×4` device elimination)
//!   - Explicit multi-terminal DC-grid HVDC (`HvdcNlpData`)
//!
//! When none of these features are active on a problem, all vectors are empty
//! and `m_border == 0`, incurring zero runtime overhead on pure AC-OPF.

use std::ops::Range;

use super::kkt::{BorderSystem, CondensedKkt, DOF_LP, DOF_LQ, DOF_VA, DOF_VM};
use super::model::SwitchedShuntData;
use crate::ac::hvdc::{HvdcAcControlMode, HvdcDcControlMode, HvdcNlpData};

/// Which per-device reactive reserve variable (if any) couples into a `DevicePqIneq` row.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Default)]
pub(crate) enum QResRole {
    #[default]
    None,
    /// `+1.0 * q^qru` enters the `<= 0` inequality.
    Up,
    /// `+1.0 * q^qrd` enters the `<= 0` inequality.
    Down,
}

// =========================================================================
// Generic Box Variable & Scalar Inequality Helpers
// =========================================================================

/// Push an initial variable strictly inside `[lo, hi]` (handles `hi = +∞`).
#[inline]
pub(crate) fn push_interior_ext(val: f64, lo: f64, hi: f64) -> f64 {
    if !hi.is_finite() {
        return val.max(lo + 0.05);
    }
    let span = hi - lo;
    if span <= 1e-12 {
        return 0.5 * (lo + hi);
    }
    let margin = (0.01 * span).min(0.05).max(1e-4 * span.min(1.0));
    val.clamp(lo + margin, hi - margin)
}

#[inline]
fn max_step_pos_ext(cur: f64, delta: f64, tau: f64) -> f64 {
    if delta < 0.0 {
        let step = -tau * cur / delta;
        if step < 1.0 { step.max(0.0) } else { 1.0 }
    } else {
        1.0
    }
}

/// Primal-dual state for a homogeneous vector of box-bounded variables `lo[i] <= x[i] <= hi[i]`.
/// Supports fixed variables (`fixed[i] == true`) and one-sided upper-unbounded variables (`hi[i] == +∞`).
#[derive(Clone, Default)]
pub(crate) struct BoxVec {
    pub(crate) x: Vec<f64>,
    pub(crate) zl: Vec<f64>,
    pub(crate) zu: Vec<f64>,
    pub(crate) lo: Vec<f64>,
    pub(crate) hi: Vec<f64>,
    pub(crate) fixed: Vec<bool>,
    pub(crate) sigma: Vec<f64>,
    pub(crate) grad: Vec<f64>,
}

/// Newton step for a [`BoxVec`].
#[derive(Clone, Default)]
pub(crate) struct BoxStep {
    pub(crate) dx: Vec<f64>,
    pub(crate) dzl: Vec<f64>,
    pub(crate) dzu: Vec<f64>,
}

impl BoxStep {
    pub(crate) fn zeros(n: usize) -> Self {
        Self {
            dx: vec![0.0; n],
            dzl: vec![0.0; n],
            dzu: vec![0.0; n],
        }
    }
}

impl BoxVec {
    pub(crate) fn new_initialized(
        lo: Vec<f64>,
        hi: Vec<f64>,
        init: &[f64],
        fixed: Vec<bool>,
        init_zl: f64,
        init_zu: f64,
    ) -> Self {
        let n = lo.len();
        let mut x = vec![0.0; n];
        let mut zl = vec![0.0; n];
        let mut zu = vec![0.0; n];
        for i in 0..n {
            if fixed[i] {
                x[i] = lo[i];
            } else {
                x[i] = push_interior_ext(init[i], lo[i], hi[i]);
                zl[i] = init_zl;
                zu[i] = if hi[i].is_finite() { init_zu } else { 0.0 };
            }
        }
        Self {
            x,
            zl,
            zu,
            lo,
            hi,
            fixed,
            sigma: vec![0.0; n],
            grad: vec![0.0; n],
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.x.len()
    }

    pub(crate) fn n_compl(&self) -> usize {
        let mut c = 0usize;
        for i in 0..self.x.len() {
            if !self.fixed[i] {
                c += if self.hi[i].is_finite() { 2 } else { 1 };
            }
        }
        c
    }

    pub(crate) fn accum_sigma(&mut self, compl_sum: &mut f64, max_compl: &mut f64) {
        for i in 0..self.x.len() {
            if self.fixed[i] {
                self.sigma[i] = 0.0;
                continue;
            }
            let dl = (self.x[i] - self.lo[i]).max(1e-16);
            let cl = dl * self.zl[i];
            *compl_sum += cl;
            *max_compl = max_compl.max(cl);
            let mut s = self.zl[i] / dl;
            if self.hi[i].is_finite() {
                let du = (self.hi[i] - self.x[i]).max(1e-16);
                let cu = du * self.zu[i];
                *compl_sum += cu;
                *max_compl = max_compl.max(cu);
                s += self.zu[i] / du;
            }
            self.sigma[i] = s;
        }
    }

    pub(crate) fn accum_mult_sum(&self, mult_sum: &mut f64, mult_cnt: &mut usize) {
        for i in 0..self.x.len() {
            if self.fixed[i] {
                continue;
            }
            *mult_sum += self.zl[i];
            *mult_cnt += 1;
            if self.hi[i].is_finite() {
                *mult_sum += self.zu[i];
                *mult_cnt += 1;
            }
        }
    }

    pub(crate) fn accum_dual_inf(&self, inf_du: &mut f64) {
        for i in 0..self.x.len() {
            if !self.fixed[i] {
                let r = self.grad[i] - self.zl[i] + self.zu[i];
                *inf_du = inf_du.max(r.abs());
            }
        }
    }

    /// Compute effective condensed RHS `r_eff` for index `i` (sign: `M dx + ... = r_eff`).
    #[inline]
    pub(crate) fn rhs_at(&self, i: usize, mu_target: f64, aff: Option<&BoxStep>) -> f64 {
        if self.fixed[i] {
            return 0.0;
        }
        let dl = (self.x[i] - self.lo[i]).max(1e-16);
        let mut r = -self.grad[i] + mu_target / dl;
        if let Some(a) = aff {
            r -= (a.dx[i] * a.dzl[i]) / dl;
        }
        if self.hi[i].is_finite() {
            let du = (self.hi[i] - self.x[i]).max(1e-16);
            r -= mu_target / du;
            if let Some(a) = aff {
                r -= (a.dx[i] * a.dzu[i]) / du;
            }
        }
        r
    }

    /// Recover `(dzl[i], dzu[i])` once `step.dx[i]` is known.
    #[inline]
    pub(crate) fn recover_bound_duals_at(
        &self,
        i: usize,
        mu_target: f64,
        aff: Option<&BoxStep>,
        step: &mut BoxStep,
    ) {
        if self.fixed[i] {
            step.dx[i] = 0.0;
            step.dzl[i] = 0.0;
            step.dzu[i] = 0.0;
            return;
        }
        let dl = (self.x[i] - self.lo[i]).max(1e-16);
        let corr_l = aff.map_or(0.0, |a| a.dx[i] * a.dzl[i]);
        step.dzl[i] = (mu_target - dl * self.zl[i] - self.zl[i] * step.dx[i] - corr_l) / dl;
        if self.hi[i].is_finite() {
            let du = (self.hi[i] - self.x[i]).max(1e-16);
            let corr_u = aff.map_or(0.0, |a| a.dx[i] * a.dzu[i]);
            step.dzu[i] = (mu_target - du * self.zu[i] + self.zu[i] * step.dx[i] + corr_u) / du;
        } else {
            step.dzu[i] = 0.0;
        }
    }

    pub(crate) fn max_step(&self, step: &BoxStep, tau: f64, alpha_p: &mut f64, alpha_d: &mut f64) {
        for i in 0..self.x.len() {
            if self.fixed[i] {
                continue;
            }
            let dl = (self.x[i] - self.lo[i]).max(1e-16);
            *alpha_p = alpha_p.min(max_step_pos_ext(dl, step.dx[i], tau));
            *alpha_d = alpha_d.min(max_step_pos_ext(self.zl[i], step.dzl[i], tau));
            if self.hi[i].is_finite() {
                let du = (self.hi[i] - self.x[i]).max(1e-16);
                *alpha_p = alpha_p.min(max_step_pos_ext(du, -step.dx[i], tau));
                *alpha_d = alpha_d.min(max_step_pos_ext(self.zu[i], step.dzu[i], tau));
            }
        }
    }

    pub(crate) fn barrier_phi(&self, mu_f: f64) -> f64 {
        let mut phi = 0.0;
        for i in 0..self.x.len() {
            if self.fixed[i] {
                continue;
            }
            phi -= mu_f * (self.x[i] - self.lo[i]).max(1e-16).ln();
            if self.hi[i].is_finite() {
                phi -= mu_f * (self.hi[i] - self.x[i]).max(1e-16).ln();
            }
        }
        phi
    }

    pub(crate) fn barrier_phi_trial(&self, step: &BoxStep, alpha: f64, mu_f: f64) -> f64 {
        let mut phi = 0.0;
        for i in 0..self.x.len() {
            if self.fixed[i] {
                continue;
            }
            let xt = self.x[i] + alpha * step.dx[i];
            phi -= mu_f * (xt - self.lo[i]).max(1e-16).ln();
            if self.hi[i].is_finite() {
                phi -= mu_f * (self.hi[i] - xt).max(1e-16).ln();
            }
        }
        phi
    }

    pub(crate) fn apply_step(&mut self, step: &BoxStep, alpha_p: f64, alpha_d: f64) {
        for i in 0..self.x.len() {
            if self.fixed[i] {
                continue;
            }
            self.x[i] += alpha_p * step.dx[i];
            self.zl[i] = (self.zl[i] + alpha_d * step.dzl[i]).max(1e-16);
            if self.hi[i].is_finite() {
                self.zu[i] = (self.zu[i] + alpha_d * step.dzu[i]).max(1e-16);
            }
        }
    }

    pub(crate) fn safeguard(&mut self, mu_guard: f64) {
        const KAPPA: f64 = 1e8;
        for i in 0..self.x.len() {
            if self.fixed[i] {
                continue;
            }
            let dl = (self.x[i] - self.lo[i]).max(1e-16);
            self.zl[i] = self.zl[i].clamp(mu_guard / (KAPPA * dl), KAPPA * mu_guard / dl);
            if self.hi[i].is_finite() {
                let du = (self.hi[i] - self.x[i]).max(1e-16);
                self.zu[i] = self.zu[i].clamp(mu_guard / (KAPPA * du), KAPPA * mu_guard / du);
            }
        }
    }
}

/// Primal-dual state for scalar inequalities `c[i] + s[i] = 0`, `s[i] >= 0`, `nu[i] >= 0`.
#[derive(Clone, Default)]
pub(crate) struct IneqVec {
    pub(crate) c: Vec<f64>,
    pub(crate) s: Vec<f64>,
    pub(crate) nu: Vec<f64>,
}

/// Newton step for an [`IneqVec`].
#[derive(Clone, Default)]
pub(crate) struct IneqStep {
    pub(crate) ds: Vec<f64>,
    pub(crate) dnu: Vec<f64>,
}

impl IneqStep {
    pub(crate) fn zeros(n: usize) -> Self {
        Self {
            ds: vec![0.0; n],
            dnu: vec![0.0; n],
        }
    }
}

impl IneqVec {
    pub(crate) fn init_from_c(c: Vec<f64>) -> Self {
        let s: Vec<f64> = c.iter().map(|&v| (-v).max(1.0)).collect();
        let nu: Vec<f64> = s.iter().map(|&sv| (1.0 / sv).clamp(1e-2, 1.0)).collect();
        Self { c, s, nu }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.c.len()
    }

    pub(crate) fn accum_compl_and_primal(
        &self,
        compl_sum: &mut f64,
        max_compl: &mut f64,
        mult_sum: &mut f64,
        mult_cnt: &mut usize,
        inf_pr: &mut f64,
    ) {
        for i in 0..self.c.len() {
            let cs = self.s[i] * self.nu[i];
            *compl_sum += cs;
            *max_compl = max_compl.max(cs);
            *mult_sum += self.nu[i];
            *mult_cnt += 1;
            *inf_pr = inf_pr.max((self.c[i] + self.s[i]).abs());
        }
    }

    pub(crate) fn max_step(&self, step: &IneqStep, tau: f64, alpha_p: &mut f64, alpha_d: &mut f64) {
        for i in 0..self.c.len() {
            *alpha_p = alpha_p.min(max_step_pos_ext(self.s[i], step.ds[i], tau));
            *alpha_d = alpha_d.min(max_step_pos_ext(self.nu[i], step.dnu[i], tau));
        }
    }

    pub(crate) fn barrier_phi(&self, mu_f: f64) -> f64 {
        let mut phi = 0.0;
        for &sv in &self.s {
            phi -= mu_f * sv.max(1e-16).ln();
        }
        phi
    }

    pub(crate) fn barrier_phi_trial(&self, step: &IneqStep, alpha: f64, mu_f: f64) -> f64 {
        let mut phi = 0.0;
        for i in 0..self.s.len() {
            phi -= mu_f * (self.s[i] + alpha * step.ds[i]).max(1e-16).ln();
        }
        phi
    }

    pub(crate) fn apply_step(&mut self, step: &IneqStep, alpha_p: f64, alpha_d: f64) {
        for i in 0..self.c.len() {
            self.s[i] = (self.s[i] + alpha_p * step.ds[i]).max(1e-16);
            self.nu[i] = (self.nu[i] + alpha_d * step.dnu[i]).max(1e-16);
        }
    }

    pub(crate) fn safeguard(&mut self, mu_guard: f64) {
        const KAPPA: f64 = 1e8;
        for i in 0..self.c.len() {
            let sv = self.s[i].max(1e-16);
            self.nu[i] = self.nu[i].clamp(mu_guard / (KAPPA * sv), KAPPA * mu_guard / sv);
        }
    }
}

// =========================================================================
// Exact Masked 4×4 SPD Inversion (for Reactive-Reserve Coupled Devices)
// =========================================================================

/// Exact, unconditionally well-conditioned local saddle-point elimination for a
/// single device `[p, q, qru, qrd]` coupled to `k` local P-Q / headroom inequalities:
///
/// ```text
/// [  diag(d_4)        A^T        ] [ dv_4 ] = [ r_4  ]
/// [ diag(nu)*A     -diag(s)      ] [ dnu  ]   [ r_iq ]
/// ```
///
/// where `r_iq[r] = nu[r] * (s[r] - rc[r]) - (gamma - cc[r])`.
/// Never forms `w = nu / s` and never divides by `s` or `nu`, avoiding the
/// `O(w / sigma) ~ 1e+17` catastrophic cancellation of normal equations when
/// a headroom inequality binds at strictly interior `(p, q, qru, qrd)`.
#[derive(Clone, Default)]
pub(crate) struct DeviceSaddleElim {
    pub(crate) n_act: usize,
    pub(crate) act_idx: [usize; 4],
    pub(crate) k: usize,
    /// Row-major `(n_act + k) × (n_act + k)` partial-pivoting LU factors.
    pub(crate) lu: Vec<f64>,
    pub(crate) piv: Vec<usize>,
    /// Exact symmetric top-left `4×4` Schur inverse `inv4`.
    pub(crate) inv4: [[f64; 4]; 4],
}

impl DeviceSaddleElim {
    /// Factor the `(n_act + k) × (n_act + k)` local saddle-point system and extract
    /// the exact `4×4` Schur inverse `inv4`.
    pub(crate) fn build(
        diag4: [f64; 4],
        active: [bool; 4],
        rows: &[([f64; 4], f64, f64)], // (a_row, s_r, nu_r)
    ) -> Self {
        let mut act_idx = [0usize; 4];
        let mut n_act = 0usize;
        for (i, &is_active) in active.iter().enumerate() {
            if is_active {
                act_idx[n_act] = i;
                n_act += 1;
            }
        }
        let k = rows.len();
        let n = n_act + k;
        if n == 0 {
            return Self::default();
        }

        let mut lu = vec![0.0_f64; n * n];
        for a in 0..n_act {
            lu[a * n + a] = diag4[act_idx[a]];
        }
        for (r, &(a_row, sr, nur)) in rows.iter().enumerate() {
            let rr = n_act + r;
            lu[rr * n + rr] = -sr;
            for a in 0..n_act {
                let coeff = a_row[act_idx[a]];
                lu[a * n + rr] = coeff;
                lu[rr * n + a] = nur * coeff;
            }
        }

        // Partial-pivoting LU factorization
        let mut piv: Vec<usize> = (0..n).collect();
        for col in 0..n {
            let mut max_r = col;
            let mut max_v = lu[col * n + col].abs();
            for r in (col + 1)..n {
                let v = lu[r * n + col].abs();
                if v > max_v {
                    max_v = v;
                    max_r = r;
                }
            }
            if max_r != col {
                piv.swap(col, max_r);
                for c in 0..n {
                    lu.swap(col * n + c, max_r * n + c);
                }
            }
            let diag = lu[col * n + col];
            if diag.abs() > 1e-30 {
                let inv_d = 1.0 / diag;
                for r in (col + 1)..n {
                    let mult = lu[r * n + col] * inv_d;
                    lu[r * n + col] = mult;
                    for c in (col + 1)..n {
                        lu[r * n + c] -= mult * lu[col * n + c];
                    }
                }
            }
        }

        let mut elim = Self {
            n_act,
            act_idx,
            k,
            lu,
            piv,
            inv4: [[0.0; 4]; 4],
        };

        // Extract top-left 4×4 Schur inverse via n_act unit-vector solves
        let mut rhs = vec![0.0_f64; n];
        for c in 0..n_act {
            rhs.fill(0.0);
            rhs[c] = 1.0;
            elim.lu_solve_in_place(&mut rhs);
            let cj = act_idx[c];
            for r in 0..n_act {
                elim.inv4[act_idx[r]][cj] = rhs[r];
            }
        }
        // Symmetrize for exact floating-point symmetry
        for i in 0..4 {
            for j in (i + 1)..4 {
                let avg = 0.5 * (elim.inv4[i][j] + elim.inv4[j][i]);
                elim.inv4[i][j] = avg;
                elim.inv4[j][i] = avg;
            }
        }
        elim
    }

    fn lu_solve_in_place(&self, b: &mut [f64]) {
        let n = self.n_act + self.k;
        if n == 0 {
            return;
        }
        let mut x = vec![0.0_f64; n];
        for i in 0..n {
            x[i] = b[self.piv[i]];
        }
        for i in 0..n {
            let mut sum = x[i];
            for (j, &x_j) in x.iter().enumerate().take(i) {
                sum -= self.lu[i * n + j] * x_j;
            }
            x[i] = sum;
        }
        for i in (0..n).rev() {
            let mut sum = x[i];
            for (j, &x_j) in x.iter().enumerate().skip(i + 1) {
                sum -= self.lu[i * n + j] * x_j;
            }
            let d = self.lu[i * n + i];
            x[i] = if d.abs() > 1e-30 { sum / d } else { 0.0 };
        }
        b.copy_from_slice(&x);
    }

    /// Solve the local saddle-point system for `(dv_4, dnu_k)` given `(r4, r_ineq)`.
    pub(crate) fn solve(&self, r4: [f64; 4], r_ineq: &[f64], dnu_out: &mut [f64]) -> [f64; 4] {
        let n = self.n_act + self.k;
        let mut out = [0.0_f64; 4];
        if n == 0 {
            return out;
        }
        let mut rhs = vec![0.0_f64; n];
        for a in 0..self.n_act {
            rhs[a] = r4[self.act_idx[a]];
        }
        for r in 0..self.k {
            rhs[self.n_act + r] = r_ineq[r];
        }
        self.lu_solve_in_place(&mut rhs);
        for a in 0..self.n_act {
            out[self.act_idx[a]] = rhs[a];
        }
        for r in 0..self.k {
            dnu_out[r] = rhs[self.n_act + r];
        }
        out
    }
}

// =========================================================================
// Unified Branch Control (Tap, Phase Shifter, TCSC)
// =========================================================================

/// Type-specific parameters for a single-scalar branch control.
#[derive(Clone, Debug)]
pub(crate) enum BranchControlKind {
    Tap {
        gs: f64,
        bs: f64,
        b_half: f64,
        cos_s: f64,
        sin_s: f64,
        tau0: f64,
    },
    Phase {
        gs: f64,
        bs: f64,
        tap: f64,
        g_ft0: f64,
        b_ft0: f64,
        g_tf0: f64,
        b_tf0: f64,
    },
    Tcsc {
        r: f64,
        x_orig: f64,
        g_s0: f64,
        b_s0: f64,
        tap: f64,
        cos_s: f64,
        sin_s: f64,
    },
}

/// Pre-indexed continuous branch control (tap, phase shifter, or TCSC).
#[derive(Clone, Debug)]
pub(crate) struct BranchControl {
    pub(crate) from: usize,
    pub(crate) to: usize,
    pub(crate) edge_id: Option<usize>,
    pub(crate) from_is_hi: bool,
    pub(crate) u_min: f64,
    pub(crate) u_max: f64,
    pub(crate) u_init: f64,
    pub(crate) u_fixed: bool,
    pub(crate) kind: BranchControlKind,
}

impl BranchControl {
    /// Evaluate delta pi-circuit admittances `(d_adm, d1_adm, d2_adm)` where each array is
    /// `[dg_ff, db_ff, dg_ft, db_ft, dg_tt, db_tt, dg_tf, db_tf]` and `d1, d2` are first
    /// and second derivatives w.r.t. the scalar control `u`.
    #[inline]
    pub(crate) fn eval_adm_derivs(&self, u: f64) -> ([f64; 8], [f64; 8], [f64; 8]) {
        match &self.kind {
            BranchControlKind::Tap {
                gs,
                bs,
                b_half,
                cos_s,
                sin_s,
                tau0,
                ..
            } => {
                let c_gff = *gs;
                let c_bff = *bs + *b_half;
                let c_gft = -(*gs * *cos_s - *bs * *sin_s);
                let c_bft = -(*gs * *sin_s + *bs * *cos_s);
                let c_gtf = -(*gs * *cos_s + *bs * *sin_s);
                let c_btf = *gs * *sin_s - *bs * *cos_s;

                let inv_t0 = 1.0 / *tau0;
                let inv_t0_2 = inv_t0 * inv_t0;
                let inv_t = 1.0 / u.max(1e-6);
                let inv_t2 = inv_t * inv_t;
                let inv_t3 = inv_t2 * inv_t;
                let inv_t4 = inv_t2 * inv_t2;

                let d2_fac = inv_t2 - inv_t0_2;
                let d1_fac = inv_t - inv_t0;

                let d0 = [
                    c_gff * d2_fac,
                    c_bff * d2_fac,
                    c_gft * d1_fac,
                    c_bft * d1_fac,
                    0.0,
                    0.0,
                    c_gtf * d1_fac,
                    c_btf * d1_fac,
                ];
                let d1 = [
                    -2.0 * c_gff * inv_t3,
                    -2.0 * c_bff * inv_t3,
                    -c_gft * inv_t2,
                    -c_bft * inv_t2,
                    0.0,
                    0.0,
                    -c_gtf * inv_t2,
                    -c_btf * inv_t2,
                ];
                let d2 = [
                    6.0 * c_gff * inv_t4,
                    6.0 * c_bff * inv_t4,
                    2.0 * c_gft * inv_t3,
                    2.0 * c_bft * inv_t3,
                    0.0,
                    0.0,
                    2.0 * c_gtf * inv_t3,
                    2.0 * c_btf * inv_t3,
                ];
                (d0, d1, d2)
            }
            BranchControlKind::Phase {
                gs,
                bs,
                tap,
                g_ft0,
                b_ft0,
                g_tf0,
                b_tf0,
                ..
            } => {
                let (sin_s, cos_s) = u.sin_cos();
                let inv_tap = 1.0 / *tap;
                let g_ft = -(*gs * cos_s - *bs * sin_s) * inv_tap;
                let b_ft = -(*gs * sin_s + *bs * cos_s) * inv_tap;
                let g_tf = -(*gs * cos_s + *bs * sin_s) * inv_tap;
                let b_tf = (*gs * sin_s - *bs * cos_s) * inv_tap;

                let d0 = [
                    0.0,
                    0.0,
                    g_ft - *g_ft0,
                    b_ft - *b_ft0,
                    0.0,
                    0.0,
                    g_tf - *g_tf0,
                    b_tf - *b_tf0,
                ];
                let d1 = [0.0, 0.0, -b_ft, g_ft, 0.0, 0.0, b_tf, -g_tf];
                let d2 = [0.0, 0.0, -g_ft, -b_ft, 0.0, 0.0, -g_tf, -b_tf];
                (d0, d1, d2)
            }
            BranchControlKind::Tcsc {
                r,
                x_orig,
                g_s0,
                b_s0,
                tap,
                cos_s,
                sin_s,
            } => {
                let x_eff = *x_orig - u;
                let z_sq = (*r * *r + x_eff * x_eff).max(1e-18);
                let g_s = *r / z_sq;
                let b_s = -x_eff / z_sq;

                // Complex derivative of y_s = 1 / (r + j*(x_orig - u)):
                // y_s' = j * y_s^2, y_s'' = 2j * y_s * y_s'
                let g1 = -2.0 * g_s * b_s;
                let b1 = g_s * g_s - b_s * b_s;
                let g2 = -2.0 * (g_s * b1 + b_s * g1);
                let b2 = 2.0 * (g_s * g1 - b_s * b1);

                let map_pi = |dg: f64, db: f64| -> [f64; 8] {
                    let inv_tap = 1.0 / *tap;
                    let inv_tap2 = inv_tap * inv_tap;
                    [
                        dg * inv_tap2,
                        db * inv_tap2,
                        -(dg * *cos_s - db * *sin_s) * inv_tap,
                        -(dg * *sin_s + db * *cos_s) * inv_tap,
                        dg,
                        db,
                        -(dg * *cos_s + db * *sin_s) * inv_tap,
                        (dg * *sin_s - db * *cos_s) * inv_tap,
                    ]
                };
                (
                    map_pi(g_s - *g_s0, b_s - *b_s0),
                    map_pi(g1, b1),
                    map_pi(g2, b2),
                )
            }
        }
    }

    /// Evaluate delta power injections `(dp_f, dq_f, dp_t, dq_t)` for a given `adm: [f64; 8]`.
    #[inline]
    pub(crate) fn eval_pq_from_adm(
        adm: &[f64; 8],
        vf: f64,
        vt: f64,
        sin_ft: f64,
        cos_ft: f64,
    ) -> (f64, f64, f64, f64) {
        let [dg_ff, db_ff, dg_ft, db_ft, dg_tt, db_tt, dg_tf, db_tf] = *adm;
        let dp_f = vf * vf * dg_ff + vf * vt * (dg_ft * cos_ft + db_ft * sin_ft);
        let dq_f = -vf * vf * db_ff + vf * vt * (dg_ft * sin_ft - db_ft * cos_ft);
        let dp_t = vt * vt * dg_tt + vt * vf * (dg_tf * cos_ft - db_tf * sin_ft);
        let dq_t = -vt * vt * db_tt - vt * vf * (dg_tf * sin_ft + db_tf * cos_ft);
        (dp_f, dq_f, dp_t, dq_t)
    }

    /// Evaluate delta injections `(dp_f, dq_f, dp_t, dq_t)` at control value `u`.
    #[inline]
    pub(crate) fn eval_delta_pq(&self, u: f64, vm: &[f64], va: &[f64]) -> (f64, f64, f64, f64) {
        let (d0, _, _) = self.eval_adm_derivs(u);
        let vf = vm[self.from];
        let vt = vm[self.to];
        let (sin_ft, cos_ft) = (va[self.from] - va[self.to]).sin_cos();
        Self::eval_pq_from_adm(&d0, vf, vt, sin_ft, cos_ft)
    }

    /// Scatter exact delta Jacobian and Hessian into `kkt` and add `u` as a border
    /// primal variable (`sign = +1`) in `border`, preserving exact second-order curvature
    /// even when `h_uu < 0` or `u` is redundant with bus angles (e.g. radial phase shifter).
    /// Returns `grad_u`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn assemble_into_kkt_and_border(
        &self,
        border_col: usize,
        u: f64,
        sigma_u: f64,
        vm: &[f64],
        va: &[f64],
        lam_p: &[f64],
        lam_q: &[f64],
        kkt: &mut CondensedKkt,
        border: &mut BorderSystem,
        grad_vm: &mut [f64],
        grad_va: &mut [f64],
    ) -> f64 {
        let f = self.from;
        let t = self.to;
        let vf = vm[f];
        let vt = vm[t];
        let vft = vf * vt;
        let (s, c) = (va[f] - va[t]).sin_cos();
        let lpf = lam_p[f];
        let lqf = lam_q[f];
        let lpt = lam_p[t];
        let lqt = lam_q[t];

        let (d0, d1, d2) = self.eval_adm_derivs(u);

        // Helper: gradient of Φ(adm) = lpf*dPf + lqf*dQf + lpt*dPt + lqt*dQt w.r.t. [Vf, Va_f, Vt, Va_t]
        let grad_phi = |a: &[f64; 8]| -> [f64; 4] {
            let [gff, bff, gft, bft, gtt, btt, gtf, btf] = *a;
            let t1_f = gft * c + bft * s;
            let t2_f = gft * s - bft * c;
            let t1_t = gtf * c - btf * s;
            let t2_t = -gtf * s - btf * c;

            let dpf_vf = 2.0 * vf * gff + vt * t1_f;
            let dpf_vt = vf * t1_f;
            let dpf_af = -vft * t2_f;
            let dpf_at = vft * t2_f;

            let dqf_vf = -2.0 * vf * bff + vt * t2_f;
            let dqf_vt = vf * t2_f;
            let dqf_af = vft * t1_f;
            let dqf_at = -vft * t1_f;

            let dpt_vt = 2.0 * vt * gtt + vf * t1_t;
            let dpt_vf = vt * t1_t;
            let dpt_at = -vft * t2_t;
            let dpt_af = vft * t2_t;

            let dqt_vt = -2.0 * vt * btt + vf * t2_t;
            let dqt_vf = vt * t2_t;
            let dqt_at = vft * t1_t;
            let dqt_af = -vft * t1_t;

            [
                lpf * dpf_vf + lqf * dqf_vf + lpt * dpt_vf + lqt * dqt_vf,
                lpf * dpf_af + lqf * dqf_af + lpt * dpt_af + lqt * dqt_af,
                lpf * dpf_vt + lqf * dqf_vt + lpt * dpt_vt + lqt * dqt_vt,
                lpf * dpf_at + lqf * dqf_at + lpt * dpt_at + lqt * dqt_at,
            ]
        };

        // 1. Add delta Jacobian and exact delta Hessian for d0 into K_4N and grad_vm/va.
        let [gff, bff, gft, bft, gtt, btt, gtf, btf] = d0;
        let t1_f = gft * c + bft * s;
        let t2_f = gft * s - bft * c;
        let t1_t = gtf * c - btf * s;
        let t2_t = -gtf * s - btf * c;

        let g0 = grad_phi(&d0);
        grad_vm[f] += g0[0];
        grad_va[f] += g0[1];
        grad_vm[t] += g0[2];
        grad_va[t] += g0[3];

        // Diagonal bus (f, f) and (t, t) Jacobian + Hessian from d0
        kkt.add_diag(f, DOF_LP, DOF_VM, 2.0 * vf * gff + vt * t1_f);
        kkt.add_diag(f, DOF_LP, DOF_VA, -vft * t2_f);
        kkt.add_diag(f, DOF_LQ, DOF_VM, -2.0 * vf * bff + vt * t2_f);
        kkt.add_diag(f, DOF_LQ, DOF_VA, vft * t1_f);

        kkt.add_diag(t, DOF_LP, DOF_VM, 2.0 * vt * gtt + vf * t1_t);
        kkt.add_diag(t, DOF_LP, DOF_VA, -vft * t2_t);
        kkt.add_diag(t, DOF_LQ, DOF_VM, -2.0 * vt * btt + vf * t2_t);
        kkt.add_diag(t, DOF_LQ, DOF_VA, vft * t1_t);

        let alpha_f = lpf * t1_f + lqf * t2_f;
        let beta_f = -lpf * t2_f + lqf * t1_f;
        let alpha_t = lpt * t1_t + lqt * t2_t;
        let beta_t = -lpt * t2_t + lqt * t1_t;
        let alpha_sum = alpha_f + alpha_t;
        let beta_diff = beta_f - beta_t;
        let vft_alpha = vft * alpha_sum;

        kkt.add_diag(f, DOF_VM, DOF_VM, 2.0 * (lpf * gff - lqf * bff));
        kkt.add_diag(f, DOF_VA, DOF_VM, vt * beta_diff);
        kkt.add_diag(f, DOF_VA, DOF_VA, -vft_alpha);

        kkt.add_diag(t, DOF_VM, DOF_VM, 2.0 * (lpt * gtt - lqt * btt));
        kkt.add_diag(t, DOF_VA, DOF_VM, -vf * beta_diff);
        kkt.add_diag(t, DOF_VA, DOF_VA, -vft_alpha);

        if let Some(eid) = self.edge_id {
            let fi = self.from_is_hi;
            // Hessian off-diagonal (f, t)
            kkt.add_edge(eid, fi, DOF_VM, DOF_VM, alpha_sum);
            kkt.add_edge(eid, fi, DOF_VM, DOF_VA, -vt * beta_diff);
            kkt.add_edge(eid, fi, DOF_VA, DOF_VM, vf * beta_diff);
            kkt.add_edge(eid, fi, DOF_VA, DOF_VA, vft_alpha);
            // Jacobian off-diagonal (row=f, col=t)
            kkt.add_edge(eid, fi, DOF_LP, DOF_VM, vf * t1_f);
            kkt.add_edge(eid, fi, DOF_LP, DOF_VA, vft * t2_f);
            kkt.add_edge(eid, fi, DOF_LQ, DOF_VM, vf * t2_f);
            kkt.add_edge(eid, fi, DOF_LQ, DOF_VA, -vft * t1_f);
            // Jacobian off-diagonal (row=t, col=f) => (row=f, col=t) transposed!
            kkt.add_edge(eid, fi, DOF_VM, DOF_LP, vt * t1_t);
            kkt.add_edge(eid, fi, DOF_VA, DOF_LP, vft * t2_t);
            kkt.add_edge(eid, fi, DOF_VM, DOF_LQ, vt * t2_t);
            kkt.add_edge(eid, fi, DOF_VA, DOF_LQ, -vft * t1_t);
        }

        // 2. First and second derivatives w.r.t. u -> border primal DOF!
        let (j_pf, j_qf, j_pt, j_qt) = Self::eval_pq_from_adm(&d1, vf, vt, s, c);
        let grad_u = lpf * j_pf + lqf * j_qf + lpt * j_pt + lqt * j_qt;
        let (h2_pf, h2_qf, h2_pt, h2_qt) = Self::eval_pq_from_adm(&d2, vf, vt, s, c);
        let h_uu = lpf * h2_pf + lqf * h2_qf + lpt * h2_pt + lqt * h2_qt;

        if self.u_fixed {
            border.lock_dof(border_col);
            return grad_u;
        }

        let g1 = grad_phi(&d1);
        border.add_u(border_col, 4 * f + DOF_VM, g1[0]);
        border.add_u(border_col, 4 * f + DOF_VA, g1[1]);
        border.add_u(border_col, 4 * f + DOF_LP, j_pf);
        border.add_u(border_col, 4 * f + DOF_LQ, j_qf);
        border.add_u(border_col, 4 * t + DOF_VM, g1[2]);
        border.add_u(border_col, 4 * t + DOF_VA, g1[3]);
        border.add_u(border_col, 4 * t + DOF_LP, j_pt);
        border.add_u(border_col, 4 * t + DOF_LQ, j_qt);
        border.add_b_sym(border_col, border_col, h_uu + sigma_u);
        grad_u
    }
}

// =========================================================================
// Point-to-Point HVDC Data
// =========================================================================

#[derive(Clone, Debug)]
pub(crate) struct HvdcP2PData {
    pub(crate) from: usize,
    pub(crate) to: usize,
    pub(crate) edge_id: Option<usize>,
    pub(crate) from_is_hi: bool,
    pub(crate) p_min: f64,
    pub(crate) p_max: f64,
    pub(crate) p_init: f64,
    pub(crate) p_fixed: bool,
    pub(crate) loss_c_pu: f64,
}

// =========================================================================
// Flowgates & Interfaces (Bordered Constraints)
// =========================================================================

#[derive(Clone, Debug)]
pub(crate) struct FlowMember {
    pub(crate) from: usize,
    pub(crate) to: usize,
    pub(crate) edge_id: Option<usize>,
    pub(crate) from_is_hi: bool,
    pub(crate) g_ff: f64,
    pub(crate) g_ft: f64,
    pub(crate) b_ft: f64,
    pub(crate) coeff: f64,
}

/// Unified linear combination of branch active power flows `F = Σ coeff_k P_{f,k}(Vm, Va)`
/// bounded by `lo_pu <= F <= hi_pu` (covers both flowgates and interfaces).
#[derive(Clone, Debug)]
pub(crate) struct LinearFlowConstraint {
    pub(crate) is_interface: bool,
    pub(crate) orig_idx: usize,
    pub(crate) lo_pu: f64,
    pub(crate) hi_pu: f64,
    pub(crate) members: Vec<FlowMember>,
}

impl LinearFlowConstraint {
    #[inline]
    pub(crate) fn eval_flow(&self, vm: &[f64], va: &[f64]) -> f64 {
        let mut flow = 0.0;
        for m in &self.members {
            let vf = vm[m.from];
            let vt = vm[m.to];
            let (s, c) = (va[m.from] - va[m.to]).sin_cos();
            let pf = vf * vf * m.g_ff + vf * vt * (m.g_ft * c + m.b_ft * s);
            flow += m.coeff * pf;
        }
        flow
    }

    /// Scatter exact second-order Hessian `mu_net * ∇²F` into `kkt`, add `mu_net * ∇F`
    /// to `grad_vm/va`, and populate sparse border column `u_col` in `border`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn assemble_into_kkt_and_border(
        &self,
        mu_net: f64,
        border_col: usize,
        vm: &[f64],
        va: &[f64],
        kkt: &mut CondensedKkt,
        border: &mut BorderSystem,
        grad_vm: &mut [f64],
        grad_va: &mut [f64],
    ) {
        for m in &self.members {
            let f = m.from;
            let t = m.to;
            let vf = vm[f];
            let vt = vm[t];
            let vft = vf * vt;
            let (s, c) = (va[f] - va[t]).sin_cos();
            let t1 = m.g_ft * c + m.b_ft * s;
            let t2 = m.g_ft * s - m.b_ft * c;

            // Gradient of coeff * Pf w.r.t. [Vf, Va_f, Vt, Va_t]
            let g_vf = m.coeff * (2.0 * vf * m.g_ff + vt * t1);
            let g_af = m.coeff * (-vft * t2);
            let g_vt = m.coeff * (vf * t1);
            let g_at = m.coeff * (vft * t2);

            border.add_u(border_col, 4 * f + DOF_VM, g_vf);
            border.add_u(border_col, 4 * f + DOF_VA, g_af);
            border.add_u(border_col, 4 * t + DOF_VM, g_vt);
            border.add_u(border_col, 4 * t + DOF_VA, g_at);

            grad_vm[f] += mu_net * g_vf;
            grad_va[f] += mu_net * g_af;
            grad_vm[t] += mu_net * g_vt;
            grad_va[t] += mu_net * g_at;

            // Exact branch-local Hessian mu_net * coeff * ∇²Pf
            let mc = mu_net * m.coeff;
            let h_ff_vv = 2.0 * mc * m.g_ff;
            let h_ff_av = -mc * vt * t2;
            let h_ff_aa = -mc * vft * t1;
            let h_tt_av = mc * vf * t2;
            let h_tt_aa = -mc * vft * t1;

            kkt.add_diag(f, DOF_VM, DOF_VM, h_ff_vv);
            kkt.add_diag(f, DOF_VA, DOF_VM, h_ff_av);
            kkt.add_diag(f, DOF_VA, DOF_VA, h_ff_aa);
            kkt.add_diag(t, DOF_VA, DOF_VM, h_tt_av);
            kkt.add_diag(t, DOF_VA, DOF_VA, h_tt_aa);

            if let Some(eid) = m.edge_id {
                let fi = m.from_is_hi;
                kkt.add_edge(eid, fi, DOF_VM, DOF_VM, mc * t1);
                kkt.add_edge(eid, fi, DOF_VM, DOF_VA, mc * vt * t2);
                kkt.add_edge(eid, fi, DOF_VA, DOF_VM, -mc * vf * t2);
                kkt.add_edge(eid, fi, DOF_VA, DOF_VA, mc * vft * t1);
            }
        }
    }
}

// =========================================================================
// Benders Cuts
// =========================================================================

#[derive(Clone, Debug)]
pub(crate) struct BendersCutData {
    /// Sparse `(gen_local_idx, alpha_j)` pairs with `alpha_j != 0.0`.
    pub(crate) terms: Vec<(usize, f64)>,
    pub(crate) rhs: f64,
}

// =========================================================================
// Zonal Reactive Reserves
// =========================================================================

#[derive(Clone, Debug)]
pub(crate) struct QReserveZoneExt {
    pub(crate) is_up: bool,
    pub(crate) zone_id: usize,
    pub(crate) req_pu: f64,
    /// Unscaled shortfall cost per pu (`shortfall_cost_per_pu_hr * dt_hours`).
    pub(crate) sf_cost: f64,
    pub(crate) prod_indices: Vec<usize>,
    pub(crate) cons_indices: Vec<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ReactiveReserveExt {
    pub(crate) active: bool,
    pub(crate) prod_up_ub: Vec<f64>,
    pub(crate) prod_dn_ub: Vec<f64>,
    /// Unscaled per-pu costs (`cost_per_pu_hr * dt_hours`).
    pub(crate) prod_up_cost: Vec<f64>,
    pub(crate) prod_dn_cost: Vec<f64>,
    pub(crate) cons_up_ub: Vec<f64>,
    pub(crate) cons_dn_ub: Vec<f64>,
    pub(crate) cons_up_cost: Vec<f64>,
    pub(crate) cons_dn_cost: Vec<f64>,
    /// Up rows first (`0..n_up_zones`), then down rows (`n_up_zones..zones.len()`).
    pub(crate) n_up_zones: usize,
    pub(crate) zones: Vec<QReserveZoneExt>,
    /// Per-device zone memberships (indices into `zones`).
    pub(crate) prod_up_zones: Vec<Vec<usize>>,
    pub(crate) prod_dn_zones: Vec<Vec<usize>>,
    pub(crate) cons_up_zones: Vec<Vec<usize>>,
    pub(crate) cons_dn_zones: Vec<Vec<usize>>,
}

// =========================================================================
// Explicit DC-Grid HVDC
// =========================================================================

pub(crate) struct HvdcDcGridExt {
    pub(crate) data: HvdcNlpData,
    pub(crate) iconv_ub: Vec<f64>,
}

// =========================================================================
// Unified Extensions Container on AcIpmModel
// =========================================================================

#[derive(Default)]
pub(crate) struct AcIpmExtensions {
    /// Unified branch controls `[taps | phases | tcsc]`.
    pub(crate) bctrl: Vec<BranchControl>,
    pub(crate) tap_range: Range<usize>,
    pub(crate) phase_range: Range<usize>,
    pub(crate) tcsc_range: Range<usize>,
    /// Tap/phase branch metadata for `extract_tap_dispatch` / `extract_phase_dispatch`.
    pub(crate) tap_ctrl_branches: Vec<(usize, f64, f64)>,
    pub(crate) ps_ctrl_branches: Vec<(usize, f64, f64)>,
    /// SVC devices (same equation as switched shunts).
    pub(crate) svc: Vec<SwitchedShuntData>,
    /// Variable-P point-to-point HVDC links.
    pub(crate) hvdc_p2p: Vec<HvdcP2PData>,
    /// Soft voltage-magnitude slack penalty (`$/pu` unscaled = `penalty_per_pu * base * dt`; `0.0` = disabled).
    pub(crate) vm_slack_penalty: f64,
    pub(crate) vm_min_orig: Vec<f64>,
    pub(crate) vm_max_orig: Vec<f64>,
    /// Soft angle-difference slack penalty (`$/rad` unscaled = `penalty_per_rad * base * dt`; `0.0` = disabled).
    pub(crate) ang_slack_penalty: f64,
    /// Active flowgate and interface constraints.
    pub(crate) flowgates: Vec<LinearFlowConstraint>,
    pub(crate) n_total_flowgates: usize,
    pub(crate) n_total_interfaces: usize,
    /// Benders cuts (`α^T Pg <= rhs`).
    pub(crate) benders_cuts: Vec<BendersCutData>,
    /// Per-generator list of `(cut_idx, alpha_j)` for fast scatter.
    pub(crate) gen_cuts: Vec<Vec<(usize, f64)>>,
    /// Zonal reactive reserves.
    pub(crate) q_res: ReactiveReserveExt,
    /// Explicit multi-terminal DC-grid HVDC (if present).
    pub(crate) hvdc_dc: Option<HvdcDcGridExt>,
}

/// Border DOF offsets for `BorderSystem` (all zero when `m == 0`).
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct BorderLayout {
    pub(crate) m: usize,
    pub(crate) fg_offset: usize,
    pub(crate) cut_offset: usize,
    pub(crate) qzone_offset: usize,
    pub(crate) bctrl_offset: usize,
    pub(crate) hvdc_vdc_offset: usize,
    pub(crate) hvdc_pconv_offset: usize,
    pub(crate) hvdc_qconv_offset: usize,
    pub(crate) hvdc_iconv_offset: usize,
    pub(crate) hvdc_kcl_offset: usize,
    pub(crate) hvdc_ieq_offset: usize,
    pub(crate) hvdc_dcctrl_offset: usize,
    pub(crate) hvdc_acctrl_offset: usize,
    pub(crate) n_dc_bus: usize,
    pub(crate) n_conv: usize,
}

impl AcIpmExtensions {
    #[inline]
    pub(crate) fn has_vm_slacks(&self) -> bool {
        self.vm_slack_penalty > 0.0
    }

    #[inline]
    pub(crate) fn has_ang_slacks(&self, n_ang: usize) -> bool {
        self.ang_slack_penalty > 0.0 && n_ang > 0
    }

    pub(crate) fn border_layout(&self) -> BorderLayout {
        let fg_offset = 0;
        let cut_offset = fg_offset + self.flowgates.len();
        let qzone_offset = cut_offset + self.benders_cuts.len();
        let bctrl_offset = qzone_offset + self.q_res.zones.len();
        let (n_dc_bus, n_conv) = self
            .hvdc_dc
            .as_ref()
            .map_or((0, 0), |h| (h.data.n_dc_bus, h.data.n_conv));
        let hvdc_vdc_offset = bctrl_offset + self.bctrl.len();
        let hvdc_pconv_offset = hvdc_vdc_offset + n_dc_bus;
        let hvdc_qconv_offset = hvdc_pconv_offset + n_conv;
        let hvdc_iconv_offset = hvdc_qconv_offset + n_conv;
        let hvdc_kcl_offset = hvdc_iconv_offset + n_conv;
        let hvdc_ieq_offset = hvdc_kcl_offset + n_dc_bus;
        let hvdc_dcctrl_offset = hvdc_ieq_offset + n_conv;
        let hvdc_acctrl_offset = hvdc_dcctrl_offset + n_conv;
        let m = hvdc_acctrl_offset + n_conv;
        BorderLayout {
            m,
            fg_offset,
            cut_offset,
            qzone_offset,
            bctrl_offset,
            hvdc_vdc_offset,
            hvdc_pconv_offset,
            hvdc_qconv_offset,
            hvdc_iconv_offset,
            hvdc_kcl_offset,
            hvdc_ieq_offset,
            hvdc_dcctrl_offset,
            hvdc_acctrl_offset,
            n_dc_bus,
            n_conv,
        }
    }

    pub(crate) fn border_signs(&self) -> Vec<i8> {
        let bl = self.border_layout();
        let mut signs = vec![-1i8; bl.m];
        signs[bl.bctrl_offset..bl.hvdc_kcl_offset].fill(1);
        signs
    }
}

// =========================================================================
// Explicit HVDC Evaluation Helpers
// =========================================================================

impl HvdcDcGridExt {
    /// Evaluate AC bus injections and DC-grid equality residuals.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_constraints(
        &self,
        vm: &[f64],
        vdc: &[f64],
        pconv: &[f64],
        qconv: &[f64],
        iconv: &[f64],
        hp: &mut [f64],
        hq: &mut [f64],
        res_kcl: &mut [f64],
        res_ieq: &mut [f64],
        res_dcctrl: &mut [f64],
        res_acctrl: &mut [f64],
    ) {
        let h = &self.data;
        for (k, c) in h.converters.iter().enumerate() {
            hp[c.ac_bus_idx] += pconv[k];
            hq[c.ac_bus_idx] += qconv[k];
        }
        for d in 0..h.n_dc_bus {
            let mut kcl = 0.0;
            for &k in &h.dc_bus_conv_map[d] {
                let c = &h.converters[k];
                let ic = iconv[k];
                kcl += pconv[k] - c.loss_a_pu - c.loss_linear * ic - c.loss_c * ic * ic;
            }
            let vd = vdc[d];
            for (j, &vj) in vdc.iter().enumerate().take(h.n_dc_bus) {
                kcl += h.g_dc[d][j] * vd * vj;
            }
            res_kcl[d] = kcl;
        }
        for (k, c) in h.converters.iter().enumerate() {
            let p = pconv[k];
            let q = qconv[k];
            let v = vm[c.ac_bus_idx];
            let ic = iconv[k];
            res_ieq[k] = p * p + q * q - v * v * ic * ic;
            res_dcctrl[k] = match c.dc_control {
                HvdcDcControlMode::Power => {
                    p - c.loss_a_pu - c.loss_linear * ic - c.loss_c * ic * ic - c.p_dc_set_pu
                }
                HvdcDcControlMode::Voltage => vdc[c.dc_bus_idx] - c.voltage_dc_setpoint_pu,
            };
            res_acctrl[k] = match c.ac_control {
                HvdcAcControlMode::ReactivePower => q - c.q_ac_set_pu,
                HvdcAcControlMode::AcVoltage => v - c.voltage_ac_setpoint_pu,
            };
        }
    }

    /// Assemble exact gradients, Hessians, and Jacobians of the explicit DC-grid HVDC block
    /// into `kkt` and `border`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn assemble_into_kkt_and_border(
        &self,
        bl: &BorderLayout,
        vm: &[f64],
        lam_p: &[f64],
        lam_q: &[f64],
        vdc: &mut BoxVec,
        pconv: &mut BoxVec,
        qconv: &mut BoxVec,
        iconv: &mut BoxVec,
        lam_kcl: &[f64],
        lam_ieq: &[f64],
        lam_dcctrl: &[f64],
        lam_acctrl: &[f64],
        kkt: &mut CondensedKkt,
        border: &mut BorderSystem,
        grad_vm: &mut [f64],
    ) {
        let h = &self.data;
        vdc.grad.fill(0.0);
        pconv.grad.fill(0.0);
        qconv.grad.fill(0.0);
        iconv.grad.fill(0.0);

        // Primal box barrier diagonals into B
        for d in 0..h.n_dc_bus {
            let col = bl.hvdc_vdc_offset + d;
            border.add_b_sym(col, col, vdc.sigma[d]);
        }
        for k in 0..h.n_conv {
            border.add_b_sym(
                bl.hvdc_pconv_offset + k,
                bl.hvdc_pconv_offset + k,
                pconv.sigma[k],
            );
            border.add_b_sym(
                bl.hvdc_qconv_offset + k,
                bl.hvdc_qconv_offset + k,
                qconv.sigma[k],
            );
            border.add_b_sym(
                bl.hvdc_iconv_offset + k,
                bl.hvdc_iconv_offset + k,
                iconv.sigma[k],
            );
        }

        // 1. AC bus injections: hp[ac] += pconv[k], hq[ac] += qconv[k]
        for (k, c) in h.converters.iter().enumerate() {
            let ac = c.ac_bus_idx;
            pconv.grad[k] += lam_p[ac];
            qconv.grad[k] += lam_q[ac];
            border.add_u(bl.hvdc_pconv_offset + k, 4 * ac + DOF_LP, 1.0);
            border.add_u(bl.hvdc_qconv_offset + k, 4 * ac + DOF_LQ, 1.0);
        }

        // 2. DC KCL: Σ_{k∈d} (p_k - a - b*i_k - c*i_k²) + Σ_j G_dc[d][j] v_d v_j = 0
        for (d, &lk) in lam_kcl.iter().enumerate().take(h.n_dc_bus) {
            let kcl_row = bl.hvdc_kcl_offset + d;
            for &k in &h.dc_bus_conv_map[d] {
                let c = &h.converters[k];
                let ic = iconv.x[k];
                let di = -c.loss_linear - 2.0 * c.loss_c * ic;
                pconv.grad[k] += lk;
                iconv.grad[k] += lk * di;
                border.add_b_sym(kcl_row, bl.hvdc_pconv_offset + k, 1.0);
                border.add_b_sym(kcl_row, bl.hvdc_iconv_offset + k, di);
                if c.loss_c != 0.0 {
                    border.add_b_sym(
                        bl.hvdc_iconv_offset + k,
                        bl.hvdc_iconv_offset + k,
                        -2.0 * lk * c.loss_c,
                    );
                }
            }
            let vd = vdc.x[d];
            for j in 0..h.n_dc_bus {
                let g_dj = h.g_dc[d][j];
                if g_dj == 0.0 {
                    continue;
                }
                if j == d {
                    // term is G_dd * v_d² -> deriv = 2 G_dd v_d, hess = 2 G_dd
                    vdc.grad[d] += lk * 2.0 * g_dj * vd;
                    border.add_b_sym(kcl_row, bl.hvdc_vdc_offset + d, 2.0 * g_dj * vd);
                    border.add_b_sym(
                        bl.hvdc_vdc_offset + d,
                        bl.hvdc_vdc_offset + d,
                        2.0 * lk * g_dj,
                    );
                } else {
                    // term is G_dj * v_d * v_j -> d/dv_d = G_dj v_j, d/dv_j = G_dj v_d, d²/dv_d dv_j = G_dj
                    vdc.grad[d] += lk * g_dj * vdc.x[j];
                    vdc.grad[j] += lk * g_dj * vd;
                    border.add_b_sym(kcl_row, bl.hvdc_vdc_offset + d, g_dj * vdc.x[j]);
                    border.add_b_sym(kcl_row, bl.hvdc_vdc_offset + j, g_dj * vd);
                    border.add_b_sym(bl.hvdc_vdc_offset + d, bl.hvdc_vdc_offset + j, lk * g_dj);
                }
            }
        }

        // 3. Converter current definition: p² + q² - Vm[ac]² * ic² = 0
        for (k, c) in h.converters.iter().enumerate() {
            let ac = c.ac_bus_idx;
            let li = lam_ieq[k];
            let p = pconv.x[k];
            let q = qconv.x[k];
            let v = vm[ac];
            let ic = iconv.x[k];
            let ieq_row = bl.hvdc_ieq_offset + k;
            let p_col = bl.hvdc_pconv_offset + k;
            let q_col = bl.hvdc_qconv_offset + k;
            let i_col = bl.hvdc_iconv_offset + k;

            pconv.grad[k] += li * 2.0 * p;
            qconv.grad[k] += li * 2.0 * q;
            iconv.grad[k] += li * (-2.0 * v * v * ic);
            grad_vm[ac] += li * (-2.0 * v * ic * ic);

            // Jacobian entries
            border.add_b_sym(ieq_row, p_col, 2.0 * p);
            border.add_b_sym(ieq_row, q_col, 2.0 * q);
            border.add_b_sym(ieq_row, i_col, -2.0 * v * v * ic);
            border.add_u(ieq_row, 4 * ac + DOF_VM, -2.0 * v * ic * ic);

            // Hessian entries
            border.add_b_sym(p_col, p_col, 2.0 * li);
            border.add_b_sym(q_col, q_col, 2.0 * li);
            border.add_b_sym(i_col, i_col, -2.0 * li * v * v);
            kkt.add_diag(ac, DOF_VM, DOF_VM, -2.0 * li * ic * ic);
            border.add_u(i_col, 4 * ac + DOF_VM, -4.0 * li * v * ic);
        }

        // 4. Converter DC control
        for (k, c) in h.converters.iter().enumerate() {
            let ldc = lam_dcctrl[k];
            let row = bl.hvdc_dcctrl_offset + k;
            match c.dc_control {
                HvdcDcControlMode::Power => {
                    let ic = iconv.x[k];
                    let di = -c.loss_linear - 2.0 * c.loss_c * ic;
                    pconv.grad[k] += ldc;
                    iconv.grad[k] += ldc * di;
                    border.add_b_sym(row, bl.hvdc_pconv_offset + k, 1.0);
                    border.add_b_sym(row, bl.hvdc_iconv_offset + k, di);
                    if c.loss_c != 0.0 {
                        border.add_b_sym(
                            bl.hvdc_iconv_offset + k,
                            bl.hvdc_iconv_offset + k,
                            -2.0 * ldc * c.loss_c,
                        );
                    }
                }
                HvdcDcControlMode::Voltage => {
                    vdc.grad[c.dc_bus_idx] += ldc;
                    border.add_b_sym(row, bl.hvdc_vdc_offset + c.dc_bus_idx, 1.0);
                }
            }
        }

        // 5. Converter AC control
        for (k, c) in h.converters.iter().enumerate() {
            let lac = lam_acctrl[k];
            let row = bl.hvdc_acctrl_offset + k;
            match c.ac_control {
                HvdcAcControlMode::ReactivePower => {
                    qconv.grad[k] += lac;
                    border.add_b_sym(row, bl.hvdc_qconv_offset + k, 1.0);
                }
                HvdcAcControlMode::AcVoltage => {
                    grad_vm[c.ac_bus_idx] += lac;
                    border.add_u(row, 4 * c.ac_bus_idx + DOF_VM, 1.0);
                }
            }
        }

        // 6. Lock any fixed HVDC primal DOFs
        for d in 0..h.n_dc_bus {
            if vdc.fixed[d] {
                border.lock_dof(bl.hvdc_vdc_offset + d);
            }
        }
        for k in 0..h.n_conv {
            if pconv.fixed[k] {
                border.lock_dof(bl.hvdc_pconv_offset + k);
            }
            if qconv.fixed[k] {
                border.lock_dof(bl.hvdc_qconv_offset + k);
            }
            if iconv.fixed[k] {
                border.lock_dof(bl.hvdc_iconv_offset + k);
            }
        }
    }
}

// =========================================================================
// Unified Primal-Dual State, Step & Workspace for All Extensions
// =========================================================================

pub(crate) struct ExtState {
    pub(crate) bctrl: BoxVec,
    pub(crate) svc: BoxVec,
    pub(crate) hvdc_p2p: BoxVec,
    pub(crate) vm_sl_hi: BoxVec,
    pub(crate) vm_sl_lo: BoxVec,
    pub(crate) vm_ineq_hi: IneqVec,
    pub(crate) vm_ineq_lo: IneqVec,
    pub(crate) ang_sl_hi: BoxVec,
    pub(crate) ang_sl_lo: BoxVec,
    pub(crate) fg_hi: IneqVec,
    pub(crate) fg_lo: IneqVec,
    pub(crate) cuts: IneqVec,
    pub(crate) prod_qru: BoxVec,
    pub(crate) prod_qrd: BoxVec,
    pub(crate) cons_qru: BoxVec,
    pub(crate) cons_qrd: BoxVec,
    pub(crate) zone_qsf: BoxVec,
    pub(crate) zone_ineq: IneqVec,
    pub(crate) hvdc_vdc: BoxVec,
    pub(crate) hvdc_pconv: BoxVec,
    pub(crate) hvdc_qconv: BoxVec,
    pub(crate) hvdc_iconv: BoxVec,
    pub(crate) hvdc_lam_kcl: Vec<f64>,
    pub(crate) hvdc_lam_ieq: Vec<f64>,
    pub(crate) hvdc_lam_dcctrl: Vec<f64>,
    pub(crate) hvdc_lam_acctrl: Vec<f64>,
    pub(crate) hvdc_res_kcl: Vec<f64>,
    pub(crate) hvdc_res_ieq: Vec<f64>,
    pub(crate) hvdc_res_dcctrl: Vec<f64>,
    pub(crate) hvdc_res_acctrl: Vec<f64>,
}

pub(crate) struct ExtStep {
    pub(crate) bctrl: BoxStep,
    pub(crate) svc: BoxStep,
    pub(crate) hvdc_p2p: BoxStep,
    pub(crate) vm_sl_hi: BoxStep,
    pub(crate) vm_sl_lo: BoxStep,
    pub(crate) vm_ineq_hi: IneqStep,
    pub(crate) vm_ineq_lo: IneqStep,
    pub(crate) ang_sl_hi: BoxStep,
    pub(crate) ang_sl_lo: BoxStep,
    pub(crate) fg_hi: IneqStep,
    pub(crate) fg_lo: IneqStep,
    pub(crate) cuts: IneqStep,
    pub(crate) prod_qru: BoxStep,
    pub(crate) prod_qrd: BoxStep,
    pub(crate) cons_qru: BoxStep,
    pub(crate) cons_qrd: BoxStep,
    pub(crate) zone_qsf: BoxStep,
    pub(crate) zone_ineq: IneqStep,
    pub(crate) hvdc_vdc: BoxStep,
    pub(crate) hvdc_pconv: BoxStep,
    pub(crate) hvdc_qconv: BoxStep,
    pub(crate) hvdc_iconv: BoxStep,
    pub(crate) hvdc_dlam_kcl: Vec<f64>,
    pub(crate) hvdc_dlam_ieq: Vec<f64>,
    pub(crate) hvdc_dlam_dcctrl: Vec<f64>,
    pub(crate) hvdc_dlam_acctrl: Vec<f64>,
    pub(crate) dy_border: Vec<f64>,
}

/// Per-iteration condensed Schur coefficients for extension variables.
pub(crate) struct ExtWork {
    pub(crate) d_svc: Vec<f64>,
    pub(crate) d_p2p: Vec<f64>,
    pub(crate) j_p2p: Vec<(f64, f64)>,
    pub(crate) d_vm_hi: Vec<f64>,
    pub(crate) d_vm_lo: Vec<f64>,
    pub(crate) w_vm_hi: Vec<f64>,
    pub(crate) w_vm_lo: Vec<f64>,
    pub(crate) d_ang_hi: Vec<f64>,
    pub(crate) d_ang_lo: Vec<f64>,
    pub(crate) w_ang_hi: Vec<f64>,
    pub(crate) w_ang_lo: Vec<f64>,
    pub(crate) fg_w_hi: Vec<f64>,
    pub(crate) fg_w_lo: Vec<f64>,
    pub(crate) d_qsf: Vec<f64>,
    /// Full local saddle-point eliminators for `[p, q, qru, qrd]` + P-Q inequalities when `q_res.active == true`.
    pub(crate) gen_elim4: Vec<DeviceSaddleElim>,
    pub(crate) dl_elim4: Vec<DeviceSaddleElim>,
    pub(crate) border: BorderSystem,
}

impl ExtWork {
    pub(crate) fn new(
        ext: &AcIpmExtensions,
        n_bus: usize,
        n_gen: usize,
        n_dl: usize,
        n_ang: usize,
    ) -> Self {
        let n_vm_sl = if ext.has_vm_slacks() { n_bus } else { 0 };
        let n_ang_sl = if ext.has_ang_slacks(n_ang) { n_ang } else { 0 };
        Self {
            d_svc: vec![0.0; ext.svc.len()],
            d_p2p: vec![0.0; ext.hvdc_p2p.len()],
            j_p2p: vec![(0.0, 0.0); ext.hvdc_p2p.len()],
            d_vm_hi: vec![0.0; n_vm_sl],
            d_vm_lo: vec![0.0; n_vm_sl],
            w_vm_hi: vec![0.0; n_vm_sl],
            w_vm_lo: vec![0.0; n_vm_sl],
            d_ang_hi: vec![0.0; n_ang_sl],
            d_ang_lo: vec![0.0; n_ang_sl],
            w_ang_hi: vec![0.0; n_ang_sl],
            w_ang_lo: vec![0.0; n_ang_sl],
            fg_w_hi: vec![0.0; ext.flowgates.len()],
            fg_w_lo: vec![0.0; ext.flowgates.len()],
            d_qsf: vec![0.0; ext.q_res.zones.len()],
            gen_elim4: if ext.q_res.active {
                vec![DeviceSaddleElim::default(); n_gen]
            } else {
                Vec::new()
            },
            dl_elim4: if ext.q_res.active {
                vec![DeviceSaddleElim::default(); n_dl]
            } else {
                Vec::new()
            },
            border: BorderSystem::default(),
        }
    }
}

impl ExtStep {
    pub(crate) fn new(
        ext: &AcIpmExtensions,
        n_bus: usize,
        n_gen: usize,
        n_dl: usize,
        n_ang: usize,
    ) -> Self {
        let n_vm_sl = if ext.has_vm_slacks() { n_bus } else { 0 };
        let n_ang_sl = if ext.has_ang_slacks(n_ang) { n_ang } else { 0 };
        let n_fg = ext.flowgates.len();
        let n_cuts = ext.benders_cuts.len();
        let n_pq = if ext.q_res.active { n_gen } else { 0 };
        let n_cq = if ext.q_res.active { n_dl } else { 0 };
        let n_z = ext.q_res.zones.len();
        let bl = ext.border_layout();
        Self {
            bctrl: BoxStep::zeros(ext.bctrl.len()),
            svc: BoxStep::zeros(ext.svc.len()),
            hvdc_p2p: BoxStep::zeros(ext.hvdc_p2p.len()),
            vm_sl_hi: BoxStep::zeros(n_vm_sl),
            vm_sl_lo: BoxStep::zeros(n_vm_sl),
            vm_ineq_hi: IneqStep::zeros(n_vm_sl),
            vm_ineq_lo: IneqStep::zeros(n_vm_sl),
            ang_sl_hi: BoxStep::zeros(n_ang_sl),
            ang_sl_lo: BoxStep::zeros(n_ang_sl),
            fg_hi: IneqStep::zeros(n_fg),
            fg_lo: IneqStep::zeros(n_fg),
            cuts: IneqStep::zeros(n_cuts),
            prod_qru: BoxStep::zeros(n_pq),
            prod_qrd: BoxStep::zeros(n_pq),
            cons_qru: BoxStep::zeros(n_cq),
            cons_qrd: BoxStep::zeros(n_cq),
            zone_qsf: BoxStep::zeros(n_z),
            zone_ineq: IneqStep::zeros(n_z),
            hvdc_vdc: BoxStep::zeros(bl.n_dc_bus),
            hvdc_pconv: BoxStep::zeros(bl.n_conv),
            hvdc_qconv: BoxStep::zeros(bl.n_conv),
            hvdc_iconv: BoxStep::zeros(bl.n_conv),
            hvdc_dlam_kcl: vec![0.0; bl.n_dc_bus],
            hvdc_dlam_ieq: vec![0.0; bl.n_conv],
            hvdc_dlam_dcctrl: vec![0.0; bl.n_conv],
            hvdc_dlam_acctrl: vec![0.0; bl.n_conv],
            dy_border: vec![0.0; bl.m],
        }
    }
}

impl ExtState {
    pub(crate) fn new(
        ext: &AcIpmExtensions,
        obj_scale: f64,
        n_bus: usize,
        n_gen: usize,
        n_dl: usize,
        n_ang: usize,
        vm: &[f64],
    ) -> Self {
        let bctrl = BoxVec::new_initialized(
            ext.bctrl.iter().map(|b| b.u_min).collect(),
            ext.bctrl.iter().map(|b| b.u_max).collect(),
            &ext.bctrl.iter().map(|b| b.u_init).collect::<Vec<_>>(),
            ext.bctrl.iter().map(|b| b.u_fixed).collect(),
            1.0,
            1.0,
        );
        let svc = BoxVec::new_initialized(
            ext.svc.iter().map(|s| s.b_min).collect(),
            ext.svc.iter().map(|s| s.b_max).collect(),
            &ext.svc.iter().map(|s| s.b_init).collect::<Vec<_>>(),
            ext.svc.iter().map(|s| s.b_fixed).collect(),
            1.0,
            1.0,
        );
        let hvdc_p2p = BoxVec::new_initialized(
            ext.hvdc_p2p.iter().map(|l| l.p_min).collect(),
            ext.hvdc_p2p.iter().map(|l| l.p_max).collect(),
            &ext.hvdc_p2p.iter().map(|l| l.p_init).collect::<Vec<_>>(),
            ext.hvdc_p2p.iter().map(|l| l.p_fixed).collect(),
            1.0,
            1.0,
        );

        let n_vm_sl = if ext.has_vm_slacks() { n_bus } else { 0 };
        let vm_zl = (ext.vm_slack_penalty * obj_scale + 1.0).max(1.0);
        let vm_x0 = (1.0 / vm_zl).clamp(1e-4, 0.05);
        let vm_sl_hi = BoxVec::new_initialized(
            vec![0.0; n_vm_sl],
            vec![1.0; n_vm_sl],
            &vec![vm_x0; n_vm_sl],
            vec![false; n_vm_sl],
            vm_zl,
            1e-2,
        );
        let vm_sl_lo = BoxVec::new_initialized(
            vec![0.0; n_vm_sl],
            vec![1.0; n_vm_sl],
            &vec![vm_x0; n_vm_sl],
            vec![false; n_vm_sl],
            vm_zl,
            1e-2,
        );

        let n_ang_sl = if ext.has_ang_slacks(n_ang) { n_ang } else { 0 };
        let ang_zl = (ext.ang_slack_penalty * obj_scale + 1.0).max(1.0);
        let ang_x0 = (1.0 / ang_zl).clamp(1e-4, 0.05);
        let ang_ub = 2.0 * std::f64::consts::PI;
        let ang_sl_hi = BoxVec::new_initialized(
            vec![0.0; n_ang_sl],
            vec![ang_ub; n_ang_sl],
            &vec![ang_x0; n_ang_sl],
            vec![false; n_ang_sl],
            ang_zl,
            1e-2,
        );
        let ang_sl_lo = BoxVec::new_initialized(
            vec![0.0; n_ang_sl],
            vec![ang_ub; n_ang_sl],
            &vec![ang_x0; n_ang_sl],
            vec![false; n_ang_sl],
            ang_zl,
            1e-2,
        );

        // Reactive reserves
        let (prod_qru, prod_qrd, cons_qru, cons_qrd, zone_qsf) = if ext.q_res.active {
            let p_up_fixed: Vec<bool> = ext.q_res.prod_up_ub.iter().map(|&u| u <= 1e-12).collect();
            let p_dn_fixed: Vec<bool> = ext.q_res.prod_dn_ub.iter().map(|&u| u <= 1e-12).collect();
            let c_up_fixed: Vec<bool> = ext.q_res.cons_up_ub.iter().map(|&u| u <= 1e-12).collect();
            let c_dn_fixed: Vec<bool> = ext.q_res.cons_dn_ub.iter().map(|&u| u <= 1e-12).collect();
            let p_up_init: Vec<f64> = ext.q_res.prod_up_ub.iter().map(|&u| 0.05 * u).collect();
            let p_dn_init: Vec<f64> = ext.q_res.prod_dn_ub.iter().map(|&u| 0.05 * u).collect();
            let c_up_init: Vec<f64> = ext.q_res.cons_up_ub.iter().map(|&u| 0.05 * u).collect();
            let c_dn_init: Vec<f64> = ext.q_res.cons_dn_ub.iter().map(|&u| 0.05 * u).collect();
            let n_z = ext.q_res.zones.len();
            let sf_init: Vec<f64> = ext
                .q_res
                .zones
                .iter()
                .map(|z| {
                    let zl = (z.sf_cost * obj_scale + 1.0).max(1.0);
                    (1.0 / zl).clamp(1e-4, 0.1)
                })
                .collect();
            let mut zsf = BoxVec::new_initialized(
                vec![0.0; n_z],
                vec![f64::INFINITY; n_z],
                &sf_init,
                vec![false; n_z],
                1.0,
                0.0,
            );
            for (i, z) in ext.q_res.zones.iter().enumerate() {
                zsf.zl[i] = (z.sf_cost * obj_scale + 1.0).max(1.0);
            }
            (
                BoxVec::new_initialized(
                    vec![0.0; n_gen],
                    ext.q_res.prod_up_ub.clone(),
                    &p_up_init,
                    p_up_fixed,
                    1.0,
                    1.0,
                ),
                BoxVec::new_initialized(
                    vec![0.0; n_gen],
                    ext.q_res.prod_dn_ub.clone(),
                    &p_dn_init,
                    p_dn_fixed,
                    1.0,
                    1.0,
                ),
                BoxVec::new_initialized(
                    vec![0.0; n_dl],
                    ext.q_res.cons_up_ub.clone(),
                    &c_up_init,
                    c_up_fixed,
                    1.0,
                    1.0,
                ),
                BoxVec::new_initialized(
                    vec![0.0; n_dl],
                    ext.q_res.cons_dn_ub.clone(),
                    &c_dn_init,
                    c_dn_fixed,
                    1.0,
                    1.0,
                ),
                zsf,
            )
        } else {
            (
                BoxVec::default(),
                BoxVec::default(),
                BoxVec::default(),
                BoxVec::default(),
                BoxVec::default(),
            )
        };

        // Explicit DC-grid HVDC
        let (hvdc_vdc, hvdc_pconv, hvdc_qconv, hvdc_iconv, n_dc_bus, n_conv) =
            if let Some(h) = &ext.hvdc_dc {
                let nd = h.data.n_dc_bus;
                let nc = h.data.n_conv;
                let vdc_lo: Vec<f64> = h.data.vdc_bounds.iter().map(|&(l, _)| l).collect();
                let vdc_hi: Vec<f64> = h.data.vdc_bounds.iter().map(|&(_, u)| u).collect();
                let vdc_fixed: Vec<bool> = (0..nd)
                    .map(|d| (vdc_hi[d] - vdc_lo[d]).abs() <= 1e-12)
                    .collect();
                let vdc_init = vec![1.0; nd];

                let p_lo: Vec<f64> = h.data.converters.iter().map(|c| c.p_min_pu).collect();
                let p_hi: Vec<f64> = h.data.converters.iter().map(|c| c.p_max_pu).collect();
                let p_fixed: Vec<bool> = (0..nc)
                    .map(|k| (p_hi[k] - p_lo[k]).abs() <= 1e-12)
                    .collect();
                let p_init: Vec<f64> = h.data.converters.iter().map(|c| c.p_dc_set_pu).collect();

                let q_lo: Vec<f64> = h.data.converters.iter().map(|c| c.q_min_pu).collect();
                let q_hi: Vec<f64> = h.data.converters.iter().map(|c| c.q_max_pu).collect();
                let q_fixed: Vec<bool> = (0..nc)
                    .map(|k| (q_hi[k] - q_lo[k]).abs() <= 1e-12)
                    .collect();
                let q_init: Vec<f64> = h.data.converters.iter().map(|c| c.q_ac_set_pu).collect();

                let i_lo = vec![0.0; nc];
                let i_hi = h.iconv_ub.clone();
                let i_fixed: Vec<bool> = (0..nc)
                    .map(|k| (i_hi[k] - i_lo[k]).abs() <= 1e-12)
                    .collect();
                let i_init: Vec<f64> = h
                    .data
                    .converters
                    .iter()
                    .enumerate()
                    .map(|(k, c)| {
                        let p0 = push_interior_ext(p_init[k], p_lo[k], p_hi[k]);
                        let q0 = push_interior_ext(q_init[k], q_lo[k], q_hi[k]);
                        let v0 = vm[c.ac_bus_idx].max(0.5);
                        ((p0 * p0 + q0 * q0).sqrt() / v0).max(0.05)
                    })
                    .collect();

                (
                    BoxVec::new_initialized(vdc_lo, vdc_hi, &vdc_init, vdc_fixed, 1.0, 1.0),
                    BoxVec::new_initialized(p_lo, p_hi, &p_init, p_fixed, 1.0, 1.0),
                    BoxVec::new_initialized(q_lo, q_hi, &q_init, q_fixed, 1.0, 1.0),
                    BoxVec::new_initialized(i_lo, i_hi, &i_init, i_fixed, 1.0, 1.0),
                    nd,
                    nc,
                )
            } else {
                (
                    BoxVec::default(),
                    BoxVec::default(),
                    BoxVec::default(),
                    BoxVec::default(),
                    0,
                    0,
                )
            };

        Self {
            bctrl,
            svc,
            hvdc_p2p,
            vm_sl_hi,
            vm_sl_lo,
            vm_ineq_hi: IneqVec::init_from_c(vec![0.0; n_vm_sl]),
            vm_ineq_lo: IneqVec::init_from_c(vec![0.0; n_vm_sl]),
            ang_sl_hi,
            ang_sl_lo,
            fg_hi: IneqVec::init_from_c(vec![0.0; ext.flowgates.len()]),
            fg_lo: IneqVec::init_from_c(vec![0.0; ext.flowgates.len()]),
            cuts: IneqVec::init_from_c(vec![0.0; ext.benders_cuts.len()]),
            prod_qru,
            prod_qrd,
            cons_qru,
            cons_qrd,
            zone_qsf,
            zone_ineq: IneqVec::init_from_c(vec![0.0; ext.q_res.zones.len()]),
            hvdc_vdc,
            hvdc_pconv,
            hvdc_qconv,
            hvdc_iconv,
            hvdc_lam_kcl: vec![0.0; n_dc_bus],
            hvdc_lam_ieq: vec![0.0; n_conv],
            hvdc_lam_dcctrl: vec![0.0; n_conv],
            hvdc_lam_acctrl: vec![0.0; n_conv],
            hvdc_res_kcl: vec![0.0; n_dc_bus],
            hvdc_res_ieq: vec![0.0; n_conv],
            hvdc_res_dcctrl: vec![0.0; n_conv],
            hvdc_res_acctrl: vec![0.0; n_conv],
        }
    }

    pub(crate) fn init_ineq_slacks_from_eval(&mut self) {
        for iv in [
            &mut self.vm_ineq_hi,
            &mut self.vm_ineq_lo,
            &mut self.fg_hi,
            &mut self.fg_lo,
            &mut self.cuts,
            &mut self.zone_ineq,
        ] {
            for i in 0..iv.c.len() {
                iv.s[i] = (-iv.c[i]).max(1.0);
                iv.nu[i] = (1.0 / iv.s[i]).clamp(1e-2, 1.0);
            }
        }
    }

    pub(crate) fn n_compl(&self) -> usize {
        self.bctrl.n_compl()
            + self.svc.n_compl()
            + self.hvdc_p2p.n_compl()
            + self.vm_sl_hi.n_compl()
            + self.vm_sl_lo.n_compl()
            + self.vm_ineq_hi.len()
            + self.vm_ineq_lo.len()
            + self.ang_sl_hi.n_compl()
            + self.ang_sl_lo.n_compl()
            + self.fg_hi.len()
            + self.fg_lo.len()
            + self.cuts.len()
            + self.prod_qru.n_compl()
            + self.prod_qrd.n_compl()
            + self.cons_qru.n_compl()
            + self.cons_qrd.n_compl()
            + self.zone_qsf.n_compl()
            + self.zone_ineq.len()
            + self.hvdc_vdc.n_compl()
            + self.hvdc_pconv.n_compl()
            + self.hvdc_qconv.n_compl()
            + self.hvdc_iconv.n_compl()
    }

    pub(crate) fn accum_sigma_and_metrics(
        &mut self,
        compl_sum: &mut f64,
        max_compl: &mut f64,
        mult_sum: &mut f64,
        mult_cnt: &mut usize,
        inf_pr: &mut f64,
    ) {
        for bv in [
            &mut self.bctrl,
            &mut self.svc,
            &mut self.hvdc_p2p,
            &mut self.vm_sl_hi,
            &mut self.vm_sl_lo,
            &mut self.ang_sl_hi,
            &mut self.ang_sl_lo,
            &mut self.prod_qru,
            &mut self.prod_qrd,
            &mut self.cons_qru,
            &mut self.cons_qrd,
            &mut self.zone_qsf,
            &mut self.hvdc_vdc,
            &mut self.hvdc_pconv,
            &mut self.hvdc_qconv,
            &mut self.hvdc_iconv,
        ] {
            bv.accum_sigma(compl_sum, max_compl);
            bv.accum_mult_sum(mult_sum, mult_cnt);
        }
        for iv in [
            &self.vm_ineq_hi,
            &self.vm_ineq_lo,
            &self.fg_hi,
            &self.fg_lo,
            &self.cuts,
            &self.zone_ineq,
        ] {
            iv.accum_compl_and_primal(compl_sum, max_compl, mult_sum, mult_cnt, inf_pr);
        }
        for &l in self
            .hvdc_lam_kcl
            .iter()
            .chain(self.hvdc_lam_ieq.iter())
            .chain(self.hvdc_lam_dcctrl.iter())
            .chain(self.hvdc_lam_acctrl.iter())
        {
            *mult_sum += l.abs();
            *mult_cnt += 1;
        }
        for &r in self
            .hvdc_res_kcl
            .iter()
            .chain(self.hvdc_res_ieq.iter())
            .chain(self.hvdc_res_dcctrl.iter())
            .chain(self.hvdc_res_acctrl.iter())
        {
            *inf_pr = inf_pr.max(r.abs());
        }
    }

    pub(crate) fn accum_dual_inf(&self, inf_du: &mut f64) {
        for bv in [
            &self.bctrl,
            &self.svc,
            &self.hvdc_p2p,
            &self.vm_sl_hi,
            &self.vm_sl_lo,
            &self.ang_sl_hi,
            &self.ang_sl_lo,
            &self.prod_qru,
            &self.prod_qrd,
            &self.cons_qru,
            &self.cons_qrd,
            &self.zone_qsf,
            &self.hvdc_vdc,
            &self.hvdc_pconv,
            &self.hvdc_qconv,
            &self.hvdc_iconv,
        ] {
            bv.accum_dual_inf(inf_du);
        }
    }

    pub(crate) fn max_step(&self, step: &ExtStep, tau: f64, alpha_p: &mut f64, alpha_d: &mut f64) {
        self.bctrl.max_step(&step.bctrl, tau, alpha_p, alpha_d);
        self.svc.max_step(&step.svc, tau, alpha_p, alpha_d);
        self.hvdc_p2p
            .max_step(&step.hvdc_p2p, tau, alpha_p, alpha_d);
        self.vm_sl_hi
            .max_step(&step.vm_sl_hi, tau, alpha_p, alpha_d);
        self.vm_sl_lo
            .max_step(&step.vm_sl_lo, tau, alpha_p, alpha_d);
        self.vm_ineq_hi
            .max_step(&step.vm_ineq_hi, tau, alpha_p, alpha_d);
        self.vm_ineq_lo
            .max_step(&step.vm_ineq_lo, tau, alpha_p, alpha_d);
        self.ang_sl_hi
            .max_step(&step.ang_sl_hi, tau, alpha_p, alpha_d);
        self.ang_sl_lo
            .max_step(&step.ang_sl_lo, tau, alpha_p, alpha_d);
        self.fg_hi.max_step(&step.fg_hi, tau, alpha_p, alpha_d);
        self.fg_lo.max_step(&step.fg_lo, tau, alpha_p, alpha_d);
        self.cuts.max_step(&step.cuts, tau, alpha_p, alpha_d);
        self.prod_qru
            .max_step(&step.prod_qru, tau, alpha_p, alpha_d);
        self.prod_qrd
            .max_step(&step.prod_qrd, tau, alpha_p, alpha_d);
        self.cons_qru
            .max_step(&step.cons_qru, tau, alpha_p, alpha_d);
        self.cons_qrd
            .max_step(&step.cons_qrd, tau, alpha_p, alpha_d);
        self.zone_qsf
            .max_step(&step.zone_qsf, tau, alpha_p, alpha_d);
        self.zone_ineq
            .max_step(&step.zone_ineq, tau, alpha_p, alpha_d);
        self.hvdc_vdc
            .max_step(&step.hvdc_vdc, tau, alpha_p, alpha_d);
        self.hvdc_pconv
            .max_step(&step.hvdc_pconv, tau, alpha_p, alpha_d);
        self.hvdc_qconv
            .max_step(&step.hvdc_qconv, tau, alpha_p, alpha_d);
        self.hvdc_iconv
            .max_step(&step.hvdc_iconv, tau, alpha_p, alpha_d);
    }

    pub(crate) fn barrier_phi(&self, mu_f: f64) -> f64 {
        self.bctrl.barrier_phi(mu_f)
            + self.svc.barrier_phi(mu_f)
            + self.hvdc_p2p.barrier_phi(mu_f)
            + self.vm_sl_hi.barrier_phi(mu_f)
            + self.vm_sl_lo.barrier_phi(mu_f)
            + self.vm_ineq_hi.barrier_phi(mu_f)
            + self.vm_ineq_lo.barrier_phi(mu_f)
            + self.ang_sl_hi.barrier_phi(mu_f)
            + self.ang_sl_lo.barrier_phi(mu_f)
            + self.fg_hi.barrier_phi(mu_f)
            + self.fg_lo.barrier_phi(mu_f)
            + self.cuts.barrier_phi(mu_f)
            + self.prod_qru.barrier_phi(mu_f)
            + self.prod_qrd.barrier_phi(mu_f)
            + self.cons_qru.barrier_phi(mu_f)
            + self.cons_qrd.barrier_phi(mu_f)
            + self.zone_qsf.barrier_phi(mu_f)
            + self.zone_ineq.barrier_phi(mu_f)
            + self.hvdc_vdc.barrier_phi(mu_f)
            + self.hvdc_pconv.barrier_phi(mu_f)
            + self.hvdc_qconv.barrier_phi(mu_f)
            + self.hvdc_iconv.barrier_phi(mu_f)
    }

    pub(crate) fn barrier_phi_trial(&self, step: &ExtStep, alpha: f64, mu_f: f64) -> f64 {
        self.bctrl.barrier_phi_trial(&step.bctrl, alpha, mu_f)
            + self.svc.barrier_phi_trial(&step.svc, alpha, mu_f)
            + self.hvdc_p2p.barrier_phi_trial(&step.hvdc_p2p, alpha, mu_f)
            + self.vm_sl_hi.barrier_phi_trial(&step.vm_sl_hi, alpha, mu_f)
            + self.vm_sl_lo.barrier_phi_trial(&step.vm_sl_lo, alpha, mu_f)
            + self
                .vm_ineq_hi
                .barrier_phi_trial(&step.vm_ineq_hi, alpha, mu_f)
            + self
                .vm_ineq_lo
                .barrier_phi_trial(&step.vm_ineq_lo, alpha, mu_f)
            + self
                .ang_sl_hi
                .barrier_phi_trial(&step.ang_sl_hi, alpha, mu_f)
            + self
                .ang_sl_lo
                .barrier_phi_trial(&step.ang_sl_lo, alpha, mu_f)
            + self.fg_hi.barrier_phi_trial(&step.fg_hi, alpha, mu_f)
            + self.fg_lo.barrier_phi_trial(&step.fg_lo, alpha, mu_f)
            + self.cuts.barrier_phi_trial(&step.cuts, alpha, mu_f)
            + self.prod_qru.barrier_phi_trial(&step.prod_qru, alpha, mu_f)
            + self.prod_qrd.barrier_phi_trial(&step.prod_qrd, alpha, mu_f)
            + self.cons_qru.barrier_phi_trial(&step.cons_qru, alpha, mu_f)
            + self.cons_qrd.barrier_phi_trial(&step.cons_qrd, alpha, mu_f)
            + self.zone_qsf.barrier_phi_trial(&step.zone_qsf, alpha, mu_f)
            + self
                .zone_ineq
                .barrier_phi_trial(&step.zone_ineq, alpha, mu_f)
            + self.hvdc_vdc.barrier_phi_trial(&step.hvdc_vdc, alpha, mu_f)
            + self
                .hvdc_pconv
                .barrier_phi_trial(&step.hvdc_pconv, alpha, mu_f)
            + self
                .hvdc_qconv
                .barrier_phi_trial(&step.hvdc_qconv, alpha, mu_f)
            + self
                .hvdc_iconv
                .barrier_phi_trial(&step.hvdc_iconv, alpha, mu_f)
    }

    pub(crate) fn theta_l1(&self) -> f64 {
        let mut th = 0.0;
        for iv in [
            &self.vm_ineq_hi,
            &self.vm_ineq_lo,
            &self.fg_hi,
            &self.fg_lo,
            &self.cuts,
            &self.zone_ineq,
        ] {
            for i in 0..iv.c.len() {
                th += (iv.c[i] + iv.s[i]).abs();
            }
        }
        for &r in self
            .hvdc_res_kcl
            .iter()
            .chain(self.hvdc_res_ieq.iter())
            .chain(self.hvdc_res_dcctrl.iter())
            .chain(self.hvdc_res_acctrl.iter())
        {
            th += r.abs();
        }
        th
    }

    pub(crate) fn apply_step(&mut self, step: &ExtStep, alpha_p: f64, alpha_d: f64) {
        self.bctrl.apply_step(&step.bctrl, alpha_p, alpha_d);
        self.svc.apply_step(&step.svc, alpha_p, alpha_d);
        self.hvdc_p2p.apply_step(&step.hvdc_p2p, alpha_p, alpha_d);
        self.vm_sl_hi.apply_step(&step.vm_sl_hi, alpha_p, alpha_d);
        self.vm_sl_lo.apply_step(&step.vm_sl_lo, alpha_p, alpha_d);
        self.vm_ineq_hi
            .apply_step(&step.vm_ineq_hi, alpha_p, alpha_d);
        self.vm_ineq_lo
            .apply_step(&step.vm_ineq_lo, alpha_p, alpha_d);
        self.ang_sl_hi.apply_step(&step.ang_sl_hi, alpha_p, alpha_d);
        self.ang_sl_lo.apply_step(&step.ang_sl_lo, alpha_p, alpha_d);
        self.fg_hi.apply_step(&step.fg_hi, alpha_p, alpha_d);
        self.fg_lo.apply_step(&step.fg_lo, alpha_p, alpha_d);
        self.cuts.apply_step(&step.cuts, alpha_p, alpha_d);
        self.prod_qru.apply_step(&step.prod_qru, alpha_p, alpha_d);
        self.prod_qrd.apply_step(&step.prod_qrd, alpha_p, alpha_d);
        self.cons_qru.apply_step(&step.cons_qru, alpha_p, alpha_d);
        self.cons_qrd.apply_step(&step.cons_qrd, alpha_p, alpha_d);
        self.zone_qsf.apply_step(&step.zone_qsf, alpha_p, alpha_d);
        self.zone_ineq.apply_step(&step.zone_ineq, alpha_p, alpha_d);
        self.hvdc_vdc.apply_step(&step.hvdc_vdc, alpha_p, alpha_d);
        self.hvdc_pconv
            .apply_step(&step.hvdc_pconv, alpha_p, alpha_d);
        self.hvdc_qconv
            .apply_step(&step.hvdc_qconv, alpha_p, alpha_d);
        self.hvdc_iconv
            .apply_step(&step.hvdc_iconv, alpha_p, alpha_d);
        for d in 0..self.hvdc_lam_kcl.len() {
            self.hvdc_lam_kcl[d] += alpha_d * step.hvdc_dlam_kcl[d];
        }
        for k in 0..self.hvdc_lam_ieq.len() {
            self.hvdc_lam_ieq[k] += alpha_d * step.hvdc_dlam_ieq[k];
            self.hvdc_lam_dcctrl[k] += alpha_d * step.hvdc_dlam_dcctrl[k];
            self.hvdc_lam_acctrl[k] += alpha_d * step.hvdc_dlam_acctrl[k];
        }
    }

    pub(crate) fn safeguard(&mut self, mu_guard: f64) {
        self.bctrl.safeguard(mu_guard);
        self.svc.safeguard(mu_guard);
        self.hvdc_p2p.safeguard(mu_guard);
        self.vm_sl_hi.safeguard(mu_guard);
        self.vm_sl_lo.safeguard(mu_guard);
        self.vm_ineq_hi.safeguard(mu_guard);
        self.vm_ineq_lo.safeguard(mu_guard);
        self.ang_sl_hi.safeguard(mu_guard);
        self.ang_sl_lo.safeguard(mu_guard);
        self.fg_hi.safeguard(mu_guard);
        self.fg_lo.safeguard(mu_guard);
        self.cuts.safeguard(mu_guard);
        self.prod_qru.safeguard(mu_guard);
        self.prod_qrd.safeguard(mu_guard);
        self.cons_qru.safeguard(mu_guard);
        self.cons_qrd.safeguard(mu_guard);
        self.zone_qsf.safeguard(mu_guard);
        self.zone_ineq.safeguard(mu_guard);
        self.hvdc_vdc.safeguard(mu_guard);
        self.hvdc_pconv.safeguard(mu_guard);
        self.hvdc_qconv.safeguard(mu_guard);
        self.hvdc_iconv.safeguard(mu_guard);
    }

    /// Compute extension contribution to scaled objective at trial step `alpha`.
    pub(crate) fn eval_obj_scaled_trial(
        &self,
        ext: &AcIpmExtensions,
        step: Option<&ExtStep>,
        alpha: f64,
        obj_scale: f64,
    ) -> f64 {
        let mut obj = 0.0;
        let val = |bv: &BoxVec, bs: Option<&BoxStep>, i: usize| -> f64 {
            bv.x[i] + bs.map_or(0.0, |s| alpha * s.dx[i])
        };
        if ext.has_vm_slacks() {
            let c_s = ext.vm_slack_penalty * obj_scale;
            for i in 0..self.vm_sl_hi.len() {
                obj += c_s
                    * (val(&self.vm_sl_hi, step.map(|s| &s.vm_sl_hi), i)
                        + val(&self.vm_sl_lo, step.map(|s| &s.vm_sl_lo), i));
            }
        }
        if ext.ang_slack_penalty > 0.0 && self.ang_sl_hi.len() > 0 {
            let c_s = ext.ang_slack_penalty * obj_scale;
            for i in 0..self.ang_sl_hi.len() {
                obj += c_s
                    * (val(&self.ang_sl_hi, step.map(|s| &s.ang_sl_hi), i)
                        + val(&self.ang_sl_lo, step.map(|s| &s.ang_sl_lo), i));
            }
        }
        if ext.q_res.active {
            for j in 0..self.prod_qru.len() {
                let cu = ext.q_res.prod_up_cost[j] * obj_scale;
                let cd = ext.q_res.prod_dn_cost[j] * obj_scale;
                if cu != 0.0 {
                    obj += cu * val(&self.prod_qru, step.map(|s| &s.prod_qru), j);
                }
                if cd != 0.0 {
                    obj += cd * val(&self.prod_qrd, step.map(|s| &s.prod_qrd), j);
                }
            }
            for k in 0..self.cons_qru.len() {
                let cu = ext.q_res.cons_up_cost[k] * obj_scale;
                let cd = ext.q_res.cons_dn_cost[k] * obj_scale;
                if cu != 0.0 {
                    obj += cu * val(&self.cons_qru, step.map(|s| &s.cons_qru), k);
                }
                if cd != 0.0 {
                    obj += cd * val(&self.cons_qrd, step.map(|s| &s.cons_qrd), k);
                }
            }
            for (z_idx, z) in ext.q_res.zones.iter().enumerate() {
                let cs = z.sf_cost * obj_scale;
                if cs != 0.0 {
                    obj += cs * val(&self.zone_qsf, step.map(|s| &s.zone_qsf), z_idx);
                }
            }
        }
        obj
    }

    pub(crate) fn trial_compl(&self, step: &ExtStep, ap: f64, ad: f64) -> f64 {
        let mut sum = 0.0;
        let add_box = |sum: &mut f64, bv: &BoxVec, bs: &BoxStep| {
            for i in 0..bv.len() {
                if bv.fixed[i] {
                    continue;
                }
                let dl = (bv.x[i] - bv.lo[i] + ap * bs.dx[i]).max(0.0);
                let zln = (bv.zl[i] + ad * bs.dzl[i]).max(0.0);
                *sum += dl * zln;
                if bv.hi[i].is_finite() {
                    let du = (bv.hi[i] - bv.x[i] - ap * bs.dx[i]).max(0.0);
                    let zun = (bv.zu[i] + ad * bs.dzu[i]).max(0.0);
                    *sum += du * zun;
                }
            }
        };
        let add_ineq = |sum: &mut f64, iv: &IneqVec, st: &IneqStep| {
            for i in 0..iv.len() {
                let s = (iv.s[i] + ap * st.ds[i]).max(0.0);
                let z = (iv.nu[i] + ad * st.dnu[i]).max(0.0);
                *sum += s * z;
            }
        };
        add_box(&mut sum, &self.bctrl, &step.bctrl);
        add_box(&mut sum, &self.svc, &step.svc);
        add_box(&mut sum, &self.hvdc_p2p, &step.hvdc_p2p);
        add_box(&mut sum, &self.vm_sl_hi, &step.vm_sl_hi);
        add_box(&mut sum, &self.vm_sl_lo, &step.vm_sl_lo);
        add_box(&mut sum, &self.ang_sl_hi, &step.ang_sl_hi);
        add_box(&mut sum, &self.ang_sl_lo, &step.ang_sl_lo);
        add_box(&mut sum, &self.prod_qru, &step.prod_qru);
        add_box(&mut sum, &self.prod_qrd, &step.prod_qrd);
        add_box(&mut sum, &self.cons_qru, &step.cons_qru);
        add_box(&mut sum, &self.cons_qrd, &step.cons_qrd);
        add_box(&mut sum, &self.zone_qsf, &step.zone_qsf);
        add_box(&mut sum, &self.hvdc_vdc, &step.hvdc_vdc);
        add_box(&mut sum, &self.hvdc_pconv, &step.hvdc_pconv);
        add_box(&mut sum, &self.hvdc_qconv, &step.hvdc_qconv);
        add_box(&mut sum, &self.hvdc_iconv, &step.hvdc_iconv);
        add_ineq(&mut sum, &self.vm_ineq_hi, &step.vm_ineq_hi);
        add_ineq(&mut sum, &self.vm_ineq_lo, &step.vm_ineq_lo);
        add_ineq(&mut sum, &self.fg_hi, &step.fg_hi);
        add_ineq(&mut sum, &self.fg_lo, &step.fg_lo);
        add_ineq(&mut sum, &self.cuts, &step.cuts);
        add_ineq(&mut sum, &self.zone_ineq, &step.zone_ineq);
        sum
    }
}

/// Borrowed view of all extension primal vectors (for constraint evaluation).
#[derive(Copy, Clone)]
pub(crate) struct ExtPrimalView<'a> {
    pub(crate) bctrl: &'a [f64],
    pub(crate) svc: &'a [f64],
    pub(crate) hvdc_p2p: &'a [f64],
    pub(crate) vm_sl_hi: &'a [f64],
    pub(crate) vm_sl_lo: &'a [f64],
    pub(crate) ang_sl_hi: &'a [f64],
    pub(crate) ang_sl_lo: &'a [f64],
    pub(crate) prod_qru: &'a [f64],
    pub(crate) prod_qrd: &'a [f64],
    pub(crate) cons_qru: &'a [f64],
    pub(crate) cons_qrd: &'a [f64],
    pub(crate) zone_qsf: &'a [f64],
    pub(crate) hvdc_vdc: &'a [f64],
    pub(crate) hvdc_pconv: &'a [f64],
    pub(crate) hvdc_qconv: &'a [f64],
    pub(crate) hvdc_iconv: &'a [f64],
}

/// Borrowed mutable outputs for all extension constraint residuals.
pub(crate) struct ExtEvalOut<'a> {
    pub(crate) vm_c_hi: &'a mut [f64],
    pub(crate) vm_c_lo: &'a mut [f64],
    pub(crate) fg_c_hi: &'a mut [f64],
    pub(crate) fg_c_lo: &'a mut [f64],
    pub(crate) cuts_c: &'a mut [f64],
    pub(crate) zone_c: &'a mut [f64],
    pub(crate) hvdc_res_kcl: &'a mut [f64],
    pub(crate) hvdc_res_ieq: &'a mut [f64],
    pub(crate) hvdc_res_dcctrl: &'a mut [f64],
    pub(crate) hvdc_res_acctrl: &'a mut [f64],
}

impl ExtState {
    pub(crate) fn eval_into_self_views(&mut self) -> (ExtPrimalView<'_>, ExtEvalOut<'_>) {
        (
            ExtPrimalView {
                bctrl: &self.bctrl.x,
                svc: &self.svc.x,
                hvdc_p2p: &self.hvdc_p2p.x,
                vm_sl_hi: &self.vm_sl_hi.x,
                vm_sl_lo: &self.vm_sl_lo.x,
                ang_sl_hi: &self.ang_sl_hi.x,
                ang_sl_lo: &self.ang_sl_lo.x,
                prod_qru: &self.prod_qru.x,
                prod_qrd: &self.prod_qrd.x,
                cons_qru: &self.cons_qru.x,
                cons_qrd: &self.cons_qrd.x,
                zone_qsf: &self.zone_qsf.x,
                hvdc_vdc: &self.hvdc_vdc.x,
                hvdc_pconv: &self.hvdc_pconv.x,
                hvdc_qconv: &self.hvdc_qconv.x,
                hvdc_iconv: &self.hvdc_iconv.x,
            },
            ExtEvalOut {
                vm_c_hi: &mut self.vm_ineq_hi.c,
                vm_c_lo: &mut self.vm_ineq_lo.c,
                fg_c_hi: &mut self.fg_hi.c,
                fg_c_lo: &mut self.fg_lo.c,
                cuts_c: &mut self.cuts.c,
                zone_c: &mut self.zone_ineq.c,
                hvdc_res_kcl: &mut self.hvdc_res_kcl,
                hvdc_res_ieq: &mut self.hvdc_res_ieq,
                hvdc_res_dcctrl: &mut self.hvdc_res_dcctrl,
                hvdc_res_acctrl: &mut self.hvdc_res_acctrl,
            },
        )
    }
}

/// Reusable line-search trial buffers for extensions (zero-sized when unused).
pub(crate) struct ExtTrialBufs {
    pub(crate) bctrl: Vec<f64>,
    pub(crate) svc: Vec<f64>,
    pub(crate) hvdc_p2p: Vec<f64>,
    pub(crate) vm_sl_hi: Vec<f64>,
    pub(crate) vm_sl_lo: Vec<f64>,
    pub(crate) ang_sl_hi: Vec<f64>,
    pub(crate) ang_sl_lo: Vec<f64>,
    pub(crate) prod_qru: Vec<f64>,
    pub(crate) prod_qrd: Vec<f64>,
    pub(crate) cons_qru: Vec<f64>,
    pub(crate) cons_qrd: Vec<f64>,
    pub(crate) zone_qsf: Vec<f64>,
    pub(crate) hvdc_vdc: Vec<f64>,
    pub(crate) hvdc_pconv: Vec<f64>,
    pub(crate) hvdc_qconv: Vec<f64>,
    pub(crate) hvdc_iconv: Vec<f64>,
    pub(crate) vm_c_hi: Vec<f64>,
    pub(crate) vm_c_lo: Vec<f64>,
    pub(crate) fg_c_hi: Vec<f64>,
    pub(crate) fg_c_lo: Vec<f64>,
    pub(crate) cuts_c: Vec<f64>,
    pub(crate) zone_c: Vec<f64>,
    pub(crate) hvdc_res_kcl: Vec<f64>,
    pub(crate) hvdc_res_ieq: Vec<f64>,
    pub(crate) hvdc_res_dcctrl: Vec<f64>,
    pub(crate) hvdc_res_acctrl: Vec<f64>,
}

impl ExtTrialBufs {
    pub(crate) fn new(state: &ExtState) -> Self {
        Self {
            bctrl: vec![0.0; state.bctrl.len()],
            svc: vec![0.0; state.svc.len()],
            hvdc_p2p: vec![0.0; state.hvdc_p2p.len()],
            vm_sl_hi: vec![0.0; state.vm_sl_hi.len()],
            vm_sl_lo: vec![0.0; state.vm_sl_lo.len()],
            ang_sl_hi: vec![0.0; state.ang_sl_hi.len()],
            ang_sl_lo: vec![0.0; state.ang_sl_lo.len()],
            prod_qru: vec![0.0; state.prod_qru.len()],
            prod_qrd: vec![0.0; state.prod_qrd.len()],
            cons_qru: vec![0.0; state.cons_qru.len()],
            cons_qrd: vec![0.0; state.cons_qrd.len()],
            zone_qsf: vec![0.0; state.zone_qsf.len()],
            hvdc_vdc: vec![0.0; state.hvdc_vdc.len()],
            hvdc_pconv: vec![0.0; state.hvdc_pconv.len()],
            hvdc_qconv: vec![0.0; state.hvdc_qconv.len()],
            hvdc_iconv: vec![0.0; state.hvdc_iconv.len()],
            vm_c_hi: vec![0.0; state.vm_ineq_hi.len()],
            vm_c_lo: vec![0.0; state.vm_ineq_lo.len()],
            fg_c_hi: vec![0.0; state.fg_hi.len()],
            fg_c_lo: vec![0.0; state.fg_lo.len()],
            cuts_c: vec![0.0; state.cuts.len()],
            zone_c: vec![0.0; state.zone_ineq.len()],
            hvdc_res_kcl: vec![0.0; state.hvdc_res_kcl.len()],
            hvdc_res_ieq: vec![0.0; state.hvdc_res_ieq.len()],
            hvdc_res_dcctrl: vec![0.0; state.hvdc_res_dcctrl.len()],
            hvdc_res_acctrl: vec![0.0; state.hvdc_res_acctrl.len()],
        }
    }

    pub(crate) fn fill_trial(&mut self, state: &ExtState, step: &ExtStep, alpha: f64) {
        let axpy = |dst: &mut [f64], bv: &BoxVec, bs: &BoxStep| {
            for (i, d) in dst.iter_mut().enumerate() {
                *d = bv.x[i] + alpha * bs.dx[i];
            }
        };
        axpy(&mut self.bctrl, &state.bctrl, &step.bctrl);
        axpy(&mut self.svc, &state.svc, &step.svc);
        axpy(&mut self.hvdc_p2p, &state.hvdc_p2p, &step.hvdc_p2p);
        axpy(&mut self.vm_sl_hi, &state.vm_sl_hi, &step.vm_sl_hi);
        axpy(&mut self.vm_sl_lo, &state.vm_sl_lo, &step.vm_sl_lo);
        axpy(&mut self.ang_sl_hi, &state.ang_sl_hi, &step.ang_sl_hi);
        axpy(&mut self.ang_sl_lo, &state.ang_sl_lo, &step.ang_sl_lo);
        axpy(&mut self.prod_qru, &state.prod_qru, &step.prod_qru);
        axpy(&mut self.prod_qrd, &state.prod_qrd, &step.prod_qrd);
        axpy(&mut self.cons_qru, &state.cons_qru, &step.cons_qru);
        axpy(&mut self.cons_qrd, &state.cons_qrd, &step.cons_qrd);
        axpy(&mut self.zone_qsf, &state.zone_qsf, &step.zone_qsf);
        axpy(&mut self.hvdc_vdc, &state.hvdc_vdc, &step.hvdc_vdc);
        axpy(&mut self.hvdc_pconv, &state.hvdc_pconv, &step.hvdc_pconv);
        axpy(&mut self.hvdc_qconv, &state.hvdc_qconv, &step.hvdc_qconv);
        axpy(&mut self.hvdc_iconv, &state.hvdc_iconv, &step.hvdc_iconv);
    }

    pub(crate) fn views(&mut self) -> (ExtPrimalView<'_>, ExtEvalOut<'_>) {
        (
            ExtPrimalView {
                bctrl: &self.bctrl,
                svc: &self.svc,
                hvdc_p2p: &self.hvdc_p2p,
                vm_sl_hi: &self.vm_sl_hi,
                vm_sl_lo: &self.vm_sl_lo,
                ang_sl_hi: &self.ang_sl_hi,
                ang_sl_lo: &self.ang_sl_lo,
                prod_qru: &self.prod_qru,
                prod_qrd: &self.prod_qrd,
                cons_qru: &self.cons_qru,
                cons_qrd: &self.cons_qrd,
                zone_qsf: &self.zone_qsf,
                hvdc_vdc: &self.hvdc_vdc,
                hvdc_pconv: &self.hvdc_pconv,
                hvdc_qconv: &self.hvdc_qconv,
                hvdc_iconv: &self.hvdc_iconv,
            },
            ExtEvalOut {
                vm_c_hi: &mut self.vm_c_hi,
                vm_c_lo: &mut self.vm_c_lo,
                fg_c_hi: &mut self.fg_c_hi,
                fg_c_lo: &mut self.fg_c_lo,
                cuts_c: &mut self.cuts_c,
                zone_c: &mut self.zone_c,
                hvdc_res_kcl: &mut self.hvdc_res_kcl,
                hvdc_res_ieq: &mut self.hvdc_res_ieq,
                hvdc_res_dcctrl: &mut self.hvdc_res_dcctrl,
                hvdc_res_acctrl: &mut self.hvdc_res_acctrl,
            },
        )
    }

    pub(crate) fn theta_l1_trial(&self, state: &ExtState, step: &ExtStep, alpha: f64) -> f64 {
        let mut th = 0.0;
        let add_iv = |th: &mut f64, c_try: &[f64], iv: &IneqVec, st: &IneqStep| {
            for (i, &ct) in c_try.iter().enumerate() {
                *th += (ct + iv.s[i] + alpha * st.ds[i]).abs();
            }
        };
        add_iv(&mut th, &self.vm_c_hi, &state.vm_ineq_hi, &step.vm_ineq_hi);
        add_iv(&mut th, &self.vm_c_lo, &state.vm_ineq_lo, &step.vm_ineq_lo);
        add_iv(&mut th, &self.fg_c_hi, &state.fg_hi, &step.fg_hi);
        add_iv(&mut th, &self.fg_c_lo, &state.fg_lo, &step.fg_lo);
        add_iv(&mut th, &self.cuts_c, &state.cuts, &step.cuts);
        add_iv(&mut th, &self.zone_c, &state.zone_ineq, &step.zone_ineq);
        for &r in self
            .hvdc_res_kcl
            .iter()
            .chain(self.hvdc_res_ieq.iter())
            .chain(self.hvdc_res_dcctrl.iter())
            .chain(self.hvdc_res_acctrl.iter())
        {
            th += r.abs();
        }
        th
    }

    pub(crate) fn copy_results_into(&self, state: &mut ExtState) {
        state.vm_ineq_hi.c.copy_from_slice(&self.vm_c_hi);
        state.vm_ineq_lo.c.copy_from_slice(&self.vm_c_lo);
        state.fg_hi.c.copy_from_slice(&self.fg_c_hi);
        state.fg_lo.c.copy_from_slice(&self.fg_c_lo);
        state.cuts.c.copy_from_slice(&self.cuts_c);
        state.zone_ineq.c.copy_from_slice(&self.zone_c);
        state.hvdc_res_kcl.copy_from_slice(&self.hvdc_res_kcl);
        state.hvdc_res_ieq.copy_from_slice(&self.hvdc_res_ieq);
        state.hvdc_res_dcctrl.copy_from_slice(&self.hvdc_res_dcctrl);
        state.hvdc_res_acctrl.copy_from_slice(&self.hvdc_res_acctrl);
    }
}
