// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Chronological checks on physical consumer totals after parallel AC SCED.
//! Only loads with a fixed-demand schedule opt into this handoff.
use super::{DispatchProblemSpec, ScedError};
use std::collections::BTreeMap;
use surge_network::market::DemandResponseResults;

const TOL: f64 = 1e-8;

#[derive(Clone, Copy)]
struct Interval {
    fixed: f64,
    lo: f64,
    hi: f64,
    up: f64,
    down: f64,
}

struct Group {
    id: String,
    // Request index, result index (inactive blocks have no result).
    blocks: Vec<(usize, usize)>,
    start: f64,
    periods: Vec<Interval>,
}

pub(super) struct Ramps(Vec<Group>);

// Exact backward reachability for the demand rows alone. A future
// minimum may require raising consumption *before* a ramp becomes tight.
// This removes only points that cannot reach any feasible continuation.
fn propagate(periods: &mut [Interval]) {
    for t in (1..periods.len()).rev() {
        let next = periods[t];
        let p = &mut periods[t - 1];
        p.lo = p.lo.max(next.lo - next.up);
        p.hi = p.hi.min(next.hi + next.down);
    }
}

fn capacity(spec: DispatchProblemSpec<'_>, i: usize, t: usize) -> f64 {
    spec.dl_offer_schedules
        .get(&i)
        .and_then(|s| s.periods.get(t))
        .and_then(Option::as_ref)
        .map_or(spec.dispatchable_loads[i].p_max_pu, |p| p.p_max_pu)
}

impl Ramps {
    pub(super) fn new(spec: DispatchProblemSpec<'_>) -> Self {
        let mut members = BTreeMap::<_, Vec<_>>::new();
        for (k, (i, load)) in spec
            .dispatchable_loads
            .iter()
            .enumerate()
            .filter(|(_, load)| load.in_service)
            .enumerate()
        {
            if let Some(id) = load.ramp_group.as_deref() {
                members.entry(id).or_default().push((i, k));
            }
        }
        let mut groups = Vec::new();
        for (id, blocks) in members {
            let profiles: Vec<_> = blocks
                .iter()
                .filter_map(|&(i, _)| spec.dl_offer_schedules.get(&i))
                .map(|s| &s.ramp_fixed_p_pu)
                .filter(|s| !s.is_empty())
                .collect();
            if profiles.is_empty() {
                continue;
            }
            let load = &spec.dispatchable_loads[blocks[0].0];
            let Some(start) = load.initial_p_pu else {
                continue;
            };
            let mut periods = Vec::with_capacity(spec.n_periods);
            for t in 0..spec.n_periods {
                let dt = spec.period_hours(t);
                let fixed = profiles.iter().map(|f| f[t]).sum::<f64>();
                let mut lo = fixed;
                let mut hi = fixed;
                for &(i, _) in &blocks {
                    lo += spec.dispatchable_loads[i].p_min_pu;
                    hi += capacity(spec, i, t);
                }
                periods.push(Interval {
                    fixed,
                    lo,
                    hi,
                    up: dt * load.ramp_up_pu_per_hr.unwrap_or(f64::INFINITY),
                    down: dt * load.ramp_down_pu_per_hr.unwrap_or(f64::INFINITY),
                });
            }
            propagate(&mut periods);
            groups.push(Group {
                id: id.into(),
                blocks,
                start,
                periods,
            });
        }
        Self(groups)
    }

    pub(super) fn initial(&self) -> Vec<f64> {
        self.0.iter().map(|g| g.start).collect()
    }

    pub(super) fn totals(
        &self,
        t: usize,
        result: &DemandResponseResults,
    ) -> Result<Vec<f64>, ScedError> {
        self.0
            .iter()
            .map(|g| {
                let mut x = g.periods[t].fixed;
                for &(_, k) in &g.blocks {
                    let block = result
                        .loads
                        .get(k)
                        .filter(|b| b.p_served_pu.is_finite())
                        .ok_or_else(|| {
                            ScedError::SolverError(format!(
                                "AC-SCED missing load {} in period {t}",
                                g.id
                            ))
                        })?;
                    x += block.p_served_pu;
                }
                Ok(x)
            })
            .collect()
    }

    pub(super) fn check(&self, t: usize, prev: &[f64], now: &[f64]) -> Result<(), ScedError> {
        for (j, g) in self.0.iter().enumerate() {
            let (lo, hi) = g.limits(t, prev[j], None);
            if now[j] < lo - TOL || now[j] > hi + TOL {
                return Err(ScedError::SolverError(format!(
                    "AC-SCED consumer {} period {t}: {} pu outside reachable [{lo}, {hi}] from {} pu",
                    g.id, now[j], prev[j]
                )));
            }
        }
        Ok(())
    }

