// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Outer bounds on AC injections for the linear commitment problem.

use std::collections::{BTreeMap, HashMap};
use surge_io::go_c3::{GoC3DeviceType, GoC3Problem, types::GoC3Network};

/// At a single-device leaf, generation equals the branch terminal's
/// active flow. For an unshunted series admittance y, that flow is
/// Re(y)|V|² minus a cross term of magnitude at most |y| |V| |U|.
/// The sending voltage is referred through the smallest allowed tap.
/// Maximizing over all angles admits every phase shift, either switch
/// state and arbitrary thermal overload. Susceptance adds no real power.
fn leaf_limits(net: &GoC3Network) -> HashMap<&str, f64> {
    let volts: HashMap<_, _> = net.bus.iter().map(|b| (b.uid.as_str(), b.vm_ub)).collect();
    let mut leaves = HashMap::new();
    for d in &net.simple_dispatchable_device {
        leaves
            .entry(d.bus.as_str())
            .and_modify(|x| *x = None)
            .or_insert((d.device_type == GoC3DeviceType::Producer).then_some(d.uid.as_str()));
    }
    for s in &net.shunt {
        if s.gs != 0. {
            leaves.remove(s.bus.as_str());
        }
    }
    for line in &net.dc_line {
        leaves.remove(line.fr_bus.as_str());
        leaves.remove(line.to_bus.as_str());
    }
    let mut degree = HashMap::new();
    let lines = net.ac_line.iter().map(|l| {
        (
            l.fr_bus.as_str(),
            l.to_bus.as_str(),
            l.r,
            l.x,
            1.,
            l.additional_shunt == 0 && l.g == 0.,
        )
    });
    let transformers = net.two_winding_transformer.iter().map(|l| {
        (
            l.fr_bus.as_str(),
            l.to_bus.as_str(),
            l.r,
            l.x,
            l.tm_lb.unwrap_or(l.initial_status.tm),
            l.additional_shunt == 0 && l.g == 0.,
        )
    });
    let branches = lines.chain(transformers);
    // Count every possible connection, even branches initially open in SW1.
    for (a, b, ..) in branches.clone() {
        *degree.entry(a).or_insert(0) += 1;
        *degree.entry(b).or_insert(0) += 1;
    }
    let mut limits = HashMap::new();
    for (a, b, r, x, tap, simple) in branches {
        let (Some(&va), Some(&vb)) = (volts.get(a), volts.get(b)) else {
            continue;
        };
        let z = r.hypot(x);
        if !simple || r < 0. || ![va, vb, tap, z].iter().all(|v| v.is_finite() && *v > 0.) {
            continue;
        }
        let u = va / tap;
        for (id, v) in [(a, u), (b, vb)] {
            if degree[id] == 1
                && let Some(&Some(uid)) = leaves.get(id)
            {
                let limit = r * (v / z).powi(2) + u * vb / z;
                if limit.is_finite() {
                    // Round outward to allow for AC feasibility tolerances.
                    limits.insert(uid, limit + 1e-6);
                }
            }
        }
    }
    limits
}

pub(super) fn injection_limits(problem: &GoC3Problem) -> BTreeMap<String, f64> {
    let caps = leaf_limits(&problem.network);
    let base = problem.network.general.base_norm_mva;
    problem
        .time_series_input
        .simple_dispatchable_device
        .iter()
        .filter_map(|ts| {
            let &limit = caps.get(ts.uid.as_str())?;
            ts.p_ub
                .iter()
                .any(|&p| p > limit)
                .then(|| (ts.uid.clone(), limit * base))
        })
        .collect()
}

