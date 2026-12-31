// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! A single sparse NLP for the whole fixed-commitment AC dispatch.
//! Each interval contributes its original nonlinear AC model and cost.
//! Ramps add only linear rows, so the exact Hessian stays block diagonal.

pub mod reserves;
mod security;
use super::problem::AcOpfProblem;
use super::solve::{
    canonicalize_nearly_equal_generator_bounds, expand_facts_selective, extract_ac_solution,
};
use super::types::{AcOpfError, AcOpfOptions, AcOpfRunContext, AcOpfRuntime};
use crate::backends::{run_nlp_solver_with_policy, try_default_ac_opf_nlp_solver};
use crate::nlp::{HessianMode, NlpOptions, NlpProblem, NlpSolution};
use std::ops::Range;
use std::time::Instant;
use surge_network::{Network, market::CostCurve};
use surge_solution::{AcOpfTimings, OpfSolution};

// Match Python time.monotonic() across the process boundary. On macOS
// CLOCK_MONOTONIC includes sleep but mach_absolute_time does not.
#[cfg(unix)]
fn supervisor_seconds() -> Option<f64> {
    #[cfg(target_vendor = "apple")]
    let clock = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_vendor = "apple"))]
    let clock = libc::CLOCK_MONOTONIC;
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: ts is a writable, correctly aligned timespec for the whole call.
    (unsafe { libc::clock_gettime(clock, &mut ts) } == 0)
        .then_some(ts.tv_sec as f64 + ts.tv_nsec as f64 * 1e-9)
}

// A repaired economic point has no stationarity certificate. Continue
// from that feasible checkpoint when the change in the unanchored cost
// still matters. Reserve another pass of equal length for outage work.
fn continue_economic_pass(
    before: f64,
    after: f64,
    seconds: f64,
    remaining: Option<f64>,
    outages: bool,
) -> bool {
    before.is_finite()
        && after.is_finite()
        && before - after > 1e-3 * before.abs().max(1.)
        && seconds > 0.
        && remaining
            .is_some_and(|left| left.is_finite() && left > seconds * if outages { 2. } else { 1. })
}

#[test]
fn economic_continuation_requires_progress_and_room_for_security() {
    assert!(continue_economic_pass(-100., -102., 20., Some(41.), true));
    assert!(continue_economic_pass(100., 97., 20., Some(21.), false));
    assert!(!continue_economic_pass(
        -100.,
        -100.01,
        20.,
        Some(100.),
        true
    ));
    assert!(!continue_economic_pass(-100., -99., 20., Some(100.), false));
    assert!(!continue_economic_pass(-100., -102., 20., Some(40.), true));
    assert!(!continue_economic_pass(-100., -102., 20., None, false));
}

fn refinement_remaining() -> Option<f64> {
    let read = |key| {
        std::env::var(key)
            .ok()?
            .parse::<f64>()
            .ok()
            .filter(|s| s.is_finite())
    };
    #[cfg(unix)]
    if let Some(deadline) = read("SURGE_AC_REFINE_UNTIL_MONOTONIC")
        && let Some(now) = supervisor_seconds()
    {
        return Some(deadline - now);
    }
    let deadline = read("SURGE_AC_REFINE_UNTIL_UNIX")?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(deadline - now.as_secs_f64())
}

#[cfg(all(test, unix))]
#[test]
fn supervisor_clock_advances_with_instant() {
    let t = Instant::now();
    let before = supervisor_seconds().unwrap();
    let after = supervisor_seconds().unwrap();
    assert!(after >= before && after - before <= t.elapsed().as_secs_f64() + 1e-5);
}

/// Period-local operating constraints, bid curves, and initial point.
pub struct AcInterval {
    pub network: Network,
    pub options: AcOpfOptions,
    pub runtime: AcOpfRuntime,
}

/// Indices are original network indices, never positions in a filtered NLP.
pub enum Power {
    Generator(usize),
    LoadBlocks(Vec<usize>),
}

/// Lower and upper bounds on flexible P[t] - P[t-1] (pu). At t=0
/// the initial dispatch is already included in both bounds.
pub struct Ramp {
    pub period: usize,
    pub power: Power,
    pub lower: f64,
    pub upper: f64,
}

struct Block<'a> {
    model: &'a dyn NlpProblem,
    x: Range<usize>,
    g: Range<usize>,
    jac: Range<usize>,
    hess: Range<usize>,
}

struct Bid<'a> {
    pg: usize,
    cost: usize,
    curve: &'a CostCurve,
    base: f64,
    dt: f64,
    scale: f64,
}

struct Link {
    terms: Vec<(usize, f64)>,
    lower: f64,
    upper: f64,
}

#[derive(Default)]
struct Horizon<'a> {
    blocks: Vec<Block<'a>>,
    links: Vec<Link>,
    ramp_end: usize,
    bid_end: usize,
    bids: Vec<Bid<'a>>,
    reserves: Vec<reserves::Column>,
    seed: bool,
    capture: bool,
    repair: bool,
    refining: bool,
    restart: std::cell::RefCell<Option<Vec<f64>>>,
    anchor: Vec<f64>,
    anchor_diag: Vec<usize>,
    // Hours per interval variable for economic stabilization.
    anchor_hours: Vec<f64>,
    seed_weights: Vec<f64>,
    weight: f64,
    // Only the native reserve refinement can release its anchor in place.
    continuation: std::cell::Cell<Option<f64>>,
    start: Option<Vec<f64>>,
    restore: bool,
    fixed: Vec<(usize, f64)>,
    n: usize,
    m: usize,
    jac: (Vec<i32>, Vec<i32>),
    hess: (Vec<i32>, Vec<i32>),
}

fn extend(
    dst: &mut (Vec<i32>, Vec<i32>),
    src: (Vec<i32>, Vec<i32>),
    r: usize,
    c: usize,
) -> Range<usize> {
    let start = dst.0.len();
    dst.0.extend(src.0.into_iter().map(|i| i + r as i32));
    dst.1.extend(src.1.into_iter().map(|i| i + c as i32));
    start..dst.0.len()
}

// Clipping at cleared headroom can append the same endpoint twice,
// e.g. 96.11999989 and 96.11999989000003 MW. A slope computed across
// that roundoff can reverse convexity. Keep real jumps out of the LP.
fn convex_segments(points: &[(f64, f64)]) -> Option<Vec<(f64, f64)>> {
    let &(mut x, mut y) = points.first()?;
    let mut segments = Vec::new();
    let mut prev = f64::NEG_INFINITY;
    for &(x2, y2) in &points[1..] {
        if (x2 - x).abs() <= 1e-10 && (y2 - y).abs() <= 1e-8 {
            continue;
        }
        if x2 <= x {
            return None;
        }
        let slope = (y2 - y) / (x2 - x);
        if !slope.is_finite() || slope < prev - 1e-10 {
            return None;
        }
        segments.push((slope, y - slope * x));
        (x, y) = (x2, y2);
        prev = slope;
    }
    (!segments.is_empty()).then_some(segments)
}

fn branch_overload(from: (f64, f64), to: (f64, f64), limit: f64) -> f64 {
    (from.0.hypot(from.1).max(to.0.hypot(to.1)) - limit).max(0.)
}

