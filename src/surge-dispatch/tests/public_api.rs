// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Public-API integration tests for `surge-dispatch`.
//!
//! These tests exercise the crate strictly through its public exports
//! (`DispatchModel`, `DispatchRequest`, `solve_dispatch`,
//! `solve_dispatch_with_options`, and JSON serialization round-trips).

use surge_dispatch::{
    CommitmentOptions, DispatchError, DispatchModel, DispatchRequest, DispatchSolveOptions,
    DispatchTimeline, Formulation, IntervalCoupling, ResourcePeriodDetail, solve_dispatch,
    solve_dispatch_with_options,
};
use surge_network::Network;
use surge_network::market::CostCurve;
use surge_network::network::{Branch, Bus, BusType, Generator, Load};

fn three_bus_network() -> Network {
    let mut net = Network::new("public-api-3bus");
    net.base_mva = 100.0;
    net.buses.extend([
        Bus::new(1, BusType::Slack, 230.0),
        Bus::new(2, BusType::PV, 230.0),
        Bus::new(3, BusType::PQ, 230.0),
    ]);

    // Cheap baseload unit at bus 1: $20/MWh, [20, 100] MW
    let mut g1 = Generator::with_id("g1", 1, 50.0, 1.0);
    g1.pmin = 20.0;
    g1.pmax = 100.0;
    g1.qmin = -50.0;
    g1.qmax = 50.0;
    g1.cost = Some(CostCurve::Polynomial {
        startup: 100.0,
        shutdown: 0.0,
        coeffs: vec![20.0, 0.0],
    });

    // Expensive peaker at bus 2: $60/MWh, [10, 100] MW
    // Startup ($50) is much less than running at pmin=10 MW against $20/MWh baseload ($400/h),
    // so SCUC economically keeps g2 offline during off-peak periods and commits it at peak.
    let mut g2 = Generator::with_id("g2", 2, 0.0, 1.0);
    g2.pmin = 10.0;
    g2.pmax = 100.0;
    g2.qmin = -50.0;
    g2.qmax = 50.0;
    g2.cost = Some(CostCurve::Polynomial {
        startup: 50.0,
        shutdown: 0.0,
        coeffs: vec![60.0, 0.0],
    });

    net.generators.extend([g1, g2]);
    net.loads.push(Load::new(3, 80.0, 10.0));

    let mut b12 = Branch::new_line(1, 2, 0.01, 0.10, 0.0);
    b12.rating_a_mva = 200.0;
    let mut b23 = Branch::new_line(2, 3, 0.01, 0.10, 0.0);
    b23.rating_a_mva = 200.0;
    let mut b13 = Branch::new_line(1, 3, 0.01, 0.12, 0.0);
    b13.rating_a_mva = 200.0;
    net.branches.extend([b12, b23, b13]);

    net
}

#[test]
fn dc_period_by_period_all_committed_clears_merit_order() {
    let net = three_bus_network();
    let model = DispatchModel::prepare(&net).expect("prepare model");

    let request = DispatchRequest::builder()
        .dc()
        .period_by_period()
        .all_committed()
        .timeline(DispatchTimeline::hourly(2))
        .add_load_profile(3, vec![80.0, 130.0])
        .build();

    model
        .validate_request(&request)
        .expect("request should validate");

    let solution = solve_dispatch(&model, &request).expect("DC period-by-period should solve");
    assert_eq!(solution.study().periods, 2);
    assert_eq!(solution.study().formulation, Formulation::Dc);
    assert_eq!(solution.study().coupling, IntervalCoupling::PeriodByPeriod);

    // Period 0 (80 MW load, both units online with pmin 20 and 10):
    // cheap g1 supplies 70 MW, expensive g2 sits at its 10 MW floor; marginal LMP is $20/MWh.
    let p0 = &solution.periods()[0];
    let g1_p0 = p0
        .resource_results()
        .iter()
        .find(|r| r.resource_id == "g1")
        .expect("g1 result")
        .power_mw;
    let g2_p0 = p0
        .resource_results()
        .iter()
        .find(|r| r.resource_id == "g2")
        .expect("g2 result")
        .power_mw;
    assert!(
        (g1_p0 - 70.0).abs() < 1e-3,
        "expected g1=70 MW, got {g1_p0}"
    );
    assert!(
        (g2_p0 - 10.0).abs() < 1e-3,
        "expected g2=10 MW, got {g2_p0}"
    );
    assert!(
        (p0.bus_results()[2].lmp - 20.0).abs() < 1e-3,
        "expected LMP=$20/MWh at bus 3 in period 0, got {}",
        p0.bus_results()[2].lmp
    );

    // Period 1 (130 MW load): g1 maxes at 100 MW, g2 dispatches 30 MW; marginal LMP is $60/MWh.
    let p1 = &solution.periods()[1];
    let g1_p1 = p1
        .resource_results()
        .iter()
        .find(|r| r.resource_id == "g1")
        .expect("g1 result")
        .power_mw;
    let g2_p1 = p1
        .resource_results()
        .iter()
        .find(|r| r.resource_id == "g2")
        .expect("g2 result")
        .power_mw;
    assert!(
        (g1_p1 - 100.0).abs() < 1e-3,
        "expected g1=100 MW, got {g1_p1}"
    );
    assert!(
        (g2_p1 - 30.0).abs() < 1e-3,
        "expected g2=30 MW, got {g2_p1}"
    );
    assert!(
        (p1.bus_results()[2].lmp - 60.0).abs() < 1e-3,
        "expected LMP=$60/MWh at bus 3 in period 1, got {}",
        p1.bus_results()[2].lmp
    );
}

