# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Canonical GO C3 market solve.

:func:`solve` takes a :class:`GoC3Problem` and a :class:`GoC3Policy`,
runs the canonical Rust workflow (SCUC → AC-SCED), and writes:

* ``{workdir}/solution.json``         — exported GO C3 solution
* ``{workdir}/workflow-result.json``  — stage-by-stage Rust workflow trace
* ``{workdir}/run-report.json``       — this function's status / timing report
* ``{workdir}/solve.log``             — Python + (optional) Rust / solver log

Nothing else. Archive rotation, downstream scoring (violation report,
load-value report), validator integration, retry heuristics, and
per-scenario path conventions are not market concerns — wrap
:func:`solve` in your own harness for those.
"""

from __future__ import annotations

import json
import logging
import time
from collections.abc import Callable
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any, Literal

from surge.market import run_market_solve

from .policy import GoC3Policy
from .problem import GoC3Problem

logger = logging.getLogger("go_c3.solve")


_SCUC_MIP_STAT_KEYS = (
    "n_vars",
    "n_bin_vars",
    "pre_fixed_bin_vars",
    "n_int_vars",
    "n_rows",
    "n_nonzeros",
    "node_count",
    "iter_count",
    "objective",
    "objective_bound",
    "final_gap",
    "final_time_secs",
    "time_limit_secs",
    "terminated_by",
)

_AC_OPF_STAT_KEYS = (
    "period_idx",
    "period_label",
    "solver_name",
    "solve_time_secs",
    "attempt_label",
    "n_vars",
    "n_constraints",
    "jac_nnz",
    "hess_nnz",
    "status_code",
    "status_label",
    "iterations",
    "objective",
    "final_primal_inf",
    "final_dual_inf",
    "final_mu",
    "converged",
)


def _effective_policy_for_problem(problem: GoC3Problem, policy: GoC3Policy) -> GoC3Policy:
    """Apply solve-time defaults that depend on problem scale and solver.

    HiGHS often needs an explicit MIP start on large / root-heavy SCUCs to
    get any incumbent before the root LP work exhausts the useful wall budget.
    Keep the cheap system-row short-horizon path unchanged, but turn the
    warm-start pipeline back on for the hard root shapes we benchmark: per-bus
    power balance, preseeded cuts, and long horizons.
    """
    if policy.lp_solver.lower() != "highs" or not policy.disable_scuc_warm_start:
        return policy
    if policy.scuc_commitment_warm_start:
        logger.info(
            "HiGHS SCUC root: keeping helper warm-start pipeline disabled "
            "because an explicit commitment start is available"
        )
        return policy
    if policy.scuc_copperplate or (policy.disable_scuc_thermal_limits and policy.disable_flowgates):
        logger.info(
            "HiGHS SCUC root: keeping helper warm-start pipeline disabled "
            "for simplified surrogate commitment solve"
        )
        return policy
    hard_root_shape = (
        not policy.scuc_disable_bus_power_balance
        or policy.scuc_security_preseed_count_per_period > 0
        or policy.scuc_security_base_preseed_count_per_period > 0
        or problem.periods >= 36
    )
    if not hard_root_shape:
        return policy
    logger.info(
        "HiGHS SCUC root: enabling warm-start pipeline for hard root shape "
        "(periods=%s, bus_power_balance=%s, preseed=%s, base_preseed=%s)",
        problem.periods,
        not policy.scuc_disable_bus_power_balance,
        policy.scuc_security_preseed_count_per_period,
        policy.scuc_security_base_preseed_count_per_period,
    )
    return replace(policy, disable_scuc_warm_start=False)


@dataclass
class _GoC3Outcome:
    """What the build callable returns, success or partial-failure."""

    workflow_result: dict | None
    exported: dict | None
    step_timings: dict[str, float]
    error: str | None
    charging_retry: dict[str, Any] | None = None


def _extract_scuc_mip_stats(workflow_result: dict | None) -> dict | None:
    if not workflow_result:
        return None
    for stage in workflow_result.get("stages") or []:
        if stage.get("stage_id") != "scuc":
            continue
        solution = stage.get("solution") or {}
        diagnostics = solution.get("diagnostics") or {}
        trace = diagnostics.get("commitment_mip_trace")
        if not trace:
            return None
        return {key: trace.get(key) for key in _SCUC_MIP_STAT_KEYS if key in trace}
    return None


def _extract_scuc_security_report(workflow_result: dict | None) -> dict | None:
    """Per-iteration security-loop breakdown emitted by surge-dispatch.

    Returns ``None`` when the SCUC stage didn't attach security metadata
    (e.g. `security` was not configured, or an early-failure path). The
    returned dict has stable keys suitable for a run-report: ``setup_timings_secs``,
    ``per_iteration`` (list, each with ``inner_solve_secs`` / ``screen_secs`` /
    ``cut_build_secs`` / ``inner_mip_trace`` restricted to `_SCUC_MIP_STAT_KEYS`),
    and the aggregate counters (``iterations``, ``n_cuts``, ``converged`` …).
    """
    if not workflow_result:
        return None
    for stage in workflow_result.get("stages") or []:
        if stage.get("stage_id") != "scuc":
            continue
        solution = stage.get("solution") or {}
        diagnostics = solution.get("diagnostics") or {}
        security = diagnostics.get("security")
        if not security:
            return None
        per_iter_raw = security.get("per_iteration") or []
        per_iteration: list[dict[str, Any]] = []
        for entry in per_iter_raw:
            trace = entry.get("inner_mip_trace")
            trimmed_trace = (
                {key: trace.get(key) for key in _SCUC_MIP_STAT_KEYS if key in trace}
                if trace
                else None
            )
            per_iteration.append(
                {
                    "iter": entry.get("iter"),
                    "net_clone_secs": entry.get("net_clone_secs"),
                    "inner_solve_secs": entry.get("inner_solve_secs"),
                    "repair_theta_secs": entry.get("repair_theta_secs", 0.0),
                    "screen_secs": entry.get("screen_secs"),
                    "cut_build_secs": entry.get("cut_build_secs", 0.0),
                    "cut_cap": entry.get("cut_cap"),
                    "retained_branch_candidates": entry.get("retained_branch_candidates"),
                    "retained_hvdc_candidates": entry.get("retained_hvdc_candidates"),
                    "selected_branch_cuts": entry.get("selected_branch_cuts"),
                    "selected_hvdc_cuts": entry.get("selected_hvdc_cuts"),
                    "selected_cuts_by_period": entry.get("selected_cuts_by_period") or [],
                    "top_selected_branch_cuts": entry.get("top_selected_branch_cuts") or [],
                    "top_selected_hvdc_cuts": entry.get("top_selected_hvdc_cuts") or [],
                    "new_cuts": entry.get("new_cuts"),
                    "active_cuts": entry.get("active_cuts"),
                    "retired_cuts": entry.get("retired_cuts", 0),
                    "n_base_branch_violations": entry.get("n_base_branch_violations", 0),
                    "unconstrained_base_branch_violations": entry.get(
                        "n_base_branch_violations", 0
                    ),
                    "n_branch_violations": entry.get("n_branch_violations"),
                    "n_hvdc_violations": entry.get("n_hvdc_violations"),
                    "max_base_branch_violation_pu": entry.get("max_base_branch_violation_pu"),
                    "max_branch_violation_pu": entry.get("max_branch_violation_pu"),
                    "max_hvdc_violation_pu": entry.get("max_hvdc_violation_pu"),
                    "retained_base_branch_candidates": entry.get(
                        "retained_base_branch_candidates", 0
                    ),
                    "selected_base_branch_cuts": entry.get("selected_base_branch_cuts", 0),
                    "top_selected_base_branch_cuts": entry.get(
                        "top_selected_base_branch_cuts"
                    )
                    or [],
                    "inner_mip_trace": trimmed_trace,
                    # System-row loss telemetry (None on `Static` mode or
                    # per-bus path). Surfaces realized vs blended total
                    # losses per period and per-bus LF distribution stats
                    # so we can A/B `scuc_loss_treatment` settings against
                    # AC-SCED slack penalty headroom.
                    "sys_row_loss_telemetry": entry.get("sys_row_loss_telemetry"),
                }
            )
        return {
            "iterations": security.get("iterations"),
            "n_cuts": security.get("n_cuts"),
            "active_cuts": security.get("active_cuts", security.get("n_cuts")),
            "retired_cuts": security.get("retired_cuts", 0),
            "converged": security.get("converged"),
            "last_branch_violations": security.get("last_branch_violations"),
            "last_hvdc_violations": security.get("last_hvdc_violations"),
            "last_base_branch_violations": security.get("last_base_branch_violations", 0),
            "last_unconstrained_base_branch_violations": security.get(
                "last_base_branch_violations", 0
            ),
            "max_branch_violation_pu": security.get("max_branch_violation_pu"),
            "max_hvdc_violation_pu": security.get("max_hvdc_violation_pu"),
            "max_base_branch_violation_pu": security.get("max_base_branch_violation_pu"),
            "n_preseed_cuts": security.get("n_preseed_cuts", 0),
            "n_base_preseed_cuts": security.get("n_base_preseed_cuts", 0),
            "setup_timings_secs": security.get("setup_timings_secs"),
            "per_iteration": per_iteration,
        }
    return None


def _extract_scuc_model_diagnostic(workflow_result: dict | None) -> dict | None:
    """Return a compact SCUC model diagnostic for root-performance runs."""
    if not workflow_result:
        return None
    for stage in workflow_result.get("stages") or []:
        if stage.get("stage_id") != "scuc":
            continue
        solution = stage.get("solution") or {}
        diagnostics = solution.get("model_diagnostics") or []
        if not diagnostics:
            return None
        for diag in diagnostics:
            if diag.get("stage") == "scuc_commitment":
                selected = diag
                break
        else:
            selected = diagnostics[0]

        families = selected.get("constraint_families") or []
        by_rows = sorted(
            (item for item in families if isinstance(item, dict)),
            key=lambda item: item.get("n_rows") or 0,
            reverse=True,
        )
        by_shadow = sorted(
            (item for item in families if isinstance(item, dict)),
            key=lambda item: abs(item.get("max_abs_shadow_price") or 0.0),
            reverse=True,
        )
        active_penalties = selected.get("active_penalties") or []
        return {
            "stage": selected.get("stage"),
            "model_stats": selected.get("model_stats"),
            "solver_stats": selected.get("solver_stats"),
            "largest_constraint_families": by_rows[:10],
            "highest_shadow_constraint_families": by_shadow[:10],
            "top_active_penalties": active_penalties[:20],
            "n_active_penalties": len(active_penalties),
        }
    return None


def _extract_ac_opf_stats(workflow_result: dict | None) -> list[dict] | None:
    """Return per-period AC-OPF solver stats from the AC SCED stage.

    Walks ``workflow_result["stages"]`` looking for a stage whose
    ``solution.diagnostics.ac_opf_stats`` is populated. Returns a list
    of dicts (one per period) restricted to the known keys, or ``None``
    when the workflow ran no AC SCED stage or the backend didn't emit a
    trace (non-Ipopt NLP backends return ``None`` traces today).
    """
    if not workflow_result:
        return None
    for stage in workflow_result.get("stages") or []:
        solution = stage.get("solution") or {}
        diagnostics = solution.get("diagnostics") or {}
        stats = diagnostics.get("ac_opf_stats")
        if not stats:
            continue
        return [
            {key: entry.get(key) for key in _AC_OPF_STAT_KEYS if key in entry}
            for entry in stats
        ]
    return None


def _write_artifact(path: Path, payload: Any) -> None:
    """Publish complete JSON and avoid a second full-size copy of large traces."""
    data = json.dumps(payload)
    chunk = 4 * 1024 * 1024
    temp = path.with_suffix(".json.tmp")
    try:
        with temp.open("w", encoding="utf-8") as out:
            for offset in range(0, len(data), chunk):
                out.write(data[offset : offset + chunk])
            out.write("\n")
        temp.replace(path)
    finally:
        temp.unlink(missing_ok=True)


def _run_pass(
    *,
    problem: GoC3Problem,
    policy: GoC3Policy,
    go_c3_native,
    ac_feedback: Path | Literal["initial"] | None = None,
    on_export: Callable[[], None] | None = None,
) -> _GoC3Outcome:
    """One pass of the canonical workflow.

    Returns the outcome with either a populated workflow/exported pair
    (on success) or an ``error`` message (on failure).
    """
    timings: dict[str, float] = {}
    policy_dict = policy.to_dict()
    try:
        logger.info("Native solve: building canonical workflow")
        t0 = time.perf_counter()
        if ac_feedback is None:
            wf = go_c3_native.build_workflow(problem, policy_dict)
        else:
            wf = go_c3_native.build_workflow(problem, policy_dict, ac_feedback=ac_feedback)
        timings["build_workflow"] = time.perf_counter() - t0
        logger.info("Native solve: workflow stages %s", wf.stages())

        t0 = time.perf_counter()
        stop_after = "scuc" if policy.scuc_only else None
        wr = go_c3_native.solve_workflow(
            wf,
            lp_solver=policy_dict.get("lp_solver"),
            nlp_solver=policy_dict.get("nlp_solver"),
            stop_after_stage=stop_after,
        )
        timings["solve_workflow"] = time.perf_counter() - t0

        stage_err = wr.get("error") if isinstance(wr, dict) else None
        if stage_err is not None:
            msg = (
                f"stage '{stage_err['stage_id']}' ({stage_err['role']}) "
                f"failed: {stage_err['error']}"
            )
            logger.warning(
                "Native solve failed in stage '%s' (%s): %s",
                stage_err["stage_id"],
                stage_err["role"],
                stage_err["error"],
            )
            return _GoC3Outcome(
                workflow_result=wr,
                exported=None,
                step_timings=timings,
                error=msg,
            )

        if stop_after == "scuc":
            final_solution = wr["stages"][0]["solution"]
            dc_res = None
        else:
            stage_idx = (
                -1
                if policy.ac_reconcile_mode in ("ac_dispatch", "dc_dispatch")
                else 0
            )
            final_solution = wr["stages"][stage_idx]["solution"]
            dc_res = None
            if policy.ac_reconcile_mode == "ac_dispatch" and len(wr["stages"]) > 1:
                dc_res = wr["stages"][0]["solution"]

        if on_export is not None:
            on_export()
        logger.info("Native solve: exporting solution")
        t0 = time.perf_counter()
        exp = go_c3_native.export(
            problem,
            final_solution,
            dc_reserve_source=dc_res,
            allow_consumer_reserve_shedding=policy.allow_ac_consumer_reserve_shedding,
        )
        timings["export"] = time.perf_counter() - t0
        logger.info(
            "Native solve: step times (s) build_workflow=%.2f "
            "solve_workflow=%.2f export=%.2f",
            timings["build_workflow"],
            timings["solve_workflow"],
            timings["export"],
        )
        return _GoC3Outcome(
            workflow_result=wr,
            exported=exp,
            step_timings=timings,
            error=None,
        )
    except Exception as exc:  # noqa: BLE001
        logger.warning("Native solve failed: %s", exc)
        return _GoC3Outcome(
            workflow_result=None,
            exported=None,
            step_timings=timings,
            error=str(exc),
        )


def _solve_with_charging_support(*, policy: GoC3Policy, **kwargs: Any) -> _GoC3Outcome:
    """Release the optional floor once if the constrained stages fail."""
    start = time.perf_counter()
    first = _run_pass(policy=policy, **kwargs)
    if not policy.economic_charging_support or not first.error or not first.workflow_result:
        return first
    stage = first.workflow_result.get("error") or {}
    if stage.get("stage_id") not in {"scuc", "sced"}:
        return first
    # Never retry an export. Charge the first attempt to the same budget.
    elapsed = time.perf_counter() - start
    remaining = policy.commitment_time_limit_secs
    if remaining is not None:
        remaining -= elapsed
        if remaining <= 0:
            return first
    retry = replace(policy, economic_charging_support=False, commitment_time_limit_secs=remaining)
    info = {"error": first.error, "elapsed_secs": elapsed, "policy": retry.to_dict()}
    del first
    logger.warning("Retrying without the optional charging floor")
    result = _run_pass(policy=retry, **kwargs)
    result.charging_retry = info
    return result


def solve(
    problem: GoC3Problem,
    workdir: Path,
    *,
    policy: GoC3Policy | None = None,
    on_export: Callable[[], None] | None = None,
    label: str | None = None,
    ac_feedback: Path | Literal["initial"] | None = None,
) -> dict[str, Any]:
    """Solve a GO C3 scenario and write the market artifacts to *workdir*.

    Runs the canonical Rust workflow (SCUC → AC-SCED) via
    :mod:`surge.market.go_c3`. One pass, no retries — operational
    workarounds (e.g. retry with a reactive-support pin) live in
    :mod:`benchmarks.go_c3.runner`.

    Optional *ac_feedback* points to an earlier AC solution.json for this
    problem or accepts ``"initial"`` for the input AC state.
    Use a separate workdir so a failed trial preserves the incumbent.

    If supplied, on_export runs once after the solver succeeds and before
    conversion or file I/O begins. Failed solves do not signal export.

    Writes four files to *workdir*:

    * ``solution.json`` — the GO C3 competition solution (exported).
    * ``workflow-result.json`` — per-stage Rust workflow trace.
    * ``run-report.json`` — this function's status, timing, policy.
    * ``solve.log`` — timestamped log (Python logs; with Rust / solver
      console when ``policy.capture_solver_log`` is True).

    Returns the run-report dict. Callers that need scoring or
    dashboard artifacts should wrap this function.
    """
    import surge.market.go_c3 as go_c3_native

    policy = _effective_policy_for_problem(problem, policy or GoC3Policy())

    def build() -> _GoC3Outcome:
        return _solve_with_charging_support(
            problem=problem,
            policy=policy,
            go_c3_native=go_c3_native,
            ac_feedback=ac_feedback,
            on_export=on_export,
        )

    def artifacts_from(outcome: _GoC3Outcome, workdir: Path) -> dict[str, Path | None]:
        artifacts: dict[str, Path | None] = {"solve_log": workdir / "solve.log"}
        if outcome.exported is not None:
            solution_path = workdir / "solution.json"
            _write_artifact(solution_path, outcome.exported)
            artifacts["solution"] = solution_path
        if outcome.workflow_result is not None:
            wf_path = workdir / "workflow-result.json"
            _write_artifact(wf_path, outcome.workflow_result)
            artifacts["workflow_result"] = wf_path
        return artifacts

    def extras_from(outcome: _GoC3Outcome) -> dict[str, Any]:
        wr = outcome.workflow_result
        extras: dict[str, Any] = {
            "problem_path": str(problem.path),
            "solve_mode": "native_workflow",
            "step_timings_secs": outcome.step_timings,
            "workflow_stages": (
                [stage["stage_id"] for stage in wr["stages"]]
                if wr is not None
                else None
            ),
            "scuc_mip_stats": _extract_scuc_mip_stats(wr),
            "scuc_security_report": _extract_scuc_security_report(wr),
            "scuc_model_diagnostic": _extract_scuc_model_diagnostic(wr),
            "ac_opf_stats": _extract_ac_opf_stats(wr),
        }
        if outcome.charging_retry:
            extras["charging_retry"] = outcome.charging_retry
        if ac_feedback is not None:
            extras["ac_feedback"] = str(ac_feedback)
        if wr is not None:
            extras["stage_timings_secs"] = [
                {"stage_id": stage["stage_id"], "timings": stage.get("timings")}
                for stage in wr["stages"]
            ]
            stage_err = wr.get("error")
            if stage_err is not None:
                extras["failed_stage_id"] = stage_err["stage_id"]
                extras["failed_stage_role"] = stage_err["role"]
                extras["failed_stage_error"] = stage_err["error"]
        return extras

    return run_market_solve(
        workdir,
        policy=policy,
        label=label,
        logger_name="go_c3",
        problem_path=problem.path,
        build=build,
        artifacts_from=artifacts_from,
        extras_from=extras_from,
        error_from=lambda outcome: outcome.error,
    )


__all__ = ["solve"]
