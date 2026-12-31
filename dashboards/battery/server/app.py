# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""FastAPI app for the battery operator dashboard.

Stateless — each request supplies a full scenario; the server runs
one solve in a temp dir and returns the results. Designed for
sub-second iteration loops.
"""

from __future__ import annotations

import logging
import os
import threading
from pathlib import Path
from typing import Any

from fastapi import FastAPI, HTTPException, Request
from fastapi.responses import FileResponse, JSONResponse
from fastapi.staticfiles import StaticFiles
from pydantic import BaseModel, Field

from dashboards.battery import api as battery_api

logger = logging.getLogger("dashboards.battery.server")

STATIC_DIR = Path(__file__).parent / "static"
SHARED_STATIC_DIR = Path(__file__).resolve().parents[2] / "_shared" / "static"

# Server-side guardrails. The UI advertises these via /api/meta but a
# crafted POST can ignore the UI; enforcement happens here. Override
# via env in deployment-specific configs.
MAX_PERIODS = int(os.environ.get("SURGE_DASHBOARD_MAX_PERIODS_BATTERY", "5000"))
# Tighter cap when the request is part of a Monte Carlo run (browser
# fires N back-to-back solves; we don't want each one to be huge).
MAX_PERIODS_MC = int(os.environ.get("SURGE_DASHBOARD_MAX_PERIODS_BATTERY_MC", "500"))
MAX_CONCURRENT_SOLVES = int(os.environ.get("SURGE_DASHBOARD_MAX_CONCURRENT", "16"))

# Non-blocking gate: when the pool is saturated, reject with 503 so
# the client can back off rather than piling up requests.
_solve_gate = threading.Semaphore(MAX_CONCURRENT_SOLVES)


class SolveRequest(BaseModel):
    """Canonical scenario body the frontend POSTs to /api/solve."""

    time_axis: dict[str, Any] = Field(default_factory=dict)
    site: dict[str, Any] = Field(default_factory=dict)
    lmp_forecast_per_mwh: list[float] = Field(default_factory=list)
    as_products: list[dict[str, Any]] = Field(default_factory=list)
    policy: dict[str, Any] = Field(default_factory=dict)
    pwl_strategy: dict[str, Any] | None = None
    # BA ACE / CR distributions used by the post-clearing AS-deployment
    # overlay; opaque to the LP but consumed by api._compute_as_implied.
    distributions: dict[str, Any] = Field(default_factory=dict)


def create_app() -> FastAPI:
    app = FastAPI(title="Surge Battery Dashboard", version="0.1")

    @app.get("/api/meta")
    def meta() -> dict[str, Any]:
        return {
            "dashboard": "battery",
            "available_as_products": battery_api.available_as_products(),
            "dispatch_modes": ["optimal_foresight", "pwl_offers"],
            "period_couplings": ["coupled", "sequential"],
            "limits": {
                "min_resolution_minutes": 1,
                "max_resolution_minutes": 60,
                "max_periods": MAX_PERIODS,
                "max_periods_mc": MAX_PERIODS_MC,
            },
        }

    @app.get("/api/default-scenario")
    def default_scenario() -> dict[str, Any]:
        return battery_api.default_scenario()

    @app.post("/api/solve")
    def solve(body: SolveRequest, request: Request) -> JSONResponse:
        time_axis = body.time_axis or {}
        try:
            periods = int(time_axis.get("periods") or 0)
            if periods <= 0:
                res = int(time_axis.get("resolution_minutes") or 0)
                hor = int(time_axis.get("horizon_minutes") or 0)
                periods = hor // res if res > 0 else 0
        except (TypeError, ValueError) as exc:
            raise HTTPException(status_code=400, detail=f"invalid time_axis: {exc}")

        # MC-marked requests get a tighter period cap because the
        # browser fires N back-to-back solves and we don't want any
        # single MC iteration to be the full max-size payload.
        is_mc = request.headers.get("x-surge-mc") == "1"
        active_cap = MAX_PERIODS_MC if is_mc else MAX_PERIODS
        if periods > active_cap:
            mode = "Monte Carlo" if is_mc else "single solve"
            raise HTTPException(
                status_code=400,
                detail=(
                    f"requested {periods} periods exceeds {mode} cap "
                    f"of {active_cap} (lower the horizon or coarsen the resolution)"
                ),
            )

        if not _solve_gate.acquire(blocking=False):
            raise HTTPException(
                status_code=503,
                detail="solver pool saturated; retry shortly",
            )
        try:
            result = battery_api.run_solve(body.model_dump())
        except ValueError as exc:
            raise HTTPException(status_code=400, detail=str(exc))
        except KeyError as exc:
            # Missing required field — return a friendly 400 rather than
            # leaking the Python attribute name via the generic 500 path.
            raise HTTPException(
                status_code=400,
                detail=f"missing required field: {exc.args[0]}",
            )
        except Exception:  # noqa: BLE001
            logger.exception("battery solve failed")
            raise HTTPException(status_code=500, detail="internal solve error")
        finally:
            _solve_gate.release()
        return JSONResponse(result)

    @app.get("/")
    def index() -> FileResponse:
        return FileResponse(STATIC_DIR / "index.html")

    @app.get("/static/dashboard.css")
    def shared_css() -> FileResponse:
        return FileResponse(
            SHARED_STATIC_DIR / "operator-dashboard.css",
            media_type="text/css",
        )

    if STATIC_DIR.exists():
        app.mount("/static", StaticFiles(directory=STATIC_DIR), name="battery_static")

    return app


app = create_app()


__all__ = ["app", "create_app"]
