// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Shared LP constraint builders for SCED and SCUC formulations.
//!
//! Each builder produces an [`LpBlock`] containing `triplets` with **absolute**
//! row/column indices and `row_lower`/`row_upper` arrays indexed **locally**
//! from `0` to `n_rows - 1`.
//!
//! Callers merge a block into the master arrays via:
//! ```text
//! let block = build_X(..., row_base);
//! all_triplets.extend(block.triplets);   // already have absolute rows
//! all_lo.extend(block.row_lower);        // local, appended in order
//! all_hi.extend(block.row_upper);
//! row_cursor += block.n_rows();
//! ```
//!
//! # Unit conventions
//!
//! SCED stores storage `ch`/`dis` variables in **per-unit** (MW/base_mva).
//! SCUC stores them in **MW**.  Pass `storage_in_pu = true` for SCED.

use std::collections::{HashMap, HashSet};

use surge_network::Network;
use surge_network::market::ReserveDirection;
use surge_network::network::INACTIVE_FLOWGATE_LIMIT_MW;
use surge_sparse::Triplet;

use crate::common::layout::LpBlock;
use crate::common::reserves::ReserveLpLayout;
use crate::common::setup::{DispatchBranchLookup, DispatchSetup, ResolvedMonitoredElement};
use crate::common::spec::DispatchProblemSpec;

// ---------------------------------------------------------------------------
// PAR phase-shift injection
// ---------------------------------------------------------------------------

/// Compute per-bus phase-angle injection vector from PST branches and PAR
/// scheduled-interchange setpoints.
///
/// Returns `pbusinj[i]` in per-unit for `i` in `0..n_bus`.
pub(crate) fn compute_par_injection(
    network: &Network,
    spec: &DispatchProblemSpec<'_>,
    bus_map: &HashMap<u32, usize>,
    n_bus: usize,
    par_branch_set: &HashSet<usize>,
    branch_lookup: &DispatchBranchLookup,
    base: f64,
) -> Vec<f64> {
    let mut pbusinj = vec![0.0_f64; n_bus];

    for (br_idx, branch) in network.branches.iter().enumerate() {
        if par_branch_set.contains(&br_idx) {
            continue;
        }
        if !branch.in_service || branch.x.abs() < 1e-20 || branch.phase_shift_rad.abs() < 1e-12 {
            continue;
        }
        let phi_rad = branch.phase_shift_rad;
        let pf = branch.b_dc() * phi_rad;
        let from_idx = bus_map[&branch.from_bus];
        let to_idx = bus_map[&branch.to_bus];
        pbusinj[from_idx] += pf;
        pbusinj[to_idx] -= pf;
    }

    for ps in spec.par_setpoints {
        if let Some(br) =
            branch_lookup.in_service_branch(network, ps.from_bus, ps.to_bus, ps.circuit.as_str())
        {
            if br.x.abs() < 1e-20 {
                continue;
            }
            let from_idx = bus_map[&ps.from_bus];
            let to_idx = bus_map[&ps.to_bus];
            pbusinj[from_idx] += ps.target_mw / base;
            pbusinj[to_idx] -= ps.target_mw / base;
        }
    }

    pbusinj
}

/// Compute per-bus phase-shift injection from in-service PST branches.
///
/// Unlike [`compute_par_injection`], this does not exclude PAR-controlled
/// branches or add scheduled-interchange setpoints.
pub(crate) fn compute_phase_shift_injection(
    network: &Network,
    bus_map: &HashMap<u32, usize>,
    n_bus: usize,
) -> Vec<f64> {
    let mut pbusinj = vec![0.0_f64; n_bus];

    for branch in &network.branches {
        if !branch.in_service || branch.x.abs() < 1e-20 || branch.phase_shift_rad.abs() < 1e-12 {
            continue;
        }
        let phi_rad = branch.phase_shift_rad;
        let pf = branch.b_dc() * phi_rad;
        let from_idx = bus_map[&branch.from_bus];
        let to_idx = bus_map[&branch.to_bus];
        pbusinj[from_idx] += pf;
        pbusinj[to_idx] -= pf;
    }

    pbusinj
}

/// Compute constant HVDC loss-a injections by bus in per-unit.
pub(crate) fn compute_hvdc_loss_injection(
    spec: &DispatchProblemSpec<'_>,
    hvdc_from_idx: &[Option<usize>],
    n_bus: usize,
    base: f64,
) -> Vec<f64> {
    let mut hvdc_loss_a_bus = vec![0.0_f64; n_bus];

    for (k, hvdc) in spec.hvdc_links.iter().enumerate() {
        if let Some(fi) = hvdc_from_idx.get(k).copied().flatten() {
            hvdc_loss_a_bus[fi] += hvdc.loss_a_mw / base;
        }
    }

    hvdc_loss_a_bus
}

// ---------------------------------------------------------------------------
// Branch thermal flow rows
// ---------------------------------------------------------------------------

/// Single-connection generator buses have a known active transfer even
/// in the system-only model. Count open ties too so closing a switch
/// cannot invalidate the identity. Either terminal can be the leaf.
pub(crate) fn radial_generator_terminals(
    network: &Network,
    bus_map: &HashMap<u32, usize>,
) -> HashMap<usize, (usize, f64)> {
    let mut degree = vec![0usize; network.n_buses()];
    let mut producer = vec![false; network.n_buses()];
    for g in &network.generators {
        if g.in_service
            && !g.is_storage()
            && let Some(&i) = bus_map.get(&g.bus)
        {
            producer[i] = true;
        }
    }
    for branch in &network.branches {
        for bus in [branch.from_bus, branch.to_bus] {
            if let Some(&i) = bus_map.get(&bus) {
                degree[i] += 1;
            }
        }
    }
    network
        .branches
        .iter()
        .enumerate()
        .filter(|(_, br)| br.in_service)
        .filter_map(|(l, br)| {
            [(br.from_bus, 1.), (br.to_bus, -1.)]
                .into_iter()
                .find_map(|(bus, sign)| {
                    let &i = bus_map.get(&bus)?;
                    (producer[i] && degree[i] == 1).then_some((l, (i, sign)))
                })
        })
        .collect()
}

/// Keep a row per constrained branch. With switching the separate
/// flow-definition rows control the angle variables. When nodal balance
/// is omitted, price radial generation directly on its own thermal row.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_thermal_rows(
    network: &Network,
    constrained_branches: &[usize],
    bus_map: &HashMap<u32, usize>,
    col_base: usize,
    row_base: usize,
    theta_off: usize,
    slack_layout: Option<SoftLimitSlackLayout<'_>>,
    base: f64,
    switching_pf_l_cols: Option<&[usize]>,
    injections: Option<&FlowgatePtdfFormCtx<'_>>,
) -> LpBlock {
    let n = constrained_branches.len();
    let mut block = LpBlock {
        triplets: Vec::with_capacity(2 * n),
        row_lower: vec![0.0; n],
        row_upper: vec![0.0; n],
    };

    let radial = injections
        .map(|_| radial_generator_terminals(network, bus_map))
        .unwrap_or_default();
    for (ci, &l) in constrained_branches.iter().enumerate() {
        let br = &network.branches[l];
        let row = row_base + ci;
        let shift = if let (Some(ctx), Some(&(bus, sign))) = (injections, radial.get(&l)) {
            // Terminal P equals net bus injection. Include local withdrawals
            // and exchanges, but no fictitious phase-shifter injection.
            for &(col, scale) in &ctx.bus_to_cols[bus] {
                block.triplets.push(Triplet {
                    row,
                    col,
                    val: sign * scale,
                });
            }
            sign * (ctx.bus_pd_pu[bus]
                + network.buses[bus].shunt_conductance_mw / base
                + ctx.hvdc_loss_a_bus[bus])
        } else {
            if switching_pf_l_cols.is_some() || br.x.abs() < 1e-20 {
                block.row_lower[ci] = -1e30;
                block.row_upper[ci] = 1e30;
                continue;
            }
            let b_val = br.b_dc();
            for (bus, sign) in [(br.from_bus, 1.), (br.to_bus, -1.)] {
                block.triplets.push(Triplet {
                    row,
                    col: col_base + theta_off + bus_map[&bus],
                    val: sign * b_val,
                });
            }
            -b_val * br.phase_shift_rad
        };
        if let Some(slack) = slack_layout {
            if let Some(col) = slack.lower_col(col_base, ci) {
                block.triplets.push(Triplet { row, col, val: 1.0 });
            }
            if let Some(col) = slack.upper_col(col_base, ci) {
                block.triplets.push(Triplet {
                    row,
                    col,
                    val: -1.0,
                });
            }
        }

        let fmax = br.rating_a_mva / base;
        block.row_lower[ci] = -fmax + shift;
        block.row_upper[ci] = fmax + shift;
    }

    block
}

// ---------------------------------------------------------------------------
// Flowgate rows
// ---------------------------------------------------------------------------

