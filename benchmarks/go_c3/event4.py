# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Event 4 full AC benchmark profile for a 64 GiB POSIX host."""

from __future__ import annotations

import math
import os
import subprocess
import sys
import time
from contextlib import contextmanager
from functools import cache
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from collections.abc import Iterable, Iterator, Mapping
    from pathlib import Path
    from typing import Any

    from markets.go_c3 import GoC3Policy, GoC3Problem


# The supervisor shares this deadline across commitment and AC through the export handoff.
CASE_LIMIT_SECS = 1000
# Keep individual commitment calls bounded when the case deadline increases.
MILP_LIMIT_SECS = 240.0

# Both tracks share a single worker. The supervisor samples RSS in MiB.
RSS_LIMIT_MIB = 55 * 1024
# Reserve the IPM's separate factorization budget before sizing sparse copies.
UC_WORKSPACE_MIB = RSS_LIMIT_MIB - 8 * 1024


@cache
def _darwin_usage_reader():
    """Bind Apple's proc_pid_rusage with the stable rusage_info_v0 layout."""
    import ctypes

    class Usage(ctypes.Structure):
        _fields_ = [
            ("uuid", ctypes.c_uint8 * 16),
            ("user_time", ctypes.c_uint64),
            ("system_time", ctypes.c_uint64),
            ("pkg_idle_wkups", ctypes.c_uint64),
            ("interrupt_wkups", ctypes.c_uint64),
            ("pageins", ctypes.c_uint64),
            ("wired_size", ctypes.c_uint64),
            ("resident_size", ctypes.c_uint64),
            ("phys_footprint", ctypes.c_uint64),
            ("proc_start_abstime", ctypes.c_uint64),
            ("proc_exit_abstime", ctypes.c_uint64),
        ]

    proc = ctypes.CDLL("/usr/lib/libproc.dylib").proc_pid_rusage
    proc.argtypes = (ctypes.c_int, ctypes.c_int, ctypes.POINTER(Usage))
    proc.restype = ctypes.c_int

    def read(pid: int) -> int | None:
        usage = Usage()
        if proc(pid, 0, ctypes.byref(usage)) != 0:
            return None
        return max(usage.resident_size, usage.phys_footprint)

    return read


def process_memory_mib(pid: int) -> float | None:
    """Sample a case process, including compressed private pages on macOS."""
    if sys.platform == "darwin":
        size = _darwin_usage_reader()(pid)
        if size is not None:
            return size / (1024 * 1024)
    result = subprocess.run(
        ["ps", "-p", str(pid), "-o", "rss="], capture_output=True, text=True
    )
    rss = result.stdout.strip()
    return int(rss) / 1024 if result.returncode == 0 and rss else None


@contextmanager
def exclusive_solver(lock_path: Path) -> Iterator[None]:
    """Serialize the two track drivers before starting the case clock."""
    import fcntl

    with lock_path.open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        # Only children launched under this lock inherit the benchmark
        # budget. Respect explicit overrides and restore the driver on exit.
        key = "XEPA_UC_WORKSPACE_MIB"
        inherited = key in os.environ
        os.environ.setdefault(key, str(UC_WORKSPACE_MIB))
        guard = None
        try:
            if sys.platform == "darwin":
                # Ipopt counts system sleep toward max_wall_time, while macOS
                # monotonic supervisor timers stop. Keep display sleep enabled.
                # -w releases the assertion if the driver dies unexpectedly.
                guard = subprocess.Popen(
                    ["/usr/bin/caffeinate", "-i", "-w", str(os.getpid())],
                    stdin=subprocess.DEVNULL,
                )
            yield
        finally:
            if not inherited:
                os.environ.pop(key, None)
            if guard is not None:
                guard.terminate()
                guard.wait()


def has_parallel_charging(lines: Iterable[Mapping[str, Any]]) -> bool:
    """Detect two online circuits whose charging exceeds their own ratings."""
    seen = set()
    for line in lines:
        if not line["initial_status"]["on_status"] or not line["b"] > line["mva_ub_nom"] > 0:
            continue
        pair = tuple(sorted((line["fr_bus"], line["to_bus"])))
        if pair in seen:
            return True
        seen.add(pair)
    return False


def case_timeout_secs(case_limit_secs: float) -> float:
    """Return the Event 4 supervisor timeout, respecting shorter caller limits."""
    if not math.isfinite(case_limit_secs) or case_limit_secs <= 0:
        raise ValueError("invalid competition clock")
    return min(case_limit_secs, CASE_LIMIT_SECS)


