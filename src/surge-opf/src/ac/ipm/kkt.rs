// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Condensed `4N × 4N` bus-blocked sparse symmetric indefinite KKT solver.
//!
//! Eliminates all generator variables `(Pg, Qg)` and all branch inequality
//! slacks/duals analytically before factorization, leaving a `4N × 4N`
//! symmetric quasi-definite system whose block sparsity graph is identical
//! to the `N`-node power grid `Y_bus`:
//!
//! ```text
//! Bus b (at permuted position p = bus_perm_inv[b]):
//!   4*p + 0 : Vm_b   (sign +1)
//!   4*p + 1 : Va_b   (sign +1)
//!   4*p + 2 : λ_P_b  (sign -1)
//!   4*p + 3 : λ_Q_b  (sign -1)
//! ```
//!
//! Symbolic AMD ordering runs once on the `N`-node bus graph (not `4N`),
//! and supernodal `LDL^T` with dynamic sign regularization (`faer 0.22`)
//! reuses the symbolic elimination tree and pre-allocated buffers across
//! every interior-point iteration with zero per-iteration heap allocations.

use std::collections::HashMap;

use faer::dyn_stack::{MemBuffer, MemStack, StackReq};
use faer::linalg::cholesky::lblt::factor as dense_lblt;
use faer::prelude::ReborrowMut;
use faer::sparse::linalg::SymbolicSupernodalParams;
use faer::sparse::linalg::cholesky::{simplicial, supernodal};
use faer::sparse::{SparseColMatRef, SymbolicSparseColMatRef};
use faer::{ColMut, MatMut, Par};
use rayon::prelude::*;
use surge_ac::matrix::ybus::YBus;

use super::ordering::{amd_order_graph, nested_dissection_order};
use super::parallel_lblt::ParallelLbltPlan;

/// Exact Sylvester inertia `(n_pos, n_neg, n_zero)` of the factored `4N × 4N` KKT matrix.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct KktInertia {
    pub(crate) n_pos: usize,
    pub(crate) n_neg: usize,
    pub(crate) n_zero: usize,
}

/// Local DOF index within a bus's `4×4` KKT block.
pub(crate) const DOF_VM: usize = 0;
pub(crate) const DOF_VA: usize = 1;
pub(crate) const DOF_LP: usize = 2;
pub(crate) const DOF_LQ: usize = 3;

/// Dense-bordered augmentation of the `4N × 4N` condensed KKT matrix:
///
/// ```text
/// [ K_4N    U ] [ Δx ] = [ r_x ]
/// [ U^T     B ] [ Δy ]   [ r_y ]
/// ```
///
/// Used only when grid-wide coupling constraints or explicit DC-grid variables
/// are present (`m > 0`): flowgates, interfaces, Benders cuts, zonal reactive
/// reserves, and explicit multi-terminal HVDC grids. When `m == 0`, zero work
/// is performed and pure AC-OPF speed is untouched.
#[derive(Clone, Default)]
pub(crate) struct BorderSystem {
    pub(crate) m: usize,
    /// Expected pivot sign for each border DOF: `+1` (primal) or `-1` (dual).
    pub(crate) signs: Vec<i8>,
    /// Sparse columns `U[:, j]` in unpermuted `4N` coordinates `(4*bus + dof, val)`.
    pub(crate) u_cols: Vec<Vec<(usize, f64)>>,
    /// Symmetric dense `m × m` lower-right block `B` stored column-major (`b_mat[c * m + r]`).
    pub(crate) b_mat: Vec<f64>,
}

impl BorderSystem {
    pub(crate) fn reset(&mut self, m: usize, signs: &[i8]) {
        self.m = m;
        self.signs.clear();
        self.signs.extend_from_slice(signs);
        if self.u_cols.len() < m {
            self.u_cols.resize_with(m, Vec::new);
        }
        self.u_cols.truncate(m);
        for col in &mut self.u_cols {
            col.clear();
        }
        self.b_mat.clear();
        self.b_mat.resize(m * m, 0.0);
    }

    #[inline]
    pub(crate) fn add_u(&mut self, border_col: usize, idx_4n: usize, val: f64) {
        if val != 0.0 {
            self.u_cols[border_col].push((idx_4n, val));
        }
    }

    #[inline]
    pub(crate) fn add_b_sym(&mut self, r: usize, c: usize, val: f64) {
        if val == 0.0 {
            return;
        }
        let m = self.m;
        if r == c {
            self.b_mat[c * m + r] += val;
        } else {
            self.b_mat[c * m + r] += val;
            self.b_mat[r * m + c] += val;
        }
    }

    /// Lock a border primal DOF `col` to zero step (`Δy[col] = 0`).
    pub(crate) fn lock_dof(&mut self, col: usize) {
        let m = self.m;
        self.u_cols[col].clear();
        for i in 0..m {
            self.b_mat[col * m + i] = 0.0;
            self.b_mat[i * m + col] = 0.0;
        }
        self.b_mat[col * m + col] = 1.0;
    }

    /// Expected positive and negative pivot counts `(n_pos, n_neg)` for the border block.
    #[inline]
    pub(crate) fn expected_inertia(&self) -> (usize, usize) {
        let mut n_pos = 0usize;
        let mut n_neg = 0usize;
        for &s in &self.signs {
            if s > 0 {
                n_pos += 1;
            } else {
                n_neg += 1;
            }
        }
        (n_pos, n_neg)
    }
}