/// Per-resource context required to emit a flowgate row in PTDF form
/// (`Σ_i ptdf_eff_i · p_net_inj_i ≤ limit`) when
/// `Flowgate::ptdf_per_bus` is populated. Pass `None` to keep the
/// theta-form code path; callers running in
/// `scuc_disable_bus_power_balance` mode pass `Some(&ctx)` so the
/// PTDF-form path is taken for security cuts whose theta-form would
/// otherwise be vestigial.
///
/// The ctx caches two things that turn `apply_ptdf_form_flowgate_row`
/// from O(rows × all_columns) into O(rows × cut_nnz × cols_per_bus):
///
/// * `bus_pd_pu` — per-bus active load (pu). Same value for every row
///   in this period; computing it inside the row loop allocates an
///   `n_bus`-element vector and walks every load on each call.
/// * `bus_to_cols` — `bus_idx → [(absolute_col, signed_scale)]`. Each
///   entry encodes "this column's coefficient on the bus's net
///   injection is `signed_scale`". A row's triplet for `(bus, col)` is
///   then just `ptdf_coeff × signed_scale`. This lets the row loop
///   iterate the cut's sparse `ptdf_per_bus` directly instead of
///   scanning every generator / load / storage / HVDC band / vbid and
///   probing a hashmap.
pub(crate) struct FlowgatePtdfFormCtx<'a> {
    pub network: &'a Network,
    pub bus_map: &'a HashMap<u32, usize>,
    pub pbusinj: &'a [f64],
    pub hvdc_loss_a_bus: &'a [f64],
    pub base: f64,
    /// Slack column offsets are relative to this absolute LP-column
    /// base; precomputed here so the row-build loop doesn't need to
    /// see the raw layout.
    pub col_base: usize,
    /// Per-bus active load in pu (Σ load.P − Σ injection.P, /base).
    pub bus_pd_pu: Vec<f64>,
    /// Reverse index: bus_idx → list of (absolute LP column, signed
    /// per-unit scale). The triplet for a flowgate row at this bus
    /// becomes `Triplet { row, col, val: ptdf_coeff × signed_scale }`.
    pub bus_to_cols: Vec<Vec<(usize, f64)>>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_flowgate_ptdf_form_ctx<'a>(
    network: &'a Network,
    setup: &'a DispatchSetup,
    gen_indices: &'a [usize],
    gen_bus_idx: &'a [usize],
    spec: &'a DispatchProblemSpec<'a>,
    bus_map: &'a HashMap<u32, usize>,
    pbusinj: &'a [f64],
    hvdc_loss_a_bus: &'a [f64],
    hvdc_from_idx: &'a [Option<usize>],
    hvdc_to_idx: &'a [Option<usize>],
    hvdc_band_offsets: &'a [usize],
    dl_list: &'a [&'a surge_network::market::DispatchableLoad],
    active_vbids: &'a [usize],
    col_base: usize,
    pg_off: usize,
    sto_ch_off: usize,
    sto_dis_off: usize,
    hvdc_off: usize,
    dl_off: usize,
    vbid_off: usize,
    storage_in_pu: bool,
    base: f64,
) -> FlowgatePtdfFormCtx<'a> {
    let n_bus = network.buses.len();

    let bus_pd_mw = network.bus_load_p_mw_with_map(bus_map);
    let bus_pd_pu: Vec<f64> = bus_pd_mw.iter().map(|x| x / base).collect();

    let mut bus_to_cols: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n_bus];

    // Generators (skip storage; their dispatch is via dis/ch columns).
    for (j, &bus_idx) in gen_bus_idx.iter().enumerate() {
        if network.generators[gen_indices[j]].is_storage() {
            continue;
        }
        bus_to_cols[bus_idx].push((col_base + pg_off + j, 1.0));
    }

    // Storage discharge (+inj) / charge (−inj). SCED stores in pu;
    // SCUC stores in MW (caller picks via `storage_in_pu`).
    let sto_scale = if storage_in_pu { 1.0 } else { 1.0 / base };
    for &(s, _, gi) in &setup.storage_gen_local {
        let g = &network.generators[gi];
        if let Some(&bus_idx) = bus_map.get(&g.bus) {
            bus_to_cols[bus_idx].push((col_base + sto_dis_off + s, sto_scale));
            bus_to_cols[bus_idx].push((col_base + sto_ch_off + s, -sto_scale));
        }
    }

    // HVDC bands: positive band = power flows from→to, so withdrawal at
    // from-bus (sign -1) and injection at to-bus minus losses
    // (sign +(1 − loss_b_frac)).
    for (k, hvdc) in spec.hvdc_links.iter().enumerate() {
        if hvdc.is_banded() {
            for (b, band) in hvdc.bands.iter().enumerate() {
                let col = col_base + hvdc_off + hvdc_band_offsets[k] + b;
                if let Some(fi) = hvdc_from_idx[k] {
                    bus_to_cols[fi].push((col, -1.0));
                }
                if let Some(ti) = hvdc_to_idx[k] {
                    bus_to_cols[ti].push((col, 1.0 - band.loss_b_frac));
                }
            }
        } else {
            let col = col_base + hvdc_off + hvdc_band_offsets[k];
            if let Some(fi) = hvdc_from_idx[k] {
                bus_to_cols[fi].push((col, -1.0));
            }
            if let Some(ti) = hvdc_to_idx[k] {
                bus_to_cols[ti].push((col, 1.0 - hvdc.loss_b_frac));
            }
        }
    }

    // Dispatchable load: served amount is a withdrawal (-1 on injection).
    for (k, dl) in dl_list.iter().enumerate() {
        if let Some(&bus_idx) = bus_map.get(&dl.bus) {
            bus_to_cols[bus_idx].push((col_base + dl_off + k, -1.0));
        }
    }

    // Virtual bids: Inc = injection (+1), Dec = withdrawal (-1).
    for (k, &bi) in active_vbids.iter().enumerate() {
        let vb = &spec.virtual_bids[bi];
        if let Some(&bus_idx) = bus_map.get(&vb.bus) {
            let sign = match vb.direction {
                surge_network::market::VirtualBidDirection::Inc => 1.0,
                surge_network::market::VirtualBidDirection::Dec => -1.0,
            };
            bus_to_cols[bus_idx].push((col_base + vbid_off + k, sign));
        }
    }

    FlowgatePtdfFormCtx {
        network,
        bus_map,
        pbusinj,
        hvdc_loss_a_bus,
        base,
        col_base,
        bus_pd_pu,
        bus_to_cols,
    }
}

/// Build flowgate constraint rows.
///
/// `n_rows = fg_rows.len()`.  Local row `ri` corresponds to `fg_rows[ri]`.
///
/// `hour` selects the per-hour limit (pass `0` for SCED).
///
/// `ptdf_ctx` enables the PTDF-form code path described on
/// [`FlowgatePtdfFormCtx`]. When `None`, all flowgate rows fall back
/// to the theta form regardless of any `Flowgate::ptdf_per_bus` data.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_flowgate_rows(
    network: &Network,
    fg_rows: &[usize],
    resolved_flowgates: &[ResolvedMonitoredElement],
    col_base: usize,
    row_base: usize,
    theta_off: usize,
    hvdc_off: usize,
    hvdc_band_offsets: &[usize],
    n_hvdc_links: usize,
    spec: &DispatchProblemSpec<'_>,
    slack_layout: Option<SoftLimitSlackLayout<'_>>,
    base: f64,
    hour: usize,
    ptdf_ctx: Option<&FlowgatePtdfFormCtx<'_>>,
) -> LpBlock {
    let n = fg_rows.len();
    let mut block = LpBlock {
        triplets: Vec::with_capacity(4 * n),
        row_lower: vec![0.0; n],
        row_upper: vec![0.0; n],
    };

    // Sentinel row bounds (pu) used when a flowgate's single-period
    // marker says it's inactive at `hour`. Wide enough to be free.
    let sentinel_pu = INACTIVE_FLOWGATE_LIMIT_MW / base;

    for (ri, &fgi) in fg_rows.iter().enumerate() {
        let fg = &network.flowgates[fgi];
        let row = row_base + ri;

        // Fast path: single-active-period flowgates (security N-1 cuts
        // populated by `build_branch_security_flowgate`) that aren't
        // active at this `hour` become free rows — no coefficient or
        // slack triplets, bounds at `±INACTIVE_FLOWGATE_LIMIT_MW`.
        // Gurobi presolves free rows in O(1). On explicit-N-1 SCUC
        // this skips ~17/18 of the flowgate triplets (617-bus D1 = 8.6M
        // flowgates × 17 inactive hours × ~6 triplets = ~900M triplets
        // saved on the Rust COO matrix). The slack columns still exist
        // in the layout — they simply don't participate in this row's
        // sum, which leaves them at their LB of 0 under the "soft
        // slack with nonnegative domain" convention; objective-side
        // coefficients on those unused slacks never multiply a nonzero
        // primal, so the objective and dual are unchanged.
        //
        // This gate sits above the PTDF-form dispatch on purpose: PTDF
        // rows are emitted at full bus density, so a single-period cut
        // unfiltered would inflate the COO matrix by T× (e.g. T=18 on
        // 617-bus D1) of fully-populated rows.
        if let Some(active) = fg.limit_mw_active_period
            && hour != active as usize
        {
            block.row_lower[ri] = -sentinel_pu;
            block.row_upper[ri] = sentinel_pu;
            continue;
        }

        // PTDF-form path: when the flowgate carries a non-empty
        // `ptdf_per_bus` (populated by the SCUC security loop for
        // cuts emitted in `scuc_disable_bus_power_balance` mode), the
        // constraint is on dispatch variables directly via
        // `Σ_i ptdf_eff_i × p_net_inj_i ≤ limit`. The theta-form
        // fallback below is only correct when per-bus KCL ties theta
        // to pg, which is exactly the case `ptdf_per_bus` is empty for.
        if !fg.ptdf_per_bus.is_empty()
            && let Some(ctx) = ptdf_ctx
        {
            apply_ptdf_form_flowgate_row(ctx, fg, ri, row, slack_layout, &mut block, hour);
            continue;
        }

        let resolved = &resolved_flowgates[fgi];

        for term in &resolved.terms {
            block.triplets.push(Triplet {
                row,
                col: col_base + theta_off + term.from_bus_idx,
                val: term.theta_coeff,
            });
            block.triplets.push(Triplet {
                row,
                col: col_base + theta_off + term.to_bus_idx,
                val: -term.theta_coeff,
            });
        }

        // HVDC coefficients
        for &(hvdc_k, coeff) in &fg.hvdc_coefficients {
            if hvdc_k < n_hvdc_links {
                let hvdc = &spec.hvdc_links[hvdc_k];
                let n_bands = hvdc.n_vars();
                let band_base = hvdc_band_offsets[hvdc_k];
                for b in 0..n_bands {
                    block.triplets.push(Triplet {
                        row,
                        col: col_base + hvdc_off + band_base + b,
                        val: coeff,
                    });
                }
            }
        }
        for &(hvdc_k, band_idx, coeff) in &fg.hvdc_band_coefficients {
            if hvdc_k < n_hvdc_links {
                let hvdc = &spec.hvdc_links[hvdc_k];
                if band_idx < hvdc.n_vars() {
                    let band_base = hvdc_band_offsets[hvdc_k];
                    block.triplets.push(Triplet {
                        row,
                        col: col_base + hvdc_off + band_base + band_idx,
                        val: coeff,
                    });
                }
            }
        }
        if let Some(slack) = slack_layout {
            if fg.breach_sides.allocates_lower_slack()
                && let Some(col) = slack.lower_col(col_base, ri)
            {
                block.triplets.push(Triplet { row, col, val: 1.0 });
            }
            if fg.breach_sides.allocates_upper_slack()
                && let Some(col) = slack.upper_col(col_base, ri)
            {
                block.triplets.push(Triplet {
                    row,
                    col,
                    val: -1.0,
                });
            }
        }

        let fg_limit = fg.effective_limit_mw(hour);
        let fg_rev = fg.effective_reverse_or_forward(hour);
        block.row_lower[ri] = -fg_rev / base - resolved.shift_offset;
        block.row_upper[ri] = fg_limit / base - resolved.shift_offset;
    }

    block
}

