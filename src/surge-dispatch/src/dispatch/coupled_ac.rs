// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Fixed commitment AC SCED with explicit intertemporal generator and
//! aggregate load ramps. Independent OPFs supply starting points only.

use super::*;
use crate::sced::ac::{extract_ac_interval, prepare_ac_interval};
use std::collections::BTreeMap;
use surge_opf::ac::horizon::{self, AcInterval, Power, Ramp};
use surge_opf::{AcOpfRuntime, DiscreteMode, WarmStart};

// With explicit offline trajectories the commitment, period-specific
// minimum and ramp rates determine offline MW. DC primal values are only
// starting points for the online intervals. Reconstruct the same edges
// for independent seeds and for the full time-coupled AC constraints.
fn canonical_trajectory_starts(
    network: &Network,
    spec: DispatchProblemSpec<'_>,
    active: &[usize],
) -> std::collections::HashMap<usize, Vec<f64>> {
    let mut starts = spec.ac_generator_warm_start_p_mw.clone();
    if spec.offline_commitment_trajectories {
        let n = spec.n_periods;
        let bounds: std::collections::HashMap<_, _> = spec
            .generator_dispatch_bounds
            .profiles
            .iter()
            .map(|p| (p.resource_id.as_str(), &p.p_min_mw))
            .collect();
        for (j, &idx) in active.iter().enumerate() {
            let g = &network.generators[idx];
            if g.is_storage() {
                continue;
            }
            let floor = |t: usize| {
                bounds
                    .get(g.id.trim())
                    .and_then(|v| v.get(t))
                    .copied()
                    .unwrap_or(g.pmin)
            };
            let on = |t| spec.period(t).is_committed(j);
            let mut output = vec![0.; n];
            let mut prior = spec.initial_commitment_at(j).unwrap_or(true);
            for t in 0..n {
                let now = on(t);
                if now && !prior {
                    let mut power = floor(t);
                    for k in (0..t).rev() {
                        power -= g.startup_ramp_mw_per_period(spec.period_hours(k + 1));
                        if power <= 1e-9 || on(k) {
                            break;
                        }
                        output[k] += power;
                    }
                } else if !now && prior {
                    let mut power = if t == 0 {
                        spec.prev_dispatch_mw_at(j).unwrap_or_else(|| floor(0))
                    } else {
                        floor(t - 1)
                    };
                    for (k, mw) in output.iter_mut().enumerate().skip(t) {
                        power -= g.shutdown_ramp_mw_per_period(spec.period_hours(k));
                        if power <= 1e-9 || on(k) {
                            break;
                        }
                        *mw += power;
                    }
                }
                prior = now;
            }
            if starts.contains_key(&j) || output.iter().any(|&v| v > 0.) {
                for (t, v) in output.iter_mut().enumerate() {
                    if on(t) {
                        *v = spec.ac_generator_warm_start_p_mw_at(t, j).unwrap_or(g.p);
                    }
                }
                starts.insert(j, output);
            }
        }
        return starts;
    }
    // Other trajectory modes can carry explicit fixed-off MW targets.
    // Preserve these unless they already match a transition to roundoff.
    let base = network.base_mva;
    for (&j, values) in &mut starts {
        let Some(&idx) = active.get(j) else { continue };
        let generator = &network.generators[idx];
        if generator.is_storage() {
            continue;
        }
        let mut prior = spec.initial_commitment_at(j).unwrap_or(true);
        let mut up = Vec::with_capacity(spec.n_periods);
        let mut down = Vec::with_capacity(spec.n_periods);
        for t in 0..spec.n_periods {
            let on = spec.period(t).is_committed(j);
            up.push(on && !prior);
            down.push(!on && prior);
            prior = on;
        }
        for (t, mw) in values.iter_mut().take(spec.n_periods).enumerate() {
            if spec.period(t).is_committed(j) || *mw <= 0. {
                continue;
            }
            let trajectory = crate::scuc::pricing::fixed_commitment_trajectory_offset_pu(
                generator,
                &spec,
                t,
                spec.n_periods,
                &up,
                &down,
                spec.prev_dispatch_mw_at(j),
                base,
            ) * base;
            if trajectory > 0. && (*mw - trajectory).abs() <= 1e-5 * base {
                *mw = trajectory;
            }
        }
    }
    starts
}

#[test]
fn repair_only_roundoff_in_offline_trajectory_targets() {
    use surge_network::network::{CommitmentParams, Generator};
    let mut net = Network::new("trajectory");
    net.base_mva = 100.;
    let mut g = Generator::new(1, 0., 1.);
    g.pmin = 170.;
    g.pmax = 355.;
    g.commitment = Some(CommitmentParams {
        startup_ramp_mw_per_min: Some(88.75 / 60.),
        ..Default::default()
    });
    net.generators.push(g);
    let mut opts = crate::legacy::DispatchOptions {
        n_periods: 2,
        horizon: Horizon::TimeCoupled,
        commitment: CommitmentMode::Fixed {
            commitment: vec![false],
            per_period: Some(vec![vec![false], vec![true]]),
        },
        ..Default::default()
    };
    for (input, expected) in [
        (81.249985, 81.25),
        (81.249465, 81.25),
        (81.248, 81.248),
        (80., 80.),
        (0., 0.),
    ] {
        opts.ac_generator_warm_start_p_mw
            .insert(0, vec![input, 171.]);
        let spec = DispatchProblemSpec::from_options(&opts);
        let starts = canonical_trajectory_starts(&net, spec, &[0]);
        assert!((starts[&0][0] - expected).abs() < 1e-10);
        assert_eq!(starts[&0][1], 171.);
        assert_eq!(spec.ac_generator_warm_start_p_mw_at(0, 0), Some(input));
    }
}

#[test]
fn offline_trajectory_uses_the_commitment_even_with_a_different_dc_incumbent() {
    use surge_network::network::{CommitmentParams, Generator};
    let mut net = Network::new("offline");
    net.base_mva = 100.;
    let mut g = Generator::new(1, 0., 1.);
    g.id = "sd_01096".into();
    g.pmin = 254.83000278;
    g.pmax = 660.;
    g.commitment = Some(CommitmentParams {
        shutdown_ramp_mw_per_min: Some(150. / 60.),
        startup_ramp_mw_per_min: Some(60. / 60.),
        ..Default::default()
    });
    net.generators.push(g);
    let mut opts = crate::legacy::DispatchOptions {
        n_periods: 2,
        horizon: Horizon::TimeCoupled,
        offline_commitment_trajectories: true,
        commitment: CommitmentMode::Fixed {
            commitment: vec![true],
            per_period: Some(vec![vec![true], vec![false]]),
        },
        ..Default::default()
    };
    for (prev, off) in [
        (254.826069997, 104.828750286),
        (254.823261, 104.827856597),
        (255., 0.),
    ] {
        opts.ac_generator_warm_start_p_mw.insert(0, vec![prev, off]);
        let spec = DispatchProblemSpec::from_options(&opts);
        let values = canonical_trajectory_starts(&net, spec, &[0]);
        assert_eq!(values[&0][0], prev);
        assert!((values[&0][1] - 104.83000278).abs() < 1e-9);
        assert_eq!(spec.ac_generator_warm_start_p_mw_at(1, 0), Some(off));
    }
    opts.n_periods = 4;
    opts.ac_generator_warm_start_p_mw.clear();
    opts.commitment = CommitmentMode::Fixed {
        commitment: vec![false],
        per_period: Some(vec![vec![false], vec![false], vec![false], vec![true]]),
    };
    opts.generator_dispatch_bounds
        .profiles
        .push(crate::request::GeneratorDispatchBoundsProfile {
            resource_id: "sd_01096".into(),
            p_min_mw: vec![10., 20., 30., 170.],
            p_max_mw: vec![660.; 4],
            q_min_mvar: None,
            q_max_mvar: None,
        });
    let values = canonical_trajectory_starts(&net, DispatchProblemSpec::from_options(&opts), &[0]);
    assert_eq!(&values[&0][..3], &[0., 50., 110.]);
}

