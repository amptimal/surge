// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Xepa LP/QP/MIP backend.
//!
//! Two transport modes are supported:
//! 1. **Built-in native Rust** (when compiled with `--features xepa`): links
//!    `xepa-bindings` + `xepa-uc` directly, passing typed `StructureHints` and
//!    holding persistent sessions with no external shared library required.
//! 2. **Dynamic C ABI** (`XEPA_LIBRARY=/abs/path/to/libxepa_bindings.{dylib,so}`):
//!    runtime `libloading` fallback (also used when `XEPA_LIBRARY` overrides the
//!    built-in build).
//!
//! `SURGE_XEPA_REUSE_LP=1` keeps a compatible LP basis between solves.
//! `SURGE_XEPA_REUSE_MIP=1` reuses commitment sessions and runs Surge-side
//! security-round incumbent repair/redispatch across expanding snapshots.
#[cfg(feature = "xepa")]
mod native;
mod repair;
mod session;
use super::*;
use libloading::Library;
use std::borrow::Cow;
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

// Layout matches xepa-bindings/include/xepa_c.h.
type Tick = unsafe extern "C" fn(*mut c_void, f64, f64, f64) -> i32;

#[repr(C)]
struct Request {
    pub cols: usize,
    pub rows: usize,
    pub nnz: usize,
    pub ptr: *const i32,
    pub index: *const i32,
    pub value: *const f64,
    pub cost: *const f64,
    pub lower: *const f64,
    pub upper: *const f64,
    pub row_lower: *const f64,
    pub row_upper: *const f64,
    pub domain: *const u8,
    pub start: *const f64,
    pub offset: f64,
    pub seconds: f64,
    pub tolerance: f64,
    pub gap: f64,
    pub threads: usize,
    pub maximize: i32,
    pub barrier: i32,
    pub tick: Option<Tick>,
    pub context: *mut c_void,
}

#[repr(C)]
struct Response {
    pub x: *mut f64,
    pub prices: *mut f64,
    pub reduced: *mut f64,
    pub objective: f64,
    pub bound: f64,
    pub iterations: usize,
    pub nodes: usize,
}

type SolveQ = unsafe extern "C" fn(*const Request, *const f64, *mut Response) -> i32;
type SolveSparseQ = unsafe extern "C" fn(
    *const Request,
    usize,
    *const i32,
    *const i32,
    *const f64,
    *mut Response,
) -> i32;
type Solve = unsafe extern "C" fn(*const Request, *mut Response) -> i32;
static LIB: OnceLock<Library> = OnceLock::new();

#[derive(Debug)]
struct DynamicBackend {
    solve: Solve,
    linear: Option<session::Cache>,
    security: Option<session::CommitmentCache>,
    prior_mip: Mutex<Option<(SparseProblem, Vec<f64>)>>,
    solve_q: SolveQ,
    sparse_q: Option<SolveSparseQ>,
    sparse_mixed_q: Option<SolveSparseQ>,
    mixed_q: Option<SolveQ>,
    commitment: Option<Solve>,
    threads: usize,
}

#[derive(Debug)]
enum Backend {
    #[cfg(feature = "xepa")]
    Native(Box<native::NativeBackend>),
    Dynamic(Box<DynamicBackend>),
}

#[derive(Debug)]
pub struct XepaLpSolver {
    backend: Backend,
}

fn parse_env_config() -> Result<(usize, bool, bool), String> {
    let threads = match std::env::var("SURGE_XEPA_THREADS") {
        Ok(text) => text
            .parse::<usize>()
            .ok()
            .filter(|t| (1..=256).contains(t))
            .ok_or("SURGE_XEPA_THREADS must be between 1 and 256")?,
        Err(std::env::VarError::NotPresent) => {
            std::thread::available_parallelism().map_or(4, |n| n.get().clamp(1, 8))
        }
        Err(e) => return Err(e.to_string()),
    };
    let reuse_lp = match std::env::var("SURGE_XEPA_REUSE_LP") {
        Ok(v) if v == "1" => true,
        Ok(v) if v == "0" => false,
        Err(std::env::VarError::NotPresent) => false,
        _ => return Err("SURGE_XEPA_REUSE_LP must be 0 or 1".into()),
    };
    let reuse_mip = match std::env::var("SURGE_XEPA_REUSE_MIP") {
        Ok(v) if v == "1" => true,
        Ok(v) if v == "0" => false,
        Err(std::env::VarError::NotPresent) => false,
        _ => return Err("SURGE_XEPA_REUSE_MIP must be 0 or 1".into()),
    };
    Ok((threads, reuse_lp, reuse_mip))
}