/// Emit a single flowgate row in PTDF/pg form. Used by
/// [`build_flowgate_rows`] when `Flowgate::ptdf_per_bus` is non-empty
/// and a [`FlowgatePtdfFormCtx`] was provided.
///
/// The constraint mirrors the theta form's economics but expressed as
/// a direct linear combination of dispatch variables:
///
///   `Σ_i ptdf_eff_i · (pg_i + sto_dis_i − sto_ch_i + Σ_link hvdc_inj_link_i
///                        − dl_i + Σ_vb vbid_inj_i)
///     + slack_lo − slack_hi
///     ∈ [-rev_limit, fwd_limit] − Σ_i ptdf_eff_i · fixed_terms_i`
///
/// where `fixed_terms_i = -(Pd_i + Gs_i)/base − pbusinj_i − hvdc_loss_a_i`
/// is the bus's fixed-load contribution to net injection (moved to the
/// row's RHS bounds). The signs match
/// [`build_power_balance_rows`]: a positive coefficient there means
/// withdrawal (subtract from net injection); a negative means injection
/// (add to net injection). The `ptdf_eff_i × variable` triplet here
/// uses the **injection-side** sign convention.
fn apply_ptdf_form_flowgate_row(
    ctx: &FlowgatePtdfFormCtx<'_>,
    fg: &surge_network::network::Flowgate,
    ri: usize,
    row: usize,
    slack_layout: Option<SoftLimitSlackLayout<'_>>,
    block: &mut LpBlock,
    hour: usize,
) {
    // Drive the row from the cut's sparse `ptdf_per_bus` list. For
    // each (bus, ptdf_coeff) pair, look up the columns that inject at
    // that bus from the precomputed reverse index on the ctx — that
    // turns the row build into O(cut_nnz × cols_per_bus) instead of
    // O(all_columns × hashmap-probe). Bus-number → bus-index lookups
    // that miss this hour's `bus_map` (e.g. a bus that went out of
    // service) are silently dropped, matching the prior behavior.
    let mut rhs_offset = 0.0_f64;
    let mut any_term = false;

    for &(bus_num, ptdf_coeff) in &fg.ptdf_per_bus {
        let Some(&bus_idx) = ctx.bus_map.get(&bus_num) else {
            continue;
        };
        any_term = true;

        for &(col, scale) in &ctx.bus_to_cols[bus_idx] {
            block.triplets.push(Triplet {
                row,
                col,
                val: ptdf_coeff * scale,
            });
        }

        // RHS: fixed contribution to net injection is
        //   -pd - gs - pbusinj - hvdc_loss_a
        // f_l += ptdf × fixed_inj; move to RHS by negating.
        let pd_pu = ctx.bus_pd_pu[bus_idx];
        let gs_pu = ctx.network.buses[bus_idx].shunt_conductance_mw / ctx.base;
        rhs_offset -=
            ptdf_coeff * (-pd_pu - gs_pu - ctx.pbusinj[bus_idx] - ctx.hvdc_loss_a_bus[bus_idx]);
    }

    if !any_term {
        // Bus mapping unusable on this hour: leave the row free so the
        // LP is still solvable. Downstream telemetry warns if a cut
        // ends up like this.
        block.row_lower[ri] = -INACTIVE_FLOWGATE_LIMIT_MW / ctx.base;
        block.row_upper[ri] = INACTIVE_FLOWGATE_LIMIT_MW / ctx.base;
        return;
    }

    // Slack columns: +slack_lo on row, -slack_hi on row so a positive
    // slack absorbs an upward (toward upper-bound) violation and a
    // positive lo-slack absorbs downward (toward lower-bound).
    if let Some(slack) = slack_layout {
        if fg.breach_sides.allocates_lower_slack()
            && let Some(col) = slack.lower_col(ctx.col_base, ri)
        {
            block.triplets.push(Triplet { row, col, val: 1.0 });
        }
        if fg.breach_sides.allocates_upper_slack()
            && let Some(col) = slack.upper_col(ctx.col_base, ri)
        {
            block.triplets.push(Triplet {
                row,
                col,
                val: -1.0,
            });
        }
    }

    let fg_limit_pu = fg.effective_limit_mw(hour) / ctx.base;
    let fg_rev_pu = fg.effective_reverse_or_forward(hour) / ctx.base;
    block.row_upper[ri] = fg_limit_pu + rhs_offset;
    block.row_lower[ri] = -fg_rev_pu + rhs_offset;
}

/// Initialize flowgate nomogram metadata used by tightening loops.
pub(crate) fn init_flowgate_nomogram_data(
    network: &Network,
    fg_rows: &[usize],
    resolved_flowgates: &[ResolvedMonitoredElement],
) -> (Vec<f64>, Vec<f64>) {
    let mut fg_limits = Vec::with_capacity(fg_rows.len());
    let mut fg_shift_offsets = Vec::with_capacity(fg_rows.len());

    for &fgi in fg_rows {
        let fg = &network.flowgates[fgi];
        fg_limits.push(fg.effective_limit_mw(0));
        fg_shift_offsets.push(resolved_flowgates[fgi].shift_offset);
    }

    (fg_limits, fg_shift_offsets)
}

// ---------------------------------------------------------------------------
// Interface rows
// ---------------------------------------------------------------------------

/// Build interface constraint rows.
///
/// `n_rows = iface_rows.len()`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_interface_rows(
    network: &Network,
    iface_rows: &[usize],
    resolved_interfaces: &[ResolvedMonitoredElement],
    col_base: usize,
    row_base: usize,
    theta_off: usize,
    slack_layout: Option<SoftLimitSlackLayout<'_>>,
    base: f64,
    hour: usize,
) -> LpBlock {
    let n = iface_rows.len();
    let mut block = LpBlock {
        triplets: Vec::with_capacity(4 * n),
        row_lower: vec![0.0; n],
        row_upper: vec![0.0; n],
    };

    for (ri, &ii) in iface_rows.iter().enumerate() {
        let iface = &network.interfaces[ii];
        let row = row_base + ri;
        let resolved = &resolved_interfaces[ii];

        for term in &resolved.terms {
            block.triplets.push(Triplet {
                row,
                col: col_base + theta_off + term.from_bus_idx,
                val: term.theta_coeff,
            });
            block.triplets.push(Triplet {
                row,
                col: col_base + theta_off + term.to_bus_idx,
                val: -term.theta_coeff,
            });
        }
        if let Some(slack) = slack_layout {
            if let Some(col) = slack.lower_col(col_base, ri) {
                block.triplets.push(Triplet { row, col, val: 1.0 });
            }
            if let Some(col) = slack.upper_col(col_base, ri) {
                block.triplets.push(Triplet {
                    row,
                    col,
                    val: -1.0,
                });
            }
        }

        block.row_lower[ri] =
            -iface.effective_limit_reverse_mw(hour) / base - resolved.shift_offset;
        block.row_upper[ri] = iface.effective_limit_forward_mw(hour) / base - resolved.shift_offset;
    }

    block
}

// ---------------------------------------------------------------------------
// Power balance rows
// ---------------------------------------------------------------------------

/// Extra power-balance term injected directly into a bus row.
///
/// `col` is an absolute LP column index because some terms, such as SCUC
/// rebound variables, live outside the per-hour column block.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PowerBalanceExtraTerm {
    pub bus_idx: usize,
    pub col: usize,
    pub coeff: f64,
}

/// Linear lower/upper violation slack columns for a row family.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SoftLimitSlackLayout<'a> {
    pub lower_off: usize,
    pub upper_off: usize,
    pub lower_local_by_row: Option<&'a [Option<usize>]>,
    pub upper_local_by_row: Option<&'a [Option<usize>]>,
}

impl SoftLimitSlackLayout<'_> {
    fn lower_col(&self, col_base: usize, row_idx: usize) -> Option<usize> {
        self.lower_local_by_row
            .map(|rows| {
                rows.get(row_idx)
                    .copied()
                    .flatten()
                    .map(|local| col_base + self.lower_off + local)
            })
            .unwrap_or(Some(col_base + self.lower_off + row_idx))
    }

    fn upper_col(&self, col_base: usize, row_idx: usize) -> Option<usize> {
        self.upper_local_by_row
            .map(|rows| {
                rows.get(row_idx)
                    .copied()
                    .flatten()
                    .map(|local| col_base + self.upper_off + local)
            })
            .unwrap_or(Some(col_base + self.upper_off + row_idx))
    }
}

