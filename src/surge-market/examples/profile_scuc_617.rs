// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Profile the native GO C3 workflow through the SCUC stage. The default
//! case is the original 617-bus D1 scenario 002. Set SURGE_LP_SOLVER to
//! select the backend. Optional arguments are CASE.json [SECONDS [REL_GAP]].
//! Prefix with --network to enforce bus balance, --warm-start for the GO
//! start pipeline and --pricing for the fixed-commitment pricing solve.
//! SECONDS limits each commitment solve. Security rounds and pricing
//! can make the full stage take longer.
//! Timings go to stderr and the final SCUC summary goes to stdout as JSON.
//!
//! Usage:
//!   cargo run --profile release-dev --example profile_scuc_617 -p surge-market
//!   samply record -- target/release-dev/examples/profile_scuc_617

use anyhow::{Context, Result, ensure};
use std::path::PathBuf;
use std::time::Instant;
use surge_dispatch::DispatchSolveOptions;
use surge_opf::backends::try_default_lp_solver;

use surge_io::go_c3::{
    GoC3Policy, apply_hvdc_reactive_terminals, apply_reserves, apply_voltage_regulation,
    enrich_network,
};
use surge_io::go_c3::{load_problem, to_network_with_policy};
use surge_market::canonical_workflow::CanonicalWorkflowOptions;
use surge_market::go_c3::build_canonical_workflow;
use surge_market::solve_market_workflow_until;

fn parse_args(args: impl Iterator<Item = String>) -> Result<(PathBuf, GoC3Policy)> {
    let mut args = args.peekable();
    let mut policy = GoC3Policy::default();
    while let Some(arg) = args.next_if(|arg| arg.starts_with("--")) {
        match arg.as_str() {
            "--network" => policy.scuc_disable_bus_power_balance = false,
            "--warm-start" => policy.disable_scuc_warm_start = false,
            "--pricing" => policy.run_pricing = true,
            "--security-rounds" => {
                let rounds = args
                    .next()
                    .context("expected security round limit")?
                    .parse::<usize>()
                    .context("expected a positive security round limit")?;
                ensure!(rounds > 0, "expected a positive security round limit");
                policy.scuc_security_max_iterations = rounds;
            }
            _ => anyhow::bail!("unknown option {arg}"),
        }
    }
    let path = args.next().unwrap_or_else(|| {
        "target/benchmarks/go-c3/datasets/event4_617/D1/C3E4N00617D1/scenario_002.json".into()
    });
    if let Some(seconds) = args.next() {
        let seconds: f64 = seconds
            .parse()
            .context("expected a time limit in seconds")?;
        ensure!(
            seconds.is_finite() && seconds > 0.0,
            "expected a positive finite time limit"
        );
        policy.commitment_time_limit_secs = Some(seconds);
    }
    if let Some(gap) = args.next() {
        let gap: f64 = gap.parse().context("expected a relative MIP gap")?;
        ensure!(
            gap.is_finite() && gap >= 0.0,
            "expected a nonnegative finite relative gap"
        );
        policy.commitment_mip_rel_gap = Some(gap);
        policy.commitment_mip_gap_schedule = None;
    }
    ensure!(
        args.next().is_none(),
        "usage: profile_scuc_617 [--network] [--warm-start] [--pricing] [--security-rounds N] [CASE.json [SECONDS [REL_GAP]]]"
    );
    Ok((path.into(), policy))
}

