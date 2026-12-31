// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! SCUC LP re-pricing helpers.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use surge_network::Network;
use surge_opf::backends::{LpOptions, LpResult, LpSolveStatus, SparseProblem};
use tracing::info;

use super::layout::{ScucFozGenInfo, ScucLayout, ScucPhModeInfo};
use super::losses::{ScucLossIterationInput, iterate_loss_factors};
use super::plan::ScucCcPlantInfo;
use super::problem::ScucProblemState;
use crate::common::dc::{
    DcNomogramTighteningInput, DcSolveSession, DcSparseProblemInput, build_sparse_problem,
    solve_sparse_problem, tighten_nomograms,
};
use crate::common::reserves::{ReserveLpLayout, ReserveResults};
use crate::common::setup::ResolvedMonitoredElement;
use crate::common::spec::DispatchProblemSpec;
use crate::error::ScedError;

fn log_scuc_pricing_trace(message: impl AsRef<str>) {
    info!("scuc_pricing: {}", message.as_ref());
}

#[cfg(test)]
fn cap_logic_row_span(
    row_labels: &[String],
    reserve_row_base: usize,
    hour: usize,
) -> Option<std::ops::Range<usize>> {
    let cap_logic_prefix = format!("h{hour}:cap_logic_");
    let mut cap_logic_start = reserve_row_base;
    while cap_logic_start > 0
        && row_labels
            .get(cap_logic_start - 1)
            .is_some_and(|label| label.starts_with(&cap_logic_prefix))
    {
        cap_logic_start -= 1;
    }

    let mut cap_logic_end = reserve_row_base;
    while row_labels
        .get(cap_logic_end)
        .is_some_and(|label| label.starts_with(&cap_logic_prefix))
    {
        cap_logic_end += 1;
    }

    (cap_logic_start < cap_logic_end).then_some(cap_logic_start..cap_logic_end)
}

pub(super) struct PricingSummary {
    pub pricing_converged: bool,
    pub lmp_out: Vec<Vec<f64>>,
    pub dloss_dp_out: Vec<Vec<f64>>,
    pub hourly_reserve_results: Vec<Option<ReserveResults>>,
    pub branch_shadow_prices: Vec<Vec<f64>>,
    pub fg_shadow_prices: Vec<Vec<f64>>,
    pub iface_shadow_prices: Vec<Vec<f64>>,
}

pub(super) struct PricingLpState {
    pub lp_prob: SparseProblem,
}

pub(super) struct PricingRunState<'a> {
    pub primary_state: ScucProblemState<'a>,
    /// Post-repricing LP solution. `None` in the skip-pricing path —
    /// callers that index into `x` / `row_dual` must gate on
    /// `summary.pricing_converged` (always false when `lp_sol` is
    /// None). This avoids a ~few-MB pointless clone of the primary
    /// MIP solution for large cases.
    pub lp_sol: Option<LpResult>,
    pub summary: PricingSummary,
}

pub(super) struct FozBinaryGroup {
    pub delta_offset: usize,
    pub n_segments: usize,
    pub phi_offset: usize,
    pub n_zones: usize,
    pub rho_offset: usize,
}

pub(super) struct PhModeBinaryOffsets {
    pub m_gen_offset: usize,
    pub m_pump_offset: usize,
}

pub(super) struct CcBinaryBlock {
    pub z_block_off: usize,
    pub n_configs: usize,
}

pub(super) struct PricingBinaryMetadata {
    pub foz_groups: Vec<FozBinaryGroup>,
    pub ph_mode_offsets: Vec<PhModeBinaryOffsets>,
    pub cc_blocks: Vec<CcBinaryBlock>,
}

fn fixed_binary_value(x: &[f64], idx: usize) -> f64 {
    if x.get(idx).copied().unwrap_or(0.0) > 0.5 {
        1.0
    } else {
        0.0
    }
}

fn effective_startup_output_cap_pu(
    generator: &surge_network::network::Generator,
    dt_hours: f64,
    hour: usize,
    base: f64,
) -> f64 {
    let startup_cap_pu = generator.startup_ramp_mw_per_period(dt_hours) / base;
    let pmin_pu = generator.pmin / base;
    if hour > 0 && pmin_pu > startup_cap_pu + 1e-12 {
        pmin_pu
    } else {
        startup_cap_pu
    }
}

pub(crate) fn fixed_commitment_trajectory_offset_pu(
    generator: &surge_network::network::Generator,
    spec: &DispatchProblemSpec<'_>,
    hour: usize,
    n_hours: usize,
    startup_active: &[bool],
    shutdown_active: &[bool],
    initial_dispatch_mw: Option<f64>,
    base: f64,
) -> f64 {
    let mut trajectory_pu = 0.0;

    let startup_rate_mw_per_hour = generator.startup_ramp_mw_per_period(1.0);
    if startup_rate_mw_per_hour.is_finite() && startup_rate_mw_per_hour < 1e10 {
        for startup_hour in hour + 1..n_hours {
            if !startup_active.get(startup_hour).copied().unwrap_or(false) {
                continue;
            }
            let trajectory_mw = generator.pmin
                - startup_rate_mw_per_hour
                    * (spec.period_end_hours(startup_hour) - spec.period_end_hours(hour));
            if trajectory_mw > 1e-9 {
                trajectory_pu += trajectory_mw / base;
            }
        }
    }

    let shutdown_rate_mw_per_hour = generator.shutdown_ramp_mw_per_period(1.0);
    if shutdown_rate_mw_per_hour.is_finite() && shutdown_rate_mw_per_hour < 1e10 {
        let initial_shutdown_anchor_mw = initial_dispatch_mw.unwrap_or(generator.pmin);
        for shutdown_hour in 0..=hour {
            if !shutdown_active.get(shutdown_hour).copied().unwrap_or(false) {
                continue;
            }
            let shutdown_anchor_mw = if shutdown_hour == 0 {
                initial_shutdown_anchor_mw
            } else {
                generator.pmin
            };
            let trajectory_mw = shutdown_anchor_mw
                - shutdown_rate_mw_per_hour
                    * (spec.period_end_hours(hour) - spec.period_start_hours(shutdown_hour));
            if trajectory_mw > 1e-9 {
                trajectory_pu += trajectory_mw / base;
            }
        }
    }

    trajectory_pu
}

