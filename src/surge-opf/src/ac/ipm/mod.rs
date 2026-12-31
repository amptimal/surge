// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Native condensed `4N × 4N` AC-OPF Interior-Point Solver (`Surge-IPM`).
//!
//! Solves polar AC-OPF (including bus-local and branch-local market / GO C3
//! extensions) directly in pure Rust by analytically eliminating generator,
//! storage, dispatchable-load, switched-shunt, and soft-slack variables into
//! a `4N × 4N` bus-blocked symmetric indefinite KKT matrix matching the
//! `N`-bus `Y_bus` graph, factored via elimination-tree-parallel supernodal
//! Bunch-Kaufman `LBL^T` with Mehrotra predictor-corrector steps.

mod bids;
mod coupled;
mod polish;
pub(super) use coupled::{solve_refinement, solve_seed};
mod ext;
mod kkt;
mod model;
mod ordering;
mod parallel_lblt;
mod solver;

use std::any::Any;
use std::time::Instant;

use surge_network::Network;
use surge_network::market::{CostCurve, LoadCostModel};
use surge_network::network::{StorageDispatchMode, StorageParams};
use surge_solution::{
    AcOpfTimings, NlpTrace, ObjectiveBucket, ObjectiveQuantityUnit, ObjectiveSubjectKind,
    ObjectiveTerm, ObjectiveTermKind, OpfBranchResults, OpfDeviceDispatch, OpfGeneratorResults,
    OpfPricing, OpfSolution, OpfType, PfSolution, SolveStatus, dispatchable_load_resource_id,
    generator_resource_id,
};

use self::model::AcIpmModel;
use self::solver::solve_condensed_ipm;
use crate::ac::types::{AcOpfError, AcOpfOptions, AcOpfRunContext, DiscreteMode};
use crate::backends::{NlpSolver, SolverConcurrency};
use crate::nlp::{NlpOptions, NlpProblem, NlpSolution};

/// Native AC interior-point backend (`--solver native` / `--solver ipm`).
///
/// Standard single-period OPF uses the condensed 4N bus formulation.
/// Time-coupled horizons and their bid-epigraph starts use the sparse
/// augmented system to retain interperiod and market constraints.
#[derive(Debug)]
pub struct SurgeIpmNlpSolver;

impl SurgeIpmNlpSolver {
    pub fn new() -> Self {
        Self
    }
}

impl Default for SurgeIpmNlpSolver {
    fn default() -> Self {
        Self::new()
    }
}

impl NlpSolver for SurgeIpmNlpSolver {
    fn solve(&self, problem: &dyn NlpProblem, options: &NlpOptions) -> Result<NlpSolution, String> {
        coupled::solve(problem, options)
    }

    fn name(&self) -> &'static str {
        "Surge-IPM"
    }

    fn version(&self) -> &'static str {
        env!("CARGO_PKG_VERSION")
    }

    fn concurrency(&self) -> SolverConcurrency {
        SolverConcurrency::ParallelSafe
    }

    fn as_any(&self) -> Option<&dyn Any> {
        Some(self)
    }
}

/// Return reasons why `Surge-IPM` cannot handle this AC-OPF request (empty = supported).
///
/// `Surge-IPM` now has full feature parity with `AcOpfProblem` across all
/// single-period AC-OPF capabilities (taps, phase shifters, TCSC, SVC, switched
/// shunts, flowgates/interfaces, Benders cuts, voltage/angle/bus/thermal slacks,
/// dispatchable loads, storage, P-Q curves, reactive reserves, and P2P + explicit
/// DC-grid HVDC).
pub(crate) fn native_ipm_unsupported_reasons(
    _network: &Network,
    _options: &AcOpfOptions,
    _context: &AcOpfRunContext,
) -> Vec<&'static str> {
    Vec::new()
}

fn branch_subject_id(branch: &surge_network::network::Branch) -> String {
    format!(
        "branch:{}:{}:{}",
        branch.from_bus, branch.to_bus, branch.circuit
    )
}

fn reserve_requirement_subject_id(product_id: &str, zone_id: usize) -> String {
    format!("reserve:zone:{zone_id}:{product_id}")
}

fn resolved_no_load_cost(cost: &CostCurve) -> f64 {
    match cost {
        CostCurve::Polynomial { coeffs, .. } => coeffs.last().copied().unwrap_or(0.0),
        CostCurve::PiecewiseLinear { points, .. } => {
            points.first().map(|(_, total)| *total).unwrap_or(0.0)
        }
    }
}

fn push_term(terms: &mut Vec<ObjectiveTerm>, term: ObjectiveTerm) {
    if term.dollars.abs() > 1e-9 || term.quantity.unwrap_or(0.0).abs() > 1e-9 {
        terms.push(term);
    }
}