impl<'a> Horizon<'a> {
    fn push(&mut self, model: &'a dyn NlpProblem) {
        let x = self.n..self.n + model.n_vars();
        let g = self.m..self.m + model.n_constraints();
        let jac = extend(&mut self.jac, model.jacobian_structure(), self.m, self.n);
        let hess = extend(&mut self.hess, model.hessian_structure(), self.n, self.n);
        self.n = x.end;
        self.m = g.end;
        self.blocks.push(Block {
            model,
            x,
            g,
            jac,
            hess,
        });
    }
    fn link(&mut self, row: Link) {
        for &(col, _) in &row.terms {
            self.jac.0.push(self.n_constraints() as i32);
            self.jac.1.push(col as i32);
        }
        self.links.push(row);
    }
    // When reserve awards and a ramp leave only one attainable endpoint,
    // the barrier has no strictly feasible interior. Fix *only* columns
    // forced by the row, then revisit neighbours until no more are forced.
    fn add_ramps(&mut self, mut rows: Vec<(usize, Link)>) -> Result<(), AcOpfError> {
        let (mut lo, mut hi) = self.var_bounds();
        // SCUC trajectory arithmetic and AC bound canonicalization
        // can differ at sub-nanounit precision. Tolerate the same
        // roundoff as the AC generator bounds, well below the 1e-7
        // post-solve ramp check. Never expand the dispatch bounds.
        const EPS: f64 = 1e-9;
        loop {
            let before = self.fixed.len();
            let mut remaining = Vec::new();
            for (t, row) in rows {
                let (mut min, mut max) = (0., 0.);
                for &(i, a) in &row.terms {
                    min += (a * lo[i]).min(a * hi[i]);
                    max += (a * lo[i]).max(a * hi[i]);
                }
                if min > row.upper + EPS || max < row.lower - EPS {
                    return Err(error(format!(
                        "AC ramp incompatible with physical bounds at interval {t}: [{min},{max}] vs [{},{}]",
                        row.lower, row.upper
                    )));
                }
                if min >= row.lower - EPS && max <= row.upper + EPS {
                    continue;
                }
                let at_max = max <= row.lower + EPS;
                if at_max || min >= row.upper - EPS {
                    for &(i, a) in &row.terms {
                        if lo[i] != hi[i] {
                            let x = if (a > 0.) == at_max { hi[i] } else { lo[i] };
                            self.fixed.push((i, x));
                            lo[i] = x;
                            hi[i] = x;
                        }
                    }
                } else {
                    remaining.push((t, row));
                }
            }
            rows = remaining;
            if self.fixed.len() == before {
                break;
            }
        }
        for (_, row) in rows {
            self.link(row);
        }
        self.ramp_end = self.links.len();
        Ok(())
    }
    // Replace each convex kink by z >= slope * Pg + intercept.
    // Keep z scaled like Pg. The AC model still owns the original
    // cost curve for reporting. Linear segments have zero Hessian.
    fn add_bids(&mut self, models: &[&'a AcOpfProblem<'_>]) {
        let (lo, hi) = self.var_bounds();
        for (t, model) in models.iter().enumerate() {
            for (j, &gi) in model.mapping.gen_indices.iter().enumerate() {
                let Some(curve @ CostCurve::PiecewiseLinear { points, .. }) =
                    model.network.generators[gi].cost.as_ref()
                else {
                    continue;
                };
                let pg = self.blocks[t].x.start + model.mapping.pg_var(j);
                let base = model.base_mva;
                if points.len() < 3
                    || hi[pg] <= lo[pg]
                    || lo[pg] * base < points[0].0 - 1e-7
                    || hi[pg] * base > points.last().unwrap().0 + 1e-7
                {
                    continue;
                }
                let Some(segments) = convex_segments(points) else {
                    continue;
                };
                let cost = self.n;
                let scale = base * 100.;
                self.n += 1;
                self.bids.push(Bid {
                    pg,
                    cost,
                    curve,
                    base,
                    dt: model.dt_hours,
                    scale,
                });
                for (m, intercept) in segments {
                    self.link(Link {
                        terms: vec![(cost, 1.), (pg, -m * base / scale)],
                        lower: intercept / scale,
                        upper: 1e19,
                    });
                }
            }
        }
        self.bid_end = self.links.len();
    }
    fn effective_weight(&self) -> f64 {
        self.weight * self.continuation.get().unwrap_or(1.)
    }

    // Energy bids and reserve shortages are priced per hour. A constant
    // penalty per interval would make a 15-minute dispatch four times
    // harder to move than an hourly dispatch at the same marginal price.
    // Repairs retain their original unweighted metric.
    fn anchor_scale(&self, j: usize) -> f64 {
        if self.seed {
            self.seed_weights.get(j).copied().unwrap_or(1.)
        } else if !self.repair {
            self.anchor_hours.get(j).copied().unwrap_or(1.)
        } else {
            1.
        }
    }

    // For a block of width w and a change of fraction f, charge w*f²
    // instead of (w*f)². Splitting one bid across many identical devices
    // then preserves the cost of moving generation versus dropping load.
    // Only used in the independent initialization, never in AC pricing.
    fn scale_seed_demand(&mut self, widths: impl Iterator<Item = (usize, f64)>) {
        for (col, width) in widths {
            if width > 0. && width.is_finite() {
                if self.seed_weights.is_empty() {
                    self.seed_weights = vec![1.; self.n];
                }
                self.seed_weights[col] = 1. / width.max(f64::EPSILON.sqrt());
            }
        }
    }

    fn dispatch_cost(&self, x: &[f64]) -> f64 {
        self.blocks
            .iter()
            .map(|b| b.model.eval_objective(&x[b.x.clone()]))
            .sum::<f64>()
            + self
                .reserves
                .iter()
                .map(|v| x[v.index] * v.cost)
                .sum::<f64>()
            + self
                .bids
                .iter()
                .map(|b| b.dt * (x[b.cost] * b.scale - b.curve.evaluate(x[b.pg] * b.base)))
                .sum::<f64>()
    }

    // Stabilize only the interval variables. Bid epigraphs, reserve
    // awards and shortage costs must keep their original economics.
    fn anchor_intervals(&mut self, weight: f64) {
        self.anchor = self.initial_point();
        self.weight = weight;
        self.anchor_diag = vec![usize::MAX; self.anchor.len()];
        for (i, (&r, &c)) in self.hess.0.iter().zip(&self.hess.1).enumerate() {
            if r == c {
                self.anchor_diag[r as usize] = i;
            }
        }
        for (j, pos) in self.anchor_diag.iter_mut().enumerate() {
            if *pos == usize::MAX {
                *pos = self.hess.0.len();
                self.hess.0.push(j as i32);
                self.hess.1.push(j as i32);
            }
        }
    }
    // Compare restarts on physical constraints, including every ramp even
    // when it has not entered the IPM working set. This is a ranking only.
    fn physical_violation(&self, x: &[f64]) -> f64 {
        let residual = |values: &[f64], (lo, hi): (Vec<f64>, Vec<f64>)| {
            values
                .iter()
                .zip(lo)
                .zip(hi)
                .fold(0_f64, |worst, ((&v, l), u)| {
                    if v.is_finite() {
                        worst.max(l - v).max(v - u)
                    } else {
                        f64::INFINITY
                    }
                })
        };
        let bounds = residual(x, self.var_bounds());
        let mut g = vec![0.; self.n_constraints()];
        self.eval_constraints(x, &mut g);
        bounds.max(residual(&g, self.constraint_bounds()))
    }

    // When projection has removed most of the mismatch, reset the duals
    // and center a new projection at that point before adding reserve rows.
    // The same full feasibility test is required after the restart.
    fn recenter_projection(&mut self, tol: f64) -> Option<f64> {
        let point = self.restart.borrow();
        let best = point.as_ref()?;
        let violation = self.physical_violation(best);
        if !violation.is_finite()
            || violation > tol.cbrt()
            || violation >= self.physical_violation(self.start.as_deref()?)
        {
            return None;
        }
        drop(point);
        self.start = self.restart.take();
        self.anchor.clone_from(self.start.as_ref().unwrap());
        Some(violation)
    }

