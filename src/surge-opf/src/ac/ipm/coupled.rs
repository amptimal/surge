// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Native primal-dual IPM for a whole AC dispatch horizon.
//!
//! The single-period solver eliminates devices independently at each bus.
//! Ramps and reserve rows break that independence. Here the same parallel
//! indefinite factorization solves an augmented system with one multiplier
//! per row. Parallel demand blocks share a Newton column. Each ramp
//! stays a sparse row across two intervals, even for multi-block demand.

mod centering;

use std::time::Instant;

use super::bids;
use crate::nlp::{NlpOptions, NlpProblem, NlpSolution};

const INF: f64 = 1e19;
const INITIAL_PUSH: f64 = 0.01;

/// One side of a bound on x or g(x), represented as sign*(value-bound)=s.
struct Side {
    index: usize,
    sign: f64,
    bound: f64,
    s: f64,
    z: f64,
    ds: f64,
    dz: f64,
}
impl Side {
    fn residual(&self, v: &[f64]) -> f64 {
        self.sign * (v[self.index] - self.bound) - self.s
    }
}

// A near-feasible projection should not start by perturbing every
// active slack by a hundredth of a unit. Use the same neighborhood
// as ramp separation and initialize complementarity at the requested
// tolerance. Keep the wider interior for a cold or distant start.
fn initial_barrier(warm: bool, tol: f64, v: &[f64], lo: &[f64], hi: &[f64]) -> (f64, f64) {
    let near = tol.sqrt();
    if !warm || near >= INITIAL_PUSH {
        return (0.001, INITIAL_PUSH);
    }
    let residual = v.iter().enumerate().fold(0_f64, |worst, (i, &value)| {
        worst.max(lo[i] - value).max(value - hi[i])
    });
    if residual <= near {
        (tol, near)
    } else if residual < INITIAL_PUSH * (1. - f64::EPSILON.sqrt()) {
        // An intermediate point can be close enough that the default
        // interior push would dominate the ramp mismatch. Scale both
        // slack and dual initialization with the measured violation.
        (residual * residual, residual)
    } else {
        (0.001, INITIAL_PUSH)
    }
}

fn add_sides(
    sides: &mut Vec<Side>,
    i: usize,
    v: &[f64],
    lo: &[f64],
    hi: &[f64],
    mu: f64,
    push: f64,
) {
    for (sign, bound) in [(1., lo[i]), (-1., hi[i])] {
        if bound.abs() >= INF {
            continue;
        }
        let s = (sign * (v[i] - bound)).max(push);
        sides.push(Side {
            index: i,
            sign,
            bound,
            s,
            z: (mu / s).min(push),
            ds: 0.,
            dz: 0.,
        });
    }
}

// A late cost-reducing step may leave the local repair neighborhood.
// Retain one economic iterate that can use the small-barrier restart.
// This is a starting point only, subject to the usual full AC checks.
#[derive(Default)]
struct EconomicStart {
    cost: f64,
    x: Vec<f64>,
}
impl EconomicStart {
    fn consider(&mut self, x: &[f64], cost: f64, residual: f64, radius: f64) {
        if residual <= radius && cost.is_finite() && (self.x.is_empty() || cost < self.cost) {
            self.cost = cost;
            self.x.clear();
            self.x.extend_from_slice(x);
        }
    }
    // Leave enough of an optional solve for a separate projection.
    // Use measured iteration time so the reserve scales with the model.
    fn handoff(&self, elapsed: f64, limit: Option<f64>, iter: u32, initial_cost: f64) -> bool {
        !self.x.is_empty()
            && self.cost < initial_cost
            && iter > 0
            && limit.is_some_and(|s| {
                s.is_finite()
                    && s > 0.
                    && s - elapsed <= (elapsed / f64::from(iter) * 28.).min(0.4 * s)
            })
    }
    fn for_repair(&self, residual: f64, tol: f64) -> Option<&[f64]> {
        (residual > tol.sqrt() && !self.x.is_empty()).then_some(self.x.as_slice())
    }
}

// Separate purely diagonal curvature from the network Hessian. In a
// flexible-load horizon the anchor adds a diagonal entry even to an
// otherwise affine variable. Feeding that entry into the network sparsity
// pattern makes voltage inertia correction damp every dispatch step.
// Keep its exact numerical value in the barrier diagonal instead.
fn separate_diagonal(n: usize, hess: &mut Vec<usize>, rows: &[i32], cols: &[i32]) -> Vec<usize> {
    let mut coupled = vec![false; n];
    let mut seen = vec![false; n];
    for &k in hess.iter() {
        let (i, j) = (rows[k] as usize, cols[k] as usize);
        // Leave duplicate curvature triplets in the original accumulator
        // so that regularization is applied exactly once per column.
        if i != j || seen[i] {
            coupled[i] = true;
            coupled[j] = true;
        }
        seen[i] = true;
    }
    let mut diagonal = Vec::new();
    hess.retain(|&k| {
        if coupled[rows[k] as usize] {
            true
        } else {
            diagonal.push(k);
            false
        }
    });
    diagonal
}

fn norm(v: &[f64]) -> f64 {
    v.iter().fold(0.0_f64, |a, &b| {
        if b.is_finite() {
            a.max(b.abs())
        } else {
            f64::INFINITY
        }
    })
}

fn limit(a: f64, x: f64, dx: f64, tau: f64) -> f64 {
    if dx < 0. { a.min(-tau * x / dx) } else { a }
}

