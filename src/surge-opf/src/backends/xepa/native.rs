// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Direct Rust integration with `xepa-bindings` (enabled via the optional
//! `xepa` Cargo feature). Passes typed `StructureHints` and holds persistent
//! `XepaLpSession` / `XepaMipSession` handles without C-ABI pointer marshaling.

use std::sync::Mutex;
use std::time::Instant;

use xepa_bindings::{
    CommitmentHint as XepaCommitmentHint, CommitmentRole as XepaCommitmentRole, CscMatrix,
    Integrality, ObjSense, SparseHessian, Status, StructureHints as XepaStructureHints,
    XepaLpSession, XepaMipSession, XepaModel, XepaOptions, XepaSolution,
};

use super::{Hessian, hessian, repair, solver_bounds, start, use_barrier};
use crate::backends::{
    CommitmentRole, LpOptions, LpResult, LpSolveStatus, MipProgressMonitor, MipTerminationReason,
    MipTrace, SparseProblem, StructureHints, VariableDomain,
};

pub(super) struct NativeBackend {
    threads: usize,
    reuse_lp: bool,
    reuse_mip: bool,
    linear: Mutex<Option<XepaLpSession>>,
    security: Mutex<Option<XepaMipSession>>,
    prior_mip: Mutex<Option<(SparseProblem, Vec<f64>)>>,
}

impl std::fmt::Debug for NativeBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NativeBackend")
            .field("threads", &self.threads)
            .field("reuse_lp", &self.reuse_lp)
            .field("reuse_mip", &self.reuse_mip)
            .finish()
    }
}

fn to_xepa_model(p: &SparseProblem) -> Result<XepaModel, String> {
    let (n, m) = (p.n_col, p.n_row);
    let col_ptrs: Vec<usize> = p.a_start.iter().map(|&v| v as usize).collect();
    let row_indices: Vec<usize> = p.a_index.iter().map(|&v| v as usize).collect();
    let a_matrix = CscMatrix::from_raw(col_ptrs, row_indices, p.a_value.clone(), m, n);
    let integrality = match &p.integrality {
        Some(doms) => doms
            .iter()
            .map(|d| match d {
                VariableDomain::Continuous => Integrality::Continuous,
                VariableDomain::Integer => Integrality::Integer,
                VariableDomain::Binary => Integrality::Binary,
            })
            .collect(),
        None => vec![Integrality::Continuous; n],
    };
    let model = XepaModel {
        name: String::new(),
        num_cols: n,
        num_rows: m,
        a_matrix,
        cost: p.col_cost.clone(),
        col_lower: solver_bounds(&p.col_lower, false).into_owned(),
        col_upper: solver_bounds(&p.col_upper, true).into_owned(),
        row_lower: solver_bounds(&p.row_lower, false).into_owned(),
        row_upper: solver_bounds(&p.row_upper, true).into_owned(),
        offset: 0.0,
        sense: ObjSense::Minimize,
        integrality,
        col_names: p.col_names.clone().unwrap_or_default(),
        row_names: p.row_names.clone().unwrap_or_default(),
    };
    model.validate()?;
    Ok(model)
}

fn to_xepa_hints(hints: &StructureHints) -> XepaStructureHints {
    let mut out = XepaStructureHints::default();
    for (&col, h) in &hints.temporal {
        let role = match h.role {
            CommitmentRole::State => XepaCommitmentRole::State,
            CommitmentRole::Start => XepaCommitmentRole::Start,
            CommitmentRole::Stop => XepaCommitmentRole::Stop,
            CommitmentRole::Dispatch => XepaCommitmentRole::Dispatch,
            CommitmentRole::Reserve => XepaCommitmentRole::Reserve,
        };
        if role == XepaCommitmentRole::State {
            out.commitment.insert(col, (h.unit, h.bus, h.zone));
        }
        out.temporal.insert(
            col,
            XepaCommitmentHint {
                unit: h.unit,
                period: h.period,
                role,
                bus: h.bus,
                zone: h.zone,
                initial_on: h.initial_on,
            },
        );
    }
    out
}

impl NativeBackend {
    pub(super) fn new(threads: usize, reuse_lp: bool, reuse_mip: bool) -> Self {
        Self {
            threads,
            reuse_lp,
            reuse_mip,
            linear: Mutex::new(None),
            security: Mutex::new(None),
            prior_mip: Mutex::new(None),
        }
    }

    fn polish_repaired(&self, p: &SparseProblem, x: &[f64], seconds: f64) -> Option<Vec<f64>> {
        if seconds < 10.0 {
            return None;
        }
        let (sub, selected) = repair::build_restricted_redispatch(p, x)?;
        let model = to_xepa_model(&sub).ok()?;
        let budget = (0.05 * seconds).min(3.0);
        let opts = XepaOptions {
            seconds: budget,
            threads: self.threads,
            tolerance: 1e-8,
            ..Default::default()
        };
        let sol = xepa_bindings::solve(model, opts, None, None).ok()?;
        if sol.status != Status::Optimal {
            return None;
        }
        repair::lift_polished(p, x, &selected, &sol.x)
    }

