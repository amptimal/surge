// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Optional DC commitment support for line charging that only AC dispatch sees.
//! Nominal charging is a screening estimate, not an AC feasibility certificate.

use std::collections::{HashMap, HashSet};

use surge_io::go_c3::{GoC3Context, GoC3DeviceType, GoC3Problem};
use surge_network::Network;
use surge_topology::islands::detect_islands;

struct Absorber<'a> {
    id: &'a str,
    local: bool,
    absorption: f64,
    minimum: f64,
    cost_per_var: f64,
}

impl Absorber<'_> {
    fn efficiency(&self) -> f64 {
        // Zero-minimum machines do not displace other active generation.
        self.absorption / self.minimum.max(f64::EPSILON)
    }
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_unstable_by(f64::total_cmp);
    let middle = values.len() / 2;
    values[middle].midpoint(values[(values.len() - 1) / 2])
}

#[derive(Default)]
struct Area<'a> {
    charging: f64,
    demand: Vec<f64>,
    candidates: Vec<Absorber<'a>>,
}

impl Area<'_> {
    fn select(mut self, ids: &mut HashSet<String>) {
        if self.charging <= 0. || self.candidates.is_empty() {
            return;
        }
        let efficiency = median(self.candidates.iter().map(Absorber::efficiency).collect());
        let cost = median(self.candidates.iter().map(|g| g.cost_per_var).collect());
        // Prefer nearby absorption. Elsewhere only consider units that
        // absorb more per must-run MW than the typical unit in this island.
        self.candidates.retain(|g| {
            g.efficiency() > efficiency
                || (g.local && (g.efficiency() >= efficiency || g.cost_per_var <= cost))
        });
        self.candidates.sort_unstable_by(|a, b| {
            b.local
                .cmp(&a.local)
                .then_with(|| b.efficiency().total_cmp(&a.efficiency()))
                .then_with(|| a.cost_per_var.total_cmp(&b.cost_per_var))
                .then_with(|| a.id.cmp(b.id))
        });
        let mut headroom = self.demand.into_iter().reduce(f64::min).unwrap_or(0.);
        for g in self.candidates {
            if self.charging <= 0. {
                break;
            }
            if g.minimum <= headroom {
                ids.insert(g.id.to_owned());
                self.charging -= g.absorption;
                headroom -= g.minimum;
            }
        }
    }
}

