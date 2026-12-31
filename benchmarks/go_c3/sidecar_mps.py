from __future__ import annotations

import argparse
import csv
import json
import multiprocessing as mp
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from time import perf_counter
from typing import Any


def _decode_timeout_tail(output: str | bytes | None, limit: int = 4000) -> str:
    if output is None:
        return ""
    if isinstance(output, bytes):
        text = output.decode("utf-8", errors="replace")
    else:
        text = output
    return text[-limit:]


def _split_assignments(raw: str | None) -> list[tuple[str, str]]:
    if not raw:
        return []
    assignments: list[tuple[str, str]] = []
    for assignment in re.split(r"[;\n,]+", raw):
        assignment = assignment.strip()
        if not assignment:
            continue
        if "=" in assignment:
            key, value = assignment.split("=", 1)
        elif ":" in assignment:
            key, value = assignment.split(":", 1)
        else:
            raise ValueError(f"option must be name=value: {assignment!r}")
        assignments.append((key.strip(), value.strip()))
    return assignments


def _mps_column_names(mps_path: Path) -> list[str]:
    names: list[str] = []
    seen: set[str] = set()
    in_columns = False
    with mps_path.open(encoding="utf-8", errors="ignore") as f:
        for raw in f:
            line = raw.strip()
            if not line:
                continue
            section = line.split(maxsplit=1)[0]
            if section == "COLUMNS":
                in_columns = True
                continue
            if in_columns and section in {"RHS", "BOUNDS", "RANGES", "ENDATA"}:
                break
            if not in_columns:
                continue
            parts = line.split()
            if len(parts) < 2 or any("MARKER" in part for part in parts):
                continue
            name = parts[0]
            if name not in seen:
                seen.add(name)
                names.append(name)
    return names


def _write_solution_from_start_csv(
    start_csv: Path,
    solution_path: Path,
    *,
    column_names: list[str] | None = None,
) -> int:
    """Convert Surge's index,name,value CSV start into HiGHS-style .sol text."""
    values_by_name: dict[str, float] = {}
    max_idx = -1
    with start_csv.open(newline="") as f:
        for row in csv.DictReader(f):
            idx = int(row["index"])
            max_idx = max(max_idx, idx)
            name = row.get("name") or f"c{idx}"
            values_by_name[name] = float(row["value"])

    if column_names is None:
        column_names = [f"c{idx}" for idx in range(max_idx + 1)]

    with solution_path.open("w", encoding="utf-8") as f:
        f.write("Model status\nUnknown\n\n")
        f.write("# Primal solution values\nFeasible\n")
        f.write("Objective 0\n")
        f.write(f"# Columns {len(column_names)}\n")
        for name in column_names:
            value = values_by_name.get(name, 0.0)
            f.write(f"{name} {value:.17g}\n")
    return len(values_by_name)


def _parse_highs_log(text: str) -> dict[str, Any]:
    out: dict[str, Any] = {}
    patterns = {
        "status": r"^  Status\s+(.+)$",
        "primal_bound": r"^  Primal bound\s+([-+0-9.eEinf]+)",
        "dual_bound": r"^  Dual bound\s+([-+0-9.eEinf]+)",
        "gap": r"^  Gap\s+([-+0-9.eEinf]+|inf|Infinity)(%)?",
        "timing_secs": r"^  Timing\s+([-+0-9.eE]+)",
        "nodes": r"^  Nodes\s+([0-9]+)",
        "lp_iterations": r"^  LP iterations\s+([0-9]+)",
    }
    for key, pattern in patterns.items():
        match = re.search(pattern, text, flags=re.MULTILINE)
        if not match:
            continue
        raw = match.group(1).strip()
        if key == "status":
            out[key] = raw
        elif key in {"nodes", "lp_iterations"}:
            out[key] = int(raw)
        else:
            try:
                value = float(raw)
                is_percent = key == "gap" and len(match.groups()) > 1 and match.group(2) == "%"
                out[key] = value / 100.0 if is_percent else value
            except ValueError:
                out[key] = raw
    return out


