// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Bus-branch connectivity check and cut generation for SCUC.
//!
//! When branch switching is enabled, the bus-branch graph must remain
//! connected in every time interval and every contingency:
//!
//! ```text
//!   The bus-branch graph on (I, {j ∈ J^ac : u^on_jt = 1}) is connected
//!   for every t ∈ T (and for every k ∈ K under contingency).
//! ```
//!
//! After each switching solve, build one `PeriodConnectivity` from each
//! period's cleared network. Its bridge index checks the base case and
//! every requested outage without rebuilding the graph. A disconnected
//! case yields the open branches that can join separate components.
//! `IndexedConnectivityCut` turns each nonempty set into an LP row
//! requiring at least one of those branches to be on at that time.
//!
//! When `allow_branch_switching = false` (the default), the bounds
//! layer pins every branch commitment to its static `in_service` flag
//! and the prior operating point is connected by construction — so
//! the connectivity check is vacuous and never fires.

use std::collections::HashMap;

use surge_network::Network;
use surge_sparse::Triplet;

/// Lines that cannot be opened even with every other AC line closed.
/// Each chord labels one fundamental cycle. A bridge has no labels.
/// Two non-bridges form a cut pair iff their label lists are identical:
/// every cycle is an XOR of fundamental cycles, so no cycle can then
/// contain one without the other. Keep a line closed if its partner is
/// a requested outage. Use exact lists to avoid probabilistic pinning.
pub(super) fn required_branches(hours: &[Network], outages: &[usize]) -> Vec<bool> {
    let Some(net) = hours.first() else {
        return Vec::new();
    };
    let n = net.buses.len();
    let m = net.branches.len();
    // Only share bounds over a common all-in-service topology. Keep the
    // existing per-period separation for changing or unavailable lines.
    if n == 0
        || hours.iter().any(|h| {
            h.buses.len() != n
                || h.branches.len() != m
                || h.branches
                    .iter()
                    .zip(&net.branches)
                    .any(|(a, b)| !a.in_service || (a.from_bus, a.to_bus) != (b.from_bus, b.to_bus))
        })
    {
        return Vec::new();
    }
    let bus = net.bus_index_map();
    let mut graph = vec![vec![]; n];
    let mut endpoints = Vec::with_capacity(m);
    for (i, b) in net.branches.iter().enumerate() {
        let (Some(&u), Some(&v)) = (bus.get(&b.from_bus), bus.get(&b.to_bus)) else {
            return Vec::new();
        };
        graph[u].push((v, i));
        graph[v].push((u, i));
        endpoints.push((u, v));
    }
    let mut parent = vec![usize::MAX; n];
    let mut edge = vec![usize::MAX; n];
    let mut depth = vec![0; n];
    let mut tree = vec![false; m];
    let mut queue = std::collections::VecDeque::from([0]);
    parent[0] = 0;
    while let Some(u) = queue.pop_front() {
        for &(v, i) in &graph[u] {
            if parent[v] == usize::MAX {
                parent[v] = u;
                edge[v] = i;
                depth[v] = depth[u] + 1;
                tree[i] = true;
                queue.push_back(v);
            }
        }
    }
    if parent.contains(&usize::MAX) {
        return Vec::new();
    }
    let mut labels = vec![Vec::new(); m];
    // Bound preprocessing memory even for a long mesh with deep tree paths.
    // Skipping presolve leaves the normal connectivity cuts in force.
    let mut budget = m.saturating_mul(128);
    for (i, (mut u, mut v)) in endpoints.into_iter().enumerate() {
        if tree[i] {
            continue;
        }
        labels[i].push(i);
        while u != v {
            if budget == 0 {
                return Vec::new();
            }
            budget -= 1;
            if depth[u] < depth[v] {
                std::mem::swap(&mut u, &mut v);
            }
            labels[edge[u]].push(i);
            u = parent[u];
        }
    }
    let mut requested = vec![outages.is_empty(); m];
    for &i in outages {
        if i < m {
            requested[i] = true;
        }
    }
    let mut counts = HashMap::new();
    for (s, &outage) in labels.iter().zip(&requested) {
        if outage {
            *counts.entry(s.as_slice()).or_insert(0usize) += 1;
        }
    }
    labels
        .iter()
        .zip(requested)
        .map(|(s, outage)| {
            s.is_empty() || counts.get(s.as_slice()).copied().unwrap_or(0) > usize::from(outage)
        })
        .collect()
}