fn generator_ramps(
    g: &surge_network::network::Generator,
    spec: DispatchProblemSpec<'_>,
    j: usize,
    t: usize,
) -> (f64, f64) {
    let dt = spec.period_hours(t);
    let on = spec.period(t).is_committed(j);
    let prior_on = if t == 0 {
        spec.initial_commitment_at(j).unwrap_or(true)
    } else {
        spec.period(t - 1).is_committed(j)
    };
    let up = if on && prior_on {
        g.ramp_up_avg_mw_per_min().unwrap_or(f64::INFINITY) * 60. * dt
    } else {
        g.startup_ramp_mw_per_period(dt)
    };
    let down = if on {
        g.ramp_down_avg_mw_per_min().unwrap_or(f64::INFINITY) * 60. * dt
    } else {
        g.shutdown_ramp_mw_per_period(dt)
    };

    (up, down)
}

// Propagate the exact ramp rows in both directions. This keeps independently
// solved seeds within reach of fixed startup/shutdown points, including
// future ones. Joint dispatch always uses the original physical profiles.
fn reachable_seed_bounds(
    network: &Network,
    spec: DispatchProblemSpec<'_>,
    active: &[usize],
) -> crate::request::GeneratorDispatchBoundsProfiles {
    let mut boxes = spec.generator_dispatch_bounds.clone();
    let lookup = network.gen_index_by_id();
    let mut local_ids = vec![None; network.generators.len()];
    for (j, &i) in active.iter().enumerate() {
        local_ids[i] = Some(j);
    }
    for b in &mut boxes.profiles {
        let Some(&i) = lookup.get(b.resource_id.as_str()) else {
            continue;
        };
        let Some(j) = local_ids[i] else { continue };
        let g = &network.generators[i];
        let n = spec.n_periods;
        let mut upper = b.p_max_mw.clone();
        let mut lower = b.p_min_mw.clone();
        if upper.len() != n || lower.len() != n {
            continue;
        }
        for t in 0..n {
            if !spec.period(t).is_committed(j) {
                upper[t] = spec.ac_generator_warm_start_p_mw_at(t, j).unwrap_or(0.);
                lower[t] = upper[t];
            }
        }
        let ramps: Vec<_> = (0..n).map(|t| generator_ramps(g, spec, j, t)).collect();
        if !propagate_bounds(&mut lower, &mut upper, &ramps, spec.prev_dispatch_mw_at(j)) {
            continue;
        }
        for t in 0..n {
            if spec.period(t).is_committed(j) {
                b.p_min_mw[t] = lower[t];
                b.p_max_mw[t] = upper[t];
            }
        }
    }
    boxes
}

fn propagate_bounds(
    lower: &mut [f64],
    upper: &mut [f64],
    ramps: &[(f64, f64)],
    initial: Option<f64>,
) -> bool {
    let n = ramps.len();
    for t in 0..n {
        let (up, down) = ramps[t];
        if t > 0 {
            upper[t] = upper[t].min(upper[t - 1] + up);
            lower[t] = lower[t].max(lower[t - 1] - down);
        } else if let Some(p) = initial {
            upper[t] = upper[t].min(p + up);
            lower[t] = lower[t].max(p - down);
        }
    }
    for t in (1..n).rev() {
        upper[t - 1] = upper[t - 1].min(upper[t] + ramps[t].1);
        lower[t - 1] = lower[t - 1].max(lower[t] - ramps[t].0);
    }
    lower.iter().zip(upper).all(|(&l, u)| l <= *u)
}

#[test]
fn seed_ranges_reach_future_fixed_points_without_losing_ramp_asymmetry() {
    let mut lo = [0., 0., 25.];
    let mut hi = [100., 100., 25.];
    assert!(propagate_bounds(
        &mut lo,
        &mut hi,
        &[(10., 5.); 3],
        Some(10.)
    ));
    assert_eq!(lo, [5., 15., 25.]);
    assert_eq!(hi, [20., 30., 25.]);
    assert!(!propagate_bounds(
        &mut [90., 0.],
        &mut [100., 0.],
        &[(10., 5.); 2],
        None
    ));
}

// Flat DC magnitudes can produce enormous reactive flows across low-X
// transformers with off-nominal taps. Compare both voltage profiles with
// the same AC branch equations before discarding a supplied start.
fn prefer_network_voltages(network: &Network, spec: DispatchProblemSpec<'_>) -> bool {
    if spec.ac_bus_warm_start_va_rad.is_empty()
        || spec
            .ac_bus_warm_start_vm_pu
            .values()
            .flatten()
            .any(|vm| (*vm - 1.).abs() > 1e-8)
    {
        return false;
    }
    let index = network.bus_index_map();
    let mut forced_overload = false;
    let mut dc = 0f64;
    let mut ac = 0f64;
    let schedule = spec.cleared_branch_states.first();
    for (k, br) in network.branches.iter().enumerate() {
        let on = schedule
            .and_then(|states| states.get(k))
            .copied()
            .unwrap_or(br.in_service);
        if !on || br.rating_a_mva <= 0. {
            continue;
        }
        let (Some(&f), Some(&t)) = (index.get(&br.from_bus), index.get(&br.to_bus)) else {
            continue;
        };
        let (Some(vf), Some(vt)) = (
            spec.ac_bus_warm_start_va_rad_at(0, f),
            spec.ac_bus_warm_start_va_rad_at(0, t),
        ) else {
            continue;
        };
        // For flat voltages the smallest possible series current,
        // over all phase differences, is |1/tap - 1| / |Z|. Angle
        // errors alone are insufficient evidence for replacing the
        // DC start. The transformer ratio itself must force overload.
        if br.tap > 0. && br.tap != 1. {
            let u = br.tap.recip();
            let z = br.r.hypot(br.x);
            forced_overload |=
                z > 0. && u.max(1.) * (u - 1.).abs() * network.base_mva > z * br.rating_a_mva;
        }
        let load = |u, v, a| {
            let flow = br.power_flows_pu(u, v, a, 1e-20);
            flow.p_from_pu
                .hypot(flow.q_from_pu)
                .max(flow.p_to_pu.hypot(flow.q_to_pu))
                * network.base_mva
                / br.rating_a_mva
        };
        let a = &network.buses[f];
        let b = &network.buses[t];
        dc = dc.max(load(1., 1., vf - vt));
        ac = ac.max(load(
            a.voltage_magnitude_pu,
            b.voltage_magnitude_pu,
            a.voltage_angle_rad - b.voltage_angle_rad,
        ));
    }
    forced_overload && dc > ac.max(1.)
}

