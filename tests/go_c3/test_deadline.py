# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
import json
import os
import sys
import time
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from benchmarks.go_c3 import feedback, runner
from benchmarks.go_c3.deadline import SolveDeadline, start_export
from markets.go_c3 import GoC3Policy
from markets.go_c3.solve import _run_pass


def test_only_current_worker_can_release_solve_clock(tmp_path):
    pid = os.getpid()
    start_export(tmp_path)
    clock = SolveDeadline(tmp_path, time.monotonic() + 10)
    assert not clock.marker.exists()
    for invalid in ("bad", f"{pid} nan", f"{pid} {clock.deadline + 1}"):
        clock.marker.write_text(invalid)
        assert clock.remaining(pid) > 0
    start_export(tmp_path)
    assert clock.remaining(pid + 1) > 0
    assert clock.remaining(pid) is None
    clock.marker.unlink()
    assert clock.remaining(pid) is None


def test_late_export_does_not_release_clock(tmp_path):
    clock = SolveDeadline(tmp_path, time.monotonic() - 1)
    start_export(tmp_path)
    assert clock.remaining(os.getpid()) <= 0


@pytest.mark.parametrize("failed", [True, False])
def test_handoff_after_success_before_native_export(failed):
    events = []
    native = Mock()
    error = {"role": "dispatch", "stage_id": "sced", "error": "failed"}

    def solve(*args, **kwargs):
        events.append("solve")
        return {"error": error if failed else None, "stages": [{"solution": {}}]}

    native.solve_workflow.side_effect = solve
    native.export.side_effect = lambda *a, **kw: events.append("export")
    _run_pass(
        problem=Mock(),
        policy=GoC3Policy(),
        go_c3_native=native,
        on_export=lambda: events.append("handoff"),
    )
    assert events == (["solve"] if failed else ["solve", "handoff", "export"])


def test_slow_write_completes_after_deadline(tmp_path):
    worker = """
from pathlib import Path
from benchmarks.go_c3.deadline import start_export
import time
start_export(Path.cwd())
with open("solution.json", "w") as out:
    out.write("[1,")
    out.flush()
    time.sleep(1.2)
    out.write("2]")
Path("run-report.json").write_text("true")
"""
    deadline = time.monotonic() + 0.8
    env = dict(os.environ, PYTHONPATH=str(Path(__file__).resolve().parents[2]))
    handoff = feedback._run([sys.executable, "-c", worker], tmp_path, env, deadline)
    assert handoff < deadline < time.monotonic()
    assert json.loads((tmp_path / "solution.json").read_text()) == [1, 2]
    assert (tmp_path / "run-report.json").exists()


def test_stale_files_do_not_protect_stalled_solve(tmp_path):
    (tmp_path / "solution.json").write_text("{}")
    start_export(tmp_path)
    with pytest.raises(TimeoutError):
        feedback._run(
            [sys.executable, "-c", "import time; time.sleep(5)"],
            tmp_path,
            dict(os.environ),
            time.monotonic() + 0.2,
        )


@pytest.mark.parametrize("export", [True, False])
def test_native_process_timeout(tmp_path, monkeypatch, export):
    def solve(*args, on_export, **kwargs):
        if export:
            on_export()
        time.sleep(0.8)
        return {"status": "ok"}

    problem = SimpleNamespace(path=tmp_path / "input")
    monkeypatch.setattr(runner.GoC3Problem, "load", lambda path: problem)
    monkeypatch.setattr(runner, "solve", solve)
    monkeypatch.setattr(runner, "_native_solve_timeout_secs", lambda _: 0.4)
    report = runner._solve_with_process_timeout(
        problem, tmp_path, policy=GoC3Policy(), label="test"
    )
    if export:
        assert report["status"] == "ok"
    else:
        assert "native solve wall timeout" in report["error"]


def test_export_overrun_allows_validation_without_new_solve(tmp_path, monkeypatch):
    now = 0.0

    def worker(cmd, folder, env, deadline):
        nonlocal now
        assert folder.name == "baseline"
        now = deadline + 2
        (folder / "solution.json").write_text("{}")
        return deadline - 1

    def check(problem, folder, track, checker, python, deadline):
        assert deadline > now
        return 42

    monkeypatch.setattr(feedback, "time", SimpleNamespace(monotonic=lambda: now))
    monkeypatch.setattr(feedback, "_run", worker)
    monkeypatch.setattr(feedback, "_score", check)
    report = feedback.run(
        tmp_path / "input",
        tmp_path / "out",
        track="SW1",
        checker=tmp_path / "checker",
        python=Path(sys.executable),
    )
    assert report["selected"] == "baseline"
    assert len(report["attempts"]) == 1
    assert report["attempts"][0]["solve_s"] == feedback.CASE_LIMIT_SECS - 1
    assert report["attempts"][0]["export_s"] == 3
    assert report["elapsed_s"] == feedback.CASE_LIMIT_SECS + 2


def test_artifact_published_only_after_close(tmp_path, monkeypatch):
    from markets.go_c3.solve import _write_artifact

    dest = tmp_path / "workflow-result.json"
    dest.write_text("old")
    payload = {"trace": "x" * (4 * 1024 * 1024 + 1)}
    replace = Path.replace

    def publish(src, target):
        assert target.read_text() == "old"
        assert src.read_text() == json.dumps(payload) + "\n"
        return replace(src, target)

    monkeypatch.setattr(Path, "replace", publish)
    _write_artifact(dest, payload)
    assert json.loads(dest.read_text()) == payload
    assert list(tmp_path.iterdir()) == [dest]


def test_memory_guard_remains_active_during_export(tmp_path, monkeypatch):
    def memory(pid):
        if (tmp_path / ".export-start").exists():
            return feedback.RSS_LIMIT_MIB + 1
        return 1

    worker = """
from pathlib import Path
from benchmarks.go_c3.deadline import start_export
import time
start_export(Path.cwd())
time.sleep(4)
"""
    env = dict(os.environ, PYTHONPATH=str(Path(__file__).resolve().parents[2]))
    monkeypatch.setattr(feedback, "process_memory_mib", memory)
    with pytest.raises(MemoryError):
        feedback._run(
            [sys.executable, "-c", worker], tmp_path, env, time.monotonic() + 2
        )


@pytest.mark.parametrize("stage", ["scuc", "sced"])
def test_charging_retry_releases_floor_before_export(stage):
    from markets.go_c3.solve import _solve_with_charging_support

    native = Mock()
    export = Mock()
    native.solve_workflow.side_effect = [
        {"error": {"stage_id": stage, "role": "dispatch", "error": "failed"}, "stages": []},
        {"error": None, "stages": [{"solution": {}}]},
    ]
    result = _solve_with_charging_support(
        problem=Mock(),
        policy=GoC3Policy(economic_charging_support=True, commitment_time_limit_secs=240),
        go_c3_native=native,
        on_export=export,
    )
    assert not result.error
    assert result.charging_retry["elapsed_secs"] >= 0
    first, retry = (call.args[1] for call in native.build_workflow.call_args_list)
    assert first["economic_charging_support"] and not retry["economic_charging_support"]
    assert 0 < retry["commitment_time_limit_secs"] <= 240
    export.assert_called_once()
    native.export.assert_called_once()