fn failure(msg: &str, iter: u32, pr: f64, du: f64, mu: f64) -> String {
    format!(
        "Surge-IPM joint {msg} at iteration {iter} (inf_pr={pr:.3e}, inf_du={du:.3e}, mu={mu:.3e})"
    )
}

pub(super) fn solve(p: &dyn NlpProblem, opt: &NlpOptions) -> Result<NlpSolution, String> {
    solve_refinement(p, opt, 0, &[])
}

pub(in crate::ac) fn solve_refinement(
    p: &dyn NlpProblem,
    opt: &NlpOptions,
    polish_budget: u32,
    demand: &[std::ops::Range<usize>],
) -> Result<NlpSolution, String> {
    solve_joint(p, opt, polish_budget, demand, None)
}

// Only the adaptive horizon caller can consume a failed economic solve
// as a starting point for a separately verified feasibility projection.
pub(in crate::ac) fn solve_seed(
    p: &dyn NlpProblem,
    opt: &NlpOptions,
    refine_secs: f64,
) -> Result<NlpSolution, String> {
    solve_joint(p, opt, 0, &[], Some(refine_secs))
}

// Clipping a single voltage after restoration can inject several pu
// of mismatch at adjacent buses. Keep the evaluated nonfixed values,
// and let the original bound rows participate in the next Newton step.
fn initialize_primal(x: &mut [f64], lo: &[f64], hi: &[f64], preserve: bool) {
    for (i, v) in x.iter_mut().enumerate() {
        if !preserve || lo[i] == hi[i] {
            *v = v.clamp(lo[i], hi[i]);
        }
    }
}

