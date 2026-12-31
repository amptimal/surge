# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Solver / formulation policy schema for the RTO dashboard.

Every solve routes through :func:`surge.market.go_c3.solve_workflow`,
so this is in essence a dashboard-friendly view onto
:class:`markets.go_c3.GoC3Policy` — the same canonical wrapper the
benchmark suite (``solve_baseline_scenario``) drives, with the
``scuc_security_max_cuts_per_iteration=250_000``,
``scuc_security_max_iterations=10`` and
``scuc_loss_treatment="penalty_factors"`` defaults the GO C3 solves
were tuned against. The dashboard's HTML form serializes /
deserializes against the field names below; the
``to_canonical_policy`` translator builds the GoC3Policy object that
the native pipeline consumes.

Three knob families:

* **Workflow shape** — ``solve_mode`` (``scuc`` SCUC-only,
  ``scuc_sced`` fixed-commitment DC SCED, or ``scuc_ac_sced``
  two-stage AC SCED) + ``commitment_mode``.
* **Solver tuning** — ``lp_solver`` / ``nlp_solver`` / ``mip_gap`` /
  ``time_limit_secs`` / ``run_pricing``.
* **AC SCED tuning** — ``reactive_support_pin_factor`` plus a
  handful of Ipopt overrides (``sced_ac_opf_tolerance``,
  ``sced_ac_opf_max_iterations``,
  ``disable_sced_thermal_limits``,
  ``ac_relax_committed_pmin_to_zero``).

Loss + security knobs (``loss_mode``, ``loss_rate``,
``loss_max_iterations``, ``security_*``) translate to the
corresponding ``scuc_*`` fields on :class:`MarketPolicy`.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any


#: Allowed solve modes. ``"scuc"`` runs SCUC alone (no reconcile);
#: ``"scuc_sced"`` runs SCUC then period-by-period DC SCED with the
#: SCUC commitment fixed; ``"scuc_ac_sced"`` runs the canonical
#: two-stage SCUC → AC SCED native pipeline.
SOLVE_MODES = ("scuc", "scuc_sced", "scuc_ac_sced")

#: Allowed commitment-source choices for the SCUC stage.
COMMITMENT_MODES = ("optimize", "all_committed", "fixed_initial")

#: Loss-factor cold-start strategies for SCUC's first security iteration.
LOSS_MODES = ("disabled", "uniform", "load_pattern", "dc_pf")


