# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
import json
import sys
from pathlib import Path

import pytest

from benchmarks.go_c3 import feedback


@pytest.mark.parametrize("field", ["pass", "feas", "phys_feas", "z"])
def test_feedback_requires_complete_validation(field):
    summary = {
        "solution": {"pass": 1},
        "evaluation": {"feas": 1, "phys_feas": 1, "z": 10.0},
    }
    if field == "pass":
        summary["solution"][field] = 0
    else:
        summary["evaluation"][field] = float("nan") if field == "z" else 0
    with pytest.raises(ValueError):
        feedback._checked_z(summary)


@pytest.mark.parametrize(
    ("score", "selected"),
    [(1, "feedback"), (0, "baseline"), (-1, "baseline"), (None, "baseline")],
)
def test_feedback_only_replaces_incumbent_on_improvement(
    tmp_path, monkeypatch, score, selected
):
    folder = tmp_path / "run"

    def solve(cmd, case, env, deadline):
        if case.name == "feedback":
            assert Path(cmd[cmd.index("--previous") + 1]).read_text() == "baseline"
            assert (folder / "solution.json").read_text() == "baseline"
            if score is None:
                raise TimeoutError("deadline")
        (case / "solution.json").write_text(case.name)

    def check(problem, case, track, *args):
        assert track == "SW0"
        return score if case.name == "feedback" else 0

    monkeypatch.setattr(feedback, "_run", solve)
    monkeypatch.setattr(feedback, "_score", check)
    report = feedback.run(
        tmp_path / "input",
        folder,
        track="SW0",
        checker=tmp_path / "checker",
        python=Path(sys.executable),
        seconds=7200,
    )
    assert report["limit_s"] == 1000
    assert report["selected"] == selected
    assert (folder / "solution.json").read_text() == selected
    assert json.loads((folder / "comparison.json").read_text()) == report
    if score is None:
        assert report["attempts"][1]["error"] == "deadline"


def test_initial_ac_runs_one_checked_pass(tmp_path, monkeypatch):
    folder = tmp_path / "run"
    calls = []

    def solve(cmd, case, env, deadline):
        calls.append(case.name)
        assert "--initial-ac" in cmd and "--previous" not in cmd
        (case / "solution.json").write_text("candidate")

    monkeypatch.setattr(feedback, "_run", solve)
    monkeypatch.setattr(feedback, "_score", lambda *args: 42.0)
    report = feedback.run(
        tmp_path / "input",
        folder,
        track="SW1",
        checker=tmp_path / "checker",
        python=Path(sys.executable),
        initial_ac=True,
    )
    assert calls == ["initial"]
    assert report["z"] == 42.0 and report["selected"] == "initial"
    assert (folder / "solution.json").read_text() == "candidate"
