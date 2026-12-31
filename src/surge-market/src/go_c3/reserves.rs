// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! GO Competition Challenge 3 reserve-product catalog and field
//! accessors.
//!
//! This module is the **format-specific** half of reserve construction
//! for GO C3. It pairs the canonical reserve-product shapes (defined
//! in [`crate::reserves`]) with the GO-C3-specific glue that reads
//! zonal violation costs, fraction-based requirement coefficients,
//! time-series requirements, and per-device capability fields from
//! the GO C3 problem data structures.
//!
//! The catalog covers the nine products GO C3 specifies:
//!
//! * `reg_up`, `reg_down` — regulation (Committed; load-fraction sized)
//! * `syn`, `nsyn` — synchronous / non-synchronous (largest-unit sized)
//! * `ramp_up_on`, `ramp_up_off`, `ramp_down_on`, `ramp_down_off` — ramping
//!   reserves (exogenous time series sized)
//! * `q_res_up`, `q_res_down` — reactive reserves (paid via synthetic
//!   q_headroom product in the canonical SCUC kernel)

use std::collections::{HashMap, HashSet};

use surge_dispatch::{GeneratorReserveOfferSchedule, ReserveOfferSchedule};
use surge_io::go_c3::types::{
    GoC3ActiveReserveTimeSeries, GoC3ActiveZonalReserve, GoC3DeviceType, GoC3ReactiveZonalReserve,
};
use surge_io::go_c3::{GoC3Context, GoC3Device, GoC3DeviceTimeSeries, GoC3Problem};
use surge_network::market::{ReserveKind, ReserveOffer, ReserveProduct, ZonalReserveRequirement};

use crate::reserves::{
    ReserveProductSpec, reactive_headroom_product, reserve_product_from_catalog,
    zonal_requirement_from_series,
};

/// Pairing of a canonical reserve product spec with GO-C3-specific
/// glue for looking up violation costs, requirement fractions, and
/// per-device capability.
pub(super) struct GoC3ReserveEntry {
    pub canonical: ReserveProductSpec,
    /// Field name on [`GoC3ActiveZonalReserve`] or
    /// [`GoC3ReactiveZonalReserve`] that holds the zone's $/pu-h
    /// shortfall cost for this product.
    pub go_vio_cost_key: &'static str,
    /// Optional time-series key on [`GoC3ActiveReserveTimeSeries`] /
    /// [`GoC3ReactiveReserveTimeSeries`] that holds the zone's
    /// exogenous per-period requirement (pu). If `Some`, the zonal
    /// requirement uses the time-series rule.
    pub go_ts_key: Option<&'static str>,
    /// Field on [`GoC3Device`] that holds the producer-side capability
    /// cap in pu. Return 0 to suppress offers for this product.
    pub device_cap_getter: fn(&GoC3Device) -> f64,
    /// Field on [`GoC3DeviceTimeSeries`] that holds the per-period
    /// offer cost time series in `$/pu-h`.
    pub device_cost_ts_getter: fn(&GoC3DeviceTimeSeries) -> &[f64],
    /// True when this product should be skipped when iterating over
    /// producer reserve offer schedules (e.g. reactive products, or
    /// the offline sibling of a ramping-down pair).
    pub skip_for_producers: bool,
}

