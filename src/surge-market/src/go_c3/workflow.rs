// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! GO Competition Challenge 3 canonical workflow builder — thin adapter.
//!
//! Assembles the standard two-stage market workflow for a GO C3
//! scenario:
//!
//! 1. **DC SCUC** — `GoC3Formulation::Dc` with `commitment_mode =
//!    Optimize`. Commits units and sets the energy dispatch.
//! 2. **AC SCED** — `GoC3Formulation::Ac` with `commitment_mode =
//!    FixedInitial`; the workflow executor overrides the commitment
//!    schedule with stage 1's solution at solve time.
//!
//! All the market-algorithm machinery (AC OPF presets, reactive-
//! reserve market filter, bandable-subset pinning, warm start, retry
//! ladders, feedback providers, branch-relax hook) lives in the
//! parent crate's canonical modules (`two_stage`, `ac_sced_setup`,
//! `ac_opf_presets`, `heuristics`, etc.). This file is purely the
//! GO-C3 field-mapping + preset-selection layer.

use std::collections::HashSet;

use surge_dispatch::{
    CommitmentPolicy, CommitmentSchedule, DispatchModel, DispatchRequest, Formulation,
    IntervalCoupling, ResourcePeriodCommitment,
};
use surge_io::go_c3::{
    GoC3AcReconcileMode, GoC3CommitmentMode, GoC3Context, GoC3Formulation, GoC3Policy, GoC3Problem,
    apply_hvdc_reactive_terminals,
};
use surge_network::Network;

use crate::ac_sced_setup::{AcScedSetupInputs, build_ac_sced_setup};
use crate::canonical_workflow::{
    CANONICAL_ED_STAGE_ID, CANONICAL_UC_STAGE_ID, CanonicalWorkflowOptions,
};
use crate::heuristics::{
    select_bandable_producers, select_reactive_support_pin_generators, select_widest_q_anchors,
};
use crate::two_stage::{EconomicDispatchPreset, StageInputs, build_two_stage_workflow};
use crate::workflow::{BranchRelaxFromDcSlack, DispatchPinningConfig, MarketWorkflow};
use crate::workflow::{MarketStage, MarketStageRole};
use crate::{DcReducedCostTargetTracking, LmpMarginalCostTargetTracking};

use super::GoC3DispatchError;
use super::presets::{
    apply_goc3_policy_to_ac_opf, apply_reactive_support_pin_to_request, goc3_ac_opf_options,
    goc3_bandable_criteria, goc3_classification, goc3_consumer_q_to_p_ratios,
    goc3_dispatch_pinning_bands, goc3_max_additional_bandable, goc3_peak_load,
    goc3_producer_ramp_limits, goc3_reactive_support_commitment_schedule,
    goc3_reactive_support_pin_criteria, goc3_reserve_product_ids, goc3_retry_policy,
    goc3_wide_q_anchor_criteria,
};

pub use crate::heuristics::promote_q_capable_generators_to_pv;

