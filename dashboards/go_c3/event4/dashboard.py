# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Build local dashboard snapshots and a small update feed from the live reports."""

import json
import math
import re
import time
from pathlib import Path

from benchmarks.go_c3.event4 import RSS_LIMIT_MIB

from . import standings, validation_status, yong

ASSETS = Path(__file__).resolve().parent


def number(x):
    try:
        v = float(x)
        if math.isfinite(v):
            return v
    except (ValueError, TypeError):
        pass
    return None


def progress(folder, live=False, metadata=None):
    try:
        path = (Path("..") / folder).with_suffix(".log")
        log = path.read_text(errors="replace")
    except OSError:
        return "", ""
    note = (
        "DC security refit skipped to reserve time for AC. Screen did not converge."
        if "SCUC security stopped" in log
        else ""
    )
    if "retaining connected schedule" in log:
        note = "Security refit failed or disconnected. Retained the prior connected schedule. Screen did not converge."
    if "SCUC connectivity recovery:" in log:
        note += (
            " Re-solved commitment on the original topology after connectivity cuts."
        )
    if "AC joint start" in log:
        joint = log.rsplit("AC joint start", 1)[-1]
        end = re.search(
            r"AC joint finished economic=(true|false) cost=(\S+) reserve_cost=(\S+)",
            joint,
        )
        if end:
            if metadata is not None:
                metadata["retained"] = end[1] == "false"
            if end[1] == "false":
                note += " Kept a feasible dispatch because refinement did not return a better converged solution within budget."
                if re.search(r"AC joint optional phase=\w+ remaining=-", joint):
                    note += " The optional AC cutoff was reached."
            if number(end[3]) is not None:
                note += (
                    f" AC reserve cost including shortfalls was {float(end[3]):,.0f}."
                )
            return "Export", note.strip()
        parts = joint.rsplit("AC joint phase=", 1)
        phase = parts[-1].split()[0] if len(parts) > 1 and parts[-1].split() else ""
        label = {
            "energy": "AC energy",
            "reserves": "AC reserves",
            "repair": "AC repair",
            "economic": "AC economics",
        }.get(phase, "Joint AC")
        steps = re.findall(r"iter=(\d+).*?inf_pr=(\S+)", parts[-1])
        if steps:
            n, pr = steps[-1]
            return label + " · iter " + n, (
                note + " Latest solver primal residual " + pr + "."
            ).strip()
        return label, note
    seeds = re.search(r"AC seeds start periods=(\d+)", log)
    if seeds:
        project = "AC projecting local starts" in log
        count = len(
            set(
                re.findall(
                    r"AC seed period=(\d+)",
                    log.rsplit("AC projecting local starts", 1)[-1],
                )
            )
        )
        return ("AC projection · " if project else "AC seeds · ") + str(
            count
        ) + "/" + seeds[1], note
    calls = list(re.finditer(r"^Xepa UC limit=([\d.]+)s", log, re.MULTILINE))
    if calls and live:
        call = calls[-1]
        current = log[call.start() :].strip()
        if "Xepa UC total=" in current:
            return "SCUC · " + str(len(calls)) + " calls done", note
        name = "guide"
        if "guide_and_repair=" in current:
            name = "dispatch"
        if "fixed_dispatch=" in current or "Xepa UC seed=" in current:
            name = "checking"
        if "tree_budget=" in current:
            name = "search"
        phase = f"Xepa {len(calls)} · {name}"
        limit = number(call[1])
        # Snapshot only. Never add an in-flight estimate to recorded solver seconds.
        if limit and current.splitlines()[-1].startswith("Xepa UC "):
            fields = {k: float(v) for k, v in re.findall(r"(\w+)=(\d+\.\d+)s", current)}
            offset = fields.get(
                "seed",
                fields.get("guide_and_repair", 0) + fields.get("fixed_dispatch", 0),
            )
            try:
                age = (
                    max(0, time.time() - path.stat().st_mtime)
                    + offset
                    + fields.get("load", 0)
                    + fields.get("session", 0)
                )
            except OSError:
                return phase, note
            phase += f" ~{age:.0f}/{limit:.0f}s"
            note = (
                note
                + f" Commitment call {len(calls)} is in progress. Approximate call time comes from the latest solver log entry. Xepa seconds include completed calls only."
            ).strip()
        return phase, note
    return "Commitment", note