def case_environment(case_limit_secs: float) -> dict[str, str]:
    """Merge into the child environment only, before launching a full run."""
    case_limit_secs = case_timeout_secs(case_limit_secs)
    return {
        "SURGE_SCUC_SCREEN_BUDGET_SECS": str(0.4 * case_limit_secs),
        # Leave the final tenth for recovery of a checked incumbent.
        # The supervisor enforces the independent monotonic case deadline.
        # The supervisor and native refinement must both exclude system
        # sleep. Retain the wall deadline for older solver libraries.
        "SURGE_AC_REFINE_UNTIL_MONOTONIC": str(time.monotonic() + 0.9 * case_limit_secs),
        "SURGE_AC_REFINE_UNTIL_UNIX": str(time.time() + 0.9 * case_limit_secs),
        "SURGE_AC_PROGRESS": "1",
        "XEPA_UC_TIMING": "1",
        "SURGE_AC_ADAPTIVE_SEEDS": "1",
    }


def fixed_load_loss_rate(problem: GoC3Problem) -> float:
    """Estimate peak series losses for a fixed-load commitment warm start.

    Use the supplied AC voltage phasors, including the initial transformer
    ratios, to compute I²R. With the same load pattern current scales with
    demand, so the loss *fraction* scales linearly. A flexible load need
    not clear at its upper bound and keeps the normal warm start instead.
    """
    import cmath

    fallback = 0.02
    network = problem.network
    loads = {
        d["uid"]: d["initial_status"]["p"]
        for d in network["simple_dispatchable_device"]
        if d["device_type"] == "consumer"
    }
    initial = math.fsum(loads.values())
    if not initial > 0:
        return fallback
    profiles = []
    for d in problem.time_series_input["simple_dispatchable_device"]:
        if d["uid"] not in loads:
            continue
        if d["p_lb"] != d["p_ub"] or not all(d["on_status_lb"]):
            return fallback
        profiles.append(d["p_lb"])
    peak = max((math.fsum(t) for t in zip(*profiles, strict=True)), default=0.0)
    if peak <= 0 or len(profiles) != len(loads):
        return fallback
    voltage = {
        b["uid"]: cmath.rect(b["initial_status"]["vm"], b["initial_status"]["va"])
        for b in network["bus"]
    }
    loss = 0.0
    for kind in ("ac_line", "two_winding_transformer"):
        for branch in network.get(kind, ()):
            initial_state = branch["initial_status"]
            if not initial_state["on_status"] or branch["r"] <= 0:
                continue
            ratio = cmath.rect(
                initial_state.get("tm", 1.0), initial_state.get("ta", 0.0)
            )
            if not ratio:
                return fallback
            drop = voltage[branch["fr_bus"]] / ratio - voltage[branch["to_bus"]]
            current = drop / complex(branch["r"], branch["x"])
            loss += branch["r"] * abs(current) ** 2
    rate = loss * peak / initial**2
    # Respect the range of the SCUC system row. A nonphysical input
    # snapshot should not force a large fictitious load into the market.
    return rate if fallback < rate <= 0.5 else fallback


def event4_policy(
    *,
    track: str,
    buses: int,
    case_limit_secs: int,
    parallel_charging: bool | None = None,
    problem: GoC3Problem | None = None,
) -> GoC3Policy:
    """Build a full Xepa and Surge-IPM run with bounded DC security screening."""
    from markets.go_c3 import GoC3Policy

    if track not in {"SW0", "SW1"}:
        raise ValueError("expected SW0 or SW1")
    case_limit_secs = case_timeout_secs(case_limit_secs)
    switching = track == "SW1"
    # Use actual online circuits. Keep the explicit flag for drivers that
    # already scanned the input or need to disable this recovery option.
    if parallel_charging is None and problem is not None:
        parallel_charging = has_parallel_charging(problem.network["ac_line"])
    relief = bool(parallel_charging)
    # Event 4 uses the measured screening budget from case_environment.
    # The generic recovery policy would assume every MIP takes its full
    # limit and suppress the second screen even for fast commitments.
    return GoC3Policy(
        lp_solver="xepa",
        nlp_solver="ipm",
        commitment_mode="optimize",
        commitment_mip_rel_gap=0.01,
        scuc_loss_factor_warm_start=(
            "load_pattern",
            fixed_load_loss_rate(problem) if problem is not None else 0.02,
        ),
        commitment_time_limit_secs=min(MILP_LIMIT_SECS, case_limit_secs / 3),
        scuc_security_max_iterations=2,
        sced_ac_opf_time_limit_secs=None,
        allow_branch_switching=switching,
        ac_reconcile_mode="ac_dispatch",
        ac_sced_time_coupled=True,
        scuc_only=False,
        run_pricing=False,
        parallel_charging_relief=relief and switching,
        ac_sced_price_q_imbalance=relief and not switching,
        economic_charging_support=relief and not switching,
    )
