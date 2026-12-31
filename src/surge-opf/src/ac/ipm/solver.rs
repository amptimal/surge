// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Primal-Dual Interior-Point solver for condensed `4N × 4N` AC-OPF.
//!
//! Uses Mehrotra predictor-corrector (reusing the parallel supernodal `LBL^T`
//! factorization for both predictor and corrector backsolves), adaptive
//! primal/dual inertia regularization, Ipopt-style `(θ, φ_μ)` filter
//! backtracking line search, and primal-dual multiplier safeguarding.
//!
//! All bus-local and branch-local market extensions (soft P/Q/thermal slacks,
//! switched shunts, dispatchable loads, native storage, generator P-Q curves)
//! are analytically eliminated before factorization and recovered cleanly
//! after each `4N × 4N` backsolve.

use std::time::Instant;

use rayon::prelude::*;

use super::ext::{ExtState, ExtStep, ExtTrialBufs, ExtWork, QResRole};
use super::kkt::{CondensedKkt, DOF_LP, DOF_LQ, DOF_VA, DOF_VM};
use super::model::AcIpmModel;
use crate::ac::types::{AcOpfError, AcOpfOptions, WarmStart};

/// Raw primal-dual solution returned by [`solve_condensed_ipm`].
pub(crate) struct IpmRawSolution {
    pub(crate) vm: Vec<f64>,
    pub(crate) va: Vec<f64>,
    pub(crate) pg: Vec<f64>,
    pub(crate) qg: Vec<f64>,
    /// Continuous switched-shunt susceptances (pu), parallel to `model.shunts`.
    pub(crate) b_sw: Vec<f64>,
    /// Continuous transformer tap ratios, parallel to `model.ext.tap_ctrl_branches`.
    pub(crate) taps: Vec<f64>,
    /// Continuous phase-shifter angles (rad), parallel to `model.ext.ps_ctrl_branches`.
    pub(crate) phases: Vec<f64>,
    /// Continuous TCSC series reactance compensations (pu).
    pub(crate) x_tcsc: Vec<f64>,
    /// Continuous SVC susceptances (pu).
    pub(crate) b_svc: Vec<f64>,
    /// Variable-P point-to-point HVDC link flows (pu).
    pub(crate) hvdc_p2p: Vec<f64>,
    /// Native storage discharge & charge (pu), parallel to `model.storage`.
    pub(crate) sto_dis: Vec<f64>,
    pub(crate) sto_ch: Vec<f64>,
    /// Dispatchable load served active & reactive power (pu), parallel to `model.dloads`.
    pub(crate) dl_p: Vec<f64>,
    pub(crate) dl_q: Vec<f64>,
    /// Soft bus active-power balance slacks (pu), empty when disabled.
    pub(crate) sp_pos: Vec<f64>,
    pub(crate) sp_neg: Vec<f64>,
    /// Soft bus reactive-power balance slacks (pu), empty when disabled.
    pub(crate) sq_pos: Vec<f64>,
    pub(crate) sq_neg: Vec<f64>,
    /// Soft branch thermal slacks (pu), parallel to `model.thermal`, empty when disabled.
    pub(crate) th_sig_f: Vec<f64>,
    pub(crate) th_sig_t: Vec<f64>,
    /// Soft voltage-magnitude slacks (pu), empty when disabled.
    pub(crate) vm_sl_hi: Vec<f64>,
    pub(crate) vm_sl_lo: Vec<f64>,
    /// Soft angle-difference slacks (rad), parallel to `model.angle`, empty when disabled.
    pub(crate) ang_sl_hi: Vec<f64>,
    pub(crate) ang_sl_lo: Vec<f64>,
    /// Reactive reserves cleared (pu), empty when inactive.
    pub(crate) prod_qru: Vec<f64>,
    pub(crate) prod_qrd: Vec<f64>,
    pub(crate) cons_qru: Vec<f64>,
    pub(crate) cons_qrd: Vec<f64>,
    pub(crate) zone_qsf: Vec<f64>,
    /// Unscaled active-power balance multipliers (`$/pu-hr`).
    pub(crate) lam_p: Vec<f64>,
    /// Unscaled reactive-power balance multipliers (`$/pu-hr`).
    pub(crate) lam_q: Vec<f64>,
    /// Unscaled branch inequality multipliers (`$/unit-hr`, ordered: thermal from, thermal to, angle).
    pub(crate) nu: Vec<f64>,
    /// Unscaled net flowgate & interface multipliers (`nu_hi - nu_lo`, `$/pu-hr`), parallel to `model.ext.flowgates`.
    pub(crate) fg_duals: Vec<f64>,
    /// Unscaled Benders cut multipliers (`nu_cut`), parallel to `model.ext.benders_cuts`.
    pub(crate) benders_cut_duals: Vec<f64>,
    /// Unscaled bound multipliers.
    pub(crate) zl_vm: Vec<f64>,
    pub(crate) zu_vm: Vec<f64>,
    pub(crate) zl_pg: Vec<f64>,
    pub(crate) zu_pg: Vec<f64>,
    pub(crate) zl_qg: Vec<f64>,
    pub(crate) zu_qg: Vec<f64>,
    /// Unscaled total objective (`$` over interval `dt_hours`).
    pub(crate) objective: f64,
    pub(crate) iterations: u32,
    pub(crate) converged: bool,
    pub(crate) final_primal_inf: f64,
    pub(crate) final_dual_inf: f64,
    pub(crate) final_compl_inf: f64,
}

/// Step vector across all primal and dual variables (standard + market extensions).
struct IpmStep {
    dvm: Vec<f64>,
    dva: Vec<f64>,
    dpg: Vec<f64>,
    dqg: Vec<f64>,
    db_sw: Vec<f64>,
    ddis: Vec<f64>,
    dch: Vec<f64>,
    ddlp: Vec<f64>,
    ddlq: Vec<f64>,
    dspp: Vec<f64>,
    dspn: Vec<f64>,
    dsqp: Vec<f64>,
    dsqn: Vec<f64>,
    dthf: Vec<f64>,
    dtht: Vec<f64>,
    dlam_p: Vec<f64>,
    dlam_q: Vec<f64>,
    ds: Vec<f64>,
    dnu: Vec<f64>,
    ds_gpq: Vec<f64>,
    dnu_gpq: Vec<f64>,
    ds_dlpq: Vec<f64>,
    dnu_dlpq: Vec<f64>,
    dzl_vm: Vec<f64>,
    dzu_vm: Vec<f64>,
    dzl_pg: Vec<f64>,
    dzu_pg: Vec<f64>,
    dzl_qg: Vec<f64>,
    dzu_qg: Vec<f64>,
    dzl_sw: Vec<f64>,
    dzu_sw: Vec<f64>,
    dzl_dis: Vec<f64>,
    dzu_dis: Vec<f64>,
    dzl_ch: Vec<f64>,
    dzu_ch: Vec<f64>,
    dzl_dlp: Vec<f64>,
    dzu_dlp: Vec<f64>,
    dzl_dlq: Vec<f64>,
    dzu_dlq: Vec<f64>,
    dzl_spp: Vec<f64>,
    dzu_spp: Vec<f64>,
    dzl_spn: Vec<f64>,
    dzu_spn: Vec<f64>,
    dzl_sqp: Vec<f64>,
    dzu_sqp: Vec<f64>,
    dzl_sqn: Vec<f64>,
    dzu_sqn: Vec<f64>,
    dzl_thf: Vec<f64>,
    dzu_thf: Vec<f64>,
    dzl_tht: Vec<f64>,
    dzu_tht: Vec<f64>,
    ext: ExtStep,
}

impl IpmStep {
    fn new(model: &AcIpmModel) -> Self {
        let n_bus = model.n_bus;
        let n_gen = model.n_gen;
        let n_ineq = model.n_ineq;
        let n_sw = model.shunts.len();
        let n_sto = model.storage.len();
        let n_dl = model.dloads.len();
        let n_psl = if model.has_p_bus_slacks() { n_bus } else { 0 };
        let n_qsl = if model.has_q_bus_slacks() { n_bus } else { 0 };
        let n_thsl = if model.has_thermal_slacks() {
            model.thermal.len()
        } else {
            0
        };
        let n_gpq = model.gen_pq_ineqs.len();
        let n_dlpq = model.dl_pq_ineqs.len();
        Self {
            dvm: vec![0.0; n_bus],
            dva: vec![0.0; n_bus],
            dpg: vec![0.0; n_gen],
            dqg: vec![0.0; n_gen],
            db_sw: vec![0.0; n_sw],
            ddis: vec![0.0; n_sto],
            dch: vec![0.0; n_sto],
            ddlp: vec![0.0; n_dl],
            ddlq: vec![0.0; n_dl],
            dspp: vec![0.0; n_psl],
            dspn: vec![0.0; n_psl],
            dsqp: vec![0.0; n_qsl],
            dsqn: vec![0.0; n_qsl],
            dthf: vec![0.0; n_thsl],
            dtht: vec![0.0; n_thsl],
            dlam_p: vec![0.0; n_bus],
            dlam_q: vec![0.0; n_bus],
            ds: vec![0.0; n_ineq],
            dnu: vec![0.0; n_ineq],
            ds_gpq: vec![0.0; n_gpq],
            dnu_gpq: vec![0.0; n_gpq],
            ds_dlpq: vec![0.0; n_dlpq],
            dnu_dlpq: vec![0.0; n_dlpq],
            dzl_vm: vec![0.0; n_bus],
            dzu_vm: vec![0.0; n_bus],
            dzl_pg: vec![0.0; n_gen],
            dzu_pg: vec![0.0; n_gen],
            dzl_qg: vec![0.0; n_gen],
            dzu_qg: vec![0.0; n_gen],
            dzl_sw: vec![0.0; n_sw],
            dzu_sw: vec![0.0; n_sw],
            dzl_dis: vec![0.0; n_sto],
            dzu_dis: vec![0.0; n_sto],
            dzl_ch: vec![0.0; n_sto],
            dzu_ch: vec![0.0; n_sto],
            dzl_dlp: vec![0.0; n_dl],
            dzu_dlp: vec![0.0; n_dl],
            dzl_dlq: vec![0.0; n_dl],
            dzu_dlq: vec![0.0; n_dl],
            dzl_spp: vec![0.0; n_psl],
            dzu_spp: vec![0.0; n_psl],
            dzl_spn: vec![0.0; n_psl],
            dzu_spn: vec![0.0; n_psl],
            dzl_sqp: vec![0.0; n_qsl],
            dzu_sqp: vec![0.0; n_qsl],
            dzl_sqn: vec![0.0; n_qsl],
            dzu_sqn: vec![0.0; n_qsl],
            dzl_thf: vec![0.0; n_thsl],
            dzu_thf: vec![0.0; n_thsl],
            dzl_tht: vec![0.0; n_thsl],
            dzu_tht: vec![0.0; n_thsl],
            ext: ExtStep::new(&model.ext, n_bus, n_gen, n_dl, model.angle.len()),
        }
    }
}

/// Push an initial variable strictly inside `[lo, hi]` with an Ipopt-style margin.
#[inline]
fn push_interior(val: f64, lo: f64, hi: f64) -> f64 {
    let span = hi - lo;
    if span <= 1e-12 {
        return 0.5 * (lo + hi);
    }
    let margin = (0.01 * span).min(0.05).max(1e-4 * span.min(1.0));
    val.clamp(lo + margin, hi - margin)
}

/// Compute maximum step size `alpha in (0, 1]` such that `cur + alpha * delta >= (1 - tau) * cur`
/// (with `cur > 0`).
#[inline]
fn max_step_pos(cur: f64, delta: f64, tau: f64) -> f64 {
    if delta < 0.0 {
        let step = -tau * cur / delta;
        if step < 1.0 { step.max(0.0) } else { 1.0 }
    } else {
        1.0
    }
}

/// Helper: update barrier diagonal `sigma`, `compl_sum`, and `max_compl` for a bounded slice `[lo, hi]`.
#[inline]
fn accum_box_sigma(
    val: f64,
    lo: f64,
    hi: f64,
    zl: f64,
    zu: f64,
    compl_sum: &mut f64,
    max_compl: &mut f64,
) -> f64 {
    let dl = (val - lo).max(1e-16);
    let du = (hi - val).max(1e-16);
    let cl = dl * zl;
    let cu = du * zu;
    *compl_sum += cl + cu;
    *max_compl = max_compl.max(cl).max(cu);
    zl / dl + zu / du
}

/// Helper: safeguard box multipliers `(zl, zu)` within `[mu_guard/(k*d), k*mu_guard/d]`.
#[inline]
fn safeguard_box(val: f64, lo: f64, hi: f64, zl: &mut f64, zu: &mut f64, mu_guard: f64) {
    const KAPPA: f64 = 1e8;
    let dl = (val - lo).max(1e-16);
    let du = (hi - val).max(1e-16);
    *zl = (*zl).clamp(mu_guard / (KAPPA * dl), KAPPA * mu_guard / dl);
    *zu = (*zu).clamp(mu_guard / (KAPPA * du), KAPPA * mu_guard / du);
}