    fn valid_extension(&self, x: &[f64], first_row: usize) -> bool {
        self.reserves
            .iter()
            .all(|v| (0.0..=v.upper + 1e-10).contains(&x[v.index]))
            && self.links[first_row..]
                .iter()
                .all(|r| (r.lower - 1e-10..=r.upper + 1e-10).contains(&r.value(x)))
    }

    // Projection minimizes movement, so epigraph variables may be loose.
    // Tighten them from the physical terminal flows before pricing a
    // candidate. No bus injection, voltage, commitment or ramp is changed.
    fn settle_thermal(&self, models: &[AcOpfProblem<'_>], x: &mut [f64]) {
        use super::types::{branch_flow_from, branch_flow_to};
        for (block, model) in self.blocks.iter().zip(models) {
            let m = &model.mapping;
            if !m.shared_thermal_slack() {
                continue;
            }
            let local = &mut x[block.x.clone()];
            let (va, vm, _, _) = m.extract_voltages_and_dispatch(local);
            let vm = vm.to_vec();
            for (i, ba) in model.branch_admittances.iter().enumerate() {
                let from = branch_flow_from(ba, &vm, &va);
                let to = branch_flow_to(ba, &vm, &va);
                local[m.thermal_slack_from_var(i)] = branch_overload(from, to, ba.s_max_pu());
            }
        }
    }

    // Only a successful, no-more-expensive solve can replace the incumbent.
    // Return whether the unregularized economic problem itself converged.
    fn refine_dispatch(
        &mut self,
        sol: &mut NlpSolution,
        native: bool,
        trace: bool,
        models: &[AcOpfProblem<'_>],
        options: &AcOpfOptions,
        mut solve: impl FnMut(&Self, &str, u32) -> Result<NlpSolution, AcOpfError>,
    ) -> bool {
        let weight = self.weight;
        // Keep dispatch stabilized for the first pass when reserves
        // are costly. Always finish with the original objective.
        let scarce = weight > 0. && self.reserves.iter().any(|v| sol.x[v.index] * v.cost > 1e-8);
        // Change the projection only when reserve charges dominate
        // the rest of the dispatch. A small paid award alone does not
        // justify changing the restoration target or lengthening repair.
        let reserve_cost: f64 = self.reserves.iter().map(|v| sol.x[v.index] * v.cost).sum();
        let shortage_dominated =
            native && scarce && reserve_cost > (self.dispatch_cost(&sol.x) - reserve_cost).abs();
        let mut economic = false;
        // Bound all extra economic passes by the user's iteration limit.
        let max_iter = if options.max_iterations == 0 {
            500
        } else {
            options.max_iterations
        };
        let outages = !options.branch_outages.is_empty();
        let mut economic_iters = 0;
        for stabilize in std::iter::once(true).chain(std::iter::repeat(false)) {
            let started = Instant::now();
            if stabilize && !scarce {
                continue;
            }
            let baseline = self.dispatch_cost(&sol.x);
            self.start = Some(sol.x.clone());
            self.weight = if stabilize { weight } else { 0. };
            let phase = if stabilize { "reserves" } else { "economic" };
            let cap = if native && !stabilize {
                let cap = 60.min(max_iter - economic_iters);
                economic_iters += cap;
                cap
            } else {
                120
            };
            self.continuation.set((native && stabilize).then_some(1.));
            self.refining = true;
            let mut trial = solve(self, phase, cap);
            self.refining = false;
            let released = self.continuation.take() == Some(0.);
            self.weight = 0.;
            // A stalled solve can leave a cheaper but infeasible point.
            // Restore it with every original row and bound, under the
            // same optional deadline. Never export the restart itself.
            let mut repaired = false;
            let restart = self.restart.take().map(|mut point| {
                self.settle_thermal(models, &mut point);
                point
            });
            if let Some(point) = restart
                && trial.is_err()
                && self.dispatch_cost(&point) < baseline
            {
                if trace {
                    eprintln!(
                        "AC joint restoring {phase} iterate cost={} baseline={baseline}",
                        self.dispatch_cost(&point)
                    );
                }
                self.start = Some(point);
                self.anchor_intervals(1.);
                if shortage_dominated {
                    self.price_shortfalls_during_repair();
                }
                self.repair = true;
                // Scarce reserves introduce cumulative headroom and peak
                // rows. Give restoration the same cap as reserve clearing.
                // The optional clock still protects the feasible fallback.
                trial = solve(self, "repair", if shortage_dominated { 120 } else { 60 });
                self.repair = false;
                self.weight = 0.;
                repaired = true;
            }
            if let Ok(refined) = &mut trial {
                self.settle_thermal(models, &mut refined.x);
            }
            if trace
                && repaired
                && let Ok(refined) = &trial
            {
                let reserve_cost: f64 = self
                    .reserves
                    .iter()
                    .map(|v| refined.x[v.index] * v.cost)
                    .sum();
                eprintln!(
                    "AC joint repair candidate phase={phase} cost={} reserve_cost={reserve_cost} baseline={baseline}",
                    self.dispatch_cost(&refined.x)
                );
            }
            if let Ok(refined) = trial
                && self.dispatch_cost(&refined.x) <= baseline
            {
                if trace {
                    eprintln!(
                        "AC joint refined original cost={} baseline={baseline} phase={phase} repaired={repaired}",
                        self.dispatch_cost(&refined.x)
                    );
                }
                economic = (!stabilize || released) && !repaired;
                *sol = refined;
                if economic || released {
                    break;
                }
                if stabilize {
                    continue;
                }
                // Another pass is useful only after an accepted restoration.
                if !native
                    || !repaired
                    || economic_iters >= max_iter
                    || !continue_economic_pass(
                        baseline,
                        self.dispatch_cost(&sol.x),
                        started.elapsed().as_secs_f64(),
                        refinement_remaining(),
                        outages,
                    )
                {
                    break;
                }
            } else {
                tracing::warn!(phase, "retaining feasible joint dispatch after refinement");
                if trace {
                    eprintln!("AC joint retained incumbent phase={phase} original cost={baseline}");
                }
                if !stabilize {
                    break;
                }
            }
        }
        economic
    }

    fn split(&self, sol: &NlpSolution) -> Vec<NlpSolution> {
        self.blocks
            .iter()
            .map(|b| {
                let x = sol.x[b.x.clone()].to_vec();
                let slice = |v: &[f64], r: Range<usize>| v.get(r).unwrap_or_default().to_vec();
                NlpSolution {
                    objective: b.model.eval_objective(&x),
                    x,
                    lambda: slice(&sol.lambda, b.g.clone()),
                    z_lower: slice(&sol.z_lower, b.x.clone()),
                    z_upper: slice(&sol.z_upper, b.x.clone()),
                    iterations: sol.iterations,
                    converged: sol.converged,
                    trace: sol.trace.clone(),
                }
            })
            .collect()
    }
}

impl NlpProblem for Horizon<'_> {
    fn coupling_rows(&self) -> Range<usize> {
        // Adding violated ramps late can strand an otherwise converged
        // solve at a tiny barrier. Keep the whole temporal interface when
        // its estimated dense fill fits within the sparse Jacobian size.
        let periods = self.blocks.len().max(1);
        let sparse_size = self.n.max(self.jac.0.len());
        if self.ramp_end.saturating_mul(self.ramp_end) <= sparse_size.saturating_mul(periods) {
            return 0..0;
        }
        self.m..self.m + self.ramp_end
    }

    fn feasibility_only(&self) -> bool {
        self.repair
    }

    fn preserve_restart_values(&self) -> bool {
        self.repair || (self.capture && self.start.is_some() && !self.seed)
    }

    fn set_stabilization_fraction(&self, fraction: f64) -> bool {
        if let Some(previous) = self.continuation.get()
            && (0.0..=previous).contains(&fraction)
        {
            self.continuation.set(Some(fraction));
            return true;
        }
        false
    }

    fn restart_cost(&self, x: &[f64]) -> Option<f64> {
        (self.refining
            && !self.capture
            && !self.seed
            && !self.repair
            && self.start.is_some()
            && !self.anchor.is_empty()
            && x.len() == self.n)
            .then(|| self.dispatch_cost(x))
    }

    fn save_restart_point(&self, x: &[f64]) {
        if !self.seed
            && (self.capture || (!self.repair && self.start.is_some() && !self.anchor.is_empty()))
            && x.len() == self.n
            && x.iter().all(|v| v.is_finite())
        {
            self.restart.replace(Some(x.to_vec()));
        }
    }

    fn save_restart_candidates(&self, closest: &[f64], latest: &[f64]) {
        // Only trade residual for cost when an incumbent is available.
        // Evaluate the economic objective without the anchor penalty.
        let cheaper = !self.capture
            && !self.repair
            && !self.seed
            && self.start.is_some()
            && !self.anchor.is_empty()
            && closest.len() == self.n
            && latest.len() == self.n
            && latest.iter().all(|v| v.is_finite())
            && self.dispatch_cost(latest) < self.dispatch_cost(closest);
        self.save_restart_point(if cheaper { latest } else { closest });
    }

    fn restore_feasibility_first(&self) -> bool {
        self.restore
    }
    fn allow_bound_relaxation(&self) -> bool {
        self.seed
    }
    fn n_vars(&self) -> usize {
        self.n
    }
    fn n_constraints(&self) -> usize {
        self.m + self.links.len()
    }
    fn constraint_label(&self, row: usize) -> String {
        if row < self.m {
            let t = self.blocks.partition_point(|b| b.g.end <= row);
            let b = &self.blocks[t];
            let label = b.model.constraint_label(row - b.g.start);
            return if self.seed {
                label
            } else {
                format!("period={t} {label}")
            };
        }
        let index = row - self.m;
        let kind = if index < self.ramp_end {
            "ramp"
        } else if index < self.bid_end {
            "bid"
        } else {
            "reserve"
        };
        format!("{kind} link={index}")
    }
    fn var_bounds(&self) -> (Vec<f64>, Vec<f64>) {
        let (mut lo, mut hi) = (Vec::with_capacity(self.n), Vec::with_capacity(self.n));
        for b in &self.blocks {
            let (l, u) = b.model.var_bounds();
            lo.extend(l);
            hi.extend(u);
        }
        // Floating-point residues from subtracting fully awarded reserves
        // can leave a sub-nanowatt gap rather than a fixed column.
        for (a, b) in lo.iter_mut().zip(&mut hi) {
            if *b > *a && *b - *a < 1e-11 {
                *a = 0.5 * (*a + *b);
                *b = *a;
            }
        }
        for &(i, value) in &self.fixed {
            lo[i] = value;
            hi[i] = value;
        }
        lo.resize(self.n, -1e19);
        hi.resize(self.n, 1e19);
        for v in &self.reserves {
            lo[v.index] = 0.;
            hi[v.index] = v.upper;
        }
        (lo, hi)
    }
    fn constraint_bounds(&self) -> (Vec<f64>, Vec<f64>) {
        let (mut lo, mut hi) = (
            Vec::with_capacity(self.n_constraints()),
            Vec::with_capacity(self.n_constraints()),
        );
        for b in &self.blocks {
            let (l, u) = b.model.constraint_bounds();
            lo.extend(l);
            hi.extend(u);
        }
        for row in &self.links {
            lo.push(row.lower);
            hi.push(row.upper);
        }
        (lo, hi)
    }
    fn initial_point(&self) -> Vec<f64> {
        if let Some(start) = &self.start {
            return start.clone();
        }
        let mut x: Vec<_> = self
            .blocks
            .iter()
            .flat_map(|b| b.model.initial_point())
            .collect();
        for &(i, value) in &self.fixed {
            x[i] = value;
        }
        for b in &self.bids {
            x.push(b.curve.evaluate(x[b.pg] * b.base) / b.scale);
        }
        for v in &self.reserves {
            x.push((0.2 * v.upper).min(0.01));
        }
        x
    }
    fn eval_objective(&self, x: &[f64]) -> f64 {
        let penalty = if self.effective_weight() > 0. {
            0.5 * self.effective_weight()
                * x.iter()
                    .zip(&self.anchor)
                    .enumerate()
                    .map(|(j, (v, a))| self.anchor_scale(j) * (v - a).powi(2))
                    .sum::<f64>()
        } else {
            0.
        };
        if (self.seed || self.repair) && !self.anchor.is_empty() {
            return penalty;
        }
        penalty + self.dispatch_cost(x)
    }
    fn eval_gradient(&self, x: &[f64], grad: &mut [f64]) {
        if (self.seed || self.repair) && !self.anchor.is_empty() {
            for (j, ((g, v), a)) in grad.iter_mut().zip(x).zip(&self.anchor).enumerate() {
                *g = self.anchor_scale(j) * self.effective_weight() * (v - a);
            }
            return;
        }
        for b in &self.blocks {
            b.model
                .eval_gradient(&x[b.x.clone()], &mut grad[b.x.clone()]);
        }
        for v in &self.reserves {
            grad[v.index] = v.cost;
        }
        for b in &self.bids {
            grad[b.pg] -= b.dt * b.base * b.curve.marginal_cost(x[b.pg] * b.base);
            grad[b.cost] = b.dt * b.scale;
        }
        if self.effective_weight() > 0. {
            for (j, ((g, v), a)) in grad.iter_mut().zip(x).zip(&self.anchor).enumerate() {
                *g += self.anchor_scale(j) * self.effective_weight() * (v - a);
            }
        }
    }
    fn eval_constraints(&self, x: &[f64], g: &mut [f64]) {
        for b in &self.blocks {
            b.model
                .eval_constraints(&x[b.x.clone()], &mut g[b.g.clone()]);
        }
        for (row, v) in self.links.iter().zip(&mut g[self.m..]) {
            *v = row.value(x);
        }
    }
    fn jacobian_structure(&self) -> (Vec<i32>, Vec<i32>) {
        self.jac.clone()
    }
    fn eval_jacobian(&self, x: &[f64], v: &mut [f64]) {
        let mut k = 0;
        for b in &self.blocks {
            b.model
                .eval_jacobian(&x[b.x.clone()], &mut v[b.jac.clone()]);
            k = b.jac.end;
        }
        for row in &self.links {
            for &(_, a) in &row.terms {
                v[k] = a;
                k += 1;
            }
        }
    }
    fn has_hessian(&self) -> bool {
        self.blocks.iter().all(|b| b.model.has_hessian())
    }
    fn hessian_structure(&self) -> (Vec<i32>, Vec<i32>) {
        self.hess.clone()
    }
    fn eval_hessian(&self, x: &[f64], obj: f64, lambda: &[f64], v: &mut [f64]) {
        if !self.anchor_diag.is_empty() {
            v.fill(0.);
        }
        for b in &self.blocks {
            b.model.eval_hessian(
                &x[b.x.clone()],
                if (self.seed || self.repair) && !self.anchor.is_empty() {
                    0.
                } else {
                    obj
                },
                &lambda[b.g.clone()],
                &mut v[b.hess.clone()],
            );
        }
        for (j, &pos) in self.anchor_diag.iter().enumerate() {
            v[pos] += self.anchor_scale(j) * self.effective_weight() * obj;
        }
    }
}

impl Link {
    fn value(&self, x: &[f64]) -> f64 {
        self.terms.iter().map(|&(i, a)| a * x[i]).sum()
    }
}

fn error(msg: impl Into<String>) -> AcOpfError {
    AcOpfError::SolverError(msg.into())
}

pub(super) fn solve_seed(
    model: &AcOpfProblem<'_>,
    solver: &dyn crate::backends::NlpSolver,
    options: &NlpOptions,
    ac_options: &AcOpfOptions,
) -> Result<NlpSolution, String> {
    let project = ac_options.project_ac_start;
    let mut h = Horizon {
        seed: true,
        ..Default::default()
    };
    h.push(model);
    if project {
        h.anchor_intervals(1.);
        if ac_options.balance_ac_start {
            h.scale_seed_demand(model.dispatchable_load_indices.iter().enumerate().map(
                |(k, &idx)| {
                    let dl = &model.network.market_data.dispatchable_loads[idx];
                    (model.mapping.dl_var(k), dl.p_max_pu - dl.p_min_pu)
                },
            ));
        }
        // Leave room for both directions of reactive error when a
        // continuous shunt setting is converted to an integer step.
        // Keep the initial iterate and the physical voltage bounds.
        if ac_options.balance_ac_start && !model.mapping.switched_shunt_bus_idx.is_empty() {
            let (lo, hi) = model.var_bounds();
            for i in 0..model.mapping.n_bus {
                let j = model.mapping.vm_var(i);
                h.anchor[j] = 0.5 * (lo[j] + hi[j]);
            }
        }
    } else {
        h.add_bids(&[model]);
    }
    // Limit work on speculative economic seeds. The joint solve
    // retains its full budget and the projected starts remain available.
    let mut seed_options = options.clone();
    if !project
        && solver
            .as_any()
            .is_some_and(|a| a.is::<super::ipm::SurgeIpmNlpSolver>())
        && std::env::var("SURGE_AC_ADAPTIVE_SEEDS").as_deref() == Ok("1")
    {
        seed_options.max_iterations = seed_options.max_iterations.min(60);
    }
    let sol = solver.solve(&h, &seed_options)?;
    if sol.x.len() != h.n {
        return Err("invalid AC seed solution dimensions".into());
    }
    Ok(h.split(&sol).remove(0))
}

/// Solve against all thermal rows. No interval can be screened or
/// re-optimized independently after coupling.
pub fn solve(
    periods: Vec<AcInterval>,
    ramps: Vec<Ramp>,
    online: &[Vec<bool>],
) -> Result<Vec<(OpfSolution, Vec<reserves::Award>)>, AcOpfError> {
    solve_with_restoration(periods, ramps, online, false)
}

/// Optionally ask the backend to restore feasibility before optimization
/// when the independent AC starting points could not be computed.
pub fn solve_with_restoration(
    mut periods: Vec<AcInterval>,
    ramps: Vec<Ramp>,
    online: &[Vec<bool>],
    restore: bool,
) -> Result<Vec<(OpfSolution, Vec<reserves::Award>)>, AcOpfError> {
    let start = Instant::now();
    let first = periods.first().ok_or_else(|| error("empty AC horizon"))?;
    let solver = match &first.runtime.nlp_solver {
        Some(s) => s.clone(),
        None if matches!(
            std::env::var("SURGE_NLP_SOLVER")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "" | "auto" | "default"
        ) =>
        {
            std::sync::Arc::new(super::ipm::SurgeIpmNlpSolver::new())
        }
        None => try_default_ac_opf_nlp_solver().map_err(error)?,
    };
    let base = first.network.base_mva;
    for p in &mut periods {
        if p.network.base_mva != base {
            return Err(error("AC horizon requires a common power base"));
        }
        if p.options.optimize_svc || p.options.optimize_tcsc {
            p.network =
                expand_facts_selective(&p.network, p.options.optimize_svc, p.options.optimize_tcsc);
        } else if let std::borrow::Cow::Owned(net) = surge_ac::expand_facts(&p.network) {
            p.network = net;
        }
        p.network.canonicalize_runtime_identities();
        canonicalize_nearly_equal_generator_bounds(&mut p.network, 1e-9);
        p.network.validate().map_err(|e| error(e.to_string()))?;
    }
    let contexts: Vec<_> = periods
        .iter()
        .map(|p| AcOpfRunContext::from_runtime(&p.runtime))
        .collect();
    let models = periods
        .iter()
        .zip(&contexts)
        .map(|(p, c)| {
            AcOpfProblem::with_thermal_pricing(&p.network, &p.options, c, None, None, true)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut h = Horizon {
        restore,
        ..Default::default()
    };
    for model in &models {
        h.push(model);
    }
    let mut rows = Vec::new();
    for ramp in ramps {
        let t = ramp.period;
        if t >= models.len()
            || ramp.lower > ramp.upper
            || ramp.lower.is_nan()
            || ramp.upper.is_nan()
        {
            return Err(error("invalid AC ramp row"));
        }
        let mut terms = Vec::new();
        let start_k = t.saturating_sub(1);
        for (offset_k, model) in models[start_k..=t].iter().enumerate() {
            let k = start_k + offset_k;
            let m = &model.mapping;
            let offset = h.blocks[k].x.start;
            let sign = if k == t { 1. } else { -1. };
            match &ramp.power {
                Power::Generator(i) => {
                    if *i >= model.network.generators.len() {
                        return Err(error("invalid AC generator index"));
                    }
                    if let Some(j) = m.gen_indices.iter().position(|g| g == i) {
                        terms.push((offset + m.pg_var(j), sign));
                    }
                }
                Power::LoadBlocks(indices) => {
                    for i in indices {
                        let j = model
                            .dispatchable_load_indices
                            .iter()
                            .position(|l| l == i)
                            .ok_or_else(|| error("missing AC load block"))?;
                        terms.push((offset + m.dl_var(j), sign));
                    }
                }
            }
        }
        rows.push((
            t,
            Link {
                terms,
                lower: ramp.lower.max(-1e19),
                upper: ramp.upper.min(1e19),
            },
        ));
    }
    h.add_ramps(rows)?;
    let ramp_count = h.ramp_end;
    let native = solver
        .as_any()
        .is_some_and(|a| a.is::<super::ipm::SurgeIpmNlpSolver>());
    let recover = native && std::env::var("SURGE_AC_ADAPTIVE_SEEDS").as_deref() == Ok("1");
    // Paid reserves need a consistent initial allocation even when local
    // OPFs converged. Start from the coupled energy dispatch and clear
    // awards and shortages against its actual output before refinement.
    let staged = periods[0].options.project_ac_start
        || (recover
            && periods[0]
                .options
                .active_reserves
                .as_ref()
                .is_some_and(|m| !m.can_defer()));
    if staged {
        // The projected seed minimizes displacement, without pricing demand.
        // With flexible load a strong anchor can keep expensive blocks curtailed.
        // Use a $1/MWh marginal penalty at one pu of displacement, in the
        // same interval units as the bids. Keep the original stabilization
        // for fixed demand and other backends.
        let flexible = native
            && periods[0].options.project_ac_start
            && models.iter().any(|m| m.mapping.n_dl > 0);
        if flexible {
            h.anchor_intervals(base);
            if models.iter().any(|m| m.dt_hours != 1.) {
                h.anchor_hours = h
                    .blocks
                    .iter()
                    .zip(&models)
                    .flat_map(|(b, m)| std::iter::repeat_n(m.dt_hours, b.x.len()))
                    .collect();
            }
        } else {
            h.anchor_intervals(base * 100.);
        }
    }
    h.add_bids(&models.iter().collect::<Vec<_>>());
    let options = &periods[0].options;
    let mut opts = NlpOptions {
        tolerance: options.tolerance,
        max_iterations: if options.max_iterations == 0 {
            500
        } else {
            options.max_iterations
        },
        time_limit_secs: options.time_limit_secs,
        print_level: options.print_level,
        hessian_mode: if options.exact_hessian {
            HessianMode::Exact
        } else {
            HessianMode::LimitedMemory
        },
        warm_start: periods.iter().all(|p| p.runtime.warm_start.is_some()),
        nlp_scaling_method: options.nlp_scaling_method.clone(),
    };
    let mut attempts = 0;
    let mut elapsed = 0.;
    let max_iterations = opts.max_iterations;
    let trace = std::env::var("SURGE_AC_PROGRESS").as_deref() == Ok("1");
    let mut solve = |h: &Horizon<'_>,
                     phase: &str,
                     cap: u32,
                     optional: bool|
     -> Result<NlpSolution, AcOpfError> {
        opts.max_iterations = max_iterations.min(cap);
        if let Some(limit) = options.time_limit_secs.filter(|&v| v > 0.) {
            if elapsed >= limit {
                return Err(AcOpfError::NotConverged);
            }
            opts.time_limit_secs = Some(limit - elapsed);
        }
        // Use the same soft cutoff for a seed handoff and optional
        // improvement. The mandatory restoration keeps the solve budget.
        let refine_secs = refinement_remaining();
        if optional && let Some(left) = refine_secs {
            if trace {
                eprintln!("AC joint optional phase={phase} remaining={left:.2}s");
            }
            if left <= 0. {
                return Err(AcOpfError::NotConverged);
            }
            opts.time_limit_secs = Some(
                opts.time_limit_secs
                    .filter(|&t| t > 0.)
                    .map_or(left, |t| t.min(left)),
            );
        }
        tracing::info!(
            periods = periods.len(),
            variables = h.n,
            rows = h.n_constraints(),
            ramps = ramp_count,
            bids = h.bids.len(),
            reserve_columns = h.reserves.len(),
            "solving joint AC dispatch"
        );
        attempts += 1;
        if trace {
            eprintln!(
                "AC joint phase={phase} attempt={attempts} max_iter={}",
                opts.max_iterations
            );
        }
        let t = Instant::now();
        let sol = run_nlp_solver_with_policy(solver.as_ref(), || {
            if native
                && h.capture
                && !optional
                && !h.repair
                && let Some(left) = refine_secs
            {
                super::ipm::solve_seed(h, &opts, left)
            } else if native && optional && !h.repair {
                // Count crossover against the original iteration and
                // wall-clock limits, even when the phase has a lower cap.
                let extra = max_iterations.saturating_sub(opts.max_iterations).min(6);
                let demand: Vec<_> = h
                    .blocks
                    .iter()
                    .zip(&models)
                    .flat_map(|(b, model)| {
                        let m = &model.mapping;
                        [m.dl_var(0), m.dl_q_var(0)].map(|i| {
                            let j = b.x.start + i;
                            j..j + m.n_dl
                        })
                    })
                    .filter(|r| !r.is_empty())
                    .collect();
                super::ipm::solve_refinement(h, &opts, extra, &demand)
            } else {
                solver.solve(h, &opts)
            }
        })
        .map_err(error);
        elapsed += t.elapsed().as_secs_f64();
        let sol = sol?;
        if !sol.converged || sol.x.len() != h.n || sol.x.iter().any(|x| !x.is_finite()) {
            return Err(AcOpfError::NotConverged);
        }
        Ok(sol)
    };
    let mut projected = false;
    let mut full_budget = 90;
    let mut initial = |h: &mut Horizon<'_>,
                       phase: &str,
                       projected: &mut bool,
                       spin: Option<&reserves::Market>|
     -> Result<NlpSolution, AcOpfError> {
        let (n, links, jac) = (h.n, h.links.len(), h.jac.0.len());
        if let Some(market) = spin {
            // Price synchronized shortages during energy dispatch. Initialize
            // peaks from actual generation to avoid a large initial residual.
            let mut seed = h.initial_point();
            h.add_reserves(
                market,
                &models,
                online,
                reserves::Clearing::SpinSeed,
                Some(&mut seed),
            )?;
            h.start = Some(seed);
        }
        h.capture = recover;
        let cap = if !recover {
            max_iterations
        } else if phase == "full" {
            full_budget
        } else {
            90
        };
        let mut result = solve(h, phase, cap, false);
        h.capture = false;
        if spin.is_some() {
            // These provisional awards can always be cleared again with
            // shortage slacks. Repair only the physical dispatch, so peak
            // and award residuals cannot stall the feasibility projection.
            h.start = None;
            h.reserves.clear();
            h.links.truncate(links);
            h.jac.0.truncate(jac);
            h.jac.1.truncate(jac);
            h.n = n;
            if let Ok(sol) = &mut result {
                sol.x.truncate(n);
                sol.z_lower.truncate(n);
                sol.z_upper.truncate(n);
                sol.lambda.truncate(h.n_constraints());
            }
        }
        let Some(mut point) = h.restart.take() else {
            return result;
        };
        point.truncate(n);
        if result.is_ok() || !recover {
            return result;
        }
        h.start = Some(point);
        let weight = h.weight;
        let anchor = std::mem::take(&mut h.anchor);
        let diag = std::mem::take(&mut h.anchor_diag);
        let nnz = h.hess.0.len();
        h.anchor_intervals(1.);
        h.repair = true;
        // A failed physical projection can still be much closer than the
        // independent seeds. Keep its best point for the next NLP only.
        // The full solve still has to satisfy every row, including ramps.
        h.capture = phase != "full";
        // Finish the physical projection before introducing reserve
        // columns. Resetting duals just short of primal tolerance can
        // lose the benefit of the last few Newton steps.
        let mut repaired = solve(h, "repair", if h.capture { 120 } else { 90 }, false);
        if repaired.is_err()
            && h.capture
            && phase == "energy"
            && refinement_remaining().is_none_or(|left| left > 0.)
            && let Some(before) = h.recenter_projection(options.tolerance)
        {
            // Transfer iterations from the cold full solve. Keep both
            // the original total iteration allowance and wall deadline.
            if trace {
                eprintln!("AC joint recentering physical repair residual={before:.3e}");
            }
            full_budget -= 60;
            repaired = solve(h, "physical restart", 60, true);
            if repaired.is_err()
                && let Some(next) = h.restart.take()
                && h.physical_violation(&next) < before
            {
                h.restart.replace(Some(next));
            }
        }
        h.capture = false;
        h.repair = false;
        let best = h.restart.take();
        h.start = if repaired.is_err() && phase != "full" {
            best.or_else(|| h.start.take())
        } else {
            None
        };
        h.anchor = anchor;
        h.anchor_diag = diag;
        h.hess.0.truncate(nnz);
        h.hess.1.truncate(nnz);
        h.weight = weight;
        *projected |= repaired.is_ok();
        repaired
    };
    let mut candidate = None;
    if let Some(market) = &options.active_reserves {
        let first_row = h.links.len();
        // A projected start always receives a full reserve-aware
        // refinement. Seed its awards and exact cumulative shortfalls
        // from a joint energy point, including when offers have prices.
        if market.can_defer() || (recover && staged) {
            // Even zero-priced awards can leave costly shortages. Include
            // spin before fixing an energy dispatch with a large peak.
            if recover && market.peak_sensitive() {
                candidate = initial(&mut h, "energy+spin", &mut projected, Some(market)).ok();
            }
            if candidate.is_none() {
                candidate = initial(&mut h, "energy", &mut projected, None).ok();
            }
        }
        // A restored dispatch also receives economic refinement.
        // Initialize and price any remaining shortage before comparing costs.
        if projected
            && !staged
            && let Some(sol) = &candidate
        {
            h.start = Some(sol.x.clone());
            h.anchor_intervals(base * 100.);
            h.start = None;
        }
        let refine = staged || projected;
        // Rebuild the peak, awards and shortages at the recovered
        // dispatch. Never admit an unfinished projection as a candidate.
        let mut restart = if candidate.is_none() {
            h.start.take()
        } else {
            None
        };
        h.add_reserves(
            market,
            &models,
            online,
            reserves::Clearing::Full {
                refine: refine || restart.is_some(),
            },
            candidate.as_mut().map(|s| &mut s.x).or(restart.as_mut()),
        )?;
        if let Some(mut point) = restart {
            point.resize(h.n, 0.);
            h.start = Some(point);
            if trace {
                eprintln!("AC joint initialized full solve from recovered physical dispatch");
            }
        }
        if let Some(sol) = &mut candidate {
            // Check every new variable and row. Only a free extension
            // can finish a normal economic solve. A projected candidate
            // still goes through full economic refinement below, with
            // any shortfall charged to the baseline as well.
            sol.x.resize(h.n, 0.);
            let valid = h.valid_extension(&sol.x, first_row);
            let free = h.reserves.iter().all(|v| sol.x[v.index] * v.cost == 0.);
            if refine && trace {
                let cost: f64 = h.reserves.iter().map(|v| sol.x[v.index] * v.cost).sum();
                eprintln!("AC reserve extension valid={valid} cost={cost}");
            }
            if !valid || (!free && !refine) {
                if refine {
                    h.start = Some(std::mem::take(&mut sol.x));
                }
                candidate = None;
            }
        }
    }
    let mut sol = match candidate {
        Some(s) => s,
        None => initial(&mut h, "full", &mut projected, None)?,
    };
    h.settle_thermal(&models, &mut sol.x);
    if h.weight > 0. || projected {
        if native
            && h.anchor_hours.is_empty()
            && !h.reserves.is_empty()
            && models.iter().any(|m| m.dt_hours != 1.)
        {
            h.anchor_hours = h
                .blocks
                .iter()
                .zip(&models)
                .flat_map(|(b, m)| std::iter::repeat_n(m.dt_hours, b.x.len()))
                .collect();
        }
        let economic = h.refine_dispatch(
            &mut sol,
            native,
            trace,
            &models,
            options,
            |problem, phase, cap| solve(problem, phase, cap, true),
        );
        if trace {
            let cost = h.eval_objective(&sol.x);
            let reserve_cost: f64 = h.reserves.iter().map(|v| sol.x[v.index] * v.cost).sum();
            eprintln!(
                "AC joint finished economic={economic} cost={cost} reserve_cost={reserve_cost}"
            );
        }
    }
    if !options.branch_outages.is_empty() && options.thermal_limit_slack_penalty_per_mva > 0. {
        security::refine(&mut h, &models, &mut sol, options, trace, |h| {
            solve(h, "security", 60, true)
        });
    }
    let build = start.elapsed().as_secs_f64() - elapsed;
    for row in &h.links[..ramp_count] {
        let v = row.value(&sol.x);
        if v < row.lower - 1e-7 || v > row.upper + 1e-7 {
            return Err(error(format!(
                "joint AC ramp residual at {v} outside [{},{}]",
                row.lower, row.upper
            )));
        }
    }
    let n = periods.len() as f64;
    h.split(&sol)
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            let mut result = extract_ac_solution(
                &models[i],
                &periods[i].options,
                &contexts[i],
                solver.as_ref(),
                s,
                (build + elapsed) / n,
                AcOpfTimings {
                    nlp_build_secs: build / n,
                    nlp_solve_secs: elapsed / n,
                    nlp_attempts: attempts,
                    ..Default::default()
                },
            )?;
            let awards = options
                .active_reserves
                .as_ref()
                .map(|m| h.clear_reserves(i, &sol.x, m, base, &mut result))
                .unwrap_or_default();
            Ok((result, awards))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{branch_overload, convex_segments};

    #[test]
    fn joint_thermal_epigraph_is_priced_once_and_tightened_after_repair() {
        use super::*;
        use surge_network::network::{Branch, Bus, BusType, Generator};
        let mut net = Network::new("thermal");
        net.base_mva = 100.;
        net.buses.push(Bus::new(1, BusType::Slack, 138.));
        net.buses.push(Bus::new(2, BusType::PQ, 138.));
        let mut gen1 = Generator::new(1, 0., 1.);
        gen1.pmax = 200.;
        gen1.cost = Some(CostCurve::Polynomial {
            startup: 0.,
            shutdown: 0.,
            coeffs: vec![1., 0.],
        });
        net.generators.push(gen1);
        let mut br = Branch::new_line(1, 2, 0.01, 0.1, 0.);
        br.rating_a_mva = 10.;
        net.branches.push(br);
        let opts = AcOpfOptions {
            enforce_thermal_limits: true,
            thermal_limit_slack_penalty_per_mva: 5.,
            ..Default::default()
        };
        let model =
            AcOpfProblem::with_thermal_pricing(&net, &opts, &Default::default(), None, None, true)
                .unwrap();
        let m = &model.mapping;
        assert!(m.shared_thermal_slack());
        let k = m.thermal_slack_from_var(0);
        assert_eq!(k, m.thermal_slack_to_var(0));
        let mut x = model.initial_point();
        x[k] = 0.;
        let f = model.eval_objective(&x);
        x[k] = 0.3;
        let mut grad = vec![0.; x.len()];
        model.eval_gradient(&x, &mut grad);
        assert!((model.eval_objective(&x) - f - 150. * model.dt_hours).abs() < 1e-7);
        assert!((grad[k] - 500. * model.dt_hours).abs() < 1e-7);
        let models = [model];
        let mut h = Horizon::default();
        h.push(&models[0]);
        h.settle_thermal(&models, &mut x);
        assert!(x[k].abs() < 1e-8);
    }

    #[test]
    fn repaired_dispatch_counts_the_larger_terminal_overload_once() {
        assert_eq!(branch_overload((3., 4.), (-6., 8.), 4.), 6.);
        assert_eq!(branch_overload((-6., 8.), (3., 4.), 4.), 6.);
        assert_eq!(branch_overload((0., 3.), (3., 4.), 5.), 0.);
    }

    #[test]
    fn clipped_bid_discards_roundoff_but_preserves_true_kinks() {
        let bid = [
            (0., 0.),
            (40., 400.),
            (96.11999989, 2083.5999967),
            (96.11999989000003, 2083.599996700001),
        ];
        let segments = convex_segments(&bid).unwrap();
        assert_eq!(segments.len(), 2);
        assert!((segments[1].0 - 30.).abs() < 1e-8);
        assert!(convex_segments(&[(0., 0.), (1., 2.), (1., 3.)]).is_none());
        assert!(convex_segments(&[(0., 0.), (1., 2.), (2., 3.)]).is_none());
    }
}

#[test]
fn keep_affordable_ramp_rows_active_and_screen_wide_interfaces() {
    let mut h = Horizon {
        n: 10,
        m: 20,
        ramp_end: 6,
        jac: (vec![0; 36], vec![0; 36]),
        ..Default::default()
    };
    assert!(h.coupling_rows().is_empty());
    h.ramp_end = 7;
    assert_eq!(h.coupling_rows(), 20..27);
}

#[test]
fn residual_labels_distinguish_joint_constraints() {
    let horizon = Horizon {
        ramp_end: 2,
        bid_end: 5,
        ..Default::default()
    };
    assert_eq!(horizon.constraint_label(1), "ramp link=1");
    assert_eq!(horizon.constraint_label(2), "bid link=2");
    assert_eq!(horizon.constraint_label(5), "reserve link=5");
}

#[test]
fn economic_stabilization_matches_interval_prices_and_leaves_repair_unweighted() {
    let mut h = Horizon {
        n: 2,
        start: Some(vec![1., 1.]),
        anchor_hours: vec![0.25, 1.],
        ..Default::default()
    };
    h.anchor_intervals(4.);
    let x = [2., 2.];
    assert_eq!(h.eval_objective(&x), 2.5);
    h.continuation.set(Some(1.));
    let mut gradient = [0.; 2];
    let mut hessian = [0.; 2];
    assert_eq!(h.eval_objective(&x), 2.5);
    h.eval_gradient(&x, &mut gradient);
    h.eval_hessian(&x, 1., &[], &mut hessian);
    assert_eq!(gradient, [1., 4.]);
    assert_eq!(hessian, [1., 4.]);
    assert!(h.set_stabilization_fraction(0.));
    assert_eq!(h.eval_objective(&x), 0.);
    h.continuation.take();
    h.repair = true;
    assert_eq!(h.eval_objective(&x), 4.);
    h.eval_gradient(&x, &mut gradient);
    assert_eq!(gradient, [4., 4.]);
}

#[test]
fn seed_demand_displacement_is_invariant_to_bid_splitting() {
    for n in [1, 4, 1024] {
        let width = 0.5 / n as f64;
        let mut h = Horizon {
            n,
            seed: true,
            start: Some(vec![width; n]),
            ..Default::default()
        };
        h.anchor_intervals(1.);
        h.scale_seed_demand((0..n).map(|j| (j, width)));
        let x = vec![0.5 * width; n];
        assert_eq!(h.eval_objective(&x), 0.0625);
        let mut grad = vec![0.; n];
        h.eval_gradient(&x, &mut grad);
        assert_eq!(grad, vec![-0.5; n]);
        h.eval_hessian(&x, 1., &[], &mut grad);
        assert_eq!(grad, vec![1. / width; n]);
        h.seed = false;
        h.repair = true;
        assert_eq!(h.eval_objective(&x), 0.0625 * width);
    }
}

#[test]
fn projected_start_derivatives_and_removal() {
    let mut h = Horizon {
        n: 2,
        seed: true,
        start: Some(vec![1., 2.]),
        hess: (vec![0], vec![0]),
        ..Default::default()
    };
    h.anchor_intervals(4.);
    assert_eq!(h.hess, (vec![0, 1], vec![0, 1]));
    let x = [1.5, 1.];
    let mut grad = [0.; 2];
    h.eval_gradient(&x, &mut grad);
    assert_eq!(grad, [2., -4.]);
    assert_eq!(h.eval_objective(&x), 2.5);
    let mut v = [f64::NAN; 2];
    h.eval_hessian(&x, 3., &[], &mut v);
    assert_eq!(v, [12., 12.]);
    assert!(!h.set_stabilization_fraction(0.5));
    h.continuation.set(Some(1.));
    assert!(h.set_stabilization_fraction(0.5));
    for invalid in [1., -0.1, f64::NAN] {
        assert!(!h.set_stabilization_fraction(invalid));
    }
    grad.fill(0.);
    h.eval_gradient(&x, &mut grad);
    assert_eq!(grad, [1., -2.]);
    assert_eq!(h.eval_objective(&x), 1.25);
    h.eval_hessian(&x, 3., &[], &mut v);
    assert_eq!(v, [6., 6.]);
    assert!(h.set_stabilization_fraction(0.));
    assert_eq!(h.eval_objective(&x), 0.);
    h.eval_hessian(&x, 3., &[], &mut v);
    assert_eq!(v, [0., 0.]);
    h.continuation.take();
    h.seed = false;
    h.weight = 0.;
    h.eval_hessian(&x, 3., &[], &mut v);
    assert_eq!(v, [0., 0.]);
    assert_eq!(h.eval_objective(&x), 0.);
}

#[test]
fn recentered_repair_requires_improvement_on_all_physical_rows() {
    let mut h = Horizon {
        n: 2,
        start: Some(vec![0., 1.01]),
        repair: true,
        capture: true,
        links: vec![Link {
            terms: vec![(0, -1.), (1, 1.)],
            lower: -1.,
            upper: 1.,
        }],
        ..Default::default()
    };
    h.anchor_intervals(1.);
    h.save_restart_point(&[0., 1.005]);
    assert_eq!(h.recenter_projection(1e-8), None);
    h.save_restart_point(&[0., 1.0001]);
    let before = h.recenter_projection(1e-8).unwrap();
    assert!((before - 1e-4).abs() < 1e-12);
    assert_eq!(h.initial_point(), [0., 1.0001]);
    assert_eq!(h.anchor, [0., 1.0001]);
    assert!(h.restart.take().is_none());
    h.save_restart_point(&[0., 1.0002]);
    assert_eq!(h.recenter_projection(1e-8), None);
    assert!(h.physical_violation(&[f64::NAN, 0.]).is_infinite());
}

#[test]
fn projected_start_repair_is_separate_from_accepted_solution() {
    let mut h = Horizon {
        n: 2,
        start: Some(vec![1., 2.]),
        ..Default::default()
    };
    h.anchor_intervals(4.);
    h.save_restart_point(&[1.]);
    h.save_restart_point(&[1., f64::NAN]);
    assert!(h.restart.take().is_none());
    h.save_restart_point(&[0., 4.]);
    assert_eq!(h.initial_point(), vec![1., 2.]);
    h.start = h.restart.take();
    h.anchor_intervals(1.);
    h.repair = true;
    assert_eq!(h.hess.0, vec![0, 1]);
    assert_eq!(h.eval_objective(&[0., 4.]), 0.);
    assert_eq!(h.eval_objective(&[1., 4.]), 0.5);
    assert!(!h.allow_bound_relaxation());
    h.save_restart_point(&[1., 3.]);
    assert!(h.restart.take().is_none());
    h.repair = false;
    assert!(!h.preserve_restart_values());
    h.capture = true;
    assert!(h.preserve_restart_values());
    assert!(!h.feasibility_only());
    h.save_restart_point(&[1., 3.]);
    assert_eq!(h.restart.take(), Some(vec![1., 3.]));
    assert_eq!(h.initial_point(), vec![0., 4.]);
    assert!(h.restart_cost(&[1., 3.]).is_none());
}

#[test]
fn fixed_ramp_roundoff_does_not_mask_physical_infeasibility() {
    let check = |delta| {
        Horizon::default().add_ramps(vec![(
            1,
            Link {
                terms: vec![],
                lower: delta,
                upper: 1.,
            },
        )])
    };
    assert!(check(1.5e-10).is_ok());
    assert!(check(1e-6).is_err());
}
