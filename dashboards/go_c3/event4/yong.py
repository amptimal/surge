# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Match a single published team by track and case. Do not fall back to rank."""

import csv
import io

TEAM = "YongOptimization"


def lookup(read):
    rows = {}
    for mode in ["SW0", "SW1"]:
        for row in read("../" + mode + "-leaderboard.csv"):
            if row["team"] != TEAM or row["track"] != mode or row["feas"] != "1":
                continue
            key = (mode, row["case_id"])
            if key in rows:
                raise ValueError(f"Duplicate YongOptimization case {key}")
            rows[key] = row
    return rows


def export(output, name, rows):
    if not rows:
        return
    f = io.StringIO()
    w = csv.DictWriter(f, fieldnames=rows[0].keys())
    w.writeheader()
    w.writerows(rows)
    output(name + ".csv", f.getvalue())
