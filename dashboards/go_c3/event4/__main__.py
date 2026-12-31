# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Publish an Event 4 monitor from a benchmark's existing report files."""

import argparse
import csv
import json
import os
import time
from pathlib import Path

from .dashboard import build


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "run", type=Path, help="Report directory containing Results.csv and timing/"
    )
    parser.add_argument(
        "--output", type=Path, help="Output directory (defaults to the run directory)"
    )
    args = parser.parse_args()
    root = args.run.resolve()
    destination = args.output.resolve() if args.output else root
    for name in (
        "Results.csv",
        "SW1-results.csv",
        "SW0-leaderboard.csv",
        "SW1-leaderboard.csv",
    ):
        if not (root / name).is_file():
            parser.error(f"Missing report {root / name}")
    destination.mkdir(parents=True, exist_ok=True)

    def read(name):
        try:
            with Path(name).open(newline="") as stream:
                return list(csv.DictReader(stream))
        except FileNotFoundError:
            return []

    def get(path):
        try:
            return json.loads(path.read_text())
        except (FileNotFoundError, json.JSONDecodeError):
            return {}

    def output(name, body):
        target = destination / name
        staging = target.with_suffix(f".{os.getpid()}.tmp")
        staging.write_text(body)
        staging.replace(target)

    # The benchmark writer resolves log and queue paths from timing/.
    os.chdir(root / "timing")
    build(read, get, output, time.strftime("%Y-%m-%d %H:%M:%S %Z"), None)


if __name__ == "__main__":
    main()