/// Estimate the value of keeping flexible machines online if the constrained
/// leaves cannot deliver. Clear the remaining energy stack against the load
/// bids in each period. Only keep already-online machines whose matched
/// surplus covers their entire no-load bill and which can idle at zero P/Q.
/// This is a preventive commitment heuristic. The actual SCUC and AC solves
/// still dispatch the leaves and price overloads, reserves and energy.
pub(super) fn flexible_alternatives(
    problem: &GoC3Problem,
    constrained: &BTreeMap<String, f64>,
) -> std::collections::HashSet<String> {
    if constrained.is_empty() {
        return Default::default();
    }
    let input = &problem.time_series_input;
    let hours = &input.general.interval_duration;
    let total_hours = hours.iter().sum::<f64>();
    let devices: HashMap<_, _> = problem
        .network
        .simple_dispatchable_device
        .iter()
        .map(|g| (g.uid.as_str(), g))
        .collect();
    let series = &input.simple_dispatchable_device;
    let mut value = vec![0.; series.len()];
    let mut supply = Vec::new();
    let mut demand = Vec::new();
    for (t, &dt) in hours.iter().enumerate() {
        supply.clear();
        demand.clear();
        for (i, ts) in series.iter().enumerate() {
            let Some(dev) = devices.get(ts.uid.as_str()) else {
                continue;
            };
            if constrained.contains_key(&ts.uid) || ts.on_status_ub.get(t) == Some(&0.) {
                continue;
            }
            let mut left = ts.p_ub.get(t).copied().unwrap_or(0.);
            if left <= 0. {
                continue;
            }
            let producer = dev.device_type == GoC3DeviceType::Producer;
            // GO prices are per pu-hour. Spread the minimum cost of
            // staying online across the full available output for ranking.
            // Otherwise a near-zero marginal offer can displace cheaper
            // machines even when its no-load bill dominates their bids.
            let overhead = if producer {
                dev.on_cost.max(0.) / left
            } else {
                0.
            };
            let stack = if producer { &mut supply } else { &mut demand };
            let start = stack.len();
            for pair in ts.cost.get(t).into_iter().flatten() {
                if let &[price, qty] = pair.as_slice()
                    && qty > 0.
                {
                    stack.push((price + overhead, qty, i, price));
                }
            }
            // Clip each device independently, taking its most valuable blocks first.
            stack[start..].sort_by(|a, b| {
                if producer {
                    a.0.total_cmp(&b.0)
                } else {
                    b.0.total_cmp(&a.0)
                }
            });
            for (_, qty, _, _) in &mut stack[start..] {
                *qty = qty.min(left);
                left -= *qty;
            }
        }
        supply.sort_by(|a, b| a.0.total_cmp(&b.0));
        demand.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut bids = demand.iter_mut().filter(|bid| bid.1 > 0.).peekable();
        // A retained unit can displace the next available offer, not
        // necessarily the expensive demand block it happened to match.
        // Cap its credit by both alternatives. Subtract the actual variable
        // offer here, then charge full no-load cost once over the horizon.
        let mut replacement = f64::INFINITY;
        let mut matched = Vec::new();
        for &(rank, mut qty, i, price) in &supply {
            while qty > 0.
                && let Some(bid) = bids.peek_mut()
            {
                if bid.0 <= rank {
                    break;
                }
                let cleared = qty.min(bid.1);
                matched.push((i, cleared, bid.0, price));
                qty -= cleared;
                bid.1 -= cleared;
                if bid.1 <= 0. {
                    bids.next();
                }
            }
            if qty > 0. {
                replacement = rank;
                break;
            }
        }
        for (i, qty, bid, price) in matched {
            value[i] += dt * qty * (bid.min(replacement) - price);
        }
    }
    series
        .iter()
        .zip(value)
        .filter_map(|(ts, surplus)| {
            let dev = devices.get(ts.uid.as_str())?;
            let idle = |t: usize| {
                ts.on_status_ub.get(t) == Some(&1.)
                    && ts.p_lb.get(t) == Some(&0.)
                    && ts.q_lb.get(t).is_some_and(|q| *q <= 0.)
                    && ts.q_ub.get(t).is_some_and(|q| *q >= 0.)
            };
            (dev.device_type == GoC3DeviceType::Producer
                && dev.initial_status.on_status == 1
                && dev.q_linear_cap == 0.
                && dev.energy_req_lb.is_empty()
                && dev.energy_req_ub.is_empty()
                && surplus > dev.on_cost.max(0.) * total_hours
                && (0..input.general.time_periods).all(idle))
            .then(|| ts.uid.clone())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn radial() -> GoC3Problem {
        serde_json::from_value(json!({
            "network": {
                "general":{"base_norm_mva":50.},
                "bus":[{"uid":"a","vm_ub":1.0},{"uid":"b","vm_ub":1.1}],
                "two_winding_transformer":[{"uid":"t","fr_bus":"a","to_bus":"b",
                    "r":0.3,"x":0.4,"tm_lb":0.8,"mva_ub_nom":0.1}],
                "simple_dispatchable_device":[{"uid":"g","bus":"b","device_type":"producer"}]
            },
            "time_series_input":{"general":{"time_periods":2,"interval_duration":[0.25,1.0]},
                "simple_dispatchable_device":[{"uid":"g","p_ub":[1.0,30.0]}]},
            "reliability":{"contingency":[]}
        }))
        .unwrap()
    }

    #[test]
    fn alternatives_value_only_available_flexible_supply_and_clip_demand() {
        let mut p = radial();
        let constrained = injection_limits(&p);
        for (uid, kind, cost, on) in [
            ("a", "producer", 1., 1),
            ("b", "producer", 2., 1),
            ("off", "producer", 3., 0),
            ("d", "consumer", 10., 1),
        ] {
            p.network.simple_dispatchable_device.push(serde_json::from_value(json!({
                "uid":uid,"device_type":kind,"bus":"a","initial_status":{"on_status":on},"on_cost":0.1
            })).unwrap());
            p.time_series_input.simple_dispatchable_device.push(
                serde_json::from_value(json!({
                    "uid":uid,"p_lb":[0.,0.],"p_ub":[1.,1.],"q_lb":[-1.,-1.],"q_ub":[1.,1.],
                    "on_status_ub":[1.,1.],"cost":[[[cost,1.]],[[cost,1.],[cost,1.]]]
                }))
                .unwrap(),
            );
        }
        assert_eq!(flexible_alternatives(&p, &constrained), ["a".into()].into());
        assert!(flexible_alternatives(&p, &BTreeMap::new()).is_empty());
        // The first offer would earn positive surplus at the consumer's
        // bid. Its no-load charge makes b the cheaper replacement.
        p.network.simple_dispatchable_device[1].on_cost = 3.;
        assert_eq!(flexible_alternatives(&p, &constrained), ["b".into()].into());
        p.network.simple_dispatchable_device[1].on_cost = 0.;
        p.time_series_input.simple_dispatchable_device[1].p_lb[1] = 0.1;
        assert!(flexible_alternatives(&p, &constrained).is_empty());
        p.time_series_input.simple_dispatchable_device[1].p_lb[1] = 0.;
        p.time_series_input.simple_dispatchable_device[1].on_status_ub[1] = 0.;
        assert!(!flexible_alternatives(&p, &constrained).contains("a"));
    }

    #[test]
    fn radial_limit_uses_terminal_voltage_and_minimum_tap_in_mw() {
        let mut p = radial();
        for (bus, voltage) in [("b", 1.1_f64), ("a", 1.25)] {
            p.network.simple_dispatchable_device[0].bus = bus.into();
            let bound = injection_limits(&p)["g"];
            let exact = 50. * (1.2 * voltage.powi(2) + 1.1 * 1.25 / 0.5);
            assert!((exact..exact + 1e-4).contains(&bound));
        }
        p.time_series_input.simple_dispatchable_device[0].p_ub[1] = 2.;
        assert!(injection_limits(&p).is_empty());
    }

    #[test]
    fn skip_shared_and_switchable_paths_and_unmodelled_conductance() {
        let mut p = radial();
        let extra = serde_json::from_value(json!({"uid":"extra","fr_bus":"a","to_bus":"b",
            "initial_status":{"on_status":0},"x":0.2}))
        .unwrap();
        p.network.ac_line.push(extra);
        assert!(injection_limits(&p).is_empty());
        p.network.ac_line.clear();
        let mut load = p.network.simple_dispatchable_device[0].clone();
        load.device_type = GoC3DeviceType::Consumer;
        p.network.simple_dispatchable_device.push(load);
        assert!(injection_limits(&p).is_empty());
        p.network.simple_dispatchable_device.pop();
        p.network.two_winding_transformer[0].additional_shunt = 1;
        assert!(injection_limits(&p).is_empty());
        p.network.two_winding_transformer[0].additional_shunt = 0;
        p.network.two_winding_transformer[0].tm_lb = Some(0.);
        assert!(injection_limits(&p).is_empty());
    }
}