/// The evaluator carries the signed regulation balance into spin and then
/// non-spin. The canonical products include the cumulative awards on the
/// left. `build_real_zone_requirements` supplies the cumulative right side.
pub(super) fn catalog() -> Vec<GoC3ReserveEntry> {
    vec![
        GoC3ReserveEntry {
            canonical: ReserveProductSpec::regulation_up(),
            go_vio_cost_key: "REG_UP_vio_cost",
            go_ts_key: None,
            device_cap_getter: |d| d.p_reg_res_up_ub,
            device_cost_ts_getter: |ts| ts.p_reg_res_up_cost.as_slice(),
            skip_for_producers: false,
        },
        GoC3ReserveEntry {
            canonical: ReserveProductSpec::regulation_down(),
            go_vio_cost_key: "REG_DOWN_vio_cost",
            go_ts_key: None,
            device_cap_getter: |d| d.p_reg_res_down_ub,
            device_cost_ts_getter: |ts| ts.p_reg_res_down_cost.as_slice(),
            skip_for_producers: false,
        },
        GoC3ReserveEntry {
            canonical: ReserveProductSpec::synchronized(),
            go_vio_cost_key: "SYN_vio_cost",
            go_ts_key: None,
            device_cap_getter: |d| d.p_syn_res_ub,
            device_cost_ts_getter: |ts| ts.p_syn_res_cost.as_slice(),
            skip_for_producers: false,
        },
        GoC3ReserveEntry {
            canonical: ReserveProductSpec::non_synchronized(),
            go_vio_cost_key: "NSYN_vio_cost",
            go_ts_key: None,
            device_cap_getter: |d| d.p_nsyn_res_ub,
            device_cost_ts_getter: |ts| ts.p_nsyn_res_cost.as_slice(),
            skip_for_producers: false,
        },
        GoC3ReserveEntry {
            canonical: ReserveProductSpec::ramping_up_online(),
            go_vio_cost_key: "RAMPING_RESERVE_UP_vio_cost",
            go_ts_key: Some("RAMPING_RESERVE_UP"),
            device_cap_getter: |d| d.p_ramp_res_up_online_ub,
            device_cost_ts_getter: |ts| ts.p_ramp_res_up_online_cost.as_slice(),
            skip_for_producers: false,
        },
        GoC3ReserveEntry {
            canonical: ReserveProductSpec::ramping_up_offline(),
            go_vio_cost_key: "RAMPING_RESERVE_UP_vio_cost",
            go_ts_key: Some("RAMPING_RESERVE_UP"),
            device_cap_getter: |d| d.p_ramp_res_up_offline_ub,
            device_cost_ts_getter: |ts| ts.p_ramp_res_up_offline_cost.as_slice(),
            skip_for_producers: false,
        },
        GoC3ReserveEntry {
            canonical: ReserveProductSpec::ramping_down_online(),
            go_vio_cost_key: "RAMPING_RESERVE_DOWN_vio_cost",
            go_ts_key: Some("RAMPING_RESERVE_DOWN"),
            device_cap_getter: |d| d.p_ramp_res_down_online_ub,
            device_cost_ts_getter: |ts| ts.p_ramp_res_down_online_cost.as_slice(),
            skip_for_producers: false,
        },
        GoC3ReserveEntry {
            canonical: ReserveProductSpec::ramping_down_offline(),
            go_vio_cost_key: "RAMPING_RESERVE_DOWN_vio_cost",
            go_ts_key: Some("RAMPING_RESERVE_DOWN"),
            device_cap_getter: |_d| 0.0,
            device_cost_ts_getter: |ts| ts.p_ramp_res_down_offline_cost.as_slice(),
            skip_for_producers: true,
        },
        GoC3ReserveEntry {
            canonical: ReserveProductSpec::reactive_up(),
            go_vio_cost_key: "REACT_UP_vio_cost",
            go_ts_key: Some("REACT_UP"),
            device_cap_getter: |_d| 0.0,
            device_cost_ts_getter: |ts| ts.q_res_up_cost.as_slice(),
            skip_for_producers: true,
        },
        GoC3ReserveEntry {
            canonical: ReserveProductSpec::reactive_down(),
            go_vio_cost_key: "REACT_DOWN_vio_cost",
            go_ts_key: Some("REACT_DOWN"),
            device_cap_getter: |_d| 0.0,
            device_cost_ts_getter: |ts| ts.q_res_down_cost.as_slice(),
            skip_for_producers: true,
        },
    ]
}