#[test]
fn voltage_choice_respects_ac_targets_and_cleared_topology() {
    use surge_network::network::{Branch, Bus, BusType};
    let mut net = Network::new("voltage starts");
    net.base_mva = 100.;
    net.buses.push(Bus::new(1, BusType::Slack, 230.));
    net.buses.push(Bus::new(2, BusType::PQ, 230.));
    let mut line = Branch::new_line(1, 2, 0., 0.01, 0.);
    line.rating_a_mva = 100.;
    line.tap = 1.05;
    net.buses[0].voltage_magnitude_pu = 1.05;
    net.branches.push(line);
    let mut opts = crate::legacy::DispatchOptions::default();
    opts.ac_bus_warm_start_va_rad.insert(0, vec![0.1]);
    opts.ac_bus_warm_start_va_rad.insert(1, vec![0.]);
    let choose = |opts: &crate::legacy::DispatchOptions| {
        prefer_network_voltages(&net, DispatchProblemSpec::from_options(opts))
    };
    assert!(choose(&opts));
    opts.cleared_branch_states = vec![vec![false]];
    assert!(!choose(&opts));
    opts.cleared_branch_states.clear();
    opts.ac_bus_warm_start_vm_pu.insert(0, vec![1., 1.01]);
    assert!(!choose(&opts));
    opts.ac_bus_warm_start_vm_pu.clear();
    net.branches[0].tap = 1.;
    assert!(!prefer_network_voltages(
        &net,
        DispatchProblemSpec::from_options(&opts)
    ));
}

fn ramp_rows(network: &Network, spec: DispatchProblemSpec<'_>) -> Vec<Ramp> {
    let mut rows = Vec::new();
    let scale = network.base_mva;
    let mut groups = BTreeMap::<_, Vec<usize>>::new();
    for (i, d) in spec
        .dispatchable_loads
        .iter()
        .enumerate()
        .filter(|(_, d)| d.in_service)
    {
        if let Some(name) = d.ramp_group.as_deref() {
            groups.entry(name).or_default().push(i);
        }
    }
    for t in 0..spec.n_periods {
        let dt = spec.period_hours(t);
        for (j, (i, g)) in network
            .generators
            .iter()
            .enumerate()
            .filter(|(_, g)| g.in_service)
            .enumerate()
        {
            let initial = if t == 0 {
                let Some(p) = spec.prev_dispatch_mw_at(j) else {
                    continue;
                };
                p
            } else {
                0.
            };
            let (up, down) = generator_ramps(g, spec, j, t);
            if up.is_finite() || down.is_finite() {
                rows.push(Ramp {
                    period: t,
                    power: Power::Generator(i),
                    lower: (initial - down) / scale,
                    upper: (initial + up) / scale,
                });
            }
        }
        for blocks in groups.values() {
            let loads = || blocks.iter().map(|&i| &spec.dispatchable_loads[i]);
            let fixed = |k: usize| {
                blocks
                    .iter()
                    .filter_map(|i| spec.dl_offer_schedules.get(i)?.ramp_fixed_p_pu.get(k))
                    .sum::<f64>()
            };
            let prev = if t == 0 {
                let Some(p) = loads().find_map(|l| l.initial_p_pu) else {
                    continue;
                };
                p
            } else {
                fixed(t - 1)
            };
            let up = loads()
                .filter_map(|l| l.ramp_up_pu_per_hr)
                .fold(f64::INFINITY, f64::min)
                * dt;
            let down = loads()
                .filter_map(|l| l.ramp_down_pu_per_hr)
                .fold(f64::INFINITY, f64::min)
                * dt;
            if up.is_finite() || down.is_finite() {
                let shift = prev - fixed(t);
                rows.push(Ramp {
                    period: t,
                    power: Power::LoadBlocks(blocks.clone()),
                    lower: shift - down,
                    upper: shift + up,
                });
            }
        }
    }
    rows
}

// Q from a switched shunt is b*Vm². Nearest-step rounding across many
// banks can bias the whole island in one direction, even if each error
// is small. Start at those nearest steps and move toward the other
// bracketing step, preferring the least decisive roundings. Only the
// subsequent fixed-control AC solve can establish feasibility.
fn balance_shunt_steps(network: &Network, vm: &[f64], dispatch: &mut [(usize, f64, f64)]) -> usize {
    let banks = &network.controls.switched_shunts_opf;
    if banks.len() < 2 || dispatch.len() != banks.len() || vm.len() != network.buses.len() {
        return 0;
    }
    let buses = network.bus_index_map();
    // For opposing banks on the same bus only their net susceptance
    // is observable. Their individual fractional steps depend on how
    // the relaxation split that net value. Preserve the pair together.
    let mut polarity = vec![(false, false); vm.len()];
    for (bank, &(bus, _, _)) in banks.iter().zip(dispatch.iter()) {
        if buses.get(&bank.bus) != Some(&bus) {
            return 0;
        }
        polarity[bus].0 |= bank.b_min_pu >= 0. && bank.b_max_pu > 0.;
        polarity[bus].1 |= bank.b_max_pu <= 0. && bank.b_min_pu < 0.;
    }
    let islands = surge_ac::topology::islands::detect_islands(network, &buses);
    let mut island_of = vec![0; vm.len()];
    for (k, component) in islands.components.iter().enumerate() {
        for &i in component {
            island_of[i] = k;
        }
    }
    let mut groups = vec![Vec::new(); islands.n_islands];
    for (i, (bank, &(bus, continuous, fixed))) in banks.iter().zip(dispatch.iter()).enumerate() {
        if polarity[bus] != (true, true)
            && bank.b_step_pu > 0.
            && bank.b_step_pu.is_finite()
            && continuous.is_finite()
            && fixed.is_finite()
            && vm[bus].is_finite()
            && vm[bus] > 0.
        {
            groups[island_of[bus]].push(i);
        }
    }
    let mut moved = 0;
    for mut group in groups {
        let mut excess: f64 = group
            .iter()
            .map(|&i| {
                let (bus, continuous, fixed) = dispatch[i];
                (fixed - continuous) * vm[bus].powi(2)
            })
            .sum();
        if group.len() < 2 || !excess.is_finite() || excess == 0. {
            continue;
        }
        let direction = excess.signum();
        let fraction = |i: usize| (dispatch[i].2 - dispatch[i].1) * direction / banks[i].b_step_pu;
        group.sort_by(|&i, &j| fraction(j).total_cmp(&fraction(i)));
        for i in group {
            let (bus, continuous, fixed) = dispatch[i];
            if (fixed - continuous) * direction <= 0. {
                break;
            }
            let bank = &banks[i];
            let other = bank.round_to_steps(fixed - direction * bank.b_step_pu);
            let next = excess + (other - fixed) * vm[bus].powi(2);
            if next.abs() < excess.abs() {
                dispatch[i].2 = other;
                moved += 1;
                excess = next;
                if excess * direction <= 0. {
                    break;
                }
            }
        }
    }
    moved
}

// With little voltage headroom a small round-up of capacitive support
// can be impossible to absorb locally, even if island-wide Q is balanced.
// Use the fraction of available upward voltage margin as the weight of
// the higher step. At midrange this is ordinary nearest-step rounding.
// Only chooses starting controls. The joint AC solve fixes and checks them.
fn shunt_rounding_bias(vm: f64, lower: f64, upper: f64) -> f64 {
    if upper <= lower || !vm.is_finite() {
        return 0.;
    }
    0.5 - ((vm - lower) / (upper - lower)).clamp(0., 1.)
}