/// Pre-analyzed condensed `4N × 4N` KKT matrix and supernodal `LDL^T` workspace.
pub(crate) struct CondensedKkt {
    n_bus: usize,
    dim: usize,
    /// `bus_perm[p] = orig_bus` (permuted position `p` → original bus index).
    bus_perm: Vec<usize>,
    /// Already-permuted lower-triangular CSC column pointers (len `dim + 1`).
    col_ptr: Vec<usize>,
    /// Already-permuted lower-triangular CSC row indices.
    row_idx: Vec<usize>,
    /// Numeric values of `A_perm_lower` (zeroed and re-assembled each iteration).
    a_values: Vec<f64>,
    /// Equilibrated & regularized copy of `a_values` passed to `LDL^T`.
    a_scaled: Vec<f64>,
    /// Direct offset in `a_values` of each diagonal entry `(i, i)` in permuted order (`0..dim`).
    perm_diag_idx: Vec<usize>,
    /// Direct offset in `a_values` of diagonal entry `(4*p + lc, 4*p + lc)` for bus `b`.
    /// Entry `(lr, lc)` with `lr >= lc` is at `diag_col_start[b][lc] + (lr - lc)`.
    diag_col_start: Vec<[usize; 4]>,
    /// Direct offset in `a_values` for each undirected off-diagonal edge `(hi, lo)` (`p_hi > p_lo`).
    /// Entry `(row_of_hi, col_of_lo)` is at `edge_col_start[e][col_of_lo] + row_of_hi`.
    edge_col_start: Vec<[usize; 4]>,
    /// Incident edge list per original bus (used only for locking fixed DOFs like slack `Va`).
    bus_edges: Vec<Vec<(usize, bool)>>,
    /// Locked `4N` DOFs for the current assembly (slack `Va`, fixed `Vm`).
    locked_dofs: Vec<bool>,
    /// Expected pivot signs in permuted order (`[+1, +1, -1, -1]` per bus).
    signs: Vec<i8>,
    /// Supernodal symbolic Cholesky factor (computed once on the `4N` permuted graph).
    symbolic: supernodal::SymbolicSupernodalCholesky<usize>,
    /// Elimination-tree-parallel supernodal `LBL^T` schedule and pre-computed update lists.
    lblt_plan: ParallelLbltPlan,
    /// Name of the bus ordering used (`"amd"` or `"nd"`).
    ordering_name: &'static str,
    /// Supernodal numeric `LBL^T` factor values (reused every iteration).
    l_values: Vec<f64>,
    /// Subdiagonal of the `1×1 / 2×2` block-diagonal factor `B` in `LBL^T`.
    subdiag: Vec<f64>,
    /// Intranodal Bunch-Kaufman pivot permutation (forward and inverse).
    piv_fwd: Vec<usize>,
    piv_inv: Vec<usize>,
    /// Reusable permuted RHS / solution / residual buffers for solves + iterative refinement.
    rhs_perm: Vec<f64>,
    sol_perm: Vec<f64>,
    res_perm: Vec<f64>,
    tmp_piv: Vec<f64>,
    /// Symmetric Ruiz diagonal scaling vector `d` (permuted order) applied before `LBL^T`.
    scale_perm: Vec<f64>,
    /// Scratch buffer for column infinity-norms during Ruiz equilibration.
    col_norm: Vec<f64>,
    /// Bordered Schur complement workspace (empty / zero cost when `border_m == 0`).
    border_m: usize,
    border_u_clean: Vec<Vec<(usize, f64)>>,
    border_v: Vec<Vec<f64>>,
    border_s_fac: Vec<f64>,
    border_s_subdiag: Vec<f64>,
    border_s_piv_fwd: Vec<usize>,
    border_s_piv_inv: Vec<usize>,
    border_s_scale: Vec<f64>,
}

/// Edge lookup table returned alongside [`CondensedKkt::new`] for pre-indexing
/// `YBus` off-diagonals and branch constraints once at model construction time.
pub(crate) struct KktEdgeLookup {
    /// Map `(min(u, v), max(u, v))` → `(edge_id, lo_bus_orig, hi_bus_orig)` where
    /// `bus_perm_inv[hi_bus_orig] > bus_perm_inv[lo_bus_orig]`.
    edges: HashMap<(usize, usize), (usize, usize, usize)>,
    /// Endpoints `(hi_bus_orig, lo_bus_orig)` indexed by `edge_id`.
    endpoints: Vec<(usize, usize)>,
}

impl KktEdgeLookup {
    /// Look up the condensed KKT edge for original bus pair `(u, v)` (`u != v`).
    ///
    /// Returns `(edge_id, u_is_hi)` where `u_is_hi == true` means `u` is the row
    /// bus (`p_u > p_v`) and `v` is the column bus in the lower-triangular block.
    #[inline]
    pub(crate) fn get(&self, u: usize, v: usize) -> Option<(usize, bool)> {
        let key = if u < v { (u, v) } else { (v, u) };
        self.edges.get(&key).map(|&(id, _lo, hi)| (id, u == hi))
    }

    /// Return `(hi_bus, lo_bus)` for `edge_id`.
    #[inline]
    pub(crate) fn endpoints(&self, edge_id: usize) -> (usize, usize) {
        self.endpoints[edge_id]
    }
}

impl CondensedKkt {
    /// Analyze the `N`-bus sparsity graph from `ybus` and allocate all symbolic
    /// and numeric buffers for the condensed `4N × 4N` KKT system.
    #[allow(dead_code)]
    pub(crate) fn new(ybus: &YBus) -> Result<(Self, KktEdgeLookup), String> {
        Self::new_with_extra_edges(ybus, &[])
    }

