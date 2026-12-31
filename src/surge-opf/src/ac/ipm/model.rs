// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Polar AC-OPF model evaluation and direct condensed `4N × 4N` KKT assembly.
//!
//! Pre-indexes every `Y_bus` off-diagonal and every branch thermal/angle
//! inequality straight into [`CondensedKkt`] flat offsets so per-iteration
//! evaluation and KKT assembly do zero HashMap lookups and zero triplet sorting.
//!
//! Supports both standard polar AC-OPF and full market / GO C3 bus-local &
//! branch-local features — all analytically condensed into the exact same
//! `4N × 4N` bus-blocked KKT matrix with zero extra graph fill-in:
//! - Polynomial & piecewise-linear generator costs + asymmetric target tracking
//! - Soft bus P/Q balance slacks and soft branch thermal-limit slacks
//! - Switched shunt susceptance optimization (`b_sw * Vm²`)
//! - Dispatchable loads (`LoadCostModel`, target tracking, fixed PF & linear P-Q links)
//! - Native storage dispatch (`CostMinimization` & `OfferCurve`, SoC foldback & bounds)
//! - Generator P-Q capability curves (`pq_curve` & linear P-Q links)

use std::ops::Range;

use rayon::prelude::*;
use surge_ac::matrix::ybus::build_ybus;
use surge_network::Network;
use surge_network::market::{CostCurve, LoadCostModel, ReserveDirection, ReserveKind};
use surge_network::network::{PhaseMode, StorageDispatchMode, StorageParams, TapMode};

use super::ext::{
    AcIpmExtensions, BendersCutData, BranchControl, BranchControlKind, DeviceSaddleElim,
    ExtEvalOut, ExtPrimalView, ExtState, ExtWork, FlowMember, HvdcDcGridExt, HvdcP2PData,
    LinearFlowConstraint, QResRole, QReserveZoneExt, ReactiveReserveExt,
};
use super::kkt::{CondensedKkt, DOF_LP, DOF_LQ, DOF_VA, DOF_VM};
use crate::ac::hvdc::{build_hvdc_nlp_data, build_hvdc_p2p_nlp_data};
use crate::ac::pq_curve::{
    build_pq_constraints, build_pq_linear_constraints, build_pq_linear_constraints_consumers,
};
use crate::ac::types::{
    AcOpfError, AcOpfOptions, AcOpfRunContext, AcTargetTrackingCoefficients, BranchAdmittance,
    compute_branch_admittance,
};
use crate::common::context::OpfNetworkContext;

/// Pre-indexed `Y_bus` off-diagonal entry (`j != i`) for bus injection evaluation.
pub(crate) struct YBusOffDiag {
    pub(crate) j: usize,
    pub(crate) g: f64,
    pub(crate) b: f64,
}

/// Pre-indexed undirected `Y_bus` edge `(hi, lo)` indexed 1-to-1 with `kkt` edge IDs `0..n_edges`.
/// Stores both directions `(g_hl, b_hl)` and `(g_lh, b_lh)` to handle phase-shifter asymmetry
/// while computing `sin_cos(Va[hi] - Va[lo])` only ONCE per undirected edge in parallel.
pub(crate) struct YBusUndirectedEdge {
    pub(crate) hi: usize,
    pub(crate) lo: usize,
    pub(crate) g_hl: f64,
    pub(crate) b_hl: f64,
    pub(crate) g_lh: f64,
    pub(crate) b_lh: f64,
}

/// Pre-indexed thermally constrained branch.
pub(crate) struct ThermalBranch {
    pub(crate) branch_idx: usize,
    pub(crate) adm: BranchAdmittance,
    /// `s_max_pu = sqrt(s_max_sq)`.
    pub(crate) s_max_pu: f64,
    /// Normalization factor `1.0 / s_max_sq` so constraint is `(P² + Q²)/S_max² - 1 <= 0`.
    pub(crate) s_scale: f64,
    /// Upper bound on thermal slack variable `sigma` (pu) when soft thermal slacks are enabled.
    pub(crate) slack_ub: f64,
    /// KKT off-diagonal edge ID (`None` only for pathological self-loop branches).
    pub(crate) edge_id: Option<usize>,
    /// `true` if `adm.from` has higher permuted position than `adm.to`.
    pub(crate) from_is_hi: bool,
}

/// Pre-indexed angle-difference constrained branch (`lo <= Va_f - Va_t <= hi`).
pub(crate) struct AngleBranch {
    pub(crate) branch_idx: usize,
    pub(crate) from: usize,
    pub(crate) to: usize,
    pub(crate) lo: f64,
    pub(crate) hi: f64,
    pub(crate) edge_id: Option<usize>,
    pub(crate) from_is_hi: bool,
}

/// Linear P-Q inequality on a single producer or consumer device:
/// `a * p + b * q + (q_res) - rhs <= 0`.
#[derive(Clone, Debug)]
pub(crate) struct DevicePqIneq {
    pub(crate) a: f64,
    pub(crate) b: f64,
    pub(crate) rhs: f64,
    pub(crate) q_res: QResRole,
}

/// Generator data in per-unit with cost curve, optional target tracking, and P-Q coupling.
pub(crate) struct GenData {
    pub(crate) global_idx: usize,
    pub(crate) bus: usize,
    pub(crate) pmin: f64,
    pub(crate) pmax: f64,
    pub(crate) qmin: f64,
    pub(crate) qmax: f64,
    pub(crate) p_fixed: bool,
    pub(crate) q_fixed: bool,
    pub(crate) cost: CostCurve,
    pub(crate) target_p_mw: Option<f64>,
    pub(crate) target_coeffs: AcTargetTrackingCoefficients,
    /// Optional exact P-Q linear equality `q = slope * p + intercept` (pu).
    /// When present, `q` is analytically determined by `p` and `q_fixed` is `true`.
    pub(crate) pq_eq: Option<(f64, f64)>,
    /// Slice of inequality indices in `model.gen_pq_ineqs` belonging to this generator.
    pub(crate) pq_ineq_range: Range<usize>,
}

impl GenData {
    /// Evaluate unscaled `(f, df/dP_pu, d²f/dP_pu²)` for the base cost curve ONLY (no target tracking),
    /// in interval dollars (`* dt_hours`).
    #[inline]
    pub(crate) fn eval_base_cost(
        &self,
        p_pu: f64,
        base_mva: f64,
        dt_hours: f64,
    ) -> (f64, f64, f64) {
        let p_mw = p_pu * base_mva;
        match &self.cost {
            CostCurve::Polynomial { coeffs, .. } => {
                let n = coeffs.len();
                if n == 0 {
                    return (0.0, 0.0, 0.0);
                }
                if n == 3 {
                    let c2 = coeffs[0];
                    let c1 = coeffs[1];
                    let c0 = coeffs[2];
                    let f = ((c2 * p_mw + c1) * p_mw + c0) * dt_hours;
                    let df = (2.0 * c2 * p_mw + c1) * base_mva * dt_hours;
                    let d2f = (2.0 * c2) * base_mva * base_mva * dt_hours;
                    return (f, df, d2f);
                }
                if n == 2 {
                    let c1 = coeffs[0];
                    let c0 = coeffs[1];
                    let f = (c1 * p_mw + c0) * dt_hours;
                    let df = c1 * base_mva * dt_hours;
                    return (f, df, 0.0);
                }
                let mut f = 0.0;
                let mut df_mw = 0.0;
                let mut d2f_mw = 0.0;
                for &c in coeffs {
                    d2f_mw = d2f_mw * p_mw + 2.0 * df_mw;
                    df_mw = df_mw * p_mw + f;
                    f = f * p_mw + c;
                }
                (
                    f * dt_hours,
                    df_mw * base_mva * dt_hours,
                    d2f_mw * base_mva * base_mva * dt_hours,
                )
            }
            CostCurve::PiecewiseLinear { .. } => {
                let f = self.cost.evaluate(p_mw) * dt_hours;
                let df = self.cost.marginal_cost(p_mw) * base_mva * dt_hours;
                (f, df, 0.0)
            }
        }
    }

    /// Evaluate unscaled `(f, df/dP_pu, d²f/dP_pu²)` including asymmetric target-tracking penalty.
    #[inline]
    pub(crate) fn eval_cost(&self, p_pu: f64, base_mva: f64, dt_hours: f64) -> (f64, f64, f64) {
        let (mut f, mut df, mut d2f) = self.eval_base_cost(p_pu, base_mva, dt_hours);
        if let Some(target_mw) = self.target_p_mw
            && !self.target_coeffs.is_zero()
        {
            let p_mw = p_pu * base_mva;
            let delta = p_mw - target_mw;
            let (f_t, df_t, d2f_t) =
                eval_asymmetric_tracking(delta, self.target_coeffs, base_mva, dt_hours);
            f += f_t;
            df += df_t;
            d2f += d2f_t;
        }
        (f, df, d2f)
    }

    /// Return the generator's reactive output `q_pu` given `(p_pu, q_var_pu)` (handling `pq_eq`).
    #[inline]
    pub(crate) fn effective_q(&self, p_pu: f64, q_var_pu: f64) -> f64 {
        match self.pq_eq {
            Some((slope, intercept)) => slope * p_pu + intercept,
            None => q_var_pu,
        }
    }
}

/// Switched shunt device optimized continuously (`b_sw ∈ [b_min, b_max]`).
pub(crate) struct SwitchedShuntData {
    pub(crate) bus: usize,
    pub(crate) b_min: f64,
    pub(crate) b_max: f64,
    pub(crate) b_init: f64,
    pub(crate) b_fixed: bool,
}

/// Native storage unit co-optimized via `(p_dis, p_ch)` variables (pu).
pub(crate) struct StorageData {
    pub(crate) gen_idx: usize,
    pub(crate) bus: usize,
    pub(crate) dis_ub: f64,
    pub(crate) ch_ub: f64,
    pub(crate) dis_fixed: bool,
    pub(crate) ch_fixed: bool,
    pub(crate) mode: StorageDispatchMode,
    pub(crate) dis_cost_per_mwh: f64,
    pub(crate) ch_cost_per_mwh: f64,
    pub(crate) dis_offer: Option<Vec<(f64, f64)>>,
    pub(crate) ch_bid: Option<Vec<(f64, f64)>>,
}

impl StorageData {
    /// Evaluate unscaled `(f, df/d_dis_pu)` for discharge.
    #[inline]
    pub(crate) fn eval_dis_cost(&self, dis_pu: f64, base_mva: f64, dt_hours: f64) -> (f64, f64) {
        let mw = dis_pu * base_mva;
        match self.mode {
            StorageDispatchMode::CostMinimization => (
                dt_hours * self.dis_cost_per_mwh * mw,
                dt_hours * self.dis_cost_per_mwh * base_mva,
            ),
            StorageDispatchMode::OfferCurve => match self.dis_offer.as_deref() {
                Some(pts) => (
                    dt_hours * StorageParams::market_curve_value(pts, mw),
                    dt_hours * StorageParams::market_curve_marginal_value(pts, mw) * base_mva,
                ),
                None => (0.0, 0.0),
            },
            StorageDispatchMode::SelfSchedule => (0.0, 0.0),
        }
    }

    /// Evaluate unscaled `(f, df/d_ch_pu)` for charge (charge bid enters objective with `-` sign).
    #[inline]
    pub(crate) fn eval_ch_cost(&self, ch_pu: f64, base_mva: f64, dt_hours: f64) -> (f64, f64) {
        let mw = ch_pu * base_mva;
        match self.mode {
            StorageDispatchMode::CostMinimization => (
                dt_hours * self.ch_cost_per_mwh * mw,
                dt_hours * self.ch_cost_per_mwh * base_mva,
            ),
            StorageDispatchMode::OfferCurve => match self.ch_bid.as_deref() {
                Some(pts) => (
                    -dt_hours * StorageParams::market_curve_value(pts, mw),
                    -dt_hours * StorageParams::market_curve_marginal_value(pts, mw) * base_mva,
                ),
                None => (0.0, 0.0),
            },
            StorageDispatchMode::SelfSchedule => (0.0, 0.0),
        }
    }
}

/// Dispatchable load optimized via `(p_served, q_served)` (pu).
pub(crate) struct DispatchableLoadData {
    pub(crate) dl_idx: usize,
    pub(crate) bus: usize,
    pub(crate) pmin: f64,
    pub(crate) pmax: f64,
    pub(crate) qmin: f64,
    pub(crate) qmax: f64,
    pub(crate) p_fixed: bool,
    pub(crate) q_fixed: bool,
    pub(crate) p_sched_pu: f64,
    pub(crate) cost_model: LoadCostModel,
    pub(crate) target_p_mw: Option<f64>,
    pub(crate) target_coeffs: AcTargetTrackingCoefficients,
    /// Optional exact P-Q linear equality `q = slope * p + intercept` (pu)
    /// (covers `fixed_power_factor` and `pq_linear_equality`).
    pub(crate) pq_eq: Option<(f64, f64)>,
    /// Slice of inequality indices in `model.dl_pq_ineqs` belonging to this load.
    pub(crate) pq_ineq_range: Range<usize>,
}

impl DispatchableLoadData {
    /// Evaluate unscaled `(f, df/dP_pu, d²f/dP_pu²)` including asymmetric target tracking.
    #[inline]
    pub(crate) fn eval_cost(&self, p_pu: f64, base_mva: f64, dt_hours: f64) -> (f64, f64, f64) {
        let mut f = self
            .cost_model
            .objective_contribution(p_pu, self.p_sched_pu, base_mva)
            * dt_hours;
        let mut df = self.cost_model.d_obj_d_p(p_pu, base_mva) * dt_hours;
        let mut d2f = self.cost_model.d2_obj_d_p2(base_mva) * dt_hours;
        if let Some(target_mw) = self.target_p_mw
            && !self.target_coeffs.is_zero()
        {
            let p_mw = p_pu * base_mva;
            let delta = p_mw - target_mw;
            let (f_t, df_t, d2f_t) =
                eval_asymmetric_tracking(delta, self.target_coeffs, base_mva, dt_hours);
            f += f_t;
            df += df_t;
            d2f += d2f_t;
        }
        (f, df, d2f)
    }

    #[inline]
    pub(crate) fn effective_q(&self, p_pu: f64, q_var_pu: f64) -> f64 {
        match self.pq_eq {
            Some((slope, intercept)) => slope * p_pu + intercept,
            None => q_var_pu,
        }
    }
}

/// Asymmetric quadratic target tracking penalty `(f, df/dP_pu, d²f/dP_pu²)` in interval dollars.
#[inline]
pub(crate) fn eval_asymmetric_tracking(
    delta_mw: f64,
    pair: AcTargetTrackingCoefficients,
    base_mva: f64,
    dt_hours: f64,
) -> (f64, f64, f64) {
    let penalty_f = if delta_mw > 0.0 {
        pair.upward_per_mw2
    } else if delta_mw < 0.0 {
        pair.downward_per_mw2
    } else {
        0.0
    };
    let penalty_h = if delta_mw > 0.0 {
        pair.upward_per_mw2
    } else if delta_mw < 0.0 {
        pair.downward_per_mw2
    } else {
        pair.upward_per_mw2.max(pair.downward_per_mw2)
    };
    let f = if penalty_f > 0.0 {
        dt_hours * penalty_f * delta_mw * delta_mw
    } else {
        0.0
    };
    let df = if penalty_f > 0.0 {
        2.0 * penalty_f * delta_mw * base_mva * dt_hours
    } else {
        0.0
    };
    let d2f = if penalty_h > 0.0 {
        2.0 * penalty_h * base_mva * base_mva * dt_hours
    } else {
        0.0
    };
    (f, df, d2f)
}

/// Intersect `[pmin, pmax]` with `qmin <= slope * p + intercept <= qmax`.
fn intersect_pq_eq_bounds(
    pmin: f64,
    pmax: f64,
    qmin: f64,
    qmax: f64,
    slope: f64,
    intercept: f64,
) -> (f64, f64) {
    if slope.abs() <= 1e-12 {
        return (pmin, pmax);
    }
    let b1 = (qmin - intercept) / slope;
    let b2 = (qmax - intercept) / slope;
    let (q_pmin, q_pmax) = if b1 <= b2 { (b1, b2) } else { (b2, b1) };
    let lo = pmin.max(q_pmin);
    let hi = pmax.min(q_pmax);
    if lo > hi {
        let mid = 0.5 * (lo + hi);
        (mid, mid)
    } else {
        (lo, hi)
    }
}

fn foldback_discharge_cap(sto: &StorageParams, soc_mwh: f64, p_max: f64) -> f64 {
    match sto.discharge_foldback_soc_mwh {
        None => p_max,
        Some(threshold) => {
            let range = (threshold - sto.soc_min_mwh).max(1e-12);
            let frac = ((soc_mwh - sto.soc_min_mwh) / range).clamp(0.0, 1.0);
            p_max * frac
        }
    }
}

