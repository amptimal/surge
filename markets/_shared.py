# SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
"""Shared helpers for price-taker market specs under ``markets/``."""

from __future__ import annotations

import dataclasses
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from surge.market import ReserveProductDef


def decouple_reserve_product(product: ReserveProductDef) -> ReserveProductDef:
    """Strip ``balance_products`` and ``shared_limit_products`` from an
    ISO-template reserve product definition.

    Standard ISO product templates declare substitution ladders (e.g. reg-up
    covering spinning reserve's zonal requirement). In a single-site
    price-taker formulation where each cleared MW earns its own forecast
    price, cross-product substitution credits a single MW twice and biases
    the LP toward higher-tier products. Stripping the ladder keeps per-product
    revenue accounting clean while preserving physical cross-product headroom.
    """
    return dataclasses.replace(product, balance_products=(), shared_limit_products=())


__all__ = ["decouple_reserve_product"]
