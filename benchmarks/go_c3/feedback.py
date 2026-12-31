# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Run Event 4 with initial AC estimates or a checked AC recommitment."""

from __future__ import annotations

import argparse
import json
import math
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path
from typing import Literal

from .deadline import SolveDeadline, start_export
from .event4 import (
    CASE_LIMIT_SECS,
    RSS_LIMIT_MIB,
    case_environment,
    case_timeout_secs,
    event4_policy,
    has_parallel_charging,
    process_memory_mib,
)
from .paths import default_cache_root


def _solve(
    problem: Path,
    folder: Path,
    track: str,
    seconds: float,
    feedback: Path | Literal["initial"] | None,
):
    from markets.go_c3 import GoC3Problem, solve

    scenario = GoC3Problem.load(problem)
    buses = len(scenario.buses)
    policy = event4_policy(
        problem=scenario,
        track=track,
        buses=buses,
        case_limit_secs=seconds,
        parallel_charging=buses == 73
        and has_parallel_charging(scenario.network["ac_line"]),
    )
    (folder / "requested-policy.json").write_text(
        json.dumps(policy.to_dict(), indent=2)
    )
    result = solve(
        scenario,
        folder,
        policy=policy,
        ac_feedback=feedback,
        on_export=lambda: start_export(folder),
    )
    if result["status"] != "ok":
        raise RuntimeError(result.get("error") or "solve failed")


def _run(
    command: list[str], folder: Path, env: dict[str, str], deadline: float
) -> float | None:
    """Keep the solver and checker in separate, independently killable processes."""
    clock = SolveDeadline(folder, deadline)
    with (folder / "console.log").open("w") as log:
        child = subprocess.Popen(
            command, cwd=folder, env=env, stdout=log, stderr=subprocess.STDOUT
        )
        try:
            while child.poll() is None:
                left = clock.remaining(child.pid)
                if left is not None and left <= 0:
                    raise TimeoutError("case deadline")
                if (process_memory_mib(child.pid) or 0) > RSS_LIMIT_MIB:
                    raise MemoryError("case memory limit")
                try:
                    child.wait(timeout=0.5 if left is None else min(0.5, left))
                except subprocess.TimeoutExpired:
                    pass
            if child.returncode:
                raise RuntimeError(f"child exited {child.returncode}, see {log.name}")
            clock.remaining(child.pid)
            return clock.export_start
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()


def _checked_z(summary: dict) -> float:
    evaluation = summary["evaluation"]
    if not (
        summary["solution"]["pass"] == 1
        and evaluation["feas"] == 1
        and evaluation["phys_feas"] == 1
        and math.isfinite(evaluation["z"])
    ):
        raise ValueError("failed solution, feasibility, physical or finite score check")
    return evaluation["z"]


def _score(
    problem: Path,
    folder: Path,
    track: str,
    checker: Path,
    python: Path,
    deadline: float,
):
    # The competition checker writes fixed filenames. Isolate both attempts.
    work = folder / "validation"
    work.mkdir()
    shutil.copyfile(checker.parent / "config.json", work / "config.json")
    parameters = {
        f"{device}_switch_{direction}_allowed": track == "SW1"
        for device in ("acl", "xfr")
        for direction in ("up", "dn")
    }
    parameters["do_opt_solves"] = False
    _run(
        [
            str(python),
            str(checker),
            "--problem",
            str(problem),
            "--solution",
            str(folder / "solution.json"),
            "--parameters",
            json.dumps(parameters),
        ],
        work,
        dict(os.environ, OPENBLAS_NUM_THREADS="1"),
        deadline,
    )
    return _checked_z(json.loads((work / "summary.json").read_text()))