fn round_with_voltage_margin(
    network: &Network,
    vm: &[f64],
    dispatch: &mut [(usize, f64, f64)],
) -> usize {
    let banks = &network.controls.switched_shunts_opf;
    if dispatch.len() != banks.len() || vm.len() != network.buses.len() {
        return 0;
    }
    let buses = network.bus_index_map();
    // On a radial bus there is only one path for the bank's reactive
    // output. The first-order voltage change for a step is X * Vm * ΔB
    // (ΔV ≈ X ΔQ / Vm). Do not apply the one-branch estimate in a mesh.
    let mut feeds = vec![Vec::new(); vm.len()];
    for branch in network.branches.iter().filter(|br| br.in_service) {
        if let (Some(&i), Some(&j)) = (buses.get(&branch.from_bus), buses.get(&branch.to_bus)) {
            feeds[i].push((j, branch.x));
            feeds[j].push((i, branch.x));
        }
    }
    let original: Vec<_> = dispatch.iter().map(|s| s.2).collect();
    let mut excess = vec![0.; vm.len()];
    for (bank, &mut (i, continuous, ref mut fixed)) in banks.iter().zip(dispatch.iter_mut()) {
        if buses.get(&bank.bus) != Some(&i) || bank.b_step_pu <= 0. || !continuous.is_finite() {
            continue;
        }
        let bus = &network.buses[i];
        let bias = shunt_rounding_bias(vm[i], bus.voltage_min_pu, bus.voltage_max_pu);
        // At a voltage bound an unweighted half-step bias can flip even
        // a fully selected capacitor or reactor. Taper the adjustment to
        // zero at a realizable step. Keep the full bias at a midpoint.
        let distance = (continuous - bank.round_to_steps(continuous)).abs();
        let mut next = bank.round_to_steps(continuous + bias * (2. * distance).min(bank.b_step_pu));
        // Keep one step of headroom when an energized, single-polarity
        // bank is close to its adverse voltage limit. Never move past the
        // opposite bound, switch the bank's polarity or change a fixed step.
        if let &[(_, x)] = feeds[i].as_slice()
            && *fixed != 0.
            && x > 0.
            && (bank.b_min_pu >= 0. || bank.b_max_pu <= 0.)
        {
            let step = bank.b_step_pu.copysign(*fixed);
            let dv = x * vm[i] * step;
            let low = bus.voltage_min_pu;
            let high = bus.voltage_max_pu;
            if (dv > 0. && vm[i] > high - dv && vm[i] - dv > low)
                || (dv < 0. && vm[i] < low - dv && vm[i] - dv < high)
            {
                next = bank.round_to_steps(*fixed - step);
            }
        }
        *fixed = next;
        excess[i] += (next - continuous) * vm[i].powi(2);
    }
    // On a feeder with terminal loads, the branch to the rest of the
    // network carries the combined rounding error of nearby banks.
    // Two capacitors can round up together even though their total Q
    // would be closer to the continuous solution with one less step.
    for (bank, &mut (i, continuous, ref mut fixed)) in banks.iter().zip(dispatch.iter_mut()) {
        if buses.get(&bank.bus) != Some(&i)
            || bank.b_min_pu < 0.
            || bank.b_step_pu <= 0.
            || feeds[i].len() < 2
            || excess[i] <= 0.
            || *fixed <= continuous + 1e-9
        {
            continue;
        }
        let mut paths = feeds[i].iter().filter(|(j, _)| feeds[*j].len() > 1);
        let Some(&(j, x)) = paths.next() else {
            continue;
        };
        if paths.next().is_some() || x <= 0. || excess[j] <= 0. {
            continue;
        }
        let lower = bank.round_to_steps(*fixed - bank.b_step_pu);
        let step = *fixed - lower;
        let margin = vm[i] - network.buses[i].voltage_min_pu;
        // Coordinate only a large step relative to local voltage margin.
        // The move from the relaxed point to the lower step must still
        // fit within that margin. The joint AC solve verifies voltages.
        if lower + 1e-9 >= continuous
            || x * vm[i] * step <= margin
            || x * vm[i] * (continuous - lower) >= margin
        {
            continue;
        }
        let delta = step * vm[i].powi(2);
        let pair = excess[i] + excess[j];
        if (pair - delta).abs() < pair {
            *fixed = lower;
            excess[i] -= delta;
        }
    }
    dispatch
        .iter()
        .zip(original)
        .filter(|(s, old)| s.2 != *old)
        .count()
}

#[test]
fn shunt_bias_uses_voltage_headroom_and_is_bounded() {
    assert_eq!(shunt_rounding_bias(1., 0.875, 1.125), 0.);
    assert_eq!(shunt_rounding_bias(1.2, 0.875, 1.125), -0.5);
    assert_eq!(shunt_rounding_bias(0.8, 0.875, 1.125), 0.5);
    assert_eq!(shunt_rounding_bias(1., 1., 1.), 0.);
}

// A voltage difference across a phase shifter includes the shifter's
// own angle. Reusing only voltages can impose a large spurious transfer,
// particularly on low-reactance branches. Carry the matching continuous
// settings with the recovered point. Respect target outages, fixed
// devices and bounds even if the neighboring period had different ones.
fn recover_transformers(
    src: &Network,
    dst: &Network,
    seed: &surge_solution::OpfDeviceDispatch,
    controls: &mut surge_solution::OpfDeviceDispatch,
) {
    use surge_network::network::branch::{PhaseMode, TapMode};
    let matching = |i: usize| {
        let a = src.branches.get(i)?;
        let b = dst.branches.get(i)?;
        if !a.in_service
            || !b.in_service
            || a.from_bus != b.from_bus
            || a.to_bus != b.to_bus
            || a.circuit != b.circuit
        {
            return None;
        }
        b.opf_control.as_ref()
    };
    for &(i, _, tap) in &seed.tap_dispatch {
        if let Some(ctrl) = matching(i)
            && ctrl.tap_mode == TapMode::Continuous
            && ctrl.tap_step <= 0.
            && (ctrl.tap_min..=ctrl.tap_max).contains(&tap)
        {
            controls.tap_dispatch.push((i, tap, tap));
        }
    }
    for &(i, _, phase) in &seed.phase_dispatch {
        if let Some(ctrl) = matching(i)
            && ctrl.phase_mode == PhaseMode::Continuous
            && ctrl.phase_step_rad <= 0.
            && (ctrl.phase_min_rad..=ctrl.phase_max_rad).contains(&phase)
        {
            controls.phase_dispatch.push((i, phase, phase));
        }
    }
}

#[test]
fn recovered_voltages_preserve_only_compatible_transformer_settings() {
    use surge_network::network::{
        Branch,
        branch::{BranchOpfControl, PhaseMode, TapMode},
    };
    let mut a = Network::new("seed");
    let mut br = Branch::new_line(1, 2, 0., 0.00125, 0.);
    br.opf_control = Some(BranchOpfControl {
        phase_mode: PhaseMode::Continuous,
        tap_mode: TapMode::Continuous,
        ..Default::default()
    });
    a.branches = vec![br; 5];
    let mut b = a.clone();
    b.branches[1].in_service = false;
    b.branches[2].to_bus = 3;
    b.branches[3].opf_control = None;
    let c = b.branches[4].opf_control.as_mut().unwrap();
    c.phase_max_rad = 0.01;
    c.tap_mode = TapMode::Fixed;
    let mut seed = surge_solution::OpfDeviceDispatch::default();
    for i in 0..5 {
        seed.phase_dispatch.push((i, 0.25, 0.25));
        seed.tap_dispatch.push((i, 1.03, 1.03));
    }
    let mut recovered = surge_solution::OpfDeviceDispatch::default();
    recover_transformers(&a, &b, &seed, &mut recovered);
    assert_eq!(recovered.tap_dispatch, [(0, 1.03, 1.03)]);
    assert_eq!(recovered.phase_dispatch, [(0, 0.25, 0.25)]);
}