/// Result of a connectivity check on a single period.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ConnectivityCheck {
    /// The bus-branch graph on (buses, in-service AC branches under
    /// the given switching state) is connected.
    Connected,
    /// The graph is disconnected. The cut set is the local AC-branch
    /// indices whose `u^on_jt` was 0 in the solution but whose addition
    /// (`u^on_jt = 1`) would reduce the number of connected components.
    /// At least ONE of these must be turned back on for the graph to
    /// re-connect.
    Disconnected { cut_set: Vec<usize> },
}

/// Index one cleared AC graph for every single-line contingency.
/// Removing a bridge splits its DFS subtree from its original component.
/// Discovery intervals let us test an open line against that split in O(1).
pub(super) struct PeriodConnectivity {
    disconnected: bool,
    bridges: Vec<Option<std::ops::Range<usize>>>,
    open: Vec<OpenLine>,
}

struct OpenLine {
    branch: usize,
    from: usize,
    to: usize,
    crosses_components: bool,
}

impl PeriodConnectivity {
    pub(super) fn new(network: &Network, switching_state: &[bool]) -> Self {
        let n = network.buses.len();
        let buses = network.bus_index_map();
        let mut graph = vec![Vec::new(); n];
        let mut open = Vec::new();
        for (edge, branch) in network.branches.iter().enumerate() {
            let (Some(&u), Some(&v)) = (buses.get(&branch.from_bus), buses.get(&branch.to_bus))
            else {
                continue;
            };
            if switching_state
                .get(edge)
                .copied()
                .unwrap_or(branch.in_service)
            {
                graph[u].push((v, edge));
                graph[v].push((u, edge));
            } else {
                open.push((edge, u, v));
            }
        }
        // Iterative DFS also handles long radial feeders. Skip only the
        // incoming edge, so a parallel line still provides a return path.
        let mut bridges = vec![None; network.branches.len()];
        let mut entry = vec![usize::MAX; n];
        let mut low = vec![0; n];
        let mut component = vec![0; n];
        let mut stack = Vec::new();
        let mut clock = 0;
        let mut roots = 0;
        for root in 0..n {
            if entry[root] != usize::MAX {
                continue;
            }
            roots += 1;
            entry[root] = clock;
            low[root] = clock;
            component[root] = root;
            clock += 1;
            stack.push((root, usize::MAX));
            while let Some(&(u, incoming)) = stack.last() {
                if let Some((v, edge)) = graph[u].pop() {
                    if edge == incoming {
                        continue;
                    }
                    if entry[v] == usize::MAX {
                        entry[v] = clock;
                        low[v] = clock;
                        component[v] = root;
                        clock += 1;
                        stack.push((v, edge));
                    } else {
                        low[u] = low[u].min(entry[v]);
                    }
                } else {
                    stack.pop();
                    if let Some(&(parent, _)) = stack.last() {
                        if low[u] > entry[parent] {
                            bridges[incoming] = Some(entry[u]..clock);
                        }
                        low[parent] = low[parent].min(low[u]);
                    }
                }
            }
        }
        let open = open
            .into_iter()
            .map(|(branch, u, v)| OpenLine {
                branch,
                from: entry[u],
                to: entry[v],
                crosses_components: component[u] != component[v],
            })
            .collect();
        Self {
            disconnected: roots > 1,
            bridges,
            open,
        }
    }