fn foldback_charge_cap(sto: &StorageParams, soc_mwh: f64, p_max: f64) -> f64 {
    match sto.charge_foldback_soc_mwh {
        None => p_max,
        Some(threshold) => {
            let range = (sto.soc_max_mwh - threshold).max(1e-12);
            let frac = ((sto.soc_max_mwh - soc_mwh) / range).clamp(0.0, 1.0);
            p_max * frac
        }
    }
}

/// Complete pre-indexed polar AC-OPF model for the condensed native IPM.
pub(crate) struct AcIpmModel {
    pub(crate) n_bus: usize,
    pub(crate) n_gen: usize,
    pub(crate) base_mva: f64,
    pub(crate) dt_hours: f64,
    pub(crate) slack_idx: usize,
    /// Reference buses whose `Va` is locked (`true` for island slack buses).
    pub(crate) is_slack: Vec<bool>,
    pub(crate) va_ref: Vec<f64>,
    pub(crate) vmin: Vec<f64>,
    pub(crate) vmax: Vec<f64>,
    pub(crate) vm_fixed: Vec<bool>,
    /// Per-bus active & reactive load in per-unit (`Pd / base`, `Qd / base`).
    pub(crate) pd_pu: Vec<f64>,
    pub(crate) qd_pu: Vec<f64>,
    /// Diagonal `Y_bus` entries `(G_ii, B_ii)` per bus.
    pub(crate) y_diag_g: Vec<f64>,
    pub(crate) y_diag_b: Vec<f64>,
    /// Off-diagonal `Y_bus` entries per bus (for bus injection evaluation).
    pub(crate) y_off: Vec<Vec<YBusOffDiag>>,
    /// Undirected `Y_bus` edges indexed 1-to-1 with KKT off-diagonal edges `0..n_edges`.
    pub(crate) y_edges: Vec<YBusUndirectedEdge>,
    /// In-service generators in canonical order.
    pub(crate) gens: Vec<GenData>,
    /// Generator indices grouped by bus.
    pub(crate) bus_gens: Vec<Vec<usize>>,
    /// Linear P-Q inequalities belonging to generators (D-curve + pq_linear_upper/lower).
    pub(crate) gen_pq_ineqs: Vec<DevicePqIneq>,
    /// Thermally constrained branches (`2` inequalities per branch: from + to).
    pub(crate) thermal: Vec<ThermalBranch>,
    /// Angle-difference constrained branches.
    pub(crate) angle: Vec<AngleBranch>,
    /// Total branch inequality count: `2 * thermal.len() + n_angle_ineq`.
    pub(crate) n_ineq: usize,
    /// Mapping from angle branch index to inequality row indices `(hi_row, lo_row)`.
    pub(crate) angle_rows: Vec<(Option<usize>, Option<usize>)>,
    /// Switched shunts optimized continuously (`empty` when `optimize_switched_shunts == false`).
    pub(crate) shunts: Vec<SwitchedShuntData>,
    /// Switched shunt indices grouped by bus.
    pub(crate) bus_shunts: Vec<Vec<usize>>,
    /// Native co-optimized storage units.
    pub(crate) storage: Vec<StorageData>,
    /// Storage unit indices grouped by bus.
    pub(crate) bus_storage: Vec<Vec<usize>>,
    /// In-service dispatchable loads.
    pub(crate) dloads: Vec<DispatchableLoadData>,
    /// Dispatchable load indices grouped by bus.
    pub(crate) bus_dloads: Vec<Vec<usize>>,
    /// Linear P-Q inequalities belonging to dispatchable loads (`pq_linear_upper/lower`).
    pub(crate) dl_pq_ineqs: Vec<DevicePqIneq>,
    /// Soft bus P-balance slack penalty (`$/pu-hr` unscaled = `penalty_per_mw * base * dt`; `0.0` = disabled).
    pub(crate) bus_p_slack_penalty: f64,
    /// Soft bus Q-balance slack penalty (`$/pu-hr` unscaled = `penalty_per_mvar * base * dt`; `0.0` = disabled).
    pub(crate) bus_q_slack_penalty: f64,
    /// Soft branch thermal slack penalty (`$/pu-hr` unscaled = `penalty_per_mva * base * dt`; `0.0` = disabled).
    pub(crate) thermal_slack_penalty: f64,
    /// Objective scaling factor `alpha_f` (scaled obj = `alpha_f * obj_dollars`).
    pub(crate) obj_scale: f64,
    /// Extended AC-OPF controls & bordered constraints (empty/zero-cost when unused).
    pub(crate) ext: AcIpmExtensions,
}

impl AcIpmModel {
    #[inline]
    pub(crate) fn has_p_bus_slacks(&self) -> bool {
        self.bus_p_slack_penalty > 0.0
    }

    #[inline]
    pub(crate) fn has_q_bus_slacks(&self) -> bool {
        self.bus_q_slack_penalty > 0.0
    }

    #[inline]
    pub(crate) fn has_thermal_slacks(&self) -> bool {
        self.thermal_slack_penalty > 0.0 && !self.thermal.is_empty()
    }

