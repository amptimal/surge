# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Regression tests for the Event 4 group speed cutoff and matched coverage."""

import pytest

from dashboards.go_c3.event4.standings import OURS, build, ranked


@pytest.mark.parametrize(("best", "edge"), [(100, 90), (-100, -110), (0, 0)])
def test_mean_time_cutoff_keeps_boundary_and_all_score_ranks(best, edge):
    entries = [
        ("best", best, 10),
        ("edge", edge, 5),
        ("low", edge - 0.01, 1),
        (OURS, edge - 20, 7),
    ]
    group = {r["team"]: r.get("tr") for r in ranked(entries, group=True)}
    assert group == {"best": 3, "edge": 1, "low": None, OURS: 2}
    assert next(r for r in ranked(entries) if r["team"] == "low")["tr"] == 1


def test_only_matched_scenarios_enter_mean_and_total():
    runs = [
        {
            "id": str(i),
            "mode": "SW1",
            "bus": 73,
            "div": "D1",
            "sc": i,
            "run": "Switching",
            "status": "Passed" if i < 3 else "AC failed",
            "cls": "pass" if i < 3 else "issue",
            "elapsed": 6,
            "scored": i < 3,
            "z": 120,
            "phys": 1,
            "feas": 1,
        }
        for i in range(1, 4)
    ]
    peers = [
        {
            "case_id": str(i),
            "track": "SW1",
            "team": name,
            "feas": "1",
            "objective": z,
            "runtime_s": t,
        }
        for i in range(1, 4)
        for name, z, t in [
            ("top", 100, 10),
            ("edge", 90, 7),
            ("fast", 80, 2),
            ("partial", 110, 1),
        ]
        if name != "partial" or i == 1
    ]
    (group,) = build(runs, lambda path: peers if "SW1" in path else [])
    assert group["matched"] == 2 and len(group["cases"]) == 3
    assert [(r["team"], r["z"], r.get("tr")) for r in group["ranks"]] == [
        (OURS, 240, 1),
        ("top", 200, 3),
        ("edge", 180, 2),
        ("fast", 160, None),
    ]
    assert group["cases"][1]["ranks"][-1]["tr"] == 1


def test_verified_results_replace_only_matching_attempts():
    from dashboards.go_c3.event4.standings import verified_rows

    run = {"id": "trial", "status": "AC failed", "cls": "issue", "z": None, "lead": 100}
    passed = {
        "status": "Passed",
        "cls": "pass",
        "z": 99,
        "elapsed": 13,
        "scored": True,
        "phys": 1,
        "feas": 1,
    }
    audit = {"prior": "AC failed", "priorZ": None, "lead": 100, "passed": passed}
    current, attached = verified_rows([run], {"trial": audit})
    assert current == [{**run, **passed}]
    assert attached["trial"]["display"] == "passed"
    assert run["status"] == "AC failed" and "display" not in audit
    for change in ({"lead": 105}, {"priorZ": 90}, {"prior": "Passed"}):
        assert verified_rows([run], {"trial": {**audit, **change}}) == ([run], {})


def test_all_rollups_weight_scenarios_and_recompute_time_cutoff():
    from dashboards.go_c3.event4.standings import rollups

    def case(z, elapsed):
        return {
            "ok": True,
            "ranks": ranked([(OURS, z, elapsed), ("best", 100, 20), ("fast", z, 2)]),
        }

    groups = {
        (73, "D1", "SW0"): [case(100, 5)],
        (73, "D1", "SW1"): [case(80, 8), case(80, 14), {"ok": False, "ranks": []}],
    }
    results = list(rollups(groups))
    for bus in ("All", 73):
        for division in ("All", "D1"):
            combined = {
                r["team"]: r
                for r in results
                if (r["buses"], r["division"], r["track"]) == (bus, division, "All")
            }
            us = combined[OURS]
            assert (us["finished"], us["matched"]) == (4, 3)
            assert us["total_z"] == 260 and us["mean_elapsed_s"] == 9
            assert us["z_rank"] == 2 and us["time_rank"] == 1
            assert combined["fast"]["time_rank"] is None
    assert all(
        r["time_rank"] == 1
        for r in results
        if r["track"] == "SW0" and r["team"] == "fast"
    )


def test_penalized_competition_score_counts_but_keeps_physical_warning(tmp_path):
    import csv

    base = dict(
        mode="SW0", bus=73, div="D2", run="Full rerun", cls="issue",
        status="Scored · imbalance", elapsed=10, scored=True, z=-20, phys=0, feas=1,
    )
    variants = [
        {},
        dict(cls="pass", status="Passed", phys=1, elapsed=4, z=50),
        dict(status="AC failed"),
        dict(feas=0),
        dict(phys=None),
        dict(scored=False),
        dict(elapsed=0),
        dict(z=float("nan")),
    ]
    runs = [dict(base, **change, id=str(i), sc=i) for i, change in enumerate(variants)]
    (group,) = build(runs, lambda path: [], lambda name, data: (tmp_path / name).write_text(data))
    assert group["matched"] == 2
    assert [c["id"] for c in group["cases"] if c["imbalance"]] == ["0"]
    (ours,) = group["ranks"]
    assert (ours["z"], ours["seconds"]) == (30, 7)
    with (tmp_path / "Case-leaders.csv").open() as f:
        first = next(csv.DictReader(f))
    assert first["status"] == "Scored · imbalance"
    assert (first["surge_feas"], first["surge_phys_feas"]) == ("1", "0")
    assert first["z_rank"] == first["time_rank"] == "1"