// Discrete decisions are fixed at the selected settings.
// Include every shunt at a bus in the admittance of the joint model.
fn pin_controls(p: &mut AcInterval, seed: &surge_solution::OpfDeviceDispatch) {
    for &(i, _, tap) in &seed.tap_dispatch {
        p.network.branches[i].tap = tap;
    }
    for &(i, _, phase) in &seed.phase_dispatch {
        p.network.branches[i].phase_shift_rad = phase;
    }
    for &(i, _, b) in &seed.switched_shunt_dispatch {
        p.network.buses[i].shunt_susceptance_mvar += b * p.network.base_mva;
    }
    p.network.controls.switched_shunts_opf.clear();
    p.options.optimize_switched_shunts = false;
    p.options.optimize_taps = false;
    p.options.optimize_phase_shifters = false;
    p.options.discrete_mode = DiscreteMode::Continuous;
    p.options.discrete_polish = false;
}

// Spread the first wave over the horizon so a difficult first hour alone
// cannot trigger the fallback. Sampling affects only optional starting points.
fn probe_periods(n: usize) -> Vec<usize> {
    if n < 2 {
        return (0..n).collect();
    }
    let count = (n - 1).isqrt() + 1;
    (0..count).map(|i| i * (n - 1) / (count - 1)).collect()
}

fn needs_seed_projection(samples: impl Iterator<Item = bool>) -> bool {
    let (mut count, mut failures, mut previous_failed) = (0, 0, false);
    for solved in samples {
        if !solved && previous_failed {
            return true;
        }
        count += 1;
        failures += usize::from(!solved);
        previous_failed = !solved;
    }
    failures > count / 2
}

#[test]
fn adjacent_failed_probes_trigger_projection_even_with_a_solved_majority() {
    assert!(needs_seed_projection(
        [true, true, true, false, false].into_iter()
    ));
    assert!(needs_seed_projection([false, true, false].into_iter()));
    assert!(!needs_seed_projection(
        [false, true, false, true, true].into_iter()
    ));
    assert!(!needs_seed_projection([true, true].into_iter()));
}

// In a mixed horizon, give each span bounded by failures one interior
// probe before switching it to the same fallback as a failed local OPF.
fn seed_midpoints(samples: &[(usize, bool)]) -> Vec<usize> {
    if !samples.iter().any(|&(_, ok)| ok) {
        return Vec::new();
    }
    samples
        .windows(2)
        .filter_map(|pair| {
            let (lo, left) = pair[0];
            let (hi, right) = pair[1];
            (!left && !right && hi - lo > 1).then(|| lo + (hi - lo) / 2)
        })
        .collect()
}

// Samples are sorted and include both ends. Never repeat a sampled OPF.
fn remaining_seeds(n: usize, samples: &[(usize, bool)]) -> Vec<bool> {
    let mut attempt = vec![false; n];
    for pair in samples.windows(2) {
        let (lo, left) = pair[0];
        let (hi, right) = pair[1];
        attempt[lo + 1..hi].fill(left || right);
    }
    attempt
}

#[test]
fn mixed_seed_results_only_expand_near_successes() {
    let mut samples: Vec<_> = probe_periods(48).into_iter().map(|t| (t, t == 0)).collect();
    let extra = seed_midpoints(&samples);
    assert_eq!(extra, [11, 19, 27, 35, 43]);
    samples.extend(extra.into_iter().map(|t| (t, false)));
    samples.sort_unstable();
    let plan = remaining_seeds(48, &samples);
    assert_eq!(plan.iter().filter(|&&v| v).count(), 6);
    assert!(plan[1..7].iter().all(|&v| v));
    samples.iter_mut().find(|(t, _)| *t == 19).unwrap().1 = true;
    let plan = remaining_seeds(48, &samples);
    assert!(plan[16..23].iter().enumerate().all(|(i, &v)| v == (i != 3)));
    assert!(!plan[14] && !plan[24]);
}

#[test]
fn uniform_seed_results_preserve_full_expansion_or_restoration() {
    for n in 0..=96 {
        for success in [true, false] {
            let probes = probe_periods(n);
            let samples: Vec<_> = probes.iter().map(|&t| (t, success)).collect();
            assert!(seed_midpoints(&samples).is_empty());
            for (t, attempt) in remaining_seeds(n, &samples).into_iter().enumerate() {
                assert_eq!(attempt, success && !probes.contains(&t));
            }
        }
    }
}

#[test]
fn seed_probes_cover_both_ends_in_order() {
    for n in 0..=96 {
        let times = probe_periods(n);
        assert!(times.windows(2).all(|p| p[0] < p[1]));
        assert_eq!(times.first().copied(), (n > 0).then_some(0));
        assert_eq!(times.last().copied(), n.checked_sub(1));
        if n > 0 {
            assert!(times.len().pow(2) >= n);
        }
    }
}

