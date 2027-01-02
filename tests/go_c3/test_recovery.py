# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
from dataclasses import replace

import pytest

from markets.go_c3.policy import GoC3Policy


def policy():
    return GoC3Policy(
        lp_solver="xepa", ac_sced_time_coupled=True, ac_reconcile_mode="ac_dispatch",
        commitment_mip_rel_gap=0.01, commitment_time_limit_secs=120.0,
    )


def test_bounded_security_retry_preserves_solver_gap_and_coupling():
    p = policy()
    assert p.for_recovery(case_limit_secs=600) == replace(p, scuc_security_max_iterations=2)
    assert p.for_recovery(case_limit_secs=7200) == replace(p, scuc_security_max_iterations=3)
    one = replace(p, scuc_security_max_iterations=1)
    assert one.for_recovery(case_limit_secs=600) == one
    assert p.for_recovery(case_limit_secs=7200, max_screening_rounds=1) == one
    assert p.scuc_security_max_iterations == 15


def test_recovery_never_switches_sw0_or_silently_prices_imbalance():
    p = policy()
    with pytest.raises(ValueError, match="switching"):
        p.for_recovery(case_limit_secs=7200, parallel_charging_relief=True)
    with pytest.raises(ValueError, match="time-coupled"):
        replace(p, scuc_only=True).for_recovery(case_limit_secs=600)
    sw1 = replace(p, allow_branch_switching=True)
    retry = sw1.for_recovery(case_limit_secs=7200, parallel_charging_relief=True)
    assert retry.to_dict()["parallel_charging_relief"]
    assert not retry.to_dict()["ac_sced_price_q_imbalance"]
    assert not p.for_recovery(case_limit_secs=600).to_dict()["ac_sced_price_q_imbalance"]


def test_q_recovery_prices_imbalance_without_enabling_switches():
    p = policy()
    retry = p.for_recovery(case_limit_secs=7200, price_q_imbalance=True, charging_support_hops=2)
    assert retry.to_dict()["charging_support_hops"] == 2
    assert retry.to_dict()["ac_sced_price_q_imbalance"]
    assert not retry.allow_branch_switching
    with pytest.raises(ValueError, match="distance"):
        p.for_recovery(case_limit_secs=600, charging_support_hops=-1)


@pytest.mark.parametrize("seconds", [0, -1, float("nan"), float("inf")])
def test_recovery_rejects_invalid_budget(seconds):
    with pytest.raises(ValueError, match="budget"):
        policy().for_recovery(case_limit_secs=seconds)
    with pytest.raises(ValueError, match="commitment time"):
        replace(policy(), commitment_time_limit_secs=seconds).for_recovery(case_limit_secs=600)


def test_event4_limits_and_parallel_circuit_detection(tmp_path):
    import fcntl

    from benchmarks.go_c3.event4 import (
        RSS_LIMIT_MIB,
        event4_policy,
        exclusive_solver,
        has_parallel_charging,
    )

    assert RSS_LIMIT_MIB == 55 * 1024
    path = tmp_path / "solver.lock"
    with path.open("a") as second:
        with exclusive_solver(path), pytest.raises(BlockingIOError):
            fcntl.flock(second, fcntl.LOCK_EX | fcntl.LOCK_NB)
        fcntl.flock(second, fcntl.LOCK_EX | fcntl.LOCK_NB)

    line = dict(fr_bus="a", to_bus="b", initial_status={"on_status": 1}, b=2.4, mva_ub_nom=1.5)
    other = dict(line, fr_bus="b", to_bus="a")
    assert has_parallel_charging([line, other])
    assert not has_parallel_charging([line, dict(other, b=1.0)])
    assert not has_parallel_charging([line, dict(other, initial_status={"on_status": 0})])
    for track in ("SW0", "SW1"):
        p = event4_policy(track=track, buses=73, case_limit_secs=7200, parallel_charging=True)
        assert p.commitment_time_limit_secs == 240.0
        assert p.parallel_charging_relief == (track == "SW1")
        assert p.ac_sced_price_q_imbalance == (track == "SW0")
        assert p.scuc_security_max_iterations == 2
        larger = event4_policy(track=track, buses=617, case_limit_secs=7200)
        assert larger.scuc_security_max_iterations == 2
        assert not larger.ac_sced_price_q_imbalance
        assert larger.ac_sced_time_coupled and not larger.scuc_only
        assert larger.commitment_mip_rel_gap == 0.01
    with pytest.raises(ValueError, match="SW0"):
        event4_policy(track="SCUC", buses=617, case_limit_secs=600)