/// Build the canonical GO C3 two-stage market workflow.
///
/// The DC SCUC and AC SCED stages run on *different* networks: stage 1
/// uses the raw network (no synthetic HVDC reactive-support gens);
/// stage 2 uses a network with those synthetics layered on. Sharing
/// one network would force the DC LP to allocate vars for generators
/// it doesn't model and can nudge commitment off Python-orchestration
/// parity. The context is shared — mutated to AC mode so it carries
/// the synthetic resource mappings the exporter and AC SCED setup
/// depend on.
pub fn build_canonical_workflow(
    problem: &GoC3Problem,
    context: &mut GoC3Context,
    policy: &GoC3Policy,
    network: &mut Network,
    options: CanonicalWorkflowOptions,
) -> Result<MarketWorkflow, GoC3DispatchError> {
    // ── Network preparation ──────────────────────────────────────────
    let mut dc_network = network.clone();
    promote_q_capable_generators_to_pv(&mut dc_network);

    if policy.ac_reconcile_mode == GoC3AcReconcileMode::DcDispatch {
        return build_dc_sced_workflow(problem, context, policy, network, dc_network, options);
    }

    let mut ac_network = dc_network.clone();
    if context.internal_support_commitment_schedule.is_empty() {
        let mut ac_policy = policy.clone();
        ac_policy.formulation = GoC3Formulation::Ac;
        apply_hvdc_reactive_terminals(&mut ac_network, context, problem, &ac_policy).map_err(
            |err| GoC3DispatchError::Export(format!("apply_hvdc_reactive_terminals: {err}")),
        )?;
    }
    // Propagate PV + synthetics back onto the caller's network so
    // downstream tooling sees the post-mutation state.
    *network = ac_network.clone();

    // ── Requests ─────────────────────────────────────────────────────
    let mut uc_policy = policy.clone();
    uc_policy.formulation = GoC3Formulation::Dc;
    let mut uc_request = super::build_dispatch_request(problem, context, &uc_policy)?;
    let limits = super::transfer::injection_limits(problem);
    if policy.ac_sced_time_coupled
        && matches!(
            policy.consumer_mode,
            surge_io::go_c3::GoC3ConsumerMode::Dispatchable
        )
        && !limits.is_empty()
    {
        let alternatives = super::transfer::flexible_alternatives(problem, &limits);
        if std::env::var("SURGE_AC_PROGRESS").as_deref() == Ok("1") {
            eprintln!(
                "SCUC transfer-limited leaves={} flexible alternatives={}",
                limits.len(),
                alternatives.len()
            );
        }
        apply_pin_to_scuc_minimum_commitment(
            &mut uc_request,
            &alternatives,
            problem.time_series_input.general.time_periods,
            None,
        );
    }
    uc_request
        .profiles_mut()
        .generator_dispatch_bounds
        .scuc_injection_limits_mw = limits;
    if policy.parallel_charging_relief {
        if !policy.allow_branch_switching {
            return Err(GoC3DispatchError::Mismatch(
                "charging relief requires switching".into(),
            ));
        }
        let states = charging_relief_plan(&problem.network.ac_line, context, &dc_network, policy)?;
        uc_request
            .network_mut()
            .topology_control
            .cleared_branch_states = vec![states; problem.time_series_input.general.time_periods];
    }

    let mut ed_policy = policy.clone();
    ed_policy.formulation = GoC3Formulation::Ac;
    ed_policy.commitment_mode = GoC3CommitmentMode::FixedInitial;
    let mut ed_request = super::build_dispatch_request(problem, context, &ed_policy)?;

    // ── Canonical inputs ─────────────────────────────────────────────
    let classification = goc3_classification(context);
    let periods = problem.time_series_input.general.time_periods;

    // Reactive-support floors are SCUC-side commitment restrictions.
    // Reactive-support pins also add an AC Pg midpoint pin, and remain
    // opt-in because they can materially alter objective quality.
    let reactive_support_inputs = (policy.reactive_support_pin_factor > 0.0
        || policy.reactive_support_floor_factor > 0.0)
        .then(|| goc3_peak_load(problem, context));
    let reactive_pin_ids: HashSet<String> = if policy.reactive_support_pin_factor > 0.0 {
        let (peak_load_by_bus, peak_system_load) = reactive_support_inputs
            .as_ref()
            .expect("reactive support inputs are available");
        select_reactive_support_pin_generators(
            &ac_network,
            &classification,
            peak_load_by_bus,
            *peak_system_load,
            &goc3_reactive_support_pin_criteria(policy.reactive_support_pin_factor),
        )
        .into_iter()
        .collect()
    } else {
        HashSet::new()
    };
    let mut reactive_floor_ids: HashSet<String> = if policy.reactive_support_floor_factor > 0.0 {
        let (peak_load_by_bus, peak_system_load) = reactive_support_inputs
            .as_ref()
            .expect("reactive support inputs are available");
        select_reactive_support_pin_generators(
            &ac_network,
            &classification,
            peak_load_by_bus,
            *peak_system_load,
            &goc3_reactive_support_pin_criteria(policy.reactive_support_floor_factor),
        )
        .into_iter()
        .collect()
    } else {
        HashSet::new()
    };
    if policy.economic_charging_support {
        reactive_floor_ids.extend(super::charging::select(
            problem,
            context,
            &ac_network,
            periods,
        ));
    } else if let Some(hops) = policy.charging_support_hops {
        // The DC commitment sees no line charging. An optional recovery
        // floor keeps nearby absorbers available to the AC stage, without
        // changing their active dispatch bounds or required run times.
        let mut zone: HashSet<_> = problem
            .network
            .ac_line
            .iter()
            .filter(|l| l.initial_status.on_status != 0 && l.mva_ub_nom > 0. && l.b > l.mva_ub_nom)
            .flat_map(|l| [&l.fr_bus, &l.to_bus])
            .filter_map(|uid| context.bus_uid_to_number.get(uid).copied())
            .collect();
        for _ in 0..hops {
            let prior = zone.clone();
            for branch in ac_network.branches.iter().filter(|b| b.in_service) {
                if prior.contains(&branch.from_bus) || prior.contains(&branch.to_bus) {
                    zone.extend([branch.from_bus, branch.to_bus]);
                }
            }
            if zone.len() == prior.len() {
                break;
            }
        }
        let candidates: HashSet<_> = ac_network
            .generators
            .iter()
            .filter(|g| g.in_service && zone.contains(&g.bus) && g.qmin < -1e-9 && g.pmax > 0.)
            .map(|g| g.id.as_str())
            .collect();
        for ts in &problem.time_series_input.simple_dispatchable_device {
            if candidates.contains(ts.uid.as_str()) && ts.on_status_ub.iter().all(|u| *u == 1.) {
                reactive_floor_ids.insert(ts.uid.clone());
            }
        }
    }
    apply_pin_to_scuc_minimum_commitment(
        &mut uc_request,
        &reactive_pin_ids,
        periods,
        policy.reactive_support_pin_periods.as_deref(),
    );
    apply_pin_to_scuc_minimum_commitment(
        &mut uc_request,
        &reactive_floor_ids,
        periods,
        policy.reactive_support_floor_periods.as_deref(),
    );
    apply_reactive_support_pin_to_request(
        &mut ed_request,
        &reactive_pin_ids,
        policy.reactive_support_pin_periods.as_deref(),
    );

    // AC OPF options — canonical GO-C3 preset plus policy overrides.
    let mut ac_opf_options =
        goc3_ac_opf_options(problem, policy.sced_bus_balance_safety_multiplier);
    let reclear = policy.ac_sced_time_coupled
        && matches!(
            policy.consumer_mode,
            surge_io::go_c3::GoC3ConsumerMode::Dispatchable
        )
        && !problem.network.active_zonal_reserve.is_empty();
    if reclear {
        ac_opf_options.active_reserves = Some(std::sync::Arc::new(
            super::reserves::ac_reserve_market(problem, &ac_network, context, &ed_request)?,
        ));
    }
    if policy.ac_sced_time_coupled {
        // Independent OPFs choose only controls unlocked by the input.
        // RoundAndCheck freezes the selected settings before constructing
        // the joint admittance matrices, thermal rows and outage screen.
        for tr in &problem.network.two_winding_transformer {
            let init = &tr.initial_status;
            let taps = (tr.tm_ub.unwrap_or(init.tm) - tr.tm_lb.unwrap_or(init.tm)).abs() > 1e-9;
            let phase = (tr.ta_ub.unwrap_or(init.ta) - tr.ta_lb.unwrap_or(init.ta)).abs() > 1e-9;
            ac_opf_options.optimize_taps |= taps;
            ac_opf_options.optimize_phase_shifters |= phase;
        }
        // The workflow preset replaces request options. Restore the case's
        // per-MVA thermal price before applying any explicit disable flag.
        if let Some(vio) = &problem.network.violation_cost {
            ac_opf_options.thermal_limit_slack_penalty_per_mva = vio.s_vio_cost
                / problem.network.general.base_norm_mva
                * policy.sced_thermal_penalty_multiplier;
        }
        if !policy.disable_flowgates && policy.scuc_security_max_iterations > 0 {
            ac_opf_options.branch_outages = problem
                .reliability
                .contingency
                .iter()
                .filter_map(|c| match c.components.as_slice() {
                    [uid] => context.branch_local_index_by_uid.get(uid).copied(),
                    _ => None,
                })
                .collect();
        }
        // The default budget is per network snapshot. A joint iteration
        // evaluates every snapshot. Keep explicit time limits authoritative.
        ac_opf_options.time_limit_secs = ac_opf_options
            .time_limit_secs
            .map(|s| (s * periods as f64).min(600.0));
        // Exact P/Q balance avoids the ill-conditioning of thousands of
        // high-penalty artificial injections in the joint KKT system.
        ac_opf_options.bus_active_power_balance_slack_penalty_per_mw = 0.;
        ac_opf_options.bus_reactive_power_balance_slack_penalty_per_mvar =
            if policy.ac_sced_price_q_imbalance {
                let base = problem.network.general.base_norm_mva;
                problem
                    .network
                    .violation_cost
                    .as_ref()
                    .map_or(0., |v| v.q_bus_vio_cost / base)
            } else {
                0.
            };
    }
    apply_goc3_policy_to_ac_opf(&mut ac_opf_options, policy);

    // Bandable producers (GO-C3-tuned size thresholds).
    let bandable_ids = select_bandable_producers(
        &ac_network,
        &classification,
        &goc3_bandable_criteria(goc3_max_additional_bandable(ac_network.buses.len())),
    );

    // Anchors (wide-Q producers) + reactive-pin overlap for dispatch pinning.
    let anchor_ids = select_widest_q_anchors(
        &ac_network,
        &classification,
        &goc3_wide_q_anchor_criteria(5),
    );
    let mut anchor_set: HashSet<String> = anchor_ids.into_iter().collect();
    for rid in &reactive_pin_ids {
        anchor_set.insert(rid.clone());
    }
    for rid in &reactive_floor_ids {
        anchor_set.insert(rid.clone());
    }

    // AC SCED setup — commitment augmentation (reactive support + pins).
    let commitment_augmentation =
        goc3_reactive_support_commitment_schedule(problem, context, periods);

    let ac_sced_setup = build_ac_sced_setup(AcScedSetupInputs {
        source_stage_id: CANONICAL_UC_STAGE_ID.to_string(),
        classification,
        bandable_producer_resource_ids: bandable_ids,
        reserve_product_ids: goc3_reserve_product_ids(),
        producer_ramp_limits_mw_per_hr: goc3_producer_ramp_limits(problem, context),
        bus_uid_to_number: context.bus_uid_to_number.clone(),
        consumer_q_to_p_ratios: goc3_consumer_q_to_p_ratios(problem),
        commitment_augmentation,
        pinning_bands: {
            let mut bands = goc3_dispatch_pinning_bands();
            if reclear {
                bands.apply_reserve_shrink = false;
            }
            bands
        },
    });

    // Retry policy: canonical 3-rung + canonical target-tracking feedback.
    let retry_policy = goc3_retry_policy(&ac_opf_options)
        .with_feedback(std::sync::Arc::new(DcReducedCostTargetTracking::default()))
        .with_feedback(std::sync::Arc::new(
            LmpMarginalCostTargetTracking::for_go_c3(problem, context),
        ));

    // Dispatch pinning: wide pre-pin that collapses to physical envelope
    // (via clip), with explicit anchor set so the retry grid's last-
    // ditch rung retains full flexibility on those generators.
    let dispatch_pinning = DispatchPinningConfig {
        source_stage_id: CANONICAL_UC_STAGE_ID.to_string(),
        band_fraction: 1.0e6,
        band_floor_mw: 1.0e9,
        band_cap_mw: 1.0e9,
        anchor_resource_ids: anchor_set,
    };

    // Branch thermal relaxation hook (opt-in via policy).
    let branch_relax =
        policy
            .relax_sced_branch_limits_to_dc_slack
            .then(|| BranchRelaxFromDcSlack {
                source_stage_id: CANONICAL_UC_STAGE_ID.to_string(),
                margin_mva: policy.sced_branch_relax_margin_mva,
            });

    // ── Assemble via canonical two-stage builder ─────────────────────
    let mut workflow = build_two_stage_workflow(
        StageInputs {
            network: dc_network,
            request: uc_request,
            options: options.uc_options.clone(),
        },
        StageInputs {
            network: ac_network,
            request: ed_request,
            options: options.ed_options,
        },
        EconomicDispatchPreset {
            ac_opf_options,
            ac_sced_setup,
            retry_policy,
            dispatch_pinning,
            branch_relax_from_dc_slack: branch_relax,
            ac_relax_committed_pmin_to_zero: policy.ac_relax_committed_pmin_to_zero,
            ac_sced_period_concurrency: policy.ac_sced_period_concurrency,
        },
    )
    .map_err(|err| GoC3DispatchError::Export(err.to_string()))?;
    if policy.ac_sced_time_coupled {
        // The independent refinement ladder adds artificial DC target
        // costs and bands. Retain only the physical handoff in joint mode.
        let stage = &mut workflow.stages[1];
        stage.retry_policy = None;
        stage.dispatch_pinning = None;
    }
    Ok(workflow)
}