pub(super) fn solve(
    network: &Network,
    spec: DispatchProblemSpec<'_>,
    options: &AcOpfOptions,
    runtime: &AcOpfRuntime,
) -> Result<RawDispatchSolution, ScedError> {
    use rayon::prelude::*;
    if network
        .generators
        .iter()
        .any(|g| g.in_service && g.is_storage())
    {
        return Err(ScedError::InvalidInput(
            "joint AC does not yet model storage state of charge".into(),
        ));
    }
    if !matches!(spec.ramp_mode, crate::request::RampMode::Averaged)
        || spec.sced_ac_benders.orchestration.is_some()
        || sced_security_cuts_enabled_from_env()
        || (spec.enforce_flowgates
            && spec.max_nomogram_iter > 0
            && !network.nomograms.is_empty()
            && !network.flowgates.is_empty())
    {
        return Err(ScedError::InvalidInput("joint AC requires averaged ramp rates and does not support Benders, security cuts or nomogram iteration".into()));
    }
    let mut acc = SequentialDispatchAccumulator::new(network, spec);
    let active = network
        .generators
        .iter()
        .enumerate()
        .filter_map(|(i, g)| g.in_service.then_some(i))
        .collect::<Vec<_>>();
    // A previous planned Pg must never narrow the domain of a joint solve.
    let starts = canonical_trajectory_starts(network, spec, &active);
    let adaptive = std::env::var("SURGE_AC_ADAPTIVE_SEEDS").as_deref() == Ok("1");
    let reset = adaptive && prefer_network_voltages(network, spec);
    let empty = std::collections::HashMap::new();
    let local = DispatchProblemSpec {
        ac_bus_warm_start_vm_pu: if reset {
            &empty
        } else {
            spec.ac_bus_warm_start_vm_pu
        },
        ac_bus_warm_start_va_rad: if reset {
            &empty
        } else {
            spec.ac_bus_warm_start_va_rad
        },
        ac_generator_warm_start_p_mw: &starts,
        ramp_constraints_hard: false,
        enforce_shutdown_deloading: false,
        ..spec
    };
    let reachable = reset.then(|| reachable_seed_bounds(network, local, &active));
    let seed_spec = DispatchProblemSpec {
        generator_dispatch_bounds: reachable
            .as_ref()
            .unwrap_or(local.generator_dispatch_bounds),
        ..local
    };
    let contexts = build_owned_period_contexts_for_parallel(&local, &[]);
    let pool = ac_sced_thread_pool(spec.ac_sced_period_concurrency.unwrap_or(1).max(1))?;
    let mut seed_options = options.clone();
    seed_options.piecewise_linear_epigraph = true;
    seed_options.balance_ac_start = reset;
    // A stalled seed must not consume the horizon's iteration budget.
    seed_options.max_iterations = match options.max_iterations {
        0 => 150,
        n => n.min(150),
    };
    let discrete = options.discrete_mode == DiscreteMode::RoundAndCheck;
    let trace = std::env::var("SURGE_AC_PROGRESS").as_deref() == Ok("1");
    let seed_clock = Instant::now();
    if trace {
        eprintln!(
            "AC seeds start periods={} network_voltages={reset}",
            spec.n_periods
        );
    }

    let probes = if adaptive {
        probe_periods(spec.n_periods)
    } else {
        (0..spec.n_periods).collect()
    };
    let mut projection = seed_options.clone();
    projection.project_ac_start = true;
    // The local polish would solve for different rounded devices than
    // the voltage-aware settings fixed below in the joint AC model.
    if reset && discrete && options.optimize_switched_shunts {
        projection.discrete_polish = false;
    }
    // The independent projection supplies only voltages, dispatch and
    // rounded controls. Restore every thermal row in the joint problem.
    projection.enforce_thermal_limits = false;
    let prepare = |t: usize, attempt: bool, project: bool| {
        // Both AC builders apply profiles internally. Give them the
        // original network so fractional derates apply exactly once.
        let net = apply_profiles(network, &local, t);
        let ctx = contexts[t].borrow();
        let seed_started = Instant::now();
        let seed = if attempt {
            let local_solve = |opts: &AcOpfOptions| {
                solve_ac_sced_one_period(
                    t,
                    network,
                    if project { seed_spec } else { local },
                    opts,
                    runtime,
                    ctx,
                    None,
                    false,
                )
            };
            let trial = local_solve(if project { &projection } else { &seed_options });
            // Complete the period's own projection before borrowing a
            // different interval's voltages. Use the case settings for
            // this retry and keep the joint AC constraints unchanged.
            if trial.is_err()
                && project
                && discrete
                && (projection.optimize_taps || projection.optimize_phase_shifters)
            {
                let mut fixed = projection.clone();
                fixed.optimize_taps = false;
                fixed.optimize_phase_shifters = false;
                let retry = local_solve(&fixed);
                if trace {
                    eprintln!(
                        "AC seed fixed transformer retry period={t} solved={}",
                        retry.is_ok()
                    );
                }
                Some(retry)
            } else {
                Some(trial)
            }
        } else {
            None
        };
        let (solve_net, base_runtime) = prepare_ac_interval(network, local, runtime, ctx)?;
        let mut p = AcInterval {
            network: solve_net,
            options: options.clone(),
            runtime: base_runtime,
        };
        p.options.dt_hours = spec.period_hours(t);
        p.options.enforce_flowgates = spec.enforce_flowgates;
        let variable_dc = p
            .network
            .hvdc
            .links
            .iter()
            .any(|l| l.as_lcc().is_some_and(|d| d.has_variable_p_dc()));
        if crate::sced::ac::request_hvdc_uses_terminal_injections(local) && !variable_dc {
            p.options.include_hvdc = Some(false);
        }
        if p.options.include_hvdc != Some(false)
            && p.network.hvdc.has_point_to_point_links()
            && !variable_dc
        {
            return Err(ScedError::InvalidInput(
                "joint AC requires explicit HVDC topology or fixed terminal injections".into(),
            ));
        }
        let seeded = matches!(seed, Some(Ok(_)));
        if trace {
            eprintln!(
                "AC seed period={t} solved={seeded} attempted={attempt} elapsed={:.2}s",
                seed_started.elapsed().as_secs_f64()
            );
        }
        let (timing, controls) = match seed {
            Some(Ok(seed)) => {
                p.runtime.warm_start = Some(WarmStart::from_opf(&seed.opf_solution));
                (seed.timings, seed.opf_solution.devices)
            }
            other => {
                if let Some(Err(err)) = other {
                    if trace {
                        eprintln!(
                            "AC local failure period={t} {:?} error={err}",
                            std::thread::current().id()
                        );
                    }
                    tracing::warn!(period=t,%err,"joint AC using request seed");
                }
                let mut controls = surge_solution::OpfDeviceDispatch::default();
                if discrete && options.optimize_switched_shunts {
                    let buses = p.network.bus_index_map();
                    for shunt in &p.network.controls.switched_shunts_opf {
                        let bus = *buses
                            .get(&shunt.bus)
                            .ok_or_else(|| ScedError::InvalidInput("missing shunt bus".into()))?;
                        controls.switched_shunt_dispatch.push((
                            bus,
                            shunt.b_init_pu,
                            shunt.round_to_steps(shunt.b_init_pu),
                        ));
                    }
                }
                let timing = crate::sced::ac::AcScedPeriodTimings {
                    period_total_secs: seed_started.elapsed().as_secs_f64(),
                    ..Default::default()
                };
                (timing, controls)
            }
        };
        let mut controls = controls;
        let moved = if project
            && seeded
            && discrete
            && let Some(warm) = &p.runtime.warm_start
        {
            let round = if reset {
                round_with_voltage_margin
            } else {
                balance_shunt_steps
            };
            round(
                &p.network,
                &warm.voltage_magnitude_pu,
                &mut controls.switched_shunt_dispatch,
            )
        } else {
            0
        };
        Ok::<_, ScedError>((t, (net, p, timing, controls, seeded, moved)))
    };
    let mut first = pool.install(|| {
        probes
            .par_iter()
            .map(|&t| prepare(t, true, false))
            .collect::<Result<Vec<_>, _>>()
    })?;
    // A failed span can leave several intervals sharing stale voltages
    // across a shutdown. Keep good originals if their projections fail.
    let project = adaptive && needs_seed_projection(first.iter().map(|(_, item)| item.4));
    if project {
        if trace {
            eprintln!("AC projecting local starts before joint dispatch");
        }
        first = pool.install(|| {
            first
                .into_par_iter()
                .map(|old| {
                    let new = prepare(old.0, true, true)?;
                    Ok::<_, ScedError>(if new.1.4 || !old.1.4 { new } else { old })
                })
                .collect::<Result<Vec<_>, _>>()
        })?;
    }
    let restore = adaptive && !first.is_empty() && first.iter().all(|(_, item)| !item.4);
    if restore && trace {
        eprintln!(
            "AC seeds exhausted probes={} using request starts and joint feasibility restoration",
            first.len()
        );
    }
    if first.len() < spec.n_periods {
        let mut samples: Vec<_> = first.iter().map(|(t, item)| (*t, item.4)).collect();
        let midpoints = seed_midpoints(&samples);
        if !midpoints.is_empty() {
            let extra = pool.install(|| {
                midpoints
                    .par_iter()
                    .map(|&t| prepare(t, true, project))
                    .collect::<Result<Vec<_>, _>>()
            })?;
            samples.extend(extra.iter().map(|(t, item)| (*t, item.4)));
            samples.sort_unstable();
            first.extend(extra);
        }
        let plan = remaining_seeds(spec.n_periods, &samples);
        if trace {
            eprintln!(
                "AC seed plan probes={} midpoints={} remaining_attempts={} intervals={}",
                probes.len(),
                midpoints.len(),
                plan.iter().filter(|&&v| v).count(),
                spec.n_periods
            );
        }
        let rest = pool.install(|| {
            (0..spec.n_periods)
                .into_par_iter()
                .filter(|t| samples.binary_search_by_key(t, |&(i, _)| i).is_err())
                .map(|t| prepare(t, plan[t], project))
                .collect::<Result<Vec<_>, _>>()
        })?;
        first.extend(rest);
        first.sort_unstable_by_key(|(t, _)| *t);
    }
    let mut prepared: Vec<_> = first.into_iter().map(|(_, item)| item).collect();
    let mut intervals = Vec::new();
    let mut records = Vec::new();
    // A failed interval can lie on the low-voltage branch. Start from
    // nearby solved bus voltages without copying any neighbouring Pg
    // limits, awards or dispatch. Match shunts by identity and bus.
    for t in 0..prepared.len() {
        if prepared[t].4 {
            continue;
        }
        if let Some(k) = (0..prepared.len())
            .filter(|&k| prepared[k].4)
            .min_by_key(|k| t.abs_diff(*k))
        {
            let (_, src, _, d, _, _) = &prepared[k];
            let mut warm = prepared[t]
                .1
                .runtime
                .warm_start
                .clone()
                .unwrap_or_else(|| WarmStart {
                    voltage_magnitude_pu: Vec::new(),
                    voltage_angle_rad: Vec::new(),
                    pg: Vec::new(),
                    qg: Vec::new(),
                    dispatchable_load_p: Vec::new(),
                    dispatchable_load_q: Vec::new(),
                });
            let voltages = src.runtime.warm_start.as_ref().unwrap();
            warm.voltage_magnitude_pu
                .clone_from(&voltages.voltage_magnitude_pu);
            warm.voltage_angle_rad
                .clone_from(&voltages.voltage_angle_rad);
            let mut controls = prepared[t].3.clone();
            if discrete {
                recover_transformers(&src.network, &prepared[t].1.network, d, &mut controls);
            }
            for ((sh, entry), (other, value)) in prepared[t]
                .1
                .network
                .controls
                .switched_shunts_opf
                .iter()
                .zip(&mut controls.switched_shunt_dispatch)
                .zip(
                    src.network
                        .controls
                        .switched_shunts_opf
                        .iter()
                        .zip(&d.switched_shunt_dispatch),
                )
            {
                if sh.id == other.id && sh.bus == other.bus && entry.0 == value.0 {
                    entry.2 = sh.round_to_steps(value.2);
                }
            }
            prepared[t].1.runtime.warm_start = Some(warm);
            prepared[t].3 = controls;
        }
    }
    let mut moved = 0;
    for (net, mut p, timing, controls, _, changes) in prepared {
        moved += changes;
        if discrete {
            pin_controls(&mut p, &controls);
        }
        p.options.project_ac_start = project && !restore;
        p.options.balance_ac_start = reset;
        records.push((net, p.network.clone(), timing, controls));
        intervals.push(p);
    }
    if trace && moved > 0 {
        eprintln!("AC coordinated shunt rounding changed {moved} settings");
    }
    let topology = if spec.cleared_branch_states.is_empty() {
        Vec::new()
    } else {
        intervals
            .iter()
            .map(|p| p.network.branches.iter().map(|b| b.in_service).collect())
            .collect()
    };
    let online: Vec<Vec<bool>> = (0..spec.n_periods)
        .map(|t| {
            let mut state = vec![false; network.generators.len()];
            for (j, &i) in active.iter().enumerate() {
                state[i] = spec.period(t).is_committed(j);
            }
            state
        })
        .collect();
    if trace {
        eprintln!(
            "AC joint start periods={} seeds_elapsed={:.2}s",
            spec.n_periods,
            seed_clock.elapsed().as_secs_f64()
        );
    }
    let solutions =
        horizon::solve_with_restoration(intervals, ramp_rows(network, spec), &online, restore)
            .map_err(|e| ScedError::SolverError(format!("joint AC SCED: {e}")))?;
    let joint_seconds = solutions
        .iter()
        .map(|(s, _)| s.solve_time_secs)
        .sum::<f64>();
    for (t, ((net, mut solve_net, mut timing, d), (mut sol, awards))) in
        records.into_iter().zip(solutions).enumerate()
    {
        if discrete {
            sol.devices.tap_dispatch = d.tap_dispatch;
            sol.devices.phase_dispatch = d.phase_dispatch;
            sol.devices.switched_shunt_dispatch = d.switched_shunt_dispatch;
            // The joint problem had fixed shunts. Export the values used
            // in its admittance matrix, including a recovered seed.
            for (_, continuous, fixed) in &mut sol.devices.switched_shunt_dispatch {
                *continuous = *fixed;
            }
            sol.devices.discrete_feasible = d.discrete_feasible;
            sol.devices.discrete_violations = d.discrete_violations;
            solve_net.controls.switched_shunts_opf = net.controls.switched_shunts_opf.clone();
        }
        if let Some(stats) = &sol.ac_opf_timings {
            timing.nlp_build_secs += stats.nlp_build_secs;
            timing.nlp_solve_secs += stats.nlp_solve_secs;
            timing.opf_extract_secs += stats.extract_secs;
            timing.nlp_attempts += 1;
            timing.total_opf_calls += 1;
            timing.opf_total_secs += stats.total_secs;
            timing.period_total_secs += stats.total_secs;
        }
        let mut art =
            extract_ac_interval(&solve_net, spec, t, &active, sol, vec![], vec![], timing);
        // The joint iteration count belongs to the whole horizon.
        if t == 0
            && let Some(stats) = &mut art.opf_stats
        {
            stats.solve_time_secs = joint_seconds;
            stats.attempt_label = Some(if project && !restore {
                "time_coupled_projected_start".into()
            } else {
                "time_coupled".into()
            });
        }
        if t > 0 {
            art.period_solution.iterations = 0;
            art.opf_stats = None;
        }
        record_ac_sced_period_into_accumulator(&mut acc, &net, art);
        if let Some(market) = &options.active_reserves {
            use horizon::reserves::{PRODUCTS, Resource};
            let period = &mut acc.periods[t];
            let loads: Vec<_> = spec
                .dispatchable_loads
                .iter()
                .enumerate()
                .filter_map(|(i, d)| d.in_service.then_some(i))
                .collect();
            for product in PRODUCTS {
                period
                    .reserve_awards
                    .insert(product.into(), vec![0.; active.len()]);
                period
                    .dr_reserve_awards
                    .insert(product.into(), vec![0.; loads.len()]);
            }
            for award in awards {
                let key = PRODUCTS[award.product];
                let (values, index) = match &market.devices[award.device].resource {
                    Resource::Generator(i) => {
                        (period.reserve_awards.get_mut(key), active.binary_search(i))
                    }
                    Resource::Demand { blocks, .. } => (
                        period.dr_reserve_awards.get_mut(key),
                        loads.binary_search(&blocks[0]),
                    ),
                };
                let j = index
                    .map_err(|_| ScedError::InvalidInput("inactive reserve resource".into()))?;
                values.unwrap()[j] += award.mw;
            }
        }
    }
    let mut result = acc.finish();
    result.branch_commitment_state = topology;
    result.ac_p_balance_penalty_per_mw =
        Some(options.bus_active_power_balance_slack_penalty_per_mw).filter(|&v| v > 0.);
    result.ac_q_balance_penalty_per_mvar =
        Some(options.bus_reactive_power_balance_slack_penalty_per_mvar).filter(|&v| v > 0.);
    result.ac_thermal_penalty_per_mva =
        Some(options.thermal_limit_slack_penalty_per_mva).filter(|&v| v > 0.);
    result.ac_voltage_penalty_per_pu =
        Some(options.voltage_magnitude_slack_penalty_per_pu).filter(|&v| v > 0.);
    result.ac_angle_penalty_per_rad =
        Some(options.angle_difference_slack_penalty_per_rad).filter(|&v| v > 0.);
    Ok(result)
}