@pytest.mark.parametrize("buses", [3, 73, 617, 23643])
@pytest.mark.parametrize("track", ["SW0", "SW1"])
def test_charging_detection_uses_live_circuits_at_any_network_size(buses, track):
    from types import SimpleNamespace

    from benchmarks.go_c3.event4 import event4_policy

    line = dict(fr_bus="left", to_bus="right", b=2, mva_ub_nom=1, initial_status={"on_status": 1})
    parallel = dict(line, fr_bus="right", to_bus="left")
    problem = SimpleNamespace(
        network={"ac_line": [line, parallel], "simple_dispatchable_device": []}
    )
    args = dict(track=track, buses=buses, case_limit_secs=1000, problem=problem)
    selected = event4_policy(**args)
    assert selected.parallel_charging_relief == (track == "SW1")
    assert selected.ac_sced_price_q_imbalance == (track == "SW0")
    assert selected.economic_charging_support == (track == "SW0")
    assert selected.allow_branch_switching == (track == "SW1")
    disabled = event4_policy(**args, parallel_charging=False)
    assert not disabled.parallel_charging_relief and not disabled.ac_sced_price_q_imbalance
    for change in (
        dict(to_bus="elsewhere"), dict(initial_status={"on_status": 0}),
        dict(mva_ub_nom=0), dict(b=1),
    ):
        problem.network["ac_line"][1] = dict(parallel, **change)
        assert event4_policy(**args) == disabled


def test_event4_idle_sleep_guard_releases_after_failure(tmp_path, monkeypatch):
    from unittest.mock import Mock

    from benchmarks.go_c3 import event4

    key = "XEPA_UC_WORKSPACE_MIB"
    monkeypatch.delenv(key, raising=False)
    child = Mock()
    launch = Mock(return_value=child)
    monkeypatch.setattr(event4.sys, "platform", "darwin")
    monkeypatch.setattr(event4.subprocess, "Popen", launch)
    with pytest.raises(RuntimeError, match="case failed"):
        with event4.exclusive_solver(tmp_path / "lock"):
            assert int(event4.os.environ[key]) == 47 * 1024
            launch.assert_called_once_with(
                ["/usr/bin/caffeinate", "-i", "-w", str(event4.os.getpid())],
                stdin=event4.subprocess.DEVNULL,
            )
            child.terminate.assert_not_called()
            raise RuntimeError("case failed")
    assert key not in event4.os.environ
    child.terminate.assert_called_once_with()
    child.wait.assert_called_once_with()

    monkeypatch.setattr(event4.sys, "platform", "linux")
    monkeypatch.setenv(key, "8192")
    with event4.exclusive_solver(tmp_path / "lock"):
        assert event4.os.environ[key] == "8192"
    assert event4.os.environ[key] == "8192"
    assert launch.call_count == 1


def test_event4_process_memory(monkeypatch):
    from benchmarks.go_c3 import event4

    measured = event4.process_memory_mib(event4.os.getpid())
    assert measured is not None and measured > 0
    monkeypatch.setattr(event4.sys, "platform", "darwin")
    monkeypatch.setattr(event4, "_darwin_usage_reader", lambda: lambda pid: 46 * 1024**3)
    assert event4.process_memory_mib(10) == 46 * 1024
    monkeypatch.setattr(event4, "_darwin_usage_reader", lambda: lambda pid: None)
    assert event4.process_memory_mib(event4.os.getpid()) > 0


