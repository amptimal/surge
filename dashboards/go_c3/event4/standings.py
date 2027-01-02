# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Matched Event 4 standings. Rank teams on identical sets of verified cases."""

import csv
import io
import math
from collections import defaultdict
from statistics import fmean

OURS = "Surge / Xepa"


def number(value):
    try:
        value = float(value)
        if math.isfinite(value):
            return value
    except (TypeError, ValueError):
        pass
    return None


def ranked(entries, *, group=False):
    """Keep all Z ranks. Only group speed ranks apply the 10% rival cutoff."""
    timed = entries
    if group:
        best = max((z for team, z, _ in entries if team != OURS), default=None)
        if best is not None:
            floor = best - abs(best) / 10
            timed = [r for r in entries if r[0] == OURS or r[1] >= floor]
    eligible = {team for team, _, _ in timed}
    rows = []
    for team, z, seconds in entries:
        row = {
            "team": team,
            "z": z,
            "seconds": seconds,
            "zr": 1 + sum(v > z for _, v, _ in entries),
        }
        if team in eligible:
            row["tr"] = 1 + sum(t < seconds for _, _, t in timed)
        rows.append(row)
    return sorted(rows, key=lambda v: (v["zr"], v["team"]))


def leaders(rows):
    peers = [r for r in rows if r["team"] != OURS]
    best = [r for r in peers if r["zr"] == min((p["zr"] for p in peers), default=None)]
    fast = [r for r in peers if r["tr"] == min((p["tr"] for p in peers), default=None)]
    return {
        "best_z": best[0]["z"] if best else None,
        "best_teams": " / ".join(r["team"] for r in best),
        "fastest_s": fast[0]["seconds"] if fast else None,
        "fastest_teams": " / ".join(r["team"] for r in fast),
    }


def export(output, filename, fields, rows):
    buf = io.StringIO()
    writer = csv.DictWriter(buf, fieldnames=fields.split())
    writer.writeheader()
    writer.writerows(rows)
    output(filename, buf.getvalue())


def _current(check, row):
    """Resolve a full verification once, for both the UI and every export."""
    if check.get("passed"):
        return "passed"
    if check.get("imbalance"):
        return "imbalance"
    last = check.get("lastFailure") or check
    if last["status"] in {
        "deadline",
        "memory_limit",
        "Check failed",
        "error",
        "exited",
        "no incumbent",
        "AC failed",
    } and (row["cls"] == "issue" or last.get("build") == "current"):
        check["failure"] = dict.fromkeys(
            [
                "z",
                "diff",
                "scoreDelta",
                "delta",
                "ratio",
                "phys",
                "feas",
                "rank",
                "scuc",
                "ac",
                "xepa",
                "gap",
                "limits",
                "worst",
                "periods",
                "calls",
                "incumbents",
                "security",
                "verified",
                "retained",
            ]
        )
        check["failure"].update(
            status=last["status"],
            cls="issue",
            scored=False,
            limit=last.get("limit") or row.get("limit"),
            rssCap=last.get("rssCap") or row.get("rssCap"),
            milpLimit=last.get("milpLimit"),
            elapsed=last.get("elapsed"),
            peak=last.get("peak"),
            folder=last["log"].removesuffix(".log"),
            diagnostic="Full rerun ended before a validated export. Open the phase log for details.",
        )
        return "failure"
    return None


def verified_rows(data, checks):
    """Leave attempts untouched. Ignore stale audits of a different baseline."""
    current, attached = [], {}
    for row in data:
        check = checks.get(row["id"])
        if check and (
            check["prior"] == row["status"]
            and check["priorZ"] == row["z"]
            and check["lead"] == row["lead"]
        ):
            audit = dict(check)
            key = audit["display"] = _current(audit, row)
            attached[row["id"]] = audit
            if key:
                row = {**row, **audit[key]}
        current.append(row)
    return current, attached


def aggregate(items):
    matches = [case for case in items if case["ok"]]
    by_team = defaultdict(list)
    for case in matches:
        for row in case["ranks"]:
            by_team[row["team"]].append(row)
    board = ranked(
        [
            (name, math.fsum(r["z"] for r in rows), fmean(r["seconds"] for r in rows))
            for name, rows in by_team.items()
            if len(rows) == len(matches)
        ],
        group=True,
    )
    return len(matches), board