/// Build power balance equality rows (`n_bus` rows).
///
/// Covers B-theta, gen injection (non-storage), storage ch/dis, HVDC,
/// dispatchable loads, virtual bids, and any caller-provided extra bus terms.
/// Row bounds are set to the per-bus RHS:
/// `-(Pd + Gs)/base - pbusinj - hvdc_loss_a`.
///
/// ## Switchable-branch mode
///
/// When `switching_pf_l_cols` is `Some(cols)` (one column per entry in
/// `network.branches`), the y-bus `b·Δθ` branch contribution is
/// replaced by a `pf_l` flow injection: `-pf_l` at the from-bus and
/// `+pf_l` at the to-bus. This is the KCL rewrite that makes the LP
/// respect the `u^on_lt` branch commitment variables — when a branch
/// is off, `pf_l = 0` (enforced by the Big-M flow definition rows)
/// and the branch correctly drops out of both bus injection rows.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_power_balance_rows(
    network: &Network,
    setup: &DispatchSetup,
    gen_indices: &[usize],
    gen_bus_idx: &[usize],
    spec: &DispatchProblemSpec<'_>,
    bus_map: &HashMap<u32, usize>,
    col_base: usize,
    row_base: usize,
    pbusinj: &[f64],
    hvdc_loss_a_bus: &[f64],
    hvdc_from_idx: &[Option<usize>],
    hvdc_to_idx: &[Option<usize>],
    hvdc_band_offsets: &[usize],
    dl_list: &[&surge_network::market::DispatchableLoad],
    active_vbids: &[usize],
    par_branch_set: Option<&HashSet<usize>>,
    extra_terms: &[PowerBalanceExtraTerm],
    theta_off: usize,
    pg_off: usize,
    sto_ch_off: usize,
    sto_dis_off: usize,
    hvdc_off: usize,
    dl_off: usize,
    vbid_off: usize,
    storage_in_pu: bool,
    base: f64,
    switching_pf_l_cols: Option<&[usize]>,
) -> LpBlock {
    let n_bus = network.n_buses();
    let n_storage = setup.n_storage;
    let has_hvdc = !spec.hvdc_links.is_empty();
    let has_dl = !dl_list.is_empty();
    let n_hvdc_terms: usize = spec.hvdc_links.iter().map(|hvdc| 2 * hvdc.n_vars()).sum();

    let mut block = LpBlock {
        triplets: Vec::with_capacity(
            6 * n_bus
                + gen_indices.len()
                + 2 * n_storage
                + n_hvdc_terms
                + dl_list.len()
                + active_vbids.len()
                + extra_terms.len(),
        ),
        row_lower: vec![0.0; n_bus],
        row_upper: vec![0.0; n_bus],
    };

    if let Some(pf_l_cols) = switching_pf_l_cols {
        // Switchable-branch KCL rewrite: replace the y-bus `b·Δθ`
        // contribution with `-pf_l` at from-bus and `+pf_l` at
        // to-bus. When a branch is off, pf_l = 0 (enforced by the
        // Big-M flow definition rows) and the branch cleanly drops
        // out of the bus balance. When on, the Big-M rows tie pf_l
        // to `b·(θ_from − θ_to)` so this formulation is algebraically
        // identical to the y-bus case at every feasible commitment.
        debug_assert_eq!(
            pf_l_cols.len(),
            network.branches.len(),
            "switching_pf_l_cols must have one entry per network.branches"
        );
        for (br_idx, branch) in network.branches.iter().enumerate() {
            if branch.x.abs() < 1e-20
                || par_branch_set.is_some_and(|par_set| par_set.contains(&br_idx))
            {
                continue;
            }
            let from = bus_map[&branch.from_bus];
            let to = bus_map[&branch.to_bus];
            let eq_from = row_base + from;
            let eq_to = row_base + to;
            let pf_col = pf_l_cols[br_idx];
            // -pf_l injection at from-bus (power leaves), +pf_l at to-bus.
            block.triplets.push(Triplet {
                row: eq_from,
                col: pf_col,
                val: -1.0,
            });
            block.triplets.push(Triplet {
                row: eq_to,
                col: pf_col,
                val: 1.0,
            });
        }
    } else {
        // B-theta terms from branch admittances (the pre-B5 y-bus
        // formulation, still the default when `allow_branch_switching
        // = false` and the only mode SCED ever uses).
        for (br_idx, branch) in network.branches.iter().enumerate() {
            if !branch.in_service
                || branch.x.abs() < 1e-20
                || par_branch_set.is_some_and(|par_set| par_set.contains(&br_idx))
            {
                continue;
            }
            let from = bus_map[&branch.from_bus];
            let to = bus_map[&branch.to_bus];
            let b = branch.b_dc();
            let eq_from = row_base + from;
            let eq_to = row_base + to;

            block.triplets.push(Triplet {
                row: eq_from,
                col: col_base + theta_off + to,
                val: -b,
            });
            block.triplets.push(Triplet {
                row: eq_to,
                col: col_base + theta_off + from,
                val: -b,
            });
            block.triplets.push(Triplet {
                row: eq_from,
                col: col_base + theta_off + from,
                val: b,
            });
            block.triplets.push(Triplet {
                row: eq_to,
                col: col_base + theta_off + to,
                val: b,
            });
        }
    }

    // -A_gen: skip storage generators (their injection via dis/ch)
    for (j, &bus_idx) in gen_bus_idx.iter().enumerate() {
        if network.generators[gen_indices[j]].is_storage() {
            continue;
        }
        block.triplets.push(Triplet {
            row: row_base + bus_idx,
            col: col_base + pg_off + j,
            val: -1.0,
        });
    }

    // Storage: dis injects (-scale), ch absorbs (+scale)
    if n_storage > 0 {
        let sto_scale = if storage_in_pu { 1.0 } else { 1.0 / base };
        for &(s, _, gi) in &setup.storage_gen_local {
            let g = &network.generators[gi];
            let bus_idx = bus_map[&g.bus];
            block.triplets.push(Triplet {
                row: row_base + bus_idx,
                col: col_base + sto_dis_off + s,
                val: -sto_scale,
            });
            block.triplets.push(Triplet {
                row: row_base + bus_idx,
                col: col_base + sto_ch_off + s,
                val: sto_scale,
            });
        }
    }

    // HVDC injection
    if has_hvdc {
        for (k, hvdc) in spec.hvdc_links.iter().enumerate() {
            if hvdc.is_banded() {
                for (b, band) in hvdc.bands.iter().enumerate() {
                    let col = col_base + hvdc_off + hvdc_band_offsets[k] + b;
                    if let Some(fi) = hvdc_from_idx[k] {
                        block.triplets.push(Triplet {
                            row: row_base + fi,
                            col,
                            val: 1.0,
                        });
                    }
                    if let Some(ti) = hvdc_to_idx[k] {
                        block.triplets.push(Triplet {
                            row: row_base + ti,
                            col,
                            val: -(1.0 - band.loss_b_frac),
                        });
                    }
                }
            } else {
                let col = col_base + hvdc_off + hvdc_band_offsets[k];
                if let Some(fi) = hvdc_from_idx[k] {
                    block.triplets.push(Triplet {
                        row: row_base + fi,
                        col,
                        val: 1.0,
                    });
                }
                if let Some(ti) = hvdc_to_idx[k] {
                    block.triplets.push(Triplet {
                        row: row_base + ti,
                        col,
                        val: -(1.0 - hvdc.loss_b_frac),
                    });
                }
            }
        }
    }

    // DR dispatchable load: +1 (consumes power)
    if has_dl {
        for (k, dl) in dl_list.iter().enumerate() {
            if let Some(&bus_idx) = bus_map.get(&dl.bus) {
                block.triplets.push(Triplet {
                    row: row_base + bus_idx,
                    col: col_base + dl_off + k,
                    val: 1.0,
                });
            }
        }
    }

    // Virtual bids
    for (k, &bi) in active_vbids.iter().enumerate() {
        let vb = &spec.virtual_bids[bi];
        if let Some(&bus_idx) = bus_map.get(&vb.bus) {
            let coeff = match vb.direction {
                surge_network::market::VirtualBidDirection::Inc => -1.0,
                surge_network::market::VirtualBidDirection::Dec => 1.0,
            };
            block.triplets.push(Triplet {
                row: row_base + bus_idx,
                col: col_base + vbid_off + k,
                val: coeff,
            });
        }
    }

    // Any additional bus injections or withdrawals not covered by the base
    // formulation, such as power-balance penalty slacks or DR rebound terms.
    for term in extra_terms {
        block.triplets.push(Triplet {
            row: row_base + term.bus_idx,
            col: term.col,
            val: term.coeff,
        });
    }

    // Row bounds: equality at -(Pd + Gs)/base - pbusinj - hvdc_loss_a
    let bus_pd_mw = network.bus_load_p_mw_with_map(bus_map);
    for i in 0..n_bus {
        let pd_pu = bus_pd_mw[i] / base;
        let gs_pu = network.buses[i].shunt_conductance_mw / base;
        let rhs = -pd_pu - gs_pu - pbusinj[i] - hvdc_loss_a_bus[i];
        block.row_lower[i] = rhs;
        block.row_upper[i] = rhs;
    }

    block
}

/// Served power from the previous security pass in the same order as
/// the system row. The generation vector includes offline trajectories.
#[derive(Debug, Clone)]
pub(crate) struct LossReference {
    pub pg_mw: Vec<f64>,
    pub served_pu: Vec<f64>,
}

pub(crate) struct SystemRowLossModel<'a> {
    pub lf_per_bus: &'a [f64],
    pub reference: &'a LossReference,
}

fn loss_rate(marginal: f64) -> f64 {
    if marginal.is_finite() && marginal > 1e-4 {
        marginal.min(0.5)
    } else {
        0.
    }
}

// A quadratic loss tangent can predict negative losses far from its
// origin. Allocate the reference losses over nonnegative quantities
// using the positive parts of the capped directional sensitivities.
// L(p,d) = intercept + scale * (sum a_g p_g + sum b_d d).
// Scale down if the reference charges exceed L0, otherwise keep the
// remainder fixed. Both terms stay nonnegative under redispatch and
// L(p0,d0) = L0 even after damping, clipping and a change of slack.
fn calibrate_losses(target: f64, reference_charge: f64) -> (f64, f64) {
    let target = target.max(0.);
    if !reference_charge.is_finite() || reference_charge <= 0. {
        return (0., target);
    }
    let scale = (target / reference_charge).min(1.);
    (scale, (target - scale * reference_charge).max(0.))
}