    pub(super) fn solve(&self, p: &SparseProblem, o: &LpOptions) -> Result<LpResult, String> {
        let (n, m) = (p.n_col, p.n_row);
        if n > i32::MAX as usize
            || m > i32::MAX as usize
            || p.a_value.len() != p.a_index.len()
            || p.a_start.len() != n + 1
            || [p.col_cost.len(), p.col_lower.len(), p.col_upper.len()] != [n; 3]
            || p.row_lower.len() != m
            || p.row_upper.len() != m
            || p.integrality.as_ref().is_some_and(|v| v.len() != n)
        {
            return Err("invalid Xepa model dimensions".into());
        }
        let q = hessian(p)?;
        let mip = p
            .integrality
            .as_ref()
            .is_some_and(|v| v.iter().any(|&d| d != VariableDomain::Continuous));
        if q.is_some() && (o.primal_start.is_some() || (mip && o.mip_gap_schedule.is_some())) {
            return Err("Xepa quadratic solves do not support starts or scheduled gaps".into());
        }
        let mut monitor = o
            .mip_gap_schedule
            .clone()
            .filter(|_| mip)
            .map(MipProgressMonitor::new);
        let mut gap = o.mip_rel_gap.unwrap_or(1e-4);
        if let Some(s) = &o.mip_gap_schedule {
            let floor = if s.target_at(0.0).is_some() {
                s.min_gap()
            } else {
                0.0
            };
            gap = o.mip_rel_gap.map_or(floor, |v| v.min(floor));
        }

        let explicit_seed = o.primal_start.as_ref().map(|x| start(p, x)).transpose()?;
        let seconds = o.time_limit_secs.unwrap_or(86400.0);
        let barrier = use_barrier(o.algorithm, m);
        let require_basis = !(barrier
            && !mip
            && q.is_none()
            && std::env::var("SURGE_XEPA_CROSSOVER").as_deref() != Ok("1"));
        let opts = XepaOptions {
            seconds,
            tolerance: o.tolerance,
            gap,
            threads: self.threads,
            barrier,
            require_basis,
        };

        // Surge-owned security-round repair and optional restricted redispatch
        // when reusing MIP sessions across expanding snapshots.
        let mut repaired_seed: Option<Vec<f64>> = None;
        if mip
            && q.is_none()
            && self.reuse_mip
            && let Some(mut candidate) =
                repair::take_proposal(&self.prior_mip, p, explicit_seed.is_some())?
        {
            if monitor.is_none()
                && p.a_value.len() > p.n_row.saturating_mul(12)
                && let Some(polished) = self.polish_repaired(p, &candidate, seconds)
            {
                candidate = polished;
            }
            repaired_seed = Some(candidate);
        }
        let effective_seed = explicit_seed.as_deref().or(repaired_seed.as_deref());

        let model = to_xepa_model(p)?;
        let hints = o.structure_hints.as_ref().map(to_xepa_hints);
        let now = Instant::now();

        let sol: XepaSolution = match q {
            Some(Hessian::Diagonal(d)) => {
                if mip {
                    xepa_bindings::quadratic::solve_mixed_diagonal(model, &d, opts)?
                } else {
                    xepa_bindings::quadratic::solve_diagonal(model, &d, opts)?
                }
            }
            Some(Hessian::Sparse { ptr, index, value }) => {
                let q_mat = CscMatrix::from_raw(
                    ptr.iter().map(|&v| v as usize).collect(),
                    index.iter().map(|&v| v as usize).collect(),
                    value.to_vec(),
                    n,
                    n,
                );
                let h = SparseHessian::from_upper(&q_mat)?;
                if mip {
                    xepa_bindings::quadratic::solve_mixed_sparse(model, &h, opts)?
                } else {
                    xepa_bindings::quadratic::solve_sparse(model, &h, opts)?
                }
            }
            None if mip => {
                let has_monitor = monitor.is_some();
                let mut tick_cb = |t: f64, cost: f64, bound: f64| {
                    monitor.as_mut().is_some_and(|mon| mon.tick(t, cost, bound))
                };
                let cb: Option<&mut dyn FnMut(f64, f64, f64) -> bool> = if has_monitor {
                    Some(&mut tick_cb)
                } else {
                    None
                };
                if self.reuse_mip {
                    let existing = self
                        .security
                        .lock()
                        .map_err(|_| "Xepa MIP lock poisoned")?
                        .take();
                    let mut session = if let Some(mut s) = existing {
                        s.reload(model)?;
                        s
                    } else {
                        XepaMipSession::new(model)?
                    };
                    if let Some(h) = hints {
                        session.set_hints(h);
                    }
                    let res = session.solve_commitment(opts, effective_seed, cb)?;
                    if matches!(res.status, Status::Optimal | Status::Feasible) {
                        let mut slot =
                            self.security.lock().map_err(|_| "Xepa MIP lock poisoned")?;
                        if slot.is_none() {
                            *slot = Some(session);
                        }
                        if res.x.len() == p.n_col {
                            *self
                                .prior_mip
                                .lock()
                                .map_err(|_| "Xepa prior MIP lock poisoned")? =
                                Some((p.clone(), res.x.clone()));
                        }
                    }
                    res
                } else if let Some(h) = hints {
                    let mut session = XepaMipSession::new(model)?;
                    session.set_hints(h);
                    session.solve_commitment(opts, effective_seed, cb)?
                } else {
                    xepa_bindings::solve_commitment(model, opts, effective_seed, cb)?
                }
            }
            None => {
                if self.reuse_lp && effective_seed.is_none() {
                    let existing = self
                        .linear
                        .lock()
                        .map_err(|_| "Xepa LP lock poisoned")?
                        .take();
                    let mut session = if let Some(mut s) = existing {
                        s.reload(model)?;
                        s
                    } else {
                        XepaLpSession::new(model)?
                    };
                    let res = session.solve(opts)?;
                    if res.status == Status::Optimal {
                        let mut slot = self.linear.lock().map_err(|_| "Xepa LP lock poisoned")?;
                        if slot.is_none() {
                            *slot = Some(session);
                        }
                    }
                    res
                } else {
                    xepa_bindings::solve(model, opts, effective_seed, None)?
                }
            }
        };

        let elapsed = now.elapsed().as_secs_f64();
        let status = match sol.status {
            Status::Optimal => LpSolveStatus::Optimal,
            Status::Feasible => LpSolveStatus::SubOptimal,
            Status::Infeasible => LpSolveStatus::Infeasible,
            Status::Unbounded => LpSolveStatus::Unbounded,
            Status::Limit => {
                LpSolveStatus::SolverError("Xepa time or iteration limit without incumbent".into())
            }
            Status::Unresolved => return Err("Xepa failed to certify a result".into()),
        };

        let mut x = sol.x;
        if x.len() != n {
            x.resize(n, 0.0);
        }
        let mut row_dual = sol.row_dual;
        let mut col_dual = sol.col_dual;
        if mip {
            row_dual.clear();
            row_dual.resize(m, 0.0);
            col_dual.clear();
            col_dual.resize(n, 0.0);
        } else {
            if row_dual.len() != m {
                row_dual.resize(m, 0.0);
            }
            if col_dual.len() != n {
                col_dual.resize(n, 0.0);
            }
            for price in &mut row_dual {
                *price = -*price;
            }
        }

        let mip_trace = mip.then(|| {
            let gap_val = (sol.objective.is_finite() && sol.bound.is_finite())
                .then(|| MipProgressMonitor::relative_gap(sol.objective, sol.bound));
            let reason = match sol.status {
                Status::Optimal => MipTerminationReason::Optimal,
                Status::Infeasible => MipTerminationReason::Infeasible,
                _ if monitor
                    .as_ref()
                    .is_some_and(MipProgressMonitor::has_terminated) =>
                {
                    MipTerminationReason::ScheduleGap
                }
                Status::Limit => MipTerminationReason::TimeLimit,
                _ => MipTerminationReason::Other,
            };
            let mut trace = if let Some(mon) = monitor {
                mon.into_trace(o.time_limit_secs, reason, elapsed, gap_val)
            } else {
                MipTrace {
                    schedule: None,
                    time_limit_secs: o.time_limit_secs,
                    final_gap: gap_val,
                    final_time_secs: elapsed,
                    terminated_by: reason,
                    events: vec![],
                    n_vars: None,
                    n_bin_vars: None,
                    pre_fixed_bin_vars: None,
                    n_int_vars: None,
                    n_rows: None,
                    n_nonzeros: None,
                    node_count: None,
                    iter_count: None,
                    objective: None,
                    objective_bound: None,
                }
            };
            let doms = p.integrality.as_deref().unwrap_or(&[]);
            trace.n_vars = Some(n as u64);
            trace.n_bin_vars = Some(
                doms.iter()
                    .filter(|&&d| d == VariableDomain::Binary)
                    .count() as u64,
            );
            trace.n_int_vars = Some(
                doms.iter()
                    .filter(|&&d| d == VariableDomain::Integer)
                    .count() as u64,
            );
            trace.n_rows = Some(m as u64);
            trace.n_nonzeros = Some(p.a_value.len() as u64);
            trace.node_count = Some(sol.nodes as u64);
            trace.objective = sol.objective.is_finite().then_some(sol.objective);
            trace.objective_bound = sol.bound.is_finite().then_some(sol.bound);
            trace
        });

        Ok(LpResult {
            x,
            row_dual,
            col_dual,
            objective: sol.objective,
            status,
            iterations: sol.iterations.try_into().unwrap_or(u32::MAX),
            mip_trace,
        })
    }
}