    /// Same as [`Self::new`], plus optional extra bus-pair edges (e.g. point-to-point
    /// HVDC links whose terminals may not share an AC branch in `ybus`).
    pub(crate) fn new_with_extra_edges(
        ybus: &YBus,
        extra_edges: &[(usize, usize)],
    ) -> Result<(Self, KktEdgeLookup), String> {
        let n_bus = ybus.n;
        let dim = 4 * n_bus;

        // 1. Build symmetric N×N off-diagonal adjacency graph of buses for fill-reducing ordering.
        let mut bus_adj: Vec<Vec<usize>> = vec![Vec::new(); n_bus];
        for i in 0..n_bus {
            let row = ybus.row(i);
            for &j in row.col_idx {
                if j != i {
                    bus_adj[i].push(j);
                    bus_adj[j].push(i);
                }
            }
        }
        for &(u, v) in extra_edges {
            if u != v && u < n_bus && v < n_bus {
                bus_adj[u].push(v);
                bus_adj[v].push(u);
            }
        }
        for nbrs in &mut bus_adj {
            nbrs.sort_unstable();
            nbrs.dedup();
        }

        // Select ordering: AMD on the N-bus graph yields far lower fill-in and flops on
        // sparse power grids than naive BFS Nested Dissection while still exposing strong
        // subtree parallelism. Override with SURGE_IPM_ORDER=amd|nd.
        let order_mode = std::env::var("SURGE_IPM_ORDER").unwrap_or_default();
        let (bus_perm, bus_perm_inv, ordering_name) = match order_mode.as_str() {
            "nd" => {
                let (p, pi) = nested_dissection_order(&bus_adj)?;
                (p, pi, "nd")
            }
            _ => {
                let (p, pi) = amd_order_graph(&bus_adj)?;
                (p, pi, "amd")
            }
        };

        // 2. Build already-permuted lower-triangular 4N×4N CSC structure and direct
        //    scatter offsets for diagonal 4×4 blocks and off-diagonal 4×4 edge blocks.
        let mut col_ptr = Vec::with_capacity(dim + 1);
        let mut row_idx = Vec::new();
        col_ptr.push(0usize);

        let mut diag_col_start = vec![[0usize; 4]; n_bus];
        let mut edge_col_start: Vec<[usize; 4]> = Vec::new();
        let mut edge_map: HashMap<(usize, usize), (usize, usize, usize)> = HashMap::new();
        let mut bus_edges: Vec<Vec<(usize, bool)>> = vec![Vec::new(); n_bus];

        // Pre-sort lower-triangular neighbor bus positions for each permuted column p_col.
        let mut lower_neighbors: Vec<Vec<(usize, usize)>> = Vec::with_capacity(n_bus);
        for (p_col, &b_col) in bus_perm.iter().enumerate().take(n_bus) {
            let mut nbrs: Vec<(usize, usize)> = Vec::new();
            for &b_nbr in &bus_adj[b_col] {
                let p_row = bus_perm_inv[b_nbr];
                if p_row > p_col {
                    nbrs.push((p_row, b_nbr));
                }
            }
            nbrs.sort_unstable_by_key(|&(p_row, _)| p_row);
            lower_neighbors.push(nbrs);
        }

        // Assign edge IDs in permuted column order so edge_col_start is populated cleanly.
        let mut col_edge_ids: Vec<Vec<usize>> = Vec::with_capacity(n_bus);
        let mut edge_endpoints: Vec<(usize, usize)> = Vec::new();
        for p_col in 0..n_bus {
            let b_col = bus_perm[p_col];
            let mut ids = Vec::with_capacity(lower_neighbors[p_col].len());
            for &(_p_row, b_row) in &lower_neighbors[p_col] {
                let edge_id = edge_col_start.len();
                edge_col_start.push([0usize; 4]);
                edge_endpoints.push((b_row, b_col)); // (hi, lo)
                let key = if b_col < b_row {
                    (b_col, b_row)
                } else {
                    (b_row, b_col)
                };
                edge_map.insert(key, (edge_id, b_col, b_row));
                bus_edges[b_col].push((edge_id, false)); // b_col is lo (col)
                bus_edges[b_row].push((edge_id, true)); // b_row is hi (row)
                ids.push(edge_id);
            }
            col_edge_ids.push(ids);
        }

        for p_col in 0..n_bus {
            let b_col = bus_perm[p_col];
            let nbrs = &lower_neighbors[p_col];
            let eids = &col_edge_ids[p_col];
            for lc in 0..4 {
                diag_col_start[b_col][lc] = row_idx.len();
                for lr in lc..4 {
                    row_idx.push(4 * p_col + lr);
                }
                for (&(p_row, _), &eid) in nbrs.iter().zip(eids.iter()) {
                    edge_col_start[eid][lc] = row_idx.len();
                    for lr in 0..4 {
                        row_idx.push(4 * p_row + lr);
                    }
                }
                col_ptr.push(row_idx.len());
            }
        }

        // Expected pivot signs in permuted order: [+1 (Vm), +1 (Va), -1 (λ_P), -1 (λ_Q)].
        let mut signs = Vec::with_capacity(dim);
        for _ in 0..n_bus {
            signs.extend_from_slice(&[1i8, 1i8, -1i8, -1i8]);
        }

        let mut kkt = Self::from_pattern(col_ptr, row_idx, signs)?;
        kkt.n_bus = n_bus;
        kkt.bus_perm = bus_perm;
        kkt.diag_col_start = diag_col_start;
        kkt.edge_col_start = edge_col_start;
        kkt.bus_edges = bus_edges;
        kkt.ordering_name = ordering_name;
        Ok((
            kkt,
            KktEdgeLookup {
                edges: edge_map,
                endpoints: edge_endpoints,
            },
        ))
    }

    // Shared symbolic analysis, inertia correction and parallel factorization
    // for both the bus-condensed and augmented multi-period systems.
    fn from_pattern(
        col_ptr: Vec<usize>,
        row_idx: Vec<usize>,
        signs: Vec<i8>,
    ) -> Result<Self, String> {
        let dim = signs.len();
        let nnz = row_idx.len();
        let a_values = vec![0.0_f64; nnz];
        let a_scaled = vec![0.0_f64; nnz];
        // In lower-triangular sorted CSC, the diagonal entry is always the first entry of the column.
        let mut perm_diag_idx = vec![0usize; dim];
        perm_diag_idx[..dim].copy_from_slice(&col_ptr[..dim]);

        // 3. Symbolic supernodal Cholesky analysis on A_perm_upper (= A_perm_lower^T).
        let symbolic = {
            let a_lower_sym =
                SymbolicSparseColMatRef::new_checked(dim, dim, &col_ptr, None, &row_idx);
            let a_lower_ref = SparseColMatRef::new(a_lower_sym, &a_values);
            let a_upper = a_lower_ref
                .transpose()
                .symbolic()
                .to_col_major()
                .map_err(|e| format!("failed to transpose KKT sparsity: {e:?}"))?;

            let mut sym_mem = MemBuffer::new(StackReq::any_of(&[
                simplicial::prefactorize_symbolic_cholesky_scratch::<usize>(dim, nnz),
                supernodal::factorize_supernodal_symbolic_cholesky_scratch::<usize>(dim),
            ]));
            let stack = MemStack::new(&mut sym_mem);
            let mut etree = vec![0isize; dim];
            let mut col_counts = vec![0usize; dim];
            simplicial::prefactorize_symbolic_cholesky(
                &mut etree,
                &mut col_counts,
                a_upper.as_ref(),
                stack,
            );
            supernodal::factorize_supernodal_symbolic_cholesky(
                a_upper.as_ref(),
                // SAFETY: `etree` was just populated by `prefactorize_symbolic_cholesky`.
                unsafe { simplicial::EliminationTreeRef::from_inner(&etree) },
                &col_counts,
                stack,
                SymbolicSupernodalParams::default(),
            )
            .map_err(|e| format!("supernodal symbolic Cholesky failed: {e:?}"))?
        };

        // 4. Build parallel supernodal elimination-tree plan and pre-allocate buffers.
        let lblt_plan = ParallelLbltPlan::build(&symbolic);
        let l_values = vec![0.0_f64; symbolic.len_val()];
        let subdiag = vec![0.0_f64; dim];
        let piv_fwd: Vec<usize> = (0..dim).collect();
        let piv_inv: Vec<usize> = (0..dim).collect();

        let kkt = Self {
            n_bus: 0,
            dim,
            bus_perm: Vec::new(),
            col_ptr,
            row_idx,
            a_values,
            a_scaled,
            perm_diag_idx,
            diag_col_start: Vec::new(),
            edge_col_start: Vec::new(),
            bus_edges: Vec::new(),
            locked_dofs: vec![false; dim],
            signs,
            symbolic,
            lblt_plan,
            ordering_name: "amd",
            l_values,
            subdiag,
            piv_fwd,
            piv_inv,
            rhs_perm: vec![0.0; dim],
            sol_perm: vec![0.0; dim],
            res_perm: vec![0.0; dim],
            tmp_piv: vec![0.0; dim],
            scale_perm: vec![1.0; dim],
            col_norm: vec![0.0; dim],
            border_m: 0,
            border_u_clean: Vec::new(),
            border_v: Vec::new(),
            border_s_fac: Vec::new(),
            border_s_subdiag: Vec::new(),
            border_s_piv_fwd: Vec::new(),
            border_s_piv_inv: Vec::new(),
            border_s_scale: Vec::new(),
        };
        Ok(kkt)
    }