/// Solve the condensed AC-OPF interior-point problem.
pub(crate) fn solve_condensed_ipm(
    model: &AcIpmModel,
    kkt: &mut CondensedKkt,
    options: &AcOpfOptions,
    warm_start: Option<&WarmStart>,
    dc_opf_angles: Option<&[f64]>,
) -> Result<IpmRawSolution, AcOpfError> {
    let start = Instant::now();
    let n_bus = model.n_bus;
    let n_gen = model.n_gen;
    let n_ineq = model.n_ineq;
    let n_th = model.thermal.len();
    let n_sw = model.shunts.len();
    let n_sto = model.storage.len();
    let n_dl = model.dloads.len();
    let has_p_sl = model.has_p_bus_slacks();
    let has_q_sl = model.has_q_bus_slacks();
    let has_th_sl = model.has_thermal_slacks();
    let n_psl = if has_p_sl { n_bus } else { 0 };
    let n_qsl = if has_q_sl { n_bus } else { 0 };
    let n_thsl = if has_th_sl { n_th } else { 0 };
    let n_gpq = model.gen_pq_ineqs.len();
    let n_dlpq = model.dl_pq_ineqs.len();
    const BUS_SLACK_UB: f64 = 10.0;

    let tol = options.tolerance.max(1e-12);
    let max_iter = if options.max_iterations == 0 {
        250
    } else {
        options.max_iterations
    };
    let time_limit = options
        .time_limit_secs
        .filter(|t| t.is_finite() && *t > 0.0);
    let verbose =
        options.print_level >= 5 || std::env::var("SURGE_IPM_DEBUG").as_deref() == Ok("1");

    let use_parallel = !matches!(std::env::var("SURGE_IPM_PAR").as_deref(), Ok("seq"));

    // --- 1. Strictly interior primal-dual initialization ---
    let mut vm = vec![1.0; n_bus];
    let mut va = vec![0.0; n_bus];
    for i in 0..n_bus {
        let seed_vm = warm_start
            .and_then(|w| w.voltage_magnitude_pu.get(i).copied())
            .unwrap_or(0.5 * (model.vmin[i] + model.vmax[i]));
        vm[i] = if model.vm_fixed[i] {
            model.vmin[i]
        } else {
            push_interior(seed_vm, model.vmin[i], model.vmax[i])
        };

        if model.is_slack[i] {
            va[i] = model.va_ref[i];
        } else if let Some(ws) = warm_start {
            va[i] = ws.voltage_angle_rad.get(i).copied().unwrap_or(0.0);
        } else if let Some(ang) = dc_opf_angles {
            let a = ang.get(i).copied().unwrap_or(0.0);
            va[i] = if a.is_finite() && a.abs() <= 2.0 {
                a
            } else {
                0.0
            };
        } else {
            va[i] = 0.0;
        }
    }

    let mut pg = vec![0.0; n_gen];
    let mut qg = vec![0.0; n_gen];
    for (g, gd) in model.gens.iter().enumerate() {
        let seed_p = warm_start
            .and_then(|w| w.pg.get(g).copied())
            .unwrap_or(0.5 * (gd.pmin + gd.pmax));
        pg[g] = if gd.p_fixed {
            gd.pmin
        } else {
            push_interior(seed_p, gd.pmin, gd.pmax)
        };
        let seed_q = warm_start
            .and_then(|w| w.qg.get(g).copied())
            .unwrap_or(0.5 * (gd.qmin + gd.qmax));
        qg[g] = if gd.q_fixed {
            gd.effective_q(pg[g], gd.qmin)
        } else {
            push_interior(seed_q, gd.qmin, gd.qmax)
        };
    }

    let mut b_sw = vec![0.0; n_sw];
    for (si, sh) in model.shunts.iter().enumerate() {
        b_sw[si] = if sh.b_fixed {
            sh.b_min
        } else {
            push_interior(sh.b_init, sh.b_min, sh.b_max)
        };
    }

    let mut sto_dis = vec![0.0; n_sto];
    let mut sto_ch = vec![0.0; n_sto];
    for (s, sd) in model.storage.iter().enumerate() {
        sto_dis[s] = if sd.dis_fixed {
            0.0
        } else {
            push_interior(0.1 * sd.dis_ub, 0.0, sd.dis_ub)
        };
        sto_ch[s] = if sd.ch_fixed {
            0.0
        } else {
            push_interior(0.1 * sd.ch_ub, 0.0, sd.ch_ub)
        };
    }

    let mut dl_p = vec![0.0; n_dl];
    let mut dl_q = vec![0.0; n_dl];
    for (k, dld) in model.dloads.iter().enumerate() {
        dl_p[k] = if dld.p_fixed {
            dld.pmin
        } else {
            push_interior(dld.p_sched_pu, dld.pmin, dld.pmax)
        };
        dl_q[k] = if dld.q_fixed {
            dld.effective_q(dl_p[k], dld.qmin)
        } else {
            push_interior(0.5 * (dld.qmin + dld.qmax), dld.qmin, dld.qmax)
        };
    }

    // Soft slacks initialized near 0 with dual zl ≈ scaled_penalty so both complementarity
    // and initial dual residual start O(1) even for large GO C3 penalties!
    let cp_s = model.bus_p_slack_penalty * model.obj_scale;
    let cq_s = model.bus_q_slack_penalty * model.obj_scale;
    let cth_s = model.thermal_slack_penalty * model.obj_scale;

    let init_psl_zl = (cp_s + 1.0).max(1.0);
    let init_psl_x = (1.0 / init_psl_zl).clamp(1e-4, 0.05);
    let mut sp_pos = vec![init_psl_x; n_psl];
    let mut sp_neg = vec![init_psl_x; n_psl];
    let mut zl_spp = vec![init_psl_zl; n_psl];
    let mut zu_spp = vec![1e-2; n_psl];
    let mut zl_spn = vec![init_psl_zl; n_psl];
    let mut zu_spn = vec![1e-2; n_psl];

    let init_qsl_zl = (cq_s + 1.0).max(1.0);
    let init_qsl_x = (1.0 / init_qsl_zl).clamp(1e-4, 0.05);
    let mut sq_pos = vec![init_qsl_x; n_qsl];
    let mut sq_neg = vec![init_qsl_x; n_qsl];
    let mut zl_sqp = vec![init_qsl_zl; n_qsl];
    let mut zu_sqp = vec![1e-2; n_qsl];
    let mut zl_sqn = vec![init_qsl_zl; n_qsl];
    let mut zu_sqn = vec![1e-2; n_qsl];

    let init_th_zl = (cth_s + 1.0).max(1.0);
    let mut th_sig_f = vec![0.0; n_thsl];
    let mut th_sig_t = vec![0.0; n_thsl];
    let mut zl_thf = vec![init_th_zl; n_thsl];
    let mut zu_thf = vec![1e-2; n_thsl];
    let mut zl_tht = vec![init_th_zl; n_thsl];
    let mut zu_tht = vec![1e-2; n_thsl];
    for l in 0..n_thsl {
        let x0 = (1.0 / init_th_zl)
            .clamp(1e-4, 0.05)
            .min(0.25 * model.thermal[l].slack_ub);
        th_sig_f[l] = x0;
        th_sig_t[l] = x0;
    }

    let mut ext_state = ExtState::new(
        &model.ext,
        model.obj_scale,
        n_bus,
        n_gen,
        n_dl,
        model.angle.len(),
        &vm,
    );
    let mut ext_work = ExtWork::new(&model.ext, n_bus, n_gen, n_dl, model.angle.len());
    let mut ext_trial = ExtTrialBufs::new(&ext_state);
    let bl = model.ext.border_layout();
    let mut rhs_y = vec![0.0_f64; bl.m];

    // Count total active complementarity pairs
    let mut n_compl =
        n_ineq + n_gpq + n_dlpq + 4 * n_psl + 4 * n_qsl + 4 * n_thsl + ext_state.n_compl();
    for i in 0..n_bus {
        if !model.vm_fixed[i] {
            n_compl += 2;
        }
    }
    for gd in &model.gens {
        if !gd.p_fixed {
            n_compl += 2;
        }
        if !gd.q_fixed {
            n_compl += 2;
        }
    }
    for sh in &model.shunts {
        if !sh.b_fixed {
            n_compl += 2;
        }
    }
    for sd in &model.storage {
        if !sd.dis_fixed {
            n_compl += 2;
        }
        if !sd.ch_fixed {
            n_compl += 2;
        }
    }
    for dld in &model.dloads {
        if !dld.p_fixed {
            n_compl += 2;
        }
        if !dld.q_fixed {
            n_compl += 2;
        }
    }
    let n_compl_f = (n_compl.max(1)) as f64;

    // Evaluate initial constraints to set strictly positive slacks
    let mut p_calc = vec![0.0; n_bus];
    let mut q_calc = vec![0.0; n_bus];
    let mut hp = vec![0.0; n_bus];
    let mut hq = vec![0.0; n_bus];
    let mut c_val = vec![0.0; n_ineq];
    let mut c_gpq = vec![0.0; n_gpq];
    let mut c_dlpq = vec![0.0; n_dlpq];
    model.eval_constraints(
        &vm,
        &va,
        &pg,
        &qg,
        &b_sw,
        &sto_dis,
        &sto_ch,
        &dl_p,
        &dl_q,
        &sp_pos,
        &sp_neg,
        &sq_pos,
        &sq_neg,
        &th_sig_f,
        &th_sig_t,
        &mut p_calc,
        &mut q_calc,
        &mut hp,
        &mut hq,
        &mut c_val,
        &mut c_gpq,
        &mut c_dlpq,
    );
    {
        let (ev_in, ev_out) = ext_state.eval_into_self_views();
        model.eval_ext_constraints(
            &vm,
            &va,
            &pg,
            &mut hp,
            &mut hq,
            &mut c_val,
            &mut c_gpq,
            &mut c_dlpq,
            ev_in,
            ev_out,
        );
    }
    ext_state.init_ineq_slacks_from_eval();

    let mut slack: Vec<f64> = c_val.iter().map(|&c| (-c).max(1.0)).collect();
    let mut nu: Vec<f64> = slack.iter().map(|&s| (1.0 / s).clamp(1e-2, 1.0)).collect();
    let mut s_gpq: Vec<f64> = c_gpq.iter().map(|&c| (-c).max(1.0)).collect();
    let mut nu_gpq: Vec<f64> = s_gpq.iter().map(|&s| (1.0 / s).clamp(1e-2, 1.0)).collect();
    let mut s_dlpq: Vec<f64> = c_dlpq.iter().map(|&c| (-c).max(1.0)).collect();
    let mut nu_dlpq: Vec<f64> = s_dlpq.iter().map(|&s| (1.0 / s).clamp(1e-2, 1.0)).collect();

    let mut lam_p: Vec<f64> = vec![0.0; n_bus];
    let mut lam_q: Vec<f64> = vec![0.0; n_bus];
    let mut zl_vm = vec![0.0; n_bus];
    let mut zu_vm = vec![0.0; n_bus];
    let mut zl_pg = vec![0.0; n_gen];
    let mut zu_pg = vec![0.0; n_gen];
    let mut zl_qg = vec![0.0; n_gen];
    let mut zu_qg = vec![0.0; n_gen];
    let mut zl_sw = vec![0.0; n_sw];
    let mut zu_sw = vec![0.0; n_sw];
    let mut zl_dis = vec![0.0; n_sto];
    let mut zu_dis = vec![0.0; n_sto];
    let mut zl_ch = vec![0.0; n_sto];
    let mut zu_ch = vec![0.0; n_sto];
    let mut zl_dlp = vec![0.0; n_dl];
    let mut zu_dlp = vec![0.0; n_dl];
    let mut zl_dlq = vec![0.0; n_dl];
    let mut zu_dlq = vec![0.0; n_dl];

    for i in 0..n_bus {
        if !model.vm_fixed[i] {
            zl_vm[i] = (1.0 / (vm[i] - model.vmin[i]).max(1e-3)).clamp(1e-2, 10.0);
            zu_vm[i] = (1.0 / (model.vmax[i] - vm[i]).max(1e-3)).clamp(1e-2, 10.0);
        }
    }
    for (g, gd) in model.gens.iter().enumerate() {
        if !gd.p_fixed {
            zl_pg[g] = (1.0 / (pg[g] - gd.pmin).max(1e-3)).clamp(1e-3, 10.0);
            zu_pg[g] = (1.0 / (gd.pmax - pg[g]).max(1e-3)).clamp(1e-3, 10.0);
        }
        if !gd.q_fixed {
            zl_qg[g] = (1.0 / (qg[g] - gd.qmin).max(1e-3)).clamp(1e-3, 10.0);
            zu_qg[g] = (1.0 / (gd.qmax - qg[g]).max(1e-3)).clamp(1e-3, 10.0);
        }
    }
    for (si, sh) in model.shunts.iter().enumerate() {
        if !sh.b_fixed {
            zl_sw[si] = (1.0 / (b_sw[si] - sh.b_min).max(1e-3)).clamp(1e-3, 10.0);
            zu_sw[si] = (1.0 / (sh.b_max - b_sw[si]).max(1e-3)).clamp(1e-3, 10.0);
        }
    }
    for (s, sd) in model.storage.iter().enumerate() {
        if !sd.dis_fixed {
            zl_dis[s] = (1.0 / sto_dis[s].max(1e-3)).clamp(1e-3, 10.0);
            zu_dis[s] = (1.0 / (sd.dis_ub - sto_dis[s]).max(1e-3)).clamp(1e-3, 10.0);
        }
        if !sd.ch_fixed {
            zl_ch[s] = (1.0 / sto_ch[s].max(1e-3)).clamp(1e-3, 10.0);
            zu_ch[s] = (1.0 / (sd.ch_ub - sto_ch[s]).max(1e-3)).clamp(1e-3, 10.0);
        }
    }
    for (k, dld) in model.dloads.iter().enumerate() {
        if !dld.p_fixed {
            zl_dlp[k] = (1.0 / (dl_p[k] - dld.pmin).max(1e-3)).clamp(1e-3, 10.0);
            zu_dlp[k] = (1.0 / (dld.pmax - dl_p[k]).max(1e-3)).clamp(1e-3, 10.0);
        }
        if !dld.q_fixed {
            zl_dlq[k] = (1.0 / (dl_q[k] - dld.qmin).max(1e-3)).clamp(1e-3, 10.0);
            zu_dlq[k] = (1.0 / (dld.qmax - dl_q[k]).max(1e-3)).clamp(1e-3, 10.0);
        }
    }

    // Reusable work buffers (zero per-iteration allocations)
    let mut sigma_vm = vec![0.0; n_bus];
    let mut sigma_pg = vec![0.0; n_gen];
    let mut sigma_qg = vec![0.0; n_gen];
    let mut sigma_sw = vec![0.0; n_sw];
    let mut sigma_dis = vec![0.0; n_sto];
    let mut sigma_ch = vec![0.0; n_sto];
    let mut sigma_dlp = vec![0.0; n_dl];
    let mut sigma_dlq = vec![0.0; n_dl];
    let mut sigma_spp = vec![0.0; n_psl];
    let mut sigma_spn = vec![0.0; n_psl];
    let mut sigma_sqp = vec![0.0; n_qsl];
    let mut sigma_sqn = vec![0.0; n_qsl];
    let mut sigma_thf = vec![0.0; n_thsl];
    let mut sigma_tht = vec![0.0; n_thsl];

    let mut grad_vm = vec![0.0; n_bus];
    let mut grad_va = vec![0.0; n_bus];
    let mut grad_pg = vec![0.0; n_gen];
    let mut grad_qg = vec![0.0; n_gen];
    let mut grad_sw = vec![0.0; n_sw];
    let mut grad_dis = vec![0.0; n_sto];
    let mut grad_ch = vec![0.0; n_sto];
    let mut grad_dlp = vec![0.0; n_dl];
    let mut grad_dlq = vec![0.0; n_dl];
    let mut grad_spp = vec![0.0; n_psl];
    let mut grad_spn = vec![0.0; n_psl];
    let mut grad_sqp = vec![0.0; n_qsl];
    let mut grad_sqn = vec![0.0; n_qsl];
    let mut grad_thf = vec![0.0; n_thsl];
    let mut grad_tht = vec![0.0; n_thsl];

    let mut gen_minv = vec![[0.0; 3]; n_gen];
    let mut dl_minv = vec![[0.0; 3]; n_dl];
    let mut d_sw = vec![0.0; n_sw];
    let mut d_dis = vec![0.0; n_sto];
    let mut d_ch = vec![0.0; n_sto];
    let mut d_spp = vec![0.0; n_psl];
    let mut d_spn = vec![0.0; n_psl];
    let mut d_sqp = vec![0.0; n_qsl];
    let mut d_sqn = vec![0.0; n_qsl];
    let mut h_thf = vec![0.0; n_thsl];
    let mut h_tht = vec![0.0; n_thsl];
    let mut w_thf = vec![0.0; n_th];
    let mut w_tht = vec![0.0; n_th];

    let mut th_grad_from = vec![[0.0; 4]; n_th];
    let mut th_grad_to = vec![[0.0; 4]; n_th];
    let mut y_edge_aux = vec![[0.0; 8]; model.y_edges.len()];
    let mut th_h_buf = vec![[[0.0; 4]; 4]; n_th];
    let mut rhs = vec![0.0; 4 * n_bus];

    let mut aff = IpmStep::new(model);
    let mut step = IpmStep::new(model);

    // Trial buffers for line search
    let mut vm_try = vec![0.0; n_bus];
    let mut va_try = vec![0.0; n_bus];
    let mut pg_try = vec![0.0; n_gen];
    let mut qg_try = vec![0.0; n_gen];
    let mut b_sw_try = vec![0.0; n_sw];
    let mut dis_try = vec![0.0; n_sto];
    let mut ch_try = vec![0.0; n_sto];
    let mut dlp_try = vec![0.0; n_dl];
    let mut dlq_try = vec![0.0; n_dl];
    let mut spp_try = vec![0.0; n_psl];
    let mut spn_try = vec![0.0; n_psl];
    let mut sqp_try = vec![0.0; n_qsl];
    let mut sqn_try = vec![0.0; n_qsl];
    let mut thf_try = vec![0.0; n_thsl];
    let mut tht_try = vec![0.0; n_thsl];
    let mut s_try = vec![0.0; n_ineq];
    let mut s_gpq_try = vec![0.0; n_gpq];
    let mut s_dlpq_try = vec![0.0; n_dlpq];
    let mut p_calc_try = vec![0.0; n_bus];
    let mut q_calc_try = vec![0.0; n_bus];
    let mut hp_try = vec![0.0; n_bus];
    let mut hq_try = vec![0.0; n_bus];
    let mut c_try = vec![0.0; n_ineq];
    let mut c_gpq_try = vec![0.0; n_gpq];
    let mut c_dlpq_try = vec![0.0; n_dlpq];

    let mut delta_w = 0.0_f64;
    let mut prev_delta_w = 0.0_f64;
    let mut filter: Vec<(f64, f64)> = Vec::new();
    let mut last_mu_filter = f64::INFINITY;
    let mut small_step_streak = 0u32;

    let mut final_primal_inf = f64::INFINITY;
    let mut final_dual_inf = f64::INFINITY;
    let mut final_compl_inf = f64::INFINITY;
    let mut converged = false;
    let mut iters_done = 0u32;
    let mut obj_scaled: f64;
    let mut acceptable_streak = 0u32;
    let mut t_asm = 0.0_f64;
    let mut t_fact = 0.0_f64;
    let mut t_solve = 0.0_f64;
    let mut t_ls = 0.0_f64;

    if verbose {
        eprintln!(
            "Surge-IPM: buses={} gens={} sw={} sto={} dl={} thermal={} angle={} ineq={} order={} factor_nnz={} flops={:.2e} supernodes={} par={} obj_scale={:.3e}",
            n_bus,
            n_gen,
            n_sw,
            n_sto,
            n_dl,
            n_th,
            model.angle.len(),
            n_ineq,
            kkt.ordering_name(),
            kkt.factor_nnz(),
            kkt.total_flops() as f64,
            kkt.n_supernodes(),
            use_parallel,
            model.obj_scale
        );
        eprintln!(
            "{:>4} {:>14} {:>10} {:>10} {:>10} {:>9} {:>7} {:>7} {:>6} {:>6}",
            "iter", "objective", "inf_pr", "inf_du", "compl", "mu", "a_pr", "a_du", "dw", "reg"
        );
    }

    for iter in 0..max_iter {
        iters_done = iter;
        if let Some(limit) = time_limit
            && start.elapsed().as_secs_f64() > limit
        {
            return Err(AcOpfError::SolverError(format!(
                "Surge-IPM time limit ({limit:.1}s) exceeded at iter {iter} (inf_pr={final_primal_inf:.3e}, inf_du={final_dual_inf:.3e})"
            )));
        }

        // Compute barrier diagonal terms Σ and complementarity μ
        let mut compl_sum = 0.0_f64;
        let mut max_compl = 0.0_f64;
        for i in 0..n_bus {
            sigma_vm[i] = if model.vm_fixed[i] {
                0.0
            } else {
                accum_box_sigma(
                    vm[i],
                    model.vmin[i],
                    model.vmax[i],
                    zl_vm[i],
                    zu_vm[i],
                    &mut compl_sum,
                    &mut max_compl,
                )
            };
        }
        for (g, gd) in model.gens.iter().enumerate() {
            sigma_pg[g] = if gd.p_fixed {
                0.0
            } else {
                accum_box_sigma(
                    pg[g],
                    gd.pmin,
                    gd.pmax,
                    zl_pg[g],
                    zu_pg[g],
                    &mut compl_sum,
                    &mut max_compl,
                )
            };
            sigma_qg[g] = if gd.q_fixed {
                0.0
            } else {
                accum_box_sigma(
                    qg[g],
                    gd.qmin,
                    gd.qmax,
                    zl_qg[g],
                    zu_qg[g],
                    &mut compl_sum,
                    &mut max_compl,
                )
            };
        }
        for (si, sh) in model.shunts.iter().enumerate() {
            sigma_sw[si] = if sh.b_fixed {
                0.0
            } else {
                accum_box_sigma(
                    b_sw[si],
                    sh.b_min,
                    sh.b_max,
                    zl_sw[si],
                    zu_sw[si],
                    &mut compl_sum,
                    &mut max_compl,
                )
            };
        }
        for (s, sd) in model.storage.iter().enumerate() {
            sigma_dis[s] = if sd.dis_fixed {
                0.0
            } else {
                accum_box_sigma(
                    sto_dis[s],
                    0.0,
                    sd.dis_ub,
                    zl_dis[s],
                    zu_dis[s],
                    &mut compl_sum,
                    &mut max_compl,
                )
            };
            sigma_ch[s] = if sd.ch_fixed {
                0.0
            } else {
                accum_box_sigma(
                    sto_ch[s],
                    0.0,
                    sd.ch_ub,
                    zl_ch[s],
                    zu_ch[s],
                    &mut compl_sum,
                    &mut max_compl,
                )
            };
        }
        for (k, dld) in model.dloads.iter().enumerate() {
            sigma_dlp[k] = if dld.p_fixed {
                0.0
            } else {
                accum_box_sigma(
                    dl_p[k],
                    dld.pmin,
                    dld.pmax,
                    zl_dlp[k],
                    zu_dlp[k],
                    &mut compl_sum,
                    &mut max_compl,
                )
            };
            sigma_dlq[k] = if dld.q_fixed {
                0.0
            } else {
                accum_box_sigma(
                    dl_q[k],
                    dld.qmin,
                    dld.qmax,
                    zl_dlq[k],
                    zu_dlq[k],
                    &mut compl_sum,
                    &mut max_compl,
                )
            };
        }
        for i in 0..n_psl {
            sigma_spp[i] = accum_box_sigma(
                sp_pos[i],
                0.0,
                BUS_SLACK_UB,
                zl_spp[i],
                zu_spp[i],
                &mut compl_sum,
                &mut max_compl,
            );
            sigma_spn[i] = accum_box_sigma(
                sp_neg[i],
                0.0,
                BUS_SLACK_UB,
                zl_spn[i],
                zu_spn[i],
                &mut compl_sum,
                &mut max_compl,
            );
        }
        for i in 0..n_qsl {
            sigma_sqp[i] = accum_box_sigma(
                sq_pos[i],
                0.0,
                BUS_SLACK_UB,
                zl_sqp[i],
                zu_sqp[i],
                &mut compl_sum,
                &mut max_compl,
            );
            sigma_sqn[i] = accum_box_sigma(
                sq_neg[i],
                0.0,
                BUS_SLACK_UB,
                zl_sqn[i],
                zu_sqn[i],
                &mut compl_sum,
                &mut max_compl,
            );
        }
        for l in 0..n_thsl {
            let ub = model.thermal[l].slack_ub;
            sigma_thf[l] = accum_box_sigma(
                th_sig_f[l],
                0.0,
                ub,
                zl_thf[l],
                zu_thf[l],
                &mut compl_sum,
                &mut max_compl,
            );
            sigma_tht[l] = accum_box_sigma(
                th_sig_t[l],
                0.0,
                ub,
                zl_tht[l],
                zu_tht[l],
                &mut compl_sum,
                &mut max_compl,
            );
        }
        for r in 0..n_ineq {
            let cs = slack[r] * nu[r];
            compl_sum += cs;
            max_compl = max_compl.max(cs);
        }
        for r in 0..n_gpq {
            let cs = s_gpq[r] * nu_gpq[r];
            compl_sum += cs;
            max_compl = max_compl.max(cs);
        }
        for r in 0..n_dlpq {
            let cs = s_dlpq[r] * nu_dlpq[r];
            compl_sum += cs;
            max_compl = max_compl.max(cs);
        }

        // Dual scaling factor s_d (Ipopt convention)
        let mut mult_sum = 0.0_f64;
        let mut mult_cnt = 0usize;
        let mut inf_pr = 0.0_f64;
        ext_state.accum_sigma_and_metrics(
            &mut compl_sum,
            &mut max_compl,
            &mut mult_sum,
            &mut mult_cnt,
            &mut inf_pr,
        );
        let mu = (compl_sum / n_compl_f).max(1e-16);
        for i in 0..n_bus {
            mult_sum += lam_p[i].abs() + lam_q[i].abs() + zl_vm[i] + zu_vm[i];
            mult_cnt += 4;
        }
        for g in 0..n_gen {
            mult_sum += zl_pg[g] + zu_pg[g] + zl_qg[g] + zu_qg[g];
            mult_cnt += 4;
        }
        for si in 0..n_sw {
            mult_sum += zl_sw[si] + zu_sw[si];
            mult_cnt += 2;
        }
        for s in 0..n_sto {
            mult_sum += zl_dis[s] + zu_dis[s] + zl_ch[s] + zu_ch[s];
            mult_cnt += 4;
        }
        for k in 0..n_dl {
            mult_sum += zl_dlp[k] + zu_dlp[k] + zl_dlq[k] + zu_dlq[k];
            mult_cnt += 4;
        }
        for i in 0..n_psl {
            mult_sum += zl_spp[i] + zu_spp[i] + zl_spn[i] + zu_spn[i];
            mult_cnt += 4;
        }
        for i in 0..n_qsl {
            mult_sum += zl_sqp[i] + zu_sqp[i] + zl_sqn[i] + zu_sqn[i];
            mult_cnt += 4;
        }
        for l in 0..n_thsl {
            mult_sum += zl_thf[l] + zu_thf[l] + zl_tht[l] + zu_tht[l];
            mult_cnt += 4;
        }
        for &v in &nu {
            mult_sum += v;
        }
        for &v in &nu_gpq {
            mult_sum += v;
        }
        for &v in &nu_dlpq {
            mult_sum += v;
        }
        mult_cnt += n_ineq + n_gpq + n_dlpq;
        let s_d = ((mult_sum / (mult_cnt.max(1) as f64)) / 100.0).max(1.0);

        // Primal infeasibility (unscaled)
        for i in 0..n_bus {
            inf_pr = inf_pr.max(hp[i].abs()).max(hq[i].abs());
        }
        for r in 0..n_ineq {
            inf_pr = inf_pr.max((c_val[r] + slack[r]).abs());
        }
        for r in 0..n_gpq {
            inf_pr = inf_pr.max((c_gpq[r] + s_gpq[r]).abs());
        }
        for r in 0..n_dlpq {
            inf_pr = inf_pr.max((c_dlpq[r] + s_dlpq[r]).abs());
        }

        // Assemble unregularized condensed KKT
        let t0_asm = Instant::now();
        let delta_c = (1e-8 * mu.powf(0.25)).clamp(1e-12, 1e-7);
        obj_scaled = model.assemble_kkt_and_residuals(
            &vm,
            &va,
            &pg,
            &qg,
            &b_sw,
            &sto_dis,
            &sto_ch,
            &dl_p,
            &dl_q,
            &sp_pos,
            &sp_neg,
            &sq_pos,
            &sq_neg,
            &th_sig_f,
            &th_sig_t,
            &lam_p,
            &lam_q,
            &nu,
            &slack,
            &nu_gpq,
            &s_gpq,
            &nu_dlpq,
            &s_dlpq,
            &p_calc,
            &q_calc,
            &sigma_vm,
            &sigma_pg,
            &sigma_qg,
            &sigma_sw,
            &sigma_dis,
            &sigma_ch,
            &sigma_dlp,
            &sigma_dlq,
            &sigma_spp,
            &sigma_spn,
            &sigma_sqp,
            &sigma_sqn,
            &sigma_thf,
            &sigma_tht,
            0.0,
            delta_c,
            kkt,
            &mut grad_vm,
            &mut grad_va,
            &mut grad_pg,
            &mut grad_qg,
            &mut grad_sw,
            &mut grad_dis,
            &mut grad_ch,
            &mut grad_dlp,
            &mut grad_dlq,
            &mut grad_spp,
            &mut grad_spn,
            &mut grad_sqp,
            &mut grad_sqn,
            &mut grad_thf,
            &mut grad_tht,
            &mut gen_minv,
            &mut dl_minv,
            &mut d_sw,
            &mut d_dis,
            &mut d_ch,
            &mut d_spp,
            &mut d_spn,
            &mut d_sqp,
            &mut d_sqn,
            &mut h_thf,
            &mut h_tht,
            &mut w_thf,
            &mut w_tht,
            &mut th_grad_from,
            &mut th_grad_to,
            &mut y_edge_aux,
            &mut th_h_buf,
            &mut ext_state,
            &mut ext_work,
        );
        t_asm += t0_asm.elapsed().as_secs_f64();

        // Dual infeasibility (scaled by s_d, matching Ipopt)
        let mut inf_du_raw = 0.0_f64;
        ext_state.accum_dual_inf(&mut inf_du_raw);
        for i in 0..n_bus {
            if !model.vm_fixed[i] {
                inf_du_raw = inf_du_raw.max((grad_vm[i] - zl_vm[i] + zu_vm[i]).abs());
            }
            if !model.is_slack[i] {
                inf_du_raw = inf_du_raw.max(grad_va[i].abs());
            }
        }
        for (g, gd) in model.gens.iter().enumerate() {
            if !gd.p_fixed {
                inf_du_raw = inf_du_raw.max((grad_pg[g] - zl_pg[g] + zu_pg[g]).abs());
            }
            if !gd.q_fixed {
                inf_du_raw = inf_du_raw.max((grad_qg[g] - zl_qg[g] + zu_qg[g]).abs());
            }
        }
        for (si, sh) in model.shunts.iter().enumerate() {
            if !sh.b_fixed {
                inf_du_raw = inf_du_raw.max((grad_sw[si] - zl_sw[si] + zu_sw[si]).abs());
            }
        }
        for (s, sd) in model.storage.iter().enumerate() {
            if !sd.dis_fixed {
                inf_du_raw = inf_du_raw.max((grad_dis[s] - zl_dis[s] + zu_dis[s]).abs());
            }
            if !sd.ch_fixed {
                inf_du_raw = inf_du_raw.max((grad_ch[s] - zl_ch[s] + zu_ch[s]).abs());
            }
        }
        for (k, dld) in model.dloads.iter().enumerate() {
            if !dld.p_fixed {
                inf_du_raw = inf_du_raw.max((grad_dlp[k] - zl_dlp[k] + zu_dlp[k]).abs());
            }
            if !dld.q_fixed {
                inf_du_raw = inf_du_raw.max((grad_dlq[k] - zl_dlq[k] + zu_dlq[k]).abs());
            }
        }
        for i in 0..n_psl {
            inf_du_raw = inf_du_raw
                .max((grad_spp[i] - zl_spp[i] + zu_spp[i]).abs())
                .max((grad_spn[i] - zl_spn[i] + zu_spn[i]).abs());
        }
        for i in 0..n_qsl {
            inf_du_raw = inf_du_raw
                .max((grad_sqp[i] - zl_sqp[i] + zu_sqp[i]).abs())
                .max((grad_sqn[i] - zl_sqn[i] + zu_sqn[i]).abs());
        }
        for l in 0..n_thsl {
            inf_du_raw = inf_du_raw
                .max((grad_thf[l] - zl_thf[l] + zu_thf[l]).abs())
                .max((grad_tht[l] - zl_tht[l] + zu_tht[l]).abs());
        }
        let inf_du = inf_du_raw / s_d;
        let inf_compl = max_compl / s_d;

        final_primal_inf = inf_pr;
        final_dual_inf = inf_du;
        final_compl_inf = inf_compl;

        let strict_ok = inf_pr <= tol && inf_du <= tol && inf_compl <= tol;
        let acceptable_ok = inf_pr <= tol
            && inf_compl <= (tol * 10.0).max(1e-6)
            && inf_du <= (tol * 100.0).max(1e-4);
        if acceptable_ok {
            acceptable_streak += 1;
        } else {
            acceptable_streak = 0;
        }
        if strict_ok || acceptable_streak >= 3 {
            if verbose {
                eprintln!(
                    "{:>4} {:>14.6e} {:>10.2e} {:>10.2e} {:>10.2e} {:>9.2e}  CONVERGED{}",
                    iter,
                    obj_scaled / model.obj_scale,
                    inf_pr,
                    inf_du,
                    inf_compl,
                    mu,
                    if strict_ok { "" } else { " (acceptable)" }
                );
                eprintln!(
                    "Surge-IPM phase times: asm={:.3}s fact={:.3}s solve={:.3}s ls={:.3}s total={:.3}s",
                    t_asm,
                    t_fact,
                    t_solve,
                    t_ls,
                    start.elapsed().as_secs_f64()
                );
            }
            converged = true;
            break;
        }

        // Factorize with pre-equilibration inertia regularization (exact Haynsworth inertia when bordered)
        let t0_fact = Instant::now();
        let target_inertia = 2 * n_bus;
        let (target_b_pos, target_b_neg) = if bl.m > 0 {
            ext_work.border.expected_inertia()
        } else {
            (0, 0)
        };
        let border_opt = if bl.m > 0 {
            Some(&ext_work.border)
        } else {
            None
        };
        let mut dc_extra = 0.0_f64;
        let (mut inertia, mut in_s) =
            kkt.factorize_bordered(border_opt, use_parallel, delta_w, dc_extra);
        let mut inertia_ok = inertia.n_pos == target_inertia
            && inertia.n_neg == target_inertia
            && inertia.n_zero == 0
            && in_s.n_pos == target_b_pos
            && in_s.n_neg == target_b_neg
            && in_s.n_zero == 0;
        let mut n_retries = 0usize;

        if !inertia_ok {
            let mut trial_dw = if prev_delta_w > 0.0 {
                (prev_delta_w * 0.33).max(1e-4)
            } else {
                1e-4
            };
            for attempt in 0..8 {
                n_retries = attempt + 1;
                if inertia.n_zero > 0 || in_s.n_zero > 0 {
                    dc_extra = (dc_extra * 100.0).clamp(1e-8, 1e-4);
                }
                delta_w = trial_dw;
                let pair = kkt.factorize_bordered(border_opt, use_parallel, delta_w, dc_extra);
                inertia = pair.0;
                in_s = pair.1;
                inertia_ok = inertia.n_pos == target_inertia
                    && inertia.n_neg == target_inertia
                    && inertia.n_zero == 0
                    && in_s.n_pos == target_b_pos
                    && in_s.n_neg == target_b_neg
                    && in_s.n_zero == 0;
                if inertia_ok {
                    break;
                }
                trial_dw = (trial_dw * 10.0).min(1e4);
            }
            prev_delta_w = delta_w;
        } else if delta_w > 0.0 {
            prev_delta_w = delta_w;
            delta_w = if delta_w > 1e-8 { delta_w * 0.25 } else { 0.0 };
        }
        t_fact += t0_fact.elapsed().as_secs_f64();

        // --- 2. Predictor (affine-scaling) step: γ = 0 ---
        let t0_solve = Instant::now();
        solve_condensed_step(
            model,
            kkt,
            use_parallel,
            0,
            0.0,
            None,
            &vm,
            &pg,
            &qg,
            &b_sw,
            &sto_dis,
            &sto_ch,
            &dl_p,
            &dl_q,
            &sp_pos,
            &sp_neg,
            &sq_pos,
            &sq_neg,
            &th_sig_f,
            &th_sig_t,
            &lam_q,
            &nu,
            &slack,
            &nu_gpq,
            &s_gpq,
            &nu_dlpq,
            &s_dlpq,
            &zl_vm,
            &zu_vm,
            &zl_pg,
            &zu_pg,
            &zl_qg,
            &zu_qg,
            &zl_sw,
            &zu_sw,
            &zl_dis,
            &zu_dis,
            &zl_ch,
            &zu_ch,
            &zl_dlp,
            &zu_dlp,
            &zl_dlq,
            &zu_dlq,
            &zl_spp,
            &zu_spp,
            &zl_spn,
            &zu_spn,
            &zl_sqp,
            &zu_sqp,
            &zl_sqn,
            &zu_sqn,
            &zl_thf,
            &zu_thf,
            &zl_tht,
            &zu_tht,
            &hp,
            &hq,
            &c_val,
            &c_gpq,
            &c_dlpq,
            &grad_vm,
            &grad_va,
            &grad_pg,
            &grad_qg,
            &grad_sw,
            &grad_dis,
            &grad_ch,
            &grad_dlp,
            &grad_dlq,
            &grad_spp,
            &grad_spn,
            &grad_sqp,
            &grad_sqn,
            &grad_thf,
            &grad_tht,
            &gen_minv,
            &dl_minv,
            &d_sw,
            &d_dis,
            &d_ch,
            &d_spp,
            &d_spn,
            &d_sqp,
            &d_sqn,
            &h_thf,
            &h_tht,
            &w_thf,
            &w_tht,
            &th_grad_from,
            &th_grad_to,
            &ext_state,
            &ext_work,
            &mut rhs,
            &mut rhs_y,
            &mut aff,
        );

        let (mut alpha_p_aff, mut alpha_d_aff) = compute_max_steps(
            model, &vm, &pg, &qg, &b_sw, &sto_dis, &sto_ch, &dl_p, &dl_q, &sp_pos, &sp_neg,
            &sq_pos, &sq_neg, &th_sig_f, &th_sig_t, &slack, &nu, &s_gpq, &nu_gpq, &s_dlpq,
            &nu_dlpq, &zl_vm, &zu_vm, &zl_pg, &zu_pg, &zl_qg, &zu_qg, &zl_sw, &zu_sw, &zl_dis,
            &zu_dis, &zl_ch, &zu_ch, &zl_dlp, &zu_dlp, &zl_dlq, &zu_dlq, &zl_spp, &zu_spp, &zl_spn,
            &zu_spn, &zl_sqp, &zu_sqp, &zl_sqn, &zu_sqn, &zl_thf, &zu_thf, &zl_tht, &zu_tht, &aff,
            1.0,
        );
        ext_state.max_step(&aff.ext, 1.0, &mut alpha_p_aff, &mut alpha_d_aff);

        let mu_aff = compute_trial_mu(
            model,
            n_compl_f,
            &vm,
            &pg,
            &qg,
            &b_sw,
            &sto_dis,
            &sto_ch,
            &dl_p,
            &dl_q,
            &sp_pos,
            &sp_neg,
            &sq_pos,
            &sq_neg,
            &th_sig_f,
            &th_sig_t,
            &slack,
            &nu,
            &s_gpq,
            &nu_gpq,
            &s_dlpq,
            &nu_dlpq,
            &zl_vm,
            &zu_vm,
            &zl_pg,
            &zu_pg,
            &zl_qg,
            &zu_qg,
            &zl_sw,
            &zu_sw,
            &zl_dis,
            &zu_dis,
            &zl_ch,
            &zu_ch,
            &zl_dlp,
            &zu_dlp,
            &zl_dlq,
            &zu_dlq,
            &zl_spp,
            &zu_spp,
            &zl_spn,
            &zu_spn,
            &zl_sqp,
            &zu_sqp,
            &zl_sqn,
            &zu_sqn,
            &zl_thf,
            &zu_thf,
            &zl_tht,
            &zu_tht,
            &aff,
            alpha_p_aff,
            alpha_d_aff,
        ) + ext_state.trial_compl(&aff.ext, alpha_p_aff, alpha_d_aff) / n_compl_f;
        let ratio = (mu_aff / mu).clamp(0.0, 1.0);
        let mut sigma = (ratio * ratio * ratio).clamp(1e-4, 0.5);
        if alpha_p_aff < 0.2 || alpha_d_aff < 0.2 {
            sigma = sigma.max(0.25);
        }
        let kkt_err = inf_pr.max(inf_du);
        if alpha_p_aff < 0.8 && kkt_err > 1000.0 * mu {
            sigma = sigma.max(0.3);
        }
        let mu_floor = (0.05 * tol).min(mu);
        let gamma = (sigma * mu).max(mu_floor);
        let use_mehrotra = alpha_p_aff > 0.1 && alpha_d_aff > 0.1 && inf_pr < 10.0;

        // --- 3. Corrector + centering step ---
        let corr_refine = if inertia_ok && inf_pr < 1e-3 {
            if tol < 1e-7 { 2 } else { 1 }
        } else {
            0
        };
        solve_condensed_step(
            model,
            kkt,
            use_parallel,
            corr_refine,
            gamma,
            if use_mehrotra { Some(&aff) } else { None },
            &vm,
            &pg,
            &qg,
            &b_sw,
            &sto_dis,
            &sto_ch,
            &dl_p,
            &dl_q,
            &sp_pos,
            &sp_neg,
            &sq_pos,
            &sq_neg,
            &th_sig_f,
            &th_sig_t,
            &lam_q,
            &nu,
            &slack,
            &nu_gpq,
            &s_gpq,
            &nu_dlpq,
            &s_dlpq,
            &zl_vm,
            &zu_vm,
            &zl_pg,
            &zu_pg,
            &zl_qg,
            &zu_qg,
            &zl_sw,
            &zu_sw,
            &zl_dis,
            &zu_dis,
            &zl_ch,
            &zu_ch,
            &zl_dlp,
            &zu_dlp,
            &zl_dlq,
            &zu_dlq,
            &zl_spp,
            &zu_spp,
            &zl_spn,
            &zu_spn,
            &zl_sqp,
            &zu_sqp,
            &zl_sqn,
            &zu_sqn,
            &zl_thf,
            &zu_thf,
            &zl_tht,
            &zu_tht,
            &hp,
            &hq,
            &c_val,
            &c_gpq,
            &c_dlpq,
            &grad_vm,
            &grad_va,
            &grad_pg,
            &grad_qg,
            &grad_sw,
            &grad_dis,
            &grad_ch,
            &grad_dlp,
            &grad_dlq,
            &grad_spp,
            &grad_spn,
            &grad_sqp,
            &grad_sqn,
            &grad_thf,
            &grad_tht,
            &gen_minv,
            &dl_minv,
            &d_sw,
            &d_dis,
            &d_ch,
            &d_spp,
            &d_spn,
            &d_sqp,
            &d_sqn,
            &h_thf,
            &h_tht,
            &w_thf,
            &w_tht,
            &th_grad_from,
            &th_grad_to,
            &ext_state,
            &ext_work,
            &mut rhs,
            &mut rhs_y,
            &mut step,
        );

        let tau = (1.0 - mu).clamp(0.99, 0.99995);
        let (mut alpha_p_max, mut alpha_d_max) = compute_max_steps(
            model, &vm, &pg, &qg, &b_sw, &sto_dis, &sto_ch, &dl_p, &dl_q, &sp_pos, &sp_neg,
            &sq_pos, &sq_neg, &th_sig_f, &th_sig_t, &slack, &nu, &s_gpq, &nu_gpq, &s_dlpq,
            &nu_dlpq, &zl_vm, &zu_vm, &zl_pg, &zu_pg, &zl_qg, &zu_qg, &zl_sw, &zu_sw, &zl_dis,
            &zu_dis, &zl_ch, &zu_ch, &zl_dlp, &zu_dlp, &zl_dlq, &zu_dlq, &zl_spp, &zu_spp, &zl_spn,
            &zu_spn, &zl_sqp, &zu_sqp, &zl_sqn, &zu_sqn, &zl_thf, &zu_thf, &zl_tht, &zu_tht, &step,
            tau,
        );
        ext_state.max_step(&step.ext, tau, &mut alpha_p_max, &mut alpha_d_max);
        t_solve += t0_solve.elapsed().as_secs_f64();

        let t0_ls = Instant::now();
        if mu < 0.2 * last_mu_filter {
            filter.clear();
            last_mu_filter = mu;
        }

        let theta_cur =
            compute_theta_l1(&hp, &hq, &c_val, &slack, &c_gpq, &s_gpq, &c_dlpq, &s_dlpq)
                + ext_state.theta_l1();
        let phi_cur = compute_barrier_phi(
            model, obj_scaled, mu, &vm, &pg, &qg, &b_sw, &sto_dis, &sto_ch, &dl_p, &dl_q, &sp_pos,
            &sp_neg, &sq_pos, &sq_neg, &th_sig_f, &th_sig_t, &slack, &s_gpq, &s_dlpq,
        ) + ext_state.barrier_phi(mu);

        // --- 4. Filter backtracking line search ---
        let mut alpha_p = alpha_p_max;
        let mut accepted = false;
        let mut theta_new = theta_cur;
        let mut phi_new: f64;

        for ls in 0..16 {
            for i in 0..n_bus {
                vm_try[i] = vm[i] + alpha_p * step.dvm[i];
                va_try[i] = va[i] + alpha_p * step.dva[i];
            }
            for g in 0..n_gen {
                pg_try[g] = pg[g] + alpha_p * step.dpg[g];
                qg_try[g] = if model.gens[g].pq_eq.is_some() {
                    model.gens[g].effective_q(pg_try[g], qg[g])
                } else {
                    qg[g] + alpha_p * step.dqg[g]
                };
            }
            for si in 0..n_sw {
                b_sw_try[si] = b_sw[si] + alpha_p * step.db_sw[si];
            }
            for s in 0..n_sto {
                dis_try[s] = sto_dis[s] + alpha_p * step.ddis[s];
                ch_try[s] = sto_ch[s] + alpha_p * step.dch[s];
            }
            for k in 0..n_dl {
                dlp_try[k] = dl_p[k] + alpha_p * step.ddlp[k];
                dlq_try[k] = if model.dloads[k].pq_eq.is_some() {
                    model.dloads[k].effective_q(dlp_try[k], dl_q[k])
                } else {
                    dl_q[k] + alpha_p * step.ddlq[k]
                };
            }
            for i in 0..n_psl {
                spp_try[i] = sp_pos[i] + alpha_p * step.dspp[i];
                spn_try[i] = sp_neg[i] + alpha_p * step.dspn[i];
            }
            for i in 0..n_qsl {
                sqp_try[i] = sq_pos[i] + alpha_p * step.dsqp[i];
                sqn_try[i] = sq_neg[i] + alpha_p * step.dsqn[i];
            }
            for l in 0..n_thsl {
                thf_try[l] = th_sig_f[l] + alpha_p * step.dthf[l];
                tht_try[l] = th_sig_t[l] + alpha_p * step.dtht[l];
            }
            for r in 0..n_ineq {
                s_try[r] = slack[r] + alpha_p * step.ds[r];
            }
            for r in 0..n_gpq {
                s_gpq_try[r] = s_gpq[r] + alpha_p * step.ds_gpq[r];
            }
            for r in 0..n_dlpq {
                s_dlpq_try[r] = s_dlpq[r] + alpha_p * step.ds_dlpq[r];
            }

            let valid = vm_try.iter().all(|&v| v.is_finite() && v > 0.1)
                && va_try.iter().all(|&a| a.is_finite())
                && s_try.iter().all(|&s| s.is_finite() && s > 0.0)
                && s_gpq_try.iter().all(|&s| s.is_finite() && s > 0.0)
                && s_dlpq_try.iter().all(|&s| s.is_finite() && s > 0.0);
            if !valid {
                alpha_p *= 0.5;
                continue;
            }

            model.eval_constraints(
                &vm_try,
                &va_try,
                &pg_try,
                &qg_try,
                &b_sw_try,
                &dis_try,
                &ch_try,
                &dlp_try,
                &dlq_try,
                &spp_try,
                &spn_try,
                &sqp_try,
                &sqn_try,
                &thf_try,
                &tht_try,
                &mut p_calc_try,
                &mut q_calc_try,
                &mut hp_try,
                &mut hq_try,
                &mut c_try,
                &mut c_gpq_try,
                &mut c_dlpq_try,
            );
            ext_trial.fill_trial(&ext_state, &step.ext, alpha_p);
            {
                let (ev_in, ev_out) = ext_trial.views();
                model.eval_ext_constraints(
                    &vm_try,
                    &va_try,
                    &pg_try,
                    &mut hp_try,
                    &mut hq_try,
                    &mut c_try,
                    &mut c_gpq_try,
                    &mut c_dlpq_try,
                    ev_in,
                    ev_out,
                );
            }
            theta_new = compute_theta_l1(
                &hp_try,
                &hq_try,
                &c_try,
                &s_try,
                &c_gpq_try,
                &s_gpq_try,
                &c_dlpq_try,
                &s_dlpq_try,
            ) + ext_trial.theta_l1_trial(&ext_state, &step.ext, alpha_p);
            let obj_try = eval_scaled_objective(
                model, &pg_try, &dis_try, &ch_try, &dlp_try, &spp_try, &spn_try, &sqp_try,
                &sqn_try, &thf_try, &tht_try,
            ) + ext_state.eval_obj_scaled_trial(
                &model.ext,
                Some(&step.ext),
                alpha_p,
                model.obj_scale,
            );
            phi_new = compute_barrier_phi(
                model,
                obj_try,
                mu,
                &vm_try,
                &pg_try,
                &qg_try,
                &b_sw_try,
                &dis_try,
                &ch_try,
                &dlp_try,
                &dlq_try,
                &spp_try,
                &spn_try,
                &sqp_try,
                &sqn_try,
                &thf_try,
                &tht_try,
                &s_try,
                &s_gpq_try,
                &s_dlpq_try,
            ) + ext_state.barrier_phi_trial(&step.ext, alpha_p, mu);

            let improves_cur = theta_new <= (1.0 - 1e-5) * theta_cur
                || phi_new <= phi_cur - 1e-5 * theta_cur
                || (theta_cur < 1e-6 * (n_bus as f64) && phi_new <= phi_cur + 1e-8 * phi_cur.abs());
            let in_filter = filter
                .iter()
                .all(|&(ft, fp)| theta_new <= 0.9999 * ft || phi_new <= fp - 1e-5 * ft);

            if (improves_cur && in_filter) || ls == 15 {
                accepted = true;
                break;
            }
            alpha_p *= 0.5;
        }

        if accepted {
            if theta_new > 0.9 * theta_cur && theta_cur > 1e-8 {
                filter.push((theta_cur, phi_cur));
                if filter.len() > 25 {
                    filter.remove(0);
                }
            }
            vm.copy_from_slice(&vm_try);
            va.copy_from_slice(&va_try);
            pg.copy_from_slice(&pg_try);
            qg.copy_from_slice(&qg_try);
            b_sw.copy_from_slice(&b_sw_try);
            sto_dis.copy_from_slice(&dis_try);
            sto_ch.copy_from_slice(&ch_try);
            dl_p.copy_from_slice(&dlp_try);
            dl_q.copy_from_slice(&dlq_try);
            sp_pos.copy_from_slice(&spp_try);
            sp_neg.copy_from_slice(&spn_try);
            sq_pos.copy_from_slice(&sqp_try);
            sq_neg.copy_from_slice(&sqn_try);
            th_sig_f.copy_from_slice(&thf_try);
            th_sig_t.copy_from_slice(&tht_try);
            slack.copy_from_slice(&s_try);
            s_gpq.copy_from_slice(&s_gpq_try);
            s_dlpq.copy_from_slice(&s_dlpq_try);
            p_calc.copy_from_slice(&p_calc_try);
            q_calc.copy_from_slice(&q_calc_try);
            hp.copy_from_slice(&hp_try);
            hq.copy_from_slice(&hq_try);
            c_val.copy_from_slice(&c_try);
            c_gpq.copy_from_slice(&c_gpq_try);
            c_dlpq.copy_from_slice(&c_dlpq_try);
            ext_trial.copy_results_into(&mut ext_state);
        }
        t_ls += t0_ls.elapsed().as_secs_f64();

        // Update duals (and extension primals/duals)
        let alpha_d = alpha_d_max;
        ext_state.apply_step(&step.ext, if accepted { alpha_p } else { 0.0 }, alpha_d);
        for i in 0..n_bus {
            lam_p[i] += alpha_d * step.dlam_p[i];
            lam_q[i] += alpha_d * step.dlam_q[i];
            if !model.vm_fixed[i] {
                zl_vm[i] = (zl_vm[i] + alpha_d * step.dzl_vm[i]).max(1e-20);
                zu_vm[i] = (zu_vm[i] + alpha_d * step.dzu_vm[i]).max(1e-20);
            }
        }
        for (g, gd) in model.gens.iter().enumerate() {
            if !gd.p_fixed {
                zl_pg[g] = (zl_pg[g] + alpha_d * step.dzl_pg[g]).max(1e-20);
                zu_pg[g] = (zu_pg[g] + alpha_d * step.dzu_pg[g]).max(1e-20);
            }
            if !gd.q_fixed {
                zl_qg[g] = (zl_qg[g] + alpha_d * step.dzl_qg[g]).max(1e-20);
                zu_qg[g] = (zu_qg[g] + alpha_d * step.dzu_qg[g]).max(1e-20);
            }
        }
        for (si, sh) in model.shunts.iter().enumerate() {
            if !sh.b_fixed {
                zl_sw[si] = (zl_sw[si] + alpha_d * step.dzl_sw[si]).max(1e-20);
                zu_sw[si] = (zu_sw[si] + alpha_d * step.dzu_sw[si]).max(1e-20);
            }
        }
        for (s, sd) in model.storage.iter().enumerate() {
            if !sd.dis_fixed {
                zl_dis[s] = (zl_dis[s] + alpha_d * step.dzl_dis[s]).max(1e-20);
                zu_dis[s] = (zu_dis[s] + alpha_d * step.dzu_dis[s]).max(1e-20);
            }
            if !sd.ch_fixed {
                zl_ch[s] = (zl_ch[s] + alpha_d * step.dzl_ch[s]).max(1e-20);
                zu_ch[s] = (zu_ch[s] + alpha_d * step.dzu_ch[s]).max(1e-20);
            }
        }
        for (k, dld) in model.dloads.iter().enumerate() {
            if !dld.p_fixed {
                zl_dlp[k] = (zl_dlp[k] + alpha_d * step.dzl_dlp[k]).max(1e-20);
                zu_dlp[k] = (zu_dlp[k] + alpha_d * step.dzu_dlp[k]).max(1e-20);
            }
            if !dld.q_fixed {
                zl_dlq[k] = (zl_dlq[k] + alpha_d * step.dzl_dlq[k]).max(1e-20);
                zu_dlq[k] = (zu_dlq[k] + alpha_d * step.dzu_dlq[k]).max(1e-20);
            }
        }
        for i in 0..n_psl {
            zl_spp[i] = (zl_spp[i] + alpha_d * step.dzl_spp[i]).max(1e-20);
            zu_spp[i] = (zu_spp[i] + alpha_d * step.dzu_spp[i]).max(1e-20);
            zl_spn[i] = (zl_spn[i] + alpha_d * step.dzl_spn[i]).max(1e-20);
            zu_spn[i] = (zu_spn[i] + alpha_d * step.dzu_spn[i]).max(1e-20);
        }
        for i in 0..n_qsl {
            zl_sqp[i] = (zl_sqp[i] + alpha_d * step.dzl_sqp[i]).max(1e-20);
            zu_sqp[i] = (zu_sqp[i] + alpha_d * step.dzu_sqp[i]).max(1e-20);
            zl_sqn[i] = (zl_sqn[i] + alpha_d * step.dzl_sqn[i]).max(1e-20);
            zu_sqn[i] = (zu_sqn[i] + alpha_d * step.dzu_sqn[i]).max(1e-20);
        }
        for l in 0..n_thsl {
            zl_thf[l] = (zl_thf[l] + alpha_d * step.dzl_thf[l]).max(1e-20);
            zu_thf[l] = (zu_thf[l] + alpha_d * step.dzu_thf[l]).max(1e-20);
            zl_tht[l] = (zl_tht[l] + alpha_d * step.dzl_tht[l]).max(1e-20);
            zu_tht[l] = (zu_tht[l] + alpha_d * step.dzu_tht[l]).max(1e-20);
        }
        for (r, nu_r) in nu.iter_mut().enumerate().take(n_ineq) {
            *nu_r = (*nu_r + alpha_d * step.dnu[r]).max(1e-20);
        }
        for (r, nu_r) in nu_gpq.iter_mut().enumerate().take(n_gpq) {
            *nu_r = (*nu_r + alpha_d * step.dnu_gpq[r]).max(1e-20);
        }
        for (r, nu_r) in nu_dlpq.iter_mut().enumerate().take(n_dlpq) {
            *nu_r = (*nu_r + alpha_d * step.dnu_dlpq[r]).max(1e-20);
        }

        // Primal-dual multiplier safeguarding
        let mu_guard = gamma.max(1e-14);
        for i in 0..n_bus {
            if !model.vm_fixed[i] {
                safeguard_box(
                    vm[i],
                    model.vmin[i],
                    model.vmax[i],
                    &mut zl_vm[i],
                    &mut zu_vm[i],
                    mu_guard,
                );
            }
        }
        for (g, gd) in model.gens.iter().enumerate() {
            if !gd.p_fixed {
                safeguard_box(
                    pg[g],
                    gd.pmin,
                    gd.pmax,
                    &mut zl_pg[g],
                    &mut zu_pg[g],
                    mu_guard,
                );
            }
            if !gd.q_fixed {
                safeguard_box(
                    qg[g],
                    gd.qmin,
                    gd.qmax,
                    &mut zl_qg[g],
                    &mut zu_qg[g],
                    mu_guard,
                );
            }
        }
        for (si, sh) in model.shunts.iter().enumerate() {
            if !sh.b_fixed {
                safeguard_box(
                    b_sw[si],
                    sh.b_min,
                    sh.b_max,
                    &mut zl_sw[si],
                    &mut zu_sw[si],
                    mu_guard,
                );
            }
        }
        for (s, sd) in model.storage.iter().enumerate() {
            if !sd.dis_fixed {
                safeguard_box(
                    sto_dis[s],
                    0.0,
                    sd.dis_ub,
                    &mut zl_dis[s],
                    &mut zu_dis[s],
                    mu_guard,
                );
            }
            if !sd.ch_fixed {
                safeguard_box(
                    sto_ch[s],
                    0.0,
                    sd.ch_ub,
                    &mut zl_ch[s],
                    &mut zu_ch[s],
                    mu_guard,
                );
            }
        }
        for (k, dld) in model.dloads.iter().enumerate() {
            if !dld.p_fixed {
                safeguard_box(
                    dl_p[k],
                    dld.pmin,
                    dld.pmax,
                    &mut zl_dlp[k],
                    &mut zu_dlp[k],
                    mu_guard,
                );
            }
            if !dld.q_fixed {
                safeguard_box(
                    dl_q[k],
                    dld.qmin,
                    dld.qmax,
                    &mut zl_dlq[k],
                    &mut zu_dlq[k],
                    mu_guard,
                );
            }
        }
        for i in 0..n_psl {
            safeguard_box(
                sp_pos[i],
                0.0,
                BUS_SLACK_UB,
                &mut zl_spp[i],
                &mut zu_spp[i],
                mu_guard,
            );
            safeguard_box(
                sp_neg[i],
                0.0,
                BUS_SLACK_UB,
                &mut zl_spn[i],
                &mut zu_spn[i],
                mu_guard,
            );
        }
        for i in 0..n_qsl {
            safeguard_box(
                sq_pos[i],
                0.0,
                BUS_SLACK_UB,
                &mut zl_sqp[i],
                &mut zu_sqp[i],
                mu_guard,
            );
            safeguard_box(
                sq_neg[i],
                0.0,
                BUS_SLACK_UB,
                &mut zl_sqn[i],
                &mut zu_sqn[i],
                mu_guard,
            );
        }
        for l in 0..n_thsl {
            let ub = model.thermal[l].slack_ub;
            safeguard_box(
                th_sig_f[l],
                0.0,
                ub,
                &mut zl_thf[l],
                &mut zu_thf[l],
                mu_guard,
            );
            safeguard_box(
                th_sig_t[l],
                0.0,
                ub,
                &mut zl_tht[l],
                &mut zu_tht[l],
                mu_guard,
            );
        }
        for r in 0..n_ineq {
            let sr = slack[r].max(1e-16);
            nu[r] = nu[r].clamp(mu_guard / (1e8 * sr), 1e8 * mu_guard / sr);
        }
        for r in 0..n_gpq {
            let sr = s_gpq[r].max(1e-16);
            nu_gpq[r] = nu_gpq[r].clamp(mu_guard / (1e8 * sr), 1e8 * mu_guard / sr);
        }
        for r in 0..n_dlpq {
            let sr = s_dlpq[r].max(1e-16);
            nu_dlpq[r] = nu_dlpq[r].clamp(mu_guard / (1e8 * sr), 1e8 * mu_guard / sr);
        }
        ext_state.safeguard(mu_guard);

        if alpha_p < 1e-3 {
            small_step_streak += 1;
            if small_step_streak >= 3 {
                filter.clear();
                delta_w = (delta_w * 10.0).clamp(1e-3, 1e2);
                small_step_streak = 0;
            }
        } else {
            small_step_streak = 0;
        }

        if verbose {
            eprintln!(
                "{:>4} {:>14.6e} {:>10.2e} {:>10.2e} {:>10.2e} {:>9.2e} {:>7.4} {:>7.4} {:>6.0e} {:>6}",
                iter,
                obj_scaled / model.obj_scale,
                inf_pr,
                inf_du,
                inf_compl,
                mu,
                alpha_p,
                alpha_d,
                delta_w,
                n_retries
            );
        }
    }

    // Ensure effective Q values are synced for pq_eq devices
    for (g, gd) in model.gens.iter().enumerate() {
        if gd.pq_eq.is_some() {
            qg[g] = gd.effective_q(pg[g], qg[g]);
        }
    }
    for (k, dld) in model.dloads.iter().enumerate() {
        if dld.pq_eq.is_some() {
            dl_q[k] = dld.effective_q(dl_p[k], dl_q[k]);
        }
    }

    // Unscale objective and dual multipliers back to interval dollars and $/pu-hr
    let inv_scale = 1.0 / model.obj_scale;
    let objective = (eval_scaled_objective(
        model, &pg, &sto_dis, &sto_ch, &dl_p, &sp_pos, &sp_neg, &sq_pos, &sq_neg, &th_sig_f,
        &th_sig_t,
    ) + ext_state.eval_obj_scaled_trial(&model.ext, None, 0.0, model.obj_scale))
        * inv_scale;
    for v in &mut lam_p {
        *v *= inv_scale;
    }
    for v in &mut lam_q {
        *v *= inv_scale;
    }
    for v in &mut nu {
        *v *= inv_scale;
    }
    for v in &mut zl_vm {
        *v *= inv_scale;
    }
    for v in &mut zu_vm {
        *v *= inv_scale;
    }
    for v in &mut zl_pg {
        *v *= inv_scale;
    }
    for v in &mut zu_pg {
        *v *= inv_scale;
    }
    for v in &mut zl_qg {
        *v *= inv_scale;
    }
    for v in &mut zu_qg {
        *v *= inv_scale;
    }
    let fg_duals: Vec<f64> = (0..model.ext.flowgates.len())
        .map(|j| (ext_state.fg_hi.nu[j] - ext_state.fg_lo.nu[j]) * inv_scale)
        .collect();
    let benders_cut_duals: Vec<f64> = ext_state.cuts.nu.iter().map(|&v| v * inv_scale).collect();
    let taps = ext_state.bctrl.x[model.ext.tap_range.clone()].to_vec();
    let phases = ext_state.bctrl.x[model.ext.phase_range.clone()].to_vec();
    let x_tcsc = ext_state.bctrl.x[model.ext.tcsc_range.clone()].to_vec();

    Ok(IpmRawSolution {
        vm,
        va,
        pg,
        qg,
        b_sw,
        taps,
        phases,
        x_tcsc,
        b_svc: ext_state.svc.x,
        hvdc_p2p: ext_state.hvdc_p2p.x,
        sto_dis,
        sto_ch,
        dl_p,
        dl_q,
        sp_pos,
        sp_neg,
        sq_pos,
        sq_neg,
        th_sig_f,
        th_sig_t,
        vm_sl_hi: ext_state.vm_sl_hi.x,
        vm_sl_lo: ext_state.vm_sl_lo.x,
        ang_sl_hi: ext_state.ang_sl_hi.x,
        ang_sl_lo: ext_state.ang_sl_lo.x,
        prod_qru: ext_state.prod_qru.x,
        prod_qrd: ext_state.prod_qrd.x,
        cons_qru: ext_state.cons_qru.x,
        cons_qrd: ext_state.cons_qrd.x,
        zone_qsf: ext_state.zone_qsf.x,
        lam_p,
        lam_q,
        nu,
        fg_duals,
        benders_cut_duals,
        zl_vm,
        zu_vm,
        zl_pg,
        zu_pg,
        zl_qg,
        zu_qg,
        objective,
        iterations: iters_done,
        converged,
        final_primal_inf,
        final_dual_inf,
        final_compl_inf,
    })
}