    // Constrain every group in a retried period. Otherwise fixing one
    // consumer can cause another to violate the same transition.
    pub(super) fn bounds(
        &self,
        spec: DispatchProblemSpec<'_>,
        t: usize,
        prev: &[f64],
        next: Option<&[f64]>,
    ) -> Result<Vec<Option<[f64; 2]>>, ScedError> {
        if self.0.is_empty() {
            return Ok(Vec::new());
        }
        let mut bounds = vec![None; spec.dispatchable_loads.len()];
        for (j, g) in self.0.iter().enumerate() {
            let (lo, hi) = g.limits(t, prev[j], next.map(|v| v[j]));
            if lo > hi + TOL {
                return Err(ScedError::SolverError(format!(
                    "AC-SCED no reachable load for {} in period {t} with the selected neighbors",
                    g.id
                )));
            }
            let min = g.periods[t].fixed
                + g.blocks
                    .iter()
                    .map(|&(i, _)| spec.dispatchable_loads[i].p_min_pu)
                    .sum::<f64>();
            let mut lower = (lo - min).max(0.);
            let mut upper = (hi - min).max(lower);
            // GO-C3 blocks are ordered by descending marginal benefit.
            // The full interval of aggregate P is attainable, including
            // either endpoint. Independent Q limits are unchanged.
            for &(i, _) in &g.blocks {
                let a = spec.dispatchable_loads[i].p_min_pu;
                let b = capacity(spec, i, t);
                bounds[i] = Some([(a + lower).min(b), (a + upper).min(b)]);
                lower = (lower - (b - a)).max(0.);
                upper = (upper - (b - a)).max(0.);
            }
        }
        Ok(bounds)
    }
}

impl Group {
    fn limits(&self, t: usize, prev: f64, next: Option<f64>) -> (f64, f64) {
        let p = self.periods[t];
        let mut lo = p.lo.max(prev - p.down);
        let mut hi = p.hi.min(prev + p.up);
        if let Some(x) = next {
            let n = self.periods[t + 1];
            lo = lo.max(x - n.up);
            hi = hi.min(x + n.down);
        }
        (lo, hi)
    }
}

use super::{AcScedPeriodArtifacts, Network};

type Slot = Option<(Network, AcScedPeriodArtifacts)>;