fn apply_pin_to_scuc_minimum_commitment(
    request: &mut DispatchRequest,
    pin_ids: &HashSet<String>,
    periods: usize,
    pin_periods: Option<&[usize]>,
) {
    if pin_ids.is_empty() || periods == 0 {
        return;
    }
    let mut period_floor = vec![false; periods];
    match pin_periods {
        Some(indices) if !indices.is_empty() => {
            for &idx in indices {
                if idx < periods {
                    period_floor[idx] = true;
                }
            }
        }
        _ => period_floor.fill(true),
    }
    if !period_floor.iter().any(|&enabled| enabled) {
        return;
    }
    let pin_floors = pin_ids
        .iter()
        .map(|resource_id| ResourcePeriodCommitment {
            resource_id: resource_id.clone(),
            periods: period_floor.clone(),
        })
        .collect::<Vec<_>>();

    let commitment = request.commitment().clone();
    let commitment = match commitment {
        CommitmentPolicy::Optimize(options) => CommitmentPolicy::Additional {
            minimum_commitment: pin_floors,
            options,
        },
        CommitmentPolicy::Additional {
            mut minimum_commitment,
            options,
        } => {
            merge_minimum_commitment_floors(&mut minimum_commitment, pin_floors);
            CommitmentPolicy::Additional {
                minimum_commitment,
                options,
            }
        }
        other => other,
    };
    request.set_commitment(commitment);
}