/// Sum bus balance into a single row. Internal branch flows cancel.
/// The loss intercept goes on the RHS and variable losses on the
/// generation and served demand columns.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_system_power_balance_row(
    network: &Network,
    setup: &DispatchSetup,
    gen_indices: &[usize],
    gen_bus_idx: &[usize],
    spec: &DispatchProblemSpec<'_>,
    bus_map: &HashMap<u32, usize>,
    col_base: usize,
    row: usize,
    pbusinj: &[f64],
    hvdc_loss_a_bus: &[f64],
    hvdc_from_idx: &[Option<usize>],
    hvdc_to_idx: &[Option<usize>],
    hvdc_band_offsets: &[usize],
    dl_list: &[&surge_network::market::DispatchableLoad],
    active_vbids: &[usize],
    extra_terms: &[PowerBalanceExtraTerm],
    pg_off: usize,
    sto_ch_off: usize,
    sto_dis_off: usize,
    hvdc_off: usize,
    dl_off: usize,
    vbid_off: usize,
    storage_in_pu: bool,
    base: f64,
    // `expected_loss_pu` is the per-period system-wide expected loss
    // in per-unit power. It is subtracted from the row RHS so the
    // balance reads `Σ pg = Σ load + Σ expected_loss` in aggregate.
    // Static estimates include only fixed load here. Dispatchable
    // withdrawals pay the same rate on the quantity actually served.
    expected_loss_pu: f64,
    dispatchable_loss_rate: f64,
    // Optional calibrated system loss allocation.
    lf_model: Option<&SystemRowLossModel<'_>>,
) -> LpBlock {
    let n_bus = network.n_buses();
    let n_storage = setup.n_storage;
    let has_hvdc = !spec.hvdc_links.is_empty();
    let n_hvdc_terms: usize = spec.hvdc_links.iter().map(|hvdc| 2 * hvdc.n_vars()).sum();

    let mut block = LpBlock {
        triplets: Vec::with_capacity(
            gen_indices.len()
                + 2 * n_storage
                + n_hvdc_terms
                + dl_list.len()
                + active_vbids.len()
                + extra_terms.len(),
        ),
        row_lower: vec![0.0; 1],
        row_upper: vec![0.0; 1],
    };

    let model = lf_model.filter(|m| {
        m.reference.pg_mw.len() == gen_indices.len()
            && m.reference.served_pu.len() == dl_list.len()
            && m.lf_per_bus.len() == n_bus
    });
    let gen_rate = |m: &SystemRowLossModel<'_>, j: usize| {
        let g = &network.generators[gen_indices[j]];
        if g.is_storage() || g.pmin < 0. {
            0.
        } else {
            loss_rate(m.lf_per_bus[gen_bus_idx[j]])
        }
    };
    let demand_rate = |m: &SystemRowLossModel<'_>, k: usize| {
        let dl = dl_list[k];
        if dl.p_min_pu < 0. {
            return 0.;
        }
        bus_map
            .get(&dl.bus)
            .map_or(0., |&i| loss_rate(-m.lf_per_bus[i]))
    };
    let (scale, expected_loss_pu) = model.map_or((0., expected_loss_pu), |m| {
        let supply = m
            .reference
            .pg_mw
            .iter()
            .enumerate()
            .map(|(j, p)| gen_rate(m, j) * p.max(0.) / base)
            .sum::<f64>();
        let demand = m
            .reference
            .served_pu
            .iter()
            .enumerate()
            .map(|(k, d)| demand_rate(m, k) * d.max(0.))
            .sum::<f64>();
        calibrate_losses(expected_loss_pu, supply + demand)
    });
    for (j, &gi) in gen_indices.iter().enumerate() {
        if network.generators[gi].is_storage() {
            continue;
        }
        let val = -1. + model.map_or(0., |m| scale * gen_rate(m, j));
        block.triplets.push(Triplet {
            row,
            col: col_base + pg_off + j,
            val,
        });
    }

    if n_storage > 0 {
        let sto_scale = if storage_in_pu { 1.0 } else { 1.0 / base };
        // Signed and auxiliary exchanges remain at face value. Their
        // reference losses are included in the period loss estimate.
        for (s, _, _) in setup.storage_gen_local.iter().copied() {
            let val_dis = -sto_scale;
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_dis_off + s,
                val: val_dis,
            });
            // Charge: withdrawal (positive coef) — face value, no LF
            // scaling, mirroring per-bus path.
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_ch_off + s,
                val: sto_scale,
            });
        }
    }

    // HVDC: from-bus +band, to-bus -(1-loss)·band. The two endpoints
    // collapse into a single row, leaving the band's loss term as the
    // net contribution to system balance.
    if has_hvdc {
        for (k, hvdc) in spec.hvdc_links.iter().enumerate() {
            if hvdc.is_banded() {
                for (b, band) in hvdc.bands.iter().enumerate() {
                    let col = col_base + hvdc_off + hvdc_band_offsets[k] + b;
                    if hvdc_from_idx[k].is_some() {
                        // From-bus: withdrawal (+1), face value.
                        block.triplets.push(Triplet { row, col, val: 1.0 });
                    }
                    if hvdc_to_idx[k].is_some() {
                        // To-bus: injection of (1-loss_b_frac), at face value.
                        let raw = -(1.0 - band.loss_b_frac);
                        block.triplets.push(Triplet { row, col, val: raw });
                    }
                }
            } else {
                let col = col_base + hvdc_off + hvdc_band_offsets[k];
                if hvdc_from_idx[k].is_some() {
                    block.triplets.push(Triplet { row, col, val: 1.0 });
                }
                if hvdc_to_idx[k].is_some() {
                    let raw = -(1.0 - hvdc.loss_b_frac);
                    block.triplets.push(Triplet { row, col, val: raw });
                }
            }
        }
    }

    // The static loss estimate covers fixed load in the RHS. Price the
    // same fraction of actual elastic withdrawals here, without forcing
    // the commitment to cover rejected bids. A realized loss override
    // already covers both kinds of load and sets this rate to zero.
    for (k, dl) in dl_list.iter().enumerate() {
        if bus_map.contains_key(&dl.bus) {
            block.triplets.push(Triplet {
                row,
                col: col_base + dl_off + k,
                val: 1.0 + dispatchable_loss_rate + model.map_or(0., |m| scale * demand_rate(m, k)),
            });
        }
    }

    for (k, &bi) in active_vbids.iter().enumerate() {
        let vb = &spec.virtual_bids[bi];
        if bus_map.contains_key(&vb.bus) {
            let raw = match vb.direction {
                surge_network::market::VirtualBidDirection::Inc => -1.0,
                surge_network::market::VirtualBidDirection::Dec => 1.0,
            };
            block.triplets.push(Triplet {
                row,
                col: col_base + vbid_off + k,
                val: raw,
            });
        }
    }

    // Extra terms (e.g. DR rebound) — bus_idx is irrelevant on the
    // system row; just take their column and coefficient.
    for term in extra_terms {
        block.triplets.push(Triplet {
            row,
            col: term.col,
            val: term.coeff,
        });
    }

    // System RHS = Σ_b per-bus RHS − expected_loss (loss is a
    // withdrawal, so it reduces the generation-side RHS the same way
    // load does). The row reads:
    //   `Σ injections  =  − Σ load  − expected_loss`
    // which rearranges to `Σ pg = Σ load + Σ expected_loss`.
    let bus_pd_mw = network.bus_load_p_mw_with_map(bus_map);
    let mut rhs = 0.0_f64;
    for i in 0..n_bus {
        let pd_pu = bus_pd_mw[i] / base;
        let gs_pu = network.buses[i].shunt_conductance_mw / base;
        rhs += -pd_pu - gs_pu - pbusinj[i] - hvdc_loss_a_bus[i];
    }
    rhs -= expected_loss_pu;
    block.row_lower[0] = rhs;
    block.row_upper[0] = rhs;

    block
}

/// Shared DC network row family: thermal, flowgate, interface, and power balance.
#[allow(clippy::too_many_arguments)]
pub(crate) struct DcNetworkRowsInput<'a> {
    pub flow_network: &'a Network,
    pub dispatch_network: &'a Network,
    pub constrained_branches: &'a [usize],
    pub fg_rows: &'a [usize],
    pub resolved_flowgates: &'a [ResolvedMonitoredElement],
    pub iface_rows: &'a [usize],
    pub resolved_interfaces: &'a [ResolvedMonitoredElement],
    pub setup: &'a DispatchSetup,
    pub gen_indices: &'a [usize],
    pub gen_bus_idx: &'a [usize],
    pub spec: &'a DispatchProblemSpec<'a>,
    pub bus_map: &'a HashMap<u32, usize>,
    pub pbusinj: &'a [f64],
    pub hvdc_loss_a_bus: &'a [f64],
    pub hvdc_from_idx: &'a [Option<usize>],
    pub hvdc_to_idx: &'a [Option<usize>],
    pub hvdc_band_offsets: &'a [usize],
    pub dl_list: &'a [&'a surge_network::market::DispatchableLoad],
    pub active_vbids: &'a [usize],
    pub par_branch_set: Option<&'a HashSet<usize>>,
    pub extra_terms: &'a [PowerBalanceExtraTerm],
    pub col_base: usize,
    pub row_base: usize,
    pub theta_off: usize,
    pub pg_off: usize,
    pub sto_ch_off: usize,
    pub sto_dis_off: usize,
    pub hvdc_off: usize,
    pub branch_slack: Option<SoftLimitSlackLayout<'a>>,
    pub flowgate_slack: Option<SoftLimitSlackLayout<'a>>,
    pub interface_slack: Option<SoftLimitSlackLayout<'a>>,
    pub dl_off: usize,
    pub vbid_off: usize,
    pub n_hvdc_links: usize,
    pub storage_in_pu: bool,
    pub base: f64,
    pub hour: usize,
    /// Switchable-branch mode — one absolute LP column per entry in
    /// `network.branches` holding `pf_l_t` for this period. When
    /// `Some`, `build_power_balance_rows` and `build_thermal_rows`
    /// switch to the `pf_l` formulation described on those functions;
    /// when `None`, they use the y-bus formulation.
    pub switching_pf_l_cols: Option<&'a [usize]>,
    /// When `true`, skip emitting the per-bus power-balance row family
    /// entirely. The caller is responsible for emitting a replacement
    /// system-balance row if one is desired. Thermal, flowgate, and
    /// interface rows are still emitted. Used by the SCUC disable-
    /// bus-power-balance path.
    pub skip_bus_balance: bool,
}

pub(crate) fn build_dc_network_rows(input: DcNetworkRowsInput<'_>) -> LpBlock {
    fn append_block(dst: &mut LpBlock, src: LpBlock) {
        dst.triplets.extend(src.triplets);
        dst.row_lower.extend(src.row_lower);
        dst.row_upper.extend(src.row_upper);
    }

    let n_branch_flow = input.constrained_branches.len();
    let n_fg_rows = input.fg_rows.len();
    let n_flow = n_branch_flow + n_fg_rows + input.iface_rows.len();
    let mut block = LpBlock::empty();

    // Build the PTDF-form context only when the SCUC LP runs without
    // per-bus KCL — that's the only case where security cuts populate
    // `Flowgate::ptdf_per_bus` and need a non-theta enforcement path.
    // The constructor precomputes per-bus load and a bus→column reverse
    // index so the per-row triplet emission is O(cut_nnz).
    let ptdf_ctx_owned = if input.skip_bus_balance {
        Some(build_flowgate_ptdf_form_ctx(
            input.dispatch_network,
            input.setup,
            input.gen_indices,
            input.gen_bus_idx,
            input.spec,
            input.bus_map,
            input.pbusinj,
            input.hvdc_loss_a_bus,
            input.hvdc_from_idx,
            input.hvdc_to_idx,
            input.hvdc_band_offsets,
            input.dl_list,
            input.active_vbids,
            input.col_base,
            input.pg_off,
            input.sto_ch_off,
            input.sto_dis_off,
            input.hvdc_off,
            input.dl_off,
            input.vbid_off,
            input.storage_in_pu,
            input.base,
        ))
    } else {
        None
    };
    append_block(
        &mut block,
        build_thermal_rows(
            input.dispatch_network,
            input.constrained_branches,
            input.bus_map,
            input.col_base,
            input.row_base,
            input.theta_off,
            input.branch_slack,
            input.base,
            input.switching_pf_l_cols,
            ptdf_ctx_owned.as_ref(),
        ),
    );

    append_block(
        &mut block,
        build_flowgate_rows(
            input.flow_network,
            input.fg_rows,
            input.resolved_flowgates,
            input.col_base,
            input.row_base + n_branch_flow,
            input.theta_off,
            input.hvdc_off,
            input.hvdc_band_offsets,
            input.n_hvdc_links,
            input.spec,
            input.flowgate_slack,
            input.base,
            input.hour,
            ptdf_ctx_owned.as_ref(),
        ),
    );

    append_block(
        &mut block,
        build_interface_rows(
            input.flow_network,
            input.iface_rows,
            input.resolved_interfaces,
            input.col_base,
            input.row_base + n_branch_flow + n_fg_rows,
            input.theta_off,
            input.interface_slack,
            input.base,
            input.hour,
        ),
    );

    if !input.skip_bus_balance {
        append_block(
            &mut block,
            build_power_balance_rows(
                input.dispatch_network,
                input.setup,
                input.gen_indices,
                input.gen_bus_idx,
                input.spec,
                input.bus_map,
                input.col_base,
                input.row_base + n_flow,
                input.pbusinj,
                input.hvdc_loss_a_bus,
                input.hvdc_from_idx,
                input.hvdc_to_idx,
                input.hvdc_band_offsets,
                input.dl_list,
                input.active_vbids,
                input.par_branch_set,
                input.extra_terms,
                input.theta_off,
                input.pg_off,
                input.sto_ch_off,
                input.sto_dis_off,
                input.hvdc_off,
                input.dl_off,
                input.vbid_off,
                input.storage_in_pu,
                input.base,
                input.switching_pf_l_cols,
            ),
        );
    }

    block
}