def run_highs_cli(
    mps_path: Path,
    *,
    mip_gap: float,
    time_limit_secs: float,
    timeout_secs: float,
    threads: int | None,
    options: str | None,
    start_csv: Path | None,
) -> dict[str, Any]:
    highs = shutil.which("highs")
    if highs is None:
        return {"status": "unavailable", "error": "highs executable not found on PATH"}
    option_lines = [f"mip_rel_gap = {mip_gap}", f"time_limit = {time_limit_secs}"]
    if threads is not None:
        option_lines.append(f"threads = {threads}")
    for key, value in _split_assignments(options):
        option_lines.append(f"{key} = {value}")
    t0 = perf_counter()
    solution_path: Path | None = None
    start_count: int | None = None
    with tempfile.TemporaryDirectory() as tmpdir:
        tmp_root = Path(tmpdir)
        options_path = tmp_root / "highs.options"
        options_path.write_text("\n".join(option_lines) + "\n", encoding="utf-8")
        cmd = [highs, "--model_file", str(mps_path), "--options_file", str(options_path)]
        if start_csv is not None:
            solution_path = tmp_root / "start.sol"
            start_count = _write_solution_from_start_csv(
                start_csv,
                solution_path,
                column_names=_mps_column_names(mps_path),
            )
            cmd.extend(["--read_solution_file", str(solution_path)])
        try:
            proc = subprocess.run(
                cmd,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                timeout=timeout_secs,
                check=False,
            )
            elapsed = perf_counter() - t0
            parsed = _parse_highs_log(proc.stdout)
            return {
                "runner": "highs-cli",
                "returncode": proc.returncode,
                "elapsed_secs": elapsed,
                "start_values": start_count,
                "parsed": parsed,
                "log_tail": "\n".join(proc.stdout.splitlines()[-80:]),
            }
        except subprocess.TimeoutExpired as exc:
            return {
                "runner": "highs-cli",
                "status": "process_timeout",
                "elapsed_secs": perf_counter() - t0,
                "timeout_secs": timeout_secs,
                "start_values": start_count,
                "log_tail": _decode_timeout_tail(exc.stdout),
            }


def _parse_cuopt_log(text: str) -> dict[str, Any]:
    out: dict[str, Any] = {}
    status_match = re.search(
        r"^(Status:|(?P<status>Optimal solution found|Time limit reached).*)",
        text,
        re.MULTILINE,
    )
    if status_match:
        out["status"] = status_match.group(0).strip()
    summary = re.search(
        r"Solution objective:\s*([-+0-9.eE]+).*?relative_mip_gap\s+([-+0-9.eE]+).*?"
        r"solution_bound\s+([-+0-9.eE]+).*?total_solve_time\s+([-+0-9.eE]+).*?"
        r"nodes\s+([0-9]+).*?simplex_iterations\s+([0-9]+)",
        text,
        flags=re.DOTALL,
    )
    if summary:
        out.update(
            {
                "primal_bound": float(summary.group(1)),
                "gap": float(summary.group(2)),
                "dual_bound": float(summary.group(3)),
                "timing_secs": float(summary.group(4)),
                "nodes": int(summary.group(5)),
                "lp_iterations": int(summary.group(6)),
            }
        )
    return out