#[allow(clippy::too_many_arguments, clippy::needless_range_loop)]
fn apply_fixed_commitment_pricing_transform(
    lp_prob: &mut SparseProblem,
    primary_state: &ScucProblemState<'_>,
    spec: &DispatchProblemSpec<'_>,
    layout: &ScucLayout,
    n_bus: usize,
    n_pb_curt_segs: usize,
    n_pb_excess_segs: usize,
    hourly_networks: &[Network],
    gen_indices: &[usize],
    n_hours: usize,
    n_gen: usize,
    dt_hours: f64,
    base: f64,
    enforce_shutdown_deloading: bool,
    offline_commitment_trajectories: bool,
) {
    let skip_bus_pb = spec.scuc_disable_bus_power_balance;
    for t in 0..n_hours {
        if !skip_bus_pb {
            for bus_idx in 0..n_bus {
                for col in [
                    layout.pb_curtailment_bus_col(t, bus_idx),
                    layout.pb_excess_bus_col(t, bus_idx),
                ] {
                    if primary_state
                        .solution
                        .x
                        .get(col)
                        .copied()
                        .unwrap_or(0.0)
                        .abs()
                        <= 1e-9
                    {
                        lp_prob.col_lower[col] = 0.0;
                        lp_prob.col_upper[col] = 0.0;
                    }
                }
            }
            for seg_idx in 0..n_pb_curt_segs {
                let col = layout.pb_curtailment_seg_col(t, seg_idx);
                if primary_state
                    .solution
                    .x
                    .get(col)
                    .copied()
                    .unwrap_or(0.0)
                    .abs()
                    <= 1e-9
                {
                    lp_prob.col_lower[col] = 0.0;
                    lp_prob.col_upper[col] = 0.0;
                }
            }
            for seg_idx in 0..n_pb_excess_segs {
                let col = layout.pb_excess_seg_col(t, seg_idx);
                if primary_state
                    .solution
                    .x
                    .get(col)
                    .copied()
                    .unwrap_or(0.0)
                    .abs()
                    <= 1e-9
                {
                    lp_prob.col_lower[col] = 0.0;
                    lp_prob.col_upper[col] = 0.0;
                }
            }
        }

        for (j, &gi) in gen_indices.iter().enumerate() {
            let generator = &hourly_networks[t].generators[gi];
            let u = fixed_binary_value(&primary_state.solution.x, layout.commitment_col(t, j));
            let v = fixed_binary_value(&primary_state.solution.x, layout.startup_col(t, j));
            let shutdown_next = if t + 1 < n_hours {
                fixed_binary_value(&primary_state.solution.x, layout.shutdown_col(t + 1, j))
            } else {
                0.0
            };
            let startup_schedule: Vec<bool> = (0..n_hours)
                .map(|hour| {
                    fixed_binary_value(&primary_state.solution.x, layout.startup_col(hour, j)) > 0.5
                })
                .collect();
            let shutdown_schedule: Vec<bool> = (0..n_hours)
                .map(|hour| {
                    fixed_binary_value(&primary_state.solution.x, layout.shutdown_col(hour, j))
                        > 0.5
                })
                .collect();

            let mut effective_upper = generator.pmax / base * u;
            let mut effective_lower = generator.pmin / base * u;
            if offline_commitment_trajectories {
                let trajectory_offset_pu = fixed_commitment_trajectory_offset_pu(
                    generator,
                    spec,
                    t,
                    n_hours,
                    &startup_schedule,
                    &shutdown_schedule,
                    spec.prev_dispatch_mw_at(j),
                    base,
                );
                effective_upper += trajectory_offset_pu;
                effective_lower += trajectory_offset_pu;
            }

            if enforce_shutdown_deloading
                && !generator.is_storage()
                && !offline_commitment_trajectories
            {
                let pmax_pu = generator.pmax / base;
                let startup_cap_pu =
                    effective_startup_output_cap_pu(generator, dt_hours, t, base).min(pmax_pu);
                let startup_upper_delta = pmax_pu - startup_cap_pu;
                if startup_upper_delta > 1e-12 {
                    effective_upper -= startup_upper_delta * v;
                }

                let startup_lower_delta = generator.pmin / base - startup_cap_pu.max(0.0);
                if startup_lower_delta > 1e-12 {
                    effective_lower -= startup_lower_delta * v;
                }

                if t + 1 < n_hours {
                    let shutdown_cap_pu =
                        (generator.shutdown_ramp_mw_per_period(dt_hours) / base).min(pmax_pu);
                    let shutdown_upper_delta = pmax_pu - shutdown_cap_pu;
                    if shutdown_upper_delta > 1e-12 {
                        effective_upper -= shutdown_upper_delta * shutdown_next;
                    }

                    let shutdown_lower_delta = generator.pmin / base - shutdown_cap_pu.max(0.0);
                    if shutdown_lower_delta > 1e-12 {
                        effective_lower -= shutdown_lower_delta * shutdown_next;
                    }
                }
            }

            let pg_col = layout.pg_col(t, j);
            if !generator.is_storage() && effective_lower.abs() > 1e-9 {
                let col_start = lp_prob.a_start[pg_col] as usize;
                let col_end = lp_prob.a_start[pg_col + 1] as usize;
                for nz in col_start..col_end {
                    let row = lp_prob.a_index[nz] as usize;
                    let coeff = lp_prob.a_value[nz];
                    if lp_prob.row_lower[row].is_finite() {
                        lp_prob.row_lower[row] -= coeff * effective_lower;
                    }
                    if lp_prob.row_upper[row].is_finite() {
                        lp_prob.row_upper[row] -= coeff * effective_lower;
                    }
                }
                lp_prob.col_lower[pg_col] = 0.0;
                lp_prob.col_upper[pg_col] = (effective_upper - effective_lower).max(0.0);
            } else {
                lp_prob.col_lower[pg_col] = effective_lower.min(effective_upper);
                lp_prob.col_upper[pg_col] = effective_upper.max(effective_lower);
            }

            for col in [
                layout.headroom_slack_col(t, j),
                layout.footroom_slack_col(t, j),
            ] {
                if primary_state
                    .solution
                    .x
                    .get(col)
                    .copied()
                    .unwrap_or(0.0)
                    .abs()
                    <= 1e-9
                {
                    lp_prob.col_lower[col] = 0.0;
                    lp_prob.col_upper[col] = 0.0;
                }
            }
        }

        // Relax only the per-generator rows in the capacity-logic
        // block, keeping the per-product reserve rows (cross-headroom,
        // cross-footroom, energy-coupling, system + zonal balance,
        // offline-headroom) active so their duals are recoverable.
        //
        // The block (built by ``build_capacity_logic_reserve_rows``)
        // is laid out as:
        //   * ``[cap_start, cap_start + n_gen)``           — per-gen headroom
        //     (``pg + R - pmax·u + …``), structurally redundant with
        //     pg / slack column bounds set above.
        //   * ``[cap_start + n_gen, cap_start + 2·n_gen)`` — per-gen footroom,
        //     same redundancy.
        //   * ``[cap_start + 2·n_gen, cap_start + 3·n_gen)`` — commitment-state
        //     (``u_t = u_{t-1} + v − w``) — pure-binary tautology after pinning.
        //   * ``[cap_start + 3·n_gen, cap_start + 4·n_gen)`` — startup/shutdown sum
        //     (``v + w ≤ 1``)             — pure-binary tautology after pinning.
        //   * ``[reserve_row_base, …)``                    — per-product reserve rows
        //     (cross_headroom, cross_footroom, system + zonal balance,
        //     offline_headroom). STRUCTURAL — must stay active.
        //
        // The MIP carries trajectory terms (future startup ramp, past
        // shutdown ramp) on the per-gen headroom/footroom rows that
        // reference future/past binaries. With those binaries pinned
        // and pg-translated, the rows are *almost* implied by column
        // bounds, but a residual mismatch from the trajectory terms
        // can render the pricing LP infeasible. Since the per-gen
        // physical envelopes are already enforced by the pg / slack
        // column bounds set up above, relaxing the per-gen rows here
        // preserves the primal solution while sidestepping that
        // numerical mismatch. The per-product reserve rows downstream
        // are NOT relaxed — they're where the zonal/system duals come
        // from and were the original bug source (everything after
        // ``reserve_row_base`` was being collapsed before this fix).
        let reserve_row_base = primary_state.problem.hour_reserve_row_bases[t];
        let cap_block_start = reserve_row_base
            .checked_sub(4 * n_gen)
            .unwrap_or(reserve_row_base);
        // Sanity check via labels: every relaxed row should still
        // carry the ``cap_logic_`` prefix. If a future refactor moves
        // these rows around without updating the offset arithmetic
        // here, fall back to the broader span lookup so we don't
        // silently relax the wrong rows.
        let cap_logic_prefix = format!("h{t}:cap_logic_");
        let in_cap_logic = |row: usize| {
            primary_state
                .problem
                .row_labels
                .get(row)
                .is_some_and(|label| label.starts_with(&cap_logic_prefix))
        };
        if !(cap_block_start..reserve_row_base).all(in_cap_logic) {
            continue;
        }
        for row in cap_block_start..reserve_row_base {
            lp_prob.row_lower[row] = f64::NEG_INFINITY;
            lp_prob.row_upper[row] = f64::INFINITY;
        }
    }
}

fn dump_pricing_duals(
    path: &Path,
    row_labels: &[String],
    row_lower: &[f64],
    row_upper: &[f64],
    row_dual: &[f64],
) -> std::io::Result<()> {
    let mut writer = BufWriter::new(File::create(path)?);
    writeln!(writer, "row_index\tlabel\trow_lower\trow_upper\trow_dual")?;
    for (row_idx, &dual) in row_dual.iter().enumerate() {
        let label = row_labels.get(row_idx).map(String::as_str).unwrap_or("");
        let lower = row_lower.get(row_idx).copied().unwrap_or(f64::NAN);
        let upper = row_upper.get(row_idx).copied().unwrap_or(f64::NAN);
        writeln!(
            writer,
            "{row_idx}\t{label}\t{lower:.12}\t{upper:.12}\t{dual:.12}",
        )?;
    }
    writer.flush()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn dump_pricing_columns(
    path: &Path,
    layout: &ScucLayout,
    n_gen: usize,
    n_hours: usize,
    col_cost: &[f64],
    col_lower: &[f64],
    col_upper: &[f64],
    col_value: &[f64],
    col_dual: &[f64],
) -> std::io::Result<()> {
    let mut writer = BufWriter::new(File::create(path)?);
    writeln!(
        writer,
        "col_index\tlabel\tcol_cost\tcol_lower\tcol_upper\tcol_value\tcol_dual",
    )?;
    let mut emit = |idx: usize, label: String| -> std::io::Result<()> {
        let cost = col_cost.get(idx).copied().unwrap_or(f64::NAN);
        let lower = col_lower.get(idx).copied().unwrap_or(f64::NAN);
        let upper = col_upper.get(idx).copied().unwrap_or(f64::NAN);
        let value = col_value.get(idx).copied().unwrap_or(f64::NAN);
        let dual = col_dual.get(idx).copied().unwrap_or(f64::NAN);
        writeln!(
            writer,
            "{idx}\t{label}\t{cost:.12e}\t{lower:.12e}\t{upper:.12e}\t{value:.12e}\t{dual:.12e}",
        )
    };
    // Only dump for hour 0 to keep the file small.
    let n_e_g = layout.dispatch.dl - layout.dispatch.e_g;
    let n_dl = layout.dispatch.vbid - layout.dispatch.dl;
    for j in 0..n_gen {
        emit(layout.pg_col(0, j), format!("h0:pg_{j}"))?;
    }
    for k in 0..n_e_g {
        emit(
            layout.col(0, layout.dispatch.e_g + k),
            format!("h0:e_g_{k}"),
        )?;
    }
    for k in 0..n_dl {
        emit(layout.col(0, layout.dispatch.dl + k), format!("h0:dl_{k}"))?;
    }
    let _ = n_hours; // for future expansion
    writer.flush()?;
    Ok(())
}

pub(super) fn build_binary_metadata(
    layout: &ScucLayout,
    foz_gens: &[ScucFozGenInfo],
    ph_mode_infos: &[ScucPhModeInfo],
    cc_infos: &[ScucCcPlantInfo],
) -> PricingBinaryMetadata {
    let foz_groups = foz_gens
        .iter()
        .map(|group| FozBinaryGroup {
            delta_offset: layout.foz_delta + group.delta_local_off,
            n_segments: group.segments.len(),
            phi_offset: layout.foz_phi + group.phi_local_off,
            n_zones: group.zones.len(),
            rho_offset: layout.foz_rho + group.rho_local_off,
        })
        .collect();
    let ph_mode_offsets = ph_mode_infos
        .iter()
        .map(|info| PhModeBinaryOffsets {
            m_gen_offset: layout.ph_mode + info.m_gen_local_off,
            m_pump_offset: layout.ph_mode + info.m_pump_local_off,
        })
        .collect();
    let cc_blocks = cc_infos
        .iter()
        .map(|info| CcBinaryBlock {
            z_block_off: info.z_block_off,
            n_configs: info.n_configs,
        })
        .collect();

    PricingBinaryMetadata {
        foz_groups,
        ph_mode_offsets,
        cc_blocks,
    }
}

pub(super) struct PricingLpInitInput<'a> {
    pub mip_solution: &'a LpResult,
    pub is_fixed_commitment: bool,
    pub layout: &'a ScucLayout,
    pub n_var: usize,
    pub n_row: usize,
    pub n_hours: usize,
    pub n_gen: usize,
    pub cc_var_base: usize,
    pub foz_groups: &'a [FozBinaryGroup],
    pub ph_mode_offsets: &'a [PhModeBinaryOffsets],
    pub cc_blocks: &'a [CcBinaryBlock],
    pub col_cost: Vec<f64>,
    pub col_lower: Vec<f64>,
    pub col_upper: Vec<f64>,
    pub row_lower: Vec<f64>,
    pub row_upper: Vec<f64>,
    pub a_start: Vec<i32>,
    pub a_index: Vec<i32>,
    pub a_value: Vec<f64>,
}

