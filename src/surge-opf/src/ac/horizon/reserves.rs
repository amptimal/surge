// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Active reserves cleared with dispatch. All powers are pu, prices
//! dollars per pu-hour. One offer represents a physical device even when
//! its energy bid is split across several independent demand blocks.
use super::{AcOpfError, AcOpfProblem, Horizon, Link, error};
use crate::nlp::NlpProblem;
use serde::{Deserialize, Serialize};
use surge_solution::{
    ObjectiveBucket, ObjectiveSubjectKind, ObjectiveTerm, ObjectiveTermKind, OpfSolution,
};

pub const PRODUCTS: [&str; 8] = [
    "reg_up",
    "reg_down",
    "syn",
    "nsyn",
    "ramp_up_on",
    "ramp_down_on",
    "ramp_up_off",
    "ramp_down_off",
];
const REQUIREMENTS: [&str; 6] = ["reg_up", "reg_down", "syn", "nsyn", "ramp_up", "ramp_down"];
const INF: f64 = 1e19;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Market {
    pub devices: Vec<Device>,
    pub zones: Vec<Zone>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Resource {
    Generator(usize),
    Demand { blocks: Vec<usize>, fixed: Vec<f64> },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Device {
    pub id: String,
    pub resource: Resource,
    pub zones: Vec<usize>,
    /// Cumulative capability limits, in PRODUCTS order.
    pub limits: [f64; 8],
    pub prices: Vec<[f64; 8]>,
    pub lower: Vec<f64>,
    pub upper: Vec<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Zone {
    pub id: String,
    pub regulation: [f64; 2],
    pub contingency: [f64; 2],
    pub ramp: Vec<[f64; 2]>,
    /// Regulation up/down, synchronized, non-synchronized, ramp up/down.
    pub penalties: [f64; 6],
}

#[derive(Default)]
struct Area {
    load: Vec<usize>,
    fixed: f64,
    generation: Vec<usize>,
    awards: [Vec<usize>; 8],
    free: [Vec<([Option<usize>; 8], f64)>; 2],
}

impl Market {
    /// A MW added to the largest unit can require more than one MW
    /// of new synchronized supply. An energy-only seed can concentrate
    /// output on exactly those units and leave no economical repair.
    pub(super) fn peak_sensitive(&self) -> bool {
        self.zones
            .iter()
            .any(|z| z.contingency[0] > 1. && z.penalties[2] > 0.)
    }

    // At zero prices and nonnegative shortage penalties, a feasible
    // extension of the energy optimum has minimum possible reserve cost.
    pub(super) fn can_defer(&self) -> bool {
        self.devices
            .iter()
            .all(|d| d.zones.len() <= 1 && d.prices.iter().flatten().all(|&v| v == 0.))
            && self
                .zones
                .iter()
                .all(|z| z.penalties.iter().all(|&v| v >= 0.))
    }
}

pub struct Award {
    pub device: usize,
    pub product: usize,
    pub mw: f64,
}

pub(super) struct Column {
    pub index: usize,
    pub upper: f64,
    pub cost: f64,
    period: usize,
    kind: Kind,
}
enum Kind {
    Auxiliary,
    Award(usize, usize),
    Shortfall(usize, usize),
}

pub(super) enum Clearing {
    SpinSeed,
    Full { refine: bool },
}

impl Horizon<'_> {
    fn reserve_var(&mut self, period: usize, kind: Kind, upper: f64, cost: f64) -> usize {
        let index = self.n;
        self.n += 1;
        self.reserves.push(Column {
            index,
            upper,
            cost,
            period,
            kind,
        });
        index
    }
    // Keep the infeasible trial as the initial point but do not reward
    // reproducing its shortages. Normalize the marginal penalties so the
    // strongest adds one unit of slope to the projection. Reserve costs
    // in the actual dispatch and the final acceptance test are unchanged.
    pub(super) fn price_shortfalls_during_repair(&mut self) {
        let deficits = self
            .reserves
            .iter()
            .filter(|v| matches!(v.kind, Kind::Shortfall(..)) && v.cost > 0.);
        let largest = deficits.clone().map(|v| v.cost).fold(0., f64::max);
        if largest.is_finite() && largest > 0. {
            for v in deficits {
                self.anchor[v.index] = -v.cost / largest;
            }
        }
    }

    fn ceiling(&mut self, terms: Vec<(usize, f64)>, upper: f64) {
        if !terms.is_empty() {
            self.link(Link {
                terms,
                lower: -INF,
                upper,
            });
        }
    }

    pub(super) fn add_reserves(
        &mut self,
        market: &Market,
        models: &[AcOpfProblem<'_>],
        online: &[Vec<bool>],
        clearing: Clearing,
        mut trial: Option<&mut Vec<f64>>,
    ) -> Result<(), AcOpfError> {
        let spin_only = matches!(clearing, Clearing::SpinSeed);
        let refine = spin_only || matches!(clearing, Clearing::Full { refine: true });
        let (lo, hi) = self.var_bounds();
        for (t, m) in models.iter().enumerate() {
            let dt = m.dt_hours;
            let offset = self.blocks[t].x.start;
            let mut areas: Vec<_> = market.zones.iter().map(|_| Area::default()).collect();
            let mut demand = vec![None; m.network.market_data.dispatchable_loads.len()];
            for (k, &i) in m.dispatchable_load_indices.iter().enumerate() {
                demand[i] = Some(offset + m.mapping.dl_var(k));
            }
            for (i, d) in market.devices.iter().enumerate() {
                let (&lower, &upper, price) =
                    match (d.lower.get(t), d.upper.get(t), d.prices.get(t)) {
                        (Some(l), Some(u), Some(p)) => (l, u, p),
                        _ => return Err(error("incomplete reserve offer")),
                    };
                let (producer, on, p, fixed) = match &d.resource {
                    Resource::Generator(gi) => {
                        let on = *online
                            .get(t)
                            .and_then(|row| row.get(*gi))
                            .ok_or_else(|| error("invalid reserve generator"))?;
                        let p = m
                            .mapping
                            .gen_indices
                            .iter()
                            .position(|g| g == gi)
                            .map(|j| offset + m.mapping.pg_var(j));
                        if on && p.is_none() && upper > 1e-10 {
                            return Err(error(format!(
                                "missing committed reserve generator {}",
                                d.id
                            )));
                        }
                        (true, on, p.into_iter().collect::<Vec<_>>(), 0.)
                    }
                    Resource::Demand { blocks, fixed } => {
                        let p = blocks
                            .iter()
                            .map(|&k| {
                                demand
                                    .get(k)
                                    .copied()
                                    .flatten()
                                    .ok_or_else(|| error("missing reserve demand block"))
                            })
                            .collect::<Result<Vec<_>, _>>()?;
                        (
                            false,
                            true,
                            p,
                            *fixed
                                .get(t)
                                .ok_or_else(|| error("missing reserve demand floor"))?,
                        )
                    }
                };
                for &z in &d.zones {
                    let a = areas
                        .get_mut(z)
                        .ok_or_else(|| error("invalid reserve zone"))?;
                    if producer {
                        a.generation.extend(&p);
                    } else {
                        a.load.extend(&p);
                        a.fixed += fixed;
                    }
                }
                if d.zones.is_empty() || (!producer && p.is_empty()) {
                    continue;
                }
                let min_p = fixed + p.iter().map(|&j| lo[j]).sum::<f64>();
                let max_p = fixed + p.iter().map(|&j| hi[j]).sum::<f64>();
                let floor = if on { lower } else { 0. };
                let (up, down) = if producer {
                    (upper - min_p, max_p - floor)
                } else {
                    (max_p - floor, upper - min_p)
                };
                // Reg-up counts toward synchronized capability. Both count
                // toward online ramp-up. Offline ramp shares with non-spin.
                let [ru, rd, s, n, u, v, off, _] = d.limits;
                let caps = if on {
                    [
                        ru.min(s).min(u).min(up),
                        rd.min(v).min(down),
                        s.min(u).min(up),
                        0.,
                        u.min(up),
                        v.min(down),
                        0.,
                        0.,
                    ]
                } else {
                    [0., 0., 0., n.min(off).min(up), 0., 0., off.min(up), 0.]
                };
                let mut vars = [None; 8];
                for (k, &cap) in caps.iter().enumerate() {
                    // In the first pass represent the combined regulation-up
                    // and synchronized capability with one column. Both
                    // consume the same headroom, spin and ramp limits.
                    if cap <= 1e-10 || (spin_only && k != 2) {
                        continue;
                    }
                    let cost = if spin_only { 0. } else { dt * price[k] };
                    let col = self.reserve_var(t, Kind::Award(i, k), cap, cost);
                    vars[k] = Some(col);
                    for &z in &d.zones {
                        areas[z].awards[k].push(col);
                    }
                }
                if refine && trial.is_some() && !on {
                    let spare = off.min(up);
                    if spare > 1e-10 {
                        areas[d.zones[0]].free[0].push((vars, spare));
                    }
                }
                if let Some(x) = trial.as_deref()
                    && on
                {
                    let power = fixed + p.iter().map(|&j| x[j]).sum::<f64>();
                    let spare = if producer {
                        [upper - power, power - floor]
                    } else {
                        [power - floor, upper - power]
                    };
                    // The aggregate headroom is shared, but a low
                    // regulation limit does not cap spin or ramp awards.
                    for (side, cap) in [u, v].into_iter().enumerate() {
                        let available = cap.min(spare[side]);
                        if available > 1e-10 {
                            areas[d.zones[0]].free[side].push((vars, available));
                        }
                    }
                }
                let terms = |keys: &[usize]| {
                    keys.iter()
                        .filter_map(|&k| vars[k].map(|j| (j, 1.)))
                        .collect::<Vec<_>>()
                };
                for (keys, limit) in [
                    (&[0, 2][..], s),
                    (&[0, 2, 4], u),
                    (&[1, 5], v),
                    (&[3, 6], off),
                ] {
                    let row = terms(keys);
                    if row.len() > 1
                        && keys.iter().map(|&k| caps[k].max(0.)).sum::<f64>() > limit + 1e-12
                    {
                        self.ceiling(row, limit);
                    }
                }
                for (keys, increase) in [(&[0, 2, 4, 3, 6][..], producer), (&[1, 5], !producer)] {
                    let mut row = terms(keys);
                    if row.is_empty() {
                        continue;
                    }
                    let sign = if increase { 1. } else { -1. };
                    row.extend(p.iter().map(|&j| (j, sign)));
                    self.ceiling(
                        row,
                        if increase {
                            upper - fixed
                        } else {
                            fixed - floor
                        },
                    );
                }
            }
            for (z, (zone, mut a)) in market.zones.iter().zip(areas).enumerate() {
                let ramp = zone
                    .ramp
                    .get(t)
                    .ok_or_else(|| error("missing zonal ramp requirement"))?;
                // A single peak variable represents the largest realized
                // producer output, including fixed transition trajectories.
                let peak = if !a.generation.is_empty() && zone.contingency.iter().any(|v| *v > 0.) {
                    let peak = self.reserve_var(t, Kind::Auxiliary, INF, 0.);
                    for &j in &a.generation {
                        if hi[j] > 0. {
                            self.ceiling(vec![(j, 1.), (peak, -1.)], 0.);
                        }
                    }
                    Some(peak)
                } else {
                    None
                };
                let [ru, rd] = zone.regulation;
                let [s, n] = zone.contingency;
                if let Some(x) = trial.as_deref_mut() {
                    x.resize(self.n, 0.);
                    let demand = a.fixed + a.load.iter().map(|&j| x[j]).sum::<f64>();
                    let largest = a.generation.iter().map(|&j| x[j]).fold(0., f64::max);
                    if let Some(j) = peak {
                        x[j] = largest;
                    }
                    // Extra synchronized reserve also counts toward non-spin.
                    // Each award consumes headroom before the next product.
                    let mut offline = n * largest;
                    let mut covered = 0.;
                    if refine {
                        for (vars, spare) in &mut a.free[0] {
                            if let Some(j) = vars[3] {
                                let assigned = offline
                                    .min(*spare)
                                    .min(self.reserves[j - self.reserves[0].index].upper);
                                x[j] = assigned;
                                *spare -= assigned;
                                covered += assigned;
                                offline -= assigned;
                            }
                        }
                    }
                    let spin = if spin_only {
                        ru * demand + s * largest
                    } else {
                        (s + n) * largest - covered
                    };
                    for (k, mut remaining) in [
                        (0, ru * demand),
                        (2, spin),
                        (6, ramp[0]),
                        (4, ramp[0]),
                        (1, rd * demand),
                        (5, ramp[1]),
                    ] {
                        if k == 4 {
                            remaining -= a.awards[6].iter().map(|&j| x[j]).sum::<f64>();
                        }
                        for (vars, available) in &mut a.free[usize::from(k == 1 || k == 5)] {
                            if remaining <= 0. {
                                break;
                            }
                            if let Some(j) = vars[k] {
                                let cap = self.reserves[j - self.reserves[0].index].upper;
                                // Reg-up consumes part of the spin ceiling.
                                let prior = if k == 2 {
                                    vars[0].map(|i| x[i]).unwrap_or(0.)
                                } else {
                                    0.
                                };
                                let assigned = remaining.min(*available).min((cap - prior).max(0.));
                                x[j] = assigned;
                                remaining -= assigned;
                                *available -= assigned;
                            }
                        }
                    }
                }
                // Cumulative requirements use the *signed* surplus of
                // earlier products before taking the positive part.
                for (k, (fraction, largest, absolute, products)) in [
                    (ru, 0., 0., &[0usize][..]),
                    (rd, 0., 0., &[1]),
                    (ru, s, 0., &[0, 2]),
                    (ru, s + n, 0., &[0, 2, 3]),
                    (0., 0., ramp[0], &[4, 6]),
                    (0., 0., ramp[1], &[5, 7]),
                ]
                .into_iter()
                .enumerate()
                {
                    if (spin_only && k != 2)
                        || zone.penalties[k] <= 0.
                        || (fraction == 0. && largest == 0. && absolute == 0.)
                    {
                        continue;
                    }
                    let mut row = Vec::new();
                    if fraction != 0. {
                        row.extend(a.load.iter().map(|&j| (j, fraction)));
                    }
                    if let Some(j) = peak
                        && largest != 0.
                    {
                        row.push((j, largest));
                    }
                    for &product in products {
                        row.extend(a.awards[product].iter().map(|&j| (j, -1.)));
                    }
                    let slack =
                        self.reserve_var(t, Kind::Shortfall(z, k), INF, dt * zone.penalties[k]);
                    // Charge the exact shortfall of this cumulative
                    // requirement in the incumbent and the full solve.
                    if refine && let Some(x) = trial.as_deref_mut() {
                        x.resize(self.n, 0.);
                        x[slack] = (row.iter().map(|&(j, c)| x[j] * c).sum::<f64>()
                            + absolute
                            + fraction * a.fixed)
                            .max(0.);
                    }
                    row.push((slack, -1.));
                    self.ceiling(row, -absolute - fraction * a.fixed);
                }
            }
        }
        Ok(())
    }

    pub(super) fn clear_reserves(
        &self,
        t: usize,
        x: &[f64],
        market: &Market,
        base: f64,
        sol: &mut OpfSolution,
    ) -> Vec<Award> {
        let mut awards = vec![];
        for col in self.reserves.iter().filter(|c| c.period == t) {
            let pu = x[col.index].clamp(0., col.upper);
            let (subject_id, component_id, bucket, kind, subject_kind) = match col.kind {
                Kind::Auxiliary => continue,
                Kind::Award(i, k) => {
                    awards.push(Award {
                        device: i,
                        product: k,
                        mw: base * pu,
                    });
                    (
                        market.devices[i].id.clone(),
                        format!("reserve:{}", PRODUCTS[k]),
                        ObjectiveBucket::Reserve,
                        ObjectiveTermKind::ReserveProcurement,
                        ObjectiveSubjectKind::Resource,
                    )
                }
                Kind::Shortfall(z, k) => (
                    market.zones[z].id.clone(),
                    format!("reserve_shortfall:{}", REQUIREMENTS[k]),
                    ObjectiveBucket::Penalty,
                    ObjectiveTermKind::ReserveShortfall,
                    ObjectiveSubjectKind::ReserveRequirement,
                ),
            };
            let dollars = pu * col.cost;
            if dollars != 0. {
                sol.total_cost += dollars;
                sol.objective_terms.push(ObjectiveTerm {
                    subject_id,
                    component_id,
                    bucket,
                    kind,
                    subject_kind,
                    dollars,
                    ..Default::default()
                });
            }
        }
        awards
    }
}

#[test]
fn checked_reserve_extension_requires_valid_awards_and_paid_deficits() {
    let mut h = Horizon::default();
    let award = h.reserve_var(0, Kind::Award(0, 0), 1., 0.);
    let slack = h.reserve_var(0, Kind::Shortfall(0, 0), INF, 50.);
    h.ceiling(vec![(award, -1.), (slack, -1.)], -2.);
    assert!(h.valid_extension(&[1., 1.], 0));
    assert_eq!(h.eval_objective(&[1., 1.]), 50.);
    assert!(!h.valid_extension(&[1., 0.], 0));
    assert!(!h.valid_extension(&[2., 0.], 0));
    assert!(!h.valid_extension(&[f64::NAN, 1.], 0));
}

#[cfg(test)]
mod refinement_tests {
    use super::*;
    use crate::nlp::NlpSolution;

    fn priced_shortfall() -> Horizon<'static> {
        let mut h = Horizon::default();
        h.reserve_var(0, Kind::Shortfall(0, 0), INF, 10.);
        h.start = Some(vec![5.]);
        h.anchor_intervals(100.);
        h
    }

    fn solved(value: f64) -> NlpSolution {
        NlpSolution {
            x: vec![value],
            lambda: vec![],
            z_lower: vec![0.],
            z_upper: vec![0.],
            objective: 0.,
            iterations: None,
            converged: true,
            trace: None,
        }
    }

    #[test]
    fn economic_restart_ignores_anchor_only_when_there_is_a_fallback() {
        let mut h = priced_shortfall();
        assert!(h.eval_objective(&[1.]) > h.eval_objective(&[4.]));
        h.capture = true;
        h.save_restart_candidates(&[4.], &[1.]);
        assert_eq!(h.restart.take(), Some(vec![4.]));
        h.capture = false;
        assert_eq!(h.restart_cost(&[1.]), None);
        h.refining = true;
        assert!(h.restart_cost(&[1.]) < h.restart_cost(&[4.]));
        h.save_restart_candidates(&[4.], &[1.]);
        assert_eq!(h.restart.take(), Some(vec![1.]));
        for invalid in [vec![], vec![f64::NAN], vec![f64::NEG_INFINITY], vec![6.]] {
            h.save_restart_candidates(&[4.], &invalid);
            assert_eq!(h.restart.take(), Some(vec![4.]));
        }
    }

    #[test]
    fn final_repair_competes_against_the_improved_reserve_dispatch() {
        for (outcome, expected) in [(Some(2.), 2.), (Some(4.), 3.), (None, 3.)] {
            let mut h = priced_shortfall();
            let mut sol = solved(5.);
            let mut phases = Vec::new();
            let economic = h.refine_dispatch(
                &mut sol,
                true,
                false,
                &[],
                &Default::default(),
                |h, phase, _| {
                    phases.push(phase.to_owned());
                    match phase {
                        "reserves" => Ok(solved(3.)),
                        "economic" => {
                            assert_eq!(h.initial_point(), [3.]);
                            h.save_restart_point(&[1.]);
                            Err(AcOpfError::NotConverged)
                        }
                        "repair" => {
                            assert!(h.feasibility_only());
                            assert_eq!(h.initial_point(), [1.]);
                            assert_eq!(h.anchor, [-1.]);
                            outcome.map(solved).ok_or(AcOpfError::NotConverged)
                        }
                        _ => unreachable!(),
                    }
                },
            );
            assert_eq!(phases, ["reserves", "economic", "repair"]);
            assert!(!economic && !h.repair && h.restart.take().is_none());
            assert_eq!(sol.x, [expected]);
            assert_eq!(h.eval_objective(&sol.x), expected * 10.);
        }
    }

    #[test]
    fn continuation_skips_restart_only_after_acceptance() {
        for (first, expected) in [(Some(3.), 3.), (Some(6.), 2.), (None, 2.)] {
            let mut h = priced_shortfall();
            let mut sol = solved(5.);
            let mut calls = 0;
            let economic = h.refine_dispatch(
                &mut sol,
                true,
                false,
                &[],
                &Default::default(),
                |h, phase, _| {
                    calls += 1;
                    if phase == "reserves" {
                        assert!(h.set_stabilization_fraction(0.));
                        first.map(solved).ok_or(AcOpfError::NotConverged)
                    } else {
                        assert_eq!(phase, "economic");
                        assert!(!h.set_stabilization_fraction(1.));
                        Ok(solved(2.))
                    }
                },
            );
            assert!(economic);
            assert_eq!(sol.x, [expected]);
            assert_eq!(calls, if first == Some(3.) { 1 } else { 2 });
            assert_eq!(h.continuation.get(), None);
        }
    }

    #[test]
    fn continuation_repair_has_no_economic_certificate() {
        let mut h = priced_shortfall();
        let mut sol = solved(5.);
        let economic = h.refine_dispatch(
            &mut sol,
            true,
            false,
            &[],
            &Default::default(),
            |h, phase, _| {
                if phase == "reserves" {
                    assert!(h.set_stabilization_fraction(0.));
                    h.save_restart_point(&[2.]);
                    Err(AcOpfError::NotConverged)
                } else {
                    assert_eq!(phase, "repair");
                    assert!(!h.set_stabilization_fraction(1.));
                    Ok(solved(3.))
                }
            },
        );
        assert!(!economic);
        assert_eq!(sol.x, [3.]);
    }

    #[test]
    fn no_retry_for_a_costlier_interrupted_dispatch() {
        let mut h = priced_shortfall();
        let mut sol = solved(5.);
        let economic = h.refine_dispatch(
            &mut sol,
            true,
            false,
            &[],
            &Default::default(),
            |h, phase, _| {
                assert_ne!(phase, "repair");
                h.save_restart_point(&[6.]);
                Err(AcOpfError::NotConverged)
            },
        );
        assert!(!economic);
        assert!(h.restart.take().is_none());
        assert_eq!(sol.x, [5.]);
    }
}