fn merge_minimum_commitment_floors(
    existing: &mut Vec<ResourcePeriodCommitment>,
    additions: Vec<ResourcePeriodCommitment>,
) {
    for addition in additions {
        if let Some(current) = existing
            .iter_mut()
            .find(|floor| floor.resource_id == addition.resource_id)
        {
            let n = current.periods.len().max(addition.periods.len());
            current.periods.resize(n, false);
            for (idx, value) in addition.periods.into_iter().enumerate() {
                current.periods[idx] |= value;
            }
        } else {
            existing.push(addition);
        }
    }
}

fn build_dc_sced_workflow(
    problem: &GoC3Problem,
    context: &mut GoC3Context,
    policy: &GoC3Policy,
    network: &mut Network,
    dc_network: Network,
    options: CanonicalWorkflowOptions,
) -> Result<MarketWorkflow, GoC3DispatchError> {
    // Propagate the DC-prepared network back onto the caller so
    // downstream metadata sees the same topology the stages solve.
    *network = dc_network.clone();

    let mut uc_policy = policy.clone();
    uc_policy.formulation = GoC3Formulation::Dc;
    let uc_request = super::build_dispatch_request(problem, context, &uc_policy)?;

    let mut ed_policy = policy.clone();
    ed_policy.formulation = GoC3Formulation::Dc;
    ed_policy.commitment_mode = GoC3CommitmentMode::FixedInitial;
    let mut ed_request = super::build_dispatch_request(problem, context, &ed_policy)?;
    ed_request.set_formulation(Formulation::Dc);
    ed_request.set_coupling(IntervalCoupling::PeriodByPeriod);
    ed_request.set_commitment(CommitmentPolicy::Fixed(CommitmentSchedule {
        resources: Vec::new(),
    }));
    // The SCUC stage may carry iterative N-1 security screening, but
    // request validation only permits that on DC time-coupled solves.
    // The downstream DC SCED is a sequential economic dispatch pass:
    // reserve co-optimization remains active, while security feedback
    // stays with the commitment solve.
    ed_request.network_mut().security = None;

    let uc_model = DispatchModel::prepare(&dc_network).map_err(|err| {
        GoC3DispatchError::Export(format!(
            "DispatchModel::prepare failed for stage '{CANONICAL_UC_STAGE_ID}': {err}"
        ))
    })?;
    let ed_model = DispatchModel::prepare(&dc_network).map_err(|err| {
        GoC3DispatchError::Export(format!(
            "DispatchModel::prepare failed for stage '{CANONICAL_ED_STAGE_ID}': {err}"
        ))
    })?;

    let uc_stage = MarketStage::new(
        CANONICAL_UC_STAGE_ID,
        MarketStageRole::UnitCommitment,
        uc_model,
        uc_request,
    )
    .with_options(options.uc_options);

    let ed_stage = MarketStage::new(
        CANONICAL_ED_STAGE_ID,
        MarketStageRole::EconomicDispatch,
        ed_model,
        ed_request,
    )
    .derived_from(CANONICAL_UC_STAGE_ID)
    .commitment_from(CANONICAL_UC_STAGE_ID)
    .with_options(options.ed_options);

    Ok(MarketWorkflow::new(vec![uc_stage, ed_stage]))
}