#[cfg(test)]
mod shunt_tests {
    use super::{Network, balance_shunt_steps, round_with_voltage_margin};
    use surge_network::network::{Branch, Bus, BusType, SwitchedShuntOpf};

    fn setup() -> Network {
        let mut net = Network::new("shunt rounding");
        net.buses.push(Bus::new(11, BusType::Slack, 138.));
        net.buses.push(Bus::new(23, BusType::PQ, 138.));
        net.branches.push(Branch::new_line(11, 23, 0., 0.1, 0.));
        for bus in [11, 23] {
            net.controls.switched_shunts_opf.push(SwitchedShuntOpf {
                id: bus.to_string(),
                bus,
                b_min_pu: -1.,
                b_max_pu: 1.,
                b_init_pu: 0.,
                b_step_pu: 1.,
            });
        }
        net
    }

    #[test]
    fn voltage_margin_does_not_reverse_integral_or_near_integral_steps() {
        let mut net = setup();
        for b in &mut net.buses {
            b.voltage_min_pu = 0.9;
            b.voltage_max_pu = 1.1;
        }
        let mut fixed = [(0, 0.999999, 1.), (1, -1., -1.)];
        assert_eq!(round_with_voltage_margin(&net, &[1.1, 0.9], &mut fixed), 0);
        let mut marginal = [(0, 0.51, 1.), (1, -0.51, -1.)];
        assert_eq!(
            round_with_voltage_margin(&net, &[1.1, 0.9], &mut marginal),
            2
        );
        assert_eq!(marginal, [(0, 0.51, 0.), (1, -0.51, 0.)]);
    }