    /// Build the pre-indexed AC-OPF model and its condensed `4N × 4N` KKT workspace.
    pub(crate) fn build(
        network: &Network,
        options: &AcOpfOptions,
        context: &AcOpfRunContext,
    ) -> Result<(Self, CondensedKkt), AcOpfError> {
        let ctx = OpfNetworkContext::for_ac(network)?;
        let n_bus = ctx.n_bus;
        let base = ctx.base_mva;
        let dt_hours = options.dt_hours.max(1e-6);
        let ybus = build_ybus(network);

        // Pre-parse HVDC P2P links so their terminal bus pairs are included in KKT sparsity.
        let hvdc_p2p_raw = if options.include_hvdc != Some(false) {
            build_hvdc_p2p_nlp_data(network)?
        } else {
            None
        };
        let extra_edges: Vec<(usize, usize)> = hvdc_p2p_raw
            .as_ref()
            .map(|p2p| {
                p2p.links
                    .iter()
                    .filter(|l| l.from_bus_idx != l.to_bus_idx)
                    .map(|l| (l.from_bus_idx, l.to_bus_idx))
                    .collect()
            })
            .unwrap_or_default();

        let (kkt, edge_lookup) = CondensedKkt::new_with_extra_edges(&ybus, &extra_edges)
            .map_err(AcOpfError::SolverError)?;

        // Identify reference (slack) buses — one per electrical island, matching AcOpfMapping.
        let mut is_slack = vec![false; n_bus];
        let mut va_ref = vec![0.0; n_bus];
        if ctx.island_refs.island_ref_bus.is_empty() {
            is_slack[ctx.slack_idx] = true;
            va_ref[ctx.slack_idx] = 0.0;
        } else {
            for &b in &ctx.island_refs.island_ref_bus {
                if b < n_bus {
                    is_slack[b] = true;
                    va_ref[b] = 0.0;
                }
            }
            if !is_slack.iter().any(|&s| s) {
                is_slack[ctx.slack_idx] = true;
            }
        }

        // Voltage bounds (respecting enforce_regulated_bus_vm_targets).
        let mut vmin = Vec::with_capacity(n_bus);
        let mut vmax = Vec::with_capacity(n_bus);
        let mut vm_fixed = vec![false; n_bus];
        let mut reg_targets: Vec<Option<f64>> = vec![None; n_bus];
        if options.enforce_regulated_bus_vm_targets {
            for &gi in &ctx.gen_indices {
                let g = &network.generators[gi];
                if !g.can_voltage_regulate() {
                    continue;
                }
                let reg_bus_num = g.reg_bus.unwrap_or(g.bus);
                let &b = ctx.bus_map.get(&reg_bus_num).ok_or_else(|| {
                    AcOpfError::InvalidNetwork(format!(
                        "regulated bus {reg_bus_num} not found for generator {}",
                        g.id
                    ))
                })?;
                let bus = &network.buses[b];
                let t = g.voltage_setpoint_pu;
                if t < bus.voltage_min_pu - 1e-6 || t > bus.voltage_max_pu + 1e-6 {
                    return Err(AcOpfError::InvalidNetwork(format!(
                        "regulated bus {} target voltage {} pu lies outside [{}, {}]",
                        bus.number, t, bus.voltage_min_pu, bus.voltage_max_pu
                    )));
                }
                reg_targets[b] = Some(t);
            }
        }
        let has_vm_slacks = options.voltage_magnitude_slack_penalty_per_pu > 0.0;
        let vm_min_orig: Vec<f64> = if has_vm_slacks {
            network.buses.iter().map(|b| b.voltage_min_pu).collect()
        } else {
            Vec::new()
        };
        let vm_max_orig: Vec<f64> = if has_vm_slacks {
            network.buses.iter().map(|b| b.voltage_max_pu).collect()
        } else {
            Vec::new()
        };
        for i in 0..n_bus {
            let bus = &network.buses[i];
            let (lo, hi) = if let Some(t) = reg_targets[i] {
                (t, t)
            } else if has_vm_slacks {
                (
                    (bus.voltage_min_pu - 0.5).max(0.0),
                    bus.voltage_max_pu + 0.5,
                )
            } else {
                (bus.voltage_min_pu, bus.voltage_max_pu)
            };
            vmin.push(lo);
            vmax.push(hi);
            vm_fixed[i] = (hi - lo).abs() <= 1e-12;
        }

        // Loads in pu
        let bus_pd_mw = network.bus_load_p_mw();
        let bus_qd_mvar = network.bus_load_q_mvar();
        let pd_pu: Vec<f64> = bus_pd_mw.iter().map(|&p| p / base).collect();
        let qd_pu: Vec<f64> = bus_qd_mvar.iter().map(|&q| q / base).collect();

        // Pre-index YBus entries against KKT edges
        let mut y_diag_g = vec![0.0; n_bus];
        let mut y_diag_b = vec![0.0; n_bus];
        let mut y_off: Vec<Vec<YBusOffDiag>> = Vec::with_capacity(n_bus);
        let mut y_edges: Vec<YBusUndirectedEdge> = (0..kkt.n_edges())
            .map(|eid| {
                let (hi, lo) = edge_lookup.endpoints(eid);
                YBusUndirectedEdge {
                    hi,
                    lo,
                    g_hl: 0.0,
                    b_hl: 0.0,
                    g_lh: 0.0,
                    b_lh: 0.0,
                }
            })
            .collect();
        for i in 0..n_bus {
            let row = ybus.row(i);
            let mut entries = Vec::with_capacity(row.col_idx.len());
            for k in 0..row.col_idx.len() {
                let j = row.col_idx[k];
                let g = row.g[k];
                let b = row.b[k];
                if j == i {
                    y_diag_g[i] += g;
                    y_diag_b[i] += b;
                } else {
                    let (edge_id, i_is_hi) = edge_lookup.get(i, j).ok_or_else(|| {
                        AcOpfError::SolverError(format!("missing KKT edge for YBus ({i}, {j})"))
                    })?;
                    entries.push(YBusOffDiag { j, g, b });
                    let ue = &mut y_edges[edge_id];
                    if i_is_hi {
                        ue.hi = i;
                        ue.lo = j;
                        ue.g_hl += g;
                        ue.b_hl += b;
                    } else {
                        ue.hi = j;
                        ue.lo = i;
                        ue.g_lh += g;
                        ue.b_lh += b;
                    }
                }
            }
            y_off.push(entries);
        }

        // Objective target tracking (optional)
        let tracking = context.runtime.objective_target_tracking.as_ref();

        // Detect reactive reserves (matching AcOpfMapping::reactive_reserves_active).
        let q_res_active = options.enforce_capability_curves
            && network
                .market_data
                .market_rules
                .as_ref()
                .is_some_and(|rules| {
                    rules
                        .reserve_products
                        .iter()
                        .any(|p| matches!(p.kind, ReserveKind::Reactive))
                });

        // Generator P-Q constraints (D-curve + pq_linear_equality/upper/lower when enabled)
        let mut gen_pq_rows_by_local: Vec<Vec<crate::ac::pq_curve::PqConstraint>> =
            vec![Vec::new(); ctx.gen_indices.len()];
        if options.enforce_capability_curves {
            for c in build_pq_constraints(&ctx.gen_indices, &network.generators, base) {
                gen_pq_rows_by_local[c.device_local].push(c);
            }
            for c in build_pq_linear_constraints(&ctx.gen_indices, &network.generators) {
                gen_pq_rows_by_local[c.device_local].push(c);
            }
        }

        // Generators
        let mut gens = Vec::with_capacity(ctx.gen_indices.len());
        let mut bus_gens: Vec<Vec<usize>> = vec![Vec::new(); n_bus];
        let mut gen_pq_ineqs: Vec<DevicePqIneq> = Vec::new();
        let mut max_grad_est = 0.0_f64;

        for (local_idx, &gi) in ctx.gen_indices.iter().enumerate() {
            let g = &network.generators[gi];
            let bus = ctx.bus_map[&g.bus];
            let (mut pmin, mut pmax) = if g.is_storage() {
                (0.0, 0.0)
            } else {
                (g.pmin / base, g.pmax / base)
            };
            let qmin = if g.qmin.abs() > 1e10 { -9999.0 } else { g.qmin } / base;
            let qmax = if g.qmax.abs() > 1e10 { 9999.0 } else { g.qmax } / base;
            let cost = match g.cost.as_ref() {
                Some(c) => c.clone(),
                None if g.is_storage() => CostCurve::Polynomial {
                    startup: 0.0,
                    shutdown: 0.0,
                    coeffs: vec![0.0],
                },
                None => {
                    return Err(AcOpfError::MissingCost {
                        gen_idx: gi,
                        bus: g.bus,
                    });
                }
            };

            let target_p_mw = tracking.and_then(|t| t.generator_p_targets_mw.get(&gi).copied());
            let target_coeffs = tracking
                .map(|t| t.generator_coefficients_for(gi))
                .unwrap_or_default();

            let mut pq_eq: Option<(f64, f64)> = None;
            let ineq_start = gen_pq_ineqs.len();
            for row in &gen_pq_rows_by_local[local_idx] {
                if row.lhs_lb.is_finite()
                    && row.lhs_ub.is_finite()
                    && (row.lhs_ub - row.lhs_lb).abs() <= 1e-12
                {
                    // Exact equality: q - slope * p = lhs_lb => q = slope * p + lhs_lb
                    let intercept = 0.5 * (row.lhs_lb + row.lhs_ub);
                    pq_eq = Some((row.slope, intercept));
                    let (lo, hi) =
                        intersect_pq_eq_bounds(pmin, pmax, qmin, qmax, row.slope, intercept);
                    pmin = lo;
                    pmax = hi;
                } else {
                    if row.lhs_ub.is_finite() {
                        gen_pq_ineqs.push(DevicePqIneq {
                            a: -row.slope,
                            b: 1.0,
                            rhs: row.lhs_ub,
                            q_res: if q_res_active && !row.lhs_lb.is_finite() {
                                QResRole::Up
                            } else {
                                QResRole::None
                            },
                        });
                    }
                    if row.lhs_lb.is_finite() {
                        gen_pq_ineqs.push(DevicePqIneq {
                            a: row.slope,
                            b: -1.0,
                            rhs: -row.lhs_lb,
                            q_res: if q_res_active && !row.lhs_ub.is_finite() {
                                QResRole::Down
                            } else {
                                QResRole::None
                            },
                        });
                    }
                }
            }
            if q_res_active {
                // Flat q-headroom rows (eqs 112-113): Qg + q^qru <= qmax, -Qg + q^qrd <= -qmin.
                gen_pq_ineqs.push(DevicePqIneq {
                    a: 0.0,
                    b: 1.0,
                    rhs: qmax,
                    q_res: QResRole::Up,
                });
                gen_pq_ineqs.push(DevicePqIneq {
                    a: 0.0,
                    b: -1.0,
                    rhs: -qmin,
                    q_res: QResRole::Down,
                });
            }
            let pq_ineq_range = ineq_start..gen_pq_ineqs.len();
            let q_fixed = pq_eq.is_some() || (qmax - qmin).abs() <= 1e-12;
            let p_fixed = (pmax - pmin).abs() <= 1e-12;

            let gd = GenData {
                global_idx: gi,
                bus,
                pmin,
                pmax,
                qmin,
                qmax,
                p_fixed,
                q_fixed,
                cost,
                target_p_mw,
                target_coeffs,
                pq_eq,
                pq_ineq_range,
            };
            let p_mid = 0.5 * (pmin + pmax);
            let (_, df, _) = gd.eval_base_cost(p_mid, base, dt_hours);
            if !gd.p_fixed && df.is_finite() {
                max_grad_est = max_grad_est.max(df.abs());
            }
            bus_gens[bus].push(local_idx);
            gens.push(gd);
        }

        // Native co-optimized storage units (skip SelfSchedule, matching AcOpfProblem::new)
        let mut storage = Vec::new();
        let mut bus_storage: Vec<Vec<usize>> = vec![Vec::new(); n_bus];
        for (gi, g) in network.generators.iter().enumerate() {
            if !g.in_service {
                continue;
            }
            let Some(sto) = g.storage.as_ref() else {
                continue;
            };
            if sto.dispatch_mode == StorageDispatchMode::SelfSchedule {
                continue;
            }
            if sto.dispatch_mode == StorageDispatchMode::OfferCurve {
                if sto.discharge_offer.is_none() && sto.charge_bid.is_none() {
                    return Err(AcOpfError::InvalidNetwork(format!(
                        "storage generator {gi} (bus {}) uses OfferCurve mode but provides neither discharge_offer nor charge_bid",
                        g.bus
                    )));
                }
                if let Some(points) = sto.discharge_offer.as_deref() {
                    StorageParams::validate_market_curve_points(
                        points,
                        &format!("storage generator {} discharge_offer", g.id),
                    )
                    .map_err(AcOpfError::InvalidNetwork)?;
                }
                if let Some(points) = sto.charge_bid.as_deref() {
                    StorageParams::validate_market_curve_points(
                        points,
                        &format!("storage generator {} charge_bid", g.id),
                    )
                    .map_err(AcOpfError::InvalidNetwork)?;
                }
            }
            let bus = ctx.bus_map[&g.bus];
            let soc = options
                .storage_soc_override
                .as_ref()
                .and_then(|m| m.get(&gi).copied())
                .unwrap_or(sto.soc_initial_mwh);
            let eta_ch = sto.charge_efficiency.max(1e-9);
            let eta_dis = sto.discharge_efficiency.max(1e-9);
            let p_dis_max = foldback_discharge_cap(sto, soc, g.discharge_mw_max());
            let p_ch_max = foldback_charge_cap(sto, soc, g.charge_mw_max());
            let soc_dis_limit = ((soc - sto.soc_min_mwh) * eta_dis / dt_hours).max(0.0);
            let dis_ub = p_dis_max.min(soc_dis_limit) / base;
            let soc_ch_limit = ((sto.soc_max_mwh - soc) / (dt_hours * eta_ch)).max(0.0);
            let ch_ub = p_ch_max.min(soc_ch_limit) / base;

            let sd = StorageData {
                gen_idx: gi,
                bus,
                dis_ub,
                ch_ub,
                dis_fixed: dis_ub <= 1e-12,
                ch_fixed: ch_ub <= 1e-12,
                mode: sto.dispatch_mode,
                dis_cost_per_mwh: sto.variable_cost_per_mwh + sto.degradation_cost_per_mwh,
                ch_cost_per_mwh: sto.degradation_cost_per_mwh,
                dis_offer: sto.discharge_offer.clone(),
                ch_bid: sto.charge_bid.clone(),
            };
            let (_, df_d) = sd.eval_dis_cost(0.5 * dis_ub, base, dt_hours);
            let (_, df_c) = sd.eval_ch_cost(0.5 * ch_ub, base, dt_hours);
            if !sd.dis_fixed && df_d.is_finite() {
                max_grad_est = max_grad_est.max(df_d.abs());
            }
            if !sd.ch_fixed && df_c.is_finite() {
                max_grad_est = max_grad_est.max(df_c.abs());
            }
            bus_storage[bus].push(storage.len());
            storage.push(sd);
        }

        // Dispatchable loads
        let mut dl_indices: Vec<usize> = Vec::new();
        for (dl_idx, dl) in network.market_data.dispatchable_loads.iter().enumerate() {
            if dl.in_service {
                dl_indices.push(dl_idx);
            }
        }
        let mut dl_pq_rows_by_local: Vec<Vec<crate::ac::pq_curve::PqConstraint>> =
            vec![Vec::new(); dl_indices.len()];
        if options.enforce_capability_curves && !dl_indices.is_empty() {
            let dl_refs: Vec<&surge_network::market::DispatchableLoad> = dl_indices
                .iter()
                .map(|&idx| &network.market_data.dispatchable_loads[idx])
                .collect();
            for c in build_pq_linear_constraints_consumers(&dl_refs) {
                dl_pq_rows_by_local[c.device_local].push(c);
            }
        }

        let mut dloads = Vec::with_capacity(dl_indices.len());
        let mut bus_dloads: Vec<Vec<usize>> = vec![Vec::new(); n_bus];
        let mut dl_pq_ineqs: Vec<DevicePqIneq> = Vec::new();
        for (local_k, &dl_idx) in dl_indices.iter().enumerate() {
            let dl = &network.market_data.dispatchable_loads[dl_idx];
            let bus = ctx.bus_map[&dl.bus];
            let mut pmin = dl.p_min_pu;
            let mut pmax = dl.p_max_pu;
            let qmin = dl.q_min_pu;
            let qmax = dl.q_max_pu;

            let target_p_mw =
                tracking.and_then(|t| t.dispatchable_load_p_targets_mw.get(&dl_idx).copied());
            let target_coeffs = tracking
                .map(|t| t.dispatchable_load_coefficients_for(dl_idx))
                .unwrap_or_default();

            let mut pq_eq: Option<(f64, f64)> = None;
            if dl.fixed_power_factor {
                let pf_ratio = if dl.p_sched_pu.abs() > 1e-10 {
                    dl.q_sched_pu / dl.p_sched_pu
                } else {
                    0.0
                };
                pq_eq = Some((pf_ratio, 0.0));
                let (lo, hi) = intersect_pq_eq_bounds(pmin, pmax, qmin, qmax, pf_ratio, 0.0);
                pmin = lo;
                pmax = hi;
            }
            let ineq_start = dl_pq_ineqs.len();
            for row in &dl_pq_rows_by_local[local_k] {
                if row.lhs_lb.is_finite()
                    && row.lhs_ub.is_finite()
                    && (row.lhs_ub - row.lhs_lb).abs() <= 1e-12
                {
                    let intercept = 0.5 * (row.lhs_lb + row.lhs_ub);
                    pq_eq = Some((row.slope, intercept));
                    let (lo, hi) =
                        intersect_pq_eq_bounds(pmin, pmax, qmin, qmax, row.slope, intercept);
                    pmin = lo;
                    pmax = hi;
                } else {
                    if row.lhs_ub.is_finite() {
                        dl_pq_ineqs.push(DevicePqIneq {
                            a: -row.slope,
                            b: 1.0,
                            rhs: row.lhs_ub,
                            q_res: if q_res_active && !row.lhs_lb.is_finite() {
                                QResRole::Down
                            } else {
                                QResRole::None
                            },
                        });
                    }
                    if row.lhs_lb.is_finite() {
                        dl_pq_ineqs.push(DevicePqIneq {
                            a: row.slope,
                            b: -1.0,
                            rhs: -row.lhs_lb,
                            q_res: if q_res_active && !row.lhs_ub.is_finite() {
                                QResRole::Up
                            } else {
                                QResRole::None
                            },
                        });
                    }
                }
            }
            if q_res_active {
                // Flat q-headroom rows (eqs 122-123): q_dl + q^qrd <= qmax, -q_dl + q^qru <= -qmin.
                dl_pq_ineqs.push(DevicePqIneq {
                    a: 0.0,
                    b: 1.0,
                    rhs: qmax,
                    q_res: QResRole::Down,
                });
                dl_pq_ineqs.push(DevicePqIneq {
                    a: 0.0,
                    b: -1.0,
                    rhs: -qmin,
                    q_res: QResRole::Up,
                });
            }
            let pq_ineq_range = ineq_start..dl_pq_ineqs.len();
            let q_fixed = pq_eq.is_some() || (qmax - qmin).abs() <= 1e-12;
            let p_fixed = (pmax - pmin).abs() <= 1e-12;

            let dld = DispatchableLoadData {
                dl_idx,
                bus,
                pmin,
                pmax,
                qmin,
                qmax,
                p_fixed,
                q_fixed,
                p_sched_pu: dl.p_sched_pu,
                cost_model: dl.cost_model.clone(),
                target_p_mw,
                target_coeffs,
                pq_eq,
                pq_ineq_range,
            };
            let df = dld.cost_model.d_obj_d_p(0.5 * (pmin + pmax), base) * dt_hours;
            if !dld.p_fixed && df.is_finite() {
                max_grad_est = max_grad_est.max(df.abs());
            }
            bus_dloads[bus].push(dloads.len());
            dloads.push(dld);
        }

        // Switched shunts
        let mut shunts = Vec::new();
        let mut bus_shunts: Vec<Vec<usize>> = vec![Vec::new(); n_bus];
        if options.optimize_switched_shunts {
            for sh in &network.controls.switched_shunts_opf {
                if let Some(&bus) = ctx.bus_map.get(&sh.bus) {
                    let b_min = sh.b_min_pu.min(sh.b_max_pu);
                    let b_max = sh.b_min_pu.max(sh.b_max_pu);
                    let sd = SwitchedShuntData {
                        bus,
                        b_min,
                        b_max,
                        b_init: sh.b_init_pu.clamp(b_min, b_max),
                        b_fixed: (b_max - b_min).abs() <= 1e-12,
                    };
                    bus_shunts[bus].push(shunts.len());
                    shunts.push(sd);
                }
            }
        }

        // Objective scaling: bring normal resource ||∇f||_inf to O(100), matching Ipopt's scaling.
        let obj_scale = if max_grad_est > 100.0 {
            100.0 / max_grad_est
        } else {
            1.0
        };

        // Soft slack penalties in unscaled interval $/pu-hr
        let bus_p_slack_penalty = if options.bus_active_power_balance_slack_penalty_per_mw > 0.0 {
            options.bus_active_power_balance_slack_penalty_per_mw * base * dt_hours
        } else {
            0.0
        };
        let bus_q_slack_penalty = if options.bus_reactive_power_balance_slack_penalty_per_mvar > 0.0
        {
            options.bus_reactive_power_balance_slack_penalty_per_mvar * base * dt_hours
        } else {
            0.0
        };
        let thermal_slack_penalty = if options.thermal_limit_slack_penalty_per_mva > 0.0
            && options.enforce_thermal_limits
        {
            options.thermal_limit_slack_penalty_per_mva * base * dt_hours
        } else {
            0.0
        };

        // Thermal branches
        let mut thermal = Vec::new();
        if options.enforce_thermal_limits {
            for (br_idx, br) in network.branches.iter().enumerate() {
                if !br.in_service || br.rating_a_mva < options.min_rate_a {
                    continue;
                }
                let f = ctx.bus_map[&br.from_bus];
                let t = ctx.bus_map[&br.to_bus];
                let adm = compute_branch_admittance(br, f, t, base);
                if adm.s_max_sq <= 0.0 || !adm.s_max_sq.is_finite() {
                    continue;
                }
                let s_max_pu = adm.s_max_sq.sqrt();
                let slack_ub = (4.0 * s_max_pu).max(10.0);
                let (edge_id, from_is_hi) = if f == t {
                    (None, false)
                } else {
                    match edge_lookup.get(f, t) {
                        Some((id, is_hi)) => (Some(id), is_hi),
                        None => (None, false),
                    }
                };
                thermal.push(ThermalBranch {
                    branch_idx: br_idx,
                    s_max_pu,
                    s_scale: 1.0 / adm.s_max_sq,
                    slack_ub,
                    adm,
                    edge_id,
                    from_is_hi,
                });
            }
        }

        // Angle-difference branches (identical filter to AcOpfMapping)
        let mut angle = Vec::new();
        let mut angle_rows = Vec::new();
        let mut n_ineq = 2 * thermal.len();
        if options.enforce_angle_limits {
            const ANG_LO: f64 = -std::f64::consts::PI;
            const ANG_HI: f64 = std::f64::consts::PI;
            for (br_idx, br) in network.branches.iter().enumerate() {
                if !br.in_service {
                    continue;
                }
                let lo = br.angle_diff_min_rad.unwrap_or(f64::NEG_INFINITY);
                let hi = br.angle_diff_max_rad.unwrap_or(f64::INFINITY);
                let has_lo = lo.is_finite() && lo > ANG_LO;
                let has_hi = hi.is_finite() && hi < ANG_HI;
                if !has_lo && !has_hi {
                    continue;
                }
                let f = ctx.bus_map[&br.from_bus];
                let t = ctx.bus_map[&br.to_bus];
                if f == t {
                    continue;
                }
                let (edge_id, from_is_hi) = match edge_lookup.get(f, t) {
                    Some((id, is_hi)) => (Some(id), is_hi),
                    None => (None, false),
                };
                let hi_row = if has_hi {
                    let r = n_ineq;
                    n_ineq += 1;
                    Some(r)
                } else {
                    None
                };
                let lo_row = if has_lo {
                    let r = n_ineq;
                    n_ineq += 1;
                    Some(r)
                } else {
                    None
                };
                angle.push(AngleBranch {
                    branch_idx: br_idx,
                    from: f,
                    to: t,
                    lo,
                    hi,
                    edge_id,
                    from_is_hi,
                });
                angle_rows.push((hi_row, lo_row));
            }
        }

        // --- Build Extended Features (AcIpmExtensions) ---
        let mut bctrl: Vec<BranchControl> = Vec::new();
        let mut tap_ctrl_branches: Vec<(usize, f64, f64)> = Vec::new();
        let tap_start = bctrl.len();
        if options.optimize_taps {
            for (br_idx, br) in network.branches.iter().enumerate() {
                if let Some(ctrl) = &br.opf_control
                    && br.in_service
                    && ctrl.tap_mode == TapMode::Continuous
                {
                    let f = ctx.bus_map[&br.from_bus];
                    let t = ctx.bus_map[&br.to_bus];
                    let z_sq = br.r * br.r + br.x * br.x;
                    let (gs, bs) = if z_sq > 1e-40 {
                        (br.r / z_sq, -br.x / z_sq)
                    } else {
                        (1e6, 0.0)
                    };
                    let (sin_s, cos_s) = br.phase_shift_rad.sin_cos();
                    let tau0 = br.effective_tap();
                    let u_min = ctrl.tap_min.min(ctrl.tap_max);
                    let u_max = ctrl.tap_min.max(ctrl.tap_max);
                    let (edge_id, from_is_hi) = if f == t {
                        (None, false)
                    } else {
                        edge_lookup
                            .get(f, t)
                            .map_or((None, false), |(id, h)| (Some(id), h))
                    };
                    tap_ctrl_branches.push((br_idx, u_min, u_max));
                    bctrl.push(BranchControl {
                        from: f,
                        to: t,
                        edge_id,
                        from_is_hi,
                        u_min,
                        u_max,
                        u_init: tau0.clamp(u_min, u_max),
                        u_fixed: (u_max - u_min).abs() <= 1e-12,
                        kind: BranchControlKind::Tap {
                            gs,
                            bs,
                            b_half: br.b * 0.5,
                            cos_s,
                            sin_s,
                            tau0,
                        },
                    });
                }
            }
        }
        let tap_range = tap_start..bctrl.len();

        let mut ps_ctrl_branches: Vec<(usize, f64, f64)> = Vec::new();
        let phase_start = bctrl.len();
        if options.optimize_phase_shifters {
            for (br_idx, br) in network.branches.iter().enumerate() {
                if let Some(ctrl) = &br.opf_control
                    && br.in_service
                    && ctrl.phase_mode == PhaseMode::Continuous
                {
                    let f = ctx.bus_map[&br.from_bus];
                    let t = ctx.bus_map[&br.to_bus];
                    let z_sq = br.r * br.r + br.x * br.x;
                    let (gs, bs) = if z_sq > 1e-40 {
                        (br.r / z_sq, -br.x / z_sq)
                    } else {
                        (1e6, 0.0)
                    };
                    let tap = br.effective_tap();
                    let (sin_s0, cos_s0) = br.phase_shift_rad.sin_cos();
                    let g_ft0 = -(gs * cos_s0 - bs * sin_s0) / tap;
                    let b_ft0 = -(gs * sin_s0 + bs * cos_s0) / tap;
                    let g_tf0 = -(gs * cos_s0 + bs * sin_s0) / tap;
                    let b_tf0 = (gs * sin_s0 - bs * cos_s0) / tap;
                    let u_min = ctrl.phase_min_rad.min(ctrl.phase_max_rad);
                    let u_max = ctrl.phase_min_rad.max(ctrl.phase_max_rad);
                    let (edge_id, from_is_hi) = if f == t {
                        (None, false)
                    } else {
                        edge_lookup
                            .get(f, t)
                            .map_or((None, false), |(id, h)| (Some(id), h))
                    };
                    ps_ctrl_branches.push((br_idx, u_min, u_max));
                    bctrl.push(BranchControl {
                        from: f,
                        to: t,
                        edge_id,
                        from_is_hi,
                        u_min,
                        u_max,
                        u_init: br.phase_shift_rad.clamp(u_min, u_max),
                        u_fixed: (u_max - u_min).abs() <= 1e-12,
                        kind: BranchControlKind::Phase {
                            gs,
                            bs,
                            tap,
                            g_ft0,
                            b_ft0,
                            g_tf0,
                            b_tf0,
                        },
                    });
                }
            }
        }
        let phase_range = phase_start..bctrl.len();

        let tcsc_start = bctrl.len();
        if options.optimize_tcsc {
            for fdev in network
                .facts_devices
                .iter()
                .filter(|f| f.mode.in_service() && f.mode.has_series() && f.bus_to != 0)
            {
                let Some(&from_idx) = ctx.bus_map.get(&fdev.bus_from) else {
                    continue;
                };
                let Some(&to_idx) = ctx.bus_map.get(&fdev.bus_to) else {
                    continue;
                };
                let Some((_, br)) = network.branches.iter().enumerate().find(|(_, br)| {
                    br.in_service
                        && ((br.from_bus == fdev.bus_from && br.to_bus == fdev.bus_to)
                            || (br.from_bus == fdev.bus_to && br.to_bus == fdev.bus_from))
                }) else {
                    continue;
                };
                let x_orig = br.x;
                let r = br.r;
                let tap = if br.tap.abs() > 1e-10 { br.tap } else { 1.0 };
                let (sin_s, cos_s) = br.phase_shift_rad.sin_cos();
                let x_comp_min = fdev.x_min.unwrap_or(-0.5 * x_orig.abs());
                let x_comp_max_raw = fdev.x_max.unwrap_or(0.8 * x_orig.abs());
                let x_comp_max = x_comp_max_raw.min(x_orig.abs() - r.abs().max(0.001));
                if x_comp_max <= x_comp_min + 1e-6 {
                    continue;
                }
                let z_sq0 = (r * r + x_orig * x_orig).max(1e-18);
                let g_s0 = r / z_sq0;
                let b_s0 = -x_orig / z_sq0;
                let (edge_id, from_is_hi) = if from_idx == to_idx {
                    (None, false)
                } else {
                    edge_lookup
                        .get(from_idx, to_idx)
                        .map_or((None, false), |(id, h)| (Some(id), h))
                };
                bctrl.push(BranchControl {
                    from: from_idx,
                    to: to_idx,
                    edge_id,
                    from_is_hi,
                    u_min: x_comp_min,
                    u_max: x_comp_max,
                    u_init: fdev.series_reactance_pu.clamp(x_comp_min, x_comp_max),
                    u_fixed: false,
                    kind: BranchControlKind::Tcsc {
                        r,
                        x_orig,
                        g_s0,
                        b_s0,
                        tap,
                        cos_s,
                        sin_s,
                    },
                });
            }
        }
        let tcsc_range = tcsc_start..bctrl.len();

        let svc: Vec<SwitchedShuntData> = if options.optimize_svc {
            network
                .facts_devices
                .iter()
                .filter(|f| f.mode.in_service() && f.mode.has_shunt())
                .filter_map(|f| {
                    let bus = *ctx.bus_map.get(&f.bus_from)?;
                    let b_max = f.q_max / base;
                    let b_min = if f.q_min != 0.0 {
                        f.q_min / base
                    } else {
                        -f.q_max / base
                    };
                    let (lo, hi) = (b_min.min(b_max), b_min.max(b_max));
                    Some(SwitchedShuntData {
                        bus,
                        b_min: lo,
                        b_max: hi,
                        b_init: (f.q_setpoint_mvar / base).clamp(lo, hi),
                        b_fixed: (hi - lo).abs() <= 1e-12,
                    })
                })
                .collect()
        } else {
            Vec::new()
        };

        let hvdc_p2p: Vec<HvdcP2PData> = hvdc_p2p_raw
            .map(|p2p| {
                p2p.links
                    .into_iter()
                    .map(|l| {
                        let (edge_id, from_is_hi) = if l.from_bus_idx == l.to_bus_idx {
                            (None, false)
                        } else {
                            edge_lookup
                                .get(l.from_bus_idx, l.to_bus_idx)
                                .map_or((None, false), |(id, h)| (Some(id), h))
                        };
                        HvdcP2PData {
                            from: l.from_bus_idx,
                            to: l.to_bus_idx,
                            edge_id,
                            from_is_hi,
                            p_min: l.p_min_pu,
                            p_max: l.p_max_pu,
                            p_init: l.p_warm_start_pu,
                            p_fixed: (l.p_max_pu - l.p_min_pu).abs() <= 1e-12,
                            loss_c_pu: l.loss_c_pu,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        // Flowgates & interfaces (unified bordered linear flow constraints)
        let mut flowgates: Vec<LinearFlowConstraint> = Vec::new();
        if options.enforce_flowgates {
            let build_members =
                |refs: &[surge_network::network::WeightedBranchRef]| -> Vec<FlowMember> {
                    let mut out = Vec::with_capacity(refs.len());
                    for member in refs {
                        let Some(&br_idx) = ctx.branch_idx_map.get(&(
                            member.branch.from_bus,
                            member.branch.to_bus,
                            member.branch.circuit.clone(),
                        )) else {
                            continue;
                        };
                        let br = &network.branches[br_idx];
                        if !br.in_service {
                            continue;
                        }
                        let f = ctx.bus_map[&br.from_bus];
                        let t = ctx.bus_map[&br.to_bus];
                        let adm = compute_branch_admittance(br, f, t, base);
                        let (edge_id, from_is_hi) = if f == t {
                            (None, false)
                        } else {
                            edge_lookup
                                .get(f, t)
                                .map_or((None, false), |(id, h)| (Some(id), h))
                        };
                        out.push(FlowMember {
                            from: f,
                            to: t,
                            edge_id,
                            from_is_hi,
                            g_ff: adm.g_ff,
                            g_ft: adm.g_ft,
                            b_ft: adm.b_ft,
                            coeff: member.coefficient,
                        });
                    }
                    out
                };

            for (fgi, fg) in network.flowgates.iter().enumerate() {
                if !fg.in_service {
                    continue;
                }
                let rev = fg.effective_reverse_or_forward(0);
                flowgates.push(LinearFlowConstraint {
                    is_interface: false,
                    orig_idx: fgi,
                    lo_pu: -rev / base,
                    hi_pu: fg.limit_mw / base,
                    members: build_members(&fg.monitored),
                });
            }
            for (ifi, iface) in network.interfaces.iter().enumerate() {
                if !iface.in_service || iface.limit_forward_mw <= 0.0 {
                    continue;
                }
                flowgates.push(LinearFlowConstraint {
                    is_interface: true,
                    orig_idx: ifi,
                    lo_pu: -iface.limit_reverse_mw / base,
                    hi_pu: iface.limit_forward_mw / base,
                    members: build_members(&iface.members),
                });
            }
        }

        // Benders cuts
        let n_gen = gens.len();
        let mut benders_cuts: Vec<BendersCutData> = Vec::with_capacity(context.benders_cuts.len());
        let mut gen_cuts: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n_gen];
        for (c_idx, cut) in context.benders_cuts.iter().enumerate() {
            let mut terms = Vec::new();
            for (g_idx, &alpha_j) in cut.alpha.iter().enumerate() {
                if g_idx < n_gen && alpha_j != 0.0 {
                    terms.push((g_idx, alpha_j));
                    gen_cuts[g_idx].push((c_idx, alpha_j));
                }
            }
            benders_cuts.push(BendersCutData {
                terms,
                rhs: cut.rhs,
            });
        }

        // Zonal reactive reserves
        let q_res = if q_res_active {
            let market_rules = network
                .market_data
                .market_rules
                .as_ref()
                .expect("q_res_active implies market_rules is Some");
            let reactive_products_by_id: std::collections::HashMap<
                &str,
                &surge_network::market::ReserveProduct,
            > = market_rules
                .reserve_products
                .iter()
                .filter(|p| matches!(p.kind, ReserveKind::Reactive))
                .map(|p| (p.id.as_str(), p))
                .collect();

            let n_dl = dloads.len();
            let mut prod_up_ub = vec![0.0; n_gen];
            let mut prod_dn_ub = vec![0.0; n_gen];
            let mut prod_up_cost = vec![0.0; n_gen];
            let mut prod_dn_cost = vec![0.0; n_gen];
            for (j, gd) in gens.iter().enumerate() {
                let g = &network.generators[gd.global_idx];
                let is_pqe = g
                    .reactive_capability
                    .as_ref()
                    .is_some_and(|rc| rc.pq_linear_equality.is_some());
                if is_pqe {
                    continue;
                }
                let headroom = (gd.qmax - gd.qmin).max(0.0);
                prod_up_ub[j] = headroom;
                prod_dn_ub[j] = headroom;
                if let Some(m) = g.market.as_ref() {
                    for offer in &m.reserve_offers {
                        let Some(prod) = reactive_products_by_id.get(offer.product_id.as_str())
                        else {
                            continue;
                        };
                        let c = offer.cost_per_mwh * base * dt_hours;
                        match prod.direction {
                            ReserveDirection::Up => prod_up_cost[j] = c,
                            ReserveDirection::Down => prod_dn_cost[j] = c,
                        }
                    }
                }
            }

            let mut cons_up_ub = vec![0.0; n_dl];
            let mut cons_dn_ub = vec![0.0; n_dl];
            let mut cons_up_cost = vec![0.0; n_dl];
            let mut cons_dn_cost = vec![0.0; n_dl];
            for (k, dld) in dloads.iter().enumerate() {
                let dl = &network.market_data.dispatchable_loads[dld.dl_idx];
                if dl.pq_linear_equality.is_some() {
                    continue;
                }
                let headroom = (dld.qmax - dld.qmin).max(0.0);
                cons_up_ub[k] = headroom;
                cons_dn_ub[k] = headroom;
                for offer in &dl.reserve_offers {
                    let Some(prod) = reactive_products_by_id.get(offer.product_id.as_str()) else {
                        continue;
                    };
                    let c = offer.cost_per_mwh * base * dt_hours;
                    match prod.direction {
                        ReserveDirection::Up => cons_up_cost[k] = c,
                        ReserveDirection::Down => cons_dn_cost[k] = c,
                    }
                }
            }

            let mut up_zones = Vec::new();
            let mut dn_zones = Vec::new();
            for zone in &network.market_data.reserve_zones {
                for req in &zone.zonal_requirements {
                    let Some(prod) = reactive_products_by_id.get(req.product_id.as_str()) else {
                        continue;
                    };
                    let mut prod_indices = Vec::new();
                    for (j, gd) in gens.iter().enumerate() {
                        let g = &network.generators[gd.global_idx];
                        let area = network.buses[gd.bus].area as usize;
                        let included = if req.has_explicit_participant_buses() {
                            req.includes_participant_bus_number(g.bus)
                        } else {
                            area == req.zone_id
                        };
                        if included {
                            prod_indices.push(j);
                        }
                    }
                    let mut cons_indices = Vec::new();
                    for (k, dld) in dloads.iter().enumerate() {
                        let dl = &network.market_data.dispatchable_loads[dld.dl_idx];
                        let area = network.buses[dld.bus].area as usize;
                        let included = if req.has_explicit_participant_buses() {
                            req.includes_participant_bus_number(dl.bus)
                        } else {
                            area == req.zone_id
                        };
                        if included {
                            cons_indices.push(k);
                        }
                    }
                    let req_pu = req.requirement_mw_for_period(0) / base;
                    #[allow(clippy::unnecessary_lazy_evaluations)]
                    let sf_cost = req
                        .shortfall_cost_per_unit
                        .or_else(|| match &prod.demand_curve {
                            surge_network::market::PenaltyCurve::Linear { cost_per_unit } => {
                                Some(*cost_per_unit)
                            }
                            _ => None,
                        })
                        .unwrap_or(0.0)
                        * base
                        * dt_hours;
                    let zext = QReserveZoneExt {
                        is_up: matches!(prod.direction, ReserveDirection::Up),
                        zone_id: req.zone_id,
                        req_pu,
                        sf_cost,
                        prod_indices,
                        cons_indices,
                    };
                    match prod.direction {
                        ReserveDirection::Up => up_zones.push(zext),
                        ReserveDirection::Down => dn_zones.push(zext),
                    }
                }
            }
            let n_up_zones = up_zones.len();
            let mut zones = up_zones;
            zones.extend(dn_zones);

            let mut prod_up_zones = vec![Vec::new(); n_gen];
            let mut prod_dn_zones = vec![Vec::new(); n_gen];
            let mut cons_up_zones = vec![Vec::new(); n_dl];
            let mut cons_dn_zones = vec![Vec::new(); n_dl];
            for (zi, z) in zones.iter().enumerate() {
                if z.is_up {
                    for &j in &z.prod_indices {
                        prod_up_zones[j].push(zi);
                    }
                    for &k in &z.cons_indices {
                        cons_up_zones[k].push(zi);
                    }
                } else {
                    for &j in &z.prod_indices {
                        prod_dn_zones[j].push(zi);
                    }
                    for &k in &z.cons_indices {
                        cons_dn_zones[k].push(zi);
                    }
                }
            }
            ReactiveReserveExt {
                active: true,
                prod_up_ub,
                prod_dn_ub,
                prod_up_cost,
                prod_dn_cost,
                cons_up_ub,
                cons_dn_ub,
                cons_up_cost,
                cons_dn_cost,
                n_up_zones,
                zones,
                prod_up_zones,
                prod_dn_zones,
                cons_up_zones,
                cons_dn_zones,
            }
        } else {
            ReactiveReserveExt::default()
        };

        // Explicit DC-grid HVDC (if present)
        let hvdc_dc = if options.include_hvdc != Some(false) {
            build_hvdc_nlp_data(network)?.map(|data| {
                let iconv_ub: Vec<f64> = data
                    .converters
                    .iter()
                    .map(|c| {
                        if c.i_max_pu.is_finite() && c.i_max_pu > 0.0 {
                            c.i_max_pu
                        } else {
                            let s_max = (c.p_max_pu.abs().max(c.p_min_pu.abs()).powi(2)
                                + c.q_max_pu.abs().max(c.q_min_pu.abs()).powi(2))
                            .sqrt();
                            let bv = network.buses[c.ac_bus_idx].voltage_min_pu;
                            let vm_min = if bv.is_finite() && bv > 0.0 { bv } else { 0.9 };
                            s_max / vm_min
                        }
                    })
                    .collect();
                HvdcDcGridExt { data, iconv_ub }
            })
        } else {
            None
        };

        let vm_slack_penalty = if has_vm_slacks {
            options.voltage_magnitude_slack_penalty_per_pu * base * dt_hours
        } else {
            0.0
        };
        let ang_slack_penalty = if options.angle_difference_slack_penalty_per_rad > 0.0
            && options.enforce_angle_limits
            && !angle.is_empty()
        {
            options.angle_difference_slack_penalty_per_rad * base * dt_hours
        } else {
            0.0
        };

        let ext = AcIpmExtensions {
            bctrl,
            tap_range,
            phase_range,
            tcsc_range,
            tap_ctrl_branches,
            ps_ctrl_branches,
            svc,
            hvdc_p2p,
            vm_slack_penalty,
            vm_min_orig,
            vm_max_orig,
            ang_slack_penalty,
            flowgates,
            n_total_flowgates: network.flowgates.len(),
            n_total_interfaces: network.interfaces.len(),
            benders_cuts,
            gen_cuts,
            q_res,
            hvdc_dc,
        };

        let model = Self {
            n_bus,
            n_gen,
            base_mva: base,
            dt_hours,
            slack_idx: ctx.slack_idx,
            is_slack,
            va_ref,
            vmin,
            vmax,
            vm_fixed,
            pd_pu,
            qd_pu,
            y_diag_g,
            y_diag_b,
            y_off,
            y_edges,
            gens,
            bus_gens,
            gen_pq_ineqs,
            thermal,
            angle,
            n_ineq,
            angle_rows,
            shunts,
            bus_shunts,
            storage,
            bus_storage,
            dloads,
            bus_dloads,
            dl_pq_ineqs,
            bus_p_slack_penalty,
            bus_q_slack_penalty,
            thermal_slack_penalty,
            obj_scale,
            ext,
        };
        Ok((model, kkt))
    }

    /// Evaluate bus injections `(p_calc, q_calc)`, equality residuals `(hp, hq)`,
    /// branch inequality values `c_val`, and device P-Q inequality values `(c_gpq, c_dlpq)`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_constraints(
        &self,
        vm: &[f64],
        va: &[f64],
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
        p_calc: &mut [f64],
        q_calc: &mut [f64],
        hp: &mut [f64],
        hq: &mut [f64],
        c_val: &mut [f64],
        c_gpq: &mut [f64],
        c_dlpq: &mut [f64],
    ) {
        let has_p_sl = self.has_p_bus_slacks();
        let has_q_sl = self.has_q_bus_slacks();
        let has_shunts = !self.shunts.is_empty();
        let has_sto = !self.storage.is_empty();
        let has_dl = !self.dloads.is_empty();

        if self.n_bus >= 2048 {
            let y_diag_g = &self.y_diag_g;
            let y_diag_b = &self.y_diag_b;
            let y_off = &self.y_off;
            let bus_gens = &self.bus_gens;
            let gens = &self.gens;
            let bus_shunts = &self.bus_shunts;
            let bus_storage = &self.bus_storage;
            let bus_dloads = &self.bus_dloads;
            let dloads = &self.dloads;
            let pd_pu = &self.pd_pu;
            let qd_pu = &self.qd_pu;
            p_calc
                .par_chunks_mut(512)
                .zip(q_calc.par_chunks_mut(512))
                .zip(hp.par_chunks_mut(512))
                .zip(hq.par_chunks_mut(512))
                .enumerate()
                .for_each(|(ci, (((pc, qc), hpc), hqc))| {
                    let base = ci * 512;
                    for k in 0..pc.len() {
                        let i = base + k;
                        let vi = vm[i];
                        let tai = va[i];
                        let mut p = vi * vi * y_diag_g[i];
                        let mut q = -vi * vi * y_diag_b[i];
                        for e in &y_off[i] {
                            let vj = vm[e.j];
                            let (s, c) = (tai - va[e.j]).sin_cos();
                            let vivj = vi * vj;
                            p += vivj * (e.g * c + e.b * s);
                            q += vivj * (e.g * s - e.b * c);
                        }
                        pc[k] = p;
                        qc[k] = q;
                        let mut gen_p = 0.0;
                        let mut gen_q = 0.0;
                        for &g_idx in &bus_gens[i] {
                            gen_p += pg[g_idx];
                            gen_q += gens[g_idx].effective_q(pg[g_idx], qg[g_idx]);
                        }
                        let mut r_p = p - gen_p + pd_pu[i];
                        let mut r_q = q - gen_q + qd_pu[i];
                        if has_shunts {
                            let vi2 = vi * vi;
                            for &si in &bus_shunts[i] {
                                r_q -= b_sw[si] * vi2;
                            }
                        }
                        if has_sto {
                            for &st in &bus_storage[i] {
                                r_p -= sto_dis[st] - sto_ch[st];
                            }
                        }
                        if has_dl {
                            for &dk in &bus_dloads[i] {
                                r_p += dl_p[dk];
                                r_q += dloads[dk].effective_q(dl_p[dk], dl_q[dk]);
                            }
                        }
                        if has_p_sl {
                            r_p += sp_pos[i] - sp_neg[i];
                        }
                        if has_q_sl {
                            r_q += sq_pos[i] - sq_neg[i];
                        }
                        hpc[k] = r_p;
                        hqc[k] = r_q;
                    }
                });
        } else {
            for i in 0..self.n_bus {
                let vi = vm[i];
                let tai = va[i];
                let mut p = vi * vi * self.y_diag_g[i];
                let mut q = -vi * vi * self.y_diag_b[i];
                for e in &self.y_off[i] {
                    let vj = vm[e.j];
                    let (s, c) = (tai - va[e.j]).sin_cos();
                    let vivj = vi * vj;
                    p += vivj * (e.g * c + e.b * s);
                    q += vivj * (e.g * s - e.b * c);
                }
                p_calc[i] = p;
                q_calc[i] = q;
                let mut gen_p = 0.0;
                let mut gen_q = 0.0;
                for &g_idx in &self.bus_gens[i] {
                    gen_p += pg[g_idx];
                    gen_q += self.gens[g_idx].effective_q(pg[g_idx], qg[g_idx]);
                }
                let mut r_p = p - gen_p + self.pd_pu[i];
                let mut r_q = q - gen_q + self.qd_pu[i];
                if has_shunts {
                    let vi2 = vi * vi;
                    for &si in &self.bus_shunts[i] {
                        r_q -= b_sw[si] * vi2;
                    }
                }
                if has_sto {
                    for &st in &self.bus_storage[i] {
                        r_p -= sto_dis[st] - sto_ch[st];
                    }
                }
                if has_dl {
                    for &dk in &self.bus_dloads[i] {
                        r_p += dl_p[dk];
                        r_q += self.dloads[dk].effective_q(dl_p[dk], dl_q[dk]);
                    }
                }
                if has_p_sl {
                    r_p += sp_pos[i] - sp_neg[i];
                }
                if has_q_sl {
                    r_q += sq_pos[i] - sq_neg[i];
                }
                hp[i] = r_p;
                hq[i] = r_q;
            }
        }

        let n_th = self.thermal.len();
        let has_th_sl = self.has_thermal_slacks();
        if n_th >= 2048 {
            let (c_from, c_rest) = c_val.split_at_mut(n_th);
            let c_to = &mut c_rest[..n_th];
            self.thermal
                .par_chunks(512)
                .zip(c_from.par_chunks_mut(512))
                .zip(c_to.par_chunks_mut(512))
                .enumerate()
                .for_each(|(ci, ((tb_chunk, cf_chunk), ct_chunk))| {
                    let base = ci * 512;
                    for k in 0..tb_chunk.len() {
                        let l = base + k;
                        let tb = &tb_chunk[k];
                        let ba = &tb.adm;
                        let vf = vm[ba.from];
                        let vt = vm[ba.to];
                        let (s, c) = (va[ba.from] - va[ba.to]).sin_cos();
                        let vfvt = vf * vt;
                        let pf = vf * vf * ba.g_ff + vfvt * (ba.g_ft * c + ba.b_ft * s);
                        let qf = -vf * vf * ba.b_ff + vfvt * (ba.g_ft * s - ba.b_ft * c);
                        let pt = vt * vt * ba.g_tt + vfvt * (ba.g_tf * c - ba.b_tf * s);
                        let qt = -vt * vt * ba.b_tt + vfvt * (-ba.g_tf * s - ba.b_tf * c);
                        let mut rf = pf * pf + qf * qf;
                        let mut rt = pt * pt + qt * qt;
                        if has_th_sl {
                            let sf = th_sig_f[l];
                            let st = th_sig_t[l];
                            rf -= 2.0 * tb.s_max_pu * sf + sf * sf;
                            rt -= 2.0 * tb.s_max_pu * st + st * st;
                        }
                        cf_chunk[k] = tb.s_scale * rf - 1.0;
                        ct_chunk[k] = tb.s_scale * rt - 1.0;
                    }
                });
        } else {
            for (l, tb) in self.thermal.iter().enumerate() {
                let ba = &tb.adm;
                let vf = vm[ba.from];
                let vt = vm[ba.to];
                let (s, c) = (va[ba.from] - va[ba.to]).sin_cos();
                let vfvt = vf * vt;
                let pf = vf * vf * ba.g_ff + vfvt * (ba.g_ft * c + ba.b_ft * s);
                let qf = -vf * vf * ba.b_ff + vfvt * (ba.g_ft * s - ba.b_ft * c);
                let pt = vt * vt * ba.g_tt + vfvt * (ba.g_tf * c - ba.b_tf * s);
                let qt = -vt * vt * ba.b_tt + vfvt * (-ba.g_tf * s - ba.b_tf * c);
                let mut rf = pf * pf + qf * qf;
                let mut rt = pt * pt + qt * qt;
                if has_th_sl {
                    let sf = th_sig_f[l];
                    let st = th_sig_t[l];
                    rf -= 2.0 * tb.s_max_pu * sf + sf * sf;
                    rt -= 2.0 * tb.s_max_pu * st + st * st;
                }
                c_val[l] = tb.s_scale * rf - 1.0;
                c_val[n_th + l] = tb.s_scale * rt - 1.0;
            }
        }

        for (a_idx, ab) in self.angle.iter().enumerate() {
            let diff = va[ab.from] - va[ab.to];
            let (hi_row, lo_row) = self.angle_rows[a_idx];
            if let Some(r) = hi_row {
                c_val[r] = diff - ab.hi;
            }
            if let Some(r) = lo_row {
                c_val[r] = ab.lo - diff;
            }
        }

        // Device P-Q inequalities
        if !self.gen_pq_ineqs.is_empty() {
            for (g, gd) in self.gens.iter().enumerate() {
                if !gd.pq_ineq_range.is_empty() {
                    let p = pg[g];
                    let q = gd.effective_q(p, qg[g]);
                    for r in gd.pq_ineq_range.clone() {
                        let iq = &self.gen_pq_ineqs[r];
                        c_gpq[r] = iq.a * p + iq.b * q - iq.rhs;
                    }
                }
            }
        }
        if !self.dl_pq_ineqs.is_empty() {
            for (k, dld) in self.dloads.iter().enumerate() {
                if !dld.pq_ineq_range.is_empty() {
                    let p = dl_p[k];
                    let q = dld.effective_q(p, dl_q[k]);
                    for r in dld.pq_ineq_range.clone() {
                        let iq = &self.dl_pq_ineqs[r];
                        c_dlpq[r] = iq.a * p + iq.b * q - iq.rhs;
                    }
                }
            }
        }
    }

    /// Evaluate all extended feature contributions on top of [`Self::eval_constraints`].
    /// No-op when no extensions are active.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_ext_constraints(
        &self,
        vm: &[f64],
        va: &[f64],
        pg: &[f64],
        hp: &mut [f64],
        hq: &mut [f64],
        c_val: &mut [f64],
        c_gpq: &mut [f64],
        c_dlpq: &mut [f64],
        ext_in: ExtPrimalView<'_>,
        ext_out: ExtEvalOut<'_>,
    ) {
        let ext = &self.ext;

        // 1. Branch controls (taps, phase shifters, TCSC)
        for (k, bc) in ext.bctrl.iter().enumerate() {
            let (dpf, dqf, dpt, dqt) = bc.eval_delta_pq(ext_in.bctrl[k], vm, va);
            hp[bc.from] += dpf;
            hq[bc.from] += dqf;
            hp[bc.to] += dpt;
            hq[bc.to] += dqt;
        }

        // 2. SVC shunt reactive injections
        for (k, sv) in ext.svc.iter().enumerate() {
            let v = vm[sv.bus];
            hq[sv.bus] -= ext_in.svc[k] * v * v;
        }

        // 3. Point-to-point HVDC split-loss injections
        for (k, l) in ext.hvdc_p2p.iter().enumerate() {
            let p = ext_in.hvdc_p2p[k];
            let half_loss = 0.5 * l.loss_c_pu * p * p;
            hp[l.from] += p + half_loss;
            hp[l.to] += -p + half_loss;
        }

        // 4. Soft voltage-magnitude slack inequalities
        if ext.has_vm_slacks() {
            for (i, &vi) in vm.iter().enumerate().take(self.n_bus) {
                ext_out.vm_c_hi[i] = vi - ext_in.vm_sl_hi[i] - ext.vm_max_orig[i];
                ext_out.vm_c_lo[i] = -vi - ext_in.vm_sl_lo[i] + ext.vm_min_orig[i];
            }
        }

        // 5. Soft angle-difference slack relaxations
        if ext.has_ang_slacks(self.angle.len()) {
            for (ai, &(hi_row, lo_row)) in self.angle_rows.iter().enumerate() {
                if let Some(r) = hi_row {
                    c_val[r] -= ext_in.ang_sl_hi[ai];
                }
                if let Some(r) = lo_row {
                    c_val[r] -= ext_in.ang_sl_lo[ai];
                }
            }
        }

        // 6. Flowgates & interfaces
        for (j, fg) in ext.flowgates.iter().enumerate() {
            let flow = fg.eval_flow(vm, va);
            ext_out.fg_c_hi[j] = flow - fg.hi_pu;
            ext_out.fg_c_lo[j] = fg.lo_pu - flow;
        }

        // 7. Benders cuts (α^T Pg - rhs <= 0)
        for (c_idx, cut) in ext.benders_cuts.iter().enumerate() {
            let mut val = 0.0;
            for &(g_idx, alpha_j) in &cut.terms {
                val += alpha_j * pg[g_idx];
            }
            ext_out.cuts_c[c_idx] = val - cut.rhs;
        }

        // 8. Zonal reactive reserves (per-device headroom coupling + zonal balance)
        if ext.q_res.active {
            for (g, gd) in self.gens.iter().enumerate() {
                let qru = ext_in.prod_qru[g];
                let qrd = ext_in.prod_qrd[g];
                for r in gd.pq_ineq_range.clone() {
                    match self.gen_pq_ineqs[r].q_res {
                        QResRole::None => {}
                        QResRole::Up => c_gpq[r] += qru,
                        QResRole::Down => c_gpq[r] += qrd,
                    }
                }
            }
            for (k, dld) in self.dloads.iter().enumerate() {
                let qru = ext_in.cons_qru[k];
                let qrd = ext_in.cons_qrd[k];
                for r in dld.pq_ineq_range.clone() {
                    match self.dl_pq_ineqs[r].q_res {
                        QResRole::None => {}
                        QResRole::Up => c_dlpq[r] += qru,
                        QResRole::Down => c_dlpq[r] += qrd,
                    }
                }
            }
            for (zi, z) in ext.q_res.zones.iter().enumerate() {
                let mut sum = ext_in.zone_qsf[zi];
                if z.is_up {
                    for &j in &z.prod_indices {
                        sum += ext_in.prod_qru[j];
                    }
                    for &k in &z.cons_indices {
                        sum += ext_in.cons_qru[k];
                    }
                } else {
                    for &j in &z.prod_indices {
                        sum += ext_in.prod_qrd[j];
                    }
                    for &k in &z.cons_indices {
                        sum += ext_in.cons_qrd[k];
                    }
                }
                ext_out.zone_c[zi] = z.req_pu - sum;
            }
        }

        // 9. Explicit DC-grid HVDC
        if let Some(ref h) = ext.hvdc_dc {
            h.eval_constraints(
                vm,
                ext_in.hvdc_vdc,
                ext_in.hvdc_pconv,
                ext_in.hvdc_qconv,
                ext_in.hvdc_iconv,
                hp,
                hq,
                ext_out.hvdc_res_kcl,
                ext_out.hvdc_res_ieq,
                ext_out.hvdc_res_dcctrl,
                ext_out.hvdc_res_acctrl,
            );
        }
    }

    /// Evaluate scaled objective, all dual gradient residuals, local device Schur inverses,
    /// AND assemble the complete condensed `4N × 4N` KKT matrix directly into `kkt`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn assemble_kkt_and_residuals(
        &self,
        vm: &[f64],
        va: &[f64],
        pg: &[f64],
        _qg: &[f64],
        b_sw: &[f64],
        sto_dis: &[f64],
        sto_ch: &[f64],
        dl_p: &[f64],
        _dl_q: &[f64],
        sp_pos: &[f64],
        sp_neg: &[f64],
        sq_pos: &[f64],
        sq_neg: &[f64],
        th_sig_f: &[f64],
        th_sig_t: &[f64],
        lam_p: &[f64],
        lam_q: &[f64],
        nu: &[f64],
        slack: &[f64],
        nu_gpq: &[f64],
        s_gpq: &[f64],
        nu_dlpq: &[f64],
        s_dlpq: &[f64],
        p_calc: &[f64],
        q_calc: &[f64],
        sigma_vm: &[f64],
        sigma_pg: &[f64],
        sigma_qg: &[f64],
        sigma_sw: &[f64],
        sigma_dis: &[f64],
        sigma_ch: &[f64],
        sigma_dlp: &[f64],
        sigma_dlq: &[f64],
        sigma_spp: &[f64],
        sigma_spn: &[f64],
        sigma_sqp: &[f64],
        sigma_sqn: &[f64],
        sigma_thf: &[f64],
        sigma_tht: &[f64],
        delta_w: f64,
        delta_c: f64,
        kkt: &mut CondensedKkt,
        grad_vm: &mut [f64],
        grad_va: &mut [f64],
        grad_pg: &mut [f64],
        grad_qg: &mut [f64],
        grad_sw: &mut [f64],
        grad_dis: &mut [f64],
        grad_ch: &mut [f64],
        grad_dlp: &mut [f64],
        grad_dlq: &mut [f64],
        grad_spp: &mut [f64],
        grad_spn: &mut [f64],
        grad_sqp: &mut [f64],
        grad_sqn: &mut [f64],
        grad_thf: &mut [f64],
        grad_tht: &mut [f64],
        // Symmetric `2×2` inverse `[i00, i01, i11]` for each generator's `(Pg, Qg)` block.
        gen_minv: &mut [[f64; 3]],
        // Symmetric `2×2` inverse `[i00, i01, i11]` for each dispatchable load's `(P_dl, Q_dl)` block.
        dl_minv: &mut [[f64; 3]],
        d_sw: &mut [f64],
        d_dis: &mut [f64],
        d_ch: &mut [f64],
        d_spp: &mut [f64],
        d_spn: &mut [f64],
        d_sqp: &mut [f64],
        d_sqn: &mut [f64],
        h_thf: &mut [f64],
        h_tht: &mut [f64],
        w_thf: &mut [f64],
        w_tht: &mut [f64],
        th_grad_from: &mut [[f64; 4]],
        th_grad_to: &mut [[f64; 4]],
        y_edge_aux: &mut [[f64; 8]],
        th_h_buf: &mut [[[f64; 4]; 4]],
        ext_state: &mut ExtState,
        ext_work: &mut ExtWork,
    ) -> f64 {
        kkt.zero_matrix();
        grad_vm.fill(0.0);
        grad_va.fill(0.0);

        let bl = self.ext.border_layout();
        if bl.m > 0 {
            let signs = self.ext.border_signs();
            ext_work.border.reset(bl.m, &signs);
        } else {
            ext_work.border.m = 0;
        }

        let mut obj_scaled = 0.0_f64;
        // Per-bus eliminated `(LP, LP)`, `(LQ, LP)`, `(LQ, LQ)` block entries
        let mut d_lam_pp = vec![-delta_c; self.n_bus];
        let mut d_lam_pq = vec![0.0_f64; self.n_bus];
        let mut d_lam_qq = vec![-delta_c; self.n_bus];

        // 1a. Generators: cost + target tracking + P-Q constraints (+ optional Benders cuts / Q-reserves).
        let q_res_active = self.ext.q_res.active;
        let has_cuts = !self.ext.benders_cuts.is_empty();
        for (g_idx, gd) in self.gens.iter().enumerate() {
            let (f, df, d2f) = gd.eval_cost(pg[g_idx], self.base_mva, self.dt_hours);
            let f_s = f * self.obj_scale;
            let df_s = df * self.obj_scale;
            let d2f_s = d2f * self.obj_scale;
            obj_scaled += f_s;

            let mut cut_grad_p = 0.0;
            if has_cuts {
                for &(c_idx, a_c) in &self.ext.gen_cuts[g_idx] {
                    cut_grad_p += ext_state.cuts.nu[c_idx] * a_c;
                }
            }

            if let Some((slope, _)) = gd.pq_eq {
                // Exact equality q = slope * p + intercept (1-DOF in p; q_res fixed to 0 if active)
                grad_pg[g_idx] = df_s - lam_p[gd.bus] - slope * lam_q[gd.bus] + cut_grad_p;
                grad_qg[g_idx] = 0.0;
                if q_res_active {
                    ext_state.prod_qru.grad[g_idx] = 0.0;
                    ext_state.prod_qrd.grad[g_idx] = 0.0;
                }
                if gd.p_fixed {
                    gen_minv[g_idx] = [0.0, 0.0, 0.0];
                    if q_res_active {
                        ext_work.gen_elim4[g_idx] = DeviceSaddleElim::default();
                    }
                } else {
                    let mut dp = (d2f_s + sigma_pg[g_idx] + delta_w).max(1e-12);
                    for r in gd.pq_ineq_range.clone() {
                        let iq = &self.gen_pq_ineqs[r];
                        let eff_a = iq.a + iq.b * slope;
                        grad_pg[g_idx] += nu_gpq[r] * eff_a;
                        dp += (nu_gpq[r] / s_gpq[r].max(1e-16)) * eff_a * eff_a;
                    }
                    let inv_dp = 1.0 / dp;
                    gen_minv[g_idx] = [inv_dp, 0.0, 0.0];
                    if q_res_active {
                        ext_work.gen_elim4[g_idx] = DeviceSaddleElim::default();
                    }
                    d_lam_pp[gd.bus] -= inv_dp;
                    d_lam_pq[gd.bus] -= slope * inv_dp;
                    d_lam_qq[gd.bus] -= slope * slope * inv_dp;
                    if has_cuts {
                        let cuts_g = &self.ext.gen_cuts[g_idx];
                        for (i1, &(c1, a1)) in cuts_g.iter().enumerate() {
                            let col1 = bl.cut_offset + c1;
                            ext_work
                                .border
                                .add_u(col1, 4 * gd.bus + DOF_LP, inv_dp * a1);
                            ext_work
                                .border
                                .add_u(col1, 4 * gd.bus + DOF_LQ, slope * inv_dp * a1);
                            for &(c2, a2) in &cuts_g[i1..] {
                                ext_work.border.add_b_sym(
                                    col1,
                                    bl.cut_offset + c2,
                                    -a1 * a2 * inv_dp,
                                );
                            }
                        }
                    }
                }
            } else if q_res_active {
                // Full 4×4 local elimination of [Pg, Qg, qru, qrd]
                let c_qru_s = self.ext.q_res.prod_up_cost[g_idx] * self.obj_scale;
                let c_qrd_s = self.ext.q_res.prod_dn_cost[g_idx] * self.obj_scale;
                obj_scaled +=
                    c_qru_s * ext_state.prod_qru.x[g_idx] + c_qrd_s * ext_state.prod_qrd.x[g_idx];

                let mut g4 = [
                    df_s - lam_p[gd.bus] + cut_grad_p,
                    -lam_q[gd.bus],
                    c_qru_s,
                    c_qrd_s,
                ];
                for &zi in &self.ext.q_res.prod_up_zones[g_idx] {
                    g4[2] -= ext_state.zone_ineq.nu[zi];
                }
                for &zi in &self.ext.q_res.prod_dn_zones[g_idx] {
                    g4[3] -= ext_state.zone_ineq.nu[zi];
                }
                let diag4 = [
                    (d2f_s + sigma_pg[g_idx] + delta_w).max(1e-12),
                    (sigma_qg[g_idx] + delta_w).max(1e-12),
                    (ext_state.prod_qru.sigma[g_idx] + delta_w).max(1e-12),
                    (ext_state.prod_qrd.sigma[g_idx] + delta_w).max(1e-12),
                ];
                let mut rows = Vec::with_capacity(gd.pq_ineq_range.len());
                for r in gd.pq_ineq_range.clone() {
                    let iq = &self.gen_pq_ineqs[r];
                    let nu_r = nu_gpq[r];
                    let row_v = [
                        iq.a,
                        iq.b,
                        if iq.q_res == QResRole::Up { 1.0 } else { 0.0 },
                        if iq.q_res == QResRole::Down { 1.0 } else { 0.0 },
                    ];
                    for a in 0..4 {
                        g4[a] += nu_r * row_v[a];
                    }
                    rows.push((row_v, s_gpq[r].max(1e-16), nu_r));
                }
                grad_pg[g_idx] = g4[0];
                grad_qg[g_idx] = g4[1];
                ext_state.prod_qru.grad[g_idx] = g4[2];
                ext_state.prod_qrd.grad[g_idx] = g4[3];

                let active = [
                    !gd.p_fixed,
                    !gd.q_fixed,
                    !ext_state.prod_qru.fixed[g_idx],
                    !ext_state.prod_qrd.fixed[g_idx],
                ];
                let elim = DeviceSaddleElim::build(diag4, active, &rows);
                let inv4 = elim.inv4;
                ext_work.gen_elim4[g_idx] = elim;
                gen_minv[g_idx] = [inv4[0][0], inv4[0][1], inv4[1][1]];
                d_lam_pp[gd.bus] -= inv4[0][0];
                d_lam_pq[gd.bus] -= inv4[0][1];
                d_lam_qq[gd.bus] -= inv4[1][1];

                // Scatter zone couplings into U and B (producer bus sign s_bus = -1.0)
                let up_z = &self.ext.q_res.prod_up_zones[g_idx];
                let dn_z = &self.ext.q_res.prod_dn_zones[g_idx];
                for (i1, &z1) in up_z.iter().enumerate() {
                    let col1 = bl.qzone_offset + z1;
                    ext_work
                        .border
                        .add_u(col1, 4 * gd.bus + DOF_LP, -inv4[0][2]);
                    ext_work
                        .border
                        .add_u(col1, 4 * gd.bus + DOF_LQ, -inv4[1][2]);
                    for &z2 in &up_z[i1..] {
                        ext_work
                            .border
                            .add_b_sym(col1, bl.qzone_offset + z2, -inv4[2][2]);
                    }
                    for &z2 in dn_z {
                        ext_work
                            .border
                            .add_b_sym(col1, bl.qzone_offset + z2, -inv4[2][3]);
                    }
                }
                for (i1, &z1) in dn_z.iter().enumerate() {
                    let col1 = bl.qzone_offset + z1;
                    ext_work
                        .border
                        .add_u(col1, 4 * gd.bus + DOF_LP, -inv4[0][3]);
                    ext_work
                        .border
                        .add_u(col1, 4 * gd.bus + DOF_LQ, -inv4[1][3]);
                    for &z2 in &dn_z[i1..] {
                        ext_work
                            .border
                            .add_b_sym(col1, bl.qzone_offset + z2, -inv4[3][3]);
                    }
                }
                if has_cuts {
                    let cuts_g = &self.ext.gen_cuts[g_idx];
                    for (i1, &(c1, a1)) in cuts_g.iter().enumerate() {
                        let col1 = bl.cut_offset + c1;
                        ext_work
                            .border
                            .add_u(col1, 4 * gd.bus + DOF_LP, inv4[0][0] * a1);
                        ext_work
                            .border
                            .add_u(col1, 4 * gd.bus + DOF_LQ, inv4[1][0] * a1);
                        for &(c2, a2) in &cuts_g[i1..] {
                            ext_work.border.add_b_sym(
                                col1,
                                bl.cut_offset + c2,
                                -a1 * a2 * inv4[0][0],
                            );
                        }
                        for &zu in up_z {
                            ext_work
                                .border
                                .add_b_sym(col1, bl.qzone_offset + zu, a1 * inv4[0][2]);
                        }
                        for &zd in dn_z {
                            ext_work
                                .border
                                .add_b_sym(col1, bl.qzone_offset + zd, a1 * inv4[0][3]);
                        }
                    }
                }
            } else {
                let mut gp = df_s - lam_p[gd.bus] + cut_grad_p;
                let mut gq = -lam_q[gd.bus];
                let mut m00 = (d2f_s + sigma_pg[g_idx] + delta_w).max(1e-12);
                let mut m01 = 0.0_f64;
                let mut m11 = (sigma_qg[g_idx] + delta_w).max(1e-12);
                for r in gd.pq_ineq_range.clone() {
                    let iq = &self.gen_pq_ineqs[r];
                    let nu_r = nu_gpq[r];
                    let w_r = nu_r / s_gpq[r].max(1e-16);
                    gp += nu_r * iq.a;
                    gq += nu_r * iq.b;
                    m00 += w_r * iq.a * iq.a;
                    m01 += w_r * iq.a * iq.b;
                    m11 += w_r * iq.b * iq.b;
                }
                grad_pg[g_idx] = gp;
                grad_qg[g_idx] = gq;
                let inv = invert_2x2_device(m00, m01, m11, gd.p_fixed, gd.q_fixed);
                gen_minv[g_idx] = inv;
                d_lam_pp[gd.bus] -= inv[0];
                d_lam_pq[gd.bus] -= inv[1];
                d_lam_qq[gd.bus] -= inv[2];
                if has_cuts {
                    let cuts_g = &self.ext.gen_cuts[g_idx];
                    for (i1, &(c1, a1)) in cuts_g.iter().enumerate() {
                        let col1 = bl.cut_offset + c1;
                        ext_work
                            .border
                            .add_u(col1, 4 * gd.bus + DOF_LP, inv[0] * a1);
                        ext_work
                            .border
                            .add_u(col1, 4 * gd.bus + DOF_LQ, inv[1] * a1);
                        for &(c2, a2) in &cuts_g[i1..] {
                            ext_work
                                .border
                                .add_b_sym(col1, bl.cut_offset + c2, -a1 * a2 * inv[0]);
                        }
                    }
                }
            }
        }

        // 1b. Native storage units `(p_dis, p_ch)` eliminated into `d_lam_pp[bus]`.
        for (s, sd) in self.storage.iter().enumerate() {
            let (fd, dfd) = sd.eval_dis_cost(sto_dis[s], self.base_mva, self.dt_hours);
            let (fc, dfc) = sd.eval_ch_cost(sto_ch[s], self.base_mva, self.dt_hours);
            obj_scaled += (fd + fc) * self.obj_scale;

            // P-balance has `-(dis - ch)` => dL/d_dis = dfd_s - lam_p, dL/d_ch = dfc_s + lam_p
            grad_dis[s] = dfd * self.obj_scale - lam_p[sd.bus];
            grad_ch[s] = dfc * self.obj_scale + lam_p[sd.bus];

            if sd.dis_fixed {
                d_dis[s] = 0.0;
            } else {
                let dd = (sigma_dis[s] + delta_w).max(1e-12);
                d_dis[s] = dd;
                d_lam_pp[sd.bus] -= 1.0 / dd;
            }
            if sd.ch_fixed {
                d_ch[s] = 0.0;
            } else {
                let dc = (sigma_ch[s] + delta_w).max(1e-12);
                d_ch[s] = dc;
                d_lam_pp[sd.bus] -= 1.0 / dc;
            }
        }

        // 1c. Dispatchable loads `(dl_p, dl_q)` eliminated into bus `(LP, LQ)`.
        for (k, dld) in self.dloads.iter().enumerate() {
            let (f, df, d2f) = dld.eval_cost(dl_p[k], self.base_mva, self.dt_hours);
            let f_s = f * self.obj_scale;
            let df_s = df * self.obj_scale;
            let d2f_s = d2f * self.obj_scale;
            obj_scaled += f_s;

            if let Some((slope, _)) = dld.pq_eq {
                grad_dlp[k] = df_s + lam_p[dld.bus] + slope * lam_q[dld.bus];
                grad_dlq[k] = 0.0;
                if q_res_active {
                    ext_state.cons_qru.grad[k] = 0.0;
                    ext_state.cons_qrd.grad[k] = 0.0;
                }
                if dld.p_fixed {
                    dl_minv[k] = [0.0, 0.0, 0.0];
                    if q_res_active {
                        ext_work.dl_elim4[k] = DeviceSaddleElim::default();
                    }
                } else {
                    let mut dp = (d2f_s + sigma_dlp[k] + delta_w).max(1e-12);
                    for r in dld.pq_ineq_range.clone() {
                        let iq = &self.dl_pq_ineqs[r];
                        let eff_a = iq.a + iq.b * slope;
                        grad_dlp[k] += nu_dlpq[r] * eff_a;
                        dp += (nu_dlpq[r] / s_dlpq[r].max(1e-16)) * eff_a * eff_a;
                    }
                    let inv_dp = 1.0 / dp;
                    dl_minv[k] = [inv_dp, 0.0, 0.0];
                    if q_res_active {
                        ext_work.dl_elim4[k] = DeviceSaddleElim::default();
                    }
                    d_lam_pp[dld.bus] -= inv_dp;
                    d_lam_pq[dld.bus] -= slope * inv_dp;
                    d_lam_qq[dld.bus] -= slope * slope * inv_dp;
                }
            } else if q_res_active {
                let c_qru_s = self.ext.q_res.cons_up_cost[k] * self.obj_scale;
                let c_qrd_s = self.ext.q_res.cons_dn_cost[k] * self.obj_scale;
                obj_scaled += c_qru_s * ext_state.cons_qru.x[k] + c_qrd_s * ext_state.cons_qrd.x[k];

                let mut g4 = [df_s + lam_p[dld.bus], lam_q[dld.bus], c_qru_s, c_qrd_s];
                for &zi in &self.ext.q_res.cons_up_zones[k] {
                    g4[2] -= ext_state.zone_ineq.nu[zi];
                }
                for &zi in &self.ext.q_res.cons_dn_zones[k] {
                    g4[3] -= ext_state.zone_ineq.nu[zi];
                }
                let diag4 = [
                    (d2f_s + sigma_dlp[k] + delta_w).max(1e-12),
                    (sigma_dlq[k] + delta_w).max(1e-12),
                    (ext_state.cons_qru.sigma[k] + delta_w).max(1e-12),
                    (ext_state.cons_qrd.sigma[k] + delta_w).max(1e-12),
                ];
                let mut rows = Vec::with_capacity(dld.pq_ineq_range.len());
                for r in dld.pq_ineq_range.clone() {
                    let iq = &self.dl_pq_ineqs[r];
                    let nu_r = nu_dlpq[r];
                    let row_v = [
                        iq.a,
                        iq.b,
                        if iq.q_res == QResRole::Up { 1.0 } else { 0.0 },
                        if iq.q_res == QResRole::Down { 1.0 } else { 0.0 },
                    ];
                    for a in 0..4 {
                        g4[a] += nu_r * row_v[a];
                    }
                    rows.push((row_v, s_dlpq[r].max(1e-16), nu_r));
                }
                grad_dlp[k] = g4[0];
                grad_dlq[k] = g4[1];
                ext_state.cons_qru.grad[k] = g4[2];
                ext_state.cons_qrd.grad[k] = g4[3];

                let active = [
                    !dld.p_fixed,
                    !dld.q_fixed,
                    !ext_state.cons_qru.fixed[k],
                    !ext_state.cons_qrd.fixed[k],
                ];
                let elim = DeviceSaddleElim::build(diag4, active, &rows);
                let inv4 = elim.inv4;
                ext_work.dl_elim4[k] = elim;
                dl_minv[k] = [inv4[0][0], inv4[0][1], inv4[1][1]];
                d_lam_pp[dld.bus] -= inv4[0][0];
                d_lam_pq[dld.bus] -= inv4[0][1];
                d_lam_qq[dld.bus] -= inv4[1][1];

                // Consumer bus sign s_bus = +1.0
                let up_z = &self.ext.q_res.cons_up_zones[k];
                let dn_z = &self.ext.q_res.cons_dn_zones[k];
                for (i1, &z1) in up_z.iter().enumerate() {
                    let col1 = bl.qzone_offset + z1;
                    ext_work
                        .border
                        .add_u(col1, 4 * dld.bus + DOF_LP, inv4[0][2]);
                    ext_work
                        .border
                        .add_u(col1, 4 * dld.bus + DOF_LQ, inv4[1][2]);
                    for &z2 in &up_z[i1..] {
                        ext_work
                            .border
                            .add_b_sym(col1, bl.qzone_offset + z2, -inv4[2][2]);
                    }
                    for &z2 in dn_z {
                        ext_work
                            .border
                            .add_b_sym(col1, bl.qzone_offset + z2, -inv4[2][3]);
                    }
                }
                for (i1, &z1) in dn_z.iter().enumerate() {
                    let col1 = bl.qzone_offset + z1;
                    ext_work
                        .border
                        .add_u(col1, 4 * dld.bus + DOF_LP, inv4[0][3]);
                    ext_work
                        .border
                        .add_u(col1, 4 * dld.bus + DOF_LQ, inv4[1][3]);
                    for &z2 in &dn_z[i1..] {
                        ext_work
                            .border
                            .add_b_sym(col1, bl.qzone_offset + z2, -inv4[3][3]);
                    }
                }
            } else {
                let mut gp = df_s + lam_p[dld.bus];
                let mut gq = lam_q[dld.bus];
                let mut m00 = (d2f_s + sigma_dlp[k] + delta_w).max(1e-12);
                let mut m01 = 0.0_f64;
                let mut m11 = (sigma_dlq[k] + delta_w).max(1e-12);
                for r in dld.pq_ineq_range.clone() {
                    let iq = &self.dl_pq_ineqs[r];
                    let nu_r = nu_dlpq[r];
                    let w_r = nu_r / s_dlpq[r].max(1e-16);
                    gp += nu_r * iq.a;
                    gq += nu_r * iq.b;
                    m00 += w_r * iq.a * iq.a;
                    m01 += w_r * iq.a * iq.b;
                    m11 += w_r * iq.b * iq.b;
                }
                grad_dlp[k] = gp;
                grad_dlq[k] = gq;
                let inv = invert_2x2_device(m00, m01, m11, dld.p_fixed, dld.q_fixed);
                dl_minv[k] = inv;
                d_lam_pp[dld.bus] -= inv[0];
                d_lam_pq[dld.bus] -= inv[1];
                d_lam_qq[dld.bus] -= inv[2];
            }
        }

        // 1d. Soft bus P/Q balance slacks eliminated into `d_lam_pp` / `d_lam_qq`.
        if self.has_p_bus_slacks() {
            let cp_s = self.bus_p_slack_penalty * self.obj_scale;
            for i in 0..self.n_bus {
                obj_scaled += cp_s * (sp_pos[i] + sp_neg[i]);
                grad_spp[i] = cp_s + lam_p[i];
                grad_spn[i] = cp_s - lam_p[i];
                let dp = (sigma_spp[i] + delta_w).max(1e-12);
                let dn = (sigma_spn[i] + delta_w).max(1e-12);
                d_spp[i] = dp;
                d_spn[i] = dn;
                d_lam_pp[i] -= 1.0 / dp + 1.0 / dn;
            }
        }
        if self.has_q_bus_slacks() {
            let cq_s = self.bus_q_slack_penalty * self.obj_scale;
            for i in 0..self.n_bus {
                obj_scaled += cq_s * (sq_pos[i] + sq_neg[i]);
                grad_sqp[i] = cq_s + lam_q[i];
                grad_sqn[i] = cq_s - lam_q[i];
                let dp = (sigma_sqp[i] + delta_w).max(1e-12);
                let dn = (sigma_sqn[i] + delta_w).max(1e-12);
                d_sqp[i] = dp;
                d_sqn[i] = dn;
                d_lam_qq[i] -= 1.0 / dp + 1.0 / dn;
            }
        }

        // 2a. Bus diagonal blocks: diagonal Jacobian, self-admittance Hessian, barrier, D_λ.
        for i in 0..self.n_bus {
            let vi = vm[i];
            let lpi = lam_p[i];
            let lqi = lam_q[i];
            let gii = self.y_diag_g[i];
            let bii = self.y_diag_b[i];

            let inv_vi = 1.0 / vi;
            let dp_dvi = p_calc[i] * inv_vi + vi * gii;
            let dp_dai = -q_calc[i] - vi * vi * bii;
            let dq_dvi = q_calc[i] * inv_vi - vi * bii;
            let dq_dai = p_calc[i] - vi * vi * gii;

            grad_vm[i] = lpi * dp_dvi + lqi * dq_dvi;
            grad_va[i] = lpi * dp_dai + lqi * dq_dai;

            kkt.add_diag(i, DOF_LP, DOF_VM, dp_dvi);
            kkt.add_diag(i, DOF_LP, DOF_VA, dp_dai);
            kkt.add_diag(i, DOF_LQ, DOF_VM, dq_dvi);
            kkt.add_diag(i, DOF_LQ, DOF_VA, dq_dai);

            let h_vv_self = 2.0 * (lpi * gii - lqi * bii);
            kkt.add_diag(i, DOF_VM, DOF_VM, h_vv_self + sigma_vm[i] + delta_w);
            kkt.add_diag(i, DOF_VA, DOF_VA, delta_w);
            kkt.add_diag(i, DOF_LP, DOF_LP, d_lam_pp[i]);
            if d_lam_pq[i] != 0.0 {
                kkt.add_diag(i, DOF_LQ, DOF_LP, d_lam_pq[i]);
            }
            kkt.add_diag(i, DOF_LQ, DOF_LQ, d_lam_qq[i]);
        }

        // 2a'. Switched shunts (`hq[i] -= b_sw * Vm[i]²`): exact Jacobian, Hessian, and Schur elimination.
        for (si, sh) in self.shunts.iter().enumerate() {
            let i = sh.bus;
            let vi = vm[i];
            let lqi = lam_q[i];
            let b = b_sw[si];
            let j_b = -(vi * vi);
            let dq_dv_extra = -2.0 * b * vi;
            let h_vv_extra = -2.0 * lqi * b;
            let h_vb = -2.0 * lqi * vi;

            grad_vm[i] += lqi * dq_dv_extra;
            grad_sw[si] = lqi * j_b;
            kkt.add_diag(i, DOF_LQ, DOF_VM, dq_dv_extra);
            kkt.add_diag(i, DOF_VM, DOF_VM, h_vv_extra);

            if sh.b_fixed {
                d_sw[si] = 0.0;
            } else {
                let ds = (sigma_sw[si] + delta_w).max(1e-12);
                d_sw[si] = ds;
                let inv_ds = 1.0 / ds;
                kkt.add_diag(i, DOF_VM, DOF_VM, -h_vb * h_vb * inv_ds);
                kkt.add_diag(i, DOF_LQ, DOF_VM, -j_b * h_vb * inv_ds);
                kkt.add_diag(i, DOF_LQ, DOF_LQ, -j_b * j_b * inv_ds);
            }
        }

        // 2b. Undirected Y_bus edges in parallel: single sin_cos per edge + direct 4×4 block write!
        kkt.scatter_unique_edges_par(&self.y_edges, y_edge_aux, |ue| {
            let vh = vm[ue.hi];
            let vl = vm[ue.lo];
            let (s, c) = (va[ue.hi] - va[ue.lo]).sin_cos();
            let vhl = vh * vl;

            let t1_h = ue.g_hl * c + ue.b_hl * s;
            let t2_h = ue.g_hl * s - ue.b_hl * c;
            let lph = lam_p[ue.hi];
            let lqh = lam_q[ue.hi];
            let dp_h_vl = vh * t1_h;
            let dp_h_al = vhl * t2_h;
            let dq_h_vl = vh * t2_h;
            let dq_h_al = -vhl * t1_h;
            let alpha_h = lph * t1_h + lqh * t2_h;
            let beta_h = -lph * t2_h + lqh * t1_h;

            let t1_l = ue.g_lh * c - ue.b_lh * s;
            let t2_l = -ue.g_lh * s - ue.b_lh * c;
            let lpl = lam_p[ue.lo];
            let lql = lam_q[ue.lo];
            let dp_l_vh = vl * t1_l;
            let dp_l_ah = vhl * t2_l;
            let dq_l_vh = vl * t2_l;
            let dq_l_ah = -vhl * t1_l;
            let alpha_l = lpl * t1_l + lql * t2_l;
            let beta_l = -lpl * t2_l + lql * t1_l;

            let alpha_sum = alpha_h + alpha_l;
            let beta_diff = beta_h - beta_l;
            let vhl_alpha = vhl * alpha_sum;

            let mut blk = [[0.0_f64; 4]; 4];
            blk[DOF_VM][DOF_VM] = alpha_sum;
            blk[DOF_VM][DOF_VA] = -vl * beta_diff;
            blk[DOF_VA][DOF_VM] = vh * beta_diff;
            blk[DOF_VA][DOF_VA] = vhl_alpha;

            blk[DOF_LP][DOF_VM] = dp_h_vl;
            blk[DOF_LP][DOF_VA] = dp_h_al;
            blk[DOF_LQ][DOF_VM] = dq_h_vl;
            blk[DOF_LQ][DOF_VA] = dq_h_al;

            blk[DOF_VM][DOF_LP] = dp_l_vh;
            blk[DOF_VA][DOF_LP] = dp_l_ah;
            blk[DOF_VM][DOF_LQ] = dq_l_vh;
            blk[DOF_VA][DOF_LQ] = dq_l_ah;

            let aux = [
                lpl * dp_l_vh + lql * dq_l_vh,
                lpl * dp_l_ah + lql * dq_l_ah,
                lph * dp_h_vl + lqh * dq_h_vl,
                lph * dp_h_al + lqh * dq_h_al,
                vl * beta_diff,
                -vhl_alpha,
                -vh * beta_diff,
                -vhl_alpha,
            ];
            (blk, aux)
        });

        for (ue, aux) in self.y_edges.iter().zip(y_edge_aux.iter()) {
            grad_vm[ue.hi] += aux[0];
            grad_va[ue.hi] += aux[1];
            grad_vm[ue.lo] += aux[2];
            grad_va[ue.lo] += aux[3];
            kkt.add_diag(ue.hi, DOF_VA, DOF_VM, aux[4]);
            kkt.add_diag(ue.hi, DOF_VA, DOF_VA, aux[5]);
            kkt.add_diag(ue.lo, DOF_VA, DOF_VM, aux[6]);
            kkt.add_diag(ue.lo, DOF_VA, DOF_VA, aux[7]);
        }

        // 3. Branch thermal inequalities (with optional soft thermal slack condensation).
        let n_th = self.thermal.len();
        let has_th_sl = self.has_thermal_slacks();
        if has_th_sl {
            let c_th_s = self.thermal_slack_penalty * self.obj_scale;
            for (l, tb) in self.thermal.iter().enumerate() {
                let sf = th_sig_f[l];
                let st = th_sig_t[l];
                obj_scaled += c_th_s * (sf + st);

                let nu_f = nu[l];
                let g_sf = -2.0 * tb.s_scale * (tb.s_max_pu + sf);
                grad_thf[l] = c_th_s + nu_f * g_sf;
                let hf_val = (sigma_thf[l] + delta_w - 2.0 * tb.s_scale * nu_f)
                    .max(sigma_thf[l] * 0.5 + delta_w)
                    .max(1e-10);
                h_thf[l] = hf_val;
                w_thf[l] = nu_f / (slack[l].max(1e-16) + nu_f * g_sf * g_sf / hf_val);

                let nu_t = nu[n_th + l];
                let g_st = -2.0 * tb.s_scale * (tb.s_max_pu + st);
                grad_tht[l] = c_th_s + nu_t * g_st;
                let ht_val = (sigma_tht[l] + delta_w - 2.0 * tb.s_scale * nu_t)
                    .max(sigma_tht[l] * 0.5 + delta_w)
                    .max(1e-10);
                h_tht[l] = ht_val;
                w_tht[l] = nu_t / (slack[n_th + l].max(1e-16) + nu_t * g_st * g_st / ht_val);
            }
        } else {
            for l in 0..n_th {
                w_thf[l] = nu[l] / slack[l].max(1e-16);
                w_tht[l] = nu[n_th + l] / slack[n_th + l].max(1e-16);
            }
        }

        const P_SWAP: [usize; 4] = [2, 3, 0, 1];
        if n_th >= 2048 {
            self.thermal
                .par_chunks(512)
                .zip(th_grad_from.par_chunks_mut(512))
                .zip(th_grad_to.par_chunks_mut(512))
                .zip(th_h_buf.par_chunks_mut(512))
                .enumerate()
                .for_each(|(ci, (((tb_c, gf_c), gt_c), h_c))| {
                    let base = ci * 512;
                    for k in 0..tb_c.len() {
                        let l = base + k;
                        let tb = &tb_c[k];
                        let ba = &tb.adm;
                        let vf = vm[ba.from];
                        let vt = vm[ba.to];
                        let (sin_ft, cos_ft) = (va[ba.from] - va[ba.to]).sin_cos();

                        let (gf, hf) = eval_thermal_side_4x4(
                            vf, vt, sin_ft, cos_ft, ba.g_ff, ba.b_ff, ba.g_ft, ba.b_ft, tb.s_scale,
                            nu[l], w_thf[l],
                        );
                        gf_c[k] = gf;

                        let (gt_sw, ht_sw) = eval_thermal_side_4x4(
                            vt,
                            vf,
                            -sin_ft,
                            cos_ft,
                            ba.g_tt,
                            ba.b_tt,
                            ba.g_tf,
                            ba.b_tf,
                            tb.s_scale,
                            nu[n_th + l],
                            w_tht[l],
                        );
                        gt_c[k] = [gt_sw[2], gt_sw[3], gt_sw[0], gt_sw[1]];

                        let mut h_tot = hf;
                        for r in 0..4 {
                            for c in 0..4 {
                                h_tot[r][c] += ht_sw[P_SWAP[r]][P_SWAP[c]];
                            }
                        }
                        h_c[k] = h_tot;
                    }
                });
        } else {
            for (l, tb) in self.thermal.iter().enumerate() {
                let ba = &tb.adm;
                let vf = vm[ba.from];
                let vt = vm[ba.to];
                let (sin_ft, cos_ft) = (va[ba.from] - va[ba.to]).sin_cos();

                let (gf, hf) = eval_thermal_side_4x4(
                    vf, vt, sin_ft, cos_ft, ba.g_ff, ba.b_ff, ba.g_ft, ba.b_ft, tb.s_scale, nu[l],
                    w_thf[l],
                );
                th_grad_from[l] = gf;

                let (gt_sw, ht_sw) = eval_thermal_side_4x4(
                    vt,
                    vf,
                    -sin_ft,
                    cos_ft,
                    ba.g_tt,
                    ba.b_tt,
                    ba.g_tf,
                    ba.b_tf,
                    tb.s_scale,
                    nu[n_th + l],
                    w_tht[l],
                );
                th_grad_to[l] = [gt_sw[2], gt_sw[3], gt_sw[0], gt_sw[1]];

                let mut h_tot = hf;
                for r in 0..4 {
                    for c in 0..4 {
                        h_tot[r][c] += ht_sw[P_SWAP[r]][P_SWAP[c]];
                    }
                }
                th_h_buf[l] = h_tot;
            }
        }

        for (l, tb) in self.thermal.iter().enumerate() {
            let f = tb.adm.from;
            let t = tb.adm.to;
            let nu_f = nu[l];
            let nu_t = nu[n_th + l];
            let gf = &th_grad_from[l];
            let gt = &th_grad_to[l];
            grad_vm[f] += nu_f * gf[0] + nu_t * gt[0];
            grad_va[f] += nu_f * gf[1] + nu_t * gt[1];
            grad_vm[t] += nu_f * gf[2] + nu_t * gt[2];
            grad_va[t] += nu_f * gf[3] + nu_t * gt[3];

            let h_tot = &th_h_buf[l];
            if let Some(eid) = tb.edge_id {
                kkt.add_diag(f, DOF_VM, DOF_VM, h_tot[0][0]);
                kkt.add_diag(f, DOF_VA, DOF_VM, h_tot[1][0]);
                kkt.add_diag(f, DOF_VA, DOF_VA, h_tot[1][1]);
                kkt.add_diag(t, DOF_VM, DOF_VM, h_tot[2][2]);
                kkt.add_diag(t, DOF_VA, DOF_VM, h_tot[3][2]);
                kkt.add_diag(t, DOF_VA, DOF_VA, h_tot[3][3]);
                kkt.add_edge(eid, tb.from_is_hi, DOF_VM, DOF_VM, h_tot[0][2]);
                kkt.add_edge(eid, tb.from_is_hi, DOF_VM, DOF_VA, h_tot[0][3]);
                kkt.add_edge(eid, tb.from_is_hi, DOF_VA, DOF_VM, h_tot[1][2]);
                kkt.add_edge(eid, tb.from_is_hi, DOF_VA, DOF_VA, h_tot[1][3]);
            } else {
                for (r, h_row) in h_tot.iter().enumerate() {
                    for (c, &val) in h_row.iter().enumerate().take(r + 1) {
                        let dr = r & 1;
                        let dc = c & 1;
                        kkt.add_diag_sym(f, dr, dc, val);
                    }
                }
            }
        }

        // 4. Branch angle-difference inequalities (with optional soft angle slacks).
        let has_ang_sl = self.ext.has_ang_slacks(self.angle.len());
        let c_ang_s = self.ext.ang_slack_penalty * self.obj_scale;
        for (a_idx, ab) in self.angle.iter().enumerate() {
            let (hi_row, lo_row) = self.angle_rows[a_idx];
            let mut w_ang = 0.0_f64;
            if has_ang_sl {
                obj_scaled +=
                    c_ang_s * (ext_state.ang_sl_hi.x[a_idx] + ext_state.ang_sl_lo.x[a_idx]);
                let d_hi = (ext_state.ang_sl_hi.sigma[a_idx] + delta_w).max(1e-12);
                let d_lo = (ext_state.ang_sl_lo.sigma[a_idx] + delta_w).max(1e-12);
                ext_work.d_ang_hi[a_idx] = d_hi;
                ext_work.d_ang_lo[a_idx] = d_lo;
                if let Some(r) = hi_row {
                    grad_va[ab.from] += nu[r];
                    grad_va[ab.to] -= nu[r];
                    ext_state.ang_sl_hi.grad[a_idx] = c_ang_s - nu[r];
                    let w = nu[r] / (slack[r].max(1e-16) + nu[r] / d_hi);
                    ext_work.w_ang_hi[a_idx] = w;
                    w_ang += w;
                } else {
                    ext_state.ang_sl_hi.grad[a_idx] = c_ang_s;
                    ext_work.w_ang_hi[a_idx] = 0.0;
                }
                if let Some(r) = lo_row {
                    grad_va[ab.from] -= nu[r];
                    grad_va[ab.to] += nu[r];
                    ext_state.ang_sl_lo.grad[a_idx] = c_ang_s - nu[r];
                    let w = nu[r] / (slack[r].max(1e-16) + nu[r] / d_lo);
                    ext_work.w_ang_lo[a_idx] = w;
                    w_ang += w;
                } else {
                    ext_state.ang_sl_lo.grad[a_idx] = c_ang_s;
                    ext_work.w_ang_lo[a_idx] = 0.0;
                }
            } else {
                if let Some(r) = hi_row {
                    grad_va[ab.from] += nu[r];
                    grad_va[ab.to] -= nu[r];
                    w_ang += nu[r] / slack[r].max(1e-16);
                }
                if let Some(r) = lo_row {
                    grad_va[ab.from] -= nu[r];
                    grad_va[ab.to] += nu[r];
                    w_ang += nu[r] / slack[r].max(1e-16);
                }
            }
            if w_ang > 0.0 {
                kkt.add_diag(ab.from, DOF_VA, DOF_VA, w_ang);
                kkt.add_diag(ab.to, DOF_VA, DOF_VA, w_ang);
                if let Some(eid) = ab.edge_id {
                    kkt.add_edge(eid, ab.from_is_hi, DOF_VA, DOF_VA, -w_ang);
                }
            }
        }

        // 4b. Extended local controls: SVC, branch controls (tap/phase/TCSC), HVDC P2P, VM slacks.
        for (si, sv) in self.ext.svc.iter().enumerate() {
            let i = sv.bus;
            let vi = vm[i];
            let lqi = lam_q[i];
            let b = ext_state.svc.x[si];
            let j_b = -(vi * vi);
            let dq_dv_extra = -2.0 * b * vi;
            let h_vv_extra = -2.0 * lqi * b;
            let h_vb = -2.0 * lqi * vi;

            grad_vm[i] += lqi * dq_dv_extra;
            ext_state.svc.grad[si] = lqi * j_b;
            kkt.add_diag(i, DOF_LQ, DOF_VM, dq_dv_extra);
            kkt.add_diag(i, DOF_VM, DOF_VM, h_vv_extra);

            if sv.b_fixed {
                ext_work.d_svc[si] = 0.0;
            } else {
                let ds = (ext_state.svc.sigma[si] + delta_w).max(1e-12);
                ext_work.d_svc[si] = ds;
                let inv_ds = 1.0 / ds;
                kkt.add_diag(i, DOF_VM, DOF_VM, -h_vb * h_vb * inv_ds);
                kkt.add_diag(i, DOF_LQ, DOF_VM, -j_b * h_vb * inv_ds);
                kkt.add_diag(i, DOF_LQ, DOF_LQ, -j_b * j_b * inv_ds);
            }
        }

        for (k, bc) in self.ext.bctrl.iter().enumerate() {
            let gu = bc.assemble_into_kkt_and_border(
                bl.bctrl_offset + k,
                ext_state.bctrl.x[k],
                ext_state.bctrl.sigma[k],
                vm,
                va,
                lam_p,
                lam_q,
                kkt,
                &mut ext_work.border,
                grad_vm,
                grad_va,
            );
            ext_state.bctrl.grad[k] = gu;
        }

        for (k, l) in self.ext.hvdc_p2p.iter().enumerate() {
            let p = ext_state.hvdc_p2p.x[k];
            let j_f = 1.0 + l.loss_c_pu * p;
            let j_t = -1.0 + l.loss_c_pu * p;
            let lpf = lam_p[l.from];
            let lpt = lam_p[l.to];
            ext_state.hvdc_p2p.grad[k] = lpf * j_f + lpt * j_t;
            ext_work.j_p2p[k] = (j_f, j_t);
            if l.p_fixed {
                ext_work.d_p2p[k] = 0.0;
            } else {
                let h_pp = l.loss_c_pu * (lpf + lpt);
                let dp = (h_pp + ext_state.hvdc_p2p.sigma[k] + delta_w)
                    .max(0.5 * ext_state.hvdc_p2p.sigma[k] + delta_w)
                    .max(1e-8);
                ext_work.d_p2p[k] = dp;
                let inv_dp = 1.0 / dp;
                kkt.add_diag(l.from, DOF_LP, DOF_LP, -j_f * j_f * inv_dp);
                kkt.add_diag(l.to, DOF_LP, DOF_LP, -j_t * j_t * inv_dp);
                if let Some(eid) = l.edge_id {
                    kkt.add_edge(eid, l.from_is_hi, DOF_LP, DOF_LP, -j_f * j_t * inv_dp);
                } else {
                    kkt.add_diag(l.from, DOF_LP, DOF_LP, -2.0 * j_f * j_t * inv_dp);
                }
            }
        }

        if self.ext.has_vm_slacks() {
            let c_vm_s = self.ext.vm_slack_penalty * self.obj_scale;
            for (i, g_vm) in grad_vm.iter_mut().enumerate().take(self.n_bus) {
                obj_scaled += c_vm_s * (ext_state.vm_sl_hi.x[i] + ext_state.vm_sl_lo.x[i]);
                let nu_hi = ext_state.vm_ineq_hi.nu[i];
                let nu_lo = ext_state.vm_ineq_lo.nu[i];
                *g_vm += nu_hi - nu_lo;
                ext_state.vm_sl_hi.grad[i] = c_vm_s - nu_hi;
                ext_state.vm_sl_lo.grad[i] = c_vm_s - nu_lo;
                let d_hi = (ext_state.vm_sl_hi.sigma[i] + delta_w).max(1e-12);
                let d_lo = (ext_state.vm_sl_lo.sigma[i] + delta_w).max(1e-12);
                ext_work.d_vm_hi[i] = d_hi;
                ext_work.d_vm_lo[i] = d_lo;
                let w_hi = nu_hi / (ext_state.vm_ineq_hi.s[i].max(1e-16) + nu_hi / d_hi);
                let w_lo = nu_lo / (ext_state.vm_ineq_lo.s[i].max(1e-16) + nu_lo / d_lo);
                ext_work.w_vm_hi[i] = w_hi;
                ext_work.w_vm_lo[i] = w_lo;
                kkt.add_diag(i, DOF_VM, DOF_VM, w_hi + w_lo);
            }
        }

        // 4c. Bordered constraints: flowgates/interfaces, Benders cuts, Q-reserve zones, explicit HVDC.
        for (j, fg) in self.ext.flowgates.iter().enumerate() {
            let nu_hi = ext_state.fg_hi.nu[j];
            let nu_lo = ext_state.fg_lo.nu[j];
            let mu_net = nu_hi - nu_lo;
            let w_hi = nu_hi / ext_state.fg_hi.s[j].max(1e-16);
            let w_lo = nu_lo / ext_state.fg_lo.s[j].max(1e-16);
            ext_work.fg_w_hi[j] = w_hi;
            ext_work.fg_w_lo[j] = w_lo;
            let col = bl.fg_offset + j;
            fg.assemble_into_kkt_and_border(
                mu_net,
                col,
                vm,
                va,
                kkt,
                &mut ext_work.border,
                grad_vm,
                grad_va,
            );
            let w_tot = (w_hi + w_lo).max(1e-30);
            ext_work.border.add_b_sym(col, col, -1.0 / w_tot);
        }

        for c_idx in 0..self.ext.benders_cuts.len() {
            let col = bl.cut_offset + c_idx;
            let s_over_nu = ext_state.cuts.s[c_idx] / ext_state.cuts.nu[c_idx].max(1e-30);
            ext_work.border.add_b_sym(col, col, -s_over_nu);
        }

        if self.ext.q_res.active {
            for (zi, z) in self.ext.q_res.zones.iter().enumerate() {
                let cs = z.sf_cost * self.obj_scale;
                obj_scaled += cs * ext_state.zone_qsf.x[zi];
                let nu_z = ext_state.zone_ineq.nu[zi];
                ext_state.zone_qsf.grad[zi] = cs - nu_z;
                let d_sf = (ext_state.zone_qsf.sigma[zi] + delta_w).max(1e-12);
                ext_work.d_qsf[zi] = d_sf;
                let col = bl.qzone_offset + zi;
                let s_over_nu = ext_state.zone_ineq.s[zi] / nu_z.max(1e-30);
                ext_work
                    .border
                    .add_b_sym(col, col, -(s_over_nu + 1.0 / d_sf));
            }
        }

        if let Some(ref h) = self.ext.hvdc_dc {
            h.assemble_into_kkt_and_border(
                &bl,
                vm,
                lam_p,
                lam_q,
                &mut ext_state.hvdc_vdc,
                &mut ext_state.hvdc_pconv,
                &mut ext_state.hvdc_qconv,
                &mut ext_state.hvdc_iconv,
                &ext_state.hvdc_lam_kcl,
                &ext_state.hvdc_lam_ieq,
                &ext_state.hvdc_lam_dcctrl,
                &ext_state.hvdc_lam_acctrl,
                kkt,
                &mut ext_work.border,
                grad_vm,
            );
        }

        // 5. Lock fixed DOFs (slack bus angles and fixed-Vm regulated buses).
        for b in 0..self.n_bus {
            if self.is_slack[b] {
                kkt.lock_dof(b, DOF_VA);
                grad_va[b] = 0.0;
            }
            if self.vm_fixed[b] {
                kkt.lock_dof(b, DOF_VM);
                grad_vm[b] = 0.0;
            }
        }

        obj_scaled
    }
}

/// Invert a symmetric positive-definite `2×2` device block `[[m00, m01], [m01, m11]]`
/// while respecting fixed variables (`p_fixed`, `q_fixed`). Returns `[inv00, inv01, inv11]`.
#[inline]
fn invert_2x2_device(m00: f64, m01: f64, m11: f64, p_fixed: bool, q_fixed: bool) -> [f64; 3] {
    match (p_fixed, q_fixed) {
        (true, true) => [0.0, 0.0, 0.0],
        (true, false) => [0.0, 0.0, 1.0 / m11],
        (false, true) => [1.0 / m00, 0.0, 0.0],
        (false, false) => {
            if m01 == 0.0 {
                [1.0 / m00, 0.0, 1.0 / m11]
            } else {
                let det = (m00 * m11 - m01 * m01).max(1e-24 * m00 * m11);
                let inv_det = 1.0 / det;
                [m11 * inv_det, -m01 * inv_det, m00 * inv_det]
            }
        }
    }
}

/// Evaluate gradient `g` (`[d/dv0, d/dθ0, d/dv1, d/dθ1]`) and combined
/// exact Hessian + condensed barrier matrix `nu * ∇²c + w * g g^T` for one side
/// of a normalized thermal limit `c = s_scale * (P² + Q²) - 1 <= 0`.
#[inline]
#[allow(clippy::too_many_arguments)]
fn eval_thermal_side_4x4(
    v0: f64,
    v1: f64,
    sin_t: f64,
    cos_t: f64,
    g00: f64,
    b00: f64,
    g01: f64,
    b01: f64,
    s_scale: f64,
    nu: f64,
    w_barrier: f64,
) -> ([f64; 4], [[f64; 4]; 4]) {
    let t1 = g01 * cos_t + b01 * sin_t;
    let t2 = g01 * sin_t - b01 * cos_t;
    let v0v1 = v0 * v1;

    let p = v0 * v0 * g00 + v0v1 * t1;
    let q = -v0 * v0 * b00 + v0v1 * t2;

    let gp = [2.0 * v0 * g00 + v1 * t1, -v0v1 * t2, v0 * t1, v0v1 * t2];
    let gq = [-2.0 * v0 * b00 + v1 * t2, v0v1 * t1, v0 * t2, -v0v1 * t1];

    let two_s = 2.0 * s_scale;
    let g = [
        two_s * (p * gp[0] + q * gq[0]),
        two_s * (p * gp[1] + q * gq[1]),
        two_s * (p * gp[2] + q * gq[2]),
        two_s * (p * gp[3] + q * gq[3]),
    ];

    let c_h = two_s * nu;
    let mut h = [[0.0_f64; 4]; 4];
    for r in 0..4 {
        for c in 0..=r {
            let val = c_h * (gp[r] * gp[c] + gq[r] * gq[c]) + w_barrier * (g[r] * g[c]);
            h[r][c] = val;
            h[c][r] = val;
        }
    }

    let alpha = c_h * (p * t1 + q * t2);
    let beta = c_h * (-p * t2 + q * t1);
    let d00 = c_h * (2.0 * p * g00 - 2.0 * q * b00);
    let v0v1_alpha = v0v1 * alpha;

    h[0][0] += d00;

    h[1][0] += v1 * beta;
    h[0][1] += v1 * beta;

    h[2][0] += alpha;
    h[0][2] += alpha;

    h[3][0] -= v1 * beta;
    h[0][3] -= v1 * beta;

    h[1][1] -= v0v1_alpha;

    h[2][1] += v0 * beta;
    h[1][2] += v0 * beta;

    h[3][1] += v0v1_alpha;
    h[1][3] += v0v1_alpha;

    h[3][2] -= v0 * beta;
    h[2][3] -= v0 * beta;

    h[3][3] -= v0v1_alpha;

    (g, h)
}