pub(super) fn initialize_pricing_lp(
    input: PricingLpInitInput<'_>,
) -> Result<PricingLpState, ScedError> {
    let mut lp_prob = build_sparse_problem(DcSparseProblemInput {
        n_col: input.n_var,
        n_row: input.n_row,
        col_cost: input.col_cost,
        col_lower: input.col_lower,
        col_upper: input.col_upper,
        row_lower: input.row_lower,
        row_upper: input.row_upper,
        a_start: input.a_start,
        a_index: input.a_index,
        a_value: input.a_value,
        q_start: None,
        q_index: None,
        q_value: None,
        col_names: None,
        row_names: None,
        integrality: None,
    });

    if input.is_fixed_commitment {
        return Ok(PricingLpState { lp_prob });
    }

    for t in 0..input.n_hours {
        for j in 0..input.n_gen {
            for col in [
                input.layout.commitment_col(t, j),
                input.layout.startup_col(t, j),
                input.layout.shutdown_col(t, j),
            ] {
                let fixed = if input.mip_solution.x[col] > 0.5 {
                    1.0
                } else {
                    0.0
                };
                lp_prob.col_lower[col] = fixed;
                lp_prob.col_upper[col] = fixed;
            }
        }

        for fg in input.foz_groups {
            for k in 0..fg.n_segments {
                let idx = input.layout.col(t, fg.delta_offset + k);
                let fixed = if input.mip_solution.x[idx] > 0.5 {
                    1.0
                } else {
                    0.0
                };
                lp_prob.col_lower[idx] = fixed;
                lp_prob.col_upper[idx] = fixed;
            }
            for z in 0..fg.n_zones {
                let phi_idx = input.layout.col(t, fg.phi_offset + z);
                let phi_fixed = if input.mip_solution.x[phi_idx] > 0.5 {
                    1.0
                } else {
                    0.0
                };
                lp_prob.col_lower[phi_idx] = phi_fixed;
                lp_prob.col_upper[phi_idx] = phi_fixed;

                let rho_idx = input.layout.col(t, fg.rho_offset + z);
                let rho_fixed = if input.mip_solution.x[rho_idx] > 0.5 {
                    1.0
                } else {
                    0.0
                };
                lp_prob.col_lower[rho_idx] = rho_fixed;
                lp_prob.col_upper[rho_idx] = rho_fixed;
            }
        }

        for ph in input.ph_mode_offsets {
            for idx in [
                input.layout.col(t, ph.m_gen_offset),
                input.layout.col(t, ph.m_pump_offset),
            ] {
                let fixed = if input.mip_solution.x[idx] > 0.5 {
                    1.0
                } else {
                    0.0
                };
                lp_prob.col_lower[idx] = fixed;
                lp_prob.col_upper[idx] = fixed;
            }
        }
    }

    for block in input.cc_blocks {
        for c in 0..block.n_configs {
            let z_base = input.cc_var_base + block.z_block_off + c * input.n_hours;
            let yup_base = input.cc_var_base
                + block.z_block_off
                + block.n_configs * input.n_hours
                + c * input.n_hours;
            let ydn_base = input.cc_var_base
                + block.z_block_off
                + 2 * block.n_configs * input.n_hours
                + c * input.n_hours;
            for t in 0..input.n_hours {
                for idx in [z_base + t, yup_base + t, ydn_base + t] {
                    let fixed = if input.mip_solution.x[idx] > 0.5 {
                        1.0
                    } else {
                        0.0
                    };
                    lp_prob.col_lower[idx] = fixed;
                    lp_prob.col_upper[idx] = fixed;
                }
            }
        }
    }

    Ok(PricingLpState { lp_prob })
}

pub(super) struct PricingSummaryInput<'a> {
    pub spec: &'a DispatchProblemSpec<'a>,
    pub network: &'a Network,
    pub lp_sol: &'a LpResult,
    pub reserve_layout: &'a ReserveLpLayout,
    pub constrained_branches: &'a [usize],
    pub fg_rows: &'a [usize],
    pub iface_rows: &'a [usize],
    pub n_flow: usize,
    pub n_branch_flow: usize,
    pub n_fg_rows: usize,
    pub hour_row_bases: &'a [usize],
    pub hour_reserve_row_bases: &'a [usize],
    pub n_hours: usize,
    pub n_row: usize,
    pub n_bus: usize,
    pub n_gen: usize,
    pub n_storage: usize,
    pub n_dl: usize,
    pub vars_per_hour: usize,
    pub base: f64,
    /// Per-period marginal loss factors (`[t][bus_idx]`). Empty when
    /// the upstream pricing pass didn't compute them — the system-row
    /// LMP synthesizer treats missing entries as zero, which is the
    /// correct behaviour under `scuc_loss_treatment="scalar_feedback"`
    /// (losses aggregated into the sys-balance RHS, not allocated per
    /// bus). Populated when the penalty-factors treatment ran.
    pub dloss_dp: &'a [Vec<f64>],
    /// Resolved flowgate / interface monitored elements for the system-row
    /// LMP synthesizer to walk back to underlying branch PTDF rows. The
    /// LP layout puts plain branch flow rows first (`n_branch_flow` of
    /// them, indexed by `constrained_branches`), then `fg_rows.len()`
    /// flowgate rows, then `iface_rows.len()` interface rows; each
    /// flowgate / interface row is a weighted sum of monitored branch
    /// flows, and the term list captures the per-branch coefficients.
    pub resolved_flowgates: &'a [ResolvedMonitoredElement],
    pub resolved_interfaces: &'a [ResolvedMonitoredElement],
}

pub(super) struct PricingRunInput<'a> {
    pub network: &'a Network,
    pub solve: &'a DcSolveSession<'a>,
    pub primary_state: ScucProblemState<'a>,
}