fn solve_joint(
    p: &dyn NlpProblem,
    opt: &NlpOptions,
    polish_budget: u32,
    demand: &[std::ops::Range<usize>],
    refine_secs: Option<f64>,
) -> Result<NlpSolution, String> {
    let clock = Instant::now();
    let expired = || {
        opt.time_limit_secs
            .is_some_and(|t| t > 0. && clock.elapsed().as_secs_f64() >= t)
    };
    let trace = opt.print_level > 0 || std::env::var("SURGE_AC_PROGRESS").as_deref() == Ok("1");
    let n = p.n_vars();
    let m = p.n_constraints();
    let dim = n + m;
    let tol = opt.tolerance;
    if n == 0 || !tol.is_finite() || tol <= 0. || !p.has_hessian() {
        return Err("Surge-IPM needs variables, a positive tolerance and an exact Hessian".into());
    }
    let (mut lo, mut hi) = p.var_bounds();
    let (gl, gu) = p.constraint_bounds();
    let mut v = p.initial_point();
    if lo.len() != n || hi.len() != n || gl.len() != m || gu.len() != m || v.len() != n {
        return Err("inconsistent joint NLP dimensions".into());
    }
    lo.extend(gl);
    hi.extend(gu);
    for i in 0..dim {
        if lo[i] > hi[i] || lo[i].is_nan() || hi[i].is_nan() || lo[i] >= INF || hi[i] <= -INF {
            return Err(format!("invalid joint bounds at index {i}"));
        }
    }
    initialize_primal(&mut v, &lo, &hi, p.preserve_restart_values());
    v.resize(dim, 0.);
    let (x, g) = v.split_at_mut(n);
    p.eval_constraints(x, g);
    if !norm(&v).is_finite() {
        return Err("nonfinite initial AC point".into());
    }
    let (jr, jc) = p.jacobian_structure();
    let (hr, hc) = p.hessian_structure();
    if jr.len() != jc.len() || hr.len() != hc.len() {
        return Err("invalid derivative triplets".into());
    }
    // Each inactive ramp would join two otherwise independent networks
    // during elimination. Generate these rows monotonically, leaving
    // their multipliers at zero until they enter the working set.
    let coupling = p.coupling_rows();
    if coupling.end > m || coupling.start > coupling.end {
        return Err("invalid coupling row range".into());
    }
    let mut pending = vec![false; m];
    for row in coupling.clone() {
        let i = n + row;
        pending[row] = v[i] > lo[i] + tol && v[i] < hi[i] - tol;
    }
    let mut jac = Vec::new();
    let mut hess = Vec::new();
    let mut active = vec![false; m];
    for (k, (&r, &c)) in jr.iter().zip(&jc).enumerate() {
        let (i, j) = (r as usize, c as usize);
        if i >= m || j >= n {
            return Err("invalid Jacobian index".into());
        }
        if lo[j] < hi[j] && (lo[n + i] > -INF || hi[n + i] < INF) {
            if pending[i] {
                continue;
            }
            jac.push((k, i, j));
            active[i] = true;
        }
    }
    for (k, (&r, &c)) in hr.iter().zip(&hc).enumerate() {
        let (i, j) = (r as usize, c as usize);
        if i >= n || j >= n {
            return Err("invalid Hessian index".into());
        }
        if lo[i] < hi[i] && lo[j] < hi[j] {
            hess.push(k);
        }
    }
    // A reserve extension starts from a solved dispatch. Avoid moving
    // every active bid block into the interior at once. The full bound
    // and row check still gives distant points the cold-start barrier.
    let continuation = p.set_stabilization_fraction(1.);
    // A seed reconstructed from a physical repair already includes
    // reserve awards and shortfalls. Check the extended rows before
    // selecting the smaller barrier, as for a projection itself.
    let warm = p.feasibility_only()
        || (refine_secs.is_some() && p.preserve_restart_values())
        || (continuation && !demand.is_empty());
    let (mu0, push) = initial_barrier(warm, tol, &v, &lo, &hi);
    let mut sides = Vec::new();
    let mut eq = Vec::new();
    let mut fixed = Vec::new();
    for i in 0..dim {
        if i < n && lo[i] == hi[i] {
            fixed.push(i);
            continue;
        }
        if i >= n && !active[i - n] {
            if v[i] < lo[i] - tol || v[i] > hi[i] + tol {
                return Err(format!("infeasible fixed {}", p.constraint_label(i - n)));
            }
            continue;
        }
        if lo[i] == hi[i] {
            eq.push(i);
            continue;
        }
        add_sides(&mut sides, i, &v, &lo, &hi, mu0, push);
    }
    let mut jval = vec![0.; jr.len()];
    let mut hval = vec![0.; hr.len()];
    let mut grad = vec![0.; n];
    p.eval_gradient(&v[..n], &mut grad);
    let scale = 1. / norm(&grad).max(1.);
    let mut lam = vec![0.; m];
    let mut rd = vec![0.; n];
    let mut diag = vec![0.; dim];
    let mut rhs = vec![0.; dim];
    let mut dv = vec![0.; dim];
    let mut trial = vec![0.; dim];
    if !demand.is_empty() {
        p.eval_jacobian(&v[..n], &mut jval);
    }
    let groups = bids::groups(demand, &lo, &hi, (&jr, &jc, &jval), (&hr, &hc));
    if trace && !groups.is_empty() {
        let savings: usize = groups.iter().map(|g| g.savings()).sum();
        eprintln!(
            "Surge-IPM demand groups={} removed={savings} primal={n}",
            groups.len()
        );
    }
    // Group eligibility still uses the complete Hessian above.
    let diagonal = if groups.is_empty() {
        Vec::new()
    } else {
        separate_diagonal(n, &mut hess, &hr, &hc)
    };
    let build = |jac: &[(usize, usize, usize)], groups| {
        bids::JointKkt::new(n, dim, jac, &hess, &hr, &hc, groups)
    };
    let mut kkt = build(&jac, groups)?;
    if trace && !coupling.is_empty() {
        eprintln!(
            "Surge-IPM coupled ramps={} initial={}",
            coupling.len(),
            coupling.clone().filter(|&i| active[i]).count()
        );
    }
    let mut reg = 0_f64;
    // Bound the centering parameter for the exact horizon. Near
    // degenerate bid kinks an almost-zero affine step would otherwise
    // keep asking for the same barrier indefinitely.
    let max_center = if p.allow_bound_relaxation() { 1. } else { 0.2 };
    let mut centering = centering::Monitor::default();
    let mut release = None;
    let mut released = false;
    let mut economic_start = EconomicStart::default();
    // The horizon provides the same unregularized cost throughout the
    // continuation. Fixed-demand cases need time for projection too.
    let start_cost = opt
        .time_limit_secs
        .filter(|&t| t > 0.)
        .and_then(|_| p.restart_cost(&v[..n]))
        .unwrap_or(f64::NEG_INFINITY);
    let mut best_pr = f64::INFINITY;
    let mut best = Vec::new();
    for iter in 0..=opt.max_iterations {
        if expired() {
            return Err("Surge-IPM joint time limit".into());
        }
        if let Some((start, span)) = release {
            let fraction = f64::from(span - (iter - start)) / f64::from(span);
            if !p.set_stabilization_fraction(fraction) {
                return Err("invalid objective transition".into());
            }
            if fraction == 0. {
                if trace {
                    eprintln!("Surge-IPM original objective iter={iter}");
                }
                released = true;
                release = None;
            }
        }
        let x = &v[..n];
        grad.fill(0.);
        p.eval_gradient(x, &mut grad);
        if iter > 0 || demand.is_empty() {
            p.eval_jacobian(x, &mut jval);
        }
        for j in 0..n {
            rd[j] = scale * grad[j];
        }
        if iter == 0 {
            // Initial duals on high-admittance thermal rows can swamp
            // even the largest scaled bid by orders of magnitude.
            // Normalize only the starting dual, preserving the model.
            let mut size = vec![1.0_f64; m];
            for &(k, i, _) in &jac {
                size[i] = size[i].max(jval[k].abs());
            }
            for s in &mut sides {
                if s.index >= n {
                    s.z = s.z.min(0.01 / size[s.index - n]);
                } else if !p.allow_bound_relaxation() {
                    // A priced shortage can be far from its lower bound.
                    // Use the scaled marginal penalty rather than mu/s
                    // alone to avoid unbounded affine predictors.
                    s.z = s.z.max(s.sign * scale * grad[s.index]);
                }
            }
        }
        let mut pr = 0_f64;
        let mut comp = 0_f64;
        let mut sum = 0.;
        for &i in &eq {
            pr = pr.max((v[i] - lo[i]).abs());
        }
        for s in &sides {
            if s.index >= n {
                lam[s.index - n] = 0.;
            }
        }
        diag.fill(0.);
        for s in &sides {
            let i = s.index;
            if i < n {
                rd[i] -= s.sign * s.z;
            } else {
                lam[i - n] -= s.sign * s.z;
            }
            pr = pr.max(s.residual(&v).abs());
            sum += s.s * s.z;
            comp = comp.max(s.s * s.z);
            diag[i] += s.z / s.s;
        }
        for &(k, i, j) in &jac {
            rd[j] += lam[i] * jval[k];
        }
        for &i in &fixed {
            rd[i] = 0.;
            diag[i] = 1.;
        }
        let du = norm(&rd);
        let mu = sum / (sides.len().max(1) as f64);
        if !du.is_finite() || !mu.is_finite() || !norm(&v).is_finite() {
            return Err(failure("nonfinite iterate", iter, pr, du, mu));
        }
        if trace && (iter % 10 == 0 || opt.print_level > 1) {
            eprintln!(
                "Surge-IPM joint iter={iter} elapsed={:.2}s inf_pr={pr:.3e} inf_du={du:.3e} mu={mu:.3e} reg={reg:.1e}",
                clock.elapsed().as_secs_f64()
            );
        }
        if trace
            && !p.allow_bound_relaxation()
            && iter % 20 == 0
            && pr > 1e-5
            && let Some((row, err)) = (0..m)
                .filter(|&i| active[i])
                .map(|i| (i, (lo[n + i] - v[n + i]).max(v[n + i] - hi[n + i])))
                .max_by(|a, b| a.1.total_cmp(&b.1))
            && err > 1e-5
        {
            eprintln!(
                "Surge-IPM joint worst={} violation={err:.3e}",
                p.constraint_label(row)
            );
        }
        let mut full_pr = pr;
        let mut added = 0;
        // Tighten once the active system approaches feasibility. In
        // particular this executes before *either* convergence path,
        // including a feasibility-only repair. Keep the same clock
        // and iteration budget across all symbolic rebuilds.
        let separate = pr <= tol.sqrt().max(tol) && iter < opt.max_iterations;
        let push = mu.sqrt().clamp(tol.min(1e-4), 0.01);
        for row in coupling.clone() {
            if !pending[row] {
                continue;
            }
            let i = n + row;
            let violation = (lo[i] - v[i]).max(v[i] - hi[i]);
            full_pr = full_pr.max(violation);
            if separate && violation > tol {
                pending[row] = false;
                active[row] = true;
                add_sides(&mut sides, i, &v, &lo, &hi, mu.max(0.05 * tol), push);
                added += 1;
            }
        }
        if full_pr < best_pr {
            best_pr = full_pr;
            best.clone_from(&v);
        }
        if added > 0 {
            if trace {
                eprintln!(
                    "Surge-IPM coupled iter={iter} added={added} ramps_active={}",
                    coupling.clone().filter(|&i| active[i]).count()
                );
            }
            // Rebuild in derivative order so labels, Jacobian entries
            // and duals stay indexed by the original horizon rows.
            jac.clear();
            for (k, (&r, &c)) in jr.iter().zip(&jc).enumerate() {
                let (i, j) = (r as usize, c as usize);
                if active[i] && lo[j] < hi[j] {
                    jac.push((k, i, j));
                }
            }
            kkt = build(&jac, kkt.into_groups())?;
            continue;
        }
        // A repair solves a feasibility problem, not the economic NLP.
        // The same unscaled row and bound tolerances apply in both modes.
        let restored = p.feasibility_only();
        if release.is_none() && full_pr <= tol && (restored || (du <= tol && comp <= tol)) {
            let mut zl = vec![0.; n];
            let mut zu = vec![0.; n];
            for s in &sides {
                if s.index < n {
                    if s.sign > 0. {
                        zl[s.index] = s.z / scale;
                    } else {
                        zu[s.index] = s.z / scale;
                    }
                }
            }
            for l in &mut lam {
                *l /= scale;
            }
            for (k, (&i, &j)) in jr.iter().zip(&jc).enumerate() {
                grad[j as usize] += jval[k] * lam[i as usize];
            }
            for &i in &fixed {
                zl[i] = grad[i].max(0.);
                zu[i] = (-grad[i]).max(0.);
            }
            let objective = p.eval_objective(x);
            if !objective.is_finite()
                || v.iter()
                    .enumerate()
                    .any(|(i, &a)| a < lo[i] - tol || a > hi[i] + tol)
            {
                return Err("invalid final joint point".into());
            }
            if trace {
                eprintln!(
                    "Surge-IPM joint solved iterations={iter} elapsed={:.3}s",
                    clock.elapsed().as_secs_f64()
                );
            }
            if restored {
                // Restoration multipliers are not economic prices.
                lam.fill(0.);
                zl.fill(0.);
                zu.fill(0.);
            }
            return Ok(NlpSolution {
                x: x.to_vec(),
                lambda: lam,
                z_lower: zl,
                z_upper: zu,
                objective,
                iterations: Some(iter),
                converged: true,
                trace: Some(surge_solution::NlpTrace {
                    n_vars: n as u32,
                    n_constraints: m as u32,
                    jac_nnz: jr.len() as u32,
                    hess_nnz: hr.len() as u32,
                    status_code: Some(if restored { 1 } else { 0 }),
                    status_label: Some(
                        if restored {
                            "Surge-IPM feasible restoration"
                        } else {
                            "Surge-IPM joint converged"
                        }
                        .into(),
                    ),
                    iterations: iter,
                    objective,
                    final_primal_inf: Some(full_pr),
                    final_dual_inf: Some(du),
                    final_mu: Some(mu),
                    converged: true,
                }),
            });
        }
        // A soft refinement cutoff must not interrupt the search for a
        // usable starting point. Once within the initial barrier push,
        // spend the remaining solve budget on full feasibility, including
        // screened ramps. Never report an unfinished iterate as a solution.
        if refine_secs.is_some_and(|s| clock.elapsed().as_secs_f64() >= s)
            && best_pr <= INITIAL_PUSH
            && !restored
        {
            if trace {
                eprintln!("Surge-IPM seed handoff iter={iter} residual={best_pr:.3e}");
            }
            p.save_restart_point(&best[..n]);
            return Err(failure("seed handoff", iter, pr, du, mu));
        }
        // The outer solve owns the shared deadline and will independently
        // recheck feasibility and cost after repair. Never return a partial
        // economic iterate as a converged solution.
        if start_cost.is_finite()
            && full_pr <= INITIAL_PUSH
            && let Some(cost) = p.restart_cost(&v[..n])
            && cost < start_cost
        {
            economic_start.consider(&v[..n], cost, full_pr, INITIAL_PUSH);
        }
        if !restored
            && economic_start.handoff(
                clock.elapsed().as_secs_f64(),
                opt.time_limit_secs,
                iter,
                start_cost,
            )
        {
            if trace {
                eprintln!(
                    "Surge-IPM economic handoff iter={iter} cost={} start={start_cost}",
                    economic_start.cost
                );
            }
            p.save_restart_point(&economic_start.x);
            return Err(failure("economic handoff", iter, pr, du, mu));
        }
        if iter == opt.max_iterations {
            // The last step can still be reducing cost after reaching
            // the smallest residual. Include all pending ramp violations
            // in the screen. Neither point is a converged solution.
            if let Some(point) = economic_start.for_repair(full_pr, tol).or_else(|| {
                (economic_start.cost < start_cost && !economic_start.x.is_empty())
                    .then_some(economic_start.x.as_slice())
            }) {
                if trace {
                    eprintln!(
                        "Surge-IPM restoring near-feasible economic point cost={}",
                        economic_start.cost
                    );
                }
                p.save_restart_point(point);
            } else if full_pr <= INITIAL_PUSH && full_pr > best_pr {
                p.save_restart_candidates(&best[..n], &v[..n]);
            } else {
                p.save_restart_point(&best[..n]);
            }
            if polish_budget > 0
                && (released || !continuation)
                && !restored
                // Crossover is local. Far from stationarity the inferred
                // bound set is unreliable even at tiny complementarity.
                && full_pr.max(du).max(comp) <= tol.sqrt()
                && !expired()
            {
                // Drop the large interior factors before assembling the
                // reduced system. The saved restart is still available
                // if the active set is wrong or its budget expires.
                drop(kkt);
                drop(sides);
                drop(jac);
                drop(best);
                drop(hess);
                drop((
                    jval, hval, hr, hc, jr, jc, diag, rd, dv, rhs, trial, grad, lo, hi,
                ));
                let start = super::polish::Start {
                    x: &v[..n],
                    lambda: &lam,
                    scale,
                    iterations: iter,
                    budget: polish_budget,
                    tolerance: tol,
                    trace,
                };
                match super::polish::solve(p, start, expired) {
                    Ok(solution) => return Ok(solution),
                    Err(reason) if trace => eprintln!("Surge-IPM polish stopped: {reason}"),
                    Err(_) => {}
                }
            }
            return Err(failure("iteration limit", iter, pr, du, mu));
        }
        // A long stabilized solve that is close to primal feasibility
        // but still far from stationarity can switch objectives without
        // losing its active ramps, barrier state, or symbolic factors.
        // Reserve at least a quarter of the budget for unanchored steps.
        let span = (opt.max_iterations / 6).max(1);
        if continuation
            && !released
            && release.is_none()
            && !restored
            && iter >= opt.max_iterations / 2
            && opt.max_iterations - iter >= span + (opt.max_iterations / 4).max(1)
            && full_pr <= tol.sqrt()
            && mu <= tol.sqrt()
            && du > tol.sqrt()
        {
            release = Some((iter, span));
            if trace {
                eprintln!("Surge-IPM releasing anchor iter={iter} span={span}");
            }
        }
        hval.fill(0.);
        p.eval_hessian(x, scale, &lam, &mut hval);
        // [H + Dx   J'] [dx]     [ -rd - cx ]
        // [J       -Dg] [dl]  =  [ -Dg cg   ]  (gL = gU uses target - g)
        // Dg is the inverse sum of z/s on this row's finite sides.
        for i in n..dim {
            diag[i] = if !active[i - n] {
                -1.
            } else if lo[i] == hi[i] {
                // Stabilize equality pivots before equilibration. The
                // inequality inverse barrier diagonal already supplies
                // a pivot. Shifting it breaks the eliminated slack step
                // as complementarity goes to zero.
                -1e-6
            } else {
                -1. / diag[i].max(1e-30)
            };
        }
        if !norm(&diag).is_finite() || !norm(&hval).is_finite() {
            return Err(failure("invalid KKT", iter, pr, du, mu));
        }
        // Keep a little damping on the local steps, using the last
        // successful network shift. Cap at 1% of the normalized objective
        // gradient so one badly conditioned voltage cannot freeze demand.
        let damping = 0.01 * reg.min(1.);
        for &k in &diagonal {
            diag[hr[k] as usize] += hval[k] + damping;
        }
        kkt.assemble(&diag, &jval, &hval, &jac, &hess);
        reg *= 0.2;
        if reg < 1e-9 {
            reg = 0.;
        }
        let mut local_shift = 0.;
        loop {
            if expired() {
                return Err("Surge-IPM joint time limit".into());
            }
            match kkt.factorize(reg) {
                bids::Factorization::Ready => break,
                bids::Factorization::Retry => (),
                bids::Factorization::Expand => {
                    // A nonpositive bid diagonal invalidates the Schur
                    // reduction. Test inertia in the original system at
                    // the same shift before asking for more regularization.
                    if trace {
                        eprintln!("Surge-IPM restoring full demand columns iter={iter}");
                    }
                    drop(kkt);
                    kkt = build(&jac, Vec::new())?;
                    kkt.assemble(&diag, &jval, &hval, &jac, &hess);
                    continue;
                }
            }
            reg = if reg == 0. { 1e-6 } else { reg * 10. };
            // A standalone diagonal can itself be nonconvex. Restore
            // full primal regularization if network shifts alone fail.
            if reg > 1. && !diagonal.is_empty() {
                for &k in &diagonal {
                    diag[hr[k] as usize] += reg - local_shift;
                }
                local_shift = reg;
                kkt.assemble(&diag, &jval, &hval, &jac, &hess);
            }
            if reg > 1e10 {
                p.save_restart_point(&best[..n]);
                return Err(failure("inertia correction failed", iter, pr, du, mu));
            }
        }
        let mut target = 0.;
        let mut correction = 0.;
        let mut ap = 1.;
        let mut ad = 1.;
        // Mehrotra affine predictor and second-order corrector share the factors.
        for correct in [false, true] {
            rhs.fill(0.);
            for i in 0..n {
                rhs[i] = -rd[i];
            }
            for &i in &eq {
                rhs[i] = lo[i] - v[i];
            }
            for s in &sides {
                let corr = if correct {
                    correction * s.ds * s.dz
                } else {
                    0.
                };
                let c = (target - corr - s.z * s.residual(&v)) / s.s - s.z;
                let i = s.index;
                rhs[i] += s.sign * c * if i < n { 1. } else { -diag[i] };
            }
            kkt.solve(&mut rhs);
            if !norm(&rhs).is_finite() {
                p.save_restart_point(&best[..n]);
                return Err(failure("singular system", iter, pr, du, mu));
            }
            dv[..n].copy_from_slice(&rhs[..n]);
            dv[n..].fill(0.);
            for &(k, i, j) in &jac {
                dv[n + i] += jval[k] * rhs[j];
            }
            let tau = if correct { 0.995 } else { 1. };
            ap = 1.;
            ad = 1.;
            for s in &mut sides {
                let corr = if correct {
                    correction * s.ds * s.dz
                } else {
                    0.
                };
                s.ds = s.sign * dv[s.index] + s.residual(&v);
                s.dz = (target - corr - s.z * s.ds) / s.s - s.z;
                ap = limit(ap, s.s, s.ds, tau);
                ad = limit(ad, s.z, s.dz, tau);
            }
            if !correct {
                // Take the complementarity product along the feasible
                // affine step. Unscaled predictors can be arbitrarily
                // large at the kink of a piecewise linear bid.
                correction = ap * ad;
                let aff = sides
                    .iter()
                    .map(|s| (s.s + ap * s.ds) * (s.z + ad * s.dz))
                    .sum::<f64>();
                // Avoid pushing complementary pairs below representable
                // precision while the stationarity equations settle.
                target = (mu * (aff / sum.max(1e-30)).clamp(0., 1.).powi(3).min(max_center))
                    .max((0.05 * mu).min(1e-5))
                    .max(0.05 * tol);
            }
        }
        // Reserve extra work for sustained stalls. Only long-running
        // reserve solves that switched to the original objective in
        // place have already demonstrated slow economic convergence.
        if centering.request(
            released && full_pr <= INITIAL_PUSH && du > tol.sqrt() && comp > tol,
            ap.min(ad),
        ) && !expired()
        {
            let mut step = centering::Direction {
                n,
                sides: &mut sides,
                rhs: &mut rhs,
                dv: &mut dv,
                jac: &jac,
                jval: &jval,
            };
            if let Some((primal, dual)) =
                step.improve((ap, ad), target, &mut kkt, &mut trial, &mut diag)
            {
                if trace {
                    eprintln!(
                        "Surge-IPM centering iter={iter} ap={ap:.3e}->{primal:.3e} ad={ad:.3e}->{dual:.3e}"
                    );
                }
                (ap, ad) = (primal, dual);
            } else if trace {
                eprintln!("Surge-IPM centering skipped iter={iter} ap={ap:.3e} ad={ad:.3e}");
            }
        }
        // Permit a bounded increase in nonlinear residuals on a
        // descending objective step. A strictly feasibility-only search
        // can stall near an active branch limit.
        let cost = p.eval_objective(&v[..n]);
        if released && !start_cost.is_finite() {
            economic_start.consider(&v[..n], cost, full_pr, tol.sqrt());
        }
        let current = scale * cost;
        let mut descent = scale * grad.iter().zip(&dv).map(|(a, b)| a * b).sum::<f64>();
        for s in &sides {
            descent -= target * s.ds / s.s;
        }
        let mut steps = 0;
        loop {
            for i in 0..n {
                trial[i] = v[i] + ap * dv[i];
            }
            let (xt, gt) = trial.split_at_mut(n);
            p.eval_constraints(xt, gt);
            let mut next = 0_f64;
            for &i in &eq {
                next = next.max((trial[i] - lo[i]).abs());
            }
            for s in &sides {
                let gap = s.sign * (trial[s.index] - s.bound);
                let predicted = s.s + ap * s.ds;
                if s.index < n || gap < 0.5 * predicted || gap > 2. * predicted {
                    next = next.max((gap - predicted).abs());
                }
            }
            if next <= (1. - 0.01 * ap) * pr + 0.1 * mu.max(tol) {
                break;
            }
            if descent < 0. && next <= (5. * pr).clamp(1e-4, 0.25) {
                let delta = scale * p.eval_objective(&trial[..n])
                    - current
                    - target * sides.iter().map(|s| (ap * s.ds / s.s).ln_1p()).sum::<f64>();
                if delta <= 1e-4 * ap * descent {
                    break;
                }
            }
            steps += 1;
            if steps > 32 {
                p.save_restart_point(&best[..n]);
                return Err(failure("line search failed", iter, pr, du, mu));
            }
            ap *= 0.5;
        }
        std::mem::swap(&mut v, &mut trial);
        for &i in &eq {
            lam[i - n] += ad * rhs[i];
        }
        for s in &mut sides {
            s.s = (s.s + ap * s.ds).max(1e-30);
            // Recenter interior nonlinear inequalities on their true
            // margin when it stays within a factor two of the linear step.
            // Never project a violated constraint into feasibility.
            let gap = s.sign * (v[s.index] - s.bound);
            if s.index >= n && gap >= 0.5 * s.s && gap <= 2. * s.s {
                s.s = gap;
            }
            s.z = (s.z + ad * s.dz).max(1e-30);
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn near_repair_preserves_active_slacks_but_checks_the_whole_horizon() {
        let start = |repair, row| initial_barrier(repair, 1e-8, &[0., row], &[0., -2.], &[1., 2.]);
        assert_eq!(start(true, 2.00001), (1e-8, 1e-4));
        let (mu, push) = start(true, 2.001);
        assert!((push - 0.001).abs() < 1e-12 && (mu - 1e-6).abs() < 1e-12);
        assert_eq!(start(true, 2.01), (0.001, INITIAL_PUSH));
        assert_eq!(start(false, 2.), (0.001, INITIAL_PUSH));
    }
    #[test]
    fn economic_handoff_needs_a_cheaper_near_feasible_point_and_a_deadline() {
        let mut s = EconomicStart::default();
        assert!(!s.handoff(95., Some(100.), 50, 10.));
        s.consider(&[4.], 8., 0.5, 1e-4);
        assert!(!s.handoff(95., Some(100.), 50, 10.));
        s.consider(&[5.], 9., 1e-6, 1e-4);
        assert!(!s.handoff(90., None, 50, 10.));
        assert!(!s.handoff(90., Some(100.), 50, 9.));
        assert!(!s.handoff(59., Some(100.), 10, 10.));
        assert!(s.handoff(80., Some(100.), 100, 10.));
        assert!(!s.handoff(90., Some(100.), 300, 10.));
        assert!(s.handoff(90., Some(100.), 50, 10.));
    }
    #[test]
    fn isolated_curvature_preserves_all_network_terms_and_duplicate_entries() {
        let rows = [0, 1, 1, 2, 3, 3, 4];
        let cols = [0, 0, 1, 2, 3, 3, 4];
        let mut live = vec![0, 1, 2, 3, 4, 5]; // column four fixed
        let isolated = separate_diagonal(5, &mut live, &rows, &cols);
        assert_eq!(live, [0, 1, 2, 4, 5]);
        assert_eq!(isolated, [3]);
    }

    #[test]
    fn economic_checkpoint_is_only_for_a_distant_final_iterate() {
        let mut start = EconomicStart::default();
        let tol: f64 = 1e-8;
        start.consider(&[0.], 1., 1e-3, tol.sqrt());
        assert!(start.for_repair(1e-3, tol).is_none());
        start.consider(&[1.], 10., 1e-6, tol.sqrt());
        start.consider(&[2.], 8., 1e-5, tol.sqrt());
        start.consider(&[3.], 9., 1e-7, tol.sqrt());
        start.consider(&[4.], 6., 1e-3, tol.sqrt());
        start.consider(&[5.], f64::NAN, 1e-5, tol.sqrt());
        assert_eq!(start.for_repair(1e-3, tol), Some(&[2.][..]));
        assert!(start.for_repair(1e-5, tol).is_none());
    }

    struct Ramp([f64; 2], bool);
    impl NlpProblem for Ramp {
        fn feasibility_only(&self) -> bool {
            self.1
        }
        fn n_vars(&self) -> usize {
            2
        }
        fn coupling_rows(&self) -> std::ops::Range<usize> {
            0..1
        }
        fn n_constraints(&self) -> usize {
            1
        }
        fn var_bounds(&self) -> (Vec<f64>, Vec<f64>) {
            (vec![0.; 2], vec![10.; 2])
        }
        fn constraint_bounds(&self) -> (Vec<f64>, Vec<f64>) {
            (vec![-2.], vec![2.])
        }
        fn initial_point(&self) -> Vec<f64> {
            self.0.to_vec()
        }
        fn eval_objective(&self, x: &[f64]) -> f64 {
            0.5 * (x[0].powi(2) + (x[1] - 10.).powi(2))
        }
        fn eval_gradient(&self, x: &[f64], d: &mut [f64]) {
            d.copy_from_slice(&[x[0], x[1] - 10.]);
        }
        fn eval_constraints(&self, x: &[f64], g: &mut [f64]) {
            g[0] = x[1] - x[0];
        }
        fn jacobian_structure(&self) -> (Vec<i32>, Vec<i32>) {
            (vec![0, 0], vec![0, 1])
        }
        fn eval_jacobian(&self, _: &[f64], v: &mut [f64]) {
            v.copy_from_slice(&[-1., 1.]);
        }
        fn has_hessian(&self) -> bool {
            true
        }
        fn hessian_structure(&self) -> (Vec<i32>, Vec<i32>) {
            (vec![0, 1], vec![0, 1])
        }
        fn eval_hessian(&self, _: &[f64], scale: f64, _: &[f64], v: &mut [f64]) {
            v.fill(scale);
        }
    }
    #[test]
    fn active_set_releases_bounds_and_rechecks_inactive_ramps() {
        use crate::ac::ipm::polish::{self, Start};
        let p = Ramp([0., 1.], false);
        let start = |budget| Start {
            x: &p.0,
            lambda: &[0.],
            scale: 0.5,
            iterations: 7,
            budget,
            tolerance: 1e-9,
            trace: false,
        };
        assert!(polish::solve(&p, start(1), || false).is_err());
        let s = polish::solve(&p, start(6), || false).unwrap();
        assert!((s.x[0] - 4.).abs() < 1e-8 && (s.x[1] - 6.).abs() < 1e-8);
        assert!((s.lambda[0] - 4.).abs() < 1e-8);
        assert!(s.iterations.unwrap() <= 13);
    }
    #[test]
    fn active_set_timeout_or_bad_input_never_certifies_dispatch() {
        use crate::ac::ipm::polish::{self, Start};
        let p = Ramp([4., 6.], false);
        for (l, deadline) in [(4., true), (f64::NAN, false)] {
            let start = Start {
                x: &p.0,
                lambda: &[l],
                scale: 1.,
                iterations: 0,
                budget: 6,
                tolerance: 1e-9,
                trace: false,
            };
            assert!(polish::solve(&p, start, || deadline).is_err());
        }
    }
    #[test]
    fn near_limit_crossover_obeys_remaining_budget_and_prices_the_ramp() {
        let p = Ramp([5., 5.], false);
        let mut opts = NlpOptions {
            tolerance: 1e-9,
            ..Default::default()
        };
        let full = solve(&p, &opts).unwrap();
        opts.max_iterations = full.iterations.unwrap() - 1;
        assert!(solve(&p, &opts).is_err());
        let sol = solve_refinement(&p, &opts, 6, &[]).unwrap();
        assert!(sol.iterations.unwrap() <= opts.max_iterations + 6);
        assert_eq!(
            sol.trace.unwrap().status_label.as_deref(),
            Some("Surge-IPM active set converged")
        );
        assert!((sol.lambda[0] - 4.).abs() < 1e-8);
        assert!((sol.x[1] - sol.x[0] - 2.).abs() <= opts.tolerance);
    }

    #[test]
    fn coupling_moves_early_output_and_prices_the_binding_ramp() {
        let options = NlpOptions {
            tolerance: 1e-9,
            ..Default::default()
        };
        let sol = solve(&Ramp([0., 10.], false), &options).unwrap();
        assert!((sol.x[0] - 4.).abs() < 1e-7 && (sol.x[1] - 6.).abs() < 1e-7);
        assert!((sol.lambda[0] - 4.).abs() < 1e-7);
        assert!((sol.objective - 16.).abs() < 1e-7);
    }
    #[test]
    fn initially_slack_ramp_is_added_and_moves_both_periods() {
        let opt = NlpOptions {
            tolerance: 1e-9,
            ..Default::default()
        };
        let s = solve(&Ramp([5., 5.], false), &opt).unwrap();
        assert!((s.x[0] - 4.).abs() < 1e-7 && (s.x[1] - 6.).abs() < 1e-7);
        assert!((s.lambda[0] - 4.).abs() < 1e-7);
        assert!(s.x[1] - s.x[0] <= 2. + opt.tolerance);
    }
    #[test]
    fn full_restart_keeps_voltage_differences_but_resets_fixed_columns() {
        let mut x = [1.101, 1.099, 2.];
        let lo = [0.9, 0.9, 1.];
        let hi = [1.1, 1.1, 1.];
        initialize_primal(&mut x, &lo, &hi, true);
        assert_eq!(x, [1.101, 1.099, 1.]);
        initialize_primal(&mut x, &lo, &hi, false);
        assert_eq!(x, [1.1, 1.099, 1.]);
    }

    #[test]
    fn restoration_enforces_bounds_and_ramps_from_an_infeasible_restart() {
        let options = NlpOptions {
            tolerance: 1e-8,
            ..Default::default()
        };
        let sol = solve(&Ramp([-0.01, 10.01], true), &options).unwrap();
        assert!(sol.x.iter().all(|&v| (0.0..=10.).contains(&v)));
        assert!((sol.x[1] - sol.x[0]).abs() <= 2. + options.tolerance);
    }
    #[test]
    fn expired_refinement_only_hands_off_near_feasible_joint_seeds() {
        let options = NlpOptions {
            max_iterations: 0,
            ..Default::default()
        };
        let message = |x| solve_seed(&Ramp(x, false), &options, 0.).unwrap_err();
        assert!(message([0., 10.]).contains("iteration limit"));
        assert!(message([4., 6.]).contains("seed handoff"));
        assert!(
            solve_seed(&Ramp([4., 6.], false), &options, 60.)
                .unwrap_err()
                .contains("iteration limit")
        );
    }

    #[test]
    fn iteration_limit_never_returns_an_infeasible_schedule() {
        let options = NlpOptions {
            max_iterations: 0,
            ..Default::default()
        };
        assert!(
            solve(&Ramp([0., 10.], false), &options)
                .unwrap_err()
                .contains("iteration limit")
        );
    }
}
