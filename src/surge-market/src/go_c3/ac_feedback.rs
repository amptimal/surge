// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! One AC operating point for the next GO-C3 commitment solve.
//! Only the DC request changes. The AC model retains its original ratings,
//! demand, reserve constraints, and freedom to redispatch.

use super::GoC3DispatchError::{self, Mismatch};
use crate::workflow::MarketWorkflow;
use std::collections::{BTreeMap, HashMap, HashSet};
use surge_dispatch::{BranchDerateProfile, BranchRef, BusLoadProfile, Formulation};
use surge_io::go_c3::{GoC3Context, GoC3Problem, GoC3Solution, GoC3TimeSeriesOutput};

// DC tracks a single active transfer. Reserve room for the larger terminal
// reactive flow. A zero derate disconnects the line in the dispatch engine,
// so keep its rating when reactive flow alone exceeds it.
fn active_fraction(rating: f64, q: f64) -> f64 {
    if q >= rating || rating <= 0. {
        return 1.;
    }
    (1. - (q / rating).powi(2)).sqrt()
}

/// Replace the generic loss estimate with measured AC losses and tighten
/// DC active transfers for measured reactive loading. Use a fresh workflow.
pub fn apply_ac_feedback(
    workflow: &mut MarketWorkflow,
    problem: &GoC3Problem,
    ctx: &GoC3Context,
    solution: &GoC3Solution,
) -> Result<(), GoC3DispatchError> {
    apply_profiles(workflow, problem, ctx, &solution.time_series_output, false)
}

/// Forecast the first commitment from the scenario's initial AC operating
/// point. Evaluate each branch once, then hold its losses and reactive
/// loading constant across the horizon. No previous solve is required.
pub fn apply_initial_ac(
    workflow: &mut MarketWorkflow,
    problem: &GoC3Problem,
    ctx: &GoC3Context,
) -> Result<(), GoC3DispatchError> {
    use surge_io::go_c3::{GoC3AcLineSolution, GoC3BusSolution, GoC3TransformerSolution};
    let network = &problem.network;
    let snapshot = GoC3TimeSeriesOutput {
        bus: network
            .bus
            .iter()
            .map(|b| GoC3BusSolution {
                uid: b.uid.clone(),
                vm: vec![b.initial_status.vm],
                va: vec![b.initial_status.va],
            })
            .collect(),
        ac_line: network
            .ac_line
            .iter()
            .map(|l| GoC3AcLineSolution {
                uid: l.uid.clone(),
                on_status: vec![l.initial_status.on_status],
            })
            .collect(),
        two_winding_transformer: network
            .two_winding_transformer
            .iter()
            .map(|b| GoC3TransformerSolution {
                uid: b.uid.clone(),
                on_status: vec![b.initial_status.on_status],
                tm: vec![b.initial_status.tm],
                ta: vec![b.initial_status.ta],
            })
            .collect(),
        ..Default::default()
    };
    apply_profiles(workflow, problem, ctx, &snapshot, true)
}

