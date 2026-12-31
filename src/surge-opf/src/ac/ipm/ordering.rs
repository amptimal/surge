// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Fill-reducing `N`-bus graph orderings for the condensed `4N × 4N` KKT matrix.
//!
//! Provides both AMD (`faer`) and pure-Rust Nested Dissection (pseudo-peripheral
//! BFS level-set bisection + vertex-separator thinning + AMD on leaf subgraphs).
//! Nested Dissection simultaneously cuts fill-in on large 2D planar-like grids
//! (`20k–80k+` buses) and produces a balanced binary elimination tree for
//! multi-core subtree-parallel `LBL^T` factorization.

use std::collections::VecDeque;

use faer::dyn_stack::{MemBuffer, MemStack};
use faer::sparse::SymbolicSparseColMatRef;
use faer::sparse::linalg::amd;

/// Minimum subgraph size to bisect before falling back to AMD on the leaf.
const ND_LEAF_LIMIT: usize = 256;

/// Compute an AMD permutation `(perm, perm_inv)` on a symmetric `n × n` adjacency list.
pub(crate) fn amd_order_graph(adj: &[Vec<usize>]) -> Result<(Vec<usize>, Vec<usize>), String> {
    let n = adj.len();
    let mut col_ptr = Vec::with_capacity(n + 1);
    let mut row_idx = Vec::new();
    col_ptr.push(0usize);
    for (i, nbrs) in adj.iter().enumerate() {
        let mut col: Vec<usize> = nbrs.clone();
        col.push(i);
        col.sort_unstable();
        col.dedup();
        row_idx.extend_from_slice(&col);
        col_ptr.push(row_idx.len());
    }

    let mut perm = vec![0usize; n];
    let mut perm_inv = vec![0usize; n];
    let sym = SymbolicSparseColMatRef::new_checked(n, n, &col_ptr, None, &row_idx);
    let mut mem = MemBuffer::new(amd::order_scratch::<usize>(n, row_idx.len()));
    amd::order(
        &mut perm,
        &mut perm_inv,
        sym,
        amd::Control::default(),
        MemStack::new(&mut mem),
    )
    .map_err(|e| format!("AMD ordering failed: {e:?}"))?;
    Ok((perm, perm_inv))
}

/// Compute a Nested Dissection permutation `(perm, perm_inv)` on a symmetric `n × n`
/// adjacency list (`adj[u]` contains neighbors `v != u`).
pub(crate) fn nested_dissection_order(
    adj: &[Vec<usize>],
) -> Result<(Vec<usize>, Vec<usize>), String> {
    let n = adj.len();
    if n <= ND_LEAF_LIMIT * 2 {
        return amd_order_graph(adj);
    }

    // Reusable work arrays indexed by global node id (0..n)
    let mut mark = vec![0u32; n];
    let mut tag = 1u32;
    let mut dist = vec![u32::MAX; n];
    let mut side = vec![0u8; n]; // 1 = A, 2 = B, 3 = S
    let mut queue = VecDeque::with_capacity(n);
    let mut perm = Vec::with_capacity(n);

    let all_nodes: Vec<usize> = (0..n).collect();
    nd_recurse(
        &all_nodes, adj, &mut mark, &mut tag, &mut dist, &mut side, &mut queue, &mut perm,
    )?;

    debug_assert_eq!(perm.len(), n);
    let mut perm_inv = vec![0usize; n];
    for (pos, &node) in perm.iter().enumerate() {
        perm_inv[node] = pos;
    }
    Ok((perm, perm_inv))
}