@dataclass(frozen=True)
class RtoPolicy:
    """Dashboard-side solve policy.

    Translated to :class:`surge.market.go_c3.MarketPolicy` at solve
    time via :meth:`to_market_policy`. Field names match the
    dashboard's HTML form so writeForm/readForm round-trip cleanly.
    """

    # Workflow shape
    solve_mode: str = "scuc_ac_sced"
    commitment_mode: str = "optimize"

    # Solver
    lp_solver: str = "xepa"
    nlp_solver: str = "ipopt"
    # Looser than the canonical ``GoC3Policy`` (1e-3) because HiGHS — the
    # only LP/MIP solver shipped in the public-deploy docker image — slows
    # disproportionately as the gap tightens on 617-bus and larger cases.
    # 1e-2 also matches the public-deploy floor (``SURGE_DASHBOARD_MIN_MIP_GAP``)
    # so a dev solve and a public-mode solve land at the same gap by default.
    mip_gap: float = 1e-2
    time_limit_secs: float | None = None
    # SCUC repricing LP. Off by default because the canonical
    # ``"scuc_ac_sced"`` workflow gets per-bus LMPs from the AC SCED
    # NLP duals — a free byproduct of the second stage. Repricing is
    # only useful in ``"scuc"``-only mode (no AC SCED), where the
    # scaffold flips it on; the UI toggle lets users force-enable it
    # under either workflow if they want the SCUC duals as a
    # cross-check against the AC SCED LMPs.
    run_pricing: bool = False

    # ── Loss handling ─────────────────────────────────────────────
    # Mirrors the canonical ``markets.go_c3.GoC3Policy``:
    # ``scuc_loss_factor_warm_start=("load_pattern", 0.02)``,
    # ``scuc_loss_factor_max_iterations=0``. ``loss_mode="disabled"``
    # translates to ``warm_start=None`` for the IEEE / custom-network
    # path where the topology lacks the structure for a meaningful
    # loss-pattern seed; the scaffold's per-case initialiser flips this
    # to ``"disabled"`` on those runs.
    loss_mode: str = "load_pattern"  # see LOSS_MODES
    loss_rate: float = 0.02
    loss_max_iterations: int = 0

    # ── Security / N-1 screening ──────────────────────────────────
    # Mirrors the canonical ``markets.go_c3.GoC3Policy`` defaults: 10
    # outer iterations, 250_000 cuts/iter (a 100× bump over the
    # surge-level ``MarketPolicy`` default of 2_500 — the lower budget
    # starves the security loop on 617-bus and 2000-bus cases where
    # thousands of contingency cuts surface per round). Preseed stays
    # at 0 — the iterative loop discovers all cuts on its own, trading
    # ~2× wall time for materially better z + feasibility per the
    # GoC3Policy commentary.
    security_enabled: bool = True
    security_max_iterations: int = 10
    security_max_cuts_per_iteration: int = 250_000
    security_preseed_count_per_period: int = 0

    # ── AC SCED tuning ────────────────────────────────────────────
    reactive_support_pin_factor: float = 0.0
    sced_ac_opf_tolerance: float | None = None
    sced_ac_opf_max_iterations: int | None = None
    disable_sced_thermal_limits: bool = False
    ac_relax_committed_pmin_to_zero: bool = False

    # Logging
    log_level: str = "info"

    def __post_init__(self) -> None:
        if self.solve_mode not in SOLVE_MODES:
            raise ValueError(
                f"solve_mode must be one of {SOLVE_MODES!r}, got {self.solve_mode!r}"
            )
        if self.commitment_mode not in COMMITMENT_MODES:
            raise ValueError(
                f"commitment_mode must be one of {COMMITMENT_MODES!r}, got "
                f"{self.commitment_mode!r}"
            )
        if self.loss_mode not in LOSS_MODES:
            raise ValueError(
                f"loss_mode must be one of {LOSS_MODES!r}, got {self.loss_mode!r}"
            )
        if not (0.0 <= self.loss_rate <= 0.5):
            raise ValueError(f"loss_rate must be in [0, 0.5], got {self.loss_rate!r}")
        if self.loss_max_iterations < 0:
            raise ValueError(
                f"loss_max_iterations must be ≥ 0, got {self.loss_max_iterations!r}"
            )
        if self.security_max_iterations < 1:
            raise ValueError(
                f"security_max_iterations must be ≥ 1, got "
                f"{self.security_max_iterations!r}"
            )
        if self.security_max_cuts_per_iteration < 1:
            raise ValueError(
                f"security_max_cuts_per_iteration must be ≥ 1, got "
                f"{self.security_max_cuts_per_iteration!r}"
            )
        if self.security_preseed_count_per_period < 0:
            raise ValueError(
                f"security_preseed_count_per_period must be ≥ 0, got "
                f"{self.security_preseed_count_per_period!r}"
            )
        if self.reactive_support_pin_factor < 0.0:
            raise ValueError(
                f"reactive_support_pin_factor must be ≥ 0, got "
                f"{self.reactive_support_pin_factor!r}"
            )
        if (
            self.sced_ac_opf_tolerance is not None
            and self.sced_ac_opf_tolerance <= 0
        ):
            raise ValueError(
                f"sced_ac_opf_tolerance must be > 0 when set, got "
                f"{self.sced_ac_opf_tolerance!r}"
            )
        if (
            self.sced_ac_opf_max_iterations is not None
            and self.sced_ac_opf_max_iterations < 1
        ):
            raise ValueError(
                f"sced_ac_opf_max_iterations must be ≥ 1 when set, got "
                f"{self.sced_ac_opf_max_iterations!r}"
            )

    def to_canonical_policy(self) -> Any:
        """Translate to :class:`markets.go_c3.GoC3Policy`.

        ``GoC3Policy`` is the same canonical wrapper the benchmark
        suite (``solve_baseline_scenario``) drives, so a dashboard
        solve and a benchmark solve land in the same Rust workflow
        builder with the same cut budgets and loss treatment. Earlier
        the dashboard built ``surge.market.go_c3.MarketPolicy``
        directly, which inherits the conservative Rust defaults
        (``scuc_security_max_cuts_per_iteration=2_500``,
        ``scuc_loss_treatment="scalar_feedback"``) and starves the
        security loop on 617-bus / 2000-bus cases where thousands of
        contingency cuts surface per round.

        Maps:

        * ``solve_mode`` ⇒ ``ac_reconcile_mode`` (``"none"`` for
          SCUC-only; ``"dc_dispatch"`` for fixed-commitment DC SCED;
          ``"ac_dispatch"`` for the two-stage AC SCED pipeline).
        * ``commitment_mode`` forwards as-is.
        * ``loss_mode`` ⇒ ``scuc_loss_factor_warm_start`` tuple (or
          ``None`` for disabled). ``loss_max_iterations`` ⇒
          ``scuc_loss_factor_max_iterations``.
        * ``security_enabled`` controls whether the security loop
          actually runs — when off, iterations clamp to 1 and preseed
          to 0 to keep the loop a no-op while preserving the
          per-iteration cut budget for whatever single round runs.
        * AC SCED tuning fields forward 1:1.
        """
        from markets.go_c3 import GoC3Policy

        ac_reconcile_mode = {
            "scuc": "none",
            "scuc_sced": "dc_dispatch",
            "scuc_ac_sced": "ac_dispatch",
        }[self.solve_mode]

        if self.loss_mode == "disabled":
            scuc_loss_warm_start: tuple[str, float] | None = None
        elif self.loss_mode == "dc_pf":
            scuc_loss_warm_start = ("dc_pf", 0.0)
        else:
            scuc_loss_warm_start = (self.loss_mode, float(self.loss_rate))

        return GoC3Policy(
            formulation="dc",
            ac_reconcile_mode=ac_reconcile_mode,
            commitment_mode=self.commitment_mode,
            lp_solver=self.lp_solver,
            nlp_solver=self.nlp_solver,
            commitment_mip_rel_gap=float(self.mip_gap),
            commitment_time_limit_secs=self.time_limit_secs,
            run_pricing=bool(self.run_pricing),
            scuc_loss_factor_warm_start=scuc_loss_warm_start,
            scuc_loss_factor_max_iterations=int(self.loss_max_iterations),
            scuc_security_max_iterations=(
                int(self.security_max_iterations) if self.security_enabled else 1
            ),
            scuc_security_max_cuts_per_iteration=int(self.security_max_cuts_per_iteration),
            scuc_security_preseed_count_per_period=(
                int(self.security_preseed_count_per_period)
                if self.security_enabled else 0
            ),
            reactive_support_pin_factor=float(self.reactive_support_pin_factor),
            sced_ac_opf_tolerance=self.sced_ac_opf_tolerance,
            sced_ac_opf_max_iterations=self.sced_ac_opf_max_iterations,
            disable_sced_thermal_limits=bool(self.disable_sced_thermal_limits),
            ac_relax_committed_pmin_to_zero=bool(self.ac_relax_committed_pmin_to_zero),
        )

    # Back-compat alias — older callers may still import this name.
    to_market_policy = to_canonical_policy


__all__ = [
    "COMMITMENT_MODES",
    "LOSS_MODES",
    "RtoPolicy",
    "SOLVE_MODES",
]