pub(super) fn reconcile(
    spec: DispatchProblemSpec<'_>,
    slots: &mut [Slot],
    solve: impl Fn(
        usize,
        &Network,
        &AcScedPeriodArtifacts,
        &[Option<[f64; 2]>],
    ) -> Result<AcScedPeriodArtifacts, ScedError>,
) -> Result<(), ScedError> {
    let ramps = Ramps::new(spec);
    let mut prev = ramps.initial();
    if prev.is_empty() {
        return Ok(());
    }
    let mut before = Vec::new();
    let mut retries = 0;
    for t in 0..slots.len() {
        let (_, original) = slots[t].as_ref().expect("solved AC period");
        let mut now = ramps.totals(t, &original.period_solution.dr_results)?;
        if let Err(reason) = ramps.check(t, &prev, &now) {
            tracing::info!(period = t, %reason, "AC-SCED repairing consumer ramp");
            let retry = |i: usize, prior: &[f64], next: Option<&[f64]>| {
                let limits = ramps.bounds(spec, i, prior, next)?;
                let (net, old) = slots[i].as_ref().expect("solved AC period");
                let mut new = solve(i, net, old, &limits)?;
                let values = ramps.totals(i, &new.period_solution.dr_results)?;
                ramps.check(i, prior, &values)?;
                if let Some(next) = next {
                    ramps.check(i + 1, &values, next)?;
                }
                new.timings.include_prior(&old.timings);
                Ok::<_, ScedError>((new, values))
            };
            match retry(t, &prev, None) {
                Ok((new, values)) => {
                    slots[t].as_mut().unwrap().1 = new;
                    now = values;
                }
                Err(err) if t > 0 && !super::ac_sced_failure_should_return_to_outer_loop(&err) => {
                    // The prefix may have left too little flexibility for
                    // AC balance. Try moving the predecessor instead.
                    let (new, values) = retry(t - 1, &before, Some(&now)).map_err(|back| {
                        ScedError::SolverError(format!(
                            "AC-SCED ramp repair failed: {err}; predecessor retry: {back}"
                        ))
                    })?;
                    slots[t - 1].as_mut().unwrap().1 = new;
                    prev = values;
                }
                Err(err) => return Err(err),
            }
            retries += 1;
        }
        before = prev;
        prev = now;
    }
    tracing::info!(
        retries,
        periods = slots.len(),
        "AC-SCED consumer ramps checked"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::legacy::DispatchOptions;
    use surge_network::market::{DispatchableLoad, DlOfferSchedule, LoadDispatchResult};

    fn options(n: usize) -> DispatchOptions {
        let mut load = DispatchableLoad::curtailable(1, 100., 0., 0., 100., 100.);
        load.ramp_group = Some("test".into());
        load.initial_p_pu = Some(0.4);
        load.ramp_up_pu_per_hr = Some(0.1);
        load.ramp_down_pu_per_hr = Some(0.2);
        DispatchOptions {
            n_periods: n,
            dispatchable_loads: vec![load],
            dl_offer_schedules: [(
                0,
                DlOfferSchedule {
                    periods: vec![None; n],
                    ramp_fixed_p_pu: vec![0.; n],
                },
            )]
            .into(),
            ..Default::default()
        }
    }

    fn sample(opts: &DispatchOptions, value: f64) -> Slot {
        let load =
            LoadDispatchResult::from_solution(&opts.dispatchable_loads[0], value, 0., 0., 100.);
        let mut artifact = AcScedPeriodArtifacts {
            period_solution: Default::default(),
            opf_solution: Default::default(),
            timings: Default::default(),
            opf_stats: None,
        };
        artifact.period_solution.dr_results.loads.push(load);
        artifact.timings.nlp_attempts = 1;
        Some((Network::new("ramp"), artifact))
    }

    #[test]
    fn parallel_repair_propagates_only_until_the_next_valid_transition() {
        let opts = options(5);
        let spec = DispatchProblemSpec::from_options(&opts);
        let mut slots = [0.4, 0.9, 0.8, 0.6, 0.5].map(|x| sample(&opts, x));
        reconcile(spec, &mut slots, |t, _, _, limits| {
            assert!(t == 1 || t == 2);
            let hi = limits[0].unwrap()[1];
            assert!((hi - (0.4 + 0.1 * t as f64)).abs() < 1e-12);
            Ok(sample(&opts, hi).unwrap().1)
        })
        .unwrap();
        let counts = slots
            .each_ref()
            .map(|s| s.as_ref().unwrap().1.timings.nlp_attempts);
        assert_eq!(counts, [1, 2, 2, 1, 1]);
        let repairs = slots
            .each_ref()
            .map(|s| s.as_ref().unwrap().1.timings.consumer_ramp_resolves);
        assert_eq!(repairs, [0, 1, 1, 0, 0]);
        reconcile(spec, &mut slots, |_, _, _, _| {
            panic!("valid periods should be reused")
        })
        .unwrap();
    }

    #[test]
    fn retry_predecessor_against_both_neighbors_when_forward_ac_fails() {
        let opts = options(3);
        let spec = DispatchProblemSpec::from_options(&opts);
        let mut slots = [0.4, 0.3, 0.6].map(|x| sample(&opts, x));
        reconcile(spec, &mut slots, |t, _, _, limits| {
            if t == 2 {
                return Err(ScedError::SolverError("local AC failure".into()));
            }
            assert_eq!(t, 1);
            assert_eq!(limits[0], Some([0.5, 0.5]));
            Ok(sample(&opts, 0.5).unwrap().1)
        })
        .unwrap();
        reconcile(spec, &mut slots, |_, _, _, _| unreachable!()).unwrap();
    }

    #[test]
    fn reachable_range_anticipates_future_floor_without_splitting_ramp_slack() {
        let mut opts = options(3);
        opts.dl_offer_schedules.get_mut(&0).unwrap().ramp_fixed_p_pu = vec![0.1, 0.2, 0.68];
        let spec = DispatchProblemSpec::from_options(&opts);
        let ramps = Ramps::new(spec);
        let [lo, hi] = ramps.bounds(spec, 0, &ramps.initial(), None).unwrap()[0].unwrap();
        assert!((lo - 0.38).abs() < 1e-12 && (hi - 0.40).abs() < 1e-12);
        assert!(ramps.check(0, &[0.4], &[0.47]).is_err());
        assert!(ramps.check(0, &[0.4], &[0.5]).is_ok());
    }

    #[test]
    fn multiple_blocks_share_one_floor_and_asymmetric_subhourly_limits() {
        let mut opts = options(2);
        let mut second = opts.dispatchable_loads[0].clone();
        second.resource_id = "second".into();
        opts.dispatchable_loads.push(second);
        opts.dispatchable_loads[0].p_max_pu = 0.15;
        opts.dl_offer_schedules.get_mut(&0).unwrap().ramp_fixed_p_pu = vec![0.1, 0.2];
        let mut spec = DispatchProblemSpec::from_options(&opts);
        spec.clock.period_hours = &[1., 0.5];
        let ramps = Ramps::new(spec);
        let bounds = ramps.bounds(spec, 1, &[0.5], None).unwrap();
        // Total [0.40,0.55] pu, of which 0.20 is fixed at the bus.
        assert_eq!(bounds[0], Some([0.15, 0.15]));
        let [lo, hi] = bounds[1].unwrap();
        assert!((lo - 0.05).abs() < 1e-12 && (hi - 0.20).abs() < 1e-12);
        let loads = spec
            .dispatchable_loads
            .iter()
            .map(|d| LoadDispatchResult::from_solution(d, 0.15, 0., 0., 100.))
            .collect();
        let totals = ramps
            .totals(1, &DemandResponseResults::from_load_results(loads, 100.))
            .unwrap();
        assert_eq!(totals, vec![0.5]);
        assert!(ramps.check(1, &[0.5], &[0.39]).is_err());
    }

    #[test]
    fn reject_an_unrepaired_initial_transition() {
        let opts = options(1);
        let mut slots = [sample(&opts, 0.9)];
        let error = reconcile(
            DispatchProblemSpec::from_options(&opts),
            &mut slots,
            |_, _, old, _| Ok(old.clone()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("consumer test period 0"));
    }
}