impl XepaLpSolver {
    pub fn new() -> Result<Self, String> {
        let (threads, reuse_lp, reuse_mip) = parse_env_config()?;
        #[cfg(feature = "xepa")]
        if std::env::var_os("XEPA_LIBRARY").is_none() {
            return Ok(Self {
                backend: Backend::Native(Box::new(native::NativeBackend::new(
                    threads, reuse_lp, reuse_mip,
                ))),
            });
        }
        Self::new_dynamic(threads, reuse_lp, reuse_mip)
    }

    #[cfg(feature = "xepa")]
    pub fn new_native(threads: usize, reuse_lp: bool, reuse_mip: bool) -> Self {
        Self {
            backend: Backend::Native(Box::new(native::NativeBackend::new(
                threads, reuse_lp, reuse_mip,
            ))),
        }
    }

    fn new_dynamic(threads: usize, reuse_lp: bool, reuse_mip: bool) -> Result<Self, String> {
        if LIB.get().is_none() {
            let path = std::env::var_os("XEPA_LIBRARY")
                .ok_or("Set XEPA_LIBRARY to the absolute path of the Xepa shared library (or build with --features xepa)")?;
            if !std::path::Path::new(&path).is_absolute() {
                return Err("XEPA_LIBRARY must be absolute".into());
            }
            let lib = unsafe { Library::new(path) }.map_err(|e| e.to_string())?;
            let _ = LIB.set(lib);
        }
        let lib = LIB.get().ok_or("Xepa library unavailable")?;
        let solve = unsafe {
            *lib.get::<Solve>(b"xepa_solve_v1\0")
                .map_err(|e| e.to_string())?
        };
        let solve_q = unsafe {
            *lib.get::<SolveQ>(b"xepa_solve_diagonal_v1\0")
                .map_err(|e| e.to_string())?
        };
        let sparse_q = unsafe { lib.get::<SolveSparseQ>(b"xepa_solve_sparse_qp_v1\0") }
            .ok()
            .map(|f| *f);
        let sparse_mixed_q = unsafe { lib.get::<SolveSparseQ>(b"xepa_solve_sparse_miqp_v1\0") }
            .ok()
            .map(|f| *f);
        let mixed_q = unsafe { lib.get::<SolveQ>(b"xepa_solve_mixed_diagonal_v1\0") }
            .ok()
            .map(|f| *f);
        // Older libraries still support the general solver. Domain
        // recognition and independent validation live inside Xepa.
        let commitment = unsafe { lib.get::<Solve>(b"xepa_solve_commitment_v1\0") }
            .ok()
            .map(|f| *f);
        let linear = reuse_lp.then(|| session::Cache::load(lib)).transpose()?;
        let security = reuse_mip
            .then(|| session::CommitmentCache::load(lib))
            .transpose()?;
        Ok(Self {
            backend: Backend::Dynamic(Box::new(DynamicBackend {
                security,
                prior_mip: Mutex::new(None),
                solve,
                linear,
                solve_q,
                sparse_q,
                sparse_mixed_q,
                mixed_q,
                commitment,
                threads,
            })),
        })
    }
}