    #[test]
    fn adjacent_capacitors_on_a_weak_feeder_share_rounding_error() {
        let mut net = setup();
        for bus in [31, 42] {
            net.buses.push(Bus::new(bus, BusType::PQ, 138.));
        }
        // Bus 23 has one live path to the grid through 11 and one leaf.
        net.branches[0].x = 0.15;
        net.branches.push(Branch::new_line(23, 31, 0., 0.1, 0.));
        net.branches.push(Branch::new_line(11, 42, 0., 0.1, 0.));
        for b in &mut net.buses {
            b.voltage_min_pu = 0.9;
            b.voltage_max_pu = 1.1;
        }
        for bank in &mut net.controls.switched_shunts_opf {
            bank.b_min_pu = 0.;
            bank.b_step_pu = 0.6;
            bank.b_max_pu = 0.6;
        }
        let vm = [0.94, 0.96, 0.95, 0.96];
        let settings = [(0, 0.35, 0.6), (1, 0.36, 0.6)];
        let mut steps = settings;
        assert_eq!(round_with_voltage_margin(&net, &vm, &mut steps), 1);
        assert_eq!(steps, [(0, 0.35, 0.6), (1, 0.36, 0.)]);
        // Do not turn off a bank without voltage margin, an adjacent
        // excess, or a unique path to the grid.
        for (v, u) in [(0.93, 0.35), (0.96, 0.6)] {
            steps = [(0, u, 0.6), settings[1]];
            assert_eq!(
                round_with_voltage_margin(&net, &[0.94, v, 0.95, 0.96], &mut steps),
                0
            );
        }
        net.branches.push(Branch::new_line(23, 42, 0., 0.1, 0.));
        steps = settings;
        assert_eq!(round_with_voltage_margin(&net, &vm, &mut steps), 0);
    }

    #[test]
    fn radial_bank_headroom_uses_only_live_feeds_and_legal_steps() {
        let mut net = setup();
        for b in &mut net.buses {
            b.voltage_min_pu = 0.9;
            b.voltage_max_pu = 1.1;
        }
        net.controls.switched_shunts_opf[0].b_min_pu = 0.;
        net.controls.switched_shunts_opf[1].b_max_pu = 0.;
        let settings = [(0, 1., 1.), (1, -1., -1.)];
        let mut steps = settings;
        net.branches.push(net.branches[0].clone());
        let vm = [1.075, 0.925];
        assert_eq!(round_with_voltage_margin(&net, &vm, &mut steps), 0);
        net.branches[1].in_service = false;
        assert_eq!(round_with_voltage_margin(&net, &vm, &mut steps), 2);
        assert_eq!(steps, [(0, 1., 0.), (1, -1., 0.)]);
        net.controls.switched_shunts_opf[0].b_min_pu = 1.;
        net.controls.switched_shunts_opf[1].b_max_pu = -1.;
        steps = settings;
        assert_eq!(round_with_voltage_margin(&net, &vm, &mut steps), 0);
        net.controls.switched_shunts_opf[0].b_min_pu = 0.;
        net.controls.switched_shunts_opf[1].b_max_pu = 0.;
        let mut off = [(0, 0., 0.), (1, 0., 0.)];
        assert_eq!(round_with_voltage_margin(&net, &[0.92, 1.08], &mut off), 0);
        net.branches[0].x = 0.4;
        assert_eq!(round_with_voltage_margin(&net, &vm, &mut steps), 0);
    }

    #[test]
    fn rounding_respects_open_lines_and_breaks_ties_in_device_order() {
        let mut net = setup();
        let mut settings = [(0, 0.51, 1.), (1, 0.51, 1.)];
        net.branches[0].in_service = false;
        assert_eq!(balance_shunt_steps(&net, &[1., 1.], &mut settings), 0);
        net.branches[0].in_service = true;
        assert_eq!(balance_shunt_steps(&net, &[1., 1.], &mut settings), 1);
        assert_eq!(settings, [(0, 0.51, 0.), (1, 0.51, 1.)]);
    }

    #[test]
    fn rounding_handles_reactors_on_the_same_bus() {
        let mut net = setup();
        for bank in &mut net.controls.switched_shunts_opf {
            bank.bus = 11;
            bank.b_max_pu = 0.;
        }
        let mut settings = [(0, -0.8, -1.), (0, -0.51, -1.)];
        assert_eq!(balance_shunt_steps(&net, &[1., 1.], &mut settings), 1);
        assert_eq!(settings, [(0, -0.8, -1.), (0, -0.51, 0.)]);
    }

    #[test]
    fn rounding_keeps_opposing_banks_together() {
        let mut net = setup();
        let banks = &mut net.controls.switched_shunts_opf;
        banks[0].b_min_pu = 0.;
        banks[1].bus = 11;
        banks[1].b_max_pu = 0.;
        let mut settings = [(0, 0.51, 1.), (0, -0.49, 0.)];
        assert_eq!(balance_shunt_steps(&net, &[1., 1.], &mut settings), 0);
        assert_eq!(settings, [(0, 0.51, 1.), (0, -0.49, 0.)]);
    }

    #[test]
    fn rounding_skips_a_step_that_would_increase_reactive_error() {
        let mut net = setup();
        net.controls.switched_shunts_opf[1].b_step_pu = 0.25;
        let mut settings = [(0, 0.58, 1.), (1, 0.15, 0.25)];
        // The unweighted excess is 0.52. At these voltages a full step
        // at bus 11 would overshoot by more than the original Q error.
        assert_eq!(balance_shunt_steps(&net, &[1.1, 0.9], &mut settings), 1);
        assert_eq!(settings, [(0, 0.58, 1.), (1, 0.15, 0.)]);
    }

    #[test]
    fn rounding_preserves_continuous_and_misaligned_controls() {
        let mut net = setup();
        let mut settings = [(0, 0.51, 1.), (0, 0.51, 1.)];
        assert_eq!(balance_shunt_steps(&net, &[1., 1.], &mut settings), 0);
        net.controls.switched_shunts_opf[1].b_step_pu = 0.;
        settings[1] = (1, 0.51, 0.51);
        assert_eq!(balance_shunt_steps(&net, &[1., 1.], &mut settings), 0);
        assert_eq!(settings, [(0, 0.51, 1.), (1, 0.51, 0.51)]);
    }
}