pub(super) fn select(
    problem: &GoC3Problem,
    context: &GoC3Context,
    network: &Network,
    periods: usize,
) -> HashSet<String> {
    let map = network.bus_index_map();
    let components = detect_islands(network, &map).components;
    let mut owner = vec![0; network.buses.len()];
    for (i, buses) in components.iter().enumerate() {
        for &j in buses {
            owner[j] = i;
        }
    }
    let island = |bus: &str| {
        let number = context.bus_uid_to_number.get(bus)?;
        Some(owner[*map.get(number)?])
    };
    let mut areas = HashMap::<usize, Area>::new();
    let mut pairs = HashMap::new();
    for line in &problem.network.ac_line {
        if line.initial_status.on_status == 0 || line.mva_ub_nom <= 0. || line.b <= line.mva_ub_nom
        {
            continue;
        }
        if let Some(i) = island(&line.fr_bus) {
            areas.entry(i).or_default().charging += line.b;
            let mut ends = [&line.fr_bus, &line.to_bus];
            ends.sort_unstable();
            *pairs.entry(ends).or_insert(0usize) += 1;
        }
    }
    let mut local: HashSet<_> = pairs
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .flat_map(|(ends, _)| ends)
        .filter_map(|uid| context.bus_uid_to_number.get(uid).copied())
        .collect();
    areas.retain(|i, _| {
        components[*i]
            .iter()
            .any(|&j| local.contains(&network.buses[j].number))
    });
    if areas.is_empty() {
        return HashSet::new();
    }
    // Include the neighboring substations and their directly connected units.
    for _ in 0..2 {
        let prev = local.clone();
        for b in network.branches.iter().filter(|b| b.in_service) {
            if prev.contains(&b.from_bus) || prev.contains(&b.to_bus) {
                local.extend([b.from_bus, b.to_bus]);
            }
        }
    }
    for sh in &problem.network.shunt {
        if let Some(area) = island(&sh.bus).and_then(|i| areas.get_mut(&i)) {
            area.charging += sh.bs * f64::from(sh.initial_status.step);
        }
    }
    let devices: HashMap<_, _> = problem
        .network
        .simple_dispatchable_device
        .iter()
        .map(|d| (&d.uid, d))
        .collect();
    for ts in &problem.time_series_input.simple_dispatchable_device {
        let Some(d) = devices.get(&ts.uid) else {
            continue;
        };
        let Some(area) = island(&d.bus).and_then(|i| areas.get_mut(&i)) else {
            continue;
        };
        if ts.p_ub.len() != periods || ts.on_status_ub.len() != periods {
            continue;
        }
        area.demand.resize(periods, 0.);
        if d.device_type == GoC3DeviceType::Consumer {
            for (i, mw) in area.demand.iter_mut().enumerate() {
                *mw += ts.p_ub[i] * ts.on_status_ub[i];
            }
            continue;
        }
        if ts.p_lb.len() != periods || ts.q_lb.len() != periods {
            continue;
        }
        // Do not double-count the capacity of already mandatory generation.
        let mandatory = |i: usize| ts.on_status_lb.get(i).copied().unwrap_or_default() == 1.;
        for (i, mw) in area.demand.iter_mut().enumerate() {
            if mandatory(i) {
                *mw -= ts.p_lb[i];
            }
        }
        let absorption = -ts.q_lb.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        if absorption <= 0. || d.q_linear_cap != 0. || d.q_bound_cap != 0. {
            continue;
        }
        if (0..periods).all(mandatory) {
            area.charging -= absorption;
            continue;
        }
        if ts.on_status_ub.iter().any(|&v| v != 1.)
            || ts.p_ub.iter().all(|&v| v <= 0.)
            || (d.initial_status.on_status == 0 && d.initial_status.accu_down_time < d.down_time_lb)
        {
            continue;
        }
        let minimum = (0..periods)
            .filter(|&i| !mandatory(i))
            .map(|i| ts.p_lb[i])
            .fold(0., f64::max);
        area.candidates.push(Absorber {
            id: &d.uid,
            local: local.contains(&context.bus_uid_to_number[&d.bus]),
            absorption,
            minimum,
            cost_per_var: d.on_cost / absorption,
        });
    }
    let mut ids = HashSet::new();
    for area in areas.into_values() {
        area.select(&mut ids);
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use surge_network::network::{Branch, Bus, BusType};

    #[test]
    fn floor_is_local_to_the_live_island_and_cannot_exceed_load() {
        let mut network = Network::new("split");
        let mut context = GoC3Context::default();
        for (name, number) in [("west", 17), ("east", 8), ("separate", 101)] {
            context.bus_uid_to_number.insert(name.to_owned(), number);
            network.buses.push(Bus::new(number, BusType::PQ, 138.));
        }
        network
            .branches
            .push(Branch::new_line(17, 8, 0.01, 0.1, 2.));
        let mut tie = Branch::new_line(8, 101, 0.01, 0.1, 0.);
        tie.in_service = false;
        network.branches.push(tie);
        let mut problem: GoC3Problem = serde_json::from_value(json!({
            "network":{
                "general":{"base_norm_mva":100.},
                "ac_line":[
                    {"uid":"x","fr_bus":"west","to_bus":"east","b":2.,"mva_ub_nom":1.,"initial_status":{"on_status":1}},
                    {"uid":"y","fr_bus":"east","to_bus":"west","b":2.,"mva_ub_nom":1.,"initial_status":{"on_status":1}}
                ],
                "simple_dispatchable_device":[
                    {"uid":"load","device_type":"consumer","bus":"west"},
                    {"uid":"first","device_type":"producer","bus":"east","on_cost":1.},
                    {"uid":"second","device_type":"producer","bus":"east","on_cost":2.},
                    {"uid":"outage","device_type":"producer","bus":"west"},
                    {"uid":"outside","device_type":"producer","bus":"separate"}
                ]
            },
            "time_series_input":{
                "general":{"time_periods":2,"interval_duration":[1.,1.]},
                "simple_dispatchable_device":[
                    {"uid":"load","p_ub":[2.,1.],"on_status_ub":[1.,1.]},
                    {"uid":"first","p_lb":[1.,1.],"p_ub":[2.,2.],"q_lb":[-1.,-1.],"on_status_ub":[1.,1.]},
                    {"uid":"second","p_lb":[1.,1.],"p_ub":[2.,2.],"q_lb":[-1.,-1.],"on_status_ub":[1.,1.]},
                    {"uid":"outage","p_lb":[0.,0.],"p_ub":[2.,2.],"q_lb":[-4.,-4.],"on_status_ub":[1.,0.]},
                    {"uid":"outside","p_lb":[0.,0.],"p_ub":[2.,2.],"q_lb":[-4.,-4.],"on_status_ub":[1.,1.]}
                ]
            },
            "reliability":{"contingency":[]}
        })).unwrap();
        assert_eq!(
            select(&problem, &context, &network, 2),
            HashSet::from(["first".to_owned()])
        );
        problem.network.ac_line[1].initial_status.on_status = 0;
        assert!(select(&problem, &context, &network, 2).is_empty());
        problem.network.ac_line[1].initial_status.on_status = 1;
        problem.network.shunt.push(
            serde_json::from_value(json!({
                "uid":"reactor","bus":"west","bs":-4.,"initial_status":{"step":1}
            }))
            .unwrap(),
        );
        assert!(select(&problem, &context, &network, 2).is_empty());
    }

    #[test]
    fn expensive_low_absorption_units_are_left_to_merit_order() {
        let mut area = Area {
            demand: vec![20.],
            charging: 8.,
            ..Default::default()
        };
        for (id, local, minimum, cost_per_var) in [
            ("distant", false, 0., 1.),
            ("near", true, 1., 2.),
            ("typical", false, 1., 2.),
            ("expensive", true, 4., 9.),
        ] {
            area.candidates.push(Absorber {
                id,
                local,
                minimum,
                cost_per_var,
                absorption: 1.,
            });
        }
        let mut ids = HashSet::new();
        area.select(&mut ids);
        assert_eq!(
            ids,
            HashSet::from(["near".to_owned(), "distant".to_owned()])
        );
    }
}