    #[inline]
    pub(crate) fn factor_nnz(&self) -> usize {
        self.l_values.len()
    }

    #[inline]
    pub(crate) fn n_supernodes(&self) -> usize {
        self.symbolic.n_supernodes()
    }

    #[inline]
    pub(crate) fn total_flops(&self) -> u64 {
        self.lblt_plan.total_flops()
    }

    #[inline]
    pub(crate) fn ordering_name(&self) -> &'static str {
        self.ordering_name
    }

    #[inline]
    pub(crate) fn n_edges(&self) -> usize {
        self.edge_col_start.len()
    }

    /// Write a `4×4` block (indexed `[hi_dof][lo_dof]`) into off-diagonal edge `edge_id`
    /// in parallel across all unique edges `0..n_edges`, while returning per-edge auxiliary
    /// bus-diagonal/gradient increments in `aux_out`.
    pub(crate) fn scatter_unique_edges_par<T: Sync, F>(
        &mut self,
        edges: &[T],
        aux_out: &mut [[f64; 8]],
        eval: F,
    ) where
        F: Fn(&T) -> ([[f64; 4]; 4], [f64; 8]) + Sync,
    {
        debug_assert_eq!(edges.len(), self.edge_col_start.len());
        debug_assert_eq!(aux_out.len(), edges.len());

        let edge_col_start = &self.edge_col_start;
        if edges.len() < 2048 {
            for (eid, e) in edges.iter().enumerate() {
                let (blk, aux) = eval(e);
                aux_out[eid] = aux;
                let starts = edge_col_start[eid];
                for (lo_dof, &base) in starts.iter().enumerate() {
                    for (hi_dof, row) in blk.iter().enumerate() {
                        self.a_values[base + hi_dof] += row[lo_dof];
                    }
                }
            }
            return;
        }

        // SAFETY: Every distinct `eid in 0..n_edges` owns strictly disjoint slots
        // `edge_col_start[eid][lo_dof] + hi_dof` in `self.a_values`.
        let a_ptr = self.a_values.as_mut_ptr() as usize;
        edges
            .par_chunks(512)
            .zip(aux_out.par_chunks_mut(512))
            .enumerate()
            .for_each(|(chunk_idx, (e_chunk, aux_chunk))| {
                let ptr = a_ptr as *mut f64;
                let base_eid = chunk_idx * 512;
                for (k, e) in e_chunk.iter().enumerate() {
                    let eid = base_eid + k;
                    let (blk, aux) = eval(e);
                    aux_chunk[k] = aux;
                    let starts = edge_col_start[eid];
                    unsafe {
                        for (lo_dof, &base) in starts.iter().enumerate() {
                            for (hi_dof, row) in blk.iter().enumerate() {
                                *ptr.add(base + hi_dof) += row[lo_dof];
                            }
                        }
                    }
                }
            });
    }

    /// Zero all numeric matrix entries before assembling the next iteration.
    #[inline]
    pub(crate) fn zero_matrix(&mut self) {
        self.a_values.fill(0.0);
        self.locked_dofs.fill(false);
    }

    /// Add `val` to lower-triangular entry `(lr, lc)` (`lr >= lc`) of bus `b`'s `4×4` diagonal block.
    #[inline]
    pub(crate) fn add_diag(&mut self, b: usize, lr: usize, lc: usize, val: f64) {
        debug_assert!(lr >= lc && lr < 4);
        let idx = self.diag_col_start[b][lc] + (lr - lc);
        self.a_values[idx] += val;
    }

    /// Add `val` to symmetric entry `(r, c)` of bus `b`'s `4×4` diagonal block (automatically stores in lower triangle).
    #[inline]
    pub(crate) fn add_diag_sym(&mut self, b: usize, r: usize, c: usize, val: f64) {
        let (lr, lc) = if r >= c { (r, c) } else { (c, r) };
        self.add_diag(b, lr, lc, val);
    }

    /// Add `val` to off-diagonal edge block `(row_bus, col_bus)` where `edge_id` is the KKT edge,
    /// `row_is_hi` tells whether `row_bus` has higher permuted position than `col_bus`,
    /// `r_dof` is the DOF on `row_bus`, and `c_dof` is the DOF on `col_bus`.
    #[inline]
    pub(crate) fn add_edge(
        &mut self,
        edge_id: usize,
        row_is_hi: bool,
        r_dof: usize,
        c_dof: usize,
        val: f64,
    ) {
        let (hi_dof, lo_dof) = if row_is_hi {
            (r_dof, c_dof)
        } else {
            (c_dof, r_dof)
        };
        let idx = self.edge_col_start[edge_id][lo_dof] + hi_dof;
        self.a_values[idx] += val;
    }

    /// Lock a single primal DOF (`DOF_VM` or `DOF_VA`) on bus `b` to zero step (`Δ = 0`)
    /// by zeroing all off-diagonal couplings in its row/column and setting its diagonal to `+1.0`.
    pub(crate) fn lock_dof(&mut self, b: usize, dof: usize) {
        debug_assert!(dof < 2);
        self.locked_dofs[4 * b + dof] = true;
        // Zero within bus b's diagonal 4×4 block
        for r in 0..4 {
            let (lr, lc) = if r >= dof { (r, dof) } else { (dof, r) };
            let idx = self.diag_col_start[b][lc] + (lr - lc);
            self.a_values[idx] = if r == dof { 1.0 } else { 0.0 };
        }
        // Zero all incident off-diagonal blocks touching (b, dof)
        for &(edge_id, b_is_hi) in &self.bus_edges[b] {
            if b_is_hi {
                for lo_dof in 0..4 {
                    let idx = self.edge_col_start[edge_id][lo_dof] + dof;
                    self.a_values[idx] = 0.0;
                }
            } else {
                let base = self.edge_col_start[edge_id][dof];
                for hi_dof in 0..4 {
                    self.a_values[base + hi_dof] = 0.0;
                }
            }
        }
    }

    /// Copy `a_values` → `a_scaled`, apply unscaled primal/dual regularization
    /// `(+dw on primal DOFs, -dc on dual DOFs)` in original coordinates, run 2 passes
    /// of symmetric Ruiz equilibration `A_scaled = D A D`, and factorize with
    /// elimination-tree-parallel supernodal intranodal Bunch-Kaufman `LBL^T`.
    ///
    /// Applying `dw` BEFORE Ruiz equilibration ensures stiff buses are not
    /// over-regularized by `dw / d_i^2`, preventing dual residual spikes.
    pub(crate) fn factorize_lblt(&mut self, use_parallel: bool, dw: f64, dc: f64) -> KktInertia {
        self.apply_shifts(dw, dc);
        self.factorize_shifted(use_parallel)
    }

    fn apply_shifts(&mut self, dw: f64, dc: f64) {
        self.a_scaled.copy_from_slice(&self.a_values);
        if dw > 0.0 || dc > 0.0 {
            for col in 0..self.dim {
                let didx = self.perm_diag_idx[col];
                if self.signs[col] > 0 {
                    self.a_scaled[didx] += dw;
                } else if self.signs[col] < 0 {
                    self.a_scaled[didx] -= dc;
                } else {
                    self.a_scaled[didx] += dw.min(1e-9);
                }
            }
        }
    }

    fn factorize_shifted(&mut self, use_parallel: bool) -> KktInertia {
        // Symmetric Ruiz equilibration on a_scaled (default 1 pass; override SURGE_IPM_RUIZ=1|2)
        let ruiz_passes: usize = std::env::var("SURGE_IPM_RUIZ")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(1);
        self.scale_perm.fill(1.0);
        for _pass in 0..ruiz_passes {
            self.col_norm.fill(0.0);
            for col in 0..self.dim {
                let start = self.col_ptr[col];
                let end = self.col_ptr[col + 1];
                let mut cmax = self.col_norm[col];
                for idx in start..end {
                    let row = self.row_idx[idx];
                    let v = self.a_scaled[idx].abs();
                    if v > cmax {
                        cmax = v;
                    }
                    if row != col && v > self.col_norm[row] {
                        self.col_norm[row] = v;
                    }
                }
                self.col_norm[col] = cmax;
            }
            for i in 0..self.dim {
                let nrm = self.col_norm[i];
                let d = if nrm.is_finite() && nrm > 1e-12 {
                    1.0 / nrm.sqrt()
                } else {
                    1.0
                };
                self.col_norm[i] = d;
                self.scale_perm[i] *= d;
            }
            if use_parallel && self.dim >= 8192 {
                let col_ptr = &self.col_ptr;
                let row_idx = &self.row_idx;
                let col_norm = &self.col_norm;
                let a_ptr = self.a_scaled.as_mut_ptr() as usize;
                let n_cols = self.dim;
                let chunk = 1024usize;
                let n_chunks = n_cols.div_ceil(chunk);
                (0..n_chunks).into_par_iter().for_each(|ci| {
                    let c0 = ci * chunk;
                    let c1 = (c0 + chunk).min(n_cols);
                    let ptr = a_ptr as *mut f64;
                    for col in c0..c1 {
                        let dc_col = col_norm[col];
                        let start = col_ptr[col];
                        let end = col_ptr[col + 1];
                        unsafe {
                            for idx in start..end {
                                let row = *row_idx.get_unchecked(idx);
                                *ptr.add(idx) *= dc_col * *col_norm.get_unchecked(row);
                            }
                        }
                    }
                });
            } else {
                for col in 0..self.dim {
                    let dc_col = self.col_norm[col];
                    let start = self.col_ptr[col];
                    let end = self.col_ptr[col + 1];
                    for idx in start..end {
                        let row = self.row_idx[idx];
                        self.a_scaled[idx] *= dc_col * self.col_norm[row];
                    }
                }
            }
        }

        let a_sym = SymbolicSparseColMatRef::new_checked(
            self.dim,
            self.dim,
            &self.col_ptr,
            None,
            &self.row_idx,
        );
        let a_ref = SparseColMatRef::new(a_sym, &self.a_scaled);
        self.lblt_plan.factorize(
            &self.symbolic,
            a_ref,
            &mut self.l_values,
            &mut self.subdiag,
            &mut self.piv_fwd,
            &mut self.piv_inv,
            use_parallel,
        )
    }

    /// Factorize the optionally bordered KKT system:
    /// ```text
    /// [ K_4N    U ]
    /// [ U^T     B ]
    /// ```
    /// Returns `(in_k, in_s)` where by Haynsworth's inertia theorem
    /// `In(full) = In(K_4N) + In(S)` for `S = B_reg - U^T K_4N^{-1} U`.
    /// When `border` is `None` or `m == 0`, performs zero border work.
    pub(crate) fn factorize_bordered(
        &mut self,
        border: Option<&BorderSystem>,
        use_parallel: bool,
        dw: f64,
        dc: f64,
    ) -> (KktInertia, KktInertia) {
        let in_k = self.factorize_lblt(use_parallel, dw, dc);
        let Some(bs) = border.filter(|b| b.m > 0) else {
            self.border_m = 0;
            return (
                in_k,
                KktInertia {
                    n_pos: 0,
                    n_neg: 0,
                    n_zero: 0,
                },
            );
        };

        let m = bs.m;
        self.border_m = m;
        // Short-circuit if K_4N itself does not yet have exact (2N, 2N, 0) inertia.
        if in_k.n_pos != 2 * self.n_bus || in_k.n_neg != 2 * self.n_bus || in_k.n_zero != 0 {
            return (
                in_k,
                KktInertia {
                    n_pos: 0,
                    n_neg: 0,
                    n_zero: m,
                },
            );
        }

        // 1. Copy U columns stripping any locked 4N DOFs (slack Va, fixed Vm).
        if self.border_u_clean.len() < m {
            self.border_u_clean.resize_with(m, Vec::new);
        }
        self.border_u_clean.truncate(m);
        for j in 0..m {
            let dst = &mut self.border_u_clean[j];
            dst.clear();
            for &(idx, val) in &bs.u_cols[j] {
                if !self.locked_dofs[idx] && val != 0.0 {
                    dst.push((idx, val));
                }
            }
        }

        // 2. Compute V[:, j] = K_4N^{-1} U[:, j] for j = 0..m.
        if self.border_v.len() < m {
            self.border_v.resize_with(m, || vec![0.0; self.dim]);
        }
        self.border_v.truncate(m);
        let mut tmp_v = vec![0.0; self.dim];
        for j in 0..m {
            tmp_v.fill(0.0);
            for &(idx, val) in &self.border_u_clean[j] {
                tmp_v[idx] += val;
            }
            self.solve_in_place(&mut tmp_v, use_parallel, 1);
            if self.border_v[j].len() != self.dim {
                self.border_v[j].resize(self.dim, 0.0);
            }
            self.border_v[j].copy_from_slice(&tmp_v);
        }

        // 3. Form symmetric dense Schur complement S = B_reg - U^T V (m × m col-major).
        self.border_s_fac.clear();
        self.border_s_fac.resize(m * m, 0.0);
        for c in 0..m {
            for r in c..m {
                let mut dot_rc = 0.0;
                for &(idx, val) in &self.border_u_clean[r] {
                    dot_rc += val * self.border_v[c][idx];
                }
                let mut dot_cr = dot_rc;
                if r != c {
                    dot_cr = 0.0;
                    for &(idx, val) in &self.border_u_clean[c] {
                        dot_cr += val * self.border_v[r][idx];
                    }
                }
                let mut s_val = bs.b_mat[c * m + r] - 0.5 * (dot_rc + dot_cr);
                if r == c {
                    if bs.signs[r] > 0 {
                        s_val += dw;
                    } else {
                        s_val -= dc;
                    }
                }
                self.border_s_fac[c * m + r] = s_val;
                self.border_s_fac[r * m + c] = s_val;
            }
        }

        // 4. Symmetric Ruiz equilibration on dense S (2 passes).
        self.border_s_scale.clear();
        self.border_s_scale.resize(m, 1.0);
        let mut s_norm = vec![0.0_f64; m];
        for _ in 0..2 {
            s_norm.fill(0.0);
            for (c, norm_c) in s_norm.iter_mut().enumerate().take(m) {
                for r in 0..m {
                    let v = self.border_s_fac[c * m + r].abs();
                    if v > *norm_c {
                        *norm_c = v;
                    }
                }
            }
            for (i, norm_i) in s_norm.iter_mut().enumerate().take(m) {
                let d = if norm_i.is_finite() && *norm_i > 1e-12 {
                    1.0 / norm_i.sqrt()
                } else {
                    1.0
                };
                *norm_i = d;
                self.border_s_scale[i] *= d;
            }
            for c in 0..m {
                let dc_s = s_norm[c];
                for (r, &sr) in s_norm.iter().enumerate().take(m) {
                    self.border_s_fac[c * m + r] *= dc_s * sr;
                }
            }
        }

        // 5. Dense Bunch-Kaufman LBL^T on S_scaled.
        self.border_s_subdiag.clear();
        self.border_s_subdiag.resize(m, 0.0);
        self.border_s_piv_fwd.clear();
        self.border_s_piv_fwd.resize(m, 0);
        self.border_s_piv_inv.clear();
        self.border_s_piv_inv.resize(m, 0);

        let req =
            dense_lblt::cholesky_in_place_scratch::<usize, f64>(m, Par::Seq, Default::default());
        let mut mem = MemBuffer::new(req);
        let mut s_mat = MatMut::from_column_major_slice_mut(&mut self.border_s_fac, m, m);
        dense_lblt::cholesky_in_place(
            s_mat.rb_mut(),
            ColMut::from_slice_mut(&mut self.border_s_subdiag).as_diagonal_mut(),
            &mut self.border_s_piv_fwd,
            &mut self.border_s_piv_inv,
            Par::Seq,
            MemStack::new(&mut mem),
            Default::default(),
        );

        // 6. Count exact Sylvester inertia of S from 1×1 and 2×2 Bunch-Kaufman blocks.
        const ZERO_PIVOT_TOL: f64 = 1e-13;
        let mut n_pos = 0usize;
        let mut n_neg = 0usize;
        let mut n_zero = 0usize;
        let mut j = 0usize;
        while j < m {
            let b21 = self.border_s_subdiag[j];
            if b21 == 0.0 || j + 1 >= m {
                let d = self.border_s_fac[j * m + j];
                if !d.is_finite() || d.abs() <= ZERO_PIVOT_TOL {
                    n_zero += 1;
                } else if d > 0.0 {
                    n_pos += 1;
                } else {
                    n_neg += 1;
                }
                j += 1;
            } else {
                let a11 = self.border_s_fac[j * m + j];
                let a22 = self.border_s_fac[(j + 1) * m + (j + 1)];
                let det = a11 * a22 - b21 * b21;
                if !det.is_finite() {
                    n_zero += 2;
                } else if det < -ZERO_PIVOT_TOL * ZERO_PIVOT_TOL {
                    n_pos += 1;
                    n_neg += 1;
                } else {
                    let tr = a11 + a22;
                    let disc = ((a11 - a22) * (a11 - a22) + 4.0 * b21 * b21)
                        .max(0.0)
                        .sqrt();
                    for eig in [0.5 * (tr + disc), 0.5 * (tr - disc)] {
                        if !eig.is_finite() || eig.abs() <= ZERO_PIVOT_TOL {
                            n_zero += 1;
                        } else if eig > 0.0 {
                            n_pos += 1;
                        } else {
                            n_neg += 1;
                        }
                    }
                }
                j += 2;
            }
        }
        (
            in_k,
            KktInertia {
                n_pos,
                n_neg,
                n_zero,
            },
        )
    }

    /// Solve dense `S * y = rhs_y` in-place using the stored equilibrated Bunch-Kaufman `LBL^T`.
    fn solve_border_s_in_place(&self, rhs_y: &mut [f64]) {
        let m = self.border_m;
        debug_assert_eq!(rhs_y.len(), m);

        // Apply left Ruiz scaling + pivot permutation: w = P * (D_s * rhs_y)
        let mut w = vec![0.0_f64; m];
        for (i, wi) in w.iter_mut().enumerate().take(m) {
            let orig = self.border_s_piv_fwd[i];
            *wi = rhs_y[orig] * self.border_s_scale[orig];
        }

        // Forward solve L w = w (unit lower triangular, column-major in border_s_fac)
        for c in 0..m {
            let wc = w[c];
            if wc != 0.0 {
                let col_off = c * m;
                for (r, wr) in w.iter_mut().enumerate().take(m).skip(c + 1) {
                    *wr -= self.border_s_fac[col_off + r] * wc;
                }
            }
        }

        // Block-diagonal solve B w = w (1×1 and 2×2 pivots)
        let mut j = 0usize;
        while j < m {
            let b21 = self.border_s_subdiag[j];
            if b21 == 0.0 || j + 1 >= m {
                let d = self.border_s_fac[j * m + j];
                w[j] = if d.abs() > 1e-30 { w[j] / d } else { 0.0 };
                j += 1;
            } else {
                let a11 = self.border_s_fac[j * m + j];
                let a22 = self.border_s_fac[(j + 1) * m + (j + 1)];
                let det = a11 * a22 - b21 * b21;
                if det.abs() > 1e-30 {
                    let y0 = w[j];
                    let y1 = w[j + 1];
                    let inv_det = 1.0 / det;
                    w[j] = (a22 * y0 - b21 * y1) * inv_det;
                    w[j + 1] = (-b21 * y0 + a11 * y1) * inv_det;
                } else {
                    w[j] = 0.0;
                    w[j + 1] = 0.0;
                }
                j += 2;
            }
        }

        // Backward solve L^T w = w
        for c in (0..m).rev() {
            let col_off = c * m;
            let mut acc = w[c];
            for (r, &wr) in w.iter().enumerate().take(m).skip(c + 1) {
                acc -= self.border_s_fac[col_off + r] * wr;
            }
            w[c] = acc;
        }

        // Unpermute and apply right Ruiz scaling: y = D_s * P^T * w
        for (i, &wi) in w.iter().enumerate().take(m) {
            let orig = self.border_s_piv_fwd[i];
            rhs_y[orig] = wi * self.border_s_scale[orig];
        }
    }

    /// Solve the optionally bordered KKT system in-place:
    /// ```text
    /// [ K_4N    U ] [ dx ] = [ rhs_x ]
    /// [ U^T     B ] [ dy ]   [ rhs_y ]
    /// ```
    pub(crate) fn solve_bordered_in_place(
        &mut self,
        rhs_x: &mut [f64],
        rhs_y: &mut [f64],
        use_parallel: bool,
        max_refine: usize,
    ) {
        if self.border_m == 0 {
            self.solve_in_place(rhs_x, use_parallel, max_refine);
            return;
        }

        let m = self.border_m;
        debug_assert_eq!(rhs_y.len(), m);
        // Ensure locked DOFs have zero RHS.
        for (idx, rx) in rhs_x.iter_mut().enumerate().take(self.dim) {
            if self.locked_dofs[idx] {
                *rx = 0.0;
            }
        }

        // 1. z = K_4N^{-1} rhs_x
        self.solve_in_place(rhs_x, use_parallel, max_refine);

        // 2. rhs_y <- rhs_y - U^T z
        for (j, ry) in rhs_y.iter_mut().enumerate().take(m) {
            let mut dot = 0.0;
            for &(idx, val) in &self.border_u_clean[j] {
                dot += val * rhs_x[idx];
            }
            *ry -= dot;
        }

        // 3. dy = S^{-1} (rhs_y - U^T z)
        self.solve_border_s_in_place(rhs_y);

        // 4. dx = z - V dy
        for (j, &dy_j) in rhs_y.iter().enumerate().take(m) {
            if dy_j != 0.0 {
                let v_col = &self.border_v[j];
                for i in 0..self.dim {
                    rhs_x[i] -= dy_j * v_col[i];
                }
            }
        }
    }

    /// Apply `L B L^T` solve to `buf` (in bus-permuted order) using `self.piv_fwd/piv_inv`
    /// and our fused custom supernodal triangular solver.
    fn apply_lblt_solve(&mut self, buf_is_sol: bool, use_parallel: bool) {
        let src = if buf_is_sol {
            &self.sol_perm
        } else {
            &self.res_perm
        };
        for i in 0..self.dim {
            self.tmp_piv[i] = src[self.piv_fwd[i]];
        }
        self.lblt_plan.solve_in_place_pivoted(
            &self.symbolic,
            &self.l_values,
            &self.subdiag,
            &self.piv_inv,
            &mut self.tmp_piv,
            use_parallel,
        );
        let dst = if buf_is_sol {
            &mut self.sol_perm
        } else {
            &mut self.res_perm
        };
        for (i, d) in dst.iter_mut().enumerate().take(self.dim) {
            *d = self.tmp_piv[self.piv_inv[i]];
        }
    }

    /// Solve `K x = rhs` in-place on an unpermuted `4N` bus-ordered vector `rhs`,
    /// with optional iterative refinement steps in the equilibrated coordinates.
    pub(crate) fn solve_in_place(
        &mut self,
        rhs: &mut [f64],
        use_parallel: bool,
        max_refine: usize,
    ) {
        debug_assert_eq!(rhs.len(), self.dim);
        // Permute and apply left Ruiz scaling `rhs_perm = D * P * rhs`
        for p in 0..self.n_bus {
            let b = self.bus_perm[p];
            let src = 4 * b;
            let dst = 4 * p;
            self.rhs_perm[dst] = rhs[src] * self.scale_perm[dst];
            self.rhs_perm[dst + 1] = rhs[src + 1] * self.scale_perm[dst + 1];
            self.rhs_perm[dst + 2] = rhs[src + 2] * self.scale_perm[dst + 2];
            self.rhs_perm[dst + 3] = rhs[src + 3] * self.scale_perm[dst + 3];
        }

        self.solve_scaled(use_parallel, max_refine);
        // Apply right Ruiz scaling and unpermute back to original bus order: `x = P^T * D * y`
        for p in 0..self.n_bus {
            let b = self.bus_perm[p];
            let src = 4 * p;
            let dst = 4 * b;
            rhs[dst] = self.sol_perm[src] * self.scale_perm[src];
            rhs[dst + 1] = self.sol_perm[src + 1] * self.scale_perm[src + 1];
            rhs[dst + 2] = self.sol_perm[src + 2] * self.scale_perm[src + 2];
            rhs[dst + 3] = self.sol_perm[src + 3] * self.scale_perm[src + 3];
        }
    }

    fn solve_scaled(&mut self, use_parallel: bool, max_refine: usize) {
        self.sol_perm.copy_from_slice(&self.rhs_perm);
        self.apply_lblt_solve(true, use_parallel);

        if max_refine > 0 {
            let rhs_norm = self
                .rhs_perm
                .iter()
                .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
            let tol = 1e-9 * (1.0 + rhs_norm);
            for _ in 0..max_refine {
                // res_perm = rhs_perm - A_scaled * sol_perm
                self.sym_matvec_perm();
                let mut res_norm = 0.0_f64;
                for i in 0..self.dim {
                    let r = self.rhs_perm[i] - self.res_perm[i];
                    self.res_perm[i] = r;
                    res_norm = res_norm.max(r.abs());
                }
                if !res_norm.is_finite() || res_norm <= tol {
                    break;
                }
                self.apply_lblt_solve(false, use_parallel);
                let mut corr_ok = true;
                for &c in &self.res_perm {
                    if !c.is_finite() {
                        corr_ok = false;
                        break;
                    }
                }
                if !corr_ok {
                    break;
                }
                for i in 0..self.dim {
                    self.sol_perm[i] += self.res_perm[i];
                }
            }
        }
    }

    /// Compute `self.res_perm = A_scaled * self.sol_perm` using the stored lower triangle.
    fn sym_matvec_perm(&mut self) {
        self.res_perm.fill(0.0);
        for col in 0..self.dim {
            let x_c = self.sol_perm[col];
            let start = self.col_ptr[col];
            let end = self.col_ptr[col + 1];
            let mut sum_col = 0.0_f64;
            for idx in start..end {
                let row = self.row_idx[idx];
                let val = self.a_scaled[idx];
                if row == col {
                    sum_col += val * x_c;
                } else {
                    self.res_perm[row] += val * x_c;
                    sum_col += val * self.sol_perm[row];
                }
            }
            self.res_perm[col] += sum_col;
        }
    }
}