/// Candidate for a DC commitment whose AC dispatch is infeasible due to
/// excessive charging. Open one heavily charging parallel line, keeping a
/// second in service. Do not edit the initial status or omit transition cost.
fn charging_relief_plan(
    lines: &[surge_io::go_c3::GoC3AcLine],
    context: &GoC3Context,
    network: &Network,
    policy: &GoC3Policy,
) -> Result<Vec<bool>, GoC3DispatchError> {
    let mut states: Vec<_> = network.branches.iter().map(|b| b.in_service).collect();

    let mut pairs = std::collections::HashMap::new();
    for line in lines.iter().filter(|l| l.initial_status.on_status != 0) {
        let mut pair = [&line.fr_bus, &line.to_bus];
        pair.sort();
        *pairs.entry(pair).or_insert(0usize) += 1;
    }
    let candidate = lines
        .iter()
        .filter_map(|l| {
            let mut pair = [&l.fr_bus, &l.to_bus];
            pair.sort();
            let j = *context.branch_local_index_by_uid.get(&l.uid)?;
            // Charging at nominal voltage on both ends, relative to rating.
            (states.get(j).copied()?
                && pairs.get(&pair).copied().unwrap_or(0) >= 2
                && policy.is_branch_switchable(&l.uid)
                && network.branches[j].is_switchable()
                && l.mva_ub_nom > 0.
                && l.b > l.mva_ub_nom)
                .then_some((j, l.b / l.mva_ub_nom))
        })
        .max_by(|a, b| a.1.total_cmp(&b.1));
    let (j, _) = candidate.ok_or_else(|| {
        GoC3DispatchError::Mismatch("no switchable high-charging parallel circuit".into())
    })?;
    states[j] = false;
    Ok(states)
}