def rollups(groups):
    """Recompute from scenarios at all eight levels, including the whole field."""
    for mask in range(8):
        buckets = defaultdict(list)
        for (bus, div, track), cases in sorted(groups.items()):
            key = (
                track if mask & 1 else "All",
                bus if mask & 2 else "All",
                div if mask & 4 else "All",
            )
            buckets[key].extend(cases)
        for (track, bus, div), cases in buckets.items():
            matched, board = aggregate(cases)
            for row in board:
                yield {
                    "track": track,
                    "buses": bus,
                    "division": div,
                    "finished": len(cases),
                    "matched": matched,
                    "team": row["team"],
                    "total_z": row["z"],
                    "z_rank": row["zr"],
                    "mean_elapsed_s": row["seconds"],
                    "time_rank": row.get("tr"),
                }


def build(data, read, output=None):
    finished = {}
    for r in data:
        key = (r["mode"], r["id"])
        if r["mode"] not in ("SW0", "SW1") or r["cls"] not in ("pass", "issue"):
            continue
        if (
            key not in finished
            or r["cls"] == "pass"
            or (finished[key]["cls"] != "pass" and r["run"] == "AC retest")
        ):
            finished[key] = r
    peers = defaultdict(dict)
    for track in ("SW0", "SW1"):
        for row in read("../" + track + "-leaderboard.csv"):
            key = (track, row["case_id"])
            if key not in finished or row["track"] != track or row["feas"] != "1":
                continue
            z, seconds = number(row["objective"]), number(row["runtime_s"])
            if z is not None and seconds is not None and seconds > 0:
                peers[key][row["team"]] = (z, seconds)
    groups = defaultdict(list)
    cases = []
    for key, r in finished.items():
        track, cid = key
        meta = {"track": track, "buses": r["bus"], "division": r["div"]}
        z, seconds = number(r["z"]), number(r["elapsed"])
        eligible = (
            r["scored"]
            and r["feas"] == 1
            and (
                (r["cls"] == "pass" and r["phys"] == 1)
                or (
                    r["cls"] == "issue"
                    and r["status"] == "Scored · imbalance"
                    and r["phys"] == 0
                )
            )
            and z is not None
            and seconds is not None
            and seconds > 0
        )
        entries = [(name, *pair) for name, pair in peers[key].items()]
        if eligible:
            entries.append((OURS, z, seconds))
        board = ranked(entries)
        ours = next((row for row in board if row["team"] == OURS), {})
        groups[(r["bus"], r["div"], track)].append(
            {
                "id": cid,
                "sc": r["sc"],
                "ok": eligible,
                "imbalance": eligible and r["phys"] == 0,
                "ranks": board,
            }
        )
        cases.append(
            dict(
                **meta,
                scenario=r["sc"],
                case_id=cid,
                status=r["status"],
                surge_feas=r["feas"],
                surge_phys_feas=r["phys"],
                surge_z=z if r["scored"] else None,
                surge_elapsed_s=seconds if eligible else None,
                z_rank=ours.get("zr"),
                time_rank=ours.get("tr"),
                **leaders(board),
            )
        )
    payload = []
    for (bus, division, track), items in sorted(groups.items()):
        items.sort(key=lambda row: row["sc"])
        matched, board = aggregate(items)
        payload.append(
            {
                "id": f"{track}_{bus}_{division}",
                "bus": bus,
                "div": division,
                "mode": track,
                "cases": items,
                "matched": matched,
                "ranks": board,
            }
        )
    if output:
        teams = list(rollups(groups))
        fields = "track buses division finished matched team total_z z_rank mean_elapsed_s time_rank"
        export(output, "Leaderboard-rollups.csv", fields, teams)
        export(
            output,
            "Network-leaderboard.csv",
            fields,
            (
                row
                for row in teams
                if "All" not in (row["track"], row["buses"], row["division"])
            ),
        )
        export(
            output,
            "Case-leaders.csv",
            "track buses division scenario case_id status surge_feas surge_phys_feas surge_z z_rank best_z best_teams surge_elapsed_s time_rank fastest_s fastest_teams",
            cases,
        )
    return payload