@pytest.mark.parametrize("clock", [300, 600, 720, 900, 1000, 1001, 7200, 14400, 259200])
def test_event4_caps_the_shared_clock_for_both_tracks(clock, monkeypatch):
    from benchmarks.go_c3.event4 import case_environment, case_timeout_secs, event4_policy

    limit = min(1000, clock)
    assert case_timeout_secs(clock) == limit
    monkeypatch.setattr("benchmarks.go_c3.event4.time.time", lambda: 1000.0)
    monkeypatch.setattr("benchmarks.go_c3.event4.time.monotonic", lambda: 212.5)
    env = case_environment(clock)
    assert float(env["SURGE_AC_REFINE_UNTIL_MONOTONIC"]) == pytest.approx(212.5 + 0.9 * limit)
    assert float(env["SURGE_AC_REFINE_UNTIL_UNIX"]) == pytest.approx(1000 + 0.9 * limit)
    assert env["SURGE_AC_ADAPTIVE_SEEDS"] == "1"
    assert env["XEPA_UC_TIMING"] == "1"
    assert float(env["SURGE_SCUC_SCREEN_BUDGET_SECS"]) == pytest.approx(0.4 * limit)
    for track in ("SW0", "SW1"):
        for buses in (617, 4224, 6717, 8316, 23643):
            p = event4_policy(track=track, buses=buses, case_limit_secs=clock)
            expected = min(240.0, clock / 3)
            assert p.commitment_time_limit_secs == expected
            assert p.to_dict()["commitment_time_limit_secs"] == expected
            assert p.scuc_security_max_iterations == 2
            assert p.sced_ac_opf_time_limit_secs is None
            assert p.commitment_mip_rel_gap == 0.01
            assert p.allow_branch_switching == (track == "SW1")
            assert p.ac_sced_time_coupled and not p.scuc_only
            assert p.nlp_solver == "ipm"


@pytest.mark.parametrize("clock", [0, -1, float("nan"), float("inf")])
def test_event4_rejects_invalid_clocks(clock):
    from benchmarks.go_c3.event4 import case_environment, event4_policy

    with pytest.raises(ValueError, match="clock"):
        case_environment(clock)
    with pytest.raises(ValueError, match="clock"):
        event4_policy(track="SW1", buses=23643, case_limit_secs=clock)


def test_fixed_load_loss_seed_uses_energized_series_paths_and_taps():
    from types import SimpleNamespace

    from benchmarks.go_c3.event4 import fixed_load_loss_rate

    def bus(uid, vm):
        return {"uid": uid, "initial_status": {"vm": vm, "va": 0.0}}

    branch = {
        "fr_bus": "a",
        "to_bus": "b",
        "r": 0.1,
        "x": 0.1,
        "initial_status": {"on_status": 1},
    }
    consumer = {"uid": "d", "device_type": "consumer", "initial_status": {"p": 1.0}}
    schedule = {"uid": "d", "on_status_lb": [1, 1], "p_lb": [1, 2], "p_ub": [1, 2]}
    problem = SimpleNamespace(
        network={
            "bus": [bus("a", 1.1), bus("b", 1.0)],
            "simple_dispatchable_device": [consumer],
            "two_winding_transformer": [branch],
            "ac_line": [dict(branch, initial_status={"on_status": 0})],
        },
        time_series_input={"simple_dispatchable_device": [schedule]},
    )
    # A 0.1 pu drop gives 0.05 pu series loss, doubling its fraction at peak.
    assert fixed_load_loss_rate(problem) == pytest.approx(0.1)
    branch["initial_status"]["tm"] = 1.1
    assert fixed_load_loss_rate(problem) == 0.02
    branch["initial_status"]["tm"] = 1.0
    schedule["p_lb"][0] = 0
    assert fixed_load_loss_rate(problem) == 0.02
    schedule["p_lb"][0] = 1
    schedule["on_status_lb"][1] = 0
    assert fixed_load_loss_rate(problem) == 0.02