def run_cuopt_cli(
    mps_path: Path,
    *,
    mip_gap: float,
    time_limit_secs: float,
    timeout_secs: float,
    threads: int | None,
    options: str | None,
    start_csv: Path | None,
) -> dict[str, Any]:
    cuopt = shutil.which("cuopt_cli")
    if cuopt is None:
        return {"status": "unavailable", "error": "cuopt_cli executable not found on PATH"}

    t0 = perf_counter()
    with tempfile.TemporaryDirectory() as tmpdir:
        tmp_root = Path(tmpdir)
        cmd = [
            cuopt,
            "--mip-relative-gap",
            str(mip_gap),
            "--time-limit",
            str(time_limit_secs),
            "--log-to-console",
            "true",
        ]
        if threads is not None:
            cmd.extend(["--num-cpu-threads", str(threads)])
        for key, value in _split_assignments(options):
            flag = "--" + key.strip().replace("_", "-")
            cmd.extend([flag, value])
        start_count: int | None = None
        if start_csv is not None:
            solution_path = tmp_root / "start.sol"
            start_count = _write_solution_from_start_csv(
                start_csv,
                solution_path,
                column_names=_mps_column_names(mps_path),
            )
            cmd.extend(["--initial-solution", str(solution_path)])
        cmd.append(str(mps_path))
        try:
            proc = subprocess.run(
                cmd,
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                timeout=timeout_secs,
                check=False,
            )
            elapsed = perf_counter() - t0
            return {
                "runner": "cuopt-cli",
                "returncode": proc.returncode,
                "elapsed_secs": elapsed,
                "start_values": start_count,
                "parsed": _parse_cuopt_log(proc.stdout),
                "log_tail": "\n".join(proc.stdout.splitlines()[-80:]),
            }
        except subprocess.TimeoutExpired as exc:
            return {
                "runner": "cuopt-cli",
                "status": "process_timeout",
                "elapsed_secs": perf_counter() - t0,
                "timeout_secs": timeout_secs,
                "start_values": start_count,
                "log_tail": _decode_timeout_tail(exc.stdout),
            }


def run_localmip(
    mps_path: Path,
    *,
    mip_gap: float,
    time_limit_secs: float,
    timeout_secs: float,
    solution_file: Path | None,
) -> dict[str, Any]:
    code = r"""
import json
import sys
from pathlib import Path
from time import perf_counter

payload = json.loads(Path(sys.argv[1]).read_text())
result = {"runner": "localmip"}
t0 = perf_counter()
try:
    import localmip_py

    model = localmip_py.LocalMIP()
    model.set_model_file(payload["mps_path"])
    model.set_time_limit(float(payload["time_limit_secs"]))
    model.set_opt_tolerance(float(payload["mip_gap"]))
    if payload.get("solution_file"):
        model.set_sol_path(payload["solution_file"])
    solve_t0 = perf_counter()
    model.run()
    result.update(
        {
            "status": "ok",
            "read_and_solve_secs": perf_counter() - solve_t0,
            "elapsed_secs_inner": perf_counter() - t0,
            "feasible": bool(model.is_feasible()),
            "objective": model.get_obj_value() if model.is_feasible() else None,
            "solution_values": len(model.get_solution()) if model.is_feasible() else 0,
        }
    )
except Exception as exc:
    result.update({"status": "error", "error": f"{type(exc).__name__}: {exc}"})
print("@@RESULT@@" + json.dumps(result, sort_keys=True))
"""
    t0 = perf_counter()
    with tempfile.TemporaryDirectory() as tmpdir:
        payload_path = Path(tmpdir) / "payload.json"
        payload_path.write_text(
            json.dumps(
                {
                    "mps_path": str(mps_path),
                    "mip_gap": mip_gap,
                    "time_limit_secs": time_limit_secs,
                    "solution_file": str(solution_file) if solution_file else None,
                }
            ),
            encoding="utf-8",
        )
        try:
            proc = subprocess.run(
                [sys.executable, "-c", code, str(payload_path)],
                text=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                timeout=timeout_secs,
                check=False,
            )
        except subprocess.TimeoutExpired as exc:
            return {
                "runner": "localmip",
                "status": "process_timeout",
                "elapsed_secs": perf_counter() - t0,
                "timeout_secs": timeout_secs,
                "log_tail": _decode_timeout_tail(exc.stdout),
            }
    result_line = None
    for line in proc.stdout.splitlines():
        if line.startswith("@@RESULT@@"):
            result_line = line[len("@@RESULT@@") :]
    if result_line is None:
        return {
            "runner": "localmip",
            "status": "no_result",
            "elapsed_secs": perf_counter() - t0,
            "returncode": proc.returncode,
            "log_tail": "\n".join(proc.stdout.splitlines()[-80:]),
        }
    result = json.loads(result_line)
    result["elapsed_secs"] = perf_counter() - t0
    result["returncode"] = proc.returncode
    result["log_tail"] = "\n".join(proc.stdout.splitlines()[-80:])
    if solution_file is not None:
        result["solution_file"] = str(solution_file)
        result["solution_file_size_bytes"] = (
            solution_file.stat().st_size if solution_file.exists() else None
        )
    return result