/// Scalar ordering preserves the sparsity of bid, ramp and zonal reserve
/// rows. Forming a Schur complement on these rows can make it dense.
pub(super) struct AugmentedKkt {
    factor: CondensedKkt,
    order: Vec<usize>,
    positions: Vec<usize>,
    primal: usize,
}
impl AugmentedKkt {
    pub(super) fn new(
        primal: usize,
        dim: usize,
        entries: &[(usize, usize)],
    ) -> Result<Self, String> {
        let mut regularize = vec![false; primal];
        let mut graph = vec![Vec::new(); dim];
        for &(i, j) in entries {
            if i < primal && j < primal {
                regularize[i] = true;
                regularize[j] = true;
            }
            if i != j {
                graph[i].push(j);
                graph[j].push(i);
            }
        }
        let (order, inv) = amd_order_graph(&graph)?;
        let mut cols = vec![0];
        let mut rows = Vec::with_capacity(entries.len() + dim);
        let mut signs = Vec::with_capacity(dim);
        for (c, &j) in order.iter().enumerate() {
            let neighbors = &mut graph[j];
            neighbors.iter_mut().for_each(|i| *i = inv[*i]);
            neighbors.retain(|&i| i > c);
            neighbors.sort_unstable();
            neighbors.dedup();
            rows.push(c);
            rows.extend_from_slice(neighbors);
            cols.push(rows.len());
            signs.push(if j < primal {
                i8::from(regularize[j])
            } else {
                -1
            });
        }
        drop(graph);
        let positions = entries
            .iter()
            .map(|&(i, j)| {
                let c = inv[i].min(inv[j]);
                let r = inv[i].max(inv[j]);
                cols[c]
                    + rows[cols[c]..cols[c + 1]]
                        .binary_search(&r)
                        .expect("KKT entry")
            })
            .collect();
        let factor = CondensedKkt::from_pattern(cols, rows, signs)?;
        Ok(Self {
            factor,
            order,
            positions,
            primal,
        })
    }
    pub(super) fn assemble(&mut self, diag: &[f64], values: impl Iterator<Item = f64>) {
        let f = &mut self.factor;
        f.a_values.fill(0.);
        for (i, &j) in self.order.iter().enumerate() {
            f.a_values[f.col_ptr[i]] = diag[j];
        }
        for (&pos, value) in self.positions.iter().zip(values) {
            f.a_values[pos] += value;
        }
    }
    pub(super) fn factorize(&mut self, dw: f64, dc: f64) -> bool {
        self.factorize_with(dw, dc, std::iter::empty())
    }