/// Build reserve products and zonal requirement rows from a GO C3
/// problem.
///
/// Delegates the actual product/requirement construction to the
/// canonical helpers in [`crate::reserves`]; this routine is
/// responsible only for reading GO C3 fields and feeding them into
/// those helpers.
pub(super) fn build_reserves(
    problem: &GoC3Problem,
    context: &GoC3Context,
    fixed_load_mw: &HashMap<u32, Vec<f64>>,
    base_mva: f64,
    periods: usize,
    penalty_multiplier: f64,
) -> (Vec<ReserveProduct>, Vec<ZonalReserveRequirement>) {
    let active_product_ids: HashSet<&str> = context
        .reserve_product_ids
        .iter()
        .map(|s| s.as_str())
        .collect();
    if active_product_ids.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let entries = catalog();
    let mut products = Vec::new();
    let mut zonal_requirements = Vec::new();

    // Zone UID → area ID (1-indexed). Active zones first, then reactive.
    let active_zone_uid_to_area: HashMap<&str, usize> = problem
        .network
        .active_zonal_reserve
        .iter()
        .enumerate()
        .map(|(i, z)| (z.uid.as_str(), i + 1))
        .collect();
    let reactive_zone_uid_to_area: HashMap<&str, usize> = problem
        .network
        .reactive_zonal_reserve
        .iter()
        .enumerate()
        .map(|(i, z)| (z.uid.as_str(), i + 1 + active_zone_uid_to_area.len()))
        .collect();

    // Bus-to-zone membership for participant_bus_numbers.
    let mut active_zone_buses: HashMap<&str, Vec<u32>> = HashMap::new();
    let mut reactive_zone_buses: HashMap<&str, Vec<u32>> = HashMap::new();
    for bus in &problem.network.bus {
        if let Some(&bus_number) = context.bus_uid_to_number.get(&bus.uid) {
            for zone_uid in &bus.active_reserve_uids {
                if active_zone_uid_to_area.contains_key(zone_uid.as_str()) {
                    active_zone_buses
                        .entry(zone_uid.as_str())
                        .or_default()
                        .push(bus_number);
                }
            }
            for zone_uid in &bus.reactive_reserve_uids {
                if reactive_zone_uid_to_area.contains_key(zone_uid.as_str()) {
                    reactive_zone_buses
                        .entry(zone_uid.as_str())
                        .or_default()
                        .push(bus_number);
                }
            }
        }
    }

    // Use the same MW floors as the bus profiles. Dispatchable blocks
    // represent only consumption above these floors. A bus can belong
    // to several zones, each of which counts its entire load.
    let mut fixed_by_zone = HashMap::new();
    for (&uid, buses) in &active_zone_buses {
        let mut total = vec![0.; periods];
        for series in buses.iter().filter_map(|bus| fixed_load_mw.get(bus)) {
            for (value, mw) in total.iter_mut().zip(series) {
                *value += mw;
            }
        }
        fixed_by_zone.insert(uid, total);
    }

    for entry in &entries {
        if !active_product_ids.contains(entry.canonical.id.as_str()) {
            continue;
        }
        let (vio_cost, has_any_zone) = match entry.canonical.kind {
            ReserveKind::Real | ReserveKind::ReactiveHeadroom => {
                let cost = problem
                    .network
                    .active_zonal_reserve
                    .iter()
                    .map(|z| active_zone_vio_cost(z, entry.go_vio_cost_key))
                    .fold(0.0_f64, f64::max);
                (cost, !problem.network.active_zonal_reserve.is_empty())
            }
            ReserveKind::Reactive => {
                let cost = problem
                    .network
                    .reactive_zonal_reserve
                    .iter()
                    .map(|z| reactive_zone_vio_cost(z, entry.go_vio_cost_key))
                    .fold(0.0_f64, f64::max);
                (cost, !problem.network.reactive_zonal_reserve.is_empty())
            }
        };
        if !has_any_zone || vio_cost <= 0.0 {
            continue;
        }

        products.push(reserve_product_from_catalog(
            &entry.canonical,
            vio_cost * penalty_multiplier / base_mva.max(1.0),
        ));

        // Zonal requirements — only real products. Reactive requirements
        // flow through the synthetic q_headroom product below.
        if matches!(entry.canonical.kind, ReserveKind::Real) {
            build_real_zone_requirements(
                entry,
                problem,
                &active_zone_uid_to_area,
                &active_zone_buses,
                &fixed_by_zone,
                base_mva,
                periods,
                penalty_multiplier,
                &mut zonal_requirements,
            );
        }
    }

    // Synthetic q_headroom product for reactive zones.
    if active_product_ids.contains("q_headroom") {
        build_q_headroom_product(
            problem,
            &reactive_zone_uid_to_area,
            &reactive_zone_buses,
            base_mva,
            periods,
            penalty_multiplier,
            &mut products,
            &mut zonal_requirements,
        );
    }

    (products, zonal_requirements)
}