impl DynamicBackend {
    fn polish_repaired(&self, p: &SparseProblem, x: &[f64], seconds: f64) -> Option<Vec<f64>> {
        if seconds < 10.0 {
            return None;
        }
        let (sub, selected) = repair::build_restricted_redispatch(p, x)?;
        let (n, m) = (sub.n_col, sub.n_row);
        let lower = solver_bounds(&sub.col_lower, false);
        let upper = solver_bounds(&sub.col_upper, true);
        let row_lower = solver_bounds(&sub.row_lower, false);
        let row_upper = solver_bounds(&sub.row_upper, true);
        let req = Request {
            cols: n,
            rows: m,
            nnz: sub.a_value.len(),
            ptr: sub.a_start.as_ptr(),
            index: sub.a_index.as_ptr(),
            value: sub.a_value.as_ptr(),
            cost: sub.col_cost.as_ptr(),
            lower: lower.as_ptr(),
            upper: upper.as_ptr(),
            row_lower: row_lower.as_ptr(),
            row_upper: row_upper.as_ptr(),
            domain: std::ptr::null(),
            start: std::ptr::null(),
            offset: 0.0,
            seconds: (0.05 * seconds).min(3.0),
            tolerance: 1e-8,
            gap: 1e-4,
            threads: self.threads,
            maximize: 0,
            barrier: 0,
            tick: None,
            context: std::ptr::null_mut(),
        };
        let (mut sx, mut prices, mut reduced) = (vec![0.0; n], vec![0.0; m], vec![0.0; n]);
        let mut out = Response {
            x: sx.as_mut_ptr(),
            prices: prices.as_mut_ptr(),
            reduced: reduced.as_mut_ptr(),
            objective: f64::NAN,
            bound: f64::NAN,
            iterations: 0,
            nodes: 0,
        };
        let code = unsafe { (self.solve)(&req, &mut out) };
        if code != 0 {
            return None;
        }
        repair::lift_polished(p, x, &selected, &sx)
    }
}

unsafe extern "C" fn tick(ctx: *mut c_void, t: f64, cost: f64, bound: f64) -> i32 {
    // The Xepa coordinator invokes callbacks serially during solve().
    std::panic::catch_unwind(|| {
        let monitor = unsafe { &mut *ctx.cast::<MipProgressMonitor>() };
        i32::from(monitor.tick(t, cost, bound))
    })
    .unwrap_or(1)
}

// SCUC emits +/-1e30 for open row sides. GO also represents an unlimited
// penalty segment by f64::MAX MW, divided by base MVA during assembly.
// Treating this as a finite box can overflow the barrier residuals. Keep
// this translation in the Surge adapter, outside the general Xepa ABI.
fn solver_bounds(values: &[f64], upper: bool) -> Cow<'_, [f64]> {
    let sign = if upper { 1.0 } else { -1.0 };
    let sentinel = |v: f64| v == sign * 1e30 || (v.is_finite() && sign * v >= 1e300);
    if !values.iter().any(|&v| sentinel(v)) {
        return Cow::Borrowed(values);
    }
    Cow::Owned(
        values
            .iter()
            .map(|&v| if sentinel(v) { sign * f64::INFINITY } else { v })
            .collect(),
    )
}

fn start(p: &SparseProblem, hint: &LpPrimalStart) -> Result<Vec<f64>, String> {
    match hint {
        LpPrimalStart::Dense(v) if v.len() == p.n_col => Ok(v.clone()),
        LpPrimalStart::Sparse { indices, values } if indices.len() == values.len() => {
            let mut x: Vec<_> = p
                .col_lower
                .iter()
                .zip(&p.col_upper)
                .map(|(&lo, &hi)| 0f64.max(lo).min(hi))
                .collect();
            for (&j, &v) in indices.iter().zip(values) {
                *x.get_mut(j).ok_or("invalid start column")? = v;
            }
            Ok(x)
        }
        _ => Err("invalid primal start length".into()),
    }
}

enum Hessian<'a> {
    Diagonal(Vec<f64>),
    Sparse {
        ptr: &'a [i32],
        index: &'a [i32],
        value: &'a [f64],
    },
}

fn hessian(p: &SparseProblem) -> Result<Option<Hessian<'_>>, String> {
    let (ptr, index, value) = match (&p.q_start, &p.q_index, &p.q_value) {
        (None, None, None) => return Ok(None),
        (Some(ptr), Some(i), Some(v))
            if ptr.len() == p.n_col.saturating_add(1)
                && ptr.first() == Some(&0)
                && ptr.is_sorted()
                && i.len() == v.len()
                && ptr[p.n_col] as usize == v.len() =>
        {
            (ptr, i, v)
        }
        _ => return Err("invalid quadratic CSC layout".into()),
    };
    let mut q = vec![0.; p.n_col];
    let mut sparse = false;
    for (j, w) in ptr.windows(2).enumerate() {
        for k in w[0] as usize..w[1] as usize {
            let i = index[k] as usize;
            if i > j || !value[k].is_finite() {
                return Err("expected finite upper triangular Hessian data".into());
            }
            if i == j {
                q[j] += value[k];
            } else if value[k] != 0. {
                sparse = true;
            }
        }
    }
    if q.iter().any(|&v| v < 0. || !v.is_finite()) {
        return Err("invalid convex Hessian".into());
    }
    if sparse {
        // A PSD matrix has an empty row wherever its diagonal is zero.
        // Xepa checks the full convexity certificate before factorization.
        for (j, w) in ptr.windows(2).enumerate() {
            for k in w[0] as usize..w[1] as usize {
                if value[k] != 0. && (q[j] == 0. || q[index[k] as usize] == 0.) {
                    return Err("nonzero Hessian entry at zero diagonal".into());
                }
            }
        }
        return Ok(Some(Hessian::Sparse { ptr, index, value }));
    }
    Ok(q.iter().any(|&v| v != 0.).then_some(Hessian::Diagonal(q)))
}