#[cfg(test)]
mod charging_tests {
    use super::*;
    use surge_network::network::Branch;

    #[test]
    fn relief_preserves_a_live_path_and_respects_switching_permissions() {
        let mut net = Network::new("parallel");
        let mut context = GoC3Context::default();
        let mut lines = Vec::new();
        for (j, (a, b, charging, online)) in [
            (1, 2, 2.0, true),
            (2, 1, 2.5, true),
            (2, 3, 4.0, true),
            (2, 3, 5.0, false),
        ]
        .into_iter()
        .enumerate()
        {
            let uid = format!("line{j}");
            context.branch_local_index_by_uid.insert(uid.clone(), j);
            let mut branch = Branch::new_line(a, b, 0.01, 0.1, charging);
            branch.cost_shutdown = 1.;
            branch.in_service = online;
            net.branches.push(branch);
            lines.push(
                serde_json::from_value(serde_json::json!({
                    "uid":uid, "fr_bus":a.to_string(), "to_bus":b.to_string(),
                    "b":charging,"mva_ub_nom":1., "initial_status":{"on_status":i32::from(online)}
                }))
                .unwrap(),
            );
        }
        let mut policy = GoC3Policy::default();
        assert!(charging_relief_plan(&lines, &context, &net, &policy).is_err());
        policy.allow_branch_switching = true;
        assert_eq!(
            charging_relief_plan(&lines, &context, &net, &policy).unwrap(),
            [true, false, true, false]
        );
        policy.switchable_branch_uids = Some(["line0".to_owned()].into_iter().collect());
        assert_eq!(
            charging_relief_plan(&lines, &context, &net, &policy).unwrap(),
            [false, true, true, false]
        );
        assert!(net.branches[0].in_service && net.branches[1].in_service);
        lines[0].b = 0.01;
        assert!(charging_relief_plan(&lines, &context, &net, &policy).is_err());
    }
}