#[test]
fn dc_time_coupled_all_committed_and_prepare_request_work() {
    let net = three_bus_network();
    let model = DispatchModel::prepare(&net).expect("prepare model");

    let request = DispatchRequest::builder()
        .dc()
        .time_coupled()
        .all_committed()
        .timeline(DispatchTimeline::hourly(3))
        .add_load_profile(3, vec![60.0, 120.0, 90.0])
        .build();

    let prepared = model
        .prepare_request(&request)
        .expect("preflight prepare_request");
    assert_eq!(prepared.request().timeline().periods, 3);

    let solution = solve_dispatch_with_options(&model, &request, &DispatchSolveOptions::default())
        .expect("DC time-coupled should solve");
    assert_eq!(solution.study().coupling, IntervalCoupling::TimeCoupled);
    assert_eq!(solution.periods().len(), 3);

    for (t, expected_load) in [60.0, 120.0, 90.0].into_iter().enumerate() {
        let total_gen: f64 = solution.periods()[t]
            .resource_results()
            .iter()
            .map(|r| r.power_mw)
            .sum();
        assert!(
            (total_gen - expected_load).abs() < 1e-3,
            "period {t}: total gen {total_gen} != load {expected_load}"
        );
    }
}

#[test]
fn dc_time_coupled_optimize_commitment_commits_peaker_only_at_peak() {
    let net = three_bus_network();
    let model = DispatchModel::prepare(&net).expect("prepare model");

    let request = DispatchRequest::builder()
        .dc()
        .time_coupled()
        .optimize_commitment(CommitmentOptions::default())
        .timeline(DispatchTimeline::hourly(3))
        .add_load_profile(3, vec![60.0, 130.0, 60.0])
        .build();

    let solution = solve_dispatch(&model, &request).expect("DC SCUC should solve");
    assert_eq!(solution.periods().len(), 3);

    let commitment_of = |period_idx: usize, id: &str| -> bool {
        let res = solution.periods()[period_idx]
            .resource_results()
            .iter()
            .find(|r| r.resource_id == id)
            .expect("resource result");
        match &res.detail {
            ResourcePeriodDetail::Generator(g) => g.commitment.expect("commitment status"),
            other => panic!("expected generator detail, got {other:?}"),
        }
    };

    // Baseload g1 should be committed across all three periods; peaker g2 is
    // off in period 0 (60 MW <= 100 MW), on at the 130 MW peak in period 1,
    // and shut down again in period 2 (60 MW).
    for t in 0..3 {
        assert!(commitment_of(t, "g1"), "g1 should be online in period {t}");
    }
    assert!(!commitment_of(0, "g2"), "g2 should be offline in period 0");
    assert!(commitment_of(1, "g2"), "g2 should be online in period 1");
    assert!(!commitment_of(2, "g2"), "g2 should be offline in period 2");
}

#[test]
fn dispatch_request_json_round_trip_produces_identical_solution() {
    let net = three_bus_network();
    let model = DispatchModel::prepare(&net).expect("prepare model");

    let request = DispatchRequest::builder()
        .dc()
        .time_coupled()
        .all_committed()
        .timeline(DispatchTimeline::hourly(2))
        .add_load_profile(3, vec![75.0, 115.0])
        .build();

    let json = serde_json::to_string(&request).expect("serialize DispatchRequest");
    let round_tripped: DispatchRequest =
        serde_json::from_str(&json).expect("deserialize DispatchRequest");

    let sol_orig = solve_dispatch(&model, &request).expect("solve original");
    let sol_rt = solve_dispatch(&model, &round_tripped).expect("solve round-tripped");

    assert!(
        (sol_orig.summary().total_cost - sol_rt.summary().total_cost).abs() < 1e-6,
        "round-tripped request total cost diverged: {} vs {}",
        sol_orig.summary().total_cost,
        sol_rt.summary().total_cost
    );
}

#[test]
fn invalid_load_profile_length_rejected_by_validation() {
    let net = three_bus_network();
    let model = DispatchModel::prepare(&net).expect("prepare model");

    let bad_request = DispatchRequest::builder()
        .dc()
        .period_by_period()
        .all_committed()
        .timeline(DispatchTimeline::hourly(3))
        .add_load_profile(3, vec![80.0, 90.0]) // mismatched length: 2 != 3
        .build();

    let err = model
        .validate_request(&bad_request)
        .expect_err("mismatched load profile length must fail validation");
    assert!(
        matches!(err, DispatchError::InvalidInput(_)),
        "expected DispatchError::InvalidInput, got {err:?}"
    );
}