def run(
    problem: Path,
    output: Path,
    *,
    track: str,
    checker: Path,
    python: Path,
    seconds: float = CASE_LIMIT_SECS,
    initial_ac: bool = False,
) -> dict:
    """Keep the first validated export unless a fully checked trial beats it."""
    if track not in ("SW0", "SW1"):
        raise ValueError("expected SW0 or SW1")
    seconds = case_timeout_secs(seconds)
    problem, output, checker = problem.resolve(), output.resolve(), checker.resolve()
    output.mkdir(parents=True, exist_ok=False)
    start = time.monotonic()
    deadline = start + seconds
    report = {
        "track": track,
        "problem": str(problem),
        "limit_s": seconds,
        "attempts": [],
    }
    best = -math.inf
    attempts = ("initial",) if initial_ac else ("baseline", "feedback")
    for name in attempts:
        now = time.monotonic()
        # A complete second solve plus its check has to fit. Always leave
        # the checked first export in place while the trial is running.
        if name == "feedback" and deadline - now < now - start:
            report["skipped"] = "insufficient time for another measured pass"
            break
        folder = output / name
        folder.mkdir()
        attempt = {"name": name}
        report["attempts"].append(attempt)
        try:
            env = dict(os.environ, **case_environment(deadline - now))
            env["PYTHONPATH"] = os.pathsep.join(
                [str(Path(__file__).resolve().parents[2]), env.get("PYTHONPATH", "")]
            )
            cmd = [
                sys.executable,
                "-m",
                "benchmarks.go_c3.feedback",
                str(problem),
                str(folder),
                "--track",
                track,
                "--seconds",
                str(seconds),
                "--worker",
            ]
            if name == "initial":
                cmd.append("--initial-ac")
            elif name == "feedback":
                cmd.extend(["--previous", str(output / "baseline" / "solution.json")])
            handoff = _run(cmd, folder, env, deadline)
            finished = time.monotonic()
            attempt["solve_s"] = (handoff if handoff is not None else finished) - now
            if handoff is not None:
                attempt["export_s"] = finished - handoff
            # Validation has its own clock. Never reset the deadline for a retry.
            z = _score(
                problem,
                folder,
                track,
                checker,
                python.absolute(),
                time.monotonic() + CASE_LIMIT_SECS,
            )
            attempt["z"] = z
            if z > best:
                temp = output / "selected.tmp"
                shutil.copyfile(folder / "solution.json", temp)
                temp.replace(output / "solution.json")
                best = z
                report.update(selected=name, z=z)
        except (
            OSError,
            RuntimeError,
            MemoryError,
            KeyError,
            ValueError,
            TypeError,
        ) as exc:
            attempt["error"] = str(exc)
            if name != "feedback":
                raise
        finally:
            attempt["elapsed_s"] = time.monotonic() - now
            report["elapsed_s"] = time.monotonic() - start
            (output / "comparison.json").write_text(json.dumps(report, indent=2))
    report["elapsed_s"] = time.monotonic() - start
    (output / "comparison.json").write_text(json.dumps(report, indent=2))
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("problem", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--track", required=True, choices=["SW0", "SW1"])
    parser.add_argument("--seconds", type=float, default=CASE_LIMIT_SECS)
    cache = default_cache_root()
    parser.add_argument(
        "--checker",
        type=Path,
        default=cache / "validator-src/C3DataUtilities/check_data.py",
    )
    parser.add_argument(
        "--validator-python", type=Path, default=cache / "validator-venv/bin/python"
    )
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--previous", type=Path, help=argparse.SUPPRESS)
    source.add_argument(
        "--initial-ac",
        action="store_true",
        help="Run one checked solve using the input AC state for DC losses and ratings.",
    )
    args = parser.parse_args()
    if args.worker:
        _solve(
            args.problem,
            args.output,
            args.track,
            args.seconds,
            "initial" if args.initial_ac else args.previous,
        )
    else:
        print(
            json.dumps(
                run(
                    args.problem,
                    args.output,
                    track=args.track,
                    seconds=args.seconds,
                    initial_ac=args.initial_ac,
                    checker=args.checker,
                    python=args.validator_python,
                ),
                indent=2,
            )
        )


if __name__ == "__main__":
    main()