fn zero_pricing_summary(n_hours: usize, n_bus: usize) -> PricingSummary {
    PricingSummary {
        pricing_converged: false,
        lmp_out: vec![vec![0.0; n_bus]; n_hours],
        dloss_dp_out: vec![vec![0.0; n_bus]; n_hours],
        hourly_reserve_results: (0..n_hours).map(|_| None).collect(),
        branch_shadow_prices: vec![],
        fg_shadow_prices: vec![],
        iface_shadow_prices: vec![],
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_hourly_reserve_results(
    reserve_layout: &ReserveLpLayout,
    solution: &LpResult,
    row_dual: Option<&[f64]>,
    hour_reserve_row_bases: &[usize],
    n_hours: usize,
    n_gen: usize,
    n_storage: usize,
    n_dl: usize,
    vars_per_hour: usize,
    base: f64,
) -> Vec<Option<ReserveResults>> {
    if reserve_layout.products.is_empty() {
        return (0..n_hours).map(|_| None).collect();
    }

    (0..n_hours)
        .map(|t| {
            let col_base = t * vars_per_hour;
            Some(crate::common::reserves::extract_results(
                reserve_layout,
                &solution.x[col_base..],
                row_dual,
                hour_reserve_row_bases[t],
                n_gen,
                n_storage,
                n_dl,
                base,
            ))
        })
        .collect()
}

fn extract_reserve_awards_without_repricing(
    input: &PricingRunInput<'_>,
) -> Vec<Option<ReserveResults>> {
    let n_hours = input.solve.spec.n_periods;
    let layout_plan = &input.primary_state.problem_plan.model_plan.layout;
    let reserve_layout = &layout_plan.active.reserve_layout;
    let n_gen = input.network.generators.len();
    let n_storage = input
        .network
        .generators
        .iter()
        .filter(|generator| generator.is_storage())
        .count();
    let n_dl = layout_plan.active.dl_list.len();
    let base = input.network.base_mva.max(1.0);

    // Skip path: no duals available and none needed. Passing `None`
    // avoids both the O(n_row) zero-vec allocation and the dual-reading
    // branches inside `extract_results`.
    extract_hourly_reserve_results(
        reserve_layout,
        &input.primary_state.solution,
        None,
        &input.primary_state.problem.hour_reserve_row_bases,
        n_hours,
        n_gen,
        n_storage,
        n_dl,
        layout_plan.vars_per_hour,
        base,
    )
}

fn preserve_primary_reserve_clearing(
    repriced_results: &mut [Option<ReserveResults>],
    primary_results: &[Option<ReserveResults>],
) {
    for (repriced, primary) in repriced_results.iter_mut().zip(primary_results.iter()) {
        match (repriced.as_mut(), primary.as_ref()) {
            (Some(repriced), Some(primary)) => {
                repriced.awards = primary.awards.clone();
                repriced.dl_awards = primary.dl_awards.clone();
                repriced.provided = primary.provided.clone();
                repriced.shortfall = primary.shortfall.clone();
                repriced.zonal_shortfall = primary.zonal_shortfall.clone();
            }
            (None, Some(primary)) => *repriced = Some(primary.clone()),
            _ => {}
        }
    }
}

pub(super) fn skip_pricing(input: PricingRunInput<'_>) -> PricingRunState<'_> {
    let n_hours = input.solve.spec.n_periods;
    let n_bus = input.network.n_buses();
    info!(
        hours = n_hours,
        buses = n_bus,
        "SCUC: skipping LP repricing and emitting zero-valued pricing outputs"
    );
    let hourly_reserve_results = extract_reserve_awards_without_repricing(&input);
    let primary_state = input.primary_state;
    let mut summary = zero_pricing_summary(n_hours, n_bus);
    summary.hourly_reserve_results = hourly_reserve_results;
    PricingRunState {
        // No pricing ran — no LP solution to carry. `pricing_converged`
        // stays false, so downstream readers won't reach in.
        lp_sol: None,
        summary,
        primary_state,
    }
}

/// Re-solve SCUC as an LP with fixed commitment binaries to obtain pricing duals.
pub(super) fn run_pricing(input: PricingRunInput<'_>) -> Result<PricingRunState<'_>, ScedError> {
    let PricingRunInput {
        network,
        solve,
        mut primary_state,
    } = input;
    let spec = &solve.spec;
    let solver = solve.solver.as_ref();
    let setup = &solve.setup;
    let base = solve.base_mva;
    if !primary_state.is_fixed_commitment {
        info!("SCUC: re-solving LP with fixed binaries for LMP extraction");
    }
    let model_plan = primary_state.problem_plan.model_plan;
    let layout_plan = &model_plan.layout;
    let layout = &layout_plan.layout;
    let active_inputs = &layout_plan.active;
    let network_plan = &model_plan.network_plan;
    let variable_plan = &model_plan.variable;
    let n_hours = spec.n_periods;
    let n_bus = network.n_buses();
    let n_gen = setup.n_gen;
    let n_storage = setup.n_storage;
    // Primary (MIP) solution has no duals; we only need award
    // quantities here. Passing None avoids allocating a zero-filled
    // Vec<f64> of `n_row` length for nothing.
    let primary_hourly_reserve_results = extract_hourly_reserve_results(
        &active_inputs.reserve_layout,
        &primary_state.solution,
        None,
        &primary_state.problem.hour_reserve_row_bases,
        n_hours,
        n_gen,
        n_storage,
        active_inputs.dl_list.len(),
        layout_plan.vars_per_hour,
        base,
    );
    let binary_metadata = build_binary_metadata(
        layout,
        &layout_plan.foz_gens,
        &layout_plan.ph_mode_infos,
        &variable_plan.cc_infos,
    );
    let pricing_lp = initialize_pricing_lp(PricingLpInitInput {
        mip_solution: &primary_state.solution,
        is_fixed_commitment: primary_state.is_fixed_commitment,
        layout,
        n_var: variable_plan.n_var,
        n_row: primary_state.problem.n_row,
        n_hours,
        n_gen,
        cc_var_base: variable_plan.cc_var_base,
        foz_groups: &binary_metadata.foz_groups,
        ph_mode_offsets: &binary_metadata.ph_mode_offsets,
        cc_blocks: &binary_metadata.cc_blocks,
        col_cost: primary_state.problem_plan.columns.col_cost.clone(),
        col_lower: primary_state.problem_plan.columns.col_lower.clone(),
        col_upper: primary_state.problem_plan.columns.col_upper.clone(),
        row_lower: primary_state.problem.row_lower.clone(),
        row_upper: primary_state.problem.row_upper.clone(),
        a_start: primary_state.problem.a_start.clone(),
        a_index: primary_state.problem.a_index.clone(),
        a_value: primary_state.problem.a_value.clone(),
    })?;
    let mut lp_prob = pricing_lp.lp_prob;

    apply_fixed_commitment_pricing_transform(
        &mut lp_prob,
        &primary_state,
        spec,
        layout,
        n_bus,
        layout_plan.n_pb_curt_segs,
        layout_plan.n_pb_excess_segs,
        &model_plan.hourly_networks,
        &setup.gen_indices,
        n_hours,
        n_gen,
        spec.dt_hours,
        base,
        input.solve.spec.enforce_shutdown_deloading,
        input.solve.spec.offline_commitment_trajectories,
    );

    let mut lp_sol = solve_sparse_problem(solver, &lp_prob, spec.tolerance, None)?;

    let lp_opts_fast = LpOptions {
        tolerance: spec.tolerance,
        time_limit_secs: None,
        ..Default::default()
    };
    tighten_nomograms(DcNomogramTighteningInput {
        network,
        spec,
        solver,
        lp_opts: &lp_opts_fast,
        lp_sol: &mut lp_sol,
        lp_prob: &mut lp_prob,
        fg_rows: &network_plan.fg_rows,
        fg_limits: &mut primary_state.problem_plan.network_rows.fg_limits,
        compute_flow_mw: |_, fgi, lp_sol| {
            let resolved = &setup.resolved_flowgates[fgi];
            let mut worst = 0.0_f64;
            for t in 0..n_hours {
                let mut flow_pu = 0.0;
                for term in &resolved.terms {
                    flow_pu += term.theta_coeff
                        * (lp_sol.x[layout.theta_col(t, term.from_bus_idx)]
                            - lp_sol.x[layout.theta_col(t, term.to_bus_idx)]);
                }
                let flow_mw = flow_pu * base;
                if flow_mw.abs() > worst.abs() {
                    worst = flow_mw;
                }
            }
            worst
        },
        apply_limit: |lp_prob, ri, new_limit| {
            for t in 0..n_hours {
                let row = primary_state.problem.hour_row_bases[t]
                    + primary_state.problem.n_branch_flow
                    + ri;
                lp_prob.row_lower[row] = -new_limit / base
                    - primary_state.problem_plan.network_rows.fg_shift_offsets[ri];
                lp_prob.row_upper[row] =
                    new_limit / base - primary_state.problem_plan.network_rows.fg_shift_offsets[ri];
            }
        },
    })?;

    // Pricing LP runs its own (fresh) loss-factor iteration against
    // the pricing problem matrix — build a dedicated prep struct for
    // it rather than reusing the SCUC primary-solve prep (different
    // SparseProblem, different `a_value` positions). No warm start is
    // supplied here: pricing is a one-shot LP re-solve that already
    // inherits the SCUC commitment, so the initial coefficients are
    // already close to the converged loss-adjusted state via the
    // prior SCUC iteration's outputs.
    //
    // Skipped entirely when per-bus balance is disabled — loss
    // factors require the per-bus KCL rows to read and adjust.
    let n_flow_pricing = primary_state.problem.n_branch_flow
        + primary_state.problem.n_fg_rows
        + network_plan.iface_rows.len();
    let dloss_dp_out: Vec<Vec<f64>> = if spec.scuc_disable_bus_power_balance {
        // Per-bus balance is disabled, so loss-factor refinement
        // (which rewrites per-bus pg coefficients and bus-balance
        // RHS) is not applicable. `lp_sol` already holds the solved
        // (and nomogram-tightened) pricing LP with expected losses
        // baked into the system-balance RHS.
        vec![vec![0.0_f64; n_bus]; n_hours]
    } else {
        let pricing_prep = crate::scuc::losses::build_loss_factor_prep(
            &lp_prob,
            &model_plan.hourly_networks,
            &solve.bus_map,
            layout,
            &setup.gen_bus_idx,
            &primary_state.problem.hour_row_bases,
            n_flow_pricing,
            n_bus,
        )?;
        let loss_result = iterate_loss_factors(
            ScucLossIterationInput {
                solver,
                spec,
                hourly_networks: &model_plan.hourly_networks,
                bus_map: &solve.bus_map,
                layout,
                gen_bus_idx: &setup.gen_bus_idx,
                hour_row_bases: &primary_state.problem.hour_row_bases,
                n_flow: n_flow_pricing,
                n_bus,
                time_limit_secs: None,
                problem: &mut lp_prob,
                solution: &mut lp_sol,
            },
            &pricing_prep,
            None,
        )?;
        loss_result.dloss_dp
    };

    if let Some(path) = std::env::var_os("SURGE_DEBUG_DUMP_SCUC_PRICING_DUALS") {
        let path = Path::new(&path);
        dump_pricing_duals(
            path,
            &primary_state.problem.row_labels,
            &lp_prob.row_lower,
            &lp_prob.row_upper,
            &lp_sol.row_dual,
        )
        .map_err(|err| {
            ScedError::SolverError(format!(
                "failed to dump SCUC pricing duals to {}: {err}",
                path.display()
            ))
        })?;
        info!(path = %path.display(), "SCUC pricing: dumped pricing duals");
    }
    if let Some(path) = std::env::var_os("SURGE_DEBUG_DUMP_SCUC_PRICING_COLS") {
        let path = Path::new(&path);
        dump_pricing_columns(
            path,
            layout,
            n_gen,
            n_hours,
            &lp_prob.col_cost,
            &lp_prob.col_lower,
            &lp_prob.col_upper,
            &lp_sol.x,
            &lp_sol.col_dual,
        )
        .map_err(|err| {
            ScedError::SolverError(format!(
                "failed to dump SCUC pricing columns to {}: {err}",
                path.display()
            ))
        })?;
        info!(path = %path.display(), "SCUC pricing: dumped pricing columns");
    }
    if std::env::var_os("SURGE_DEBUG_SCUC_PRICING_LP_STATS").is_some() {
        // Quick stats on the pricing LP to verify scale.
        let max_cost = lp_prob
            .col_cost
            .iter()
            .fold(0.0_f64, |a, &b| a.max(b.abs()));
        let nz_costs = lp_prob.col_cost.iter().filter(|c| c.abs() > 1e-12).count();
        let max_dual = lp_sol.row_dual.iter().fold(0.0_f64, |a, &b| a.max(b.abs()));
        let max_neg_dual = lp_sol
            .row_dual
            .iter()
            .fold(0.0_f64, |a, &b| if b < a { b } else { a });
        let min_pos_dual = lp_sol
            .row_dual
            .iter()
            .filter(|&&b| b > 0.0)
            .fold(f64::INFINITY, |a, &b| if b < a { b } else { a });
        log_scuc_pricing_trace(format!(
            "lp_stats objective={:.6e} n_var={} n_row={} max|col_cost|={:.6e} nonzero_costs={} max|row_dual|={:.6e} max_neg_dual={:.6e} min_pos_dual={:.6e}",
            lp_sol.objective,
            lp_prob.n_col,
            lp_prob.n_row,
            max_cost,
            nz_costs,
            max_dual,
            max_neg_dual,
            min_pos_dual,
        ));

        // Sample bus balance row dual at hour 0 and the e_g col cost at first PWL gen
        let h0_balance_base = primary_state.problem.hour_row_bases[0]
            + primary_state.problem.n_branch_flow
            + primary_state.problem.n_fg_rows
            + primary_state.problem.n_branch_flow.saturating_sub(0);
        let _ = h0_balance_base; // computed via labels below
        // Find row labeled h0:bus_0 to be safe across different layouts
        if let Some(bus0_row) = primary_state
            .problem
            .row_labels
            .iter()
            .position(|s| s == "h0:bus_0")
        {
            log_scuc_pricing_trace(format!(
                "h0_bus_0 row_dual={:.6e} row_lower={:.6e} row_upper={:.6e}",
                lp_sol.row_dual[bus0_row], lp_prob.row_lower[bus0_row], lp_prob.row_upper[bus0_row]
            ));
        }
        if let Some(eg0_col) = (0..n_gen).find_map(|j| {
            let pg = layout.pg_col(0, j);
            if lp_prob.col_lower[pg].is_finite() && lp_prob.col_upper[pg] > lp_prob.col_lower[pg] {
                Some(pg)
            } else {
                None
            }
        }) {
            log_scuc_pricing_trace(format!(
                "sample_pg col={eg0_col} cost={:.6e} lower={:.6e} upper={:.6e} value={:.6e}",
                lp_prob.col_cost[eg0_col],
                lp_prob.col_lower[eg0_col],
                lp_prob.col_upper[eg0_col],
                lp_sol.x[eg0_col],
            ));
        }
        // First few e_g vars (epigraph variable per PWL gen)
        let n_e_g = layout.dispatch.dl - layout.dispatch.e_g;
        for k in 0..n_e_g.min(3) {
            let col = layout.col(0, layout.dispatch.e_g + k);
            log_scuc_pricing_trace(format!(
                "sample_e_g col={col} k={k} cost={:.6e} lower={:.6e} upper={:.6e} value={:.6e}",
                lp_prob.col_cost[col],
                lp_prob.col_lower[col],
                lp_prob.col_upper[col],
                lp_sol.x[col],
            ));
        }
    }

    let mut summary = extract_pricing_summary(PricingSummaryInput {
        spec,
        network,
        lp_sol: &lp_sol,
        reserve_layout: &active_inputs.reserve_layout,
        constrained_branches: &network_plan.constrained_branches,
        fg_rows: &network_plan.fg_rows,
        iface_rows: &network_plan.iface_rows,
        n_flow: primary_state.problem.n_branch_flow
            + primary_state.problem.n_fg_rows
            + network_plan.iface_rows.len(),
        n_branch_flow: primary_state.problem.n_branch_flow,
        n_fg_rows: primary_state.problem.n_fg_rows,
        hour_row_bases: &primary_state.problem.hour_row_bases,
        hour_reserve_row_bases: &primary_state.problem.hour_reserve_row_bases,
        n_hours,
        n_row: primary_state.problem.n_row,
        n_bus,
        n_gen,
        n_storage,
        n_dl: active_inputs.dl_list.len(),
        vars_per_hour: layout_plan.vars_per_hour,
        base,
        dloss_dp: &dloss_dp_out,
        resolved_flowgates: &setup.resolved_flowgates,
        resolved_interfaces: &setup.resolved_interfaces,
    });
    preserve_primary_reserve_clearing(
        &mut summary.hourly_reserve_results,
        &primary_hourly_reserve_results,
    );
    summary.dloss_dp_out = dloss_dp_out;

    Ok(PricingRunState {
        primary_state,
        lp_sol: Some(lp_sol),
        summary,
    })
}

/// Synthesize per-bus LMPs in `scuc_disable_bus_power_balance=true` mode.
///
/// In this mode the SCUC LP carries a single `sys_balance` row per period
/// instead of `n_bus` per-bus KCL rows, so the LP duals don't directly
/// expose locational prices. We reconstruct them from the standard ISO
/// decomposition:
///
/// ```text
///     LMP[i] = λ_sys · (1 + dloss_dp[i]) + Σ_k (μ_k · SF_{k,i})
/// ```
///
/// where:
/// * **λ_sys** is the single `sys_balance` row dual, after dividing by
///   `base_mva` (so it lands in $/MWh).
/// * **μ_k** are the binding flow-row duals (also $/MWh after the
///   `base_mva` divide). The flow-row block holds, in order,
///   `n_branch_flow` per-branch thermal rows then `n_fg_rows` flowgate
///   rows then `n_iface_rows` interface rows. All three families
///   contribute. Plain branch rows: `SF_k = PTDF_branch[k, :]`.
///   Flowgate / interface rows: each is a weighted sum
///   `Σ_term theta_coeff_term · (θ_from − θ_to)` of monitored branches,
///   so the effective shift factor at bus i is
///   `Σ_term (theta_coeff_term / b_dc_term) · PTDF_branch[term_branch, i]`
///   — algebraic simplification: `theta_coeff = coeff · b_dc` so the
///   `b_dc` cancels and we end up with the bare user-supplied
///   coefficient times the underlying branch's PTDF row.
/// * **SF_{k,i}** is the shift factor (PTDF) of constraint k w.r.t. an
///   injection at bus i. Standard `surge_dc::compute_ptdf` returns
///   exactly this matrix for monitored branches, indexed
///   `(branch_idx, bus_idx)` over all buses in `network.buses` order.
/// * **dloss_dp[i]** is the marginal loss factor at bus i. Empty under
///   `scuc_loss_treatment="scalar_feedback"` (losses aggregated into the
///   sys-balance RHS — a system-level adjustment that's already in
///   λ_sys); populated under the penalty-factors treatment so the LMP
///   carries a per-bus loss component. Missing entries treated as zero.
///
/// Sign convention: surge's LP backends already negate raw solver duals
/// into the standard Lagrange form `d(obj_pu)/d(rhs_pu)`. Dividing by
/// base_mva then converts both balance and flow row duals to $/MWh.
/// PTDF rows give `∂flow_pu/∂P_inj_pu` (dimensionless and unit-invariant
/// under base scaling), so the formula above stays in $/MWh throughout
/// without further scaling.
///
/// Returns one `Vec<f64>` per period, length `n_bus`. With no binding
/// flow rows and zero dloss_dp every bus collapses to λ_sys — exactly
/// the lossless copperplate answer. Earlier code returned
/// `[λ_sys, 0, 0, …]` here because it was reading n_bus duals starting
/// at the single sys_balance row, spilling 72 reads into neighbouring
/// row families (cap_logic / pwl) whose duals happened to be zero.
#[allow(clippy::too_many_arguments)]
fn synthesize_system_row_lmps(
    network: &Network,
    constrained_branches: &[usize],
    fg_rows: &[usize],
    iface_rows: &[usize],
    resolved_flowgates: &[ResolvedMonitoredElement],
    resolved_interfaces: &[ResolvedMonitoredElement],
    row_dual: &[f64],
    hour_row_bases: &[usize],
    n_branch_flow: usize,
    n_fg_rows: usize,
    n_flow: usize,
    n_bus: usize,
    n_hours: usize,
    dloss_dp: &[Vec<f64>],
    base: f64,
) -> Vec<Vec<f64>> {
    use std::collections::BTreeSet;
    use surge_dc::{PtdfRequest, compute_ptdf};

    // PTDF set: union of constrained-branch indices plus every branch
    // referenced by a flowgate or interface monitored term. SCUC SW0
    // holds topology constant across the horizon so a single compute
    // serves every period; SW1 mutates topology between periods, but
    // the SCUC pricing LP post-fixes the binary in-service decisions
    // before we read duals, so the network passed in here is already
    // the post-commitment network and a single PTDF still applies. If a
    // future caller drives this with distinct topologies per period
    // they'll need to hoist this into the per-period loop — flagged
    // here for discoverability.
    let mut ptdf_branch_set: BTreeSet<usize> = constrained_branches.iter().copied().collect();
    for fg in resolved_flowgates.iter().chain(resolved_interfaces.iter()) {
        for term in &fg.terms {
            ptdf_branch_set.insert(term.branch_idx);
        }
    }
    let ptdf = if ptdf_branch_set.is_empty() {
        None
    } else {
        let monitored: Vec<usize> = ptdf_branch_set.iter().copied().collect();
        match compute_ptdf(network, &PtdfRequest::for_branches(&monitored)) {
            Ok(rows) => Some(rows),
            Err(err) => {
                tracing::warn!(
                    %err,
                    n_monitored = monitored.len(),
                    "system-row LMP synthesis: PTDF compute failed; LMPs will skip the \
                     congestion component (energy + loss only)"
                );
                None
            }
        }
    };

    // Helper: add `weight · PTDF[branch_idx, :]` to `lmp` in place.
    let accumulate = |lmp: &mut [f64],
                      max_contrib: &mut f64,
                      weight: f64,
                      branch_idx: usize,
                      ptdf: &surge_dc::PtdfRows| {
        let Some(ptdf_row) = ptdf.row(branch_idx) else {
            return;
        };
        for (i, slot) in lmp.iter_mut().enumerate() {
            let contrib = weight * ptdf_row.get(i).copied().unwrap_or(0.0);
            if contrib.abs() > *max_contrib {
                *max_contrib = contrib.abs();
            }
            *slot += contrib;
        }
    };

    let mut lmp_out = Vec::with_capacity(n_hours);
    for (t, &row_base) in hour_row_bases.iter().enumerate() {
        // Single balance row sits at `row_base + n_flow` in this mode
        // (after the `n_flow` block of branch / flowgate / interface
        // rows). Refer to `scuc::problem::count_rows` for the layout
        // contract.
        let lambda_sys = row_dual.get(row_base + n_flow).copied().unwrap_or(0.0) / base;

        // Energy + loss components — uniform per island modulo the
        // per-bus loss factor. ``dloss_dp[t]`` is empty under
        // scalar_feedback (pricing.rs zeros it when
        // scuc_disable_bus_power_balance=true), in which case every bus
        // starts at lambda_sys.
        let dloss_t = dloss_dp.get(t).map(|v| v.as_slice()).unwrap_or(&[]);
        let mut lmp: Vec<f64> = (0..n_bus)
            .map(|i| {
                let dloss_i = dloss_t.get(i).copied().unwrap_or(0.0);
                lambda_sys * (1.0 + dloss_i)
            })
            .collect();

        let mut binding_branch = 0usize;
        let mut binding_fg = 0usize;
        let mut binding_iface = 0usize;
        let mut max_contrib = 0.0_f64;
        if let Some(ptdf) = ptdf.as_ref() {
            // (a) Plain per-branch flow rows.
            for k in 0..n_branch_flow {
                let mu_k = row_dual.get(row_base + k).copied().unwrap_or(0.0) / base;
                if mu_k.abs() < 1e-12 {
                    continue;
                }
                binding_branch += 1;
                let branch_idx = constrained_branches.get(k).copied().unwrap_or(usize::MAX);
                accumulate(&mut lmp, &mut max_contrib, mu_k, branch_idx, ptdf);
            }
            // (b) Flowgate rows. Each row is a weighted sum of branch
            // flows; the LMP contribution at bus i is
            // `μ_fg · Σ_term coeff_term · PTDF_branch[term, i]`. The
            // bare coefficient is recovered as `theta_coeff / b_dc` —
            // see the function-level docstring for the algebra.
            let fg_row_base = row_base + n_branch_flow;
            for (fg_local_idx, &fg_idx) in fg_rows.iter().enumerate().take(n_fg_rows) {
                let mu_fg = row_dual
                    .get(fg_row_base + fg_local_idx)
                    .copied()
                    .unwrap_or(0.0)
                    / base;
                if mu_fg.abs() < 1e-12 {
                    continue;
                }
                let Some(resolved) = resolved_flowgates.get(fg_idx) else {
                    continue;
                };
                binding_fg += 1;
                for term in &resolved.terms {
                    let b_dc = network
                        .branches
                        .get(term.branch_idx)
                        .map(|br| br.b_dc())
                        .unwrap_or(0.0);
                    if b_dc.abs() < 1e-15 {
                        continue;
                    }
                    let coeff = term.theta_coeff / b_dc;
                    accumulate(
                        &mut lmp,
                        &mut max_contrib,
                        mu_fg * coeff,
                        term.branch_idx,
                        ptdf,
                    );
                }
            }
            // (c) Interface rows — same shape as flowgates, indexed via
            // `iface_rows` so filtered/inactive interfaces never read past
            // the interface block into the `sys_balance` row.
            let iface_row_base = row_base + n_branch_flow + n_fg_rows;
            let max_iface_rows = n_flow.saturating_sub(n_branch_flow + n_fg_rows);
            for (iface_local_idx, &iface_idx) in iface_rows.iter().enumerate().take(max_iface_rows)
            {
                let mu_if = row_dual
                    .get(iface_row_base + iface_local_idx)
                    .copied()
                    .unwrap_or(0.0)
                    / base;
                if mu_if.abs() < 1e-12 {
                    continue;
                }
                let Some(resolved) = resolved_interfaces.get(iface_idx) else {
                    continue;
                };
                binding_iface += 1;
                for term in &resolved.terms {
                    let b_dc = network
                        .branches
                        .get(term.branch_idx)
                        .map(|br| br.b_dc())
                        .unwrap_or(0.0);
                    if b_dc.abs() < 1e-15 {
                        continue;
                    }
                    let coeff = term.theta_coeff / b_dc;
                    accumulate(
                        &mut lmp,
                        &mut max_contrib,
                        mu_if * coeff,
                        term.branch_idx,
                        ptdf,
                    );
                }
            }
        }
        // Diagnostic dump: enable with `SURGE_DEBUG_SYSROW_LMP=1` to
        // see per-period λ_sys, binding-row counts, and resulting LMP
        // spread on the system-row pricing path. Useful when triaging
        // "why are LMPs flat across buses?" — branch=0 fg=0 iface=0 on
        // a hour means no congestion was binding (correct uniform
        // answer), while non-zero binding counts show locational
        // structure flowing into the LMPs.
        if std::env::var_os("SURGE_DEBUG_SYSROW_LMP").is_some() {
            if t == 0 {
                eprintln!(
                    "sysrow_lmp config: n_branch_flow={n_branch_flow} n_fg_rows={n_fg_rows} \
                     n_flow={n_flow} resolved_fg={} resolved_iface={} ptdf_buses={}",
                    resolved_flowgates.len(),
                    resolved_interfaces.len(),
                    ptdf.as_ref().map(|p| p.n_cols()).unwrap_or(0),
                );
            }
            eprintln!(
                "sysrow_lmp t={t} lambda_sys={lambda_sys:.4} \
                 binding={{branch={binding_branch}, fg={binding_fg}, iface={binding_iface}}} \
                 max|contrib|={max_contrib:.4} \
                 lmp_min={:.4} lmp_max={:.4}",
                lmp.iter().cloned().fold(f64::INFINITY, f64::min),
                lmp.iter().cloned().fold(f64::NEG_INFINITY, f64::max),
            );
        }

        lmp_out.push(lmp);
    }

    lmp_out
}

pub(super) fn extract_pricing_summary(input: PricingSummaryInput<'_>) -> PricingSummary {
    let pricing_converged = matches!(
        input.lp_sol.status,
        LpSolveStatus::Optimal | LpSolveStatus::SubOptimal
    ) && input.lp_sol.row_dual.len() >= input.n_row;
    // Whenever the solver returned a row_dual vector sized to the
    // problem we still surface congestion / reserve duals — when the
    // status flag says the LP didn't reach optimal but the duals are
    // present (e.g. the solver stopped at sub-optimal feasible after
    // a time limit, or was driven to infeasibility by the slack
    // penalties), the dual signal on the still-binding rows is exactly
    // what tells operators where the violations and shadow prices
    // are. The strict `pricing_converged` flag stays in charge of LMP
    // emission since LMP extraction off a non-converged primal would
    // be misleading, but per-constraint duals are a useful diagnostic
    // even when LMPs aren't.
    let row_duals_available = input.lp_sol.row_dual.len() >= input.n_row;

    let mut lmp_out = Vec::with_capacity(input.n_hours);
    if pricing_converged {
        if input.spec.scuc_disable_bus_power_balance {
            // System-row mode: the LP carries a single sys_balance row
            // per hour instead of `n_bus` per-bus KCL rows, so we
            // synthesize per-bus LMPs from λ_sys + Σ_k μ_k · PTDF_{k,i}
            // + λ_sys · dloss_dp_i (the standard ISO decomposition).
            // ``input.dloss_dp`` is empty here — the system-row pricing
            // path zeros it before calling us, so the loss contribution
            // collapses to zero and is recovered locationally only when
            // the penalty-factors loss treatment runs upstream and
            // populates a non-empty dloss_dp slice. See
            // ``synthesize_system_row_lmps`` for sign + indexing details.
            lmp_out = synthesize_system_row_lmps(
                input.network,
                input.constrained_branches,
                input.fg_rows,
                input.iface_rows,
                input.resolved_flowgates,
                input.resolved_interfaces,
                &input.lp_sol.row_dual,
                input.hour_row_bases,
                input.n_branch_flow,
                input.n_fg_rows,
                input.n_flow,
                input.n_bus,
                input.n_hours,
                input.dloss_dp,
                input.base,
            );
        } else {
            for &row_base in input.hour_row_bases {
                let balance_base = row_base + input.n_flow;
                // Sign convention: match the documented standard in
                // `LpResult.row_dual` ("LMP extraction: lmp[i] =
                // row_dual[balance_row_i] / base_mva"). Surge's LP backends
                // already negate the raw solver dual into the standard
                // Lagrange convention, so the bus balance row dual is
                // already in the form `d(obj)/d(rhs in pu)`. Dividing by
                // base converts to $/MWh. An additional negation here is
                // incorrect — it produced negative LMPs even when committed
                // generators were dispatched at pmax (where LMP must
                // exceed the marginal cost of the upper cost block, which
                // is positive).
                let lmp: Vec<f64> = (0..input.n_bus)
                    .map(|i| input.lp_sol.row_dual[balance_base + i] / input.base)
                    .collect();
                lmp_out.push(lmp);
            }
        }
    } else {
        tracing::warn!(
            status = ?input.lp_sol.status,
            hours = input.n_hours,
            buses = input.n_bus,
            "SCUC: LP re-solve for LMP extraction did not converge — LMPs will be zero"
        );
        for _ in 0..input.n_hours {
            lmp_out.push(vec![0.0; input.n_bus]);
        }
    }

    let hourly_reserve_results = if pricing_converged {
        extract_hourly_reserve_results(
            input.reserve_layout,
            input.lp_sol,
            Some(&input.lp_sol.row_dual),
            input.hour_reserve_row_bases,
            input.n_hours,
            input.n_gen,
            input.n_storage,
            input.n_dl,
            input.vars_per_hour,
            input.base,
        )
    } else {
        (0..input.n_hours).map(|_| None).collect::<Vec<_>>()
    };

    let branch_shadow_prices = if input.spec.enforce_thermal_limits
        && !input.constrained_branches.is_empty()
        && row_duals_available
    {
        crate::common::extraction::extract_branch_shadow_prices_multi(
            &input.lp_sol.row_dual,
            input.n_branch_flow,
            input.hour_row_bases,
            input.base,
        )
    } else {
        vec![]
    };

    let fg_shadow_prices =
        if input.spec.enforce_flowgates && !input.fg_rows.is_empty() && row_duals_available {
            crate::common::extraction::extract_flowgate_shadow_prices_multi(
                &input.lp_sol.row_dual,
                input.fg_rows,
                input.network.flowgates.len(),
                input.n_branch_flow,
                input.hour_row_bases,
                input.base,
            )
        } else {
            vec![]
        };

    let iface_shadow_prices =
        if input.spec.enforce_flowgates && !input.iface_rows.is_empty() && row_duals_available {
            crate::common::extraction::extract_interface_shadow_prices_multi(
                &input.lp_sol.row_dual,
                input.iface_rows,
                input.network.interfaces.len(),
                input.n_branch_flow,
                input.n_fg_rows,
                input.hour_row_bases,
                input.base,
            )
        } else {
            vec![]
        };

    PricingSummary {
        pricing_converged,
        lmp_out,
        dloss_dp_out: vec![vec![0.0; input.n_bus]; input.n_hours],
        hourly_reserve_results,
        branch_shadow_prices,
        fg_shadow_prices,
        iface_shadow_prices,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        cap_logic_row_span, fixed_commitment_trajectory_offset_pu, synthesize_system_row_lmps,
    };
    use crate::dispatch::{
        CommitmentMode, Horizon, IndexedCommitmentOptions, IndexedDispatchInitialState,
    };
    use crate::legacy::DispatchOptions;
    use surge_network::Network;
    use surge_network::market::CostCurve;
    use surge_network::network::{Branch, Bus, BusType, CommitmentParams, Generator, Load};

    #[test]
    fn cap_logic_row_span_finds_full_hour_block_before_reserve_rows() {
        let labels = vec![
            "h0:other_0".to_string(),
            "h0:cap_logic_0".to_string(),
            "h0:cap_logic_1".to_string(),
            "h0:cap_logic_2".to_string(),
            "h0:cap_logic_3".to_string(),
            "h0:cap_logic_4".to_string(),
            "h0:reserve_0".to_string(),
            "h1:cap_logic_0".to_string(),
        ];

        let span = cap_logic_row_span(&labels, 6, 0).expect("expected cap-logic rows");
        assert_eq!(span, 1..6);
    }

    #[test]
    fn cap_logic_row_span_ignores_other_hours_and_noncontiguous_rows() {
        let labels = vec![
            "h0:other_0".to_string(),
            "h0:cap_logic_0".to_string(),
            "h0:other_1".to_string(),
            "h0:cap_logic_1".to_string(),
            "h0:cap_logic_2".to_string(),
            "h0:reserve_0".to_string(),
        ];

        let span = cap_logic_row_span(&labels, 5, 0).expect("expected contiguous tail block");
        assert_eq!(span, 3..5);
        assert_eq!(cap_logic_row_span(&labels, 1, 0), Some(1..2));
    }

    #[test]
    fn cap_logic_row_span_expands_forward_from_reserve_row_base() {
        let labels = vec![
            "h0:other_0".to_string(),
            "h0:cap_logic_0".to_string(),
            "h0:cap_logic_1".to_string(),
            "h0:cap_logic_2".to_string(),
            "h0:cap_logic_3".to_string(),
            "h0:cap_logic_4".to_string(),
            "h0:cap_logic_5".to_string(),
            "h0:reserve_0".to_string(),
        ];

        let span = cap_logic_row_span(&labels, 3, 0).expect("expected full cap-logic block");
        assert_eq!(span, 1..7);
    }

    #[test]
    fn fixed_commitment_trajectory_offset_includes_future_startup_power() {
        let mut net = Network::new("pricing_trajectory_offset");
        net.base_mva = 100.0;
        net.buses.push(Bus::new(1, BusType::Slack, 138.0));
        net.loads.push(Load::new(1, 0.0, 0.0));

        let mut generator = Generator::new(1, 0.0, 1.0);
        generator.pmin = 170.0;
        generator.pmax = 355.0;
        generator.cost = Some(CostCurve::Polynomial {
            startup: 0.0,
            shutdown: 0.0,
            coeffs: vec![0.0, 0.0],
        });
        generator.commitment = Some(CommitmentParams {
            startup_ramp_mw_per_min: Some(88.75 / 60.0),
            shutdown_ramp_mw_per_min: Some(88.75 / 60.0),
            ..Default::default()
        });
        net.generators.push(generator.clone());

        let opts = DispatchOptions {
            n_periods: 2,
            horizon: Horizon::TimeCoupled,
            commitment: CommitmentMode::Optimize(IndexedCommitmentOptions::default()),
            initial_state: IndexedDispatchInitialState::default(),
            ..DispatchOptions::default()
        };
        let spec = crate::common::spec::DispatchProblemSpec::from_options(&opts);
        let startup_active = vec![false, true];
        let shutdown_active = vec![false, false];

        let offset = fixed_commitment_trajectory_offset_pu(
            &generator,
            &spec,
            0,
            2,
            &startup_active,
            &shutdown_active,
            None,
            net.base_mva,
        );
        assert!(
            (offset - 0.8125).abs() < 1e-9,
            "future startup trajectory should contribute 81.25 MW / 0.8125 pu, got {offset:.9}",
        );
    }

    // ----------------------------------------------------------------
    // System-row LMP synthesizer — covers the canonical GO C3 pricing
    // path (`scuc_disable_bus_power_balance=true`) where the LP carries
    // a single sys_balance row per period and per-bus LMPs have to be
    // synthesized from λ_sys + Σ μ_k · PTDF_{k,i} + λ_sys · dloss_dp[i].
    // ----------------------------------------------------------------

    /// 3-bus radial network with no monitored thermal constraints. With
    /// no congestion and no per-bus loss factors, every bus must price
    /// at λ_sys exactly — this is the regression test for the bug where
    /// the old extractor returned `[λ_sys, 0, 0]` (only bus 0 priced).
    #[test]
    fn system_row_lmps_lossless_copperplate_uniform() {
        let mut net = Network::new("sysrow-copperplate");
        net.base_mva = 100.0;
        net.buses.extend([
            Bus::new(1, BusType::Slack, 230.0),
            Bus::new(2, BusType::PQ, 230.0),
            Bus::new(3, BusType::PQ, 230.0),
        ]);
        net.generators.push(Generator::new(1, 100.0, 1.0));
        net.loads.push(Load::new(2, 60.0, 0.0));
        net.loads.push(Load::new(3, 40.0, 0.0));
        net.branches.push(Branch::new_line(1, 2, 0.02, 0.10, 0.0));
        net.branches.push(Branch::new_line(2, 3, 0.03, 0.12, 0.0));

        let n_bus = 3;
        let n_branch_flow = 0;
        let n_flow = 0; // no flowgate / interface rows either
        let hour_row_bases = vec![0usize];
        let n_hours = 1;
        // Single sys_balance row at row_base + n_flow == 0. Dual in
        // p.u.: 4000.0 → λ_sys = 4000 / 100 = $40/MWh.
        let row_dual = vec![4000.0_f64];
        let dloss_dp: Vec<Vec<f64>> = Vec::new();
        let constrained: Vec<usize> = Vec::new();

        let lmps = synthesize_system_row_lmps(
            &net,
            &constrained,
            &[],
            &[],
            &[],
            &[],
            &row_dual,
            &hour_row_bases,
            n_branch_flow,
            0,
            n_flow,
            n_bus,
            n_hours,
            &dloss_dp,
            net.base_mva,
        );

        assert_eq!(lmps.len(), 1);
        assert_eq!(lmps[0].len(), n_bus);
        for (i, &lmp) in lmps[0].iter().enumerate() {
            assert!(
                (lmp - 40.0).abs() < 1e-9,
                "bus {i} LMP under lossless copperplate must equal lambda_sys (40.0), got {lmp}"
            );
        }
    }

    /// Same 3-bus setup but with a non-zero `dloss_dp` for one bus —
    /// asserts the synthesizer applies the per-bus loss factor as
    /// `λ_sys · (1 + dloss_dp[i])`.
    #[test]
    fn system_row_lmps_loss_component_scales_with_dloss_dp() {
        let mut net = Network::new("sysrow-loss");
        net.base_mva = 100.0;
        net.buses.extend([
            Bus::new(1, BusType::Slack, 230.0),
            Bus::new(2, BusType::PQ, 230.0),
            Bus::new(3, BusType::PQ, 230.0),
        ]);
        net.branches.push(Branch::new_line(1, 2, 0.02, 0.10, 0.0));
        net.branches.push(Branch::new_line(2, 3, 0.03, 0.12, 0.0));

        let row_dual = vec![5000.0_f64]; // λ_sys = $50/MWh
        let dloss_dp = vec![vec![0.0_f64, 0.05, -0.02]];

        let lmps = synthesize_system_row_lmps(
            &net,
            &[],
            &[],
            &[],
            &[],
            &[],
            &row_dual,
            &[0],
            0,
            0,
            0,
            3,
            1,
            &dloss_dp,
            net.base_mva,
        );

        let expected = [50.0, 50.0 * 1.05, 50.0 * 0.98];
        for (i, (&got, &exp)) in lmps[0].iter().zip(expected.iter()).enumerate() {
            assert!(
                (got - exp).abs() < 1e-9,
                "bus {i}: expected {exp}, got {got}"
            );
        }
    }

    /// 3-bus network with one binding monitored branch row. Asserts the
    /// congestion contribution at every bus is `μ_k · PTDF[branch_k, i]`
    /// computed from the same `compute_ptdf` surge exposes elsewhere.
    /// Independent reference value: derive PTDF separately and check the
    /// formula bus-by-bus.
    #[test]
    fn system_row_lmps_congestion_matches_ptdf_times_dual() {
        use surge_dc::{PtdfRequest, compute_ptdf};

        let mut net = Network::new("sysrow-congestion");
        net.base_mva = 100.0;
        net.buses.extend([
            Bus::new(1, BusType::Slack, 230.0),
            Bus::new(2, BusType::PQ, 230.0),
            Bus::new(3, BusType::PQ, 230.0),
        ]);
        // PTDF compute requires a regulating generator on the slack
        // bus; loads aren't required (PTDF is purely topological).
        net.generators.push(Generator::new(1, 100.0, 1.0));
        net.branches.push(Branch::new_line(1, 2, 0.0, 0.10, 0.0));
        net.branches.push(Branch::new_line(2, 3, 0.0, 0.12, 0.0));
        net.branches.push(Branch::new_line(1, 3, 0.0, 0.15, 0.0));

        // One constrained branch (index 0 — line 1↔2). LP layout:
        //   row 0: flow_0 (this branch's thermal constraint)
        //   row 1: sys_balance
        let constrained = vec![0usize];
        let n_branch_flow = 1;
        let n_flow = 1;
        // μ_0 (raw dual on the flow row, p.u.) = 800.0 → $8/MWh shadow.
        // λ_sys = 4500 / 100 = $45/MWh.
        let row_dual = vec![800.0_f64, 4500.0_f64];

        let lmps = synthesize_system_row_lmps(
            &net,
            &constrained,
            &[],
            &[],
            &[],
            &[],
            &row_dual,
            &[0],
            n_branch_flow,
            0,
            n_flow,
            3,
            1,
            &Vec::<Vec<f64>>::new(),
            net.base_mva,
        );

        // Independent PTDF reference for branch 0.
        let ptdf = compute_ptdf(&net, &PtdfRequest::for_branches(&constrained))
            .expect("PTDF for sysrow-congestion");
        let ptdf_row = ptdf.row(0).expect("PTDF row for branch 0");
        let lambda_sys = 45.0;
        let mu_0 = 8.0;

        for (i, &got) in lmps[0].iter().enumerate() {
            let expected = lambda_sys + mu_0 * ptdf_row[i];
            assert!(
                (got - expected).abs() < 1e-9,
                "bus {i}: expected lambda_sys + mu * PTDF = {expected}, got {got}"
            );
        }

        // Non-binding row would mean μ ≈ 0 and the congestion sum
        // collapses — sanity check that flipping μ_0 to ~0 reverts to
        // the lossless copperplate uniform answer.
        let row_dual_unbinding = vec![1e-15_f64, 4500.0_f64];
        let lmps2 = synthesize_system_row_lmps(
            &net,
            &constrained,
            &[],
            &[],
            &[],
            &[],
            &row_dual_unbinding,
            &[0],
            n_branch_flow,
            0,
            n_flow,
            3,
            1,
            &Vec::<Vec<f64>>::new(),
            net.base_mva,
        );
        for (i, &got) in lmps2[0].iter().enumerate() {
            assert!(
                (got - lambda_sys).abs() < 1e-9,
                "bus {i}: with non-binding flow row, LMP must collapse to lambda_sys; got {got}"
            );
        }
    }

    #[test]
    fn system_row_lmps_filtered_interface_does_not_read_sys_balance() {
        use crate::common::setup::{MonitoredBranchTerm, ResolvedMonitoredElement};

        let mut net = Network::new("sysrow-filtered-iface");
        net.base_mva = 100.0;
        net.buses.extend([
            Bus::new(1, BusType::Slack, 230.0),
            Bus::new(2, BusType::PQ, 230.0),
            Bus::new(3, BusType::PQ, 230.0),
        ]);
        net.generators.push(Generator::new(1, 100.0, 1.0));
        net.branches.push(Branch::new_line(1, 2, 0.0, 0.10, 0.0));
        net.branches.push(Branch::new_line(2, 3, 0.0, 0.12, 0.0));
        net.branches.push(Branch::new_line(1, 3, 0.0, 0.15, 0.0));

        // Suppose 1 resolved interface existed in setup, but was filtered out
        // (iface_rows is empty, n_flow == 0), so row 0 is sys_balance.
        let resolved_ifaces = vec![ResolvedMonitoredElement {
            terms: vec![MonitoredBranchTerm {
                branch_idx: 0,
                from_bus_idx: 0,
                to_bus_idx: 1,
                theta_coeff: net.branches[0].b_dc(),
            }],
            shift_offset: 0.0,
        }];
        let row_dual = vec![4000.0_f64]; // row 0 is sys_balance -> $40/MWh
        let lmps = synthesize_system_row_lmps(
            &net,
            &[],
            &[],
            &[],
            &[],
            &resolved_ifaces,
            &row_dual,
            &[0],
            0,
            0,
            0,
            3,
            1,
            &[],
            net.base_mva,
        );
        for (i, &got) in lmps[0].iter().enumerate() {
            assert!(
                (got - 40.0).abs() < 1e-9,
                "bus {i}: filtered interface must not read sys_balance dual; got {got}"
            );
        }
    }
}