// ---------------------------------------------------------------------------
// Generator PWL epiograph rows
// ---------------------------------------------------------------------------

/// Build generator PWL epiograph constraint rows.
///
/// For each PWL generator `k` with local gen index `j`, for each segment:
///   `e_g[k] - slope_pu * Pg[j] >= intercept`
pub(crate) fn build_gen_epiograph_rows(
    setup: &DispatchSetup,
    col_base: usize,
    row_base: usize,
    pg_off: usize,
    e_g_off: usize,
) -> LpBlock {
    let n = setup.n_pwl_rows;
    let mut block = LpBlock {
        triplets: Vec::with_capacity(2 * n),
        row_lower: vec![0.0; n],
        row_upper: vec![0.0; n],
    };

    let mut row_idx = 0usize;
    for (k, (j, segments)) in setup.pwl_gen_info.iter().enumerate() {
        for &(slope_pu, intercept) in segments {
            let row = row_base + row_idx;
            block.triplets.push(Triplet {
                row,
                col: col_base + e_g_off + k,
                val: 1.0,
            });
            block.triplets.push(Triplet {
                row,
                col: col_base + pg_off + j,
                val: -slope_pu,
            });
            block.row_lower[row_idx] = intercept;
            block.row_upper[row_idx] = 1e30;
            row_idx += 1;
        }
    }

    block
}

// ---------------------------------------------------------------------------
// System policy rows
// ---------------------------------------------------------------------------

/// Count CO2-cap and tie-line policy rows across a DC horizon.
pub(crate) fn system_policy_rows(
    tie_line_pairs: &[((usize, usize), f64)],
    spec: &DispatchProblemSpec<'_>,
    n_hours: usize,
) -> usize {
    tie_line_pairs.len() * n_hours + usize::from(spec.co2_cap_t.is_some())
}

#[allow(clippy::too_many_arguments)]
pub(crate) struct DcSystemPolicyRowsInput<'a> {
    pub spec: &'a DispatchProblemSpec<'a>,
    pub hourly_networks: &'a [Network],
    pub effective_co2_rate: &'a [f64],
    pub tie_line_pairs: &'a [((usize, usize), f64)],
    pub hour_col_bases: &'a [usize],
    pub theta_off: usize,
    pub pg_off: usize,
    pub hvdc_off: usize,
    pub hvdc_band_offsets: &'a [usize],
    pub row_base: usize,
    pub base: f64,
    #[allow(dead_code)]
    pub step_h: f64,
}

pub(crate) fn build_system_policy_rows(input: DcSystemPolicyRowsInput<'_>) -> LpBlock {
    let n_hours = input.hourly_networks.len();
    let n_rows = system_policy_rows(input.tie_line_pairs, input.spec, n_hours);
    if n_rows == 0 {
        return LpBlock::empty();
    }

    debug_assert_eq!(input.hour_col_bases.len(), n_hours);

    let mut block = LpBlock {
        triplets: Vec::new(),
        row_lower: vec![0.0; n_rows],
        row_upper: vec![0.0; n_rows],
    };
    let mut local_row = 0usize;

    if let Some(cap_t) = input.spec.co2_cap_t {
        let row = input.row_base + local_row;
        for hour in 0..n_hours {
            let dt_h = input.spec.period_hours(hour);
            let pg_base = input.hour_col_bases[hour] + input.pg_off;
            for (gen_idx, &rate) in input.effective_co2_rate.iter().enumerate() {
                if rate > 0.0 {
                    block.triplets.push(Triplet {
                        row,
                        col: pg_base + gen_idx,
                        val: rate * input.base * dt_h,
                    });
                }
            }
        }
        block.row_lower[local_row] = -1e30;
        block.row_upper[local_row] = cap_t;
        local_row += 1;
    }

    for (hour, hourly_network) in input.hourly_networks.iter().enumerate() {
        let col_base = input.hour_col_bases[hour];
        let bus_map = hourly_network.bus_index_map();
        for &((from_area, _to_area), limit_mw) in input.tie_line_pairs {
            let row = input.row_base + local_row;
            let mut shift_offset = 0.0;
            let (from_area, to_area) = (from_area, _to_area);

            for branch in &hourly_network.branches {
                if !branch.in_service || branch.x.abs() < 1e-20 {
                    continue;
                }
                let Some(&from_idx) = bus_map.get(&branch.from_bus) else {
                    continue;
                };
                let Some(&to_idx) = bus_map.get(&branch.to_bus) else {
                    continue;
                };
                let branch_from_area = input.spec.load_area.get(from_idx).copied();
                let branch_to_area = input.spec.load_area.get(to_idx).copied();
                let coeff = match (branch_from_area, branch_to_area) {
                    (Some(a), Some(b)) if a == from_area && b == to_area => 1.0,
                    (Some(a), Some(b)) if a == to_area && b == from_area => -1.0,
                    _ => continue,
                };
                let theta_coeff = coeff * branch.b_dc();
                block.triplets.push(Triplet {
                    row,
                    col: col_base + input.theta_off + from_idx,
                    val: theta_coeff,
                });
                block.triplets.push(Triplet {
                    row,
                    col: col_base + input.theta_off + to_idx,
                    val: -theta_coeff,
                });
                if branch.phase_shift_rad.abs() > 1e-12 {
                    shift_offset += theta_coeff * branch.phase_shift_rad;
                }
            }

            for (hvdc_k, hvdc) in input.spec.hvdc_links.iter().enumerate() {
                let Some(&from_idx) = bus_map.get(&hvdc.from_bus) else {
                    continue;
                };
                let Some(&to_idx) = bus_map.get(&hvdc.to_bus) else {
                    continue;
                };
                let hvdc_from_area = input.spec.load_area.get(from_idx).copied();
                let hvdc_to_area = input.spec.load_area.get(to_idx).copied();
                let coeff = match (hvdc_from_area, hvdc_to_area) {
                    (Some(a), Some(b)) if a == from_area && b == to_area => 1.0,
                    (Some(a), Some(b)) if a == to_area && b == from_area => -1.0,
                    _ => continue,
                };
                let band_base = input.hvdc_band_offsets[hvdc_k];
                for band_idx in 0..hvdc.n_vars() {
                    block.triplets.push(Triplet {
                        row,
                        col: col_base + input.hvdc_off + band_base + band_idx,
                        val: coeff,
                    });
                }
            }
            block.row_lower[local_row] = -1e30;
            block.row_upper[local_row] = limit_mw / input.base - shift_offset;
            local_row += 1;
        }
    }

    debug_assert_eq!(local_row, n_rows);
    block
}

// ---------------------------------------------------------------------------
// Storage rows
// ---------------------------------------------------------------------------