def _scip_worker(payload: dict[str, Any], queue: mp.Queue) -> None:
    try:
        from pyscipopt import Model
    except Exception as exc:  # pragma: no cover - optional dependency
        queue.put({"status": "unavailable", "error": f"PySCIPOpt import failed: {exc}"})
        return

    mps_path = Path(payload["mps_path"])
    start_csv = Path(payload["start_csv"]) if payload.get("start_csv") else None
    verbose = bool(payload.get("verbose"))
    result: dict[str, Any] = {"runner": "scip"}
    model = Model()
    if not verbose:
        model.hideOutput(True)

    t0 = perf_counter()
    try:
        model.readProblem(str(mps_path))
        result["read_secs"] = perf_counter() - t0

        if start_csv is not None:
            tv = perf_counter()
            vars_by_name: dict[str, Any] = {}
            vars_by_idx: dict[int, Any] = {}
            for var in model.getVars():
                name = var.name
                vars_by_name[name] = var
                if len(name) > 1 and name[0] == "c" and name[1:].isdigit():
                    vars_by_idx[int(name[1:])] = var
            result["var_index_secs"] = perf_counter() - tv

            sol = model.createSol()
            assigned = 0
            skipped = 0
            ts = perf_counter()
            with start_csv.open(newline="") as f:
                for row in csv.DictReader(f):
                    row_name = (row.get("name") or "").strip()
                    var = vars_by_name.get(row_name) if row_name else None
                    if var is None:
                        idx = int(row["index"])
                        var = vars_by_idx.get(idx)
                    if var is not None:
                        model.setSolVal(sol, var, float(row["value"]))
                        assigned += 1
                    else:
                        skipped += 1
            result.update(
                {
                    "start_assign_secs": perf_counter() - ts,
                    "start_assigned": assigned,
                    "start_skipped": skipped,
                    "start_accepted": bool(model.addSol(sol, free=True)),
                }
            )

        model.setRealParam("limits/time", float(payload["time_limit_secs"]))
        model.setRealParam("limits/gap", float(payload["mip_gap"]))
        if payload.get("threads") is not None:
            try:
                model.setIntParam("parallel/maxnthreads", int(payload["threads"]))
            except Exception as exc:
                result["threads_warning"] = str(exc)

        solve_t0 = perf_counter()
        model.optimize()
        result.update(
            {
                "status": str(model.getStatus()),
                "solve_secs": perf_counter() - solve_t0,
                "objective": model.getObjVal() if model.getNSols() > 0 else None,
                "dual_bound": model.getDualbound(),
                "gap": model.getGap() if model.getNSols() > 0 else None,
                "nodes": model.getNNodes(),
                "solutions": model.getNSols(),
            }
        )
    except Exception as exc:
        result.update({"status": "error", "error": f"{type(exc).__name__}: {exc}"})
    queue.put(result)