/// Order a small subset of nodes using AMD on their induced subgraph.
fn append_amd_subset(
    nodes: &[usize],
    adj: &[Vec<usize>],
    local_idx: &mut [u32],
    perm_out: &mut Vec<usize>,
) -> Result<(), String> {
    let k = nodes.len();
    if k <= 2 {
        perm_out.extend_from_slice(nodes);
        return Ok(());
    }
    for (li, &g) in nodes.iter().enumerate() {
        local_idx[g] = li as u32;
    }

    let mut sub_adj: Vec<Vec<usize>> = vec![Vec::new(); k];
    for (li, &g) in nodes.iter().enumerate() {
        for &nb in &adj[g] {
            let lj = local_idx[nb];
            if lj != u32::MAX && (lj as usize) != li {
                sub_adj[li].push(lj as usize);
            }
        }
    }
    for &g in nodes {
        local_idx[g] = u32::MAX;
    }

    let (sub_perm, _) = amd_order_graph(&sub_adj)?;
    for lp in sub_perm {
        perm_out.push(nodes[lp]);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn nd_recurse(
    nodes: &[usize],
    adj: &[Vec<usize>],
    mark: &mut [u32],
    tag: &mut u32,
    dist: &mut [u32],
    side: &mut [u8],
    queue: &mut VecDeque<usize>,
    perm_out: &mut Vec<usize>,
) -> Result<(), String> {
    let k = nodes.len();
    if k == 0 {
        return Ok(());
    }
    if k <= ND_LEAF_LIMIT {
        // Reuse `dist` as temporary global->local map (all entries reset to u32::MAX)
        return append_amd_subset(nodes, adj, dist, perm_out);
    }

    // Mark active subgraph membership with a unique tag
    *tag = tag.wrapping_add(1);
    if *tag == 0 {
        mark.fill(0);
        *tag = 1;
    }
    let active_tag = *tag;
    for &u in nodes {
        mark[u] = active_tag;
    }

    // 1. Decompose into connected components; if disconnected, recurse on each cleanly.
    let mut visited_count = 0usize;
    let mut components: Vec<Vec<usize>> = Vec::new();
    for &start in nodes {
        if dist[start] != u32::MAX {
            continue;
        }
        let mut comp = Vec::new();
        queue.clear();
        dist[start] = 0;
        queue.push_back(start);
        while let Some(u) = queue.pop_front() {
            comp.push(u);
            for &v in &adj[u] {
                if mark[v] == active_tag && dist[v] == u32::MAX {
                    dist[v] = 1;
                    queue.push_back(v);
                }
            }
        }
        visited_count += comp.len();
        components.push(comp);
        if visited_count == k {
            break;
        }
    }
    for &u in nodes {
        dist[u] = u32::MAX;
    }

    if components.len() > 1 {
        for comp in &components {
            nd_recurse(comp, adj, mark, tag, dist, side, queue, perm_out)?;
        }
        return Ok(());
    }

    // 2. Single connected component: find pseudo-peripheral node via 3 BFS passes
    let mut best_start = nodes[0];
    let mut min_deg = usize::MAX;
    for &u in nodes {
        let d = adj[u].iter().filter(|&&v| mark[v] == active_tag).count();
        if d < min_deg {
            min_deg = d;
            best_start = u;
            if d <= 1 {
                break;
            }
        }
    }

    let mut root = best_start;
    let mut bfs_order: Vec<usize> = Vec::with_capacity(k);
    for _pass in 0..3 {
        bfs_order.clear();
        queue.clear();
        dist[root] = 0;
        queue.push_back(root);
        let mut farthest = root;
        let mut max_d = 0u32;
        while let Some(u) = queue.pop_front() {
            let du = dist[u];
            bfs_order.push(u);
            if du > max_d {
                max_d = du;
                farthest = u;
            }
            for &v in &adj[u] {
                if mark[v] == active_tag && dist[v] == u32::MAX {
                    dist[v] = du + 1;
                    queue.push_back(v);
                }
            }
        }
        for &u in &bfs_order {
            dist[u] = u32::MAX;
        }
        if farthest == root {
            break;
        }
        root = farthest;
    }

    // Final BFS from pseudo-peripheral root to get level sets
    bfs_order.clear();
    queue.clear();
    dist[root] = 0;
    queue.push_back(root);
    while let Some(u) = queue.pop_front() {
        let du = dist[u];
        bfs_order.push(u);
        for &v in &adj[u] {
            if mark[v] == active_tag && dist[v] == u32::MAX {
                dist[v] = du + 1;
                queue.push_back(v);
            }
        }
    }

    // 3. Split BFS ordering at midpoint and extract minimal vertex separator
    let half = k / 2;
    let cut_level = dist[bfs_order[half]];

    // Initially: A = nodes with dist <= cut_level (up to half), B = rest.
    // Then any node in A that has a neighbor in B becomes part of separator S.
    for (idx, &u) in bfs_order.iter().enumerate() {
        side[u] = if dist[u] < cut_level || (dist[u] == cut_level && idx < half) {
            1 // A
        } else {
            2 // B
        };
    }

    let mut sep: Vec<usize> = Vec::new();
    for &u in &bfs_order {
        if side[u] == 1 {
            let touches_b = adj[u]
                .iter()
                .any(|&v| mark[v] == active_tag && side[v] == 2);
            if touches_b {
                side[u] = 3; // S
                sep.push(u);
            }
        }
    }

    // 4. Fast 2-pass greedy vertex-separator thinning (FM-style):
    // Try pushing a separator vertex into A (pulling its B-neighbors into S) or into B
    // (pulling its A-neighbors into S) whenever that strictly shrinks |S| without severe imbalance.
    let mut size_a = bfs_order.iter().filter(|&&u| side[u] == 1).count();
    let mut size_b = bfs_order.iter().filter(|&&u| side[u] == 2).count();
    let max_part = (k * 65) / 100;

    for _pass in 0..2 {
        let mut improved = false;
        let mut i = 0;
        while i < sep.len() {
            let u = sep[i];
            if side[u] != 3 {
                sep.swap_remove(i);
                continue;
            }
            let mut n_a = 0usize;
            let mut n_b = 0usize;
            for &v in &adj[u] {
                if mark[v] == active_tag {
                    match side[v] {
                        1 => n_a += 1,
                        2 => n_b += 1,
                        _ => {}
                    }
                }
            }
            // If u touches only one side, move it there for free (gain = +1)
            if n_b == 0 && size_a < max_part {
                side[u] = 1;
                size_a += 1;
                sep.swap_remove(i);
                improved = true;
                continue;
            }
            if n_a == 0 && size_b < max_part {
                side[u] = 2;
                size_b += 1;
                sep.swap_remove(i);
                improved = true;
                continue;
            }
            // If u has exactly 1 neighbor on side B (and moving u->A pulls that 1 B-node into S,
            // check if that reduces or balances without growing |S|): skip zero-gain swaps to keep O(E).
            i += 1;
        }
        if !improved {
            break;
        }
    }

    // Collect final A, B, S and clear scratch arrays BEFORE recursing
    let mut part_a = Vec::with_capacity(size_a);
    let mut part_b = Vec::with_capacity(size_b);
    let mut part_s = Vec::with_capacity(sep.len());
    for &u in &bfs_order {
        match side[u] {
            1 => part_a.push(u),
            2 => part_b.push(u),
            _ => part_s.push(u),
        }
        side[u] = 0;
        dist[u] = u32::MAX;
    }

    // Degenerate cut guard: if one side collapsed, fall back to AMD on this component
    if part_a.is_empty() || part_b.is_empty() {
        return append_amd_subset(nodes, adj, dist, perm_out);
    }

    // 5. Order: Part A, then Part B, then Separator S last!
    nd_recurse(&part_a, adj, mark, tag, dist, side, queue, perm_out)?;
    nd_recurse(&part_b, adj, mark, tag, dist, side, queue, perm_out)?;
    append_amd_subset(&part_s, adj, dist, perm_out)
}