fn main() -> Result<()> {
    let (problem_path, policy) = parse_args(std::env::args().skip(1))?;
    let solver = try_default_lp_solver().map_err(anyhow::Error::msg)?;
    let backend = solver.name();
    let options = DispatchSolveOptions {
        lp_solver: Some(solver),
        ..Default::default()
    };
    eprintln!(
        "SCUC backend={backend} case={} seconds={:?} gap={:?}",
        problem_path.display(),
        policy.commitment_time_limit_secs,
        policy.commitment_mip_rel_gap
    );
    let t0 = Instant::now();
    let problem =
        load_problem(&problem_path).with_context(|| problem_path.display().to_string())?;
    eprintln!("load_problem: {:.3}s", t0.elapsed().as_secs_f64());

    let t = Instant::now();
    let (mut network, mut context) =
        to_network_with_policy(&problem, &policy).context("to_network_with_policy")?;
    enrich_network(&mut network, &mut context, &problem, &policy).context("enrich_network")?;
    apply_reserves(&mut network, &mut context, &problem).context("apply_reserves")?;
    apply_hvdc_reactive_terminals(&mut network, &mut context, &problem, &policy)
        .context("apply_hvdc_reactive_terminals")?;
    apply_voltage_regulation(&mut network, &mut context, &problem, &policy)
        .context("apply_voltage_regulation")?;
    eprintln!("network_build: {:.3}s", t.elapsed().as_secs_f64());

    let t = Instant::now();
    let workflow = build_canonical_workflow(
        &problem,
        &mut context,
        &policy,
        &mut network,
        CanonicalWorkflowOptions::default(),
    )
    .context("build_canonical_workflow")?;
    eprintln!(
        "build_canonical_workflow: {:.3}s",
        t.elapsed().as_secs_f64()
    );

    let t = Instant::now();
    let result = solve_market_workflow_until(&workflow, "scuc", Some(&options))?;
    let stage_secs = t.elapsed().as_secs_f64();
    eprintln!("solve_scuc: {stage_secs:.3}s");
    if let Some(failure) = &result.error {
        anyhow::bail!(
            "{} failed after {stage_secs:.3}s: {}",
            failure.stage_id,
            failure.error
        );
    }
    let stage = result
        .stages
        .iter()
        .find(|s| s.stage_id == "scuc")
        .context("missing SCUC stage")?;
    let diag = stage.solution.diagnostics();
    let mip = diag.commitment_mip_trace.as_ref();
    println!(
        "{}",
        serde_json::json!({
            "backend": backend,
            "case": problem_path,
            "seconds": policy.commitment_time_limit_secs,
            "relative_gap": policy.commitment_mip_rel_gap,
            "stage_secs": stage_secs,
            "pricing_secs": diag.phase_timings.as_ref().map(|p| p.pricing_secs),
            "solve_problem_secs": diag.phase_timings.as_ref().map(|p| p.solve_problem_secs),
            "total_cost": stage.solution.summary().total_cost,
            "bus_balance": !policy.scuc_disable_bus_power_balance,
            "warm_start": !policy.disable_scuc_warm_start,
            "security_round_limit": policy.scuc_security_max_iterations,
            "pricing_requested": policy.run_pricing,
            "pricing_converged": diag.pricing_converged,
            "security": diag.security.as_ref().map(|s| serde_json::json!({
                "iterations": s.iterations,
                "pricing_deferred": s.per_iteration.iter().filter(|r| r.pricing_deferred).count(),
                "active_cuts": s.active_cuts,
                "converged": s.converged,
                "branch_violations": s.last_branch_violations,
                "hvdc_violations": s.last_hvdc_violations,
                "base_violations": s.last_base_branch_violations
            })),
            "mip": mip.map(|m| serde_json::json!({
                "status": m.terminated_by,
                "seconds": m.final_time_secs,
                "objective": m.objective,
                "bound": m.objective_bound,
                "gap": m.final_gap,
                "nodes": m.node_count,
                "rows": m.n_rows,
                "vars": m.n_vars,
                "binary": m.n_bin_vars,
                "nnz": m.n_nonzeros
            }))
        })
    );
    eprintln!(
        "scuc diagnostics: iterations={} solve_time_secs={:.3}",
        diag.iterations, diag.solve_time_secs,
    );
    if let Some(pt) = &diag.phase_timings {
        eprintln!(
            "phase_timings:\n  \
                 prepare_request={:.3}  problem_spec={:.3}  network_snapshot={:.3}  \
                 build_session={:.3}  build_model_plan={:.3}  build_problem_plan={:.3}  \
                 build_problem={:.3}  solve_problem={:.3}  pricing={:.3}  \
                 extract_solution={:.3}  attach_public_catalogs={:.3}  \
                 attach_keyed_period_views={:.3}  emit_keyed={:.3}  \
                 solve_prepared_raw_total={:.3}",
            pt.prepare_request_secs,
            pt.problem_spec_secs,
            pt.network_snapshot_secs,
            pt.build_session_secs,
            pt.build_model_plan_secs,
            pt.build_problem_plan_secs,
            pt.build_problem_secs,
            pt.solve_problem_secs,
            pt.pricing_secs,
            pt.extract_solution_secs,
            pt.attach_public_catalogs_secs,
            pt.attach_keyed_period_views_secs,
            pt.emit_keyed_secs,
            pt.solve_prepared_raw_total_secs,
        );
    }
    Ok(())
}

#[test]
fn explicit_limits_reach_commitment_policy() {
    let parse = |args: &str| parse_args(args.split_whitespace().map(str::to_owned));
    let (path, policy) = parse("--pricing --network --warm-start small.json 300 0.01").unwrap();
    assert!(
        policy.run_pricing
            && !policy.disable_scuc_warm_start
            && !policy.scuc_disable_bus_power_balance
    );
    assert_eq!(
        parse("--security-rounds 30")
            .unwrap()
            .1
            .scuc_security_max_iterations,
        30
    );
    assert!(parse("--security-rounds 0").is_err());
    assert!(parse("--security-rounds").is_err());
    assert!(parse("--network").unwrap().1.disable_scuc_warm_start);
    assert_eq!(path, PathBuf::from("small.json"));
    assert_eq!(policy.commitment_time_limit_secs, Some(300.0));
    assert_eq!(policy.commitment_mip_rel_gap, Some(0.01));
    assert_eq!(policy.commitment_mip_gap_schedule, None);
    assert!(parse("").unwrap().1.commitment_time_limit_secs.is_none());
    for args in ["--bad", "x 0", "x inf", "x 1 NaN", "x 5 -1", "x 2 0 extra"] {
        assert!(parse(args).is_err());
    }
}