    pub(super) fn check(&self, outage: Option<usize>) -> ConnectivityCheck {
        let split = outage.and_then(|i| self.bridges.get(i)?.as_ref());
        if !self.disconnected && split.is_none() {
            return ConnectivityCheck::Connected;
        }
        let cut_set = self
            .open
            .iter()
            .filter(|line| {
                Some(line.branch) != outage
                    && (line.crosses_components
                        || split.is_some_and(|range| {
                            range.contains(&line.from) != range.contains(&line.to)
                        }))
            })
            .map(|line| line.branch)
            .collect();
        ConnectivityCheck::Disconnected { cut_set }
    }
}

// Independent union-find reference for differential tests.
/// Build the connected-components view of the bus-branch graph for a
/// given period under the given switching state. The switching state
/// is keyed by the LOCAL AC-branch index (position in
/// `network.branches`). Returns the component label for each bus.
#[cfg(test)]
fn connected_components_under_switching(
    network: &Network,
    switching_state: &[bool],
    outaged_branch_idx: Option<usize>,
) -> Vec<usize> {
    let n_bus = network.buses.len();
    let bus_number_to_idx: HashMap<u32, usize> = network
        .buses
        .iter()
        .enumerate()
        .map(|(idx, b)| (b.number, idx))
        .collect();

    // Union-find: each bus starts in its own component.
    let mut parent: Vec<usize> = (0..n_bus).collect();
    fn find(parent: &mut [usize], i: usize) -> usize {
        if parent[i] == i {
            i
        } else {
            let root = find(parent, parent[i]);
            parent[i] = root;
            root
        }
    }
    fn union(parent: &mut [usize], i: usize, j: usize) {
        let ri = find(parent, i);
        let rj = find(parent, j);
        if ri != rj {
            parent[ri] = rj;
        }
    }

    for (branch_local_idx, branch) in network.branches.iter().enumerate() {
        let on = if outaged_branch_idx == Some(branch_local_idx) {
            false
        } else {
            switching_state
                .get(branch_local_idx)
                .copied()
                .unwrap_or(branch.in_service)
        };
        if !on {
            continue;
        }
        let Some(&from_idx) = bus_number_to_idx.get(&branch.from_bus) else {
            continue;
        };
        let Some(&to_idx) = bus_number_to_idx.get(&branch.to_bus) else {
            continue;
        };
        union(&mut parent, from_idx, to_idx);
    }

    // Compress and label each component with its root.
    (0..n_bus).map(|i| find(&mut parent, i)).collect()
}

/// Check connectivity for one period and identify a disconnecting cut
/// set if the graph is split.
///
/// `switching_state[branch_local_idx]` is the cleared `u^on_jt` value
/// (true = on, false = off) for branch `branch_local_idx` at the
/// period being checked. The function compares against the network's
/// static `in_service` flag for branches not present in the slice.
#[cfg(test)]
fn reference_connectivity(
    network: &Network,
    switching_state: &[bool],
    outaged_branch_idx: Option<usize>,
) -> ConnectivityCheck {
    let labels = connected_components_under_switching(network, switching_state, outaged_branch_idx);
    let n_bus = network.buses.len();
    if n_bus == 0 {
        return ConnectivityCheck::Connected;
    }

    // The graph is connected iff every bus shares the label of bus 0.
    let root = labels[0];
    let connected = labels.iter().all(|&l| l == root);
    if connected {
        return ConnectivityCheck::Connected;
    }

    // Build the cut set: every branch that is currently OFF and would,
    // if added, merge two distinct components. This is the standard
    // "edges crossing the cut" enumeration. At least one such branch
    // must be turned on for the graph to re-connect.
    let mut cut_set: Vec<usize> = Vec::new();
    let bus_number_to_idx: HashMap<u32, usize> = network
        .buses
        .iter()
        .enumerate()
        .map(|(idx, b)| (b.number, idx))
        .collect();
    for (branch_local_idx, branch) in network.branches.iter().enumerate() {
        if outaged_branch_idx == Some(branch_local_idx) {
            continue;
        }
        let on = switching_state
            .get(branch_local_idx)
            .copied()
            .unwrap_or(branch.in_service);
        if on {
            continue;
        }
        let Some(&from_idx) = bus_number_to_idx.get(&branch.from_bus) else {
            continue;
        };
        let Some(&to_idx) = bus_number_to_idx.get(&branch.to_bus) else {
            continue;
        };
        if labels[from_idx] != labels[to_idx] {
            cut_set.push(branch_local_idx);
        }
    }

    if cut_set.is_empty() {
        // The graph is disconnected but no off branch could re-connect
        // it (e.g. there are isolated nodes with no incident branches
        // at all). This means the cut cannot be expressed as a cover
        // over the existing branch set; return an empty cut and let
        // the caller log it.
        return ConnectivityCheck::Disconnected { cut_set: vec![] };
    }

    ConnectivityCheck::Disconnected { cut_set }
}