    // Remap gathers and scatters directly to the full Newton vectors.
    pub(super) fn restore_indices(&mut self, n: usize, full: &[usize]) -> Vec<usize> {
        let mut positions = vec![0; n];
        for (i, j) in self.order.iter_mut().enumerate() {
            if *j < self.primal {
                *j = full[*j];
                positions[*j] = self.factor.perm_diag_idx[i];
            } else {
                *j += n - self.primal;
            }
        }
        positions
    }

    pub(super) fn factorize_with(
        &mut self,
        dw: f64,
        dc: f64,
        diagonals: impl Iterator<Item = (usize, f64)>,
    ) -> bool {
        // The nonlinear block needs inertia correction. Penalizing every
        // epigraph and reserve column as well can stall a bid at its kink.
        let f = &mut self.factor;
        f.apply_shifts(dw, dc);
        for (i, d) in diagonals {
            f.a_scaled[i] = d;
        }
        let inertia = f.factorize_shifted(true);
        inertia.n_pos == self.primal && inertia.n_neg == self.order.len() - self.primal
    }
    pub(super) fn solve(&mut self, rhs: &mut [f64]) {
        let f = &mut self.factor;
        for (i, &j) in self.order.iter().enumerate() {
            f.rhs_perm[i] = f.scale_perm[i] * rhs[j];
        }
        f.solve_scaled(true, 2);
        for (i, &j) in self.order.iter().enumerate() {
            rhs[j] = f.scale_perm[i] * f.sol_perm[i];
        }
    }
}