fn build_real_zone_requirements(
    entry: &GoC3ReserveEntry,
    problem: &GoC3Problem,
    zone_uid_to_area: &HashMap<&str, usize>,
    zone_buses: &HashMap<&str, Vec<u32>>,
    fixed_by_zone: &HashMap<&str, Vec<f64>>,
    base_mva: f64,
    periods: usize,
    penalty_multiplier: f64,
    out: &mut Vec<ZonalReserveRequirement>,
) {
    let zone_ts_by_uid: HashMap<&str, &_> = problem
        .time_series_input
        .active_zonal_reserve
        .iter()
        .map(|ts| (ts.uid.as_str(), ts))
        .collect();

    for zone in &problem.network.active_zonal_reserve {
        let Some(&area_id) = zone_uid_to_area.get(zone.uid.as_str()) else {
            continue;
        };
        let shortfall = active_zone_vio_cost(zone, entry.go_vio_cost_key) * penalty_multiplier
            / base_mva.max(1.0);
        let participant_buses = zone_buses.get(zone.uid.as_str()).cloned();

        let requirement = if let Some(ts_key) = entry.go_ts_key {
            let zone_ts = zone_ts_by_uid.get(zone.uid.as_str()).copied();
            let mut vals = vec![0.0; periods];
            if let Some(series) = zone_ts.map(|ts| ts_values_for_key(ts, ts_key)) {
                for (i, &v) in series.iter().enumerate().take(periods) {
                    vals[i] = v * base_mva;
                }
            }
            if vals.iter().any(|x| x.abs() > 1e-12) {
                Some(zonal_requirement_from_series(
                    area_id,
                    entry.canonical.id.clone(),
                    vals,
                    participant_buses,
                    shortfall,
                ))
            } else {
                None
            }
        } else {
            // The evaluator clips only the charged shortfall. A surplus
            // or deficit in an earlier product carries through unchanged,
            // even when the next product's own fraction is zero.
            let (load, peak) = match entry.canonical.id.as_str() {
                "reg_up" => (zone.REG_UP, 0.),
                "reg_down" => (zone.REG_DOWN, 0.),
                "syn" => (zone.REG_UP, zone.SYN),
                "nsyn" => (zone.REG_UP, zone.SYN + zone.NSYN),
                _ => continue,
            };
            if load == 0. && peak == 0. {
                continue;
            }
            let mut req = zonal_requirement_from_series(
                area_id,
                entry.canonical.id.clone(),
                fixed_by_zone.get(zone.uid.as_str()).map_or_else(
                    || vec![0.; periods],
                    |series| series.iter().map(|mw| load * mw).collect(),
                ),
                participant_buses,
                shortfall,
            );
            req.served_dispatchable_load_coefficient = (load > 0.).then_some(load);
            req.largest_generator_dispatch_coefficient = (peak > 0.).then_some(peak);
            Some(req)
        };

        if let Some(req) = requirement {
            out.push(req);
        }
    }
}