/// Errors that can arise from connectivity cut generation.
#[derive(Debug)]
#[allow(dead_code)]
pub(super) enum ConnectivityCutError {
    /// The cut set is empty — no branch can re-connect the graph.
    /// The caller should log this and either skip the cut or escalate.
    EmptyCutSet { period: usize },
}

/// A connectivity cut: at least one of the branches in `cut_set` must
/// be on in the given period.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(super) struct ConnectivityCut {
    pub period: usize,
    pub cut_set: Vec<usize>,
}

/// An already-indexed connectivity cut, designed to live inside a
/// `DispatchProblemSpec.connectivity_cuts` slice as the cut pool that
/// the SCUC security loop feeds forward across iterations. Equivalent
/// to [`ConnectivityCut`] but with the `crate`-visible fields needed
/// for the spec to hold references.
///
/// Whenever a solved switching pattern leaves the bus-branch graph
/// disconnected, the security loop pushes one
/// `IndexedConnectivityCut { period, cut_set }` entry into its local
/// accumulator, threads it back into the next
/// `DispatchProblemSpec` via
/// [`crate::common::spec::DispatchProblemSpec::with_connectivity_cuts`],
/// and re-solves. The row builder emits
/// `Σ_{j ∈ cut_set} branch_commitment[period, j] ≥ 1` per cut, which
/// is the smallest explicit statement of "at least one of these
/// branches must be on".
#[derive(Debug, Clone)]
pub struct IndexedConnectivityCut {
    /// Period the cut applies to.
    pub period: usize,
    /// Local AC branch indices in the disconnecting cut set. At least
    /// one must be `u^on_lt = 1` for the period to be feasible.
    pub cut_set: Vec<usize>,
}

impl IndexedConnectivityCut {
    /// Emit the cut row as sparse LP triplets for the SCUC problem.
    /// Mirrors [`ConnectivityCut::into_triplets`] but operates on the
    /// owned-vector variant that the security loop accumulates.
    #[allow(clippy::wrong_self_convention)]
    pub(super) fn into_triplets(
        &self,
        layout: &super::layout::ScucLayout,
        row_index: usize,
    ) -> Vec<Triplet<f64>> {
        self.cut_set
            .iter()
            .map(|&branch_local_idx| Triplet {
                row: row_index,
                col: layout.branch_commitment_col(self.period, branch_local_idx),
                val: 1.0,
            })
            .collect()
    }
}

