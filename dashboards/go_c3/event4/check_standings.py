# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Compare the published dashboard snapshot independently with every Event 4 entry."""

import csv
import json
import math
import sys
from collections import defaultdict
from pathlib import Path
from statistics import mean

root = Path(sys.argv[1]).resolve()
out = Path(sys.argv[2]) if len(sys.argv) > 2 else root


def rows(path):
    with path.open() as f:
        return list(csv.DictReader(f))


def check():
    view = json.JSONDecoder().raw_decode(
        (out / "Live.html").read_text().split("let D=", 1)[1]
    )[0]
    runs = {r["id"]: r for r in view["rows"] if r["cls"] in ("pass", "issue")}
    for cid, audit in view.get("checkedRuns", {}).items():
        if cid not in runs:
            continue
        original = runs[cid]
        assert (original["status"], original["z"], original["lead"]) == (
            audit["prior"],
            audit["priorZ"],
            audit["lead"],
        )
        result = audit.get("passed") or audit.get("imbalance")
        if result:
            runs[cid] = {**original, **result}
        elif audit.get("failure"):
            runs[cid] = {**original, **audit["failure"]}
    all_samples = defaultdict(list)
    finished = defaultdict(int)
    ref = defaultdict(dict)
    for mode in ["SW0", "SW1"]:
        for r in rows(root / (mode + "-leaderboard.csv")):
            if r["feas"] == "1" and float(r["runtime_s"]) > 0:
                ref[(mode, r["case_id"])][r["team"]] = (
                    float(r["objective"]),
                    float(r["runtime_s"]),
                )
    details = {r["case_id"]: r for r in rows(out / "Case-leaders.csv")}
    assert set(details) == set(runs)
    teams = rows(out / "Network-leaderboard.csv")
    seen = set()

    def verify(ranks, expected, group=False):
        rivals = [z for name, (z, t) in expected.items() if name != "Surge / Xepa"]
        allowed = {
            name: t
            for name, (z, t) in expected.items()
            if not group
            or name == "Surge / Xepa"
            or max(rivals) - z <= 0.10 * abs(max(rivals))
        }
        assert len(ranks) == len(expected)
        for row in ranks:
            z, t = expected[row["team"]]
            assert math.isclose(row["z"], z, rel_tol=1e-13) and math.isclose(
                row["seconds"], t, rel_tol=1e-13
            )
            assert (
                row["zr"]
                == sorted([x[0] for x in expected.values()], reverse=True).index(z) + 1
            )
            if row["team"] in allowed:
                assert row["tr"] == sorted(allowed.values()).index(t) + 1
            else:
                assert "tr" not in row

    for g in view["boards"]:
        sample = []
        for c in g["cases"]:
            cid = c["id"]
            assert cid not in seen
            seen.add(cid)
            run = runs[cid]
            assert (run["mode"], run["bus"], run["div"], run["sc"]) == (
                g["mode"],
                g["bus"],
                g["div"],
                c["sc"],
            )
            a = ref[(run["mode"], cid)].copy()
            result = details[cid]
            assert result["status"] == run["status"]
            eligible = (
                run["status"] in ("Passed", "Scored · imbalance")
                and run["scored"]
                and run["feas"] == 1
                and run["elapsed"] is not None
                and run["elapsed"] > 0
                and math.isfinite(run["elapsed"])
                and math.isfinite(run["z"])
            )
            assert c["imbalance"] == (eligible and run["phys"] == 0)
            for mask in range(8):
                key = (
                    run["mode"] if mask & 1 else "All",
                    str(run["bus"]) if mask & 2 else "All",
                    run["div"] if mask & 4 else "All",
                )
                finished[key] += 1
                if eligible:
                    all_samples[key].append(a)
            z = max(pair[0] for pair in a.values())
            t = min(pair[1] for pair in a.values())
            assert float(result["best_z"]) == z and float(result["fastest_s"]) == t
            assert set(result["best_teams"].split(" / ")) == {
                team for team, v in a.items() if v[0] == z
            }
            assert set(result["fastest_teams"].split(" / ")) == {
                team for team, v in a.items() if v[1] == t
            }
            if eligible:
                assert c["ok"] and run["phys"] == int(run["status"] == "Passed")
                assert float(result["surge_feas"]) == 1
                assert float(result["surge_phys_feas"]) == run["phys"]
                a["Surge / Xepa"] = (run["z"], run["elapsed"])
                assert math.isclose(float(result["surge_z"]), run["z"], rel_tol=1e-13)
                assert math.isclose(
                    float(result["surge_elapsed_s"]), run["elapsed"], rel_tol=1e-13
                )
                sample.append(a)
            else:
                assert not c["ok"] and not result["time_rank"] and not result["z_rank"]
            verify(c["ranks"], a)
        assert g["matched"] == len(sample)
        names = set.intersection(*(set(x) for x in sample)) if sample else set()
        combined = {
            name: (
                math.fsum(x[name][0] for x in sample),
                mean(x[name][1] for x in sample),
            )
            for name in names
        }
        verify(g["ranks"], combined, group=True)
        exported = {
            r["team"]: r["time_rank"]
            for r in teams
            if (r["track"], int(r["buses"]), r["division"])
            == (g["mode"], g["bus"], g["div"])
        }
        assert exported == {r["team"]: str(r.get("tr", "")) for r in g["ranks"]}
        assert {
            r["team"]
            for r in teams
            if r["track"] == g["mode"]
            and int(r["buses"]) == g["bus"]
            and r["division"] == g["div"]
        } == names
    assert seen == set(runs)
    rollups = defaultdict(list)
    for row in rows(out / "Leaderboard-rollups.csv"):
        key = row["track"], row["buses"], row["division"]
        assert int(row["finished"]) == finished[key]
        assert int(row["matched"]) == len(all_samples[key])
        entry = {
            "team": row["team"],
            "z": float(row["total_z"]),
            "seconds": float(row["mean_elapsed_s"]),
            "zr": int(row["z_rank"]),
        }
        if row["time_rank"]:
            entry["tr"] = int(row["time_rank"])
        rollups[key].append(entry)
    assert set(rollups) == set(all_samples)
    for key, sample in all_samples.items():
        names = set.intersection(*(set(x) for x in sample))
        expected = {
            name: (
                math.fsum(x[name][0] for x in sample),
                mean(x[name][1] for x in sample),
            )
            for name in names
        }
        assert {r["team"] for r in rollups[key]} == names
        verify(rollups[key], expected, group=True)
    print(len(rollups), "aggregate groups checked against individual case results")
    print(
        len(seen),
        "finished cases,",
        len(view["boards"]),
        "groups,",
        len(teams),
        "group entries checked",
    )
    for field in ("zr", "tr"):
        for n in [view["boards"], [c for g in view["boards"] for c in g["cases"]]]:
            ranked = [
                x[field]
                for g in n
                for x in g["ranks"]
                if x["team"] == "Surge / Xepa" and len(g["ranks"]) > 1
            ]
            print(field, ranked.count(1), "of", len(ranked))


if __name__ == "__main__":
    check()