def run_scip(
    mps_path: Path,
    *,
    mip_gap: float,
    time_limit_secs: float,
    timeout_secs: float,
    threads: int | None,
    start_csv: Path | None,
    verbose: bool,
) -> dict[str, Any]:
    ctx = mp.get_context("spawn")
    queue: mp.Queue = ctx.Queue()
    payload = {
        "mps_path": str(mps_path),
        "mip_gap": mip_gap,
        "time_limit_secs": time_limit_secs,
        "threads": threads,
        "start_csv": str(start_csv) if start_csv is not None else None,
        "verbose": verbose,
    }
    proc = ctx.Process(target=_scip_worker, args=(payload, queue))
    t0 = perf_counter()
    proc.start()
    proc.join(timeout_secs)
    if proc.is_alive():
        proc.terminate()
        proc.join(10.0)
        if proc.is_alive():
            proc.kill()
            proc.join()
        return {
            "runner": "scip",
            "status": "process_timeout",
            "elapsed_secs": perf_counter() - t0,
            "timeout_secs": timeout_secs,
        }
    if queue.empty():
        return {
            "runner": "scip",
            "status": "no_result",
            "elapsed_secs": perf_counter() - t0,
            "returncode": proc.exitcode,
        }
    result = queue.get()
    result["elapsed_secs"] = perf_counter() - t0
    result["returncode"] = proc.exitcode
    return result


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Run external MPS solver sidecars")
    parser.add_argument("solver", choices=["highs-cli", "scip", "cuopt-cli", "localmip"])
    parser.add_argument("mps_path", type=Path)
    parser.add_argument("--mip-gap", type=float, default=0.01)
    parser.add_argument("--time-limit-secs", type=float, default=240.0)
    parser.add_argument("--timeout-secs", type=float, default=None)
    parser.add_argument("--threads", type=int)
    parser.add_argument("--options", help="Extra solver options as name=value;...")
    parser.add_argument(
        "--start-csv",
        type=Path,
        help="index,name,value CSV primal start for solvers that accept starts",
    )
    parser.add_argument("--verbose", action="store_true")
    parser.add_argument("--output-json", type=Path)
    parser.add_argument("--solution-file", type=Path, help="Write sidecar incumbent if supported")
    args = parser.parse_args(argv)

    timeout_secs = args.timeout_secs or (args.time_limit_secs + 120.0)
    if args.solver == "highs-cli":
        result = run_highs_cli(
            args.mps_path,
            mip_gap=args.mip_gap,
            time_limit_secs=args.time_limit_secs,
            timeout_secs=timeout_secs,
            threads=args.threads,
            options=args.options,
            start_csv=args.start_csv,
        )
    elif args.solver == "cuopt-cli":
        result = run_cuopt_cli(
            args.mps_path,
            mip_gap=args.mip_gap,
            time_limit_secs=args.time_limit_secs,
            timeout_secs=timeout_secs,
            threads=args.threads,
            options=args.options,
            start_csv=args.start_csv,
        )
    elif args.solver == "localmip":
        solution_file = args.solution_file.resolve() if args.solution_file else None
        if solution_file is not None:
            solution_file.parent.mkdir(parents=True, exist_ok=True)
        result = run_localmip(
            args.mps_path,
            mip_gap=args.mip_gap,
            time_limit_secs=args.time_limit_secs,
            timeout_secs=timeout_secs,
            solution_file=solution_file,
        )
    else:
        result = run_scip(
            args.mps_path,
            mip_gap=args.mip_gap,
            time_limit_secs=args.time_limit_secs,
            timeout_secs=timeout_secs,
            threads=args.threads,
            start_csv=args.start_csv,
            verbose=args.verbose,
        )
    result.update(
        {
            "solver": args.solver,
            "mps_path": str(args.mps_path),
            "mps_size_bytes": args.mps_path.stat().st_size if args.mps_path.exists() else None,
            "mip_gap": args.mip_gap,
            "time_limit_secs": args.time_limit_secs,
        }
    )
    text = json.dumps(result, indent=2, sort_keys=True)
    if args.output_json:
        args.output_json.parent.mkdir(parents=True, exist_ok=True)
        args.output_json.write_text(text + "\n", encoding="utf-8")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