// Let Xepa select its sparse or boxed barrier on large cold LPs.
// Explicit algorithm choices apply at every size.
fn use_barrier(algorithm: LpAlgorithm, rows: usize) -> bool {
    match algorithm {
        LpAlgorithm::Ipm => true,
        LpAlgorithm::Simplex => false,
        LpAlgorithm::Auto => rows >= 2_000,
    }
}

impl LpSolver for XepaLpSolver {
    fn name(&self) -> &'static str {
        "Xepa"
    }

    fn solve(&self, p: &SparseProblem, o: &LpOptions) -> Result<LpResult, String> {
        match &self.backend {
            #[cfg(feature = "xepa")]
            Backend::Native(native) => native.solve(p, o),
            Backend::Dynamic(dynamic) => dynamic.solve(p, o),
        }
    }
}

impl DynamicBackend {
    fn solve(&self, p: &SparseProblem, o: &LpOptions) -> Result<LpResult, String> {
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
        let domain: Vec<u8> = p
            .integrality
            .iter()
            .flatten()
            .map(|v| match v {
                VariableDomain::Continuous => 0,
                VariableDomain::Integer => 1,
                VariableDomain::Binary => 2,
            })
            .collect();
        let mip = domain.iter().any(|&v| v != 0);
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
            let floor = if s.target_at(0.).is_some() {
                s.min_gap()
            } else {
                0.
            };
            gap = o.mip_rel_gap.map_or(floor, |v| v.min(floor))
        }
        let explicit_seed = o.primal_start.as_ref().map(|x| start(p, x)).transpose()?;
        let seconds = o.time_limit_secs.unwrap_or(86400.);
        let mut repaired_seed: Option<Vec<f64>> = None;
        if mip
            && q.is_none()
            && self.security.is_some()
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
        let seed = explicit_seed.or(repaired_seed);
        let lower = solver_bounds(&p.col_lower, false);
        let upper = solver_bounds(&p.col_upper, true);
        let row_lower = solver_bounds(&p.row_lower, false);
        let row_upper = solver_bounds(&p.row_upper, true);
        let req = Request {
            cols: n,
            rows: m,
            nnz: p.a_value.len(),
            ptr: p.a_start.as_ptr(),
            index: p.a_index.as_ptr(),
            value: p.a_value.as_ptr(),
            cost: p.col_cost.as_ptr(),
            lower: lower.as_ptr(),
            upper: upper.as_ptr(),
            row_lower: row_lower.as_ptr(),
            row_upper: row_upper.as_ptr(),
            domain: if mip {
                domain.as_ptr()
            } else {
                std::ptr::null()
            },
            start: seed.as_ref().map_or(std::ptr::null(), |s| s.as_ptr()),
            offset: 0.,
            seconds,
            tolerance: o.tolerance,
            gap,
            threads: self.threads,
            maximize: 0,
            barrier: if use_barrier(o.algorithm, m) {
                if !mip
                    && q.is_none()
                    && std::env::var("SURGE_XEPA_CROSSOVER").as_deref() != Ok("1")
                {
                    2
                } else {
                    1
                }
            } else {
                0
            },
            tick: monitor.as_ref().map(|_| tick as Tick),
            context: monitor
                .as_mut()
                .map_or(std::ptr::null_mut(), |v| std::ptr::from_mut(v).cast()),
        };
        let (mut x, mut row_dual, mut col_dual) = (vec![0.; n], vec![0.; m], vec![0.; n]);
        let mut out = Response {
            x: x.as_mut_ptr(),
            prices: row_dual.as_mut_ptr(),
            reduced: col_dual.as_mut_ptr(),
            objective: f64::NAN,
            bound: f64::NAN,
            iterations: 0,
            nodes: 0,
        };
        let now = Instant::now();
        let code = unsafe {
            match q {
                Some(Hessian::Diagonal(d)) => {
                    let solve = if mip {
                        self.mixed_q
                            .ok_or("Xepa library lacks diagonal MIQP support")?
                    } else {
                        self.solve_q
                    };
                    solve(&req, d.as_ptr(), &mut out)
                }
                Some(Hessian::Sparse { ptr, index, value }) => {
                    let solve = if mip {
                        self.sparse_mixed_q
                            .ok_or("Xepa library lacks sparse MIQP support")?
                    } else {
                        self.sparse_q
                            .ok_or("Xepa library lacks sparse QP support")?
                    };
                    solve(
                        &req,
                        value.len(),
                        ptr.as_ptr(),
                        index.as_ptr(),
                        value.as_ptr(),
                        &mut out,
                    )
                }
                None if mip => match &self.security {
                    Some(cache) => cache.solve(&req, &mut out)?,
                    None => (self.commitment.unwrap_or(self.solve))(&req, &mut out),
                },
                None => match &self.linear {
                    Some(cache) if seed.is_none() => cache.solve(&req, &mut out)?,
                    _ => (self.solve)(&req, &mut out),
                },
            }
        };
        let elapsed = now.elapsed().as_secs_f64();
        let status = match code {
            0 => LpSolveStatus::Optimal,
            1 => LpSolveStatus::SubOptimal,
            2 => LpSolveStatus::Infeasible,
            3 => LpSolveStatus::Unbounded,
            4 => {
                LpSolveStatus::SolverError("Xepa time or iteration limit without incumbent".into())
            }
            _ => return Err(format!("Xepa failed to certify a result (code {code})")),
        };
        if mip && self.security.is_some() && matches!(code, 0 | 1) {
            *self
                .prior_mip
                .lock()
                .map_err(|_| "Xepa prior MIP lock poisoned")? = Some((p.clone(), x.clone()));
        }
        // Integer solutions have no LP prices. Surge obtains prices by
        // solving a separate continuous model with fixed commitments.
        if mip {
            row_dual.fill(0.);
            col_dual.fill(0.);
        } else {
            // Surge uses multipliers on Ax - b. Its balance row has
            // coefficient -1 on dispatch, so LMP = -d(cost)/d(rhs)/base.
            for price in &mut row_dual {
                *price = -*price;
            }
        }
        let mip_trace = mip.then(|| {
            let gap = (out.objective.is_finite() && out.bound.is_finite())
                .then(|| MipProgressMonitor::relative_gap(out.objective, out.bound));
            let reason = match code {
                0 => MipTerminationReason::Optimal,
                2 => MipTerminationReason::Infeasible,
                _ if monitor
                    .as_ref()
                    .is_some_and(MipProgressMonitor::has_terminated) =>
                {
                    MipTerminationReason::ScheduleGap
                }
                4 => MipTerminationReason::TimeLimit,
                _ => MipTerminationReason::Other,
            };
            let mut trace = if let Some(mon) = monitor {
                mon.into_trace(o.time_limit_secs, reason, elapsed, gap)
            } else {
                MipTrace {
                    schedule: None,
                    time_limit_secs: o.time_limit_secs,
                    final_gap: gap,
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
            trace.n_vars = Some(n as u64);
            trace.n_bin_vars = Some(domain.iter().filter(|&&d| d == 2).count() as u64);
            trace.n_int_vars = Some(domain.iter().filter(|&&d| d == 1).count() as u64);
            trace.n_rows = Some(m as u64);
            trace.n_nonzeros = Some(req.nnz as u64);
            trace.node_count = Some(out.nodes as u64);
            trace.objective = out.objective.is_finite().then_some(out.objective);
            trace.objective_bound = out.bound.is_finite().then_some(out.bound);
            trace
        });
        Ok(LpResult {
            x,
            row_dual,
            col_dual,
            objective: out.objective,
            status,
            iterations: out.iterations.try_into().unwrap_or(u32::MAX),
            mip_trace,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn allocation() -> SparseProblem {
        SparseProblem {
            n_col: 2,
            n_row: 1,
            col_cost: vec![1., 2.],
            col_lower: vec![0.; 2],
            col_upper: vec![3., 4.],
            row_lower: vec![4.],
            row_upper: vec![4.],
            a_start: vec![0, 1, 2],
            a_index: vec![0, 0],
            a_value: vec![1., 1.],
            q_start: None,
            q_index: None,
            q_value: None,
            col_names: None,
            row_names: None,
            integrality: None,
        }
    }

    #[test]
    fn pricing_dispatch_respects_explicit_requests() {
        assert!(!use_barrier(LpAlgorithm::Auto, 1_999));
        assert!(use_barrier(LpAlgorithm::Auto, 2_000));
        assert!(use_barrier(LpAlgorithm::Auto, 30_000));
        assert!(!use_barrier(LpAlgorithm::Simplex, 200_000));
        assert!(use_barrier(LpAlgorithm::Ipm, 100));
    }

    #[test]
    fn only_outward_open_sides_are_converted() {
        let limits = [1e30, f64::MAX / 100., 1e20, -1e30, f64::INFINITY];
        let converted = solver_bounds(&limits, true);
        assert_eq!(
            &*converted,
            &[f64::INFINITY, f64::INFINITY, 1e20, -1e30, f64::INFINITY]
        );
        assert_eq!(
            &*solver_bounds(&[-1e30, 4.], false),
            &[f64::NEG_INFINITY, 4.]
        );
        assert!(matches!(
            solver_bounds(&[3., 1e20, f64::INFINITY], true),
            Cow::Borrowed(_)
        ));
        assert_eq!(limits[0], 1e30);
    }

    #[test]
    fn reject_partial_malformed_or_concave_hessian() {
        let mut p = allocation();
        p.q_value = Some(vec![1.]);
        assert!(hessian(&p).is_err());
        p.q_index = Some(vec![0]);
        p.q_start = Some(vec![0, 0, 1]);
        assert!(hessian(&p).is_err());
        p.q_index = Some(vec![1]);
        p.q_value = Some(vec![-1.]);
        assert!(hessian(&p).is_err());
    }

    #[test]
    #[ignore = "requires XEPA_LIBRARY"]
    fn native_prices_and_quadratic_costs() {
        let solver = XepaLpSolver::new().unwrap();
        let mut p = allocation();
        let r = solver.solve(&p, &LpOptions::default()).unwrap();
        assert!((r.objective - 5.).abs() < 1e-8);
        assert!((r.row_dual[0] + 2.).abs() < 1e-8);
        assert!((r.col_dual[0] + 1.).abs() < 1e-8);
        p.col_cost.fill(0.);
        p.col_upper[0] = 4.;
        p.q_start = Some(vec![0, 1, 2]);
        p.q_index = Some(vec![0, 1]);
        p.q_value = Some(vec![1., 3.]);
        let r = solver.solve(&p, &LpOptions::default()).unwrap();
        assert!((r.objective - 6.).abs() < 1e-7);
        assert!((r.row_dual[0] + 3.).abs() < 1e-7);
    }

    #[test]
    #[ignore = "requires XEPA_LIBRARY with sparse QP and diagonal MIQP"]
    fn native_coupled_costs_and_mixed_integer_quadratic_dispatch() {
        let mut solver = XepaLpSolver::new().unwrap();
        #[allow(irrefutable_let_patterns)]
        let Backend::Dynamic(ref mut dyn_backend) = solver.backend else {
            panic!("expected dynamic backend");
        };
        let mut p = allocation();
        p.col_cost.fill(0.);
        p.q_start = Some(vec![0, 1, 3]);
        p.q_index = Some(vec![0, 0, 1]);
        p.q_value = Some(vec![2., -1., 2.]);
        let o = LpOptions::default();
        let r = dyn_backend.solve(&p, &o).unwrap();
        assert_eq!(r.status, LpSolveStatus::Optimal);
        assert!((r.objective - 4.).abs() < 1e-7);
        assert!((r.row_dual[0] + 2.).abs() < 1e-7);
        assert!(r.x.iter().all(|v| (v - 2.).abs() < 1e-7));
        p.integrality = Some(vec![VariableDomain::Integer; 2]);
        let r = dyn_backend.solve(&p, &o).unwrap();
        assert_eq!(r.status, LpSolveStatus::Optimal);
        assert!((r.objective - 4.).abs() < 1e-7);
        assert_eq!(r.x, vec![2., 2.]);
        assert_eq!(r.row_dual, vec![0.]);
        assert_eq!(r.col_dual, vec![0., 0.]);
        dyn_backend.sparse_mixed_q = None;
        assert!(dyn_backend.solve(&p, &o).is_err());
        p.q_start = Some(vec![0, 1, 2]);
        p.q_index = Some(vec![0, 1]);
        p.q_value = Some(vec![1., 2.]);
        // The continuous optimum at (8/3,4/3) is strictly better.
        let r = dyn_backend.solve(&p, &o).unwrap();
        assert_eq!(r.status, LpSolveStatus::Optimal);
        assert_eq!(r.x, vec![3., 1.]);
        assert!((r.objective - 5.5).abs() < 1e-7);
        assert_eq!(r.row_dual, vec![0.]);
        assert_eq!(r.col_dual, vec![0., 0.]);
    }

    #[test]
    #[ignore = "requires XEPA_LIBRARY with LP reload"]
    fn native_lp_reloads_and_parallel_ownership() {
        let mut solver = XepaLpSolver::new().unwrap();
        #[allow(irrefutable_let_patterns)]
        if let Backend::Dynamic(ref mut dyn_backend) = solver.backend {
            dyn_backend.linear = Some(session::Cache::load(LIB.get().unwrap()).unwrap());
        }
        let o = LpOptions::default();
        let mut p = allocation();
        let first = solver.solve(&p, &o).unwrap();
        assert!((first.objective - 5.).abs() < 1e-8);
        assert_eq!(solver.solve(&p, &o).unwrap().iterations, 0);
        p.n_row = 2;
        p.row_lower.push(0.);
        p.row_upper.push(1.);
        p.a_start = vec![0, 2, 3];
        p.a_index = vec![0, 1, 0];
        p.a_value = vec![1.; 3];
        let added = solver.solve(&p, &o).unwrap();
        assert!((added.objective - 7.).abs() < 1e-8);
        assert_eq!(added.row_dual.len(), 2);
        p.row_upper[1] = 2.;
        assert!((solver.solve(&p, &o).unwrap().objective - 6.).abs() < 1e-8);
        let mut smaller = allocation();
        assert!((solver.solve(&smaller, &o).unwrap().objective - 5.).abs() < 1e-8);
        smaller.a_value[0] = 2.;
        assert!((solver.solve(&smaller, &o).unwrap().objective - 2.).abs() < 1e-8);
        std::thread::scope(|scope| {
            for i in 0..4 {
                let solver = &solver;
                scope.spawn(move || {
                    let mut p = allocation();
                    for k in 0..25 {
                        let limit = ((i + k) % 3 + 1) as f64;
                        p.col_upper[0] = limit;
                        let result = solver.solve(&p, &LpOptions::default()).unwrap();
                        assert!((result.objective - (8. - limit)).abs() < 1e-8);
                    }
                });
            }
        });
    }

    #[test]
    #[ignore = "requires XEPA_LIBRARY with commitment sessions"]
    fn security_rounds_recheck_incumbents_and_concurrent_snapshots() {
        let mut solver = XepaLpSolver::new().unwrap();
        #[allow(irrefutable_let_patterns)]
        if let Backend::Dynamic(ref mut dyn_backend) = solver.backend {
            dyn_backend.security =
                Some(session::CommitmentCache::load(LIB.get().unwrap()).unwrap());
        }
        let mut p = allocation();
        p.integrality = Some(vec![VariableDomain::Integer; 2]);
        let run = |model: &SparseProblem| {
            solver
                .solve(model, &LpOptions::default())
                .unwrap()
                .objective
        };
        assert_eq!(run(&p), 5.);
        let mut cut = p.clone();
        cut.n_row = 2;
        cut.row_lower.push(-f64::INFINITY);
        cut.row_upper.push(1.);
        cut.a_start = vec![0, 2, 3];
        cut.a_index = vec![0, 1, 0];
        cut.a_value = vec![1.; 3];
        assert_eq!(run(&cut), 7.);
        std::thread::scope(|s| {
            let other = s.spawn(|| run(&p));
            assert_eq!(run(&cut), 7.);
            assert_eq!(other.join().unwrap(), 5.);
        });
        assert_eq!(run(&p), 5.);
    }

    #[test]
    #[ignore = "requires XEPA_LIBRARY"]
    fn native_integer_starts_and_trace() {
        let solver = XepaLpSolver::new().unwrap();
        let mut p = allocation();
        p.integrality = Some(vec![VariableDomain::Integer; 2]);
        for hint in [
            LpPrimalStart::Dense(vec![0., 4.]),
            LpPrimalStart::Sparse {
                indices: vec![1],
                values: vec![4.],
            },
        ] {
            let o = LpOptions {
                primal_start: Some(hint),
                mip_gap_schedule: Some(MipGapSchedule::new(vec![(0., 0.01)]).unwrap()),
                ..Default::default()
            };
            let r = solver.solve(&p, &o).unwrap();
            assert!((r.objective - 5.).abs() < 1e-8);
            let trace = r.mip_trace.unwrap();
            assert_eq!(trace.n_int_vars, Some(2));
            assert_eq!(trace.objective, Some(5.));
            assert_eq!(trace.objective_bound, Some(5.));
            assert!(trace.schedule.is_some());
        }
    }

    #[cfg(feature = "xepa")]
    #[test]
    fn builtin_native_xepa_solves_lp_qp_miqp_hints_and_security_repair() {
        let solver = XepaLpSolver::new_native(2, true, true);
        let mut p = allocation();
        let r = solver.solve(&p, &LpOptions::default()).unwrap();
        assert_eq!(r.status, LpSolveStatus::Optimal);
        assert!((r.objective - 5.0).abs() < 1e-8);
        assert!((r.row_dual[0] + 2.0).abs() < 1e-8);

        // Sparse QP & MIQP
        p.col_cost.fill(0.0);
        p.q_start = Some(vec![0, 1, 3]);
        p.q_index = Some(vec![0, 0, 1]);
        p.q_value = Some(vec![2.0, -1.0, 2.0]);
        let r = solver.solve(&p, &LpOptions::default()).unwrap();
        assert_eq!(r.status, LpSolveStatus::Optimal);
        assert!((r.objective - 4.0).abs() < 1e-7);

        p.integrality = Some(vec![VariableDomain::Integer; 2]);
        let r = solver.solve(&p, &LpOptions::default()).unwrap();
        assert_eq!(r.status, LpSolveStatus::Optimal);
        assert!((r.objective - 4.0).abs() < 1e-7);

        // Linear MILP with explicit StructureHints + expanding security snapshot
        let base = SparseProblem {
            n_col: 2,
            n_row: 1,
            col_cost: vec![1.0, 2.0],
            col_lower: vec![0.0, 0.0],
            col_upper: vec![3.0, 4.0],
            row_lower: vec![4.0],
            row_upper: vec![4.0],
            a_start: vec![0, 1, 2],
            a_index: vec![0, 0],
            a_value: vec![1.0, 1.0],
            q_start: None,
            q_index: None,
            q_value: None,
            col_names: None,
            row_names: None,
            integrality: Some(vec![VariableDomain::Integer, VariableDomain::Continuous]),
        };
        let mut hints = StructureHints::default();
        hints.temporal.insert(
            0,
            CommitmentHint {
                unit: 0,
                period: 0,
                role: CommitmentRole::State,
                bus: 0,
                zone: 0,
                initial_on: Some(false),
            },
        );
        let opts = LpOptions {
            structure_hints: Some(hints),
            ..Default::default()
        };
        let first = solver.solve(&base, &opts).unwrap();
        assert_eq!(first.status, LpSolveStatus::Optimal);
        assert!((first.objective - 5.0).abs() < 1e-8);

        // Expanding security round inserting a penalty slack column at col 1
        let next = SparseProblem {
            n_col: 3,
            n_row: 2,
            col_cost: vec![1.0, 100.0, 2.0],
            col_lower: vec![0.0, 0.0, 0.0],
            col_upper: vec![3.0, 10.0, 4.0],
            row_lower: vec![4.0, f64::NEG_INFINITY],
            row_upper: vec![4.0, 2.0],
            a_start: vec![0, 2, 3, 4],
            a_index: vec![0, 1, 1, 0],
            a_value: vec![1.0, 1.0, -1.0, 1.0],
            q_start: None,
            q_index: None,
            q_value: None,
            col_names: None,
            row_names: None,
            integrality: Some(vec![
                VariableDomain::Integer,
                VariableDomain::Continuous,
                VariableDomain::Continuous,
            ]),
        };
        let second = solver.solve(&next, &LpOptions::default()).unwrap();
        assert_eq!(second.status, LpSolveStatus::Optimal);
        assert!((second.objective - 6.0).abs() < 1e-8);
    }
}