impl ConnectivityCut {
    /// Build the LP triplets for the row `Σ_{j ∈ cut_set} u^on_jt ≥ 1`.
    /// The caller positions the row at `row_index` in the triplet
    /// stream and writes `(row_lower, row_upper) = (1.0, +inf)` for
    /// this row.
    #[allow(dead_code, clippy::wrong_self_convention)]
    pub(super) fn into_triplets(
        &self,
        layout: &super::layout::ScucLayout,
        row_index: usize,
    ) -> Vec<Triplet<f64>> {
        self.cut_set
            .iter()
            .map(|&branch_local_idx| Triplet {
                row: row_index,
                col: layout.branch_commitment_col(self.period, branch_local_idx),
                val: 1.0,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use surge_network::Network;
    use surge_network::network::{Bus, BusType};

    fn add_bus(net: &mut Network, number: u32) {
        net.buses.push(Bus::new(number, BusType::Slack, 138.0));
    }

    fn add_branch(net: &mut Network, from: u32, to: u32, in_service: bool) {
        let mut br = surge_network::network::Branch::new_line(from, to, 0.01, 0.1, 0.0);
        br.in_service = in_service;
        br.rating_a_mva = 100.0;
        net.branches.push(br);
    }

    #[test]
    fn required_lines_match_independent_single_and_double_outages() {
        let mut net = Network::new("cut pairs and parallel circuits");
        for bus in 1..=6 {
            add_bus(&mut net, bus);
        }
        for (u, v) in [
            (1, 2),
            (2, 1),
            (2, 3),
            (3, 4),
            (4, 2),
            (3, 5),
            (5, 4),
            (5, 6),
        ] {
            add_branch(&mut net, u, v, true);
        }
        let m = net.branches.len();
        for mask in 1..(1 << (m - 1)) {
            let outages: Vec<_> = (0..m).filter(|i| mask & (1 << i) != 0).collect();
            let pins = required_branches(std::slice::from_ref(&net), &outages);
            for opened in 0..m {
                let mut state = vec![true; m];
                state[opened] = false;
                let disconnected = outages.iter().any(|&i| {
                    reference_connectivity(&net, &state, Some(i)) != ConnectivityCheck::Connected
                });
                assert_eq!(pins[opened], disconnected, "{opened} {outages:?}");
            }
        }
        net.branches[7].in_service = false;
        assert!(required_branches(&[net], &[]).is_empty());
    }

    #[test]
    fn indexed_outages_match_independent_components_and_cut_sets() {
        let mut net = Network::new("parallel lines and islands");
        for bus in 1..=5 {
            add_bus(&mut net, bus);
        }
        for (from, to) in [(1, 2), (2, 1), (2, 3), (3, 1), (3, 4), (4, 5), (2, 5)] {
            add_branch(&mut net, from, to, from != 2);
        }
        let m = net.branches.len();
        for mask in 0..(1 << m) {
            let state: Vec<_> = (0..m).map(|i| mask & (1 << i) != 0).collect();
            for switches in [&state[..], &state[..m / 2], &[]] {
                let index = PeriodConnectivity::new(&net, switches);
                for outage in std::iter::once(None).chain((0..m).map(Some)) {
                    assert_eq!(
                        index.check(outage),
                        reference_connectivity(&net, switches, outage),
                        "mask={mask}, switches={switches:?}, outage={outage:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn indexed_outages_handle_long_radial_paths_without_recursion() {
        let mut net = Network::new("long path");
        for i in 1..=23_643 {
            add_bus(&mut net, i);
            if i > 1 {
                add_branch(&mut net, i - 1, i, true);
            }
        }
        add_branch(&mut net, 1, 23_643, false);
        let index = PeriodConnectivity::new(&net, &[]);
        assert_eq!(index.check(None), ConnectivityCheck::Connected);
        for i in 0..23_642 {
            assert_eq!(
                index.check(Some(i)),
                ConnectivityCheck::Disconnected {
                    cut_set: vec![23_642]
                }
            );
        }
    }

    /// 4-bus diamond:
    ///   1 — 2
    ///   |   |
    ///   3 — 4
    /// All branches in service → connected.
    #[test]
    fn test_check_connectivity_all_branches_on_returns_connected() {
        let mut net = Network::new("conn_diamond_all_on");
        net.base_mva = 100.0;
        add_bus(&mut net, 1);
        add_bus(&mut net, 2);
        add_bus(&mut net, 3);
        add_bus(&mut net, 4);
        add_branch(&mut net, 1, 2, true);
        add_branch(&mut net, 1, 3, true);
        add_branch(&mut net, 2, 4, true);
        add_branch(&mut net, 3, 4, true);

        let switching_state = vec![true, true, true, true];
        let result = PeriodConnectivity::new(&net, &switching_state).check(None);
        assert!(matches!(result, ConnectivityCheck::Connected));
    }

    /// Same diamond, but the branches connecting buses {1,2} to {3,4}
    /// (branches 1-3 and 2-4) are both off. Buses {1,2} are isolated
    /// from buses {3,4}. The cut set must contain {1-3, 2-4}.
    #[test]
    fn test_check_connectivity_split_diamond_emits_cut_set() {
        let mut net = Network::new("conn_diamond_split");
        net.base_mva = 100.0;
        add_bus(&mut net, 1);
        add_bus(&mut net, 2);
        add_bus(&mut net, 3);
        add_bus(&mut net, 4);
        add_branch(&mut net, 1, 2, true); // branch 0
        add_branch(&mut net, 1, 3, true); // branch 1 (cut)
        add_branch(&mut net, 2, 4, true); // branch 2 (cut)
        add_branch(&mut net, 3, 4, true); // branch 3

        let switching_state = vec![true, false, false, true];
        let result = PeriodConnectivity::new(&net, &switching_state).check(None);
        match result {
            ConnectivityCheck::Disconnected { cut_set } => {
                let mut sorted = cut_set;
                sorted.sort();
                assert_eq!(sorted, vec![1, 2]);
            }
            _ => panic!("expected disconnected, got {result:?}"),
        }
    }

    /// 2-bus path. Removing the only branch leaves an empty cut set
    /// (the bus pair is disconnected and no off branch can fix it).
    #[test]
    fn test_check_connectivity_no_off_branches_to_reconnect_returns_empty_cut() {
        let mut net = Network::new("conn_two_bus_no_branches");
        net.base_mva = 100.0;
        add_bus(&mut net, 1);
        add_bus(&mut net, 2);
        // The single branch is OFF; the graph is disconnected.
        add_branch(&mut net, 1, 2, false);

        let switching_state = vec![false];
        let result = PeriodConnectivity::new(&net, &switching_state).check(None);
        match result {
            ConnectivityCheck::Disconnected { cut_set } => {
                // The single off branch IS in the cut set — turning it
                // back on re-connects the graph.
                assert_eq!(cut_set, vec![0]);
            }
            _ => panic!("expected disconnected, got {result:?}"),
        }
    }

    /// Single bus, no branches. Trivially connected (one component of
    /// size 1).
    #[test]
    fn test_check_connectivity_single_bus_is_connected() {
        let mut net = Network::new("conn_one_bus");
        net.base_mva = 100.0;
        add_bus(&mut net, 1);
        let result = PeriodConnectivity::new(&net, &[]).check(None);
        assert!(matches!(result, ConnectivityCheck::Connected));
    }

    /// Triangle 1-2-3 with branch 2-3 switched off. The base graph remains
    /// connected through 1-3, but under contingency outage of 1-3 the only
    /// reconnecting candidate is the switched-off 2-3 branch, so the cut set
    /// must exclude the outaged branch itself.
    #[test]
    fn test_check_connectivity_under_contingency_excludes_outaged_branch_from_cut_set() {
        let mut net = Network::new("conn_triangle_contingency");
        net.base_mva = 100.0;
        add_bus(&mut net, 1);
        add_bus(&mut net, 2);
        add_bus(&mut net, 3);
        add_branch(&mut net, 1, 2, true); // branch 0
        add_branch(&mut net, 1, 3, true); // branch 1 (outaged)
        add_branch(&mut net, 2, 3, true); // branch 2 (switched off)

        let switching_state = vec![true, true, false];
        let result = PeriodConnectivity::new(&net, &switching_state).check(Some(1));
        match result {
            ConnectivityCheck::Disconnected { cut_set } => assert_eq!(cut_set, vec![2]),
            _ => panic!("expected disconnected, got {result:?}"),
        }
    }
}
