# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Keep the GO-C3 solve clock separate from the final export and writes."""

from __future__ import annotations

import os
import time
from pathlib import Path


def start_export(folder: Path) -> None:
    """Called in the worker once a successful workflow is ready for export."""
    temp = folder / ".export-start.tmp"
    temp.write_text(f"{os.getpid()} {time.monotonic()!r}\n", encoding="ascii")
    temp.replace(folder / ".export-start")


class SolveDeadline:
    """One attempt, using the monotonic clock shared by parent and child."""

    def __init__(self, folder: Path, deadline: float):
        self.marker = folder / ".export-start"
        self.marker.unlink(missing_ok=True)
        self.deadline = deadline
        self.export_start: float | None = None

    def remaining(self, pid: int) -> float | None:
        """Return None only after this worker entered export on time."""
        # Sample first so a read straddling the cutoff gets one final poll.
        now = time.monotonic()
        if self.export_start is None:
            try:
                worker, timestamp = self.marker.read_text(encoding="ascii").split()
                started = float(timestamp)
                if int(worker) == pid and 0 < started <= min(self.deadline, time.monotonic()):
                    self.export_start = started
            except (FileNotFoundError, ValueError):
                pass
        if self.export_start is not None:
            return None
        return self.deadline - now