/// Build all storage constraint rows for one period.
///
/// Row layout (`n_rows` total, returned by [`LpBlock::n_rows`]):
///
/// | Range | Description |
/// |-------|-------------|
/// | `[0..n_sto)` | SoC feasibility (SCED) or SoC dynamics equality (SCUC) |
/// | `[n_sto..2*n_sto)` | Discharge AS coupling: `dis/scale + Σup_R ≤ dis_max/base` |
/// | `[2*n_sto..3*n_sto)` | Charge AS coupling: `ch/scale + Σdn_R ≤ ch_max/base` |
/// | `[3*n_sto..+n_dis_epi)` | Discharge offer epiograph |
/// | `[..+n_ch_epi)` | Charge bid epiograph |
/// | `[..+n_sto)` | Pg linking: `Pg_j = dis/scale - ch/scale` |
///
/// ## `storage_in_pu = true` (SCED)
///
/// ch/dis variables are in p.u. (bounds = MW/base).  SoC row is double-bounded:
/// `soc_min - soc_init ≤ ch·base·η·dt - dis·base/η·dt ≤ soc_max - soc_init`
///
/// ## `storage_in_pu = false` (SCUC)
///
/// ch/dis variables are in MW (bounds in MW).  SoC dynamics row is equality:
/// `soc[t] - ch·η·dt + dis/η·dt = soc_prev`
/// where `soc_prev` comes from `soc_prev_col` (t > 0) or `soc_prev_mwh[s]` (t = 0).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_storage_rows(
    network: &Network,
    setup: &DispatchSetup,
    sto_ch_off: usize,
    sto_dis_off: usize,
    sto_soc_off: usize,
    sto_epi_dis_off: usize,
    sto_epi_ch_off: usize,
    pg_off: usize,
    col_base: usize,
    row_base: usize,
    soc_prev_mwh: &[f64],
    soc_prev_col: Option<usize>,
    dt_hours: f64,
    reserve_layout: &ReserveLpLayout,
    storage_in_pu: bool,
    base: f64,
) -> LpBlock {
    let n_sto = setup.n_storage;
    if n_sto == 0 {
        return LpBlock::empty();
    }
    let use_explicit_soc = storage_in_pu && sto_soc_off != sto_ch_off;

    let n_dis_epi = setup.n_sto_dis_offer_rows;
    let n_ch_epi = setup.n_sto_ch_bid_rows;
    // Foldback cuts — one extra row per storage unit per direction where
    // the threshold is set. Cuts are applied to the (discharge + up-AS)
    // and (charge + down-AS) sums, with the start-of-period SoC driving
    // the RHS: at soc_min the cap is 0 MW, at the threshold it is full.
    let n_fb_dis = setup
        .storage_foldback_discharge_mwh
        .iter()
        .filter(|o| o.is_some())
        .count();
    let n_fb_ch = setup
        .storage_foldback_charge_mwh
        .iter()
        .filter(|o| o.is_some())
        .count();
    let n_rows = n_sto + n_sto + n_sto + n_dis_epi + n_ch_epi + n_sto + n_fb_dis + n_fb_ch;

    let mut block = LpBlock {
        triplets: Vec::with_capacity(
            6 * n_sto + 2 * n_dis_epi + 2 * n_ch_epi + 4 * (n_fb_dis + n_fb_ch),
        ),
        row_lower: vec![0.0; n_rows],
        row_upper: vec![0.0; n_rows],
    };

    // ---- 1. SoC rows ----
    for &(s, _, gi) in &setup.storage_gen_local {
        let g = &network.generators[gi];
        let sto = g
            .storage
            .as_ref()
            .expect("storage_gen_local only contains generators with storage");
        // Asymmetric efficiencies: η_ch applied to the charge leg (SoC gains
        // less than the metered charge MW); 1/η_dis on the discharge leg (SoC
        // loses more than the metered discharge MW).
        let eta_ch = setup.storage_eta_charge[s];
        let eta_dis = setup.storage_eta_discharge[s];
        let row = row_base + s;

        if storage_in_pu && !use_explicit_soc {
            // SCED: ch/dis in p.u., so multiply by base to get MW·h
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_ch_off + s,
                val: base * eta_ch * dt_hours,
            });
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_dis_off + s,
                val: -base / eta_dis * dt_hours,
            });
            let soc_init = soc_prev_mwh[s];
            block.row_lower[s] = sto.soc_min_mwh - soc_init;
            block.row_upper[s] = sto.soc_max_mwh - soc_init;
        } else if storage_in_pu {
            // SCED explicit-SoC variant: ch/dis remain in p.u., soc is in MWh.
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_soc_off + s,
                val: 1.0,
            });
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_ch_off + s,
                val: -base * eta_ch * dt_hours,
            });
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_dis_off + s,
                val: base * dt_hours / eta_dis,
            });
            if let Some(prev_cb) = soc_prev_col {
                block.triplets.push(Triplet {
                    row,
                    col: prev_cb + sto_soc_off + s,
                    val: -1.0,
                });
                block.row_lower[s] = 0.0;
                block.row_upper[s] = 0.0;
            } else {
                let soc_init = soc_prev_mwh[s];
                block.row_lower[s] = soc_init;
                block.row_upper[s] = soc_init;
            }
        } else {
            // SCUC: ch/dis in MW, soc in MWh
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_soc_off + s,
                val: 1.0,
            });
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_ch_off + s,
                val: -eta_ch * dt_hours,
            });
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_dis_off + s,
                val: dt_hours / eta_dis,
            });
            if let Some(prev_cb) = soc_prev_col {
                block.triplets.push(Triplet {
                    row,
                    col: prev_cb + sto_soc_off + s,
                    val: -1.0,
                });
                block.row_lower[s] = 0.0;
                block.row_upper[s] = 0.0;
            } else {
                let soc_init = soc_prev_mwh[s];
                block.row_lower[s] = soc_init;
                block.row_upper[s] = soc_init;
            }
        }
    }

    // ---- 2. Discharge AS coupling ----
    // dis + Σ(up reserve R[j]) ≤ dis_max/base   (all terms in p.u.)
    let dis_scale = if storage_in_pu { 1.0 } else { 1.0 / base };
    for &(s, j, gi) in &setup.storage_gen_local {
        let g = &network.generators[gi];
        let local_row = n_sto + s;
        let row = row_base + local_row;
        block.triplets.push(Triplet {
            row,
            col: col_base + sto_dis_off + s,
            val: dis_scale,
        });
        for ap in &reserve_layout.products {
            if ap.product.direction == ReserveDirection::Up {
                block.triplets.push(Triplet {
                    row,
                    col: col_base + ap.gen_var_offset + j,
                    val: 1.0,
                });
            }
        }
        block.row_lower[local_row] = -1e30;
        block.row_upper[local_row] = g.discharge_mw_max() / base;
    }

    // ---- 3. Charge AS coupling ----
    let ch_scale = if storage_in_pu { 1.0 } else { 1.0 / base };
    for &(s, j, gi) in &setup.storage_gen_local {
        let g = &network.generators[gi];
        let local_row = 2 * n_sto + s;
        let row = row_base + local_row;
        block.triplets.push(Triplet {
            row,
            col: col_base + sto_ch_off + s,
            val: ch_scale,
        });
        for ap in &reserve_layout.products {
            if ap.product.direction == ReserveDirection::Down {
                block.triplets.push(Triplet {
                    row,
                    col: col_base + ap.gen_var_offset + j,
                    val: 1.0,
                });
            }
        }
        block.row_lower[local_row] = -1e30;
        block.row_upper[local_row] = g.charge_mw_max() / base;
    }

    // ---- 4. Discharge offer epiograph ----
    // e_dis[k] - slope × dis[s] ≥ intercept
    let mut epi_idx = 3 * n_sto;
    for (k, (s, segments)) in setup.sto_dis_offer_info.iter().enumerate() {
        for &(slope_pu, intercept) in segments {
            let slope_coeff = if storage_in_pu {
                slope_pu
            } else {
                slope_pu / base
            };
            let row = row_base + epi_idx;
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_epi_dis_off + k,
                val: 1.0,
            });
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_dis_off + s,
                val: -slope_coeff,
            });
            block.row_lower[epi_idx] = intercept;
            block.row_upper[epi_idx] = 1e30;
            epi_idx += 1;
        }
    }

    // ---- 5. Charge bid epiograph ----
    let mut ch_epi_idx = epi_idx;
    for (k, (s, segments)) in setup.sto_ch_bid_info.iter().enumerate() {
        for &(slope_pu, intercept) in segments {
            let slope_coeff = if storage_in_pu {
                slope_pu
            } else {
                slope_pu / base
            };
            let row = row_base + ch_epi_idx;
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_epi_ch_off + k,
                val: 1.0,
            });
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_ch_off + s,
                val: -slope_coeff,
            });
            block.row_lower[ch_epi_idx] = intercept;
            block.row_upper[ch_epi_idx] = 1e30;
            ch_epi_idx += 1;
        }
    }

    // ---- 6. Pg linking ----
    // Pg_j = dis/scale - ch/scale  (scale = 1 for p.u. SCED, 1/base for MW SCUC)
    let link_base = ch_epi_idx;
    let link_scale = if storage_in_pu { 1.0 } else { 1.0 / base };
    for &(s, j, _gi) in &setup.storage_gen_local {
        let local_row = link_base + s;
        let row = row_base + local_row;
        block.triplets.push(Triplet {
            row,
            col: col_base + pg_off + j,
            val: 1.0,
        });
        block.triplets.push(Triplet {
            row,
            col: col_base + sto_dis_off + s,
            val: -link_scale,
        });
        block.triplets.push(Triplet {
            row,
            col: col_base + sto_ch_off + s,
            val: link_scale,
        });
        block.row_lower[local_row] = 0.0;
        block.row_upper[local_row] = 0.0;
    }

    // ---- 7. SoC-dependent power foldback cuts ----
    // At low SoC, the physical discharge cap (plus any up-direction AS
    // reservations) derates linearly to 0 at soc_min. Symmetrically at
    // high SoC for charge + down-AS. Uses the START-of-period SoC (the
    // known constant for t=0, or the previous period's SoC column
    // otherwise) so the cut is a single linear constraint.
    //
    //   discharge cut : (s1 − s0)·(p_dis + Σ R_up) − P_dis_max·soc_start ≤ −P_dis_max·s0
    //   charge    cut : (s3 − s2)·(p_ch  + Σ R_dn) + P_ch_max ·soc_start ≤  P_ch_max ·s3
    //
    // Coefficient scaling mirrors the existing AS-coupling rows: in
    // p.u. mode the p_dis / p_ch / reserve variables are in p.u. and
    // must be multiplied by ``base`` to line up with the MWh SoC term.
    let fb_base_local = link_base + n_sto;
    let mut fb_row_local = fb_base_local;
    let flow_scale = if storage_in_pu { base } else { 1.0 };
    for &(s, j, gi) in &setup.storage_gen_local {
        if let Some(s1_mwh) = setup.storage_foldback_discharge_mwh[s] {
            let g = &network.generators[gi];
            let sto = g.storage.as_ref().expect("storage");
            let s0 = sto.soc_min_mwh;
            let p_max = g.discharge_mw_max();
            let slope = s1_mwh - s0;
            let row = row_base + fb_row_local;
            // Power term
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_dis_off + s,
                val: slope * flow_scale,
            });
            for ap in &reserve_layout.products {
                if ap.product.direction == ReserveDirection::Up {
                    block.triplets.push(Triplet {
                        row,
                        col: col_base + ap.gen_var_offset + j,
                        val: slope * flow_scale,
                    });
                }
            }
            // SoC reference: previous-period column when present, otherwise a constant RHS.
            if let Some(prev_cb) = soc_prev_col {
                block.triplets.push(Triplet {
                    row,
                    col: prev_cb + sto_soc_off + s,
                    val: -p_max,
                });
                block.row_lower[fb_row_local] = -1e30;
                block.row_upper[fb_row_local] = -p_max * s0;
            } else {
                let soc_init = soc_prev_mwh[s];
                block.row_lower[fb_row_local] = -1e30;
                block.row_upper[fb_row_local] = p_max * (soc_init - s0);
            }
            fb_row_local += 1;
        }
    }
    for &(s, j, gi) in &setup.storage_gen_local {
        if let Some(s2_mwh) = setup.storage_foldback_charge_mwh[s] {
            let g = &network.generators[gi];
            let sto = g.storage.as_ref().expect("storage");
            let s3 = sto.soc_max_mwh;
            let p_max = g.charge_mw_max();
            let slope = s3 - s2_mwh;
            let row = row_base + fb_row_local;
            block.triplets.push(Triplet {
                row,
                col: col_base + sto_ch_off + s,
                val: slope * flow_scale,
            });
            for ap in &reserve_layout.products {
                if ap.product.direction == ReserveDirection::Down {
                    block.triplets.push(Triplet {
                        row,
                        col: col_base + ap.gen_var_offset + j,
                        val: slope * flow_scale,
                    });
                }
            }
            if let Some(prev_cb) = soc_prev_col {
                block.triplets.push(Triplet {
                    row,
                    col: prev_cb + sto_soc_off + s,
                    val: p_max,
                });
                block.row_lower[fb_row_local] = -1e30;
                block.row_upper[fb_row_local] = p_max * s3;
            } else {
                let soc_init = soc_prev_mwh[s];
                block.row_lower[fb_row_local] = -1e30;
                block.row_upper[fb_row_local] = p_max * (s3 - soc_init);
            }
            fb_row_local += 1;
        }
    }

    block
}