fn apply_profiles(
    workflow: &mut MarketWorkflow,
    problem: &GoC3Problem,
    ctx: &GoC3Context,
    out: &GoC3TimeSeriesOutput,
    initial: bool,
) -> Result<(), GoC3DispatchError> {
    let [uc, ed] = workflow.stages.as_mut_slice() else {
        return Err(Mismatch("feedback requires SCUC and AC SCED".into()));
    };
    let n = problem.time_series_input.general.time_periods;
    if n == 0
        || uc.request.timeline().periods != n
        || ed.request.timeline().periods != n
        || !uc.request.network().loss_factors.enabled
        || uc
            .request
            .profiles()
            .load
            .profiles
            .iter()
            .any(|p| p.values_mw.len() != n)
        || uc.request.formulation() != Formulation::Dc
        || ed.request.formulation() != Formulation::Ac
        || !uc.request.profiles().branch_derates.profiles.is_empty()
    {
        return Err(Mismatch(
            "feedback requires a fresh DC to AC workflow".into(),
        ));
    }
    let net = uc.model.network();
    let samples = if initial { 1 } else { n };
    let mut buses = HashMap::new();
    for b in &out.bus {
        let Some(&id) = ctx.bus_uid_to_number.get(&b.uid) else {
            return Err(Mismatch(format!("unknown feedback bus {}", b.uid)));
        };
        if b.vm.len() != samples
            || b.va.len() != samples
            || b.vm.iter().any(|v| !v.is_finite() || *v <= 0.)
            || b.va.iter().any(|v| !v.is_finite())
            || buses.insert(id, b).is_some()
        {
            return Err(Mismatch(format!("invalid AC feedback at {}", b.uid)));
        }
    }
    if buses.len() != problem.network.bus.len()
        || out.ac_line.len() != problem.network.ac_line.len()
        || out.two_winding_transformer.len() != problem.network.two_winding_transformer.len()
    {
        return Err(Mismatch("incomplete AC feedback".into()));
    }
    let mut loads: BTreeMap<_, _> = uc
        .request
        .profiles()
        .load
        .profiles
        .iter()
        .map(|p| (p.bus_number, p.values_mw.clone()))
        .collect();
    let mut derates = Vec::new();
    let mut seen = HashSet::new();
    let mut total = vec![0.; n];
    for (uid, status, taps) in out
        .ac_line
        .iter()
        .map(|l| (&l.uid, &l.on_status, None))
        .chain(
            out.two_winding_transformer
                .iter()
                .map(|b| (&b.uid, &b.on_status, Some((&b.tm, &b.ta)))),
        )
    {
        let Some(&i) = ctx.branch_local_index_by_uid.get(uid) else {
            return Err(Mismatch(format!("unknown feedback branch {uid}")));
        };
        if !seen.insert(i)
            || status.len() != samples
            || (i >= problem.network.ac_line.len()) != taps.is_some()
            || taps.is_some_and(|(m, a)| m.len() != samples || a.len() != samples)
        {
            return Err(Mismatch(format!("invalid feedback branch {uid}")));
        }
        let mut br = net
            .branches
            .get(i)
            .ok_or_else(|| Mismatch(format!("missing branch {uid}")))?
            .clone();
        let (Some(from), Some(to)) = (buses.get(&br.from_bus), buses.get(&br.to_bus)) else {
            return Err(Mismatch(format!("missing endpoints for {uid}")));
        };
        let mut factors = vec![1.; n];
        for t in 0..samples {
            if status[t] == 0 {
                continue;
            }
            if status[t] != 1 {
                return Err(Mismatch(format!("invalid status on {uid}")));
            }
            if let Some((m, a)) = taps {
                if m[t] <= 0. || !m[t].is_finite() || !a[t].is_finite() {
                    return Err(Mismatch(format!("invalid transformer tap on {uid}")));
                }
                br.tap = m[t];
                br.phase_shift_rad = a[t];
            }
            let flow = br.power_flows_pu(from.vm[t], to.vm[t], from.va[t] - to.va[t], 1e-20);
            let loss = (flow.p_from_pu + flow.p_to_pu) * net.base_mva;
            let q = flow.q_from_pu.abs().max(flow.q_to_pu.abs()) * net.base_mva;
            if !loss.is_finite() || !q.is_finite() {
                return Err(Mismatch(format!("nonfinite flow on {uid}")));
            }
            // Half to each endpoint makes the DC transfer the mean of
            // the two directed AC transfers. Never add negative demand.
            let end = if initial { n } else { t + 1 };
            if loss > 0. {
                for bus in [br.from_bus, br.to_bus] {
                    let profile = loads.entry(bus).or_insert_with(|| vec![0.; n]);
                    for value in &mut profile[t..end] {
                        *value += 0.5 * loss;
                    }
                }
                for value in &mut total[t..end] {
                    *value += loss;
                }
            }
            factors[t..end].fill(active_fraction(br.rating_a_mva, q));
        }
        if factors.iter().any(|&x| x < 1.) {
            derates.push(BranchDerateProfile {
                branch: BranchRef {
                    from_bus: br.from_bus,
                    to_bus: br.to_bus,
                    circuit: br.circuit,
                },
                derate_factors: factors,
            });
        }
    }
    // Never count the same losses again in the system balance row.
    uc.request.network_mut().loss_factors.enabled = false;
    let profiles = uc.request.profiles_mut();
    profiles.load.profiles = loads
        .into_iter()
        .map(|(bus_number, values_mw)| BusLoadProfile {
            bus_number,
            values_mw,
        })
        .collect();
    if std::env::var("SURGE_AC_PROGRESS").as_deref() == Ok("1") {
        eprintln!(
            "AC commitment feedback derates={} loss_mw={total:?}",
            derates.len()
        );
    }
    profiles.branch_derates.profiles = derates;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{MarketStage, MarketStageRole};
    use surge_dispatch::{DispatchModel, DispatchRequest, DispatchTimeline};

    fn fixture() -> (MarketWorkflow, GoC3Problem, GoC3Context, GoC3Solution) {
        let problem: GoC3Problem = serde_json::from_value(serde_json::json!({
            "network": {
                "general": {"base_norm_mva": 100.0},
                "bus": [{"uid": "a"}, {"uid":"b"}],
                "simple_dispatchable_device": [{"uid":"g","bus":"a","device_type":"producer",
                    "initial_status":{"on_status":1,"p":0.1}}],
                "ac_line": [{"uid":"l","fr_bus":"a","to_bus":"b","r":0.1,"x":0.1,
                    "mva_ub_nom":1.0,"initial_status":{"on_status":1}}]
            },
            "time_series_input":{"general":{"time_periods":2,"interval_duration":[0.25,1.0]}},
            "reliability":{}
        }))
        .unwrap();
        let solution = serde_json::from_value(serde_json::json!({"time_series_output":{
            "bus":[{"uid":"b","va":[0.,0.],"vm":[0.9,0.9]},
                   {"uid":"a","va":[0.,0.],"vm":[1.,1.]}],
            "ac_line":[{"uid":"l","on_status":[1,0]}]
        }}))
        .unwrap();
        let (net, ctx) = surge_io::go_c3::to_network(&problem).unwrap();
        let model = DispatchModel::prepare(&net).unwrap();
        let mut request = DispatchRequest::builder()
            .formulation(Formulation::Dc)
            .timeline(DispatchTimeline {
                periods: 2,
                interval_hours: 1.,
                interval_hours_by_period: Vec::new(),
            })
            .add_load_profile(ctx.bus_uid_to_number["a"], vec![10., 15.])
            .build();
        request.network_mut().loss_factors.enabled = true;
        let mut ac = request.clone();
        ac.set_formulation(Formulation::Ac);
        let workflow = MarketWorkflow::new(vec![
            MarketStage::new(
                "scuc",
                MarketStageRole::UnitCommitment,
                model.clone(),
                request,
            ),
            MarketStage::new("sced", MarketStageRole::EconomicDispatch, model, ac),
        ]);
        (workflow, problem, ctx, solution)
    }

    #[test]
    fn initial_ac_repeats_one_snapshot_without_modifying_ac_dispatch() {
        let (mut wf, mut problem, ctx, _) = fixture();
        problem.network.bus[0].initial_status.vm = 1.;
        problem.network.bus[1].initial_status.vm = 0.9;
        let ac = serde_json::to_value(&wf.stages[1].request).unwrap();
        apply_initial_ac(&mut wf, &problem, &ctx).unwrap();
        let dc = &wf.stages[0].request;
        assert!(!dc.network().loss_factors.enabled);
        for (id, expected) in [("a", [12.5, 17.5]), ("b", [2.5, 2.5])] {
            let load = dc
                .profiles()
                .load
                .profiles
                .iter()
                .find(|l| l.bus_number == ctx.bus_uid_to_number[id])
                .unwrap();
            assert_eq!(load.values_mw.len(), expected.len());
            for (got, want) in load.values_mw.iter().zip(expected) {
                assert!((got - want).abs() < 1e-10);
            }
        }
        let factors = &dc.profiles().branch_derates.profiles[0].derate_factors;
        assert_eq!(factors.len(), 2);
        assert!(factors.iter().all(|&f| (f - 0.75_f64.sqrt()).abs() < 1e-10));
        assert_eq!(serde_json::to_value(&wf.stages[1].request).unwrap(), ac);
    }

    #[test]
    fn dc_only_loss_and_thermal_feedback_preserves_open_period_and_ac() {
        let (mut wf, p, c, s) = fixture();
        let original = serde_json::to_value(&wf.stages[1].request).unwrap();
        apply_ac_feedback(&mut wf, &p, &c, &s).unwrap();
        let dc = &wf.stages[0].request;
        assert!(!dc.network().loss_factors.enabled);
        // g=5 pu, voltage difference 0.1 pu, loss 5 MW. No dt factor.
        let loads = &dc.profiles().load.profiles;
        assert_eq!(loads.len(), 2);
        for (id, expected) in [("a", [12.5, 15.]), ("b", [2.5, 0.])] {
            let load = loads
                .iter()
                .find(|l| l.bus_number == c.bus_uid_to_number[id])
                .unwrap();
            for (got, want) in load.values_mw.iter().zip(expected) {
                assert!((got - want).abs() < 1e-10);
            }
        }
        let derates = &dc.profiles().branch_derates.profiles;
        assert_eq!(derates.len(), 1);
        // The two terminals absorb 50 and -45 MVAr at a 100 MVA limit.
        assert!((derates[0].derate_factors[0] - 0.75_f64.sqrt()).abs() < 1e-10);
        assert_eq!(derates[0].derate_factors[1], 1.);
        assert_eq!(
            serde_json::to_value(&wf.stages[1].request).unwrap(),
            original
        );
        assert!(apply_ac_feedback(&mut wf, &p, &c, &s).is_err());
    }

    #[test]
    fn truncated_feedback_cannot_partially_update_commitment() {
        let (mut wf, p, c, mut s) = fixture();
        let original = serde_json::to_value(&wf.stages[0].request).unwrap();
        s.time_series_output.ac_line[0].on_status.pop();
        assert!(apply_ac_feedback(&mut wf, &p, &c, &s).is_err());
        assert_eq!(
            serde_json::to_value(&wf.stages[0].request).unwrap(),
            original
        );
    }

    #[test]
    fn reactive_overload_never_requests_a_line_outage() {
        assert_eq!(active_fraction(100., 101.), 1.);
        assert_eq!(active_fraction(100., 100.), 1.);
        assert_eq!(active_fraction(0., 0.), 1.);
    }
}