fn build_q_headroom_product(
    problem: &GoC3Problem,
    zone_uid_to_area: &HashMap<&str, usize>,
    zone_buses: &HashMap<&str, Vec<u32>>,
    base_mva: f64,
    periods: usize,
    penalty_multiplier: f64,
    products: &mut Vec<ReserveProduct>,
    requirements: &mut Vec<ZonalReserveRequirement>,
) {
    let reactive_ts_by_uid: HashMap<&str, &_> = problem
        .time_series_input
        .reactive_zonal_reserve
        .iter()
        .map(|ts| (ts.uid.as_str(), ts))
        .collect();

    let mut emitted_product = false;
    for zone in &problem.network.reactive_zonal_reserve {
        let combined_cost = zone.REACT_UP_vio_cost + zone.REACT_DOWN_vio_cost;
        if combined_cost <= 0.0 {
            continue;
        }
        let Some(&area_id) = zone_uid_to_area.get(zone.uid.as_str()) else {
            continue;
        };
        let ts = reactive_ts_by_uid.get(zone.uid.as_str()).copied();
        let mut combined_mw = vec![0.0; periods];
        if let Some(ts) = ts {
            for (i, slot) in combined_mw.iter_mut().enumerate() {
                let up = ts.REACT_UP.get(i).copied().unwrap_or(0.0);
                let down = ts.REACT_DOWN.get(i).copied().unwrap_or(0.0);
                *slot = (up + down) * base_mva;
            }
        }
        if !combined_mw.iter().any(|v| *v > 1e-9) {
            continue;
        }

        if !emitted_product {
            products.push(reactive_headroom_product(
                combined_cost * penalty_multiplier / base_mva.max(1.0),
            ));
            emitted_product = true;
        }

        let participants = zone_buses.get(zone.uid.as_str()).cloned();
        requirements.push(zonal_requirement_from_series(
            area_id,
            "q_headroom",
            combined_mw,
            participants,
            combined_cost * penalty_multiplier / base_mva.max(1.0),
        ));
    }
}

/// Per-period generator reserve offer curves for each active product.
pub(super) fn build_generator_reserve_offer_schedules(
    problem: &GoC3Problem,
    context: &GoC3Context,
    device_ts_by_uid: &HashMap<&str, &GoC3DeviceTimeSeries>,
    base_mva: f64,
    periods: usize,
) -> Vec<GeneratorReserveOfferSchedule> {
    let active_ids: HashSet<&str> = context
        .reserve_product_ids
        .iter()
        .map(|s| s.as_str())
        .collect();
    if active_ids.is_empty() {
        return Vec::new();
    }

    let entries = catalog();
    let mut out = Vec::new();

    for device in &problem.network.simple_dispatchable_device {
        if device.device_type != GoC3DeviceType::Producer {
            continue;
        }
        let Some(ts) = device_ts_by_uid.get(device.uid.as_str()) else {
            continue;
        };

        let mut per_period: Vec<Vec<ReserveOffer>> = vec![Vec::new(); periods];
        for entry in &entries {
            if !active_ids.contains(entry.canonical.id.as_str()) || entry.skip_for_producers {
                continue;
            }
            if matches!(
                entry.canonical.kind,
                ReserveKind::Reactive | ReserveKind::ReactiveHeadroom
            ) {
                continue; // reactive and headroom have no per-device cap field
            }
            let cap_pu = (entry.device_cap_getter)(device);
            if cap_pu <= 1e-12 {
                continue;
            }
            let capacity_mw = cap_pu * base_mva;
            let cost_ts = (entry.device_cost_ts_getter)(ts);
            for (period_idx, period_offers) in per_period.iter_mut().enumerate().take(periods) {
                let cost_pu = cost_ts
                    .get(period_idx)
                    .copied()
                    .unwrap_or_else(|| cost_ts.last().copied().unwrap_or(0.0));
                period_offers.push(ReserveOffer {
                    product_id: entry.canonical.id.clone(),
                    capacity_mw,
                    cost_per_mwh: cost_pu / base_mva.max(1.0),
                });
            }
        }
        if per_period.iter().any(|p| !p.is_empty()) {
            out.push(GeneratorReserveOfferSchedule {
                resource_id: device.uid.clone(),
                schedule: ReserveOfferSchedule {
                    periods: per_period,
                },
            });
        }
    }
    out
}