// ---------------------------------------------------------------------------
// Frequency security rows
// ---------------------------------------------------------------------------

/// Build frequency security constraint rows (0, 1, or 2 rows).
///
/// When `use_binary_inertia = true` (SCUC), the inertia constraint uses the
/// commitment binary `u[j]` instead of `Pg[j]`:
///   `Σ H_i·Sg_i·u_i ≥ h_min_mws`  (units: MW·s)
///
/// When `use_binary_inertia = false` (SCED):
///   `Σ (H_i·Sg_i/Pmax_i) · Pg_i_pu ≥ h_min_mws/base`
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_frequency_rows(
    network: &Network,
    gen_indices: &[usize],
    spec: &DispatchProblemSpec<'_>,
    col_base: usize,
    row_base: usize,
    pg_off: usize,
    base: f64,
    use_binary_inertia: bool,
    u_off: usize,
) -> LpBlock {
    let has_inertia = spec.frequency_security.effective_min_inertia_mws() > 0.0;
    let has_pfr = spec.frequency_security.min_pfr_mw.is_some_and(|v| v > 0.0);
    let n_rows = usize::from(has_inertia) + usize::from(has_pfr);

    if n_rows == 0 {
        return LpBlock::empty();
    }

    let mut block = LpBlock {
        triplets: Vec::with_capacity(gen_indices.len() * n_rows),
        row_lower: vec![0.0; n_rows],
        row_upper: vec![0.0; n_rows],
    };

    let mut local_row = 0usize;

    if has_inertia {
        let h_min_mws = spec.frequency_security.effective_min_inertia_mws();
        let row = row_base + local_row;
        for (j, &gi) in gen_indices.iter().enumerate() {
            let g = &network.generators[gi];
            // Use per-generator H from network data; fall back to the caller-supplied
            // `generator_h_values` vector (indexed by dispatch position j) when the
            // network model does not carry inertia constants.
            let h = g.h_inertia_s.unwrap_or_else(|| {
                spec.frequency_security
                    .generator_h_values
                    .get(j)
                    .copied()
                    .unwrap_or(0.0)
            });
            let sg_mw = g.machine_base_mva;
            if use_binary_inertia {
                let coeff = h * sg_mw;
                if coeff.abs() > 1e-12 {
                    block.triplets.push(Triplet {
                        row,
                        col: col_base + u_off + j,
                        val: coeff,
                    });
                }
            } else {
                let h_coeff = if g.pmax > 1e-6 {
                    h * sg_mw / g.pmax
                } else {
                    0.0
                };
                if h_coeff.abs() > 1e-12 {
                    block.triplets.push(Triplet {
                        row,
                        col: col_base + pg_off + j,
                        val: h_coeff,
                    });
                }
            }
        }
        block.row_lower[local_row] = if use_binary_inertia {
            h_min_mws
        } else {
            h_min_mws / base
        };
        block.row_upper[local_row] = 1e30;
        local_row += 1;
    }

    if has_pfr {
        let pfr_req_pu = spec
            .frequency_security
            .min_pfr_mw
            .expect("has_pfr guards min_pfr_mw.is_some()")
            / base;
        let sum_pmax_pu: f64 = gen_indices
            .iter()
            .map(|&gi| {
                let g = &network.generators[gi];
                if g.pfr_eligible { g.pmax / base } else { 0.0 }
            })
            .sum();
        let row = row_base + local_row;
        for (j, &gi) in gen_indices.iter().enumerate() {
            if network.generators[gi].pfr_eligible {
                block.triplets.push(Triplet {
                    row,
                    col: col_base + pg_off + j,
                    val: -1.0,
                });
            }
        }
        block.row_lower[local_row] = pfr_req_pu - sum_pmax_pu;
        block.row_upper[local_row] = 1e30;
    }

    block
}

// ---------------------------------------------------------------------------
// Block linking rows (DISP-PWR)
// ---------------------------------------------------------------------------

/// Build DISP-PWR block-linking constraint rows (`n_gen` rows).
///
/// **SCED** (`u_off = None`):
///   `Pg[j] - Σᵢ Δᵢ[j] = Pmin[j]/base`  (committed) or `= 0` (uncommitted)
///
/// **SCUC** (`u_off = Some(u)`):
///   `Pg[j] - Σᵢ Δᵢ[j] - (Pmin[j]/base)·u[j] = 0`
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_block_linking_rows(
    setup: &DispatchSetup,
    spec: &DispatchProblemSpec<'_>,
    gen_indices: &[usize],
    network: &Network,
    period: usize,
    col_base: usize,
    row_base: usize,
    pg_off: usize,
    block_off: usize,
    u_off: Option<usize>,
    base: f64,
) -> LpBlock {
    let n_gen = gen_indices.len();
    let mut block = LpBlock {
        triplets: Vec::with_capacity(3 * n_gen + setup.n_block_vars),
        row_lower: vec![0.0; n_gen],
        row_upper: vec![0.0; n_gen],
    };

    for (j, blocks) in setup.gen_blocks.iter().enumerate() {
        let gi = gen_indices[j];
        let g = &network.generators[gi];
        let row = row_base + j;

        block.triplets.push(Triplet {
            row,
            col: col_base + pg_off + j,
            val: 1.0,
        });
        for i in 0..blocks.len() {
            block.triplets.push(Triplet {
                row,
                col: col_base + block_off + setup.gen_block_start[j] + i,
                val: -1.0,
            });
        }

        if let Some(u) = u_off {
            let pmin_pu = g.pmin / base;
            block.triplets.push(Triplet {
                row,
                col: col_base + u + j,
                val: -pmin_pu,
            });
            block.row_lower[j] = 0.0;
            block.row_upper[j] = 0.0;
        } else {
            let is_committed = spec.period(period).is_committed(j);
            let link_rhs = if is_committed { g.pmin / base } else { 0.0 };
            block.row_lower[j] = link_rhs;
            block.row_upper[j] = link_rhs;
        }
    }

    block
}

// ---------------------------------------------------------------------------
// Per-block reserve rows
// ---------------------------------------------------------------------------

/// Build per-block reserve constraint rows.
///
/// For each active product `p`:
///   Linking:  `R[j] - Σᵢ ρᵢ[j] = 0`  (`n_gen` rows per product)
///   Headroom: `Δᵢ[j] + ρᵢ[j] ≤ widthᵢ/base`  (`n_block_vars` rows per product)
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_per_block_reserve_rows(
    setup: &DispatchSetup,
    reserve_layout: &ReserveLpLayout,
    col_base: usize,
    row_base: usize,
    block_off: usize,
    blk_res_off: usize,
    base: f64,
) -> LpBlock {
    let n_active = reserve_layout.products.len();
    let n_gen_blocks = setup.gen_blocks.len();
    let n_block_vars = setup.n_block_vars;
    let n_link = n_gen_blocks * n_active;
    let n_headroom: usize = n_block_vars * n_active;
    let n_rows = n_link + n_headroom;

    let mut block = LpBlock {
        triplets: Vec::with_capacity(3 * n_rows),
        row_lower: vec![0.0; n_rows],
        row_upper: vec![0.0; n_rows],
    };

    let mut cur_local = 0usize;

    for (pi, ap) in reserve_layout.products.iter().enumerate() {
        // Linking rows: R[j] = Σᵢ ρᵢ[j]
        for (j, gen_blocks) in setup.gen_blocks.iter().enumerate() {
            let row = row_base + cur_local;
            block.triplets.push(Triplet {
                row,
                col: col_base + ap.gen_var_offset + j,
                val: 1.0,
            });
            for i in 0..gen_blocks.len() {
                block.triplets.push(Triplet {
                    row,
                    col: col_base + blk_res_off + pi * n_block_vars + setup.gen_block_start[j] + i,
                    val: -1.0,
                });
            }
            block.row_lower[cur_local] = 0.0;
            block.row_upper[cur_local] = 0.0;
            cur_local += 1;
        }

        // Headroom rows: Δᵢ + ρᵢ ≤ widthᵢ/base
        for (j, gen_blocks) in setup.gen_blocks.iter().enumerate() {
            for (i, blk) in gen_blocks.iter().enumerate() {
                let row = row_base + cur_local;
                block.triplets.push(Triplet {
                    row,
                    col: col_base + block_off + setup.gen_block_start[j] + i,
                    val: 1.0,
                });
                block.triplets.push(Triplet {
                    row,
                    col: col_base + blk_res_off + pi * n_block_vars + setup.gen_block_start[j] + i,
                    val: 1.0,
                });
                block.row_lower[cur_local] = f64::NEG_INFINITY;
                block.row_upper[cur_local] = blk.width_mw() / base;
                cur_local += 1;
            }
        }
    }

    block
}

#[cfg(test)]
mod calibrated_loss_tests {
    use super::*;
    #[test]
    fn reference_is_exact_and_redispatch_cannot_create_supply() {
        // Both injection and withdrawal contribute in opposite directions.
        let rates = [loss_rate(0.95), loss_rate(-0.04), loss_rate(-(-0.08))];
        for target in [0., 2.5, 310., 710.] {
            let charge = |g: f64, d: f64| rates[0] * g + rates[1] * 100. + rates[2] * d;
            let (scale, fixed) = calibrate_losses(target, charge(500., 580.));
            assert!((fixed + scale * charge(500., 580.) - target).abs() < 1e-10);
            assert!((0.0..=1.0).contains(&scale));
            for (g, d) in [(0., 0.), (1500., 0.), (0., 1500.)] {
                assert!(fixed + scale * charge(g, d) >= 0.);
            }
        }
        assert_eq!(calibrate_losses(7., 0.), (0., 7.));
    }
}
