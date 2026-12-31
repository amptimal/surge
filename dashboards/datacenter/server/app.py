# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""FastAPI app for the datacenter operator dashboard.

Stateless — each request supplies a full scenario; the server runs
one SCUC in a temp dir and returns the results.
"""

from __future__ import annotations

import logging
import math
import os
import threading
from pathlib import Path
from typing import Any

from fastapi import FastAPI, HTTPException
from fastapi.responses import FileResponse, JSONResponse
from fastapi.staticfiles import StaticFiles
from pydantic import BaseModel, Field

from dashboards.datacenter import api as datacenter_api

logger = logging.getLogger("dashboards.datacenter.server")

STATIC_DIR = Path(__file__).parent / "static"
SHARED_STATIC_DIR = Path(__file__).resolve().parents[2] / "_shared" / "static"

# Server-side guardrails — see equivalent block in battery/server/app.py.
MAX_PERIODS = int(os.environ.get("SURGE_DASHBOARD_MAX_PERIODS_DATACENTER", "1500"))
MAX_CONCURRENT_SOLVES = int(os.environ.get("SURGE_DASHBOARD_MAX_CONCURRENT", "16"))

# Public-mode MIP clamps. The product-quality default of gap=0.1% /
# T=120s wastes 3-4× walltime per solve relative to gap=1% / T=20s
# with no UI-visible quality difference, and a 120s solve blocks a
# worker far longer than any user would wait. Public deployments set
# SURGE_DASHBOARD_PUBLIC_MODE=1 to enforce these floors/ceilings.
PUBLIC_MODE = os.environ.get("SURGE_DASHBOARD_PUBLIC_MODE", "0") == "1"
PUBLIC_MIN_MIP_GAP = float(os.environ.get("SURGE_DASHBOARD_MIN_MIP_GAP", "0.01"))
PUBLIC_MAX_MIP_TIME_SECS = float(
    os.environ.get("SURGE_DASHBOARD_MAX_MIP_TIME_SECS", "20.0")
)

_solve_gate = threading.Semaphore(MAX_CONCURRENT_SOLVES)


def _apply_public_policy_clamp(policy: dict[str, Any]) -> dict[str, Any]:
    """Clamp MIP gap up and time limit down when public mode is on."""
    if not PUBLIC_MODE:
        return policy
    out = dict(policy)
    try:
        gap = float(out.get("mip_rel_gap") or 0.0)
    except (TypeError, ValueError):
        gap = 0.0
    if not math.isfinite(gap) or gap < PUBLIC_MIN_MIP_GAP:
        out["mip_rel_gap"] = PUBLIC_MIN_MIP_GAP
    try:
        tlim = float(out.get("mip_time_limit_secs") or 0.0)
    except (TypeError, ValueError):
        tlim = 0.0
    if not math.isfinite(tlim) or tlim <= 0.0 or tlim > PUBLIC_MAX_MIP_TIME_SECS:
        out["mip_time_limit_secs"] = PUBLIC_MAX_MIP_TIME_SECS
    return out


class SolveRequest(BaseModel):
    """Canonical scenario body the frontend POSTs to /api/solve."""

    time_axis: dict[str, Any] = Field(default_factory=dict)
    site: dict[str, Any] = Field(default_factory=dict)
    lmp_forecast_per_mwh: list[float] = Field(default_factory=list)
    natural_gas_price_per_mmbtu: list[float] = Field(default_factory=list)
    as_products: list[dict[str, Any]] = Field(default_factory=list)
    policy: dict[str, Any] = Field(default_factory=dict)
    four_cp: dict[str, Any] | None = None


def create_app() -> FastAPI:
    app = FastAPI(title="Surge Datacenter Dashboard", version="0.1")

    @app.get("/api/meta")
    def meta() -> dict[str, Any]:
        return {
            "dashboard": "datacenter",
            "available_as_products": datacenter_api.available_as_products(),
            "commitment_modes": list(datacenter_api.COMMITMENT_MODES),
            "period_couplings": list(datacenter_api.PERIOD_COUPLINGS),
            "lp_solvers": ["highs", "gurobi"],
            "limits": {
                "min_resolution_minutes": 5,
                "max_resolution_minutes": 60,
                "max_periods": MAX_PERIODS,
                "public_mode": PUBLIC_MODE,
                "min_mip_rel_gap": PUBLIC_MIN_MIP_GAP if PUBLIC_MODE else None,
                "max_mip_time_limit_secs": (
                    PUBLIC_MAX_MIP_TIME_SECS if PUBLIC_MODE else None
                ),
            },
        }

    @app.get("/api/default-scenario")
    def default_scenario() -> dict[str, Any]:
        return datacenter_api.default_scenario()

    @app.post("/api/solve")
    def solve(body: SolveRequest) -> JSONResponse:
        time_axis = body.time_axis or {}
        try:
            periods = int(time_axis.get("periods") or 0)
            if periods <= 0:
                res = int(time_axis.get("resolution_minutes") or 0)
                hor = int(time_axis.get("horizon_minutes") or 0)
                periods = hor // res if res > 0 else 0
        except (TypeError, ValueError) as exc:
            raise HTTPException(status_code=400, detail=f"invalid time_axis: {exc}")
        if periods > MAX_PERIODS:
            raise HTTPException(
                status_code=400,
                detail=(
                    f"requested {periods} periods exceeds dashboard cap "
                    f"of {MAX_PERIODS} (lower the horizon or coarsen the resolution)"
                ),
            )

        scenario = body.model_dump()
        scenario["policy"] = _apply_public_policy_clamp(scenario.get("policy") or {})

        if not _solve_gate.acquire(blocking=False):
            raise HTTPException(
                status_code=503,
                detail="solver pool saturated; retry shortly",
            )
        try:
            result = datacenter_api.run_solve(scenario)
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
            logger.exception("datacenter solve failed")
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
        app.mount("/static", StaticFiles(directory=STATIC_DIR), name="datacenter_static")

    return app


app = create_app()


__all__ = ["app", "create_app"]
