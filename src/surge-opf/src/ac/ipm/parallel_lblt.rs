// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Elimination-tree-parallel supernodal intranodal Bunch-Kaufman `LBL^T` factorization.
//!
//! Replaces `faer`'s sequential outer loop over supernodes with a recursive
//! `rayon::join` traversal of the supernodal elimination tree, combined with:
//!
//! 1. **Pre-computed active descendant lists** (`updates_for[s]`): eliminates all
//!    runtime `partition_point` binary searches and empty descendant skips.
//! 2. **Cache-hot per-supernode zeroing**: each supernode zeroes only its own `Ls`
//!    panel right before assembling it (no cold 100 MB `fill(0.0)` sweep).
//! 3. **Zero per-iteration heap allocations**: thread-local scratch buffers reused
//!    across supernodes and iterations.
//! 4. **Fused exact Sylvester inertia counting**: computes `(n_pos, n_neg, n_zero)`
//!    while each supernode's `B` diagonal/subdiagonal is hot in L1 cache.

use std::cell::RefCell;

use faer::dyn_stack::{MemBuffer, MemStack, StackReq};
use faer::linalg::cholesky::lblt::factor as dense_lblt;
use faer::linalg::matmul;
use faer::linalg::matmul::triangular;
use faer::linalg::triangular_solve;
use faer::perm::permute_cols_in_place;
use faer::prelude::{Reborrow, ReborrowMut};
use faer::sparse::SparseColMatRef;
use faer::sparse::linalg::cholesky::supernodal::SymbolicSupernodalCholesky;
use faer::{Accum, ColMut, MatMut, MatRef, Par};

use super::kkt::KktInertia;

const NONE_LOCAL: isize = -1;

/// Pre-indexed active descendant contribution `d → s`.
#[derive(Copy, Clone)]
struct DescUpdate {
    d: usize,
    d_pattern_start: usize,
    d_pattern_mid_len: usize,
}

/// Pre-analyzed supernodal elimination tree and active update schedule.
pub(crate) struct ParallelLbltPlan {
    dim: usize,
    n_supernodes: usize,
    /// Children of each supernode in the supernodal elimination tree.
    children: Vec<Vec<usize>>,
    /// Root supernodes (one per connected component of the graph).
    roots: Vec<usize>,
    /// Pre-computed active descendant updates for each supernode `s` (only `mid_len > 0`).
    updates_for: Vec<Vec<DescUpdate>>,
    /// Estimated flop count for each supernode's subtree (for parallel split decisions).
    subtree_flops: Vec<u64>,
    /// Total estimated flops across the whole matrix.
    total_flops: u64,
    /// Minimum subtree flops to spawn a `rayon::join` task.
    par_threshold: u64,
    /// Scratch buffer size needed per worker thread for dense `cholesky_in_place` + `permute_cols`.
    dense_scratch_req: StackReq,
}

/// Raw pointer wrapper asserting disjoint-slice access across distinct supernodes.
#[derive(Copy, Clone)]
struct SyncMutPtr<T>(*mut T);
unsafe impl<T> Send for SyncMutPtr<T> {}
unsafe impl<T> Sync for SyncMutPtr<T> {}

/// Per-thread reusable scratch buffers for zero-allocation parallel subtree factorization.
struct ThreadScratch {
    global_to_local: Vec<isize>,
    tmp: Vec<f64>,
    tmp2: Vec<f64>,
    dense_mem: MemBuffer,
    dense_req_bytes: usize,
}

thread_local! {
    static WORKER_SCRATCH: RefCell<Option<ThreadScratch>> = const { RefCell::new(None) };
    static FWD_SCRATCH: RefCell<Option<FwdBoundaryScratch>> = const { RefCell::new(None) };
}

/// Per-thread reusable sparse accumulator for boundary updates in parallel forward `L^{-1}` solve.
struct FwdBoundaryScratch {
    acc: Vec<f64>,
    mark: Vec<u32>,
    tag: u32,
}