def build(read, get, output, now, sw1_summary, preview=False):
    data = []
    cap = RSS_LIMIT_MIB
    rss_caps = {"SW0": cap, "SW1": cap}
    refs = yong.lookup(read)
    comparisons = []
    queue = {x["case_id"]: x for x in read("queue.csv")}
    limits = {}
    last = {}
    incumbents = {}
    for name in ("Solver-calls.csv", "SW1-solver-calls.csv"):
        for call in read("../" + name):
            if call.get("type") in ("MILP", "MIQP"):
                cid = call["case_id"]
                incumbents[cid] = incumbents.get(cid, 0) + int(
                    call.get("code") in ("0", "1")
                )
                last[cid] = number(call.get("observed_gap_pct"))
                limits[cid] = limits.get(cid, 0) + (call.get("code") in ("1", "4"))

    def add(r, run):
        cid = r["case_id"]
        mode = (
            "SW1"
            if cid.startswith("SW1_")
            else "SCUC"
            if cid.startswith("T")
            else "SW0"
        )
        n, d, s = re.sub(r"^(SW1_|A|T)", "", cid).split("_")
        c = queue.get(cid, {})

        def num(*keys):
            return next((v for k in keys if (v := number(r.get(k))) is not None), None)

        status = r["status"]
        phys = num("phys_feas")
        feas = num("feas")
        cls = (
            "active"
            if status in ("running", "validating", "checking")
            else "wait"
            if status == "queued"
            else "pass"
            if status == "SCUC done" or (status == "feasible" and phys == 1)
            else "issue"
        )
        if status == "feasible" and phys != 1:
            status = "Physical fail" if phys == 0 else "Check physical"
        elif status in ("feasible", "SCUC done"):
            status = "Passed"
        folder = r.get("source") or r.get("folder") or ""
        folder = folder.removesuffix("/precise")
        original = run in ("Original", "Switching", "SCUC only")
        active = status == "running"
        started = None
        elapsed = num("elapsed_s")
        if active and elapsed is not None:
            started = time.time() - elapsed
        timing_note = (
            "System sleep overlapped a solver call. Xepa total omitted."
            if r.get("sleep_overlap") == "True"
            else ""
        )
        pause = num("suspended_s")
        if pause:
            timing_note = f"Clock pause of about {pause:.0f} s detected. Solver and elapsed times use the awake clock. Compare cautiously."
        diag = []
        if status in (
            "ramp fail",
            "reserve fail",
            "export rejected",
            "physical check",
            "export invalid",
        ):
            diag.append(
                validation_status.reason(
                    get(Path("..") / folder / "validation/summary.json")
                )
            )
        if status == "deadline":
            diag.append(
                f"Case deadline after {incumbents.get(cid, 0)} completed MILPs with incumbents. No on-time export."
            )
        phase = ""
        metadata = {}
        if folder and (
            cls == "pass"
            or status in ("physical check", "export rejected")
            or active
            or status in ("AC failed", "deadline", "memory_limit")
            or r.get("security") == "False"
            or r.get("security_converged") == "False"
        ):
            phase, reason = progress(folder, active and not pause, metadata)
            if reason and (
                cls != "pass" or "AC reserve cost" in reason or "DC security" in reason
            ):
                diag.append(reason)
            if status in ("AC failed", "deadline", "memory_limit") and phase:
                diag.append("Last phase was " + phase + ".")
            if not active:
                phase = ""
        if timing_note:
            diag.append(timing_note)
        z = num("z", "score")
        row = refs.get((mode, cid), {})
        lead = num("winner_z") if mode != "SCUC" else None
        seconds = number(row.get("runtime_s"))
        ref = r.get("winner_team", "") if mode != "SCUC" else ""
        scored_imbalance = status == "physical check" and phys == 0
        valid = (
            mode != "SCUC"
            and z is not None
            and feas == 1
            and ((cls == "pass" and phys == 1) or scored_imbalance)
        )
        if scored_imbalance and valid:
            status = "Scored · imbalance"
        change = z - lead if valid and lead is not None else None
        diff = 100 * change / abs(lead) if change is not None and lead else None
        ratio = (
            seconds / elapsed
            if valid and phys == 1 and elapsed and seconds is not None
            else None
        )
        if mode != "SCUC":
            comparisons.append(
                {
                    "track": mode,
                    "case_id": cid,
                    "status": status,
                    "winner_team": ref,
                    "speed_reference": row.get("team"),
                    "surge_score": z if valid else None,
                    "winner_score": lead,
                    "delta_score": change,
                    "delta_pct": diff,
                    "surge_elapsed_s": elapsed,
                    "yong_elapsed_s": seconds,
                    "yong_over_surge": ratio,
                    "suspended_s": pause,
                    "xepa_s": num("xepa_s"),
                    "mip_gap_pct": num("last_mip_gap_pct", "final_gap_pct"),
                    "feasibility": feas,
                    "physical_feasibility": phys,
                    "switches": num("events"),
                    "yong_source": row.get("url"),
                }
            )
        datum = {
            "id": cid,
            "mode": mode,
            "run": run,
            "bus": int(n),
            "div": d,
            "sc": int(s),
            "key": n + " " + d + " " + s,
            "status": status,
            "cls": cls,
            "elapsed": elapsed,
            "start": started,
            "limit": num("budget_s", "limit_s") or number(c.get("limit_s")),
            "xepa": num("xepa_s"),
            "ac": num("ac_s"),
            "scuc": num("scuc_s"),
            "yongTime": seconds,
            "team": ref,
            "scored": valid,
            "z": z,
            "lead": lead,
            "diff": diff,
            "ratio": ratio,
            "delta": change,
            "phys": phys,
            "feas": feas,
            "events": num("events"),
            "branches": num("changed_branches"),
            "calls": num("milp_calls", "milp", "mip_calls"),
            "gap": num("last_mip_gap_pct", "final_gap_pct")
            if not active and status != "deadline"
            else last.get(cid),
            "worst": num(
                "worst_call_gap_pct", "worst_mip_gap_pct", "worst_incumbent_gap_pct"
            ),
            "limits": limits.get(cid)
            if original and status != "queued"
            else num("mip_limits"),
            "security": r.get("security") or r.get("security_converged"),
            "verified": r.get("backend_verified") or r.get("verified"),
            "periods": num("ac_periods", "periods", "ac_periods_checked"),
            "phase": phase,
            "diagnostic": " ".join(diag),
            "incumbents": incumbents.get(cid),
            "error": r.get("error") or r.get("violations") or "",
            "folder": folder,
            "sw0delta": num("sw1_minus_sw0_pct"),
            "peak": num("peak_mib"),
            "rssCap": rss_caps.get(mode) if original else None,
            "rank": num("rank", "indicative_rank") if valid else None,
        }
        datum.update(metadata)
        data.append(datum)

    for r in read("../Results.csv"):
        add(r, "SCUC only" if r["study"] == "scuc" else "Original")
    for r in read("../SW1-results.csv"):
        add(r, "Switching")
    if not preview:
        yong.export(output, "Yong-comparison", comparisons)
        for track in ["SW0", "SW1"]:
            yong.export(
                output, track + "-Yong", [c for c in comparisons if c["track"] == track]
            )
    hist = read("../Timing-comparison.csv")
    for a in hist:
        a.pop("winner_elapsed_s", None)
    if not preview:
        yong.export(output, "Gurobi-comparison", hist)
    for a in hist:
        r = next(
            (
                x
                for x in data
                if x["id"] == a["case_id"] and x["run"] in ("Original", "SCUC only")
            ),
            None,
        )
        if r:
            a["key"] = r["key"]
            a["bus"] = r["bus"]
    payload = {
        "stamp": time.time(),
        "now": now,
        "speedReference": yong.TEAM,
        "rows": data,
        "hist": hist,
        "large": [
            r
            for r in read("../history/gurobi-history.csv")
            if r["description"] == "Screening after"
        ],
    }
    checks = get(Path("review/ipm/dec25/audit/checked.json"))
    current, payload["checkedRuns"] = standings.verified_rows(data, checks)
    payload["boards"] = standings.build(current, read, None if preview else output)
    for meta in Path("fixes").glob("*/SW1_*.meta"):
        try:
            job = json.loads(meta.read_text())
            if time.time() - meta.stat().st_mtime > 120:
                continue
            if job.get("state") == "running":
                payload["verification"] = meta.stem + " · solving"
            elif (meta.with_suffix("") / "solution.json").exists() and not (
                meta.with_suffix("") / "validation/summary.json"
            ).exists():
                payload["verification"] = meta.stem + " · validating"
        except (ValueError, OSError):
            pass
    text = json.dumps(payload, allow_nan=False, separators=(",", ":")).replace(
        "<", "\\u003c"
    )
    template = (ASSETS / "monitor.html").read_text()
    template = template.replace(
        "/* STANDINGS_CSS */", (ASSETS / "standings.css").read_text()
    )
    template = template.replace(
        "/* STANDINGS_JS */", (ASSETS / "standings.js").read_text()
    )
    for name in ("Surge", "Xepa"):
        path = Path(name + "-revision.txt")
        rev = path.read_text().strip() if path.exists() else ""
        label = rev[:8] if re.match("^[0-9a-f]{8}", rev) else "local"
        if (
            "local changes" in rev
            and Path("review/" + name + ".patch").exists()
            and Path("review/" + name + ".patch").stat().st_size
        ):
            label += " + local"
        template = template.replace("__" + name.upper() + "_REV__", label)
    for name, track in [("Live", "All"), ("SW1", "SW1")]:
        output(
            ("Preview-" if preview else "") + name + ".html",
            template.replace("__INITIAL__", track).replace("__DATA__", text),
        )
    output(
        ("Preview-" if preview else "") + "run-data.js",
        "window.reportUpdate?.(" + text + ");",
    )