/// Helper: compute box-constrained stationarity RHS `-grad + (gamma - cl_corr)/dl - (gamma + cu_corr)/du`.
#[inline]
fn box_rhs(grad: f64, val: f64, lo: f64, hi: f64, gamma: f64, cl_corr: f64, cu_corr: f64) -> f64 {
    let dl = (val - lo).max(1e-16);
    let du = (hi - val).max(1e-16);
    -grad + (gamma - cl_corr) / dl - (gamma + cu_corr) / du
}

/// Helper: recover box bound dual steps `(dzl, dzu)` given primal step `dx`.
#[inline]
fn box_dual_steps(
    val: f64,
    lo: f64,
    hi: f64,
    zl: f64,
    zu: f64,
    dx: f64,
    gamma: f64,
    cl_corr: f64,
    cu_corr: f64,
) -> (f64, f64) {
    let dl = (val - lo).max(1e-16);
    let du = (hi - val).max(1e-16);
    let dzl = (gamma - cl_corr - zl * dx) / dl - zl;
    let dzu = (gamma + cu_corr + zu * dx) / du - zu;
    (dzl, dzu)
}

/// Assemble the condensed `4N` RHS, solve via the already-factored `CondensedKkt`,
/// and back-substitute to recover full primal and dual steps for all standard + market variables.
#[allow(clippy::too_many_arguments)]
fn solve_condensed_step(
    model: &AcIpmModel,
    kkt: &mut CondensedKkt,
    use_parallel: bool,
    refine_steps: usize,
    gamma: f64,
    aff: Option<&IpmStep>,
    vm: &[f64],
    pg: &[f64],
    qg: &[f64],
    b_sw: &[f64],
    sto_dis: &[f64],
    sto_ch: &[f64],
    dl_p: &[f64],
    dl_q: &[f64],
    sp_pos: &[f64],
    sp_neg: &[f64],
    sq_pos: &[f64],
    sq_neg: &[f64],
    th_sig_f: &[f64],
    th_sig_t: &[f64],
    lam_q: &[f64],
    nu: &[f64],
    slack: &[f64],
    nu_gpq: &[f64],
    s_gpq: &[f64],
    nu_dlpq: &[f64],
    s_dlpq: &[f64],
    zl_vm: &[f64],
    zu_vm: &[f64],
    zl_pg: &[f64],
    zu_pg: &[f64],
    zl_qg: &[f64],
    zu_qg: &[f64],
    zl_sw: &[f64],
    zu_sw: &[f64],
    zl_dis: &[f64],
    zu_dis: &[f64],
    zl_ch: &[f64],
    zu_ch: &[f64],
    zl_dlp: &[f64],
    zu_dlp: &[f64],
    zl_dlq: &[f64],
    zu_dlq: &[f64],
    zl_spp: &[f64],
    zu_spp: &[f64],
    zl_spn: &[f64],
    zu_spn: &[f64],
    zl_sqp: &[f64],
    zu_sqp: &[f64],
    zl_sqn: &[f64],
    zu_sqn: &[f64],
    zl_thf: &[f64],
    zu_thf: &[f64],
    zl_tht: &[f64],
    zu_tht: &[f64],
    hp: &[f64],
    hq: &[f64],
    c_val: &[f64],
    c_gpq: &[f64],
    c_dlpq: &[f64],
    grad_vm: &[f64],
    grad_va: &[f64],
    grad_pg: &[f64],
    grad_qg: &[f64],
    grad_sw: &[f64],
    grad_dis: &[f64],
    grad_ch: &[f64],
    grad_dlp: &[f64],
    grad_dlq: &[f64],
    grad_spp: &[f64],
    grad_spn: &[f64],
    grad_sqp: &[f64],
    grad_sqn: &[f64],
    grad_thf: &[f64],
    grad_tht: &[f64],
    gen_minv: &[[f64; 3]],
    dl_minv: &[[f64; 3]],
    d_sw: &[f64],
    d_dis: &[f64],
    d_ch: &[f64],
    d_spp: &[f64],
    d_spn: &[f64],
    d_sqp: &[f64],
    d_sqn: &[f64],
    h_thf: &[f64],
    h_tht: &[f64],
    w_thf: &[f64],
    w_tht: &[f64],
    th_grad_from: &[[f64; 4]],
    th_grad_to: &[[f64; 4]],
    ext_state: &ExtState,
    ext_work: &ExtWork,
    rhs: &mut [f64],
    rhs_y: &mut [f64],
    out: &mut IpmStep,
) {
    let n_bus = model.n_bus;
    let n_th = model.thermal.len();
    let has_th_sl = model.has_thermal_slacks();
    let q_res_active = model.ext.q_res.active;
    let has_cuts = !model.ext.benders_cuts.is_empty();
    let bl = model.ext.border_layout();
    rhs_y.fill(0.0);
    const BUS_SLACK_UB: f64 = 10.0;

    // 1. Initialize bus RHS: primal Vm, Va stationarity and equality residuals -h_P, -h_Q
    for i in 0..n_bus {
        let base = 4 * i;
        if model.vm_fixed[i] {
            rhs[base + DOF_VM] = 0.0;
        } else {
            let (cl, cu) = match aff {
                Some(a) => (a.dvm[i] * a.dzl_vm[i], a.dvm[i] * a.dzu_vm[i]),
                None => (0.0, 0.0),
            };
            rhs[base + DOF_VM] = box_rhs(
                grad_vm[i],
                vm[i],
                model.vmin[i],
                model.vmax[i],
                gamma,
                cl,
                cu,
            );
        }
        rhs[base + DOF_VA] = if model.is_slack[i] { 0.0 } else { -grad_va[i] };
        rhs[base + DOF_LP] = -hp[i];
        rhs[base + DOF_LQ] = -hq[i];
    }

    // 2a. Eliminate generator RHS (including local P-Q inequalities / pq_eq) into bus (λ_P, λ_Q)
    for (g, gd) in model.gens.iter().enumerate() {
        let mut rhs_p = if gd.p_fixed {
            0.0
        } else {
            let (cl, cu) = match aff {
                Some(a) => (a.dpg[g] * a.dzl_pg[g], a.dpg[g] * a.dzu_pg[g]),
                None => (0.0, 0.0),
            };
            box_rhs(grad_pg[g], pg[g], gd.pmin, gd.pmax, gamma, cl, cu)
        };
        let mut rhs_q = if gd.q_fixed {
            0.0
        } else {
            let (cl, cu) = match aff {
                Some(a) => (a.dqg[g] * a.dzl_qg[g], a.dqg[g] * a.dzu_qg[g]),
                None => (0.0, 0.0),
            };
            box_rhs(grad_qg[g], qg[g], gd.qmin, gd.qmax, gamma, cl, cu)
        };

        let rhs_qru = if q_res_active {
            ext_state
                .prod_qru
                .rhs_at(g, gamma, aff.map(|a| &a.ext.prod_qru))
        } else {
            0.0
        };
        let rhs_qrd = if q_res_active {
            ext_state
                .prod_qrd
                .rhs_at(g, gamma, aff.map(|a| &a.ext.prod_qrd))
        } else {
            0.0
        };

        if q_res_active && gd.pq_eq.is_none() {
            // Exact saddle-point local RHS condensation (no nu/s blowup!)
            let k_iq = gd.pq_ineq_range.len();
            let mut r_iq = vec![0.0_f64; k_iq];
            for (loc, r) in gd.pq_ineq_range.clone().enumerate() {
                let rc = c_gpq[r] + s_gpq[r];
                let c_corr = aff.map_or(0.0, |a| a.ds_gpq[r] * a.dnu_gpq[r]);
                let val = nu_gpq[r] * (s_gpq[r] - rc) - (gamma - c_corr);
                r_iq[loc] = val;
                out.dnu_gpq[r] = val; // stash r_iq for back-sub
            }
            out.dpg[g] = rhs_p;
            out.dqg[g] = rhs_q;
            out.ext.prod_qru.dx[g] = rhs_qru;
            out.ext.prod_qrd.dx[g] = rhs_qrd;
            let mut tmp_dnu = vec![0.0_f64; k_iq];
            let dv =
                ext_work.gen_elim4[g].solve([rhs_p, rhs_q, rhs_qru, rhs_qrd], &r_iq, &mut tmp_dnu);
            rhs[4 * gd.bus + DOF_LP] += dv[0];
            rhs[4 * gd.bus + DOF_LQ] += dv[1];
            for &zi in &model.ext.q_res.prod_up_zones[g] {
                rhs_y[bl.qzone_offset + zi] += dv[2];
            }
            for &zi in &model.ext.q_res.prod_dn_zones[g] {
                rhs_y[bl.qzone_offset + zi] += dv[3];
            }
            if has_cuts {
                for &(c_idx, a_c) in &model.ext.gen_cuts[g] {
                    rhs_y[bl.cut_offset + c_idx] -= a_c * dv[0];
                }
            }
        } else {
            for r in gd.pq_ineq_range.clone() {
                let iq = &model.gen_pq_ineqs[r];
                let sr = s_gpq[r].max(1e-16);
                let rc = c_gpq[r] + s_gpq[r];
                let c_corr = aff.map_or(0.0, |a| a.ds_gpq[r] * a.dnu_gpq[r]);
                let nu_tilde = (nu_gpq[r] * rc + gamma - c_corr) / sr - nu_gpq[r];
                out.dnu_gpq[r] = nu_tilde;
                if let Some((slope, _)) = gd.pq_eq {
                    rhs_p -= nu_tilde * (iq.a + iq.b * slope);
                } else {
                    rhs_p -= nu_tilde * iq.a;
                    rhs_q -= nu_tilde * iq.b;
                }
            }

            out.dpg[g] = rhs_p;
            out.dqg[g] = rhs_q;
            if let Some((slope, _)) = gd.pq_eq {
                let inv = gen_minv[g];
                if !gd.p_fixed {
                    let dp0 = rhs_p * inv[0];
                    rhs[4 * gd.bus + DOF_LP] += dp0;
                    rhs[4 * gd.bus + DOF_LQ] += slope * dp0;
                    if has_cuts {
                        for &(c_idx, a_c) in &model.ext.gen_cuts[g] {
                            rhs_y[bl.cut_offset + c_idx] -= a_c * dp0;
                        }
                    }
                }
            } else {
                let inv = gen_minv[g];
                let dp0 = inv[0] * rhs_p + inv[1] * rhs_q;
                let dq0 = inv[1] * rhs_p + inv[2] * rhs_q;
                rhs[4 * gd.bus + DOF_LP] += dp0;
                rhs[4 * gd.bus + DOF_LQ] += dq0;
                if has_cuts {
                    for &(c_idx, a_c) in &model.ext.gen_cuts[g] {
                        rhs_y[bl.cut_offset + c_idx] -= a_c * dp0;
                    }
                }
            }
        }
    }

    // 2b. Eliminate native storage RHS into bus λ_P
    for (s, sd) in model.storage.iter().enumerate() {
        if !sd.dis_fixed {
            let (cl, cu) = match aff {
                Some(a) => (a.ddis[s] * a.dzl_dis[s], a.ddis[s] * a.dzu_dis[s]),
                None => (0.0, 0.0),
            };
            let rhs_d = box_rhs(grad_dis[s], sto_dis[s], 0.0, sd.dis_ub, gamma, cl, cu);
            out.ddis[s] = rhs_d;
            rhs[4 * sd.bus + DOF_LP] += rhs_d / d_dis[s];
        } else {
            out.ddis[s] = 0.0;
        }
        if !sd.ch_fixed {
            let (cl, cu) = match aff {
                Some(a) => (a.dch[s] * a.dzl_ch[s], a.dch[s] * a.dzu_ch[s]),
                None => (0.0, 0.0),
            };
            let rhs_c = box_rhs(grad_ch[s], sto_ch[s], 0.0, sd.ch_ub, gamma, cl, cu);
            out.dch[s] = rhs_c;
            rhs[4 * sd.bus + DOF_LP] -= rhs_c / d_ch[s];
        } else {
            out.dch[s] = 0.0;
        }
    }

    // 2c. Eliminate dispatchable load RHS into bus (λ_P, λ_Q)
    for (k, dld) in model.dloads.iter().enumerate() {
        let mut rhs_p = if dld.p_fixed {
            0.0
        } else {
            let (cl, cu) = match aff {
                Some(a) => (a.ddlp[k] * a.dzl_dlp[k], a.ddlp[k] * a.dzu_dlp[k]),
                None => (0.0, 0.0),
            };
            box_rhs(grad_dlp[k], dl_p[k], dld.pmin, dld.pmax, gamma, cl, cu)
        };
        let mut rhs_q = if dld.q_fixed {
            0.0
        } else {
            let (cl, cu) = match aff {
                Some(a) => (a.ddlq[k] * a.dzl_dlq[k], a.ddlq[k] * a.dzu_dlq[k]),
                None => (0.0, 0.0),
            };
            box_rhs(grad_dlq[k], dl_q[k], dld.qmin, dld.qmax, gamma, cl, cu)
        };

        let rhs_qru = if q_res_active {
            ext_state
                .cons_qru
                .rhs_at(k, gamma, aff.map(|a| &a.ext.cons_qru))
        } else {
            0.0
        };
        let rhs_qrd = if q_res_active {
            ext_state
                .cons_qrd
                .rhs_at(k, gamma, aff.map(|a| &a.ext.cons_qrd))
        } else {
            0.0
        };

        if q_res_active && dld.pq_eq.is_none() {
            let k_iq = dld.pq_ineq_range.len();
            let mut r_iq = vec![0.0_f64; k_iq];
            for (loc, r) in dld.pq_ineq_range.clone().enumerate() {
                let rc = c_dlpq[r] + s_dlpq[r];
                let c_corr = aff.map_or(0.0, |a| a.ds_dlpq[r] * a.dnu_dlpq[r]);
                let val = nu_dlpq[r] * (s_dlpq[r] - rc) - (gamma - c_corr);
                r_iq[loc] = val;
                out.dnu_dlpq[r] = val;
            }
            out.ddlp[k] = rhs_p;
            out.ddlq[k] = rhs_q;
            out.ext.cons_qru.dx[k] = rhs_qru;
            out.ext.cons_qrd.dx[k] = rhs_qrd;
            let mut tmp_dnu = vec![0.0_f64; k_iq];
            let dv =
                ext_work.dl_elim4[k].solve([rhs_p, rhs_q, rhs_qru, rhs_qrd], &r_iq, &mut tmp_dnu);
            rhs[4 * dld.bus + DOF_LP] -= dv[0];
            rhs[4 * dld.bus + DOF_LQ] -= dv[1];
            for &zi in &model.ext.q_res.cons_up_zones[k] {
                rhs_y[bl.qzone_offset + zi] += dv[2];
            }
            for &zi in &model.ext.q_res.cons_dn_zones[k] {
                rhs_y[bl.qzone_offset + zi] += dv[3];
            }
        } else {
            for r in dld.pq_ineq_range.clone() {
                let iq = &model.dl_pq_ineqs[r];
                let sr = s_dlpq[r].max(1e-16);
                let rc = c_dlpq[r] + s_dlpq[r];
                let c_corr = aff.map_or(0.0, |a| a.ds_dlpq[r] * a.dnu_dlpq[r]);
                let nu_tilde = (nu_dlpq[r] * rc + gamma - c_corr) / sr - nu_dlpq[r];
                out.dnu_dlpq[r] = nu_tilde;
                if let Some((slope, _)) = dld.pq_eq {
                    rhs_p -= nu_tilde * (iq.a + iq.b * slope);
                } else {
                    rhs_p -= nu_tilde * iq.a;
                    rhs_q -= nu_tilde * iq.b;
                }
            }

            out.ddlp[k] = rhs_p;
            out.ddlq[k] = rhs_q;
            if let Some((slope, _)) = dld.pq_eq {
                let inv = dl_minv[k];
                if !dld.p_fixed {
                    rhs[4 * dld.bus + DOF_LP] -= rhs_p * inv[0];
                    rhs[4 * dld.bus + DOF_LQ] -= slope * rhs_p * inv[0];
                }
            } else {
                let inv = dl_minv[k];
                rhs[4 * dld.bus + DOF_LP] -= inv[0] * rhs_p + inv[1] * rhs_q;
                rhs[4 * dld.bus + DOF_LQ] -= inv[1] * rhs_p + inv[2] * rhs_q;
            }
        }
    }

    // 2d. Eliminate soft bus P/Q balance slacks into bus (λ_P, λ_Q)
    if model.has_p_bus_slacks() {
        for i in 0..n_bus {
            let (clp, cup) = match aff {
                Some(a) => (a.dspp[i] * a.dzl_spp[i], a.dspp[i] * a.dzu_spp[i]),
                None => (0.0, 0.0),
            };
            let (cln, cun) = match aff {
                Some(a) => (a.dspn[i] * a.dzl_spn[i], a.dspn[i] * a.dzu_spn[i]),
                None => (0.0, 0.0),
            };
            let r_pos = box_rhs(grad_spp[i], sp_pos[i], 0.0, BUS_SLACK_UB, gamma, clp, cup);
            let r_neg = box_rhs(grad_spn[i], sp_neg[i], 0.0, BUS_SLACK_UB, gamma, cln, cun);
            out.dspp[i] = r_pos;
            out.dspn[i] = r_neg;
            rhs[4 * i + DOF_LP] -= r_pos / d_spp[i] - r_neg / d_spn[i];
        }
    }
    if model.has_q_bus_slacks() {
        for i in 0..n_bus {
            let (clp, cup) = match aff {
                Some(a) => (a.dsqp[i] * a.dzl_sqp[i], a.dsqp[i] * a.dzu_sqp[i]),
                None => (0.0, 0.0),
            };
            let (cln, cun) = match aff {
                Some(a) => (a.dsqn[i] * a.dzl_sqn[i], a.dsqn[i] * a.dzu_sqn[i]),
                None => (0.0, 0.0),
            };
            let r_pos = box_rhs(grad_sqp[i], sq_pos[i], 0.0, BUS_SLACK_UB, gamma, clp, cup);
            let r_neg = box_rhs(grad_sqn[i], sq_neg[i], 0.0, BUS_SLACK_UB, gamma, cln, cun);
            out.dsqp[i] = r_pos;
            out.dsqn[i] = r_neg;
            rhs[4 * i + DOF_LQ] -= r_pos / d_sqp[i] - r_neg / d_sqn[i];
        }
    }

    // 2e. Eliminate switched shunt RHS into bus (Vm, λ_Q)
    for (si, sh) in model.shunts.iter().enumerate() {
        if !sh.b_fixed {
            let (cl, cu) = match aff {
                Some(a) => (a.db_sw[si] * a.dzl_sw[si], a.db_sw[si] * a.dzu_sw[si]),
                None => (0.0, 0.0),
            };
            let r_sw = box_rhs(grad_sw[si], b_sw[si], sh.b_min, sh.b_max, gamma, cl, cu);
            out.db_sw[si] = r_sw;
            let i = sh.bus;
            let vi = vm[i];
            let h_vb = -2.0 * lam_q[i] * vi;
            let j_b = -(vi * vi);
            let inv_ds = 1.0 / d_sw[si];
            rhs[4 * i + DOF_VM] -= h_vb * r_sw * inv_ds;
            rhs[4 * i + DOF_LQ] -= j_b * r_sw * inv_ds;
        } else {
            out.db_sw[si] = 0.0;
        }
    }

    // 3. Eliminate branch thermal inequality RHS (with optional soft thermal slack) into bus (Vm, Va)
    for (l, tb) in model.thermal.iter().enumerate() {
        let f = tb.adm.from;
        let t = tb.adm.to;

        // From side (row l)
        let r_f = l;
        let sr = slack[r_f].max(1e-16);
        let rc = c_val[r_f] + slack[r_f];
        let c_corr = aff.map_or(0.0, |a| a.ds[r_f] * a.dnu[r_f]);
        let nu_tilde = if has_th_sl {
            let (cl, cu) = match aff {
                Some(a) => (a.dthf[l] * a.dzl_thf[l], a.dthf[l] * a.dzu_thf[l]),
                None => (0.0, 0.0),
            };
            let r_sig = box_rhs(grad_thf[l], th_sig_f[l], 0.0, tb.slack_ub, gamma, cl, cu);
            out.dthf[l] = r_sig;
            let g_sig = -2.0 * tb.s_scale * (tb.s_max_pu + th_sig_f[l]);
            w_thf[l] * (rc - sr + (gamma - c_corr) / nu[r_f].max(1e-20) + g_sig * r_sig / h_thf[l])
        } else {
            (nu[r_f] * rc + gamma - c_corr) / sr - nu[r_f]
        };
        out.dnu[r_f] = nu_tilde;
        let gf = &th_grad_from[l];
        rhs[4 * f + DOF_VM] -= nu_tilde * gf[0];
        rhs[4 * f + DOF_VA] -= nu_tilde * gf[1];
        rhs[4 * t + DOF_VM] -= nu_tilde * gf[2];
        rhs[4 * t + DOF_VA] -= nu_tilde * gf[3];

        // To side (row n_th + l)
        let r_t = n_th + l;
        let sr = slack[r_t].max(1e-16);
        let rc = c_val[r_t] + slack[r_t];
        let c_corr = aff.map_or(0.0, |a| a.ds[r_t] * a.dnu[r_t]);
        let nu_tilde = if has_th_sl {
            let (cl, cu) = match aff {
                Some(a) => (a.dtht[l] * a.dzl_tht[l], a.dtht[l] * a.dzu_tht[l]),
                None => (0.0, 0.0),
            };
            let r_sig = box_rhs(grad_tht[l], th_sig_t[l], 0.0, tb.slack_ub, gamma, cl, cu);
            out.dtht[l] = r_sig;
            let g_sig = -2.0 * tb.s_scale * (tb.s_max_pu + th_sig_t[l]);
            w_tht[l] * (rc - sr + (gamma - c_corr) / nu[r_t].max(1e-20) + g_sig * r_sig / h_tht[l])
        } else {
            (nu[r_t] * rc + gamma - c_corr) / sr - nu[r_t]
        };
        out.dnu[r_t] = nu_tilde;
        let gt = &th_grad_to[l];
        rhs[4 * f + DOF_VM] -= nu_tilde * gt[0];
        rhs[4 * f + DOF_VA] -= nu_tilde * gt[1];
        rhs[4 * t + DOF_VM] -= nu_tilde * gt[2];
        rhs[4 * t + DOF_VA] -= nu_tilde * gt[3];
    }

    // 4. Eliminate branch angle inequality RHS (with optional soft angle slacks) into bus Va rows
    let has_ang_sl = model.ext.has_ang_slacks(model.angle.len());
    for (a_idx, ab) in model.angle.iter().enumerate() {
        let (hi_row, lo_row) = model.angle_rows[a_idx];
        if has_ang_sl {
            let r_shi = ext_state
                .ang_sl_hi
                .rhs_at(a_idx, gamma, aff.map(|a| &a.ext.ang_sl_hi));
            let r_slo = ext_state
                .ang_sl_lo
                .rhs_at(a_idx, gamma, aff.map(|a| &a.ext.ang_sl_lo));
            out.ext.ang_sl_hi.dx[a_idx] = r_shi;
            out.ext.ang_sl_lo.dx[a_idx] = r_slo;
            if let Some(r) = hi_row {
                let sr = slack[r].max(1e-16);
                let rc = c_val[r] + slack[r];
                let c_corr = aff.map_or(0.0, |a| a.ds[r] * a.dnu[r]);
                let nu_tilde = ext_work.w_ang_hi[a_idx]
                    * (rc - sr + (gamma - c_corr) / nu[r].max(1e-20)
                        - r_shi / ext_work.d_ang_hi[a_idx]);
                out.dnu[r] = nu_tilde;
                rhs[4 * ab.from + DOF_VA] -= nu_tilde;
                rhs[4 * ab.to + DOF_VA] += nu_tilde;
            }
            if let Some(r) = lo_row {
                let sr = slack[r].max(1e-16);
                let rc = c_val[r] + slack[r];
                let c_corr = aff.map_or(0.0, |a| a.ds[r] * a.dnu[r]);
                let nu_tilde = ext_work.w_ang_lo[a_idx]
                    * (rc - sr + (gamma - c_corr) / nu[r].max(1e-20)
                        - r_slo / ext_work.d_ang_lo[a_idx]);
                out.dnu[r] = nu_tilde;
                rhs[4 * ab.from + DOF_VA] += nu_tilde;
                rhs[4 * ab.to + DOF_VA] -= nu_tilde;
            }
        } else {
            if let Some(r) = hi_row {
                let sr = slack[r].max(1e-16);
                let rc = c_val[r] + slack[r];
                let c_corr = aff.map_or(0.0, |a| a.ds[r] * a.dnu[r]);
                let nu_tilde = (nu[r] * rc + gamma - c_corr) / sr - nu[r];
                out.dnu[r] = nu_tilde;
                rhs[4 * ab.from + DOF_VA] -= nu_tilde;
                rhs[4 * ab.to + DOF_VA] += nu_tilde;
            }
            if let Some(r) = lo_row {
                let sr = slack[r].max(1e-16);
                let rc = c_val[r] + slack[r];
                let c_corr = aff.map_or(0.0, |a| a.ds[r] * a.dnu[r]);
                let nu_tilde = (nu[r] * rc + gamma - c_corr) / sr - nu[r];
                out.dnu[r] = nu_tilde;
                rhs[4 * ab.from + DOF_VA] += nu_tilde;
                rhs[4 * ab.to + DOF_VA] -= nu_tilde;
            }
        }
    }

    // 4b. Eliminate extended local controls: SVC, branch controls, HVDC P2P, VM slacks.
    for (si, sv) in model.ext.svc.iter().enumerate() {
        if !sv.b_fixed {
            let r_svc = ext_state.svc.rhs_at(si, gamma, aff.map(|a| &a.ext.svc));
            out.ext.svc.dx[si] = r_svc;
            let i = sv.bus;
            let vi = vm[i];
            let h_vb = -2.0 * lam_q[i] * vi;
            let j_b = -(vi * vi);
            let inv_ds = 1.0 / ext_work.d_svc[si];
            rhs[4 * i + DOF_VM] -= h_vb * r_svc * inv_ds;
            rhs[4 * i + DOF_LQ] -= j_b * r_svc * inv_ds;
        } else {
            out.ext.svc.dx[si] = 0.0;
        }
    }

    for (k, bc) in model.ext.bctrl.iter().enumerate() {
        rhs_y[bl.bctrl_offset + k] = if bc.u_fixed {
            0.0
        } else {
            ext_state.bctrl.rhs_at(k, gamma, aff.map(|a| &a.ext.bctrl))
        };
    }

    for (k, l) in model.ext.hvdc_p2p.iter().enumerate() {
        if !l.p_fixed {
            let r_p = ext_state
                .hvdc_p2p
                .rhs_at(k, gamma, aff.map(|a| &a.ext.hvdc_p2p));
            out.ext.hvdc_p2p.dx[k] = r_p;
            let (j_f, j_t) = ext_work.j_p2p[k];
            let scale = r_p / ext_work.d_p2p[k];
            rhs[4 * l.from + DOF_LP] -= j_f * scale;
            rhs[4 * l.to + DOF_LP] -= j_t * scale;
        } else {
            out.ext.hvdc_p2p.dx[k] = 0.0;
        }
    }

    if model.ext.has_vm_slacks() {
        for i in 0..n_bus {
            let r_hi = ext_state
                .vm_sl_hi
                .rhs_at(i, gamma, aff.map(|a| &a.ext.vm_sl_hi));
            let r_lo = ext_state
                .vm_sl_lo
                .rhs_at(i, gamma, aff.map(|a| &a.ext.vm_sl_lo));
            out.ext.vm_sl_hi.dx[i] = r_hi;
            out.ext.vm_sl_lo.dx[i] = r_lo;

            let s_h = ext_state.vm_ineq_hi.s[i].max(1e-16);
            let nu_h = ext_state.vm_ineq_hi.nu[i].max(1e-20);
            let rc_h = ext_state.vm_ineq_hi.c[i] + ext_state.vm_ineq_hi.s[i];
            let cc_h = aff.map_or(0.0, |a| a.ext.vm_ineq_hi.ds[i] * a.ext.vm_ineq_hi.dnu[i]);
            let nt_h = ext_work.w_vm_hi[i]
                * (rc_h - s_h + (gamma - cc_h) / nu_h - r_hi / ext_work.d_vm_hi[i]);
            out.ext.vm_ineq_hi.dnu[i] = nt_h;

            let s_l = ext_state.vm_ineq_lo.s[i].max(1e-16);
            let nu_l = ext_state.vm_ineq_lo.nu[i].max(1e-20);
            let rc_l = ext_state.vm_ineq_lo.c[i] + ext_state.vm_ineq_lo.s[i];
            let cc_l = aff.map_or(0.0, |a| a.ext.vm_ineq_lo.ds[i] * a.ext.vm_ineq_lo.dnu[i]);
            let nt_l = ext_work.w_vm_lo[i]
                * (rc_l - s_l + (gamma - cc_l) / nu_l - r_lo / ext_work.d_vm_lo[i]);
            out.ext.vm_ineq_lo.dnu[i] = nt_l;

            rhs[4 * i + DOF_VM] += nt_l - nt_h;
        }
    }

    // 4c. Border RHS assembly: flowgates/interfaces, Benders cuts, Q-reserve zones, explicit HVDC.
    for j in 0..model.ext.flowgates.len() {
        let s_h = ext_state.fg_hi.s[j].max(1e-16);
        let nu_h = ext_state.fg_hi.nu[j];
        let rc_h = ext_state.fg_hi.c[j] + ext_state.fg_hi.s[j];
        let cc_h = aff.map_or(0.0, |a| a.ext.fg_hi.ds[j] * a.ext.fg_hi.dnu[j]);
        let nt_h = (nu_h * rc_h + gamma - cc_h) / s_h - nu_h;
        out.ext.fg_hi.dnu[j] = nt_h;

        let s_l = ext_state.fg_lo.s[j].max(1e-16);
        let nu_l = ext_state.fg_lo.nu[j];
        let rc_l = ext_state.fg_lo.c[j] + ext_state.fg_lo.s[j];
        let cc_l = aff.map_or(0.0, |a| a.ext.fg_lo.ds[j] * a.ext.fg_lo.dnu[j]);
        let nt_l = (nu_l * rc_l + gamma - cc_l) / s_l - nu_l;
        out.ext.fg_lo.dnu[j] = nt_l;

        let w_tot = (ext_work.fg_w_hi[j] + ext_work.fg_w_lo[j]).max(1e-30);
        rhs_y[bl.fg_offset + j] = -(nt_h - nt_l) / w_tot;
    }

    for c_idx in 0..model.ext.benders_cuts.len() {
        let rc = ext_state.cuts.c[c_idx] + ext_state.cuts.s[c_idx];
        let nu_c = ext_state.cuts.nu[c_idx].max(1e-20);
        let cc = aff.map_or(0.0, |a| a.ext.cuts.ds[c_idx] * a.ext.cuts.dnu[c_idx]);
        rhs_y[bl.cut_offset + c_idx] += -rc + ext_state.cuts.s[c_idx] - (gamma - cc) / nu_c;
    }

    if q_res_active {
        for zi in 0..model.ext.q_res.zones.len() {
            let r_sf = ext_state
                .zone_qsf
                .rhs_at(zi, gamma, aff.map(|a| &a.ext.zone_qsf));
            out.ext.zone_qsf.dx[zi] = r_sf;
            let rc = ext_state.zone_ineq.c[zi] + ext_state.zone_ineq.s[zi];
            let nu_z = ext_state.zone_ineq.nu[zi].max(1e-20);
            let cc = aff.map_or(0.0, |a| a.ext.zone_ineq.ds[zi] * a.ext.zone_ineq.dnu[zi]);
            rhs_y[bl.qzone_offset + zi] +=
                -rc + ext_state.zone_ineq.s[zi] - (gamma - cc) / nu_z + r_sf / ext_work.d_qsf[zi];
        }
    }

    if bl.n_dc_bus > 0 || bl.n_conv > 0 {
        for d in 0..bl.n_dc_bus {
            rhs_y[bl.hvdc_vdc_offset + d] =
                ext_state
                    .hvdc_vdc
                    .rhs_at(d, gamma, aff.map(|a| &a.ext.hvdc_vdc));
            rhs_y[bl.hvdc_kcl_offset + d] = -ext_state.hvdc_res_kcl[d];
        }
        for k in 0..bl.n_conv {
            rhs_y[bl.hvdc_pconv_offset + k] =
                ext_state
                    .hvdc_pconv
                    .rhs_at(k, gamma, aff.map(|a| &a.ext.hvdc_pconv));
            rhs_y[bl.hvdc_qconv_offset + k] =
                ext_state
                    .hvdc_qconv
                    .rhs_at(k, gamma, aff.map(|a| &a.ext.hvdc_qconv));
            rhs_y[bl.hvdc_iconv_offset + k] =
                ext_state
                    .hvdc_iconv
                    .rhs_at(k, gamma, aff.map(|a| &a.ext.hvdc_iconv));
            rhs_y[bl.hvdc_ieq_offset + k] = -ext_state.hvdc_res_ieq[k];
            rhs_y[bl.hvdc_dcctrl_offset + k] = -ext_state.hvdc_res_dcctrl[k];
            rhs_y[bl.hvdc_acctrl_offset + k] = -ext_state.hvdc_res_acctrl[k];
        }
    }

    // Ensure locked DOFs have zero RHS
    for i in 0..n_bus {
        if model.is_slack[i] {
            rhs[4 * i + DOF_VA] = 0.0;
        }
        if model.vm_fixed[i] {
            rhs[4 * i + DOF_VM] = 0.0;
        }
    }

    // 5. Solve the condensed (and optionally bordered) KKT system!
    kkt.solve_bordered_in_place(rhs, rhs_y, use_parallel, refine_steps);
    if bl.m > 0 {
        out.ext.dy_border.copy_from_slice(rhs_y);
    }

    // 6. Unpack (ΔVm, ΔVa, Δλ_P, Δλ_Q) and recover Vm bound dual steps
    for i in 0..n_bus {
        let base = 4 * i;
        let dvm = if model.vm_fixed[i] {
            0.0
        } else {
            rhs[base + DOF_VM]
        };
        let dva = if model.is_slack[i] {
            0.0
        } else {
            rhs[base + DOF_VA]
        };
        out.dvm[i] = dvm;
        out.dva[i] = dva;
        out.dlam_p[i] = rhs[base + DOF_LP];
        out.dlam_q[i] = rhs[base + DOF_LQ];

        if model.vm_fixed[i] {
            out.dzl_vm[i] = 0.0;
            out.dzu_vm[i] = 0.0;
        } else {
            let (cl, cu) = match aff {
                Some(a) => (a.dvm[i] * a.dzl_vm[i], a.dvm[i] * a.dzu_vm[i]),
                None => (0.0, 0.0),
            };
            let (dzl, dzu) = box_dual_steps(
                vm[i],
                model.vmin[i],
                model.vmax[i],
                zl_vm[i],
                zu_vm[i],
                dvm,
                gamma,
                cl,
                cu,
            );
            out.dzl_vm[i] = dzl;
            out.dzu_vm[i] = dzu;
        }
    }

    // 7a. Recover generator steps (ΔPg, ΔQg, optional Δqru/Δqrd), bound duals, and P-Q inequality steps
    for (g, gd) in model.gens.iter().enumerate() {
        let mut rhs_p = out.dpg[g];
        let rhs_q = out.dqg[g];
        if has_cuts {
            for &(c_idx, a_c) in &model.ext.gen_cuts[g] {
                rhs_p -= a_c * rhs_y[bl.cut_offset + c_idx];
            }
        }
        let mut used_saddle = false;
        let (dp, dq, dqru, dqrd) = if let Some((slope, _)) = gd.pq_eq {
            let inv = gen_minv[g];
            if gd.p_fixed {
                (0.0, 0.0, 0.0, 0.0)
            } else {
                let dp = (rhs_p + out.dlam_p[gd.bus] + slope * out.dlam_q[gd.bus]) * inv[0];
                (dp, 0.0, 0.0, 0.0)
            }
        } else if q_res_active {
            used_saddle = true;
            let mut r_qru = out.ext.prod_qru.dx[g];
            let mut r_qrd = out.ext.prod_qrd.dx[g];
            for &zi in &model.ext.q_res.prod_up_zones[g] {
                r_qru += rhs_y[bl.qzone_offset + zi];
            }
            for &zi in &model.ext.q_res.prod_dn_zones[g] {
                r_qrd += rhs_y[bl.qzone_offset + zi];
            }
            let r_iq: Vec<f64> = gd.pq_ineq_range.clone().map(|r| out.dnu_gpq[r]).collect();
            let dv = ext_work.gen_elim4[g].solve(
                [
                    rhs_p + out.dlam_p[gd.bus],
                    rhs_q + out.dlam_q[gd.bus],
                    r_qru,
                    r_qrd,
                ],
                &r_iq,
                &mut out.dnu_gpq[gd.pq_ineq_range.clone()],
            );
            (dv[0], dv[1], dv[2], dv[3])
        } else {
            let inv = gen_minv[g];
            let tp = rhs_p + out.dlam_p[gd.bus];
            let tq = rhs_q + out.dlam_q[gd.bus];
            (
                inv[0] * tp + inv[1] * tq,
                inv[1] * tp + inv[2] * tq,
                0.0,
                0.0,
            )
        };
        out.dpg[g] = dp;
        out.dqg[g] = dq;
        if q_res_active {
            out.ext.prod_qru.dx[g] = dqru;
            out.ext.prod_qrd.dx[g] = dqrd;
            ext_state.prod_qru.recover_bound_duals_at(
                g,
                gamma,
                aff.map(|a| &a.ext.prod_qru),
                &mut out.ext.prod_qru,
            );
            ext_state.prod_qrd.recover_bound_duals_at(
                g,
                gamma,
                aff.map(|a| &a.ext.prod_qrd),
                &mut out.ext.prod_qrd,
            );
        }

        if gd.p_fixed {
            out.dzl_pg[g] = 0.0;
            out.dzu_pg[g] = 0.0;
        } else {
            let (cl, cu) = match aff {
                Some(a) => (a.dpg[g] * a.dzl_pg[g], a.dpg[g] * a.dzu_pg[g]),
                None => (0.0, 0.0),
            };
            let (dzl, dzu) = box_dual_steps(
                pg[g], gd.pmin, gd.pmax, zl_pg[g], zu_pg[g], dp, gamma, cl, cu,
            );
            out.dzl_pg[g] = dzl;
            out.dzu_pg[g] = dzu;
        }
        if gd.q_fixed {
            out.dzl_qg[g] = 0.0;
            out.dzu_qg[g] = 0.0;
        } else {
            let (cl, cu) = match aff {
                Some(a) => (a.dqg[g] * a.dzl_qg[g], a.dqg[g] * a.dzu_qg[g]),
                None => (0.0, 0.0),
            };
            let (dzl, dzu) = box_dual_steps(
                qg[g], gd.qmin, gd.qmax, zl_qg[g], zu_qg[g], dq, gamma, cl, cu,
            );
            out.dzl_qg[g] = dzl;
            out.dzu_qg[g] = dzu;
        }
        for r in gd.pq_ineq_range.clone() {
            let iq = &model.gen_pq_ineqs[r];
            let mut a_dx = if let Some((slope, _)) = gd.pq_eq {
                (iq.a + iq.b * slope) * dp
            } else {
                iq.a * dp + iq.b * dq
            };
            if q_res_active {
                match iq.q_res {
                    QResRole::None => {}
                    QResRole::Up => a_dx += dqru,
                    QResRole::Down => a_dx += dqrd,
                }
            }
            let rc = c_gpq[r] + s_gpq[r];
            out.ds_gpq[r] = -rc - a_dx;
            if !used_saddle {
                out.dnu_gpq[r] += (nu_gpq[r] / s_gpq[r].max(1e-16)) * a_dx;
            }
        }
    }

    // 7b. Recover native storage steps (Δdis, Δch) and bound duals
    for (s, sd) in model.storage.iter().enumerate() {
        if sd.dis_fixed {
            out.ddis[s] = 0.0;
            out.dzl_dis[s] = 0.0;
            out.dzu_dis[s] = 0.0;
        } else {
            let dd = (out.ddis[s] + out.dlam_p[sd.bus]) / d_dis[s];
            out.ddis[s] = dd;
            let (cl, cu) = match aff {
                Some(a) => (a.ddis[s] * a.dzl_dis[s], a.ddis[s] * a.dzu_dis[s]),
                None => (0.0, 0.0),
            };
            let (dzl, dzu) = box_dual_steps(
                sto_dis[s], 0.0, sd.dis_ub, zl_dis[s], zu_dis[s], dd, gamma, cl, cu,
            );
            out.dzl_dis[s] = dzl;
            out.dzu_dis[s] = dzu;
        }
        if sd.ch_fixed {
            out.dch[s] = 0.0;
            out.dzl_ch[s] = 0.0;
            out.dzu_ch[s] = 0.0;
        } else {
            let dc = (out.dch[s] - out.dlam_p[sd.bus]) / d_ch[s];
            out.dch[s] = dc;
            let (cl, cu) = match aff {
                Some(a) => (a.dch[s] * a.dzl_ch[s], a.dch[s] * a.dzu_ch[s]),
                None => (0.0, 0.0),
            };
            let (dzl, dzu) = box_dual_steps(
                sto_ch[s], 0.0, sd.ch_ub, zl_ch[s], zu_ch[s], dc, gamma, cl, cu,
            );
            out.dzl_ch[s] = dzl;
            out.dzu_ch[s] = dzu;
        }
    }

    // 7c. Recover dispatchable load steps (ΔP_dl, ΔQ_dl, optional Δqru/Δqrd), bound duals, and P-Q inequality steps
    for (k, dld) in model.dloads.iter().enumerate() {
        let rhs_p = out.ddlp[k];
        let rhs_q = out.ddlq[k];
        let mut used_saddle = false;
        let (dp, dq, dqru, dqrd) = if let Some((slope, _)) = dld.pq_eq {
            let inv = dl_minv[k];
            if dld.p_fixed {
                (0.0, 0.0, 0.0, 0.0)
            } else {
                let dp = (rhs_p - out.dlam_p[dld.bus] - slope * out.dlam_q[dld.bus]) * inv[0];
                (dp, 0.0, 0.0, 0.0)
            }
        } else if q_res_active {
            used_saddle = true;
            let mut r_qru = out.ext.cons_qru.dx[k];
            let mut r_qrd = out.ext.cons_qrd.dx[k];
            for &zi in &model.ext.q_res.cons_up_zones[k] {
                r_qru += rhs_y[bl.qzone_offset + zi];
            }
            for &zi in &model.ext.q_res.cons_dn_zones[k] {
                r_qrd += rhs_y[bl.qzone_offset + zi];
            }
            let r_iq: Vec<f64> = dld.pq_ineq_range.clone().map(|r| out.dnu_dlpq[r]).collect();
            let dv = ext_work.dl_elim4[k].solve(
                [
                    rhs_p - out.dlam_p[dld.bus],
                    rhs_q - out.dlam_q[dld.bus],
                    r_qru,
                    r_qrd,
                ],
                &r_iq,
                &mut out.dnu_dlpq[dld.pq_ineq_range.clone()],
            );
            (dv[0], dv[1], dv[2], dv[3])
        } else {
            let inv = dl_minv[k];
            let tp = rhs_p - out.dlam_p[dld.bus];
            let tq = rhs_q - out.dlam_q[dld.bus];
            (
                inv[0] * tp + inv[1] * tq,
                inv[1] * tp + inv[2] * tq,
                0.0,
                0.0,
            )
        };
        out.ddlp[k] = dp;
        out.ddlq[k] = dq;
        if q_res_active {
            out.ext.cons_qru.dx[k] = dqru;
            out.ext.cons_qrd.dx[k] = dqrd;
            ext_state.cons_qru.recover_bound_duals_at(
                k,
                gamma,
                aff.map(|a| &a.ext.cons_qru),
                &mut out.ext.cons_qru,
            );
            ext_state.cons_qrd.recover_bound_duals_at(
                k,
                gamma,
                aff.map(|a| &a.ext.cons_qrd),
                &mut out.ext.cons_qrd,
            );
        }

        if dld.p_fixed {
            out.dzl_dlp[k] = 0.0;
            out.dzu_dlp[k] = 0.0;
        } else {
            let (cl, cu) = match aff {
                Some(a) => (a.ddlp[k] * a.dzl_dlp[k], a.ddlp[k] * a.dzu_dlp[k]),
                None => (0.0, 0.0),
            };
            let (dzl, dzu) = box_dual_steps(
                dl_p[k], dld.pmin, dld.pmax, zl_dlp[k], zu_dlp[k], dp, gamma, cl, cu,
            );
            out.dzl_dlp[k] = dzl;
            out.dzu_dlp[k] = dzu;
        }
        if dld.q_fixed {
            out.dzl_dlq[k] = 0.0;
            out.dzu_dlq[k] = 0.0;
        } else {
            let (cl, cu) = match aff {
                Some(a) => (a.ddlq[k] * a.dzl_dlq[k], a.ddlq[k] * a.dzu_dlq[k]),
                None => (0.0, 0.0),
            };
            let (dzl, dzu) = box_dual_steps(
                dl_q[k], dld.qmin, dld.qmax, zl_dlq[k], zu_dlq[k], dq, gamma, cl, cu,
            );
            out.dzl_dlq[k] = dzl;
            out.dzu_dlq[k] = dzu;
        }
        for r in dld.pq_ineq_range.clone() {
            let iq = &model.dl_pq_ineqs[r];
            let mut a_dx = if let Some((slope, _)) = dld.pq_eq {
                (iq.a + iq.b * slope) * dp
            } else {
                iq.a * dp + iq.b * dq
            };
            if q_res_active {
                match iq.q_res {
                    QResRole::None => {}
                    QResRole::Up => a_dx += dqru,
                    QResRole::Down => a_dx += dqrd,
                }
            }
            let rc = c_dlpq[r] + s_dlpq[r];
            out.ds_dlpq[r] = -rc - a_dx;
            if !used_saddle {
                out.dnu_dlpq[r] += (nu_dlpq[r] / s_dlpq[r].max(1e-16)) * a_dx;
            }
        }
    }

    // 7d. Recover soft bus P/Q slack steps & bound duals
    if model.has_p_bus_slacks() {
        for i in 0..n_bus {
            let dp = (out.dspp[i] - out.dlam_p[i]) / d_spp[i];
            let dn = (out.dspn[i] + out.dlam_p[i]) / d_spn[i];
            out.dspp[i] = dp;
            out.dspn[i] = dn;
            let (clp, cup) = match aff {
                Some(a) => (a.dspp[i] * a.dzl_spp[i], a.dspp[i] * a.dzu_spp[i]),
                None => (0.0, 0.0),
            };
            let (cln, cun) = match aff {
                Some(a) => (a.dspn[i] * a.dzl_spn[i], a.dspn[i] * a.dzu_spn[i]),
                None => (0.0, 0.0),
            };
            let (dzlp, dzup) = box_dual_steps(
                sp_pos[i],
                0.0,
                BUS_SLACK_UB,
                zl_spp[i],
                zu_spp[i],
                dp,
                gamma,
                clp,
                cup,
            );
            let (dzln, dzun) = box_dual_steps(
                sp_neg[i],
                0.0,
                BUS_SLACK_UB,
                zl_spn[i],
                zu_spn[i],
                dn,
                gamma,
                cln,
                cun,
            );
            out.dzl_spp[i] = dzlp;
            out.dzu_spp[i] = dzup;
            out.dzl_spn[i] = dzln;
            out.dzu_spn[i] = dzun;
        }
    }
    if model.has_q_bus_slacks() {
        for i in 0..n_bus {
            let dp = (out.dsqp[i] - out.dlam_q[i]) / d_sqp[i];
            let dn = (out.dsqn[i] + out.dlam_q[i]) / d_sqn[i];
            out.dsqp[i] = dp;
            out.dsqn[i] = dn;
            let (clp, cup) = match aff {
                Some(a) => (a.dsqp[i] * a.dzl_sqp[i], a.dsqp[i] * a.dzu_sqp[i]),
                None => (0.0, 0.0),
            };
            let (cln, cun) = match aff {
                Some(a) => (a.dsqn[i] * a.dzl_sqn[i], a.dsqn[i] * a.dzu_sqn[i]),
                None => (0.0, 0.0),
            };
            let (dzlp, dzup) = box_dual_steps(
                sq_pos[i],
                0.0,
                BUS_SLACK_UB,
                zl_sqp[i],
                zu_sqp[i],
                dp,
                gamma,
                clp,
                cup,
            );
            let (dzln, dzun) = box_dual_steps(
                sq_neg[i],
                0.0,
                BUS_SLACK_UB,
                zl_sqn[i],
                zu_sqn[i],
                dn,
                gamma,
                cln,
                cun,
            );
            out.dzl_sqp[i] = dzlp;
            out.dzu_sqp[i] = dzup;
            out.dzl_sqn[i] = dzln;
            out.dzu_sqn[i] = dzun;
        }
    }

    // 7e. Recover switched shunt steps & bound duals
    for (si, sh) in model.shunts.iter().enumerate() {
        if sh.b_fixed {
            out.db_sw[si] = 0.0;
            out.dzl_sw[si] = 0.0;
            out.dzu_sw[si] = 0.0;
        } else {
            let i = sh.bus;
            let vi = vm[i];
            let h_vb = -2.0 * lam_q[i] * vi;
            let j_b = -(vi * vi);
            let db = (out.db_sw[si] - h_vb * out.dvm[i] - j_b * out.dlam_q[i]) / d_sw[si];
            out.db_sw[si] = db;
            let (cl, cu) = match aff {
                Some(a) => (a.db_sw[si] * a.dzl_sw[si], a.db_sw[si] * a.dzu_sw[si]),
                None => (0.0, 0.0),
            };
            let (dzl, dzu) = box_dual_steps(
                b_sw[si], sh.b_min, sh.b_max, zl_sw[si], zu_sw[si], db, gamma, cl, cu,
            );
            out.dzl_sw[si] = dzl;
            out.dzu_sw[si] = dzu;
        }
    }

    // 8. Recover branch thermal inequality slack, dual, and optional soft thermal slack steps
    if !has_th_sl && n_th >= 4096 {
        let dvm = &out.dvm;
        let dva = &out.dva;
        let (ds_f, ds_rest) = out.ds.split_at_mut(n_th);
        let ds_t = &mut ds_rest[..n_th];
        let (dnu_f, dnu_rest) = out.dnu.split_at_mut(n_th);
        let dnu_t = &mut dnu_rest[..n_th];
        model
            .thermal
            .par_chunks(1024)
            .zip(th_grad_from.par_chunks(1024))
            .zip(th_grad_to.par_chunks(1024))
            .zip(ds_f.par_chunks_mut(1024))
            .zip(ds_t.par_chunks_mut(1024))
            .zip(dnu_f.par_chunks_mut(1024))
            .zip(dnu_t.par_chunks_mut(1024))
            .enumerate()
            .for_each(
                |(ci, ((((((tb_c, gf_c), gt_c), dsf_c), dst_c), dnuf_c), dnut_c))| {
                    let base = ci * 1024;
                    for k in 0..tb_c.len() {
                        let l = base + k;
                        let tb = &tb_c[k];
                        let f = tb.adm.from;
                        let t = tb.adm.to;
                        let dvf = dvm[f];
                        let daf = dva[f];
                        let dvt = dvm[t];
                        let dat = dva[t];

                        let r_f = l;
                        let gf = &gf_c[k];
                        let a_dv = gf[0] * dvf + gf[1] * daf + gf[2] * dvt + gf[3] * dat;
                        let rc = c_val[r_f] + slack[r_f];
                        dsf_c[k] = -rc - a_dv;
                        dnuf_c[k] += w_thf[l] * a_dv;

                        let r_t = n_th + l;
                        let gt = &gt_c[k];
                        let a_dv = gt[0] * dvf + gt[1] * daf + gt[2] * dvt + gt[3] * dat;
                        let rc = c_val[r_t] + slack[r_t];
                        dst_c[k] = -rc - a_dv;
                        dnut_c[k] += w_tht[l] * a_dv;
                    }
                },
            );
    } else {
        for (l, tb) in model.thermal.iter().enumerate() {
            let f = tb.adm.from;
            let t = tb.adm.to;
            let dvf = out.dvm[f];
            let daf = out.dva[f];
            let dvt = out.dvm[t];
            let dat = out.dva[t];

            // From side
            let r_f = l;
            let gf = &th_grad_from[l];
            let a_dv = gf[0] * dvf + gf[1] * daf + gf[2] * dvt + gf[3] * dat;
            let rc = c_val[r_f] + slack[r_f];
            let dnu_f = out.dnu[r_f] + w_thf[l] * a_dv;
            out.dnu[r_f] = dnu_f;
            if has_th_sl {
                let g_sig = -2.0 * tb.s_scale * (tb.s_max_pu + th_sig_f[l]);
                let dsig = (out.dthf[l] - g_sig * dnu_f) / h_thf[l];
                out.dthf[l] = dsig;
                out.ds[r_f] = -rc - a_dv - g_sig * dsig;
                let (cl, cu) = match aff {
                    Some(a) => (a.dthf[l] * a.dzl_thf[l], a.dthf[l] * a.dzu_thf[l]),
                    None => (0.0, 0.0),
                };
                let (dzl, dzu) = box_dual_steps(
                    th_sig_f[l],
                    0.0,
                    tb.slack_ub,
                    zl_thf[l],
                    zu_thf[l],
                    dsig,
                    gamma,
                    cl,
                    cu,
                );
                out.dzl_thf[l] = dzl;
                out.dzu_thf[l] = dzu;
            } else {
                out.ds[r_f] = -rc - a_dv;
            }

            // To side
            let r_t = n_th + l;
            let gt = &th_grad_to[l];
            let a_dv = gt[0] * dvf + gt[1] * daf + gt[2] * dvt + gt[3] * dat;
            let rc = c_val[r_t] + slack[r_t];
            let dnu_t = out.dnu[r_t] + w_tht[l] * a_dv;
            out.dnu[r_t] = dnu_t;
            if has_th_sl {
                let g_sig = -2.0 * tb.s_scale * (tb.s_max_pu + th_sig_t[l]);
                let dsig = (out.dtht[l] - g_sig * dnu_t) / h_tht[l];
                out.dtht[l] = dsig;
                out.ds[r_t] = -rc - a_dv - g_sig * dsig;
                let (cl, cu) = match aff {
                    Some(a) => (a.dtht[l] * a.dzl_tht[l], a.dtht[l] * a.dzu_tht[l]),
                    None => (0.0, 0.0),
                };
                let (dzl, dzu) = box_dual_steps(
                    th_sig_t[l],
                    0.0,
                    tb.slack_ub,
                    zl_tht[l],
                    zu_tht[l],
                    dsig,
                    gamma,
                    cl,
                    cu,
                );
                out.dzl_tht[l] = dzl;
                out.dzu_tht[l] = dzu;
            } else {
                out.ds[r_t] = -rc - a_dv;
            }
        }
    }

    for (a_idx, ab) in model.angle.iter().enumerate() {
        let ddiff = out.dva[ab.from] - out.dva[ab.to];
        let (hi_row, lo_row) = model.angle_rows[a_idx];
        if has_ang_sl {
            let r_shi = out.ext.ang_sl_hi.dx[a_idx];
            let r_slo = out.ext.ang_sl_lo.dx[a_idx];
            if let Some(r) = hi_row {
                let rc = c_val[r] + slack[r];
                let dnu_r = out.dnu[r] + ext_work.w_ang_hi[a_idx] * ddiff;
                out.dnu[r] = dnu_r;
                let dsa = (r_shi + dnu_r) / ext_work.d_ang_hi[a_idx];
                out.ext.ang_sl_hi.dx[a_idx] = dsa;
                out.ds[r] = -rc - ddiff + dsa;
            } else {
                out.ext.ang_sl_hi.dx[a_idx] = r_shi / ext_work.d_ang_hi[a_idx];
            }
            if let Some(r) = lo_row {
                let rc = c_val[r] + slack[r];
                let dnu_r = out.dnu[r] - ext_work.w_ang_lo[a_idx] * ddiff;
                out.dnu[r] = dnu_r;
                let dsa = (r_slo + dnu_r) / ext_work.d_ang_lo[a_idx];
                out.ext.ang_sl_lo.dx[a_idx] = dsa;
                out.ds[r] = -rc + ddiff + dsa;
            } else {
                out.ext.ang_sl_lo.dx[a_idx] = r_slo / ext_work.d_ang_lo[a_idx];
            }
            ext_state.ang_sl_hi.recover_bound_duals_at(
                a_idx,
                gamma,
                aff.map(|a| &a.ext.ang_sl_hi),
                &mut out.ext.ang_sl_hi,
            );
            ext_state.ang_sl_lo.recover_bound_duals_at(
                a_idx,
                gamma,
                aff.map(|a| &a.ext.ang_sl_lo),
                &mut out.ext.ang_sl_lo,
            );
        } else {
            if let Some(r) = hi_row {
                let rc = c_val[r] + slack[r];
                out.ds[r] = -rc - ddiff;
                out.dnu[r] += (nu[r] / slack[r].max(1e-16)) * ddiff;
            }
            if let Some(r) = lo_row {
                let rc = c_val[r] + slack[r];
                out.ds[r] = -rc + ddiff;
                out.dnu[r] -= (nu[r] / slack[r].max(1e-16)) * ddiff;
            }
        }
    }

    // 9. Recover extended local controls & bordered variables
    for (si, sv) in model.ext.svc.iter().enumerate() {
        if sv.b_fixed {
            out.ext.svc.dx[si] = 0.0;
        } else {
            let i = sv.bus;
            let vi = vm[i];
            let h_vb = -2.0 * lam_q[i] * vi;
            let j_b = -(vi * vi);
            out.ext.svc.dx[si] =
                (out.ext.svc.dx[si] - h_vb * out.dvm[i] - j_b * out.dlam_q[i]) / ext_work.d_svc[si];
        }
        ext_state
            .svc
            .recover_bound_duals_at(si, gamma, aff.map(|a| &a.ext.svc), &mut out.ext.svc);
    }

    for (k, bc) in model.ext.bctrl.iter().enumerate() {
        out.ext.bctrl.dx[k] = if bc.u_fixed {
            0.0
        } else {
            rhs_y[bl.bctrl_offset + k]
        };
        ext_state.bctrl.recover_bound_duals_at(
            k,
            gamma,
            aff.map(|a| &a.ext.bctrl),
            &mut out.ext.bctrl,
        );
    }

    for (k, l) in model.ext.hvdc_p2p.iter().enumerate() {
        if l.p_fixed {
            out.ext.hvdc_p2p.dx[k] = 0.0;
        } else {
            let (j_f, j_t) = ext_work.j_p2p[k];
            out.ext.hvdc_p2p.dx[k] =
                (out.ext.hvdc_p2p.dx[k] - j_f * out.dlam_p[l.from] - j_t * out.dlam_p[l.to])
                    / ext_work.d_p2p[k];
        }
        ext_state.hvdc_p2p.recover_bound_duals_at(
            k,
            gamma,
            aff.map(|a| &a.ext.hvdc_p2p),
            &mut out.ext.hvdc_p2p,
        );
    }

    if model.ext.has_vm_slacks() {
        for i in 0..n_bus {
            let dvm_i = out.dvm[i];
            let r_hi = out.ext.vm_sl_hi.dx[i];
            let r_lo = out.ext.vm_sl_lo.dx[i];

            let dnu_h = out.ext.vm_ineq_hi.dnu[i] + ext_work.w_vm_hi[i] * dvm_i;
            out.ext.vm_ineq_hi.dnu[i] = dnu_h;
            let dsv_h = (r_hi + dnu_h) / ext_work.d_vm_hi[i];
            out.ext.vm_sl_hi.dx[i] = dsv_h;
            let rc_h = ext_state.vm_ineq_hi.c[i] + ext_state.vm_ineq_hi.s[i];
            out.ext.vm_ineq_hi.ds[i] = -rc_h - dvm_i + dsv_h;

            let dnu_l = out.ext.vm_ineq_lo.dnu[i] - ext_work.w_vm_lo[i] * dvm_i;
            out.ext.vm_ineq_lo.dnu[i] = dnu_l;
            let dsv_l = (r_lo + dnu_l) / ext_work.d_vm_lo[i];
            out.ext.vm_sl_lo.dx[i] = dsv_l;
            let rc_l = ext_state.vm_ineq_lo.c[i] + ext_state.vm_ineq_lo.s[i];
            out.ext.vm_ineq_lo.ds[i] = -rc_l + dvm_i + dsv_l;

            ext_state.vm_sl_hi.recover_bound_duals_at(
                i,
                gamma,
                aff.map(|a| &a.ext.vm_sl_hi),
                &mut out.ext.vm_sl_hi,
            );
            ext_state.vm_sl_lo.recover_bound_duals_at(
                i,
                gamma,
                aff.map(|a| &a.ext.vm_sl_lo),
                &mut out.ext.vm_sl_lo,
            );
        }
    }

    // Flowgates & interfaces back-recovery (numerically stable: uses dy_j directly,
    // avoiding O(w_hi) amplification of floating-point cancellation in u^T dx!)
    for j in 0..model.ext.flowgates.len() {
        let col = bl.fg_offset + j;
        let mut df = 0.0;
        for &(idx, val) in &ext_work.border.u_cols[col] {
            let b = idx >> 2;
            let dof = idx & 3;
            let dx_i = match dof {
                DOF_VM => out.dvm[b],
                DOF_VA => out.dva[b],
                DOF_LP => out.dlam_p[b],
                _ => out.dlam_q[b],
            };
            df += val * dx_i;
        }
        let w_hi = ext_work.fg_w_hi[j];
        let w_lo = ext_work.fg_w_lo[j];
        let w_tot = (w_hi + w_lo).max(1e-30);
        let dy_j = rhs_y[col];
        let nt_h = out.ext.fg_hi.dnu[j];
        let nt_l = out.ext.fg_lo.dnu[j];
        let delta = dy_j - (nt_h - nt_l);
        out.ext.fg_hi.dnu[j] = nt_h + (w_hi / w_tot) * delta;
        out.ext.fg_lo.dnu[j] = nt_l - (w_lo / w_tot) * delta;
        let rc_h = ext_state.fg_hi.c[j] + ext_state.fg_hi.s[j];
        let rc_l = ext_state.fg_lo.c[j] + ext_state.fg_lo.s[j];
        out.ext.fg_hi.ds[j] = -rc_h - df;
        out.ext.fg_lo.ds[j] = -rc_l + df;
    }

    // Benders cuts back-recovery
    for (c_idx, cut) in model.ext.benders_cuts.iter().enumerate() {
        let mut a_dp = 0.0;
        for &(g_idx, alpha_j) in &cut.terms {
            a_dp += alpha_j * out.dpg[g_idx];
        }
        let rc = ext_state.cuts.c[c_idx] + ext_state.cuts.s[c_idx];
        out.ext.cuts.dnu[c_idx] = rhs_y[bl.cut_offset + c_idx];
        out.ext.cuts.ds[c_idx] = -rc - a_dp;
    }

    // Zonal reactive reserve back-recovery
    if q_res_active {
        for (zi, z) in model.ext.q_res.zones.iter().enumerate() {
            let dnu_z = rhs_y[bl.qzone_offset + zi];
            out.ext.zone_ineq.dnu[zi] = dnu_z;
            let dqsf = (out.ext.zone_qsf.dx[zi] + dnu_z) / ext_work.d_qsf[zi];
            out.ext.zone_qsf.dx[zi] = dqsf;
            ext_state.zone_qsf.recover_bound_duals_at(
                zi,
                gamma,
                aff.map(|a| &a.ext.zone_qsf),
                &mut out.ext.zone_qsf,
            );
            let mut sum_dq = dqsf;
            if z.is_up {
                for &j in &z.prod_indices {
                    sum_dq += out.ext.prod_qru.dx[j];
                }
                for &k in &z.cons_indices {
                    sum_dq += out.ext.cons_qru.dx[k];
                }
            } else {
                for &j in &z.prod_indices {
                    sum_dq += out.ext.prod_qrd.dx[j];
                }
                for &k in &z.cons_indices {
                    sum_dq += out.ext.cons_qrd.dx[k];
                }
            }
            let rc = ext_state.zone_ineq.c[zi] + ext_state.zone_ineq.s[zi];
            out.ext.zone_ineq.ds[zi] = -rc + sum_dq;
        }
    }

    // Explicit DC-grid HVDC back-recovery
    if bl.n_dc_bus > 0 || bl.n_conv > 0 {
        for d in 0..bl.n_dc_bus {
            out.ext.hvdc_vdc.dx[d] = if ext_state.hvdc_vdc.fixed[d] {
                0.0
            } else {
                rhs_y[bl.hvdc_vdc_offset + d]
            };
            ext_state.hvdc_vdc.recover_bound_duals_at(
                d,
                gamma,
                aff.map(|a| &a.ext.hvdc_vdc),
                &mut out.ext.hvdc_vdc,
            );
            out.ext.hvdc_dlam_kcl[d] = rhs_y[bl.hvdc_kcl_offset + d];
        }
        for k in 0..bl.n_conv {
            out.ext.hvdc_pconv.dx[k] = if ext_state.hvdc_pconv.fixed[k] {
                0.0
            } else {
                rhs_y[bl.hvdc_pconv_offset + k]
            };
            out.ext.hvdc_qconv.dx[k] = if ext_state.hvdc_qconv.fixed[k] {
                0.0
            } else {
                rhs_y[bl.hvdc_qconv_offset + k]
            };
            out.ext.hvdc_iconv.dx[k] = if ext_state.hvdc_iconv.fixed[k] {
                0.0
            } else {
                rhs_y[bl.hvdc_iconv_offset + k]
            };
            ext_state.hvdc_pconv.recover_bound_duals_at(
                k,
                gamma,
                aff.map(|a| &a.ext.hvdc_pconv),
                &mut out.ext.hvdc_pconv,
            );
            ext_state.hvdc_qconv.recover_bound_duals_at(
                k,
                gamma,
                aff.map(|a| &a.ext.hvdc_qconv),
                &mut out.ext.hvdc_qconv,
            );
            ext_state.hvdc_iconv.recover_bound_duals_at(
                k,
                gamma,
                aff.map(|a| &a.ext.hvdc_iconv),
                &mut out.ext.hvdc_iconv,
            );
            out.ext.hvdc_dlam_ieq[k] = rhs_y[bl.hvdc_ieq_offset + k];
            out.ext.hvdc_dlam_dcctrl[k] = rhs_y[bl.hvdc_dcctrl_offset + k];
            out.ext.hvdc_dlam_acctrl[k] = rhs_y[bl.hvdc_acctrl_offset + k];
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_max_steps(
    model: &AcIpmModel,
    vm: &[f64],
    pg: &[f64],
    qg: &[f64],
    b_sw: &[f64],
    sto_dis: &[f64],
    sto_ch: &[f64],
    dl_p: &[f64],
    dl_q: &[f64],
    sp_pos: &[f64],
    sp_neg: &[f64],
    sq_pos: &[f64],
    sq_neg: &[f64],
    th_sig_f: &[f64],
    th_sig_t: &[f64],
    slack: &[f64],
    nu: &[f64],
    s_gpq: &[f64],
    nu_gpq: &[f64],
    s_dlpq: &[f64],
    nu_dlpq: &[f64],
    zl_vm: &[f64],
    zu_vm: &[f64],
    zl_pg: &[f64],
    zu_pg: &[f64],
    zl_qg: &[f64],
    zu_qg: &[f64],
    zl_sw: &[f64],
    zu_sw: &[f64],
    zl_dis: &[f64],
    zu_dis: &[f64],
    zl_ch: &[f64],
    zu_ch: &[f64],
    zl_dlp: &[f64],
    zu_dlp: &[f64],
    zl_dlq: &[f64],
    zu_dlq: &[f64],
    zl_spp: &[f64],
    zu_spp: &[f64],
    zl_spn: &[f64],
    zu_spn: &[f64],
    zl_sqp: &[f64],
    zu_sqp: &[f64],
    zl_sqn: &[f64],
    zu_sqn: &[f64],
    zl_thf: &[f64],
    zu_thf: &[f64],
    zl_tht: &[f64],
    zu_tht: &[f64],
    step: &IpmStep,
    tau: f64,
) -> (f64, f64) {
    const BUS_SLACK_UB: f64 = 10.0;
    let mut ap = 1.0_f64;
    let mut ad = 1.0_f64;
    for i in 0..model.n_bus {
        if !model.vm_fixed[i] {
            ap = ap.min(max_step_pos(vm[i] - model.vmin[i], step.dvm[i], tau));
            ap = ap.min(max_step_pos(model.vmax[i] - vm[i], -step.dvm[i], tau));
            ad = ad.min(max_step_pos(zl_vm[i], step.dzl_vm[i], tau));
            ad = ad.min(max_step_pos(zu_vm[i], step.dzu_vm[i], tau));
        }
    }
    for (g, gd) in model.gens.iter().enumerate() {
        if !gd.p_fixed {
            ap = ap.min(max_step_pos(pg[g] - gd.pmin, step.dpg[g], tau));
            ap = ap.min(max_step_pos(gd.pmax - pg[g], -step.dpg[g], tau));
            ad = ad.min(max_step_pos(zl_pg[g], step.dzl_pg[g], tau));
            ad = ad.min(max_step_pos(zu_pg[g], step.dzu_pg[g], tau));
        }
        if !gd.q_fixed {
            ap = ap.min(max_step_pos(qg[g] - gd.qmin, step.dqg[g], tau));
            ap = ap.min(max_step_pos(gd.qmax - qg[g], -step.dqg[g], tau));
            ad = ad.min(max_step_pos(zl_qg[g], step.dzl_qg[g], tau));
            ad = ad.min(max_step_pos(zu_qg[g], step.dzu_qg[g], tau));
        }
    }
    for (si, sh) in model.shunts.iter().enumerate() {
        if !sh.b_fixed {
            ap = ap.min(max_step_pos(b_sw[si] - sh.b_min, step.db_sw[si], tau));
            ap = ap.min(max_step_pos(sh.b_max - b_sw[si], -step.db_sw[si], tau));
            ad = ad.min(max_step_pos(zl_sw[si], step.dzl_sw[si], tau));
            ad = ad.min(max_step_pos(zu_sw[si], step.dzu_sw[si], tau));
        }
    }
    for (s, sd) in model.storage.iter().enumerate() {
        if !sd.dis_fixed {
            ap = ap.min(max_step_pos(sto_dis[s], step.ddis[s], tau));
            ap = ap.min(max_step_pos(sd.dis_ub - sto_dis[s], -step.ddis[s], tau));
            ad = ad.min(max_step_pos(zl_dis[s], step.dzl_dis[s], tau));
            ad = ad.min(max_step_pos(zu_dis[s], step.dzu_dis[s], tau));
        }
        if !sd.ch_fixed {
            ap = ap.min(max_step_pos(sto_ch[s], step.dch[s], tau));
            ap = ap.min(max_step_pos(sd.ch_ub - sto_ch[s], -step.dch[s], tau));
            ad = ad.min(max_step_pos(zl_ch[s], step.dzl_ch[s], tau));
            ad = ad.min(max_step_pos(zu_ch[s], step.dzu_ch[s], tau));
        }
    }
    for (k, dld) in model.dloads.iter().enumerate() {
        if !dld.p_fixed {
            ap = ap.min(max_step_pos(dl_p[k] - dld.pmin, step.ddlp[k], tau));
            ap = ap.min(max_step_pos(dld.pmax - dl_p[k], -step.ddlp[k], tau));
            ad = ad.min(max_step_pos(zl_dlp[k], step.dzl_dlp[k], tau));
            ad = ad.min(max_step_pos(zu_dlp[k], step.dzu_dlp[k], tau));
        }
        if !dld.q_fixed {
            ap = ap.min(max_step_pos(dl_q[k] - dld.qmin, step.ddlq[k], tau));
            ap = ap.min(max_step_pos(dld.qmax - dl_q[k], -step.ddlq[k], tau));
            ad = ad.min(max_step_pos(zl_dlq[k], step.dzl_dlq[k], tau));
            ad = ad.min(max_step_pos(zu_dlq[k], step.dzu_dlq[k], tau));
        }
    }
    for i in 0..sp_pos.len() {
        ap = ap.min(max_step_pos(sp_pos[i], step.dspp[i], tau));
        ap = ap.min(max_step_pos(BUS_SLACK_UB - sp_pos[i], -step.dspp[i], tau));
        ap = ap.min(max_step_pos(sp_neg[i], step.dspn[i], tau));
        ap = ap.min(max_step_pos(BUS_SLACK_UB - sp_neg[i], -step.dspn[i], tau));
        ad = ad.min(max_step_pos(zl_spp[i], step.dzl_spp[i], tau));
        ad = ad.min(max_step_pos(zu_spp[i], step.dzu_spp[i], tau));
        ad = ad.min(max_step_pos(zl_spn[i], step.dzl_spn[i], tau));
        ad = ad.min(max_step_pos(zu_spn[i], step.dzu_spn[i], tau));
    }
    for i in 0..sq_pos.len() {
        ap = ap.min(max_step_pos(sq_pos[i], step.dsqp[i], tau));
        ap = ap.min(max_step_pos(BUS_SLACK_UB - sq_pos[i], -step.dsqp[i], tau));
        ap = ap.min(max_step_pos(sq_neg[i], step.dsqn[i], tau));
        ap = ap.min(max_step_pos(BUS_SLACK_UB - sq_neg[i], -step.dsqn[i], tau));
        ad = ad.min(max_step_pos(zl_sqp[i], step.dzl_sqp[i], tau));
        ad = ad.min(max_step_pos(zu_sqp[i], step.dzu_sqp[i], tau));
        ad = ad.min(max_step_pos(zl_sqn[i], step.dzl_sqn[i], tau));
        ad = ad.min(max_step_pos(zu_sqn[i], step.dzu_sqn[i], tau));
    }
    for l in 0..th_sig_f.len() {
        let ub = model.thermal[l].slack_ub;
        ap = ap.min(max_step_pos(th_sig_f[l], step.dthf[l], tau));
        ap = ap.min(max_step_pos(ub - th_sig_f[l], -step.dthf[l], tau));
        ap = ap.min(max_step_pos(th_sig_t[l], step.dtht[l], tau));
        ap = ap.min(max_step_pos(ub - th_sig_t[l], -step.dtht[l], tau));
        ad = ad.min(max_step_pos(zl_thf[l], step.dzl_thf[l], tau));
        ad = ad.min(max_step_pos(zu_thf[l], step.dzu_thf[l], tau));
        ad = ad.min(max_step_pos(zl_tht[l], step.dzl_tht[l], tau));
        ad = ad.min(max_step_pos(zu_tht[l], step.dzu_tht[l], tau));
    }
    for r in 0..s_gpq.len() {
        ap = ap.min(max_step_pos(s_gpq[r], step.ds_gpq[r], tau));
        ad = ad.min(max_step_pos(nu_gpq[r], step.dnu_gpq[r], tau));
    }
    for r in 0..s_dlpq.len() {
        ap = ap.min(max_step_pos(s_dlpq[r], step.ds_dlpq[r], tau));
        ad = ad.min(max_step_pos(nu_dlpq[r], step.dnu_dlpq[r], tau));
    }

    if model.n_ineq >= 16384 {
        let (ap_i, ad_i) = slack
            .par_chunks(4096)
            .zip(nu.par_chunks(4096))
            .zip(step.ds.par_chunks(4096))
            .zip(step.dnu.par_chunks(4096))
            .map(|(((sc, nc), dsc), dnuc)| {
                let mut lap = 1.0_f64;
                let mut lad = 1.0_f64;
                for k in 0..sc.len() {
                    lap = lap.min(max_step_pos(sc[k], dsc[k], tau));
                    lad = lad.min(max_step_pos(nc[k], dnuc[k], tau));
                }
                (lap, lad)
            })
            .reduce(|| (1.0_f64, 1.0_f64), |a, b| (a.0.min(b.0), a.1.min(b.1)));
        ap = ap.min(ap_i);
        ad = ad.min(ad_i);
    } else {
        for r in 0..model.n_ineq {
            ap = ap.min(max_step_pos(slack[r], step.ds[r], tau));
            ad = ad.min(max_step_pos(nu[r], step.dnu[r], tau));
        }
    }
    (ap, ad)
}

#[inline]
fn trial_box_compl(
    val: f64,
    lo: f64,
    hi: f64,
    zl: f64,
    zu: f64,
    dx: f64,
    dzl: f64,
    dzu: f64,
    ap: f64,
    ad: f64,
) -> f64 {
    let dl = (val - lo + ap * dx).max(0.0);
    let du = (hi - val - ap * dx).max(0.0);
    let zln = (zl + ad * dzl).max(0.0);
    let zun = (zu + ad * dzu).max(0.0);
    dl * zln + du * zun
}

#[allow(clippy::too_many_arguments)]
fn compute_trial_mu(
    model: &AcIpmModel,
    n_compl_f: f64,
    vm: &[f64],
    pg: &[f64],
    qg: &[f64],
    b_sw: &[f64],
    sto_dis: &[f64],
    sto_ch: &[f64],
    dl_p: &[f64],
    dl_q: &[f64],
    sp_pos: &[f64],
    sp_neg: &[f64],
    sq_pos: &[f64],
    sq_neg: &[f64],
    th_sig_f: &[f64],
    th_sig_t: &[f64],
    slack: &[f64],
    nu: &[f64],
    s_gpq: &[f64],
    nu_gpq: &[f64],
    s_dlpq: &[f64],
    nu_dlpq: &[f64],
    zl_vm: &[f64],
    zu_vm: &[f64],
    zl_pg: &[f64],
    zu_pg: &[f64],
    zl_qg: &[f64],
    zu_qg: &[f64],
    zl_sw: &[f64],
    zu_sw: &[f64],
    zl_dis: &[f64],
    zu_dis: &[f64],
    zl_ch: &[f64],
    zu_ch: &[f64],
    zl_dlp: &[f64],
    zu_dlp: &[f64],
    zl_dlq: &[f64],
    zu_dlq: &[f64],
    zl_spp: &[f64],
    zu_spp: &[f64],
    zl_spn: &[f64],
    zu_spn: &[f64],
    zl_sqp: &[f64],
    zu_sqp: &[f64],
    zl_sqn: &[f64],
    zu_sqn: &[f64],
    zl_thf: &[f64],
    zu_thf: &[f64],
    zl_tht: &[f64],
    zu_tht: &[f64],
    aff: &IpmStep,
    ap: f64,
    ad: f64,
) -> f64 {
    const BUS_SLACK_UB: f64 = 10.0;
    let mut sum = 0.0_f64;
    for i in 0..model.n_bus {
        if !model.vm_fixed[i] {
            sum += trial_box_compl(
                vm[i],
                model.vmin[i],
                model.vmax[i],
                zl_vm[i],
                zu_vm[i],
                aff.dvm[i],
                aff.dzl_vm[i],
                aff.dzu_vm[i],
                ap,
                ad,
            );
        }
    }
    for (g, gd) in model.gens.iter().enumerate() {
        if !gd.p_fixed {
            sum += trial_box_compl(
                pg[g],
                gd.pmin,
                gd.pmax,
                zl_pg[g],
                zu_pg[g],
                aff.dpg[g],
                aff.dzl_pg[g],
                aff.dzu_pg[g],
                ap,
                ad,
            );
        }
        if !gd.q_fixed {
            sum += trial_box_compl(
                qg[g],
                gd.qmin,
                gd.qmax,
                zl_qg[g],
                zu_qg[g],
                aff.dqg[g],
                aff.dzl_qg[g],
                aff.dzu_qg[g],
                ap,
                ad,
            );
        }
    }
    for (si, sh) in model.shunts.iter().enumerate() {
        if !sh.b_fixed {
            sum += trial_box_compl(
                b_sw[si],
                sh.b_min,
                sh.b_max,
                zl_sw[si],
                zu_sw[si],
                aff.db_sw[si],
                aff.dzl_sw[si],
                aff.dzu_sw[si],
                ap,
                ad,
            );
        }
    }
    for (s, sd) in model.storage.iter().enumerate() {
        if !sd.dis_fixed {
            sum += trial_box_compl(
                sto_dis[s],
                0.0,
                sd.dis_ub,
                zl_dis[s],
                zu_dis[s],
                aff.ddis[s],
                aff.dzl_dis[s],
                aff.dzu_dis[s],
                ap,
                ad,
            );
        }
        if !sd.ch_fixed {
            sum += trial_box_compl(
                sto_ch[s],
                0.0,
                sd.ch_ub,
                zl_ch[s],
                zu_ch[s],
                aff.dch[s],
                aff.dzl_ch[s],
                aff.dzu_ch[s],
                ap,
                ad,
            );
        }
    }
    for (k, dld) in model.dloads.iter().enumerate() {
        if !dld.p_fixed {
            sum += trial_box_compl(
                dl_p[k],
                dld.pmin,
                dld.pmax,
                zl_dlp[k],
                zu_dlp[k],
                aff.ddlp[k],
                aff.dzl_dlp[k],
                aff.dzu_dlp[k],
                ap,
                ad,
            );
        }
        if !dld.q_fixed {
            sum += trial_box_compl(
                dl_q[k],
                dld.qmin,
                dld.qmax,
                zl_dlq[k],
                zu_dlq[k],
                aff.ddlq[k],
                aff.dzl_dlq[k],
                aff.dzu_dlq[k],
                ap,
                ad,
            );
        }
    }
    for i in 0..sp_pos.len() {
        sum += trial_box_compl(
            sp_pos[i],
            0.0,
            BUS_SLACK_UB,
            zl_spp[i],
            zu_spp[i],
            aff.dspp[i],
            aff.dzl_spp[i],
            aff.dzu_spp[i],
            ap,
            ad,
        );
        sum += trial_box_compl(
            sp_neg[i],
            0.0,
            BUS_SLACK_UB,
            zl_spn[i],
            zu_spn[i],
            aff.dspn[i],
            aff.dzl_spn[i],
            aff.dzu_spn[i],
            ap,
            ad,
        );
    }
    for i in 0..sq_pos.len() {
        sum += trial_box_compl(
            sq_pos[i],
            0.0,
            BUS_SLACK_UB,
            zl_sqp[i],
            zu_sqp[i],
            aff.dsqp[i],
            aff.dzl_sqp[i],
            aff.dzu_sqp[i],
            ap,
            ad,
        );
        sum += trial_box_compl(
            sq_neg[i],
            0.0,
            BUS_SLACK_UB,
            zl_sqn[i],
            zu_sqn[i],
            aff.dsqn[i],
            aff.dzl_sqn[i],
            aff.dzu_sqn[i],
            ap,
            ad,
        );
    }
    for l in 0..th_sig_f.len() {
        let ub = model.thermal[l].slack_ub;
        sum += trial_box_compl(
            th_sig_f[l],
            0.0,
            ub,
            zl_thf[l],
            zu_thf[l],
            aff.dthf[l],
            aff.dzl_thf[l],
            aff.dzu_thf[l],
            ap,
            ad,
        );
        sum += trial_box_compl(
            th_sig_t[l],
            0.0,
            ub,
            zl_tht[l],
            zu_tht[l],
            aff.dtht[l],
            aff.dzl_tht[l],
            aff.dzu_tht[l],
            ap,
            ad,
        );
    }
    for r in 0..s_gpq.len() {
        let s = (s_gpq[r] + ap * aff.ds_gpq[r]).max(0.0);
        let z = (nu_gpq[r] + ad * aff.dnu_gpq[r]).max(0.0);
        sum += s * z;
    }
    for r in 0..s_dlpq.len() {
        let s = (s_dlpq[r] + ap * aff.ds_dlpq[r]).max(0.0);
        let z = (nu_dlpq[r] + ad * aff.dnu_dlpq[r]).max(0.0);
        sum += s * z;
    }

    if model.n_ineq >= 16384 {
        let ineq_sum: f64 = slack
            .par_chunks(4096)
            .zip(nu.par_chunks(4096))
            .zip(aff.ds.par_chunks(4096))
            .zip(aff.dnu.par_chunks(4096))
            .map(|(((sc, nc), dsc), dnuc)| {
                let mut ls = 0.0_f64;
                for k in 0..sc.len() {
                    let s = (sc[k] + ap * dsc[k]).max(0.0);
                    let z = (nc[k] + ad * dnuc[k]).max(0.0);
                    ls += s * z;
                }
                ls
            })
            .sum();
        sum += ineq_sum;
    } else {
        for r in 0..model.n_ineq {
            let s = (slack[r] + ap * aff.ds[r]).max(0.0);
            let z = (nu[r] + ad * aff.dnu[r]).max(0.0);
            sum += s * z;
        }
    }
    sum / n_compl_f
}

#[allow(clippy::too_many_arguments)]
fn eval_scaled_objective(
    model: &AcIpmModel,
    pg: &[f64],
    sto_dis: &[f64],
    sto_ch: &[f64],
    dl_p: &[f64],
    sp_pos: &[f64],
    sp_neg: &[f64],
    sq_pos: &[f64],
    sq_neg: &[f64],
    th_sig_f: &[f64],
    th_sig_t: &[f64],
) -> f64 {
    let mut sum = 0.0_f64;
    for (g, gd) in model.gens.iter().enumerate() {
        let (f, _, _) = gd.eval_cost(pg[g], model.base_mva, model.dt_hours);
        sum += f;
    }
    for (s, sd) in model.storage.iter().enumerate() {
        let (fd, _) = sd.eval_dis_cost(sto_dis[s], model.base_mva, model.dt_hours);
        let (fc, _) = sd.eval_ch_cost(sto_ch[s], model.base_mva, model.dt_hours);
        sum += fd + fc;
    }
    for (k, dld) in model.dloads.iter().enumerate() {
        let (f, _, _) = dld.eval_cost(dl_p[k], model.base_mva, model.dt_hours);
        sum += f;
    }
    if model.has_p_bus_slacks() {
        let mut s_sum = 0.0_f64;
        for i in 0..sp_pos.len() {
            s_sum += sp_pos[i] + sp_neg[i];
        }
        sum += model.bus_p_slack_penalty * s_sum;
    }
    if model.has_q_bus_slacks() {
        let mut s_sum = 0.0_f64;
        for i in 0..sq_pos.len() {
            s_sum += sq_pos[i] + sq_neg[i];
        }
        sum += model.bus_q_slack_penalty * s_sum;
    }
    if model.has_thermal_slacks() {
        let mut s_sum = 0.0_f64;
        for l in 0..th_sig_f.len() {
            s_sum += th_sig_f[l] + th_sig_t[l];
        }
        sum += model.thermal_slack_penalty * s_sum;
    }
    sum * model.obj_scale
}

#[allow(clippy::too_many_arguments)]
fn compute_theta_l1(
    hp: &[f64],
    hq: &[f64],
    c_val: &[f64],
    slack: &[f64],
    c_gpq: &[f64],
    s_gpq: &[f64],
    c_dlpq: &[f64],
    s_dlpq: &[f64],
) -> f64 {
    let mut t = 0.0_f64;
    for i in 0..hp.len() {
        t += hp[i].abs() + hq[i].abs();
    }
    for r in 0..c_gpq.len() {
        t += (c_gpq[r] + s_gpq[r]).abs();
    }
    for r in 0..c_dlpq.len() {
        t += (c_dlpq[r] + s_dlpq[r]).abs();
    }
    if c_val.len() >= 16384 {
        let ineq_t: f64 = c_val
            .par_chunks(4096)
            .zip(slack.par_chunks(4096))
            .map(|(cc, sc)| {
                let mut lt = 0.0_f64;
                for k in 0..cc.len() {
                    lt += (cc[k] + sc[k]).abs();
                }
                lt
            })
            .sum();
        t += ineq_t;
    } else {
        for r in 0..c_val.len() {
            t += (c_val[r] + slack[r]).abs();
        }
    }
    t
}

#[allow(clippy::too_many_arguments)]
fn compute_barrier_phi(
    model: &AcIpmModel,
    obj_scaled: f64,
    mu: f64,
    vm: &[f64],
    pg: &[f64],
    qg: &[f64],
    b_sw: &[f64],
    sto_dis: &[f64],
    sto_ch: &[f64],
    dl_p: &[f64],
    dl_q: &[f64],
    sp_pos: &[f64],
    sp_neg: &[f64],
    sq_pos: &[f64],
    sq_neg: &[f64],
    th_sig_f: &[f64],
    th_sig_t: &[f64],
    slack: &[f64],
    s_gpq: &[f64],
    s_dlpq: &[f64],
) -> f64 {
    const BUS_SLACK_UB: f64 = 10.0;
    let mut log_sum = if model.n_bus >= 8192 {
        vm.par_chunks(2048)
            .zip(model.vmin.par_chunks(2048))
            .zip(model.vmax.par_chunks(2048))
            .zip(model.vm_fixed.par_chunks(2048))
            .map(|(((vc, lo_c), hi_c), fx_c)| {
                let mut ls = 0.0_f64;
                for k in 0..vc.len() {
                    if !fx_c[k] {
                        let dl = (vc[k] - lo_c[k]).max(1e-30);
                        let du = (hi_c[k] - vc[k]).max(1e-30);
                        ls += (dl * du).ln();
                    }
                }
                ls
            })
            .sum()
    } else {
        let mut ls = 0.0_f64;
        for (i, &vi) in vm.iter().enumerate().take(model.n_bus) {
            if !model.vm_fixed[i] {
                let dl = (vi - model.vmin[i]).max(1e-30);
                let du = (model.vmax[i] - vi).max(1e-30);
                ls += (dl * du).ln();
            }
        }
        ls
    };
    for (g, gd) in model.gens.iter().enumerate() {
        if !gd.p_fixed {
            let dl = (pg[g] - gd.pmin).max(1e-30);
            let du = (gd.pmax - pg[g]).max(1e-30);
            log_sum += (dl * du).ln();
        }
        if !gd.q_fixed {
            let dl = (qg[g] - gd.qmin).max(1e-30);
            let du = (gd.qmax - qg[g]).max(1e-30);
            log_sum += (dl * du).ln();
        }
    }
    for (si, sh) in model.shunts.iter().enumerate() {
        if !sh.b_fixed {
            let dl = (b_sw[si] - sh.b_min).max(1e-30);
            let du = (sh.b_max - b_sw[si]).max(1e-30);
            log_sum += (dl * du).ln();
        }
    }
    for (s, sd) in model.storage.iter().enumerate() {
        if !sd.dis_fixed {
            let dl = sto_dis[s].max(1e-30);
            let du = (sd.dis_ub - sto_dis[s]).max(1e-30);
            log_sum += (dl * du).ln();
        }
        if !sd.ch_fixed {
            let dl = sto_ch[s].max(1e-30);
            let du = (sd.ch_ub - sto_ch[s]).max(1e-30);
            log_sum += (dl * du).ln();
        }
    }
    for (k, dld) in model.dloads.iter().enumerate() {
        if !dld.p_fixed {
            let dl = (dl_p[k] - dld.pmin).max(1e-30);
            let du = (dld.pmax - dl_p[k]).max(1e-30);
            log_sum += (dl * du).ln();
        }
        if !dld.q_fixed {
            let dl = (dl_q[k] - dld.qmin).max(1e-30);
            let du = (dld.qmax - dl_q[k]).max(1e-30);
            log_sum += (dl * du).ln();
        }
    }
    for i in 0..sp_pos.len() {
        log_sum += (sp_pos[i].max(1e-30) * (BUS_SLACK_UB - sp_pos[i]).max(1e-30)).ln();
        log_sum += (sp_neg[i].max(1e-30) * (BUS_SLACK_UB - sp_neg[i]).max(1e-30)).ln();
    }
    for i in 0..sq_pos.len() {
        log_sum += (sq_pos[i].max(1e-30) * (BUS_SLACK_UB - sq_pos[i]).max(1e-30)).ln();
        log_sum += (sq_neg[i].max(1e-30) * (BUS_SLACK_UB - sq_neg[i]).max(1e-30)).ln();
    }
    for l in 0..th_sig_f.len() {
        let ub = model.thermal[l].slack_ub;
        log_sum += (th_sig_f[l].max(1e-30) * (ub - th_sig_f[l]).max(1e-30)).ln();
        log_sum += (th_sig_t[l].max(1e-30) * (ub - th_sig_t[l]).max(1e-30)).ln();
    }
    for &s in s_gpq {
        log_sum += s.max(1e-30).ln();
    }
    for &s in s_dlpq {
        log_sum += s.max(1e-30).ln();
    }
    if slack.len() >= 8192 {
        let s_log: f64 = slack
            .par_chunks(4096)
            .map(|sc| {
                let mut ls = 0.0_f64;
                for &s in sc {
                    ls += s.max(1e-30).ln();
                }
                ls
            })
            .sum();
        log_sum += s_log;
    } else {
        for &s in slack {
            log_sum += s.max(1e-30).ln();
        }
    }
    obj_scaled - mu * log_sum
}