impl ParallelLbltPlan {
    /// Build the supernodal elimination tree and pre-compute all active descendant updates.
    pub(crate) fn build(symbolic: &SymbolicSupernodalCholesky<usize>) -> Self {
        let dim = symbolic.nrows();
        let n_supernodes = symbolic.n_supernodes();
        let s_begin = symbolic.supernode_begin();
        let s_end = symbolic.supernode_end();
        let col_ptr_row = symbolic.col_ptr_for_row_idx();
        let row_idx = symbolic.row_idx();

        // Map every column 0..dim to its owning supernode
        let mut col_to_s = vec![0usize; dim];
        for s in 0..n_supernodes {
            col_to_s[s_begin[s]..s_end[s]].fill(s);
        }

        // Build supernode elimination tree: parent(s) = col_to_s[s_pattern[0]]
        let mut parent = vec![usize::MAX; n_supernodes];
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); n_supernodes];
        let mut roots = Vec::new();
        for s in 0..n_supernodes {
            let pat = &row_idx[col_ptr_row[s]..col_ptr_row[s + 1]];
            if let Some(&first_row) = pat.first() {
                let p = col_to_s[first_row];
                parent[s] = p;
                children[p].push(s);
            } else {
                roots.push(s);
            }
        }

        // Pre-compute active descendant updates for every supernode `s` by scanning each
        // supernode `d`'s row pattern once (O(nnz(L)) total!).
        let mut updates_for: Vec<Vec<DescUpdate>> = vec![Vec::new(); n_supernodes];
        for d in 0..n_supernodes {
            let pat = &row_idx[col_ptr_row[d]..col_ptr_row[d + 1]];
            let mut pos = 0usize;
            while pos < pat.len() {
                let target_s = col_to_s[pat[pos]];
                let target_end = s_end[target_s];
                let start = pos;
                while pos < pat.len() && pat[pos] < target_end {
                    pos += 1;
                }
                updates_for[target_s].push(DescUpdate {
                    d,
                    d_pattern_start: start,
                    d_pattern_mid_len: pos - start,
                });
            }
        }

        // Estimate flops per supernode and accumulate bottom-up into subtree_flops
        let mut node_flops = vec![0u64; n_supernodes];
        let mut max_s_ncols = 0usize;
        let mut max_s_nrows = 0usize;
        for s in 0..n_supernodes {
            let s_ncols = s_end[s] - s_begin[s];
            let s_pat_len = col_ptr_row[s + 1] - col_ptr_row[s];
            max_s_ncols = max_s_ncols.max(s_ncols);
            max_s_nrows = max_s_nrows.max(s_ncols + s_pat_len);
            let mut flops = (s_ncols as u64) * (s_ncols as u64) * (s_ncols as u64) / 3
                + (s_pat_len as u64) * (s_ncols as u64) * (s_ncols as u64);
            for upd in &updates_for[s] {
                let d_ncols = (s_end[upd.d] - s_begin[upd.d]) as u64;
                let d_rem =
                    ((col_ptr_row[upd.d + 1] - col_ptr_row[upd.d]) - upd.d_pattern_start) as u64;
                let mid = upd.d_pattern_mid_len as u64;
                flops += 2 * d_rem * mid * d_ncols;
            }
            node_flops[s] = flops.max(1);
        }

        let mut subtree_flops = node_flops;
        for s in 0..n_supernodes {
            let p = parent[s];
            if p != usize::MAX {
                subtree_flops[p] = subtree_flops[p].saturating_add(subtree_flops[s]);
            }
        }
        let total_flops: u64 = roots.iter().map(|&r| subtree_flops[r]).sum();
        // Spawn coarse parallel tasks for subtrees with enough work to amortize rayon::join
        let par_threshold = (total_flops / 128).max(100_000);

        let dense_scratch_req = StackReq::any_of(&[
            dense_lblt::cholesky_in_place_scratch::<usize, f64>(
                max_s_ncols,
                Par::rayon(0),
                Default::default(),
            ),
            faer::perm::permute_cols_in_place_scratch::<usize, f64>(max_s_nrows, max_s_ncols),
        ]);

        Self {
            dim,
            n_supernodes,
            children,
            roots,
            updates_for,
            subtree_flops,
            total_flops,
            par_threshold,
            dense_scratch_req,
        }
    }

    #[inline]
    pub(crate) fn total_flops(&self) -> u64 {
        self.total_flops
    }

    /// Execute the supernodal intranodal Bunch-Kaufman `LBL^T` factorization in parallel
    /// across independent elimination-tree subtrees, returning exact Sylvester inertia.
    pub(crate) fn factorize(
        &self,
        symbolic: &SymbolicSupernodalCholesky<usize>,
        a_lower: SparseColMatRef<'_, usize, f64>,
        l_values: &mut [f64],
        subdiag: &mut [f64],
        piv_fwd: &mut [usize],
        piv_inv: &mut [usize],
        use_parallel: bool,
    ) -> KktInertia {
        debug_assert_eq!(a_lower.nrows(), self.dim);
        debug_assert_eq!(l_values.len(), symbolic.len_val());
        debug_assert_eq!(subdiag.len(), self.dim);
        debug_assert_eq!(piv_fwd.len(), self.dim);
        debug_assert_eq!(piv_inv.len(), self.dim);

        let l_ptr = SyncMutPtr(l_values.as_mut_ptr());
        let sd_ptr = SyncMutPtr(subdiag.as_mut_ptr());
        let pf_ptr = SyncMutPtr(piv_fwd.as_mut_ptr());
        let pi_ptr = SyncMutPtr(piv_inv.as_mut_ptr());

        if !use_parallel || self.total_flops < 2 * self.par_threshold {
            // Sequential fast path (avoids rayon dispatch on small grids)
            let mut total = KktInertia {
                n_pos: 0,
                n_neg: 0,
                n_zero: 0,
            };
            for s in 0..self.n_supernodes {
                let inc = self.factor_supernode(
                    s,
                    symbolic,
                    a_lower,
                    l_ptr,
                    sd_ptr,
                    pf_ptr,
                    pi_ptr,
                    Par::Seq,
                );
                total.n_pos += inc.n_pos;
                total.n_neg += inc.n_neg;
                total.n_zero += inc.n_zero;
            }
            return total;
        }

        // Parallel elimination-tree recursion across roots
        self.factor_roots_parallel(
            &self.roots,
            symbolic,
            a_lower,
            l_ptr,
            sd_ptr,
            pf_ptr,
            pi_ptr,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn factor_roots_parallel(
        &self,
        nodes: &[usize],
        symbolic: &SymbolicSupernodalCholesky<usize>,
        a_lower: SparseColMatRef<'_, usize, f64>,
        l_ptr: SyncMutPtr<f64>,
        sd_ptr: SyncMutPtr<f64>,
        pf_ptr: SyncMutPtr<usize>,
        pi_ptr: SyncMutPtr<usize>,
    ) -> KktInertia {
        match nodes.len() {
            0 => KktInertia {
                n_pos: 0,
                n_neg: 0,
                n_zero: 0,
            },
            1 => self.factor_subtree(nodes[0], symbolic, a_lower, l_ptr, sd_ptr, pf_ptr, pi_ptr),
            _ => {
                // Split node list into two balanced work halves
                let total_w: u64 = nodes.iter().map(|&c| self.subtree_flops[c]).sum();
                if total_w < self.par_threshold {
                    let mut acc = KktInertia {
                        n_pos: 0,
                        n_neg: 0,
                        n_zero: 0,
                    };
                    for &c in nodes {
                        let inc = self.factor_subtree_seq(
                            c, symbolic, a_lower, l_ptr, sd_ptr, pf_ptr, pi_ptr,
                        );
                        acc.n_pos += inc.n_pos;
                        acc.n_neg += inc.n_neg;
                        acc.n_zero += inc.n_zero;
                    }
                    return acc;
                }
                let mut split = 1usize;
                let mut left_w = self.subtree_flops[nodes[0]];
                while split + 1 < nodes.len() && left_w * 2 < total_w {
                    left_w += self.subtree_flops[nodes[split]];
                    split += 1;
                }
                let (left, right) = nodes.split_at(split);
                let (a, b) = rayon::join(
                    || {
                        self.factor_roots_parallel(
                            left, symbolic, a_lower, l_ptr, sd_ptr, pf_ptr, pi_ptr,
                        )
                    },
                    || {
                        self.factor_roots_parallel(
                            right, symbolic, a_lower, l_ptr, sd_ptr, pf_ptr, pi_ptr,
                        )
                    },
                );
                KktInertia {
                    n_pos: a.n_pos + b.n_pos,
                    n_neg: a.n_neg + b.n_neg,
                    n_zero: a.n_zero + b.n_zero,
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn factor_subtree(
        &self,
        s: usize,
        symbolic: &SymbolicSupernodalCholesky<usize>,
        a_lower: SparseColMatRef<'_, usize, f64>,
        l_ptr: SyncMutPtr<f64>,
        sd_ptr: SyncMutPtr<f64>,
        pf_ptr: SyncMutPtr<usize>,
        pi_ptr: SyncMutPtr<usize>,
    ) -> KktInertia {
        if self.subtree_flops[s] < self.par_threshold {
            return self.factor_subtree_seq(s, symbolic, a_lower, l_ptr, sd_ptr, pf_ptr, pi_ptr);
        }

        // First factor all children (in parallel when multiple heavy children exist)
        let ch = &self.children[s];
        let mut acc =
            self.factor_roots_parallel(ch, symbolic, a_lower, l_ptr, sd_ptr, pf_ptr, pi_ptr);

        // Now all strict descendants of `s` are complete; factor supernode `s` itself.
        // Use intra-node BLAS-3 parallelism on wide ancestor/root supernodes.
        let s_ncols = symbolic.supernode_end()[s] - symbolic.supernode_begin()[s];
        let node_par = if s_ncols >= 80 {
            Par::rayon(0)
        } else {
            Par::Seq
        };
        let inc = self.factor_supernode(
            s, symbolic, a_lower, l_ptr, sd_ptr, pf_ptr, pi_ptr, node_par,
        );
        acc.n_pos += inc.n_pos;
        acc.n_neg += inc.n_neg;
        acc.n_zero += inc.n_zero;
        acc
    }

    #[allow(clippy::too_many_arguments)]
    fn factor_subtree_seq(
        &self,
        s: usize,
        symbolic: &SymbolicSupernodalCholesky<usize>,
        a_lower: SparseColMatRef<'_, usize, f64>,
        l_ptr: SyncMutPtr<f64>,
        sd_ptr: SyncMutPtr<f64>,
        pf_ptr: SyncMutPtr<usize>,
        pi_ptr: SyncMutPtr<usize>,
    ) -> KktInertia {
        let mut acc = KktInertia {
            n_pos: 0,
            n_neg: 0,
            n_zero: 0,
        };
        for &c in &self.children[s] {
            let inc = self.factor_subtree_seq(c, symbolic, a_lower, l_ptr, sd_ptr, pf_ptr, pi_ptr);
            acc.n_pos += inc.n_pos;
            acc.n_neg += inc.n_neg;
            acc.n_zero += inc.n_zero;
        }
        let inc = self.factor_supernode(
            s,
            symbolic,
            a_lower,
            l_ptr,
            sd_ptr,
            pf_ptr,
            pi_ptr,
            Par::Seq,
        );
        acc.n_pos += inc.n_pos;
        acc.n_neg += inc.n_neg;
        acc.n_zero += inc.n_zero;
        acc
    }

    /// Factor a single supernode `s` using thread-local scratch buffers and fused inertia counting.
    #[allow(clippy::too_many_arguments)]
    fn factor_supernode(
        &self,
        s: usize,
        symbolic: &SymbolicSupernodalCholesky<usize>,
        a_lower: SparseColMatRef<'_, usize, f64>,
        l_ptr: SyncMutPtr<f64>,
        sd_ptr: SyncMutPtr<f64>,
        pf_ptr: SyncMutPtr<usize>,
        pi_ptr: SyncMutPtr<usize>,
        par: Par,
    ) -> KktInertia {
        let s_begin = symbolic.supernode_begin();
        let s_end_arr = symbolic.supernode_end();
        let col_ptr_row = symbolic.col_ptr_for_row_idx();
        let col_ptr_val = symbolic.col_ptr_for_val();
        let row_idx = symbolic.row_idx();

        let s_start = s_begin[s];
        let s_end = s_end_arr[s];
        let s_ncols = s_end - s_start;
        let s_pattern = &row_idx[col_ptr_row[s]..col_ptr_row[s + 1]];
        let s_nrows = s_pattern.len() + s_ncols;
        let val_start = col_ptr_val[s];
        let val_len = col_ptr_val[s + 1] - val_start;

        // SAFETY: Every supernode `s` owns a strictly disjoint range of `l_values`, `subdiag`,
        // `piv_fwd`, and `piv_inv`, and all strict descendants `d` in `updates_for[s]` have
        // already finished executing and are only read immutably.
        let ls_slice = unsafe { std::slice::from_raw_parts_mut(l_ptr.0.add(val_start), val_len) };
        ls_slice.fill(0.0);
        let s_subdiag = unsafe { std::slice::from_raw_parts_mut(sd_ptr.0.add(s_start), s_ncols) };
        let s_pf = unsafe { std::slice::from_raw_parts_mut(pf_ptr.0.add(s_start), s_ncols) };
        let s_pi = unsafe { std::slice::from_raw_parts_mut(pi_ptr.0.add(s_start), s_ncols) };

        let dim = self.dim;
        let req_bytes = self.dense_scratch_req.size_bytes();
        let dense_req = self.dense_scratch_req;

        // Take scratch out of thread-local RefCell so nested rayon work-stealing inside
        // intra-node BLAS-3 (`Par::rayon(0)`) can never trigger a re-entrant BorrowMutError.
        let mut scratch = WORKER_SCRATCH
            .with(|cell| cell.borrow_mut().take())
            .unwrap_or_else(|| ThreadScratch {
                global_to_local: vec![NONE_LOCAL; dim],
                tmp: Vec::new(),
                tmp2: Vec::new(),
                dense_mem: MemBuffer::new(dense_req),
                dense_req_bytes: req_bytes,
            });
        if scratch.global_to_local.len() < dim {
            scratch.global_to_local.resize(dim, NONE_LOCAL);
        }
        if scratch.dense_req_bytes < req_bytes {
            scratch.dense_mem = MemBuffer::new(dense_req);
            scratch.dense_req_bytes = req_bytes;
        }

        let g2l = &mut scratch.global_to_local;
        for (i, &row) in s_pattern.iter().enumerate() {
            g2l[row] = (i + s_ncols) as isize;
        }

        let mut ls = MatMut::from_column_major_slice_mut(ls_slice, s_nrows, s_ncols);

        // 1. Scatter original entries of A_lower into Ls
        for j in s_start..s_end {
            let j_shifted = j - s_start;
            for (i, &val) in a_lower.row_idx_of_col(j).zip(a_lower.val_of_col(j).iter()) {
                if i < j {
                    continue;
                }
                let ix = if i >= s_end {
                    g2l[i] as usize
                } else {
                    i - s_start
                };
                ls[(ix, j_shifted)] += val;
            }
        }

        // 2. Accumulate updates from pre-computed active descendants `d -> s`
        for upd in &self.updates_for[s] {
            let d = upd.d;
            let d_start = s_begin[d];
            let d_end = s_end_arr[d];
            let d_ncols = d_end - d_start;
            let d_pattern = &row_idx[col_ptr_row[d]..col_ptr_row[d + 1]];
            let d_nrows = d_pattern.len() + d_ncols;
            let d_val_start = col_ptr_val[d];
            let d_val_len = col_ptr_val[d + 1] - d_val_start;

            let ld_slice =
                unsafe { std::slice::from_raw_parts(l_ptr.0.add(d_val_start), d_val_len) };
            let ld = MatRef::from_column_major_slice(ld_slice, d_nrows, d_ncols);
            let d_subdiag = unsafe { std::slice::from_raw_parts(sd_ptr.0.add(d_start), d_ncols) };

            let p_start = upd.d_pattern_start;
            let mid_len = upd.d_pattern_mid_len;
            let p_mid = p_start + mid_len;

            let (ld_top, ld_tail) = ld.split_at_row(d_ncols);
            let (_, ld_mid_bot) = ld_tail.split_at_row(p_start);
            let (ld_mid, ld_bot) = ld_mid_bot.split_at_row(mid_len);

            let tmp_len = ld_mid_bot.nrows() * mid_len;
            if scratch.tmp.len() < tmp_len {
                scratch.tmp.resize(tmp_len, 0.0);
            }
            let tmp2_len = d_ncols * mid_len;
            if scratch.tmp2.len() < tmp2_len {
                scratch.tmp2.resize(tmp2_len, 0.0);
            }

            // Ld_mid_x_D stored transposed in tmp2 (d_ncols × mid_len col-major => transposed is mid_len × d_ncols)
            let mut ld_mid_x_d_t = MatMut::from_column_major_slice_mut(
                &mut scratch.tmp2[..tmp2_len],
                d_ncols,
                mid_len,
            );
            let mut j = 0usize;
            while j < d_ncols {
                let sd = d_subdiag[j];
                if sd == 0.0 || j + 1 >= d_ncols {
                    let dval = ld_top[(j, j)];
                    for i in 0..mid_len {
                        ld_mid_x_d_t[(j, i)] = ld_mid[(i, j)] * dval;
                    }
                    j += 1;
                } else {
                    let ak = ld_top[(j, j)];
                    let akp1 = ld_top[(j + 1, j + 1)];
                    for i in 0..mid_len {
                        let xk = ld_mid[(i, j)];
                        let xkp1 = ld_mid[(i, j + 1)];
                        ld_mid_x_d_t[(j, i)] = xk * ak + xkp1 * sd;
                        ld_mid_x_d_t[(j + 1, i)] = xkp1 * akp1 + xk * sd;
                    }
                    j += 2;
                }
            }

            let tmp_mat = MatMut::from_column_major_slice_mut(
                &mut scratch.tmp[..tmp_len],
                ld_mid_bot.nrows(),
                mid_len,
            );
            let (mut tmp_top, mut tmp_bot) = tmp_mat.split_at_row_mut(mid_len);

            triangular::matmul(
                tmp_top.rb_mut(),
                triangular::BlockStructure::TriangularLower,
                Accum::Replace,
                ld_mid,
                triangular::BlockStructure::Rectangular,
                ld_mid_x_d_t.rb(),
                triangular::BlockStructure::Rectangular,
                1.0,
                par,
            );
            if ld_bot.nrows() > 0 {
                matmul::matmul(
                    tmp_bot.rb_mut(),
                    Accum::Replace,
                    ld_bot,
                    ld_mid_x_d_t.rb(),
                    1.0,
                    par,
                );
            }

            // Scatter -tmp_top into lower triangle of Ls_top
            for (j_idx, &col_g) in d_pattern[p_start..p_mid].iter().enumerate() {
                let j_s = col_g - s_start;
                for (off, &row_g) in d_pattern[p_start + j_idx..p_mid].iter().enumerate() {
                    let i_idx = j_idx + off;
                    let i_s = row_g - s_start;
                    ls[(i_s, j_s)] -= tmp_top[(i_idx, j_idx)];
                }
            }
            // Scatter -tmp_bot into Ls_bot
            for (j_idx, &col_g) in d_pattern[p_start..p_mid].iter().enumerate() {
                let j_s = col_g - s_start;
                for (i_idx, &row_g) in d_pattern[p_mid..].iter().enumerate() {
                    let i_s = g2l[row_g] as usize;
                    ls[(i_s, j_s)] -= tmp_bot[(i_idx, j_idx)];
                }
            }
        }

        // 3. Dense Bunch-Kaufman LBL^T on Ls_top + inertia count + panel solve on Ls_bot
        let (mut ls_top, mut ls_bot) = ls.rb_mut().split_at_row_mut(s_ncols);
        let stack = MemStack::new(&mut scratch.dense_mem);
        let (_info, perm) = dense_lblt::cholesky_in_place(
            ls_top.rb_mut(),
            ColMut::from_slice_mut(s_subdiag).as_diagonal_mut(),
            s_pf,
            s_pi,
            par,
            stack,
            Default::default(),
        );

        // Zero strict upper triangle of Ls_top
        for c in 1..s_ncols {
            for r in 0..c {
                ls_top[(r, c)] = 0.0;
            }
        }

        // Permute columns of Ls_bot to match intranodal pivot perm
        if !s_pattern.is_empty() {
            permute_cols_in_place(ls_bot.rb_mut(), perm, MemStack::new(&mut scratch.dense_mem));
        }

        // Shift local pivot permutation to global indices
        for p in s_pf.iter_mut() {
            *p += s_start;
        }
        for p in s_pi.iter_mut() {
            *p += s_start;
        }

        // Triangular solve Ls_bot <- Ls_bot * Ls_top^{-T} and scale by B^{-1}
        if !s_pattern.is_empty() {
            triangular_solve::solve_unit_lower_triangular_in_place(
                ls_top.rb(),
                ls_bot.rb_mut().transpose_mut(),
                par,
            );
        }

        // Fused B^{-1} scaling on Ls_bot AND exact Sylvester inertia count!
        let mut n_pos = 0usize;
        let mut n_neg = 0usize;
        let mut n_zero = 0usize;
        let pat_len = s_pattern.len();
        let mut j = 0usize;
        while j < s_ncols {
            let b21 = s_subdiag[j];
            if b21 == 0.0 || j + 1 >= s_ncols {
                let d = ls_top[(j, j)];
                if !d.is_finite() || d.abs() <= 1e-14 {
                    n_zero += 1;
                } else if d > 0.0 {
                    n_pos += 1;
                } else {
                    n_neg += 1;
                }
                let inv_d = 1.0 / d;
                for i in 0..pat_len {
                    ls_bot[(i, j)] *= inv_d;
                }
                j += 1;
            } else {
                let a = ls_top[(j, j)];
                let c = ls_top[(j + 1, j + 1)];
                let det = a * c - b21 * b21;
                if !det.is_finite() || det.abs() <= 1e-28 {
                    n_zero += 2;
                } else if det < 0.0 {
                    n_pos += 1;
                    n_neg += 1;
                } else if a + c > 0.0 {
                    n_pos += 2;
                } else {
                    n_neg += 2;
                }
                let inv_b21 = 1.0 / b21;
                let d11 = a * inv_b21;
                let d22 = c * inv_b21;
                let inv_denom = 1.0 / (d11 * d22 - 1.0);
                for i in 0..pat_len {
                    let xk = ls_bot[(i, j)] * inv_b21;
                    let xkp1 = ls_bot[(i, j + 1)] * inv_b21;
                    ls_bot[(i, j)] = (d22 * xk - xkp1) * inv_denom;
                    ls_bot[(i, j + 1)] = (d11 * xkp1 - xk) * inv_denom;
                }
                j += 2;
            }
        }

        // Clear g2l entries touched by this supernode and return scratch to thread-local cache
        for &row in s_pattern {
            g2l[row] = NONE_LOCAL;
        }
        WORKER_SCRATCH.with(|cell| {
            *cell.borrow_mut() = Some(scratch);
        });

        KktInertia {
            n_pos,
            n_neg,
            n_zero,
        }
    }

    /// Fast, zero-copy supernodal `L B L^T` solve in-place on `y` (already in
    /// intranodal-pivoted order):
    /// 1. Bottom-up elimination-tree-parallel forward substitution `L^{-1}` with fused `B^{-1}`.
    /// 2. Top-down elimination-tree-parallel backward substitution `L^{-T}`.
    pub(crate) fn solve_in_place_pivoted(
        &self,
        symbolic: &SymbolicSupernodalCholesky<usize>,
        l_values: &[f64],
        subdiag: &[f64],
        piv_inv: &[usize],
        y: &mut [f64],
        use_parallel: bool,
    ) {
        let s_begin = symbolic.supernode_begin();
        let s_end_arr = symbolic.supernode_end();
        let col_ptr_row = symbolic.col_ptr_for_row_idx();
        let col_ptr_val = symbolic.col_ptr_for_val();
        let row_idx = symbolic.row_idx();

        // 1. Forward substitution L^{-1} with fused B^{-1} per supernode
        if !use_parallel || self.total_flops < 2 * self.par_threshold {
            for s in 0..self.n_supernodes {
                Self::forward_supernode_direct(
                    s,
                    s_begin,
                    s_end_arr,
                    col_ptr_row,
                    col_ptr_val,
                    row_idx,
                    l_values,
                    subdiag,
                    piv_inv,
                    y,
                );
            }
        } else {
            let y_ptr = SyncMutPtr(y.as_mut_ptr());
            let _ = self.forward_roots_parallel(
                &self.roots,
                self.dim,
                symbolic,
                l_values,
                subdiag,
                piv_inv,
                y_ptr,
            );
        }

        // 2. Backward substitution L^{-T} (top-down parallel across independent subtrees)
        if !use_parallel || self.total_flops < 2 * self.par_threshold {
            for s in (0..self.n_supernodes).rev() {
                Self::backward_supernode(
                    s,
                    s_begin,
                    s_end_arr,
                    col_ptr_row,
                    col_ptr_val,
                    row_idx,
                    l_values,
                    piv_inv,
                    SyncMutPtr(y.as_mut_ptr()),
                );
            }
        } else {
            let y_ptr = SyncMutPtr(y.as_mut_ptr());
            self.backward_roots_parallel(&self.roots, symbolic, l_values, piv_inv, y_ptr);
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn forward_supernode_direct(
        s: usize,
        s_begin: &[usize],
        s_end_arr: &[usize],
        col_ptr_row: &[usize],
        col_ptr_val: &[usize],
        row_idx: &[usize],
        l_values: &[f64],
        subdiag: &[f64],
        piv_inv: &[usize],
        y: &mut [f64],
    ) {
        let s_start = s_begin[s];
        let s_end = s_end_arr[s];
        let k = s_end - s_start;
        let s_pattern = &row_idx[col_ptr_row[s]..col_ptr_row[s + 1]];
        let nrows = k + s_pattern.len();
        let ls = &l_values[col_ptr_val[s]..col_ptr_val[s + 1]];

        for j in 0..k {
            let xj = y[s_start + j];
            if xj != 0.0 {
                let col = &ls[j * nrows..(j + 1) * nrows];
                for i in (j + 1)..k {
                    y[s_start + i] -= col[i] * xj;
                }
                let bot = &col[k..];
                for (r, &row) in s_pattern.iter().enumerate() {
                    y[piv_inv[row]] -= bot[r] * xj;
                }
            }
        }

        // Fused B_s^{-1} while ls_top and y[s_start..s_end] are L1-hot
        let sd = &subdiag[s_start..s_end];
        let mut j = 0usize;
        while j < k {
            let b21 = sd[j];
            if b21 == 0.0 || j + 1 >= k {
                y[s_start + j] /= ls[j * nrows + j];
                j += 1;
            } else {
                let a = ls[j * nrows + j];
                let c = ls[(j + 1) * nrows + (j + 1)];
                let inv_b21 = 1.0 / b21;
                let d11 = a * inv_b21;
                let d22 = c * inv_b21;
                let inv_denom = 1.0 / (d11 * d22 - 1.0);
                let y0 = y[s_start + j] * inv_b21;
                let y1 = y[s_start + j + 1] * inv_b21;
                y[s_start + j] = (d22 * y0 - y1) * inv_denom;
                y[s_start + j + 1] = (d11 * y1 - y0) * inv_denom;
                j += 2;
            }
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn forward_supernode_bounded(
        s: usize,
        limit: usize,
        s_begin: &[usize],
        s_end_arr: &[usize],
        col_ptr_row: &[usize],
        col_ptr_val: &[usize],
        row_idx: &[usize],
        l_values: &[f64],
        subdiag: &[f64],
        piv_inv: &[usize],
        y_ptr: SyncMutPtr<f64>,
        acc: &mut [f64],
        mark: &mut [u32],
        tag: u32,
        touched: &mut Vec<usize>,
    ) {
        let s_start = s_begin[s];
        let s_end = s_end_arr[s];
        let k = s_end - s_start;
        let s_pattern = &row_idx[col_ptr_row[s]..col_ptr_row[s + 1]];
        let nrows = k + s_pattern.len();
        let ls = &l_values[col_ptr_val[s]..col_ptr_val[s + 1]];

        // SAFETY: Every supernode inside this subtree owns strictly disjoint indices `< limit`
        // in `y`. Updates to rows `>= limit` (strict ancestors outside this subtree) are routed
        // to the private thread-local sparse accumulator `acc` and merged after `rayon::join`.
        unsafe {
            let ys = std::slice::from_raw_parts_mut(y_ptr.0.add(s_start), k);
            for j in 0..k {
                let xj = ys[j];
                if xj != 0.0 {
                    let col = &ls[j * nrows..(j + 1) * nrows];
                    for i in (j + 1)..k {
                        ys[i] -= col[i] * xj;
                    }
                    let bot = &col[k..];
                    for (r, &row) in s_pattern.iter().enumerate() {
                        let p_row = *piv_inv.get_unchecked(row);
                        let delta = bot[r] * xj;
                        if row < limit {
                            *y_ptr.0.add(p_row) -= delta;
                        } else {
                            if *mark.get_unchecked(p_row) != tag {
                                *mark.get_unchecked_mut(p_row) = tag;
                                *acc.get_unchecked_mut(p_row) = delta;
                                touched.push(p_row);
                            } else {
                                *acc.get_unchecked_mut(p_row) += delta;
                            }
                        }
                    }
                }
            }

            // Fused B_s^{-1}
            let sd = &subdiag[s_start..s_end];
            let mut j = 0usize;
            while j < k {
                let b21 = sd[j];
                if b21 == 0.0 || j + 1 >= k {
                    ys[j] /= ls[j * nrows + j];
                    j += 1;
                } else {
                    let a = ls[j * nrows + j];
                    let c = ls[(j + 1) * nrows + (j + 1)];
                    let inv_b21 = 1.0 / b21;
                    let d11 = a * inv_b21;
                    let d22 = c * inv_b21;
                    let inv_denom = 1.0 / (d11 * d22 - 1.0);
                    let y0 = ys[j] * inv_b21;
                    let y1 = ys[j + 1] * inv_b21;
                    ys[j] = (d22 * y0 - y1) * inv_denom;
                    ys[j + 1] = (d11 * y1 - y0) * inv_denom;
                    j += 2;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn forward_subtree_seq(
        &self,
        s: usize,
        limit: usize,
        symbolic: &SymbolicSupernodalCholesky<usize>,
        l_values: &[f64],
        subdiag: &[f64],
        piv_inv: &[usize],
        y_ptr: SyncMutPtr<f64>,
        acc: &mut [f64],
        mark: &mut [u32],
        tag: u32,
        touched: &mut Vec<usize>,
    ) {
        for &c in &self.children[s] {
            self.forward_subtree_seq(
                c, limit, symbolic, l_values, subdiag, piv_inv, y_ptr, acc, mark, tag, touched,
            );
        }
        Self::forward_supernode_bounded(
            s,
            limit,
            symbolic.supernode_begin(),
            symbolic.supernode_end(),
            symbolic.col_ptr_for_row_idx(),
            symbolic.col_ptr_for_val(),
            symbolic.row_idx(),
            l_values,
            subdiag,
            piv_inv,
            y_ptr,
            acc,
            mark,
            tag,
            touched,
        );
    }

    /// Run a list of independent sibling subtrees in parallel and return their merged
    /// boundary updates targeting rows `>= parent_limit`.
    #[allow(clippy::too_many_arguments)]
    fn forward_roots_parallel(
        &self,
        nodes: &[usize],
        parent_limit: usize,
        symbolic: &SymbolicSupernodalCholesky<usize>,
        l_values: &[f64],
        subdiag: &[f64],
        piv_inv: &[usize],
        y_ptr: SyncMutPtr<f64>,
    ) -> Vec<(usize, f64)> {
        match nodes.len() {
            0 => Vec::new(),
            1 => {
                let s = nodes[0];
                // A single child in a sequential chain can safely use its own `s_end[s]` as limit
                // (all writes `< s_end[s]` are inside `s`'s subtree; all writes `>= s_end[s]` return).
                self.forward_subtree_parallel(
                    s,
                    symbolic.supernode_end()[s],
                    symbolic,
                    l_values,
                    subdiag,
                    piv_inv,
                    y_ptr,
                )
            }
            _ => {
                let total_w: u64 = nodes.iter().map(|&c| self.subtree_flops[c]).sum();
                if total_w < self.par_threshold {
                    // Run all small sibling subtrees sequentially in one scratch pass!
                    let dim = self.dim;
                    let mut scratch =
                        FWD_SCRATCH
                            .with(|c| c.borrow_mut().take())
                            .unwrap_or_else(|| FwdBoundaryScratch {
                                acc: vec![0.0; dim],
                                mark: vec![0u32; dim],
                                tag: 0,
                            });
                    if scratch.acc.len() < dim {
                        scratch.acc.resize(dim, 0.0);
                        scratch.mark.resize(dim, 0);
                    }
                    scratch.tag = scratch.tag.wrapping_add(1);
                    if scratch.tag == 0 {
                        scratch.mark.fill(0);
                        scratch.tag = 1;
                    }
                    let tag = scratch.tag;
                    let mut touched = Vec::new();
                    for &c in nodes {
                        self.forward_subtree_seq(
                            c,
                            symbolic.supernode_end()[c],
                            symbolic,
                            l_values,
                            subdiag,
                            piv_inv,
                            y_ptr,
                            &mut scratch.acc,
                            &mut scratch.mark,
                            tag,
                            &mut touched,
                        );
                    }
                    let mut out = Vec::with_capacity(touched.len());
                    for r in touched {
                        let v = scratch.acc[r];
                        scratch.acc[r] = 0.0;
                        if r < parent_limit {
                            unsafe {
                                *y_ptr.0.add(r) -= v;
                            }
                        } else {
                            out.push((r, v));
                        }
                    }
                    FWD_SCRATCH.with(|c| *c.borrow_mut() = Some(scratch));
                    return out;
                }

                let mut split = 1usize;
                let mut left_w = self.subtree_flops[nodes[0]];
                while split + 1 < nodes.len() && left_w * 2 < total_w {
                    left_w += self.subtree_flops[nodes[split]];
                    split += 1;
                }
                let (left, right) = nodes.split_at(split);
                // Note: pass `self.dim`? NO — neither half may write to ancestor rows `>= parent_limit`
                // nor to their shared parent! Each node `c` inside `left`/`right` only writes directly
                // to its own `< s_end[c]` and returns boundary updates `>= s_end[c]`.
                let (mut ul, ur) = rayon::join(
                    || {
                        self.forward_roots_parallel(
                            left, 0, // force returning all boundary updates up to parent!
                            symbolic, l_values, subdiag, piv_inv, y_ptr,
                        )
                    },
                    || {
                        self.forward_roots_parallel(
                            right, 0, symbolic, l_values, subdiag, piv_inv, y_ptr,
                        )
                    },
                );
                if parent_limit == 0 {
                    ul.extend(ur);
                    return ul;
                }
                // Apply updates `< parent_limit` directly to `y` and return the rest
                let mut out = Vec::new();
                for (r, v) in ul.into_iter().chain(ur.into_iter()) {
                    if r < parent_limit {
                        unsafe {
                            *y_ptr.0.add(r) -= v;
                        }
                    } else {
                        out.push((r, v));
                    }
                }
                out
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn forward_subtree_parallel(
        &self,
        s: usize,
        limit: usize,
        symbolic: &SymbolicSupernodalCholesky<usize>,
        l_values: &[f64],
        subdiag: &[f64],
        piv_inv: &[usize],
        y_ptr: SyncMutPtr<f64>,
    ) -> Vec<(usize, f64)> {
        let dim = self.dim;
        if self.subtree_flops[s] < self.par_threshold {
            let mut scratch = FWD_SCRATCH
                .with(|c| c.borrow_mut().take())
                .unwrap_or_else(|| FwdBoundaryScratch {
                    acc: vec![0.0; dim],
                    mark: vec![0u32; dim],
                    tag: 0,
                });
            if scratch.acc.len() < dim {
                scratch.acc.resize(dim, 0.0);
                scratch.mark.resize(dim, 0);
            }
            scratch.tag = scratch.tag.wrapping_add(1);
            if scratch.tag == 0 {
                scratch.mark.fill(0);
                scratch.tag = 1;
            }
            let tag = scratch.tag;
            let mut touched = Vec::new();
            self.forward_subtree_seq(
                s,
                limit,
                symbolic,
                l_values,
                subdiag,
                piv_inv,
                y_ptr,
                &mut scratch.acc,
                &mut scratch.mark,
                tag,
                &mut touched,
            );
            let mut out = Vec::with_capacity(touched.len());
            for r in touched {
                let v = scratch.acc[r];
                scratch.acc[r] = 0.0;
                out.push((r, v));
            }
            FWD_SCRATCH.with(|c| *c.borrow_mut() = Some(scratch));
            return out;
        }

        // Factor all children in parallel, returning boundary updates targeting `>= s_start[s]`
        let child_updates = self.forward_roots_parallel(
            &self.children[s],
            0, // return all boundary updates so we apply `< limit` and pass `>= limit` upward
            symbolic,
            l_values,
            subdiag,
            piv_inv,
            y_ptr,
        );

        let mut scratch = FWD_SCRATCH
            .with(|c| c.borrow_mut().take())
            .unwrap_or_else(|| FwdBoundaryScratch {
                acc: vec![0.0; dim],
                mark: vec![0u32; dim],
                tag: 0,
            });
        if scratch.acc.len() < dim {
            scratch.acc.resize(dim, 0.0);
            scratch.mark.resize(dim, 0);
        }
        scratch.tag = scratch.tag.wrapping_add(1);
        if scratch.tag == 0 {
            scratch.mark.fill(0);
            scratch.tag = 1;
        }
        let tag = scratch.tag;
        let mut touched = Vec::new();

        // Apply child updates targeting `s` (i.e. `< limit`) directly to `y`, and accumulate `>= limit`
        for (r, v) in child_updates {
            if r < limit {
                unsafe {
                    *y_ptr.0.add(r) -= v;
                }
            } else if scratch.mark[r] != tag {
                scratch.mark[r] = tag;
                scratch.acc[r] = v;
                touched.push(r);
            } else {
                scratch.acc[r] += v;
            }
        }

        // Now `y[s_start..s_end]` has all descendant contributions; solve supernode `s`
        Self::forward_supernode_bounded(
            s,
            limit,
            symbolic.supernode_begin(),
            symbolic.supernode_end(),
            symbolic.col_ptr_for_row_idx(),
            symbolic.col_ptr_for_val(),
            symbolic.row_idx(),
            l_values,
            subdiag,
            piv_inv,
            y_ptr,
            &mut scratch.acc,
            &mut scratch.mark,
            tag,
            &mut touched,
        );

        let mut out = Vec::with_capacity(touched.len());
        for r in touched {
            let v = scratch.acc[r];
            scratch.acc[r] = 0.0;
            out.push((r, v));
        }
        FWD_SCRATCH.with(|c| *c.borrow_mut() = Some(scratch));
        out
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn backward_supernode(
        s: usize,
        s_begin: &[usize],
        s_end_arr: &[usize],
        col_ptr_row: &[usize],
        col_ptr_val: &[usize],
        row_idx: &[usize],
        l_values: &[f64],
        piv_inv: &[usize],
        y_ptr: SyncMutPtr<f64>,
    ) {
        let s_start = s_begin[s];
        let s_end = s_end_arr[s];
        let k = s_end - s_start;
        let s_pattern = &row_idx[col_ptr_row[s]..col_ptr_row[s + 1]];
        let nrows = k + s_pattern.len();
        let ls = &l_values[col_ptr_val[s]..col_ptr_val[s + 1]];

        // SAFETY: During top-down L^{-T}, supernode `s` only writes to `y[s_start..s_end]`
        // (strictly disjoint from all active sibling subtrees) and only reads `y[piv_inv[row]]`
        // for strict ancestors `row >= s_end` (since intranodal `piv_inv` maps each ancestor
        // supernode onto itself, `piv_inv[row] >= s_end` and is already completed and immutable).
        unsafe {
            let ys = std::slice::from_raw_parts_mut(y_ptr.0.add(s_start), k);
            for j in (0..k).rev() {
                let col = &ls[j * nrows..(j + 1) * nrows];
                let mut sum = 0.0_f64;
                for i in (j + 1)..k {
                    sum += col[i] * ys[i];
                }
                let bot = &col[k..];
                for (r, &row) in s_pattern.iter().enumerate() {
                    sum += bot[r] * *y_ptr.0.add(*piv_inv.get_unchecked(row));
                }
                ys[j] -= sum;
            }
        }
    }

    fn backward_roots_parallel(
        &self,
        nodes: &[usize],
        symbolic: &SymbolicSupernodalCholesky<usize>,
        l_values: &[f64],
        piv_inv: &[usize],
        y_ptr: SyncMutPtr<f64>,
    ) {
        match nodes.len() {
            0 => {}
            1 => self.backward_subtree(nodes[0], symbolic, l_values, piv_inv, y_ptr),
            _ => {
                let total_w: u64 = nodes.iter().map(|&c| self.subtree_flops[c]).sum();
                if total_w < self.par_threshold {
                    for &c in nodes {
                        self.backward_subtree_seq(c, symbolic, l_values, piv_inv, y_ptr);
                    }
                    return;
                }
                let mut split = 1usize;
                let mut left_w = self.subtree_flops[nodes[0]];
                while split + 1 < nodes.len() && left_w * 2 < total_w {
                    left_w += self.subtree_flops[nodes[split]];
                    split += 1;
                }
                let (left, right) = nodes.split_at(split);
                rayon::join(
                    || self.backward_roots_parallel(left, symbolic, l_values, piv_inv, y_ptr),
                    || self.backward_roots_parallel(right, symbolic, l_values, piv_inv, y_ptr),
                );
            }
        }
    }

    fn backward_subtree(
        &self,
        s: usize,
        symbolic: &SymbolicSupernodalCholesky<usize>,
        l_values: &[f64],
        piv_inv: &[usize],
        y_ptr: SyncMutPtr<f64>,
    ) {
        if self.subtree_flops[s] < self.par_threshold {
            self.backward_subtree_seq(s, symbolic, l_values, piv_inv, y_ptr);
            return;
        }
        Self::backward_supernode(
            s,
            symbolic.supernode_begin(),
            symbolic.supernode_end(),
            symbolic.col_ptr_for_row_idx(),
            symbolic.col_ptr_for_val(),
            symbolic.row_idx(),
            l_values,
            piv_inv,
            y_ptr,
        );
        self.backward_roots_parallel(&self.children[s], symbolic, l_values, piv_inv, y_ptr);
    }

    fn backward_subtree_seq(
        &self,
        s: usize,
        symbolic: &SymbolicSupernodalCholesky<usize>,
        l_values: &[f64],
        piv_inv: &[usize],
        y_ptr: SyncMutPtr<f64>,
    ) {
        Self::backward_supernode(
            s,
            symbolic.supernode_begin(),
            symbolic.supernode_end(),
            symbolic.col_ptr_for_row_idx(),
            symbolic.col_ptr_for_val(),
            symbolic.row_idx(),
            l_values,
            piv_inv,
            y_ptr,
        );
        for &c in &self.children[s] {
            self.backward_subtree_seq(c, symbolic, l_values, piv_inv, y_ptr);
        }
    }
}