// ── GO C3 field accessors ─────────────────────────────────────────────────

#[allow(non_snake_case)]
fn active_zone_vio_cost(zone: &GoC3ActiveZonalReserve, key: &str) -> f64 {
    match key {
        "REG_UP_vio_cost" => zone.REG_UP_vio_cost,
        "REG_DOWN_vio_cost" => zone.REG_DOWN_vio_cost,
        "SYN_vio_cost" => zone.SYN_vio_cost,
        "NSYN_vio_cost" => zone.NSYN_vio_cost,
        "RAMPING_RESERVE_UP_vio_cost" => zone.RAMPING_RESERVE_UP_vio_cost,
        "RAMPING_RESERVE_DOWN_vio_cost" => zone.RAMPING_RESERVE_DOWN_vio_cost,
        _ => 0.0,
    }
}

#[allow(non_snake_case)]
fn reactive_zone_vio_cost(zone: &GoC3ReactiveZonalReserve, key: &str) -> f64 {
    match key {
        "REACT_UP_vio_cost" => zone.REACT_UP_vio_cost,
        "REACT_DOWN_vio_cost" => zone.REACT_DOWN_vio_cost,
        _ => 0.0,
    }
}

#[allow(non_snake_case)]
fn ts_values_for_key(ts: &GoC3ActiveReserveTimeSeries, key: &str) -> Vec<f64> {
    match key {
        "RAMPING_RESERVE_UP" => ts.RAMPING_RESERVE_UP.clone(),
        "RAMPING_RESERVE_DOWN" => ts.RAMPING_RESERVE_DOWN.clone(),
        "SYN" => ts.SYN.clone(),
        "NSYN" => ts.NSYN.clone(),
        "REG_UP" => ts.REG_UP.clone(),
        "REG_DOWN" => ts.REG_DOWN.clone(),
        _ => Vec::new(),
    }
}