/// Solve polar AC-OPF (including bus/branch-local market extensions) using the native
/// condensed `4N × 4N` interior-point solver and assemble a complete [`OpfSolution`].
pub(crate) fn solve_ac_opf_native_ipm(
    network: &Network,
    options: &AcOpfOptions,
    context: &AcOpfRunContext,
    dc_opf_angles: Option<&[f64]>,
    network_prep_secs: f64,
    solve_setup_secs: f64,
) -> Result<OpfSolution, AcOpfError> {
    let t_total = Instant::now();

    let t_build = Instant::now();
    let (model, mut kkt) = AcIpmModel::build(network, options, context)?;
    let nlp_build_secs = t_build.elapsed().as_secs_f64();

    let t_solve = Instant::now();
    let raw = solve_condensed_ipm(
        &model,
        &mut kkt,
        options,
        context.runtime.warm_start.as_ref(),
        dc_opf_angles,
    )?;
    let nlp_solve_secs = t_solve.elapsed().as_secs_f64();

    if !raw.converged {
        return Err(AcOpfError::SolverError(format!(
            "Surge-IPM did not converge in {} iterations (inf_pr={:.3e}, inf_du={:.3e}, compl={:.3e})",
            raw.iterations, raw.final_primal_inf, raw.final_dual_inf, raw.final_compl_inf
        )));
    }

    let t_extract = Instant::now();
    let base = model.base_mva;
    let dt = model.dt_hours;
    let dual_price_scale = base * dt;
    let n_bus = model.n_bus;
    let n_br = network.n_branches();

    // Generator dispatch & shadow prices
    let gen_p_mw: Vec<f64> = raw.pg.iter().map(|&p| p * base).collect();
    let gen_q_mvar: Vec<f64> = raw.qg.iter().map(|&q| q * base).collect();
    let gen_bus_numbers: Vec<u32> = model
        .gens
        .iter()
        .map(|gd| network.generators[gd.global_idx].bus)
        .collect();
    let gen_ids: Vec<String> = model
        .gens
        .iter()
        .map(|gd| network.generators[gd.global_idx].id.clone())
        .collect();
    let gen_machine_ids: Vec<String> = model
        .gens
        .iter()
        .map(|gd| {
            network.generators[gd.global_idx]
                .machine_id
                .clone()
                .unwrap_or_else(|| "1".to_string())
        })
        .collect();
    let shadow_price_pg_min: Vec<f64> = raw.zl_pg.iter().map(|&z| z / dual_price_scale).collect();
    let shadow_price_pg_max: Vec<f64> = raw.zu_pg.iter().map(|&z| z / dual_price_scale).collect();
    let shadow_price_qg_min: Vec<f64> = raw.zl_qg.iter().map(|&z| z / dual_price_scale).collect();
    let shadow_price_qg_max: Vec<f64> = raw.zu_qg.iter().map(|&z| z / dual_price_scale).collect();
    let shadow_price_vm_min: Vec<f64> = raw.zl_vm.iter().map(|&z| z / dual_price_scale).collect();
    let shadow_price_vm_max: Vec<f64> = raw.zu_vm.iter().map(|&z| z / dual_price_scale).collect();

    // LMPs ($/MWh) with exact target-tracking contamination correction (matching ac/solve.rs)
    let mut lmp: Vec<f64> = raw.lam_p.iter().map(|&l| l / dual_price_scale).collect();
    if let Some(tracking) = context.runtime.objective_target_tracking.as_ref() {
        let mut corrected = vec![false; n_bus];
        for (j, gd) in model.gens.iter().enumerate() {
            let bus_idx = gd.bus;
            if corrected[bus_idx] {
                continue;
            }
            let Some(&target_mw) = tracking.generator_p_targets_mw.get(&gd.global_idx) else {
                continue;
            };
            let pair = tracking.generator_coefficients_for(gd.global_idx);
            if pair.is_zero() {
                continue;
            }
            let delta_mw = gen_p_mw[j] - target_mw;
            let alpha = if delta_mw > 0.0 {
                pair.upward_per_mw2
            } else if delta_mw < 0.0 {
                pair.downward_per_mw2
            } else {
                0.0
            };
            if alpha > 0.0 {
                lmp[bus_idx] -= 2.0 * alpha * delta_mw;
                corrected[bus_idx] = true;
            }
        }
        for (k, dld) in model.dloads.iter().enumerate() {
            let bus_idx = dld.bus;
            if corrected[bus_idx] {
                continue;
            }
            let Some(&target_mw) = tracking.dispatchable_load_p_targets_mw.get(&dld.dl_idx) else {
                continue;
            };
            let pair = tracking.dispatchable_load_coefficients_for(dld.dl_idx);
            if pair.is_zero() {
                continue;
            }
            let delta_mw = raw.dl_p[k] * base - target_mw;
            let alpha = if delta_mw > 0.0 {
                pair.upward_per_mw2
            } else if delta_mw < 0.0 {
                pair.downward_per_mw2
            } else {
                0.0
            };
            if alpha > 0.0 {
                lmp[bus_idx] += 2.0 * alpha * delta_mw;
                corrected[bus_idx] = true;
            }
        }
    }
    let lmp_reactive: Vec<f64> = raw.lam_q.iter().map(|&l| l / dual_price_scale).collect();
    let ref_lmp = lmp.get(model.slack_idx).copied().unwrap_or(0.0);
    let lmp_energy = vec![ref_lmp; n_bus];
    let lmp_loss: Vec<f64> = match crate::ac::loss_factors::compute_ac_marginal_loss_factors(
        network,
        &raw.va,
        &raw.vm,
        model.slack_idx,
    ) {
        Ok(mlf) => mlf.iter().map(|&mf| ref_lmp * mf).collect(),
        Err(_) => vec![0.0; n_bus],
    };
    let lmp_congestion: Vec<f64> = lmp
        .iter()
        .zip(lmp_loss.iter())
        .map(|(&l, &loss)| l - ref_lmp - loss)
        .collect();

    // Branch flows, loading, shadow prices, thermal & angle duals/slacks
    let bus_map = network.bus_index_map();
    let mut branch_flow_from_mw = vec![0.0; n_br];
    let mut branch_flow_from_mvar = vec![0.0; n_br];
    let mut branch_flow_to_mw = vec![0.0; n_br];
    let mut branch_flow_to_mvar = vec![0.0; n_br];
    let mut branch_loading_pct = vec![f64::NAN; n_br];
    let mut branch_shadow_prices = vec![0.0; n_br];

    for (i, br) in network.branches.iter().enumerate() {
        if !br.in_service {
            continue;
        }
        let f = bus_map[&br.from_bus];
        let t = bus_map[&br.to_bus];
        let flows = br.power_flows_pu(raw.vm[f], raw.vm[t], raw.va[f] - raw.va[t], 1e-40);
        let pf_mw = flows.p_from_pu * base;
        let qf_mvar = flows.q_from_pu * base;
        let pt_mw = flows.p_to_pu * base;
        let qt_mvar = flows.q_to_pu * base;
        branch_flow_from_mw[i] = pf_mw;
        branch_flow_from_mvar[i] = qf_mvar;
        branch_flow_to_mw[i] = pt_mw;
        branch_flow_to_mvar[i] = qt_mvar;
        if br.rating_a_mva > 0.0 {
            let s_from = pf_mw.hypot(qf_mvar);
            let s_to = pt_mw.hypot(qt_mvar);
            branch_loading_pct[i] = s_from.max(s_to) / br.rating_a_mva * 100.0;
        }
    }

    let n_th = model.thermal.len();
    for (l, tb) in model.thermal.iter().enumerate() {
        let br = &network.branches[tb.branch_idx];
        if br.rating_a_mva > 0.0 {
            let nu_tot = raw.nu[l] + raw.nu[n_th + l];
            branch_shadow_prices[tb.branch_idx] = 2.0 * nu_tot / (br.rating_a_mva * dt);
        }
    }

    let (thermal_limit_slack_from_mva, thermal_limit_slack_to_mva) = if model.has_thermal_slacks() {
        let mut from = vec![0.0; n_br];
        let mut to = vec![0.0; n_br];
        for (l, tb) in model.thermal.iter().enumerate() {
            from[tb.branch_idx] = raw.th_sig_f[l] * base;
            to[tb.branch_idx] = raw.th_sig_t[l] * base;
        }
        (from, to)
    } else {
        (vec![], vec![])
    };

    // Angle constraint duals
    let (shadow_price_angmin, shadow_price_angmax) = if !model.angle.is_empty() {
        let mut angmin = vec![0.0; n_br];
        let mut angmax = vec![0.0; n_br];
        for (ai, ab) in model.angle.iter().enumerate() {
            let (hi_row, lo_row) = model.angle_rows[ai];
            let lam = (hi_row.map_or(0.0, |r| raw.nu[r]) - lo_row.map_or(0.0, |r| raw.nu[r]))
                / dual_price_scale;
            if lam > 0.0 {
                angmin[ab.branch_idx] = lam;
            } else {
                angmax[ab.branch_idx] = -lam;
            }
        }
        (angmin, angmax)
    } else {
        (vec![], vec![])
    };

    // Flowgate & interface shadow prices
    let has_fg = model.ext.flowgates.iter().any(|f| !f.is_interface);
    let has_iface = model.ext.flowgates.iter().any(|f| f.is_interface);
    let mut flowgate_shadow_prices = if has_fg {
        vec![0.0; model.ext.n_total_flowgates]
    } else {
        vec![]
    };
    let mut interface_shadow_prices = if has_iface {
        vec![0.0; model.ext.n_total_interfaces]
    } else {
        vec![]
    };
    for (j, fg) in model.ext.flowgates.iter().enumerate() {
        let price = raw.fg_duals[j] / dual_price_scale;
        if fg.is_interface {
            interface_shadow_prices[fg.orig_idx] = price;
        } else {
            flowgate_shadow_prices[fg.orig_idx] = price;
        }
    }

    // Switched shunts, taps, phases, SVC, TCSC, HVDC P2P, storage, dispatchable loads, Q-reserves
    let switched_shunt_dispatch: Vec<(usize, f64, f64)> = if options.optimize_switched_shunts {
        model
            .shunts
            .iter()
            .enumerate()
            .map(|(i, sh)| {
                let b_cont = raw.b_sw[i];
                let b_rounded = network.controls.switched_shunts_opf[i].round_to_steps(b_cont);
                (sh.bus, b_cont, b_rounded)
            })
            .collect()
    } else {
        vec![]
    };
    let tap_dispatch =
        crate::discrete::extract_tap_dispatch(network, &raw.taps, &model.ext.tap_ctrl_branches, 0);
    let phase_dispatch = crate::discrete::extract_phase_dispatch(
        network,
        &raw.phases,
        &model.ext.ps_ctrl_branches,
        0,
    );
    let svc_dispatch: Vec<(usize, f64, f64, f64)> = raw
        .b_svc
        .iter()
        .enumerate()
        .map(|(i, &b_val)| (i, b_val, 0.0, 0.0))
        .collect();
    let tcsc_dispatch: Vec<(usize, f64, f64, f64)> = raw
        .x_tcsc
        .iter()
        .enumerate()
        .map(|(i, &xc_val)| (i, xc_val, 0.0, 0.0))
        .collect();
    let hvdc_p2p_dispatch_mw: Vec<f64> = raw.hvdc_p2p.iter().map(|&p| p * base).collect();
    let storage_net_mw: Vec<f64> = (0..model.storage.len())
        .map(|s| (raw.sto_dis[s] - raw.sto_ch[s]) * base)
        .collect();
    let dispatchable_load_served_mw: Vec<f64> = raw.dl_p.iter().map(|&p| p * base).collect();
    let dispatchable_load_served_q_mvar: Vec<f64> = raw.dl_q.iter().map(|&q| q * base).collect();
    let producer_q_reserve_up_mvar: Vec<f64> = raw.prod_qru.iter().map(|&v| v * base).collect();
    let producer_q_reserve_down_mvar: Vec<f64> = raw.prod_qrd.iter().map(|&v| v * base).collect();
    let consumer_q_reserve_up_mvar: Vec<f64> = raw.cons_qru.iter().map(|&v| v * base).collect();
    let consumer_q_reserve_down_mvar: Vec<f64> = raw.cons_qrd.iter().map(|&v| v * base).collect();
    let n_up_z = model.ext.q_res.n_up_zones;
    let zone_q_reserve_up_shortfall_mvar: Vec<f64> = if model.ext.q_res.active {
        raw.zone_qsf[..n_up_z].iter().map(|&v| v * base).collect()
    } else {
        vec![]
    };
    let zone_q_reserve_down_shortfall_mvar: Vec<f64> = if model.ext.q_res.active {
        raw.zone_qsf[n_up_z..].iter().map(|&v| v * base).collect()
    } else {
        vec![]
    };

    // Bus, voltage, and angle slacks
    let bus_p_slack_pos_mw: Vec<f64> = raw.sp_pos.iter().map(|&s| s * base).collect();
    let bus_p_slack_neg_mw: Vec<f64> = raw.sp_neg.iter().map(|&s| s * base).collect();
    let bus_q_slack_pos_mvar: Vec<f64> = raw.sq_pos.iter().map(|&s| s * base).collect();
    let bus_q_slack_neg_mvar: Vec<f64> = raw.sq_neg.iter().map(|&s| s * base).collect();
    let vm_slack_high_pu = raw.vm_sl_hi;
    let vm_slack_low_pu = raw.vm_sl_lo;
    let (angle_diff_slack_high_rad, angle_diff_slack_low_rad) =
        if model.ext.has_ang_slacks(model.angle.len()) {
            let mut hi = vec![0.0; n_br];
            let mut lo = vec![0.0; n_br];
            for (ai, ab) in model.angle.iter().enumerate() {
                hi[ab.branch_idx] = raw.ang_sl_hi[ai];
                lo[ab.branch_idx] = raw.ang_sl_lo[ai];
            }
            (hi, lo)
        } else {
            (vec![], vec![])
        };

    // Objective terms ledger (mirrors build_objective_terms in ac/solve.rs exactly)
    let mut objective_terms = Vec::with_capacity(model.n_gen * 2 + model.dloads.len() * 2);
    for (g, gd) in model.gens.iter().enumerate() {
        let generator = &network.generators[gd.global_idx];
        let resource_id = generator_resource_id(generator);
        let p_mw = gen_p_mw[g];
        let (total_dollars, _, _) = gd.eval_base_cost(raw.pg[g], base, dt);
        let no_load_dollars = resolved_no_load_cost(&gd.cost) * dt;
        let energy_dollars = total_dollars - no_load_dollars;
        push_term(
            &mut objective_terms,
            ObjectiveTerm {
                component_id: "energy".to_string(),
                bucket: ObjectiveBucket::Energy,
                kind: ObjectiveTermKind::GeneratorEnergy,
                subject_kind: ObjectiveSubjectKind::Resource,
                subject_id: resource_id.clone(),
                dollars: energy_dollars,
                quantity: Some(p_mw.max(0.0) * dt),
                quantity_unit: Some(ObjectiveQuantityUnit::Mwh),
                unit_rate: None,
            },
        );
        push_term(
            &mut objective_terms,
            ObjectiveTerm {
                component_id: "no_load".to_string(),
                bucket: ObjectiveBucket::NoLoad,
                kind: ObjectiveTermKind::GeneratorNoLoad,
                subject_kind: ObjectiveSubjectKind::Resource,
                subject_id: resource_id.clone(),
                dollars: no_load_dollars,
                quantity: None,
                quantity_unit: None,
                unit_rate: None,
            },
        );
        if let Some(target_p_mw) = gd.target_p_mw {
            let delta_mw = p_mw - target_p_mw;
            let (tracking_dollars, _, _) =
                model::eval_asymmetric_tracking(delta_mw, gd.target_coeffs, base, dt);
            push_term(
                &mut objective_terms,
                ObjectiveTerm {
                    component_id: "generator_target_tracking".to_string(),
                    bucket: ObjectiveBucket::Tracking,
                    kind: ObjectiveTermKind::GeneratorTargetTracking,
                    subject_kind: ObjectiveSubjectKind::Resource,
                    subject_id: resource_id,
                    dollars: tracking_dollars,
                    quantity: Some(delta_mw.abs()),
                    quantity_unit: Some(ObjectiveQuantityUnit::Mw),
                    unit_rate: None,
                },
            );
        }
    }

    for (s, sd) in model.storage.iter().enumerate() {
        let generator = &network.generators[sd.gen_idx];
        let resource_id = generator_resource_id(generator);
        let dis_mw = raw.sto_dis[s] * base;
        let ch_mw = raw.sto_ch[s] * base;
        match sd.mode {
            StorageDispatchMode::CostMinimization => {
                push_term(
                    &mut objective_terms,
                    ObjectiveTerm {
                        component_id: "discharge".to_string(),
                        bucket: ObjectiveBucket::Energy,
                        kind: ObjectiveTermKind::StorageEnergy,
                        subject_kind: ObjectiveSubjectKind::Resource,
                        subject_id: resource_id.clone(),
                        dollars: sd.dis_cost_per_mwh * dis_mw * dt,
                        quantity: Some(dis_mw * dt),
                        quantity_unit: Some(ObjectiveQuantityUnit::Mwh),
                        unit_rate: Some(sd.dis_cost_per_mwh),
                    },
                );
                push_term(
                    &mut objective_terms,
                    ObjectiveTerm {
                        component_id: "charge".to_string(),
                        bucket: ObjectiveBucket::Energy,
                        kind: ObjectiveTermKind::StorageEnergy,
                        subject_kind: ObjectiveSubjectKind::Resource,
                        subject_id: resource_id,
                        dollars: sd.ch_cost_per_mwh * ch_mw * dt,
                        quantity: Some(ch_mw * dt),
                        quantity_unit: Some(ObjectiveQuantityUnit::Mwh),
                        unit_rate: Some(sd.ch_cost_per_mwh),
                    },
                );
            }
            StorageDispatchMode::OfferCurve => {
                if let Some(pts) = sd.dis_offer.as_deref() {
                    push_term(
                        &mut objective_terms,
                        ObjectiveTerm {
                            component_id: "discharge_offer".to_string(),
                            bucket: ObjectiveBucket::Energy,
                            kind: ObjectiveTermKind::StorageEnergy,
                            subject_kind: ObjectiveSubjectKind::Resource,
                            subject_id: resource_id.clone(),
                            dollars: StorageParams::market_curve_value(pts, dis_mw) * dt,
                            quantity: Some(dis_mw * dt),
                            quantity_unit: Some(ObjectiveQuantityUnit::Mwh),
                            unit_rate: None,
                        },
                    );
                }
                if let Some(pts) = sd.ch_bid.as_deref() {
                    push_term(
                        &mut objective_terms,
                        ObjectiveTerm {
                            component_id: "charge_bid".to_string(),
                            bucket: ObjectiveBucket::Energy,
                            kind: ObjectiveTermKind::StorageEnergy,
                            subject_kind: ObjectiveSubjectKind::Resource,
                            subject_id: resource_id,
                            dollars: -StorageParams::market_curve_value(pts, ch_mw) * dt,
                            quantity: Some(ch_mw * dt),
                            quantity_unit: Some(ObjectiveQuantityUnit::Mwh),
                            unit_rate: None,
                        },
                    );
                }
            }
            StorageDispatchMode::SelfSchedule => {}
        }
    }

    for (k, dld) in model.dloads.iter().enumerate() {
        let dl = &network.market_data.dispatchable_loads[dld.dl_idx];
        let resource_id = dispatchable_load_resource_id(dl, dld.dl_idx);
        let p_served_pu = raw.dl_p[k];
        let p_served_mw = p_served_pu * base;
        let dollars = dl
            .cost_model
            .objective_contribution(p_served_pu, dl.p_sched_pu, base)
            * dt;
        let (quantity, quantity_unit, unit_rate) = match &dl.cost_model {
            LoadCostModel::LinearCurtailment { cost_per_mw }
            | LoadCostModel::InterruptPenalty { cost_per_mw } => {
                let curtailed_mw = (dl.p_sched_pu - p_served_pu).max(0.0) * base;
                (
                    Some(curtailed_mw * dt),
                    Some(ObjectiveQuantityUnit::Mwh),
                    Some(*cost_per_mw),
                )
            }
            LoadCostModel::QuadraticUtility { .. } | LoadCostModel::PiecewiseLinear { .. } => (
                Some(p_served_mw * dt),
                Some(ObjectiveQuantityUnit::Mwh),
                None,
            ),
        };
        push_term(
            &mut objective_terms,
            ObjectiveTerm {
                component_id: "energy".to_string(),
                bucket: ObjectiveBucket::Energy,
                kind: ObjectiveTermKind::DispatchableLoadEnergy,
                subject_kind: ObjectiveSubjectKind::Resource,
                subject_id: resource_id.clone(),
                dollars,
                quantity,
                quantity_unit,
                unit_rate,
            },
        );
        if let Some(target_p_mw) = dld.target_p_mw {
            let delta_mw = p_served_mw - target_p_mw;
            let (tracking_dollars, _, _) =
                model::eval_asymmetric_tracking(delta_mw, dld.target_coeffs, base, dt);
            push_term(
                &mut objective_terms,
                ObjectiveTerm {
                    component_id: "dispatchable_load_target_tracking".to_string(),
                    bucket: ObjectiveBucket::Tracking,
                    kind: ObjectiveTermKind::DispatchableLoadTargetTracking,
                    subject_kind: ObjectiveSubjectKind::Resource,
                    subject_id: resource_id,
                    dollars: tracking_dollars,
                    quantity: Some(delta_mw.abs()),
                    quantity_unit: Some(ObjectiveQuantityUnit::Mw),
                    unit_rate: None,
                },
            );
        }
    }

    if model.has_thermal_slacks() {
        let penalty = model.thermal_slack_penalty;
        for (l, tb) in model.thermal.iter().enumerate() {
            let branch = &network.branches[tb.branch_idx];
            for (comp, val) in [("from", raw.th_sig_f[l]), ("to", raw.th_sig_t[l])] {
                push_term(
                    &mut objective_terms,
                    ObjectiveTerm {
                        component_id: format!("thermal:{comp}"),
                        bucket: ObjectiveBucket::Penalty,
                        kind: ObjectiveTermKind::ThermalLimitPenalty,
                        subject_kind: ObjectiveSubjectKind::Branch,
                        subject_id: branch_subject_id(branch),
                        dollars: penalty * val,
                        quantity: Some(val * base),
                        quantity_unit: Some(ObjectiveQuantityUnit::Mva),
                        unit_rate: Some(options.thermal_limit_slack_penalty_per_mva),
                    },
                );
            }
        }
    }
    if model.has_p_bus_slacks() {
        let penalty = model.bus_p_slack_penalty;
        for i in 0..n_bus {
            let bus_id = format!("bus:{}", network.buses[i].number);
            for (comp, val) in [
                ("p_balance_pos", raw.sp_pos[i]),
                ("p_balance_neg", raw.sp_neg[i]),
            ] {
                push_term(
                    &mut objective_terms,
                    ObjectiveTerm {
                        component_id: comp.to_string(),
                        bucket: ObjectiveBucket::Penalty,
                        kind: ObjectiveTermKind::PowerBalancePenalty,
                        subject_kind: ObjectiveSubjectKind::Bus,
                        subject_id: bus_id.clone(),
                        dollars: penalty * val,
                        quantity: Some(val * base),
                        quantity_unit: Some(ObjectiveQuantityUnit::Mw),
                        unit_rate: Some(options.bus_active_power_balance_slack_penalty_per_mw),
                    },
                );
            }
        }
    }
    if model.has_q_bus_slacks() {
        let penalty = model.bus_q_slack_penalty;
        for i in 0..n_bus {
            let bus_id = format!("bus:{}", network.buses[i].number);
            for (comp, val) in [
                ("q_balance_pos", raw.sq_pos[i]),
                ("q_balance_neg", raw.sq_neg[i]),
            ] {
                push_term(
                    &mut objective_terms,
                    ObjectiveTerm {
                        component_id: comp.to_string(),
                        bucket: ObjectiveBucket::Penalty,
                        kind: ObjectiveTermKind::ReactiveBalancePenalty,
                        subject_kind: ObjectiveSubjectKind::Bus,
                        subject_id: bus_id.clone(),
                        dollars: penalty * val,
                        quantity: Some(val * base),
                        quantity_unit: Some(ObjectiveQuantityUnit::Mvar),
                        unit_rate: Some(options.bus_reactive_power_balance_slack_penalty_per_mvar),
                    },
                );
            }
        }
    }
    if model.ext.has_vm_slacks() {
        let penalty = model.ext.vm_slack_penalty;
        for i in 0..n_bus {
            let bus_id = format!("bus:{}", network.buses[i].number);
            for (comp, val) in [
                ("voltage_high", vm_slack_high_pu[i]),
                ("voltage_low", vm_slack_low_pu[i]),
            ] {
                push_term(
                    &mut objective_terms,
                    ObjectiveTerm {
                        component_id: comp.to_string(),
                        bucket: ObjectiveBucket::Penalty,
                        kind: ObjectiveTermKind::VoltagePenalty,
                        subject_kind: ObjectiveSubjectKind::Bus,
                        subject_id: bus_id.clone(),
                        dollars: penalty * val,
                        quantity: Some(val),
                        quantity_unit: Some(ObjectiveQuantityUnit::Pu),
                        unit_rate: Some(options.voltage_magnitude_slack_penalty_per_pu),
                    },
                );
            }
        }
    }
    if model.ext.has_ang_slacks(model.angle.len()) {
        let penalty = model.ext.ang_slack_penalty;
        for (ai, ab) in model.angle.iter().enumerate() {
            let branch = &network.branches[ab.branch_idx];
            for (comp, val) in [
                ("angle_high", raw.ang_sl_hi[ai]),
                ("angle_low", raw.ang_sl_lo[ai]),
            ] {
                push_term(
                    &mut objective_terms,
                    ObjectiveTerm {
                        component_id: comp.to_string(),
                        bucket: ObjectiveBucket::Penalty,
                        kind: ObjectiveTermKind::AngleDifferencePenalty,
                        subject_kind: ObjectiveSubjectKind::Branch,
                        subject_id: branch_subject_id(branch),
                        dollars: penalty * val,
                        quantity: Some(val),
                        quantity_unit: Some(ObjectiveQuantityUnit::Rad),
                        unit_rate: Some(options.angle_difference_slack_penalty_per_rad),
                    },
                );
            }
        }
    }
    if model.ext.q_res.active {
        for (j, gd) in model.gens.iter().enumerate() {
            let resource_id = generator_resource_id(&network.generators[gd.global_idx]);
            for (comp, qty_pu, cost_per_pu) in [
                ("q_res_up", raw.prod_qru[j], model.ext.q_res.prod_up_cost[j]),
                (
                    "q_res_down",
                    raw.prod_qrd[j],
                    model.ext.q_res.prod_dn_cost[j],
                ),
            ] {
                push_term(
                    &mut objective_terms,
                    ObjectiveTerm {
                        component_id: comp.to_string(),
                        bucket: ObjectiveBucket::Reserve,
                        kind: ObjectiveTermKind::ReactiveReserveProcurement,
                        subject_kind: ObjectiveSubjectKind::Resource,
                        subject_id: resource_id.clone(),
                        dollars: cost_per_pu * qty_pu,
                        quantity: Some(qty_pu * base),
                        quantity_unit: Some(ObjectiveQuantityUnit::Mvar),
                        unit_rate: (base > 0.0).then_some(cost_per_pu / (base * dt)),
                    },
                );
            }
        }
        for (k, dld) in model.dloads.iter().enumerate() {
            let resource_id = dispatchable_load_resource_id(
                &network.market_data.dispatchable_loads[dld.dl_idx],
                dld.dl_idx,
            );
            for (comp, qty_pu, cost_per_pu) in [
                ("q_res_up", raw.cons_qru[k], model.ext.q_res.cons_up_cost[k]),
                (
                    "q_res_down",
                    raw.cons_qrd[k],
                    model.ext.q_res.cons_dn_cost[k],
                ),
            ] {
                push_term(
                    &mut objective_terms,
                    ObjectiveTerm {
                        component_id: comp.to_string(),
                        bucket: ObjectiveBucket::Reserve,
                        kind: ObjectiveTermKind::ReactiveReserveProcurement,
                        subject_kind: ObjectiveSubjectKind::Resource,
                        subject_id: resource_id.clone(),
                        dollars: cost_per_pu * qty_pu,
                        quantity: Some(qty_pu * base),
                        quantity_unit: Some(ObjectiveQuantityUnit::Mvar),
                        unit_rate: (base > 0.0).then_some(cost_per_pu / (base * dt)),
                    },
                );
            }
        }
        for (zi, z) in model.ext.q_res.zones.iter().enumerate() {
            let product_id = if z.is_up { "q_res_up" } else { "q_res_down" };
            let qty_pu = raw.zone_qsf[zi];
            push_term(
                &mut objective_terms,
                ObjectiveTerm {
                    component_id: product_id.to_string(),
                    bucket: ObjectiveBucket::Penalty,
                    kind: ObjectiveTermKind::ReactiveReserveShortfall,
                    subject_kind: ObjectiveSubjectKind::ReserveRequirement,
                    subject_id: reserve_requirement_subject_id(product_id, z.zone_id),
                    dollars: z.sf_cost * qty_pu,
                    quantity: Some(qty_pu * base),
                    quantity_unit: Some(ObjectiveQuantityUnit::Mvar),
                    unit_rate: (base > 0.0).then_some(z.sf_cost / (base * dt)),
                },
            );
        }
    }

    let total_load_mw = network.total_load_mw();
    let total_generation_mw: f64 = gen_p_mw.iter().sum();
    let total_losses_mw = total_generation_mw - total_load_mw;

    let pf_solution = PfSolution {
        pf_model: surge_solution::PfModel::Ac,
        status: SolveStatus::Converged,
        iterations: raw.iterations,
        max_mismatch: raw.final_primal_inf,
        voltage_magnitude_pu: raw.vm,
        voltage_angle_rad: raw.va,
        branch_p_from_mw: branch_flow_from_mw,
        branch_q_from_mvar: branch_flow_from_mvar,
        branch_p_to_mw: branch_flow_to_mw,
        branch_q_to_mvar: branch_flow_to_mvar,
        bus_numbers: network.buses.iter().map(|b| b.number).collect(),
        solve_time_secs: 0.0,
        ..Default::default()
    };

    // Discrete round-and-check verification for taps, phases, and switched shunts (matches ac/solve.rs)
    let has_discrete_vars = !tap_dispatch.is_empty()
        || !switched_shunt_dispatch.is_empty()
        || !phase_dispatch.is_empty();
    let (discrete_feasible, discrete_violations) =
        if options.discrete_mode == DiscreteMode::RoundAndCheck && has_discrete_vars {
            let verification = crate::discrete::verify_discrete_solution(
                network,
                &OpfSolution {
                    opf_type: OpfType::AcOpf,
                    base_mva: base,
                    power_flow: pf_solution.clone(),
                    generators: OpfGeneratorResults {
                        gen_p_mw: gen_p_mw.clone(),
                        gen_q_mvar: gen_q_mvar.clone(),
                        ..Default::default()
                    },
                    pricing: OpfPricing::default(),
                    branches: OpfBranchResults::default(),
                    devices: OpfDeviceDispatch::default(),
                    ..Default::default()
                },
                &tap_dispatch,
                &switched_shunt_dispatch,
                &phase_dispatch,
            );
            let feasible = verification.converged
                && verification.thermal_violations.is_empty()
                && verification.voltage_violations.is_empty()
                && verification.reactive_violations.is_empty();
            (Some(feasible), verification.violation_descriptions)
        } else {
            (None, vec![])
        };

    let extract_secs = t_extract.elapsed().as_secs_f64();
    let total_secs = t_total.elapsed().as_secs_f64();

    let mut opf = OpfSolution {
        opf_type: OpfType::AcOpf,
        base_mva: base,
        power_flow: PfSolution {
            solve_time_secs: total_secs,
            ..pf_solution
        },
        generators: OpfGeneratorResults {
            gen_p_mw,
            gen_q_mvar,
            gen_bus_numbers,
            gen_ids,
            gen_machine_ids,
            shadow_price_pg_min,
            shadow_price_pg_max,
            shadow_price_qg_min,
            shadow_price_qg_max,
        },
        pricing: OpfPricing {
            lmp,
            lmp_energy,
            lmp_congestion,
            lmp_loss,
            lmp_reactive,
        },
        branches: OpfBranchResults {
            branch_loading_pct,
            branch_shadow_prices,
            shadow_price_angmin,
            shadow_price_angmax,
            thermal_limit_slack_from_mva,
            thermal_limit_slack_to_mva,
            flowgate_shadow_prices,
            interface_shadow_prices,
            shadow_price_vm_min,
            shadow_price_vm_max,
        },
        devices: OpfDeviceDispatch {
            switched_shunt_dispatch,
            tap_dispatch,
            phase_dispatch,
            svc_dispatch,
            tcsc_dispatch,
            storage_net_mw,
            dispatchable_load_served_mw,
            dispatchable_load_served_q_mvar,
            producer_q_reserve_up_mvar,
            producer_q_reserve_down_mvar,
            consumer_q_reserve_up_mvar,
            consumer_q_reserve_down_mvar,
            zone_q_reserve_up_shortfall_mvar,
            zone_q_reserve_down_shortfall_mvar,
            hvdc_p2p_dispatch_mw,
            discrete_feasible,
            discrete_violations,
        },
        total_cost: raw.objective,
        total_generation_mw,
        total_load_mw,
        total_losses_mw,
        benders_cut_duals: raw.benders_cut_duals,
        objective_terms,
        bus_p_slack_pos_mw,
        bus_p_slack_neg_mw,
        bus_q_slack_pos_mvar,
        bus_q_slack_neg_mvar,
        vm_slack_high_pu,
        vm_slack_low_pu,
        angle_diff_slack_high_rad,
        angle_diff_slack_low_rad,
        solve_time_secs: total_secs,
        iterations: Some(raw.iterations),
        solver_name: Some("Surge-IPM".to_string()),
        solver_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        ac_opf_timings: Some(AcOpfTimings {
            network_prep_secs,
            solve_setup_secs,
            nlp_build_secs,
            nlp_solve_secs,
            extract_secs,
            total_secs,
            nlp_attempts: 1,
        }),
        nlp_trace: Some(NlpTrace {
            n_vars: (2 * n_bus + 2 * model.n_gen) as u32,
            n_constraints: (2 * n_bus + model.n_ineq) as u32,
            jac_nnz: kkt.factor_nnz() as u32,
            hess_nnz: kkt.factor_nnz() as u32,
            status_code: Some(0),
            status_label: Some("Optimal".to_string()),
            iterations: raw.iterations,
            objective: raw.objective,
            final_primal_inf: Some(raw.final_primal_inf),
            final_dual_inf: Some(raw.final_dual_inf),
            final_mu: Some(raw.final_compl_inf),
            converged: raw.converged,
        }),
        ..Default::default()
    };
    opf.refresh_audit();
    Ok(opf)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use surge_network::Network;
    use surge_network::market::{CostCurve, DispatchableLoad};
    use surge_network::network::{
        Branch, Bus, BusType, Generator, Load, StorageDispatchMode, StorageParams, SwitchedShuntOpf,
    };

    use super::*;
    use crate::ac::{
        AcObjectiveTargetTracking, AcOpfOptions, AcOpfRuntime, solve_ac_opf_with_runtime,
    };

    fn make_three_bus_test_network() -> Network {
        let mut net = Network::new("ipm-3bus");
        net.base_mva = 100.0;

        let mut b1 = Bus::new(1, BusType::Slack, 230.0);
        b1.voltage_min_pu = 0.95;
        b1.voltage_max_pu = 1.05;
        let mut b2 = Bus::new(2, BusType::PV, 230.0);
        b2.voltage_min_pu = 0.95;
        b2.voltage_max_pu = 1.05;
        let mut b3 = Bus::new(3, BusType::PQ, 230.0);
        b3.voltage_min_pu = 0.95;
        b3.voltage_max_pu = 1.05;
        net.buses = vec![b1, b2, b3];

        net.loads.push(Load::new(3, 180.0, 40.0));

        let mut g1 = Generator::new(1, 100.0, 0.0);
        g1.voltage_setpoint_pu = 1.0;
        g1.pmin = 0.0;
        g1.pmax = 200.0;
        g1.qmin = -100.0;
        g1.qmax = 100.0;
        g1.cost = Some(CostCurve::Polynomial {
            coeffs: vec![0.05, 15.0, 0.0],
            startup: 0.0,
            shutdown: 0.0,
        });

        let mut g2 = Generator::new(2, 80.0, 0.0);
        g2.voltage_setpoint_pu = 1.0;
        g2.pmin = 0.0;
        g2.pmax = 200.0;
        g2.qmin = -100.0;
        g2.qmax = 100.0;
        g2.cost = Some(CostCurve::Polynomial {
            coeffs: vec![0.08, 25.0, 0.0],
            startup: 0.0,
            shutdown: 0.0,
        });
        net.generators = vec![g1, g2];

        let mut br12 = Branch::new_line(1, 2, 0.01, 0.08, 0.02);
        br12.rating_a_mva = 150.0;
        br12.angle_diff_min_rad = Some(-0.5);
        br12.angle_diff_max_rad = Some(0.5);
        let mut br13 = Branch::new_line(1, 3, 0.02, 0.10, 0.02);
        br13.rating_a_mva = 95.0; // binding thermal limit
        br13.angle_diff_min_rad = Some(-0.5);
        br13.angle_diff_max_rad = Some(0.5);
        let mut br23 = Branch::new_line(2, 3, 0.015, 0.09, 0.02);
        br23.rating_a_mva = 150.0;
        br23.angle_diff_min_rad = Some(-0.5);
        br23.angle_diff_max_rad = Some(0.5);
        net.branches = vec![br12, br13, br23];

        net
    }

    #[test]
    fn native_ipm_converges_and_matches_ipopt_on_congested_3bus() {
        let net = make_three_bus_test_network();
        let opts = AcOpfOptions {
            tolerance: 1e-7,
            enforce_regulated_bus_vm_targets: false,
            enforce_angle_limits: true,
            ..Default::default()
        };
        let ipm_rt = AcOpfRuntime::default().with_nlp_solver(Arc::new(SurgeIpmNlpSolver::new()));
        let ipm_sol = solve_ac_opf_with_runtime(&net, &opts, &ipm_rt)
            .expect("Surge-IPM should converge on 3-bus test case");

        assert!(ipm_sol.objective_ledger_is_consistent());
        assert_eq!(ipm_sol.solver_name.as_deref(), Some("Surge-IPM"));
        assert!(ipm_sol.power_flow.max_mismatch < 1e-6);
        assert!(ipm_sol.branches.branch_loading_pct[1] <= 100.01);

        if let Ok(ipopt) = crate::backends::ipopt::IpoptNlpSolver::new() {
            let ipopt_rt = AcOpfRuntime::default().with_nlp_solver(Arc::new(ipopt));
            let ipopt_sol = solve_ac_opf_with_runtime(&net, &opts, &ipopt_rt)
                .expect("Ipopt should converge on 3-bus test case");
            let rel_err =
                (ipm_sol.total_cost - ipopt_sol.total_cost).abs() / ipopt_sol.total_cost.max(1.0);
            assert!(
                rel_err < 1e-5,
                "Surge-IPM obj ({}) diverged from Ipopt ({}) by {rel_err:.3e}",
                ipm_sol.total_cost,
                ipopt_sol.total_cost
            );
            for (i, (&l1, &l2)) in ipm_sol
                .pricing
                .lmp
                .iter()
                .zip(ipopt_sol.pricing.lmp.iter())
                .enumerate()
            {
                assert!(
                    (l1 - l2).abs() < 1e-2,
                    "bus {i} LMP mismatch: ipm={l1:.4} vs ipopt={l2:.4}"
                );
            }
        }
    }

    #[test]
    fn native_ipm_market_features_match_ipopt() {
        let mut net = make_three_bus_test_network();
        // 1. Piecewise-linear generator cost on gen 0
        net.generators[0].cost = Some(CostCurve::PiecewiseLinear {
            startup: 0.0,
            shutdown: 0.0,
            points: vec![(0.0, 0.0), (80.0, 1200.0), (200.0, 4800.0)],
        });
        // 2. Switched shunt at bus 3
        net.controls.switched_shunts_opf.push(SwitchedShuntOpf {
            id: "sh_3".to_string(),
            bus: 3,
            b_min_pu: -0.2,
            b_max_pu: 0.3,
            b_init_pu: 0.05,
            b_step_pu: 0.05,
        });
        // 3. Dispatchable load at bus 3 with linear curtailment cost
        let dl = DispatchableLoad::curtailable(3, 30.0, 0.0, 6.0, 80.0, net.base_mva);
        net.market_data.dispatchable_loads.push(dl);
        // 4. Native storage unit at bus 2
        let mut g_sto = Generator::new(2, 0.0, 0.0);
        g_sto.id = "sto_2".to_string();
        g_sto.voltage_setpoint_pu = 1.0;
        g_sto.pmin = -30.0;
        g_sto.pmax = 30.0;
        g_sto.qmin = -20.0;
        g_sto.qmax = 20.0;
        g_sto.cost = Some(CostCurve::Polynomial {
            coeffs: vec![0.0],
            startup: 0.0,
            shutdown: 0.0,
        });
        g_sto.storage = Some(StorageParams {
            energy_capacity_mwh: 100.0,
            soc_min_mwh: 10.0,
            soc_max_mwh: 90.0,
            soc_initial_mwh: 50.0,
            charge_efficiency: 0.92,
            discharge_efficiency: 0.92,
            variable_cost_per_mwh: 5.0,
            degradation_cost_per_mwh: 1.0,
            dispatch_mode: StorageDispatchMode::CostMinimization,
            self_schedule_mw: 0.0,
            discharge_offer: None,
            charge_bid: None,
            max_c_rate_charge: None,
            max_c_rate_discharge: None,
            chemistry: None,
            discharge_foldback_soc_mwh: None,
            charge_foldback_soc_mwh: None,
            daily_cycle_limit: None,
        });
        net.generators.push(g_sto);

        // 5. Soft bus P/Q & thermal slacks + switched shunts + target tracking
        let opts = AcOpfOptions {
            tolerance: 1e-7,
            enforce_regulated_bus_vm_targets: false,
            enforce_angle_limits: true,
            optimize_switched_shunts: true,
            discrete_mode: DiscreteMode::RoundAndCheck,
            thermal_limit_slack_penalty_per_mva: 500.0,
            bus_active_power_balance_slack_penalty_per_mw: 10_000.0,
            bus_reactive_power_balance_slack_penalty_per_mvar: 10_000.0,
            ..Default::default()
        };
        let mut tracking = AcObjectiveTargetTracking::default();
        tracking.generator_p_targets_mw.insert(1, 75.0);
        tracking.generator_p_penalty_per_mw2 = 0.05;

        let ipm_rt = AcOpfRuntime::default()
            .with_nlp_solver(Arc::new(SurgeIpmNlpSolver::new()))
            .with_objective_target_tracking(tracking.clone());
        let ipm_sol = solve_ac_opf_with_runtime(&net, &opts, &ipm_rt)
            .expect("Surge-IPM should converge on full market 3-bus case");

        assert!(
            ipm_sol.objective_ledger_is_consistent(),
            "ledger mismatches: {:?}",
            ipm_sol.objective_ledger_mismatches()
        );
        assert_eq!(ipm_sol.solver_name.as_deref(), Some("Surge-IPM"));
        assert_eq!(ipm_sol.devices.switched_shunt_dispatch.len(), 1);
        assert_eq!(ipm_sol.devices.storage_net_mw.len(), 1);
        assert_eq!(ipm_sol.devices.dispatchable_load_served_mw.len(), 1);

        if let Ok(ipopt) = crate::backends::ipopt::IpoptNlpSolver::new() {
            let ipopt_rt = AcOpfRuntime::default()
                .with_nlp_solver(Arc::new(ipopt))
                .with_objective_target_tracking(tracking);
            let ipopt_sol = solve_ac_opf_with_runtime(&net, &opts, &ipopt_rt)
                .expect("Ipopt should converge on full market 3-bus case");
            let rel_err =
                (ipm_sol.total_cost - ipopt_sol.total_cost).abs() / ipopt_sol.total_cost.max(1.0);
            assert!(
                rel_err < 1e-4,
                "Surge-IPM market obj ({:.4}) diverged from Ipopt ({:.4}) by {rel_err:.3e}",
                ipm_sol.total_cost,
                ipopt_sol.total_cost
            );
            assert!(
                (ipm_sol.devices.storage_net_mw[0] - ipopt_sol.devices.storage_net_mw[0]).abs()
                    < 0.5,
                "storage dispatch mismatch: ipm={:.3} vs ipopt={:.3}",
                ipm_sol.devices.storage_net_mw[0],
                ipopt_sol.devices.storage_net_mw[0]
            );
            assert!(
                (ipm_sol.devices.dispatchable_load_served_mw[0]
                    - ipopt_sol.devices.dispatchable_load_served_mw[0])
                    .abs()
                    < 0.5,
                "DL dispatch mismatch: ipm={:.3} vs ipopt={:.3}",
                ipm_sol.devices.dispatchable_load_served_mw[0],
                ipopt_sol.devices.dispatchable_load_served_mw[0]
            );
        }
    }

    #[test]
    fn native_ipm_flowgates_and_interfaces_match_ipopt() {
        use surge_network::network::{Flowgate, Interface, WeightedBranchRef};

        let mut net = make_three_bus_test_network();
        net.flowgates.push(Flowgate {
            name: "FG_13".to_string(),
            monitored: vec![WeightedBranchRef::new(1, 3, "1", 1.0)],
            contingency_branch: None,
            limit_mw: 60.0,
            in_service: true,
            limit_reverse_mw: 0.0,
            limit_mw_schedule: Vec::new(),
            limit_reverse_mw_schedule: Vec::new(),
            hvdc_coefficients: vec![],
            hvdc_band_coefficients: vec![],
            ptdf_per_bus: Vec::new(),
            limit_mw_active_period: None,
            breach_sides: surge_network::network::FlowgateBreachSides::Both,
        });
        net.interfaces.push(Interface {
            name: "IF_23".to_string(),
            members: vec![WeightedBranchRef::new(2, 3, "1", 1.0)],
            limit_forward_mw: 130.0,
            limit_reverse_mw: 130.0,
            in_service: true,
            limit_forward_mw_schedule: Vec::new(),
            limit_reverse_mw_schedule: Vec::new(),
        });

        let opts = AcOpfOptions {
            tolerance: 1e-7,
            enforce_regulated_bus_vm_targets: false,
            enforce_flowgates: true,
            enforce_thermal_limits: false,
            ..Default::default()
        };
        let ipm_rt = AcOpfRuntime::default().with_nlp_solver(Arc::new(SurgeIpmNlpSolver::new()));
        let ipm_sol = solve_ac_opf_with_runtime(&net, &opts, &ipm_rt)
            .expect("Surge-IPM should converge with flowgate + interface");
        assert_eq!(ipm_sol.solver_name.as_deref(), Some("Surge-IPM"));
        assert!(ipm_sol.branches.flowgate_shadow_prices[0] > 1e-2);

        if let Ok(ipopt) = crate::backends::ipopt::IpoptNlpSolver::new() {
            let ipopt_rt = AcOpfRuntime::default().with_nlp_solver(Arc::new(ipopt));
            let ipopt_sol = solve_ac_opf_with_runtime(&net, &opts, &ipopt_rt)
                .expect("Ipopt should converge with flowgate + interface");
            let rel_err =
                (ipm_sol.total_cost - ipopt_sol.total_cost).abs() / ipopt_sol.total_cost.max(1.0);
            assert!(
                rel_err < 1e-5,
                "flowgate obj mismatch: ipm={:.6} vs ipopt={:.6}",
                ipm_sol.total_cost,
                ipopt_sol.total_cost
            );
            assert!(
                (ipm_sol.branches.flowgate_shadow_prices[0]
                    - ipopt_sol.branches.flowgate_shadow_prices[0])
                    .abs()
                    < 1e-2,
                "FG shadow mismatch: ipm={:.4} vs ipopt={:.4}",
                ipm_sol.branches.flowgate_shadow_prices[0],
                ipopt_sol.branches.flowgate_shadow_prices[0]
            );
        }
    }

    #[test]
    fn native_ipm_taps_phases_svc_tcsc_match_ipopt() {
        use surge_network::network::{
            BranchOpfControl, FactsDevice, FactsMode, PhaseMode, TapMode,
        };

        let mut net = make_three_bus_test_network();
        // Tap + phase on meshed branch 1->2
        net.branches[0].tap = 1.02;
        net.branches[0].phase_shift_rad = 1.0_f64.to_radians();
        net.branches[0].opf_control = Some(BranchOpfControl {
            tap_mode: TapMode::Continuous,
            tap_min: 0.92,
            tap_max: 1.08,
            tap_step: 0.0,
            phase_mode: PhaseMode::Continuous,
            phase_min_rad: (-10.0_f64).to_radians(),
            phase_max_rad: 10.0_f64.to_radians(),
            phase_step_rad: 0.0,
        });
        // SVC at bus 3
        let mut svc = FactsDevice {
            name: "svc_3".to_string(),
            bus_from: 3,
            bus_to: 0,
            mode: FactsMode::ShuntOnly,
            q_min: -20.0,
            q_max: 40.0,
            q_setpoint_mvar: 10.0,
            ..Default::default()
        };
        let _ = &mut svc;
        net.facts_devices.push(svc);
        // TCSC on branch 2->3
        let tcsc = FactsDevice {
            name: "tcsc_23".to_string(),
            bus_from: 2,
            bus_to: 3,
            mode: FactsMode::SeriesOnly,
            x_min: Some(-0.02),
            x_max: Some(0.03),
            series_reactance_pu: 0.0,
            ..Default::default()
        };
        net.facts_devices.push(tcsc);

        // 1. Cross-check Tap + Phase + SVC directly against Ipopt
        let opts_ipopt = AcOpfOptions {
            tolerance: 1e-7,
            enforce_regulated_bus_vm_targets: false,
            optimize_taps: true,
            optimize_phase_shifters: true,
            optimize_svc: true,
            optimize_tcsc: false,
            ..Default::default()
        };
        let ipm_rt = AcOpfRuntime::default().with_nlp_solver(Arc::new(SurgeIpmNlpSolver::new()));
        let ipm_sol = solve_ac_opf_with_runtime(&net, &opts_ipopt, &ipm_rt)
            .expect("Surge-IPM should converge with tap + phase + SVC");
        assert_eq!(ipm_sol.solver_name.as_deref(), Some("Surge-IPM"));
        assert_eq!(ipm_sol.devices.tap_dispatch.len(), 1);
        assert_eq!(ipm_sol.devices.phase_dispatch.len(), 1);
        assert_eq!(ipm_sol.devices.svc_dispatch.len(), 1);

        if let Ok(ipopt) = crate::backends::ipopt::IpoptNlpSolver::new() {
            let ipopt_rt = AcOpfRuntime::default().with_nlp_solver(Arc::new(ipopt));
            let ipopt_sol = solve_ac_opf_with_runtime(&net, &opts_ipopt, &ipopt_rt)
                .expect("Ipopt should converge with tap + phase + SVC");
            let rel_err =
                (ipm_sol.total_cost - ipopt_sol.total_cost).abs() / ipopt_sol.total_cost.max(1.0);
            assert!(
                rel_err < 1e-4,
                "controls obj mismatch: ipm={:.6} vs ipopt={:.6}",
                ipm_sol.total_cost,
                ipopt_sol.total_cost
            );
        }

        // 2. Also verify full Tap + Phase + SVC + TCSC converges tightly in Surge-IPM
        //    and achieves <= cost of without TCSC.
        let opts_tcsc = AcOpfOptions {
            optimize_tcsc: true,
            ..opts_ipopt
        };
        let ipm_tcsc_sol = solve_ac_opf_with_runtime(&net, &opts_tcsc, &ipm_rt)
            .expect("Surge-IPM should converge with tap + phase + SVC + TCSC");
        assert_eq!(ipm_tcsc_sol.devices.tcsc_dispatch.len(), 1);
        assert!(ipm_tcsc_sol.power_flow.max_mismatch < 1e-6);
        assert!(
            ipm_tcsc_sol.total_cost <= ipm_sol.total_cost + 1e-2,
            "adding TCSC freedom should not increase cost: {} vs {}",
            ipm_tcsc_sol.total_cost,
            ipm_sol.total_cost
        );
    }

    #[test]
    fn native_ipm_voltage_and_angle_slacks_match_ipopt() {
        let mut net = make_three_bus_test_network();
        // Force a tight voltage ceiling at bus 3 and tight angle bound on 1->3 so slacks activate
        net.buses[2].voltage_min_pu = 1.02;
        net.buses[2].voltage_max_pu = 1.03;
        net.branches[1].angle_diff_min_rad = Some(-0.04);
        net.branches[1].angle_diff_max_rad = Some(0.04);

        let opts = AcOpfOptions {
            tolerance: 1e-7,
            enforce_regulated_bus_vm_targets: false,
            enforce_angle_limits: true,
            voltage_magnitude_slack_penalty_per_pu: 5_000.0,
            angle_difference_slack_penalty_per_rad: 5_000.0,
            ..Default::default()
        };
        let ipm_rt = AcOpfRuntime::default().with_nlp_solver(Arc::new(SurgeIpmNlpSolver::new()));
        let ipm_sol = solve_ac_opf_with_runtime(&net, &opts, &ipm_rt)
            .expect("Surge-IPM should converge with voltage + angle slacks");
        assert!(
            ipm_sol.objective_ledger_is_consistent(),
            "ledger mismatches: {:?}",
            ipm_sol.objective_ledger_mismatches()
        );
        assert_eq!(ipm_sol.vm_slack_high_pu.len(), 3);
        assert_eq!(ipm_sol.angle_diff_slack_high_rad.len(), 3);

        if let Ok(ipopt) = crate::backends::ipopt::IpoptNlpSolver::new() {
            let ipopt_rt = AcOpfRuntime::default().with_nlp_solver(Arc::new(ipopt));
            let ipopt_sol = solve_ac_opf_with_runtime(&net, &opts, &ipopt_rt)
                .expect("Ipopt should converge with voltage + angle slacks");
            let rel_err =
                (ipm_sol.total_cost - ipopt_sol.total_cost).abs() / ipopt_sol.total_cost.max(1.0);
            assert!(
                rel_err < 1e-4,
                "vm/angle slack obj mismatch: ipm={:.6} vs ipopt={:.6}",
                ipm_sol.total_cost,
                ipopt_sol.total_cost
            );
        }
    }

    #[test]
    fn native_ipm_benders_cuts_and_hvdc_p2p_match_ipopt() {
        use surge_network::network::{LccConverterTerminal, LccHvdcControlMode, LccHvdcLink};

        let mut net = make_three_bus_test_network();
        // Add a lossy bidirectional variable-P LCC HVDC link from bus 1 to bus 3
        let mut lcc = LccHvdcLink {
            name: "hvdc_13".to_string(),
            mode: LccHvdcControlMode::PowerControl,
            resistance_ohm: 4.0,
            scheduled_setpoint: 20.0,
            scheduled_voltage_kv: 200.0,
            p_dc_min_mw: -50.0,
            p_dc_max_mw: 80.0,
            ..Default::default()
        };
        lcc.rectifier = LccConverterTerminal {
            bus: 1,
            ..Default::default()
        };
        lcc.inverter = LccConverterTerminal {
            bus: 3,
            ..Default::default()
        };
        net.hvdc.push_lcc_link(lcc);

        let opts = AcOpfOptions {
            tolerance: 1e-7,
            enforce_regulated_bus_vm_targets: false,
            include_hvdc: Some(true),
            ..Default::default()
        };
        let cut = crate::BendersCut {
            alpha: vec![1.0, 0.0],
            rhs: 0.9, // Pg[0] <= 90 MW (tight)
            contingency_id: "test_cut".to_string(),
            branch_idx: 0,
        };
        let ipm_ctx = AcOpfRunContext {
            runtime: AcOpfRuntime::default().with_nlp_solver(Arc::new(SurgeIpmNlpSolver::new())),
            benders_cuts: vec![cut.clone()],
        };
        let ipm_sol = crate::ac::solve::solve_ac_opf_with_context(&net, &opts, &ipm_ctx)
            .expect("Surge-IPM should converge with Benders cut + lossy HVDC P2P");
        assert_eq!(ipm_sol.solver_name.as_deref(), Some("Surge-IPM"));
        assert_eq!(ipm_sol.devices.hvdc_p2p_dispatch_mw.len(), 1);
        assert_eq!(ipm_sol.benders_cut_duals.len(), 1);
        assert!(ipm_sol.generators.gen_p_mw[0] <= 90.05);
        assert!(ipm_sol.benders_cut_duals[0] > 1e-2);

        if let Ok(ipopt) = crate::backends::ipopt::IpoptNlpSolver::new() {
            let ipopt_ctx = AcOpfRunContext {
                runtime: AcOpfRuntime::default().with_nlp_solver(Arc::new(ipopt)),
                benders_cuts: vec![cut],
            };
            let ipopt_sol = crate::ac::solve::solve_ac_opf_with_context(&net, &opts, &ipopt_ctx)
                .expect("Ipopt should converge with Benders cut + lossy HVDC P2P");
            let rel_err =
                (ipm_sol.total_cost - ipopt_sol.total_cost).abs() / ipopt_sol.total_cost.max(1.0);
            assert!(
                rel_err < 1e-4,
                "Benders+HVDC obj mismatch: ipm={:.6} vs ipopt={:.6}",
                ipm_sol.total_cost,
                ipopt_sol.total_cost
            );
            assert!(
                (ipm_sol.devices.hvdc_p2p_dispatch_mw[0]
                    - ipopt_sol.devices.hvdc_p2p_dispatch_mw[0])
                    .abs()
                    < 0.5,
                "HVDC P2P dispatch mismatch: ipm={:.3} vs ipopt={:.3}",
                ipm_sol.devices.hvdc_p2p_dispatch_mw[0],
                ipopt_sol.devices.hvdc_p2p_dispatch_mw[0]
            );
            assert!(
                (ipm_sol.benders_cut_duals[0] - ipopt_sol.benders_cut_duals[0]).abs() < 1.0,
                "Benders cut dual mismatch: ipm={:.4} vs ipopt={:.4}",
                ipm_sol.benders_cut_duals[0],
                ipopt_sol.benders_cut_duals[0]
            );
        }
    }

    #[test]
    fn native_ipm_reactive_reserves_match_ipopt() {
        use surge_network::market::{
            EnergyCoupling, MarketRules, PenaltyCurve, QualificationRule, ReserveDirection,
            ReserveKind, ReserveOffer, ReserveProduct, ReserveZone, ZonalReserveRequirement,
        };
        use surge_network::network::MarketParams;

        let mut net = make_three_bus_test_network();
        for b in &mut net.buses {
            b.area = 1;
        }
        // Give generators reactive reserve offers
        let mut m1 = MarketParams::default();
        m1.reserve_offers.push(ReserveOffer {
            product_id: "q_up".to_string(),
            capacity_mw: 100.0,
            cost_per_mwh: 2.0,
        });
        m1.reserve_offers.push(ReserveOffer {
            product_id: "q_dn".to_string(),
            capacity_mw: 100.0,
            cost_per_mwh: 1.5,
        });
        net.generators[0].market = Some(m1);

        let mut m2 = MarketParams::default();
        m2.reserve_offers.push(ReserveOffer {
            product_id: "q_up".to_string(),
            capacity_mw: 100.0,
            cost_per_mwh: 5.0,
        });
        m2.reserve_offers.push(ReserveOffer {
            product_id: "q_dn".to_string(),
            capacity_mw: 100.0,
            cost_per_mwh: 3.0,
        });
        net.generators[1].market = Some(m2);

        net.market_data.market_rules = Some(MarketRules {
            voll: 9000.0,
            reserve_products: vec![
                ReserveProduct {
                    id: "q_up".to_string(),
                    name: "Reactive Reserve Up".to_string(),
                    kind: ReserveKind::Reactive,
                    apply_deploy_ramp_limit: false,
                    direction: ReserveDirection::Up,
                    deploy_secs: 600.0,
                    qualification: QualificationRule::Committed,
                    energy_coupling: EnergyCoupling::None,
                    dispatchable_load_energy_coupling: None,
                    shared_limit_products: Vec::new(),
                    balance_products: Vec::new(),
                    demand_curve: PenaltyCurve::Linear {
                        cost_per_unit: 500.0,
                    },
                },
                ReserveProduct {
                    id: "q_dn".to_string(),
                    name: "Reactive Reserve Down".to_string(),
                    kind: ReserveKind::Reactive,
                    apply_deploy_ramp_limit: false,
                    direction: ReserveDirection::Down,
                    deploy_secs: 600.0,
                    qualification: QualificationRule::Committed,
                    energy_coupling: EnergyCoupling::None,
                    dispatchable_load_energy_coupling: None,
                    shared_limit_products: Vec::new(),
                    balance_products: Vec::new(),
                    demand_curve: PenaltyCurve::Linear {
                        cost_per_unit: 500.0,
                    },
                },
            ],
            system_reserve_requirements: Vec::new(),
        });
        net.market_data.reserve_zones.push(ReserveZone {
            name: "Z1".to_string(),
            zonal_requirements: vec![
                ZonalReserveRequirement {
                    zone_id: 1,
                    product_id: "q_up".to_string(),
                    requirement_mw: 120.0,
                    per_period_mw: None,
                    shortfall_cost_per_unit: Some(500.0),
                    served_dispatchable_load_coefficient: None,
                    largest_generator_dispatch_coefficient: None,
                    participant_bus_numbers: None,
                },
                ZonalReserveRequirement {
                    zone_id: 1,
                    product_id: "q_dn".to_string(),
                    requirement_mw: 80.0,
                    per_period_mw: None,
                    shortfall_cost_per_unit: Some(500.0),
                    served_dispatchable_load_coefficient: None,
                    largest_generator_dispatch_coefficient: None,
                    participant_bus_numbers: None,
                },
            ],
        });

        let opts = AcOpfOptions {
            tolerance: 1e-7,
            enforce_regulated_bus_vm_targets: false,
            enforce_capability_curves: true,
            ..Default::default()
        };
        let ipm_rt = AcOpfRuntime::default().with_nlp_solver(Arc::new(SurgeIpmNlpSolver::new()));
        let ipm_sol = solve_ac_opf_with_runtime(&net, &opts, &ipm_rt)
            .expect("Surge-IPM should converge with zonal reactive reserves");
        assert!(
            ipm_sol.objective_ledger_is_consistent(),
            "ledger mismatches: {:?}",
            ipm_sol.objective_ledger_mismatches()
        );
        assert_eq!(ipm_sol.solver_name.as_deref(), Some("Surge-IPM"));
        assert_eq!(ipm_sol.devices.producer_q_reserve_up_mvar.len(), 2);
        assert_eq!(ipm_sol.devices.zone_q_reserve_up_shortfall_mvar.len(), 1);

        if let Ok(ipopt) = crate::backends::ipopt::IpoptNlpSolver::new() {
            let ipopt_rt = AcOpfRuntime::default().with_nlp_solver(Arc::new(ipopt));
            let ipopt_sol = solve_ac_opf_with_runtime(&net, &opts, &ipopt_rt)
                .expect("Ipopt should converge with zonal reactive reserves");
            let rel_err =
                (ipm_sol.total_cost - ipopt_sol.total_cost).abs() / ipopt_sol.total_cost.max(1.0);
            assert!(
                rel_err < 1e-4,
                "reactive reserves obj mismatch: ipm={:.6} vs ipopt={:.6}",
                ipm_sol.total_cost,
                ipopt_sol.total_cost
            );
            let ipm_up_tot: f64 = ipm_sol.devices.producer_q_reserve_up_mvar.iter().sum();
            let ipopt_up_tot: f64 = ipopt_sol.devices.producer_q_reserve_up_mvar.iter().sum();
            assert!(
                (ipm_up_tot - ipopt_up_tot).abs() < 0.5,
                "q_res_up total mismatch: ipm={:.3} vs ipopt={:.3}",
                ipm_up_tot,
                ipopt_up_tot
            );
        }
    }
}