/// The AC model uses native pu quantities and the evaluator's actual
/// shortfall prices, independently of any SCUC penalty multiplier.
pub(super) fn ac_reserve_market(
    problem: &GoC3Problem,
    network: &surge_network::Network,
    context: &GoC3Context,
    request: &surge_dispatch::DispatchRequest,
) -> Result<surge_opf::ac::horizon::reserves::Market, super::GoC3DispatchError> {
    use surge_opf::ac::horizon::reserves::{Device, Market, Resource, Zone};
    let periods = problem.time_series_input.general.time_periods;
    let zone_indices: HashMap<_, _> = problem
        .network
        .active_zonal_reserve
        .iter()
        .enumerate()
        .map(|(i, z)| (z.uid.as_str(), i))
        .collect();
    let by_bus: HashMap<_, Vec<_>> = problem
        .network
        .bus
        .iter()
        .map(|b| {
            (
                b.uid.as_str(),
                b.active_reserve_uids
                    .iter()
                    .filter_map(|id| zone_indices.get(id.as_str()).copied())
                    .collect(),
            )
        })
        .collect();
    let zones = problem
        .network
        .active_zonal_reserve
        .iter()
        .map(|z| {
            let series = problem
                .time_series_input
                .active_zonal_reserve
                .iter()
                .find(|r| r.uid == z.uid);
            Zone {
                id: z.uid.clone(),
                regulation: [z.REG_UP, z.REG_DOWN],
                contingency: [z.SYN, z.NSYN],
                penalties: [
                    z.REG_UP_vio_cost,
                    z.REG_DOWN_vio_cost,
                    z.SYN_vio_cost,
                    z.NSYN_vio_cost,
                    z.RAMPING_RESERVE_UP_vio_cost,
                    z.RAMPING_RESERVE_DOWN_vio_cost,
                ],
                ramp: (0..periods)
                    .map(|t| {
                        [
                            series
                                .and_then(|s| s.RAMPING_RESERVE_UP.get(t))
                                .copied()
                                .unwrap_or_default(),
                            series
                                .and_then(|s| s.RAMPING_RESERVE_DOWN.get(t))
                                .copied()
                                .unwrap_or_default(),
                        ]
                    })
                    .collect(),
            }
        })
        .collect();
    let schedules: HashMap<_, _> = problem
        .time_series_input
        .simple_dispatchable_device
        .iter()
        .map(|s| (s.uid.as_str(), s))
        .collect();
    let generators: HashMap<_, _> = network
        .generators
        .iter()
        .enumerate()
        .map(|(i, g)| (g.id.as_str(), i))
        .collect();
    let mut blocks_by_uid: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, d) in request.market().dispatchable_loads.iter().enumerate() {
        if let Some(group) = d.reserve_group.as_deref() {
            blocks_by_uid.entry(group).or_default().push(i);
        }
    }
    let mut devices = Vec::new();
    for d in &problem.network.simple_dispatchable_device {
        let ts = schedules.get(d.uid.as_str()).ok_or_else(|| {
            super::GoC3DispatchError::Export(format!("missing reserve series for {}", d.uid))
        })?;
        let resource = if d.device_type == GoC3DeviceType::Consumer {
            Resource::Demand {
                blocks: blocks_by_uid.remove(d.uid.as_str()).unwrap_or_default(),
                fixed: context
                    .device_fixed_p_series_pu
                    .get(&d.uid)
                    .cloned()
                    .unwrap_or_else(|| ts.p_lb.clone()),
            }
        } else {
            let &i = generators.get(d.uid.as_str()).ok_or_else(|| {
                super::GoC3DispatchError::Export(format!("missing reserve producer {}", d.uid))
            })?;
            Resource::Generator(i)
        };
        let prices = (0..periods)
            .map(|t| {
                [
                    &ts.p_reg_res_up_cost,
                    &ts.p_reg_res_down_cost,
                    &ts.p_syn_res_cost,
                    &ts.p_nsyn_res_cost,
                    &ts.p_ramp_res_up_online_cost,
                    &ts.p_ramp_res_down_online_cost,
                    &ts.p_ramp_res_up_offline_cost,
                    &ts.p_ramp_res_down_offline_cost,
                ]
                .map(|v| v.get(t).copied().unwrap_or_default())
            })
            .collect();
        devices.push(Device {
            id: match &resource {
                Resource::Demand { blocks, .. } if !blocks.is_empty() => {
                    request.market().dispatchable_loads[blocks[0]]
                        .resource_id
                        .clone()
                }
                _ => d.uid.clone(),
            },
            resource,
            zones: by_bus.get(d.bus.as_str()).cloned().unwrap_or_default(),
            lower: ts.p_lb.clone(),
            upper: ts.p_ub.clone(),
            prices,
            limits: [
                d.p_reg_res_up_ub,
                d.p_reg_res_down_ub,
                d.p_syn_res_ub,
                d.p_nsyn_res_ub,
                d.p_ramp_res_up_online_ub,
                d.p_ramp_res_down_online_ub,
                d.p_ramp_res_up_offline_ub,
                d.p_ramp_res_down_offline_ub,
            ],
        });
    }
    Ok(Market { devices, zones })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::go_c3::bus_profiles::aggregate_consumer_bus_profiles;
    use surge_network::market::QualificationRule;

    fn market() -> (Vec<ReserveProduct>, Vec<ZonalReserveRequirement>) {
        let problem: GoC3Problem = serde_json::from_value(serde_json::json!({
            "network": {
                "general": {"base_norm_mva": 50.0},
                "bus": [
                    {"uid":"a","active_reserve_uids":["both","fixed"]},
                    {"uid":"b","active_reserve_uids":["both","flex"]}
                ],
                "simple_dispatchable_device": [
                    {"uid":"f","bus":"a","device_type":"consumer"},
                    {"uid":"v","bus":"b","device_type":"consumer"}
                ],
                "active_zonal_reserve": [
                    {"uid":"both","REG_UP":0.25,"REG_DOWN":0.5,"SYN":1.0,"NSYN":0.5,
                    "REG_UP_vio_cost":100.0,"REG_DOWN_vio_cost":100.0,
                    "SYN_vio_cost":500.0,"NSYN_vio_cost":250.0},
                    {"uid":"fixed","REG_UP":0.25,"SYN_vio_cost":500.0,"NSYN_vio_cost":250.0},
                    {"uid":"flex","REG_UP":0.5,"SYN":1.0,"NSYN_vio_cost":250.0}
                ]
            },
            "time_series_input": {
                "general":{"time_periods":2,"interval_duration":[0.25,1.0]},
                "simple_dispatchable_device":[
                    {"uid":"f","p_lb":[2.0,3.0],"p_ub":[2.0,3.0]},
                    {"uid":"v","p_lb":[0.0,0.0],"p_ub":[2.0,2.0]}
                ]
            },
            "reliability":{}
        }))
        .unwrap();
        let context = GoC3Context {
            bus_uid_to_number: HashMap::from([("a".into(), 10), ("b".into(), 20)]),
            reserve_product_ids: ["reg_up", "reg_down", "syn", "nsyn"]
                .map(String::from)
                .to_vec(),
            ..Default::default()
        };
        let profiles = aggregate_consumer_bus_profiles(&problem, &context, &Default::default());
        build_reserves(&problem, &context, &profiles.p_by_bus, 50., 2, 1.)
    }

    #[test]
    fn cumulative_requirements_use_fixed_mw_and_served_blocks_once() {
        let (products, rows) = market();
        let row = |id: &str| {
            rows.iter()
                .find(|r| r.zone_id == 1 && r.product_id == id)
                .unwrap()
        };
        assert_eq!(
            row("reg_up").per_period_mw.as_deref(),
            Some(&[25., 37.5][..])
        );
        assert_eq!(
            row("reg_down").per_period_mw.as_deref(),
            Some(&[50., 75.][..])
        );
        assert_eq!(
            row("reg_down").served_dispatchable_load_coefficient,
            Some(0.5)
        );
        // 100 MW fixed plus 40 MW served, with an 80 MW largest generator.
        let rhs = |r: &ZonalReserveRequirement| {
            r.per_period_mw.as_ref().unwrap()[0]
                + r.served_dispatchable_load_coefficient.unwrap() * 40.
                + r.largest_generator_dispatch_coefficient.unwrap_or_default() * 80.
        };
        assert_eq!(rhs(row("reg_up")), 35.);
        assert_eq!(rhs(row("syn")), 115.);
        assert_eq!(rhs(row("nsyn")), 155.);
        assert_eq!(row("nsyn").shortfall_cost_per_unit, Some(5.));
        let product = |id: &str| products.iter().find(|p| p.id == id).unwrap();
        assert_eq!(product("syn").balance_products, ["reg_up"]);
        assert_eq!(product("nsyn").balance_products, ["reg_up", "syn"]);
        assert!(matches!(
            product("nsyn").qualification,
            QualificationRule::OfflineQuickStart
        ));
    }

    #[test]
    fn overlapping_zones_keep_carried_requirements_at_zero_own_fraction() {
        let (_, rows) = market();
        for id in ["syn", "nsyn"] {
            let fixed = rows
                .iter()
                .find(|r| r.zone_id == 2 && r.product_id == id)
                .unwrap();
            assert_eq!(fixed.per_period_mw.as_deref(), Some(&[25., 37.5][..]));
            assert_eq!(fixed.largest_generator_dispatch_coefficient, None);
            assert_eq!(fixed.participant_bus_numbers.as_deref(), Some(&[10][..]));
        }
        let flex = rows
            .iter()
            .find(|r| r.zone_id == 3 && r.product_id == "nsyn")
            .unwrap();
        assert_eq!(flex.per_period_mw.as_deref(), Some(&[0., 0.][..]));
        assert_eq!(flex.served_dispatchable_load_coefficient, Some(0.5));
        assert_eq!(flex.largest_generator_dispatch_coefficient, Some(1.));
    }
}
