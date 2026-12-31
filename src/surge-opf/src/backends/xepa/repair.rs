// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Surge-side security-round incumbent repair and restricted continuous
//! redispatch for expanding SCUC snapshots.
//!
//! This logic lives in Surge (not Xepa) because it knows Surge's security-round
//! expansion pattern (inserted row-local penalty slacks and contingency rows).
//! Every repaired or polished point is checked against every bound, integrality
//! constraint, and row of the full target `SparseProblem` before it is passed
//! to Xepa as a primal start.

use std::collections::BTreeMap;

use crate::backends::{SparseProblem, VariableDomain};

fn domain_at(p: &SparseProblem, j: usize) -> VariableDomain {
    p.integrality
        .as_ref()
        .and_then(|v| v.get(j).copied())
        .unwrap_or(VariableDomain::Continuous)
}

fn col_slice(p: &SparseProblem, j: usize) -> (&[i32], &[f64]) {
    let lo = p.a_start[j] as usize;
    let hi = p.a_start[j + 1] as usize;
    (&p.a_index[lo..hi], &p.a_value[lo..hi])
}

/// Detect a Surge single-row nonnegative penalty slack column.
pub(super) fn is_penalty_slack(p: &SparseProblem, j: usize) -> bool {
    domain_at(p, j) == VariableDomain::Continuous
        && p.col_lower[j] == 0.0
        && p.col_cost[j] >= 0.0
        && (p.a_start[j + 1] - p.a_start[j]) == 1
}

/// Compute exact linear objective of `x` on `p`.
pub(super) fn linear_objective(p: &SparseProblem, x: &[f64]) -> f64 {
    p.col_cost.iter().zip(x).map(|(&c, &v)| c * v).sum()
}

/// Independently check bounds, integrality, and every row of `p`.
pub(super) fn checked(p: &SparseProblem, x: &[f64]) -> bool {
    if x.len() != p.n_col || x.iter().any(|v| !v.is_finite()) {
        return false;
    }
    let mut y = vec![0.0; p.n_row];
    for (j, &v) in x.iter().enumerate() {
        if v < p.col_lower[j] - 1e-6 || v > p.col_upper[j] + 1e-6 {
            return false;
        }
        if domain_at(p, j) != VariableDomain::Continuous && (v - v.round()).abs() > 1e-5 {
            return false;
        }
        if v != 0.0 {
            let (rows, vals) = col_slice(p, j);
            for (&i, &a) in rows.iter().zip(vals) {
                y[i as usize] += v * a;
            }
        }
    }
    (0..p.n_row)
        .all(|i| y[i].is_finite() && y[i] >= p.row_lower[i] - 1e-6 && y[i] <= p.row_upper[i] + 1e-6)
}

// A new commitment solve supersedes the previous repair snapshot. Move it
// out of the cache and release its sparse matrix before allocating another
// solver model, even when an explicit start makes repair unnecessary.
pub(super) fn take_proposal(
    cache: &std::sync::Mutex<Option<(SparseProblem, Vec<f64>)>>,
    next: &SparseProblem,
    has_start: bool,
) -> Result<Option<Vec<f64>>, String> {
    let previous = cache
        .lock()
        .map_err(|_| "Xepa prior MIP lock poisoned")?
        .take();
    Ok(previous.and_then(|(old, x)| {
        if has_start {
            None
        } else {
            propose(&old, next, &x)
        }
    }))
}

/// Map a prior SCUC incumbent `x` onto an expanded security-round snapshot `next`,
/// rebalance single-equality continuous dispatch, and fill inserted local slacks.
/// Returns `Some(repaired)` only if the candidate passes `checked(next, &repaired)`.
pub(super) fn propose(old: &SparseProblem, next: &SparseProblem, x: &[f64]) -> Option<Vec<f64>> {
    if next.n_row <= old.n_row || next.n_col <= old.n_col || x.len() != old.n_col {
        return None;
    }
    if !x.iter().all(|v| v.is_finite()) {
        return None;
    }
    let mut src = (0..old.n_col).filter(|&j| !is_penalty_slack(old, j));
    let mut z = vec![0.0; next.n_col];
    let (mut lo, mut hi) = (next.row_lower.clone(), next.row_upper.clone());
    let mut local = Vec::new();
    let mut y = vec![0.0; next.n_row];

    for (j, z_j) in z.iter_mut().enumerate().take(next.n_col) {
        let (rows, vs) = col_slice(next, j);
        if is_penalty_slack(next, j) {
            let (i, v) = (rows[0] as usize, vs[0]);
            if v == 0.0 {
                continue;
            }
            if v > 0.0 {
                lo[i] -= v * next.col_upper[j];
            } else {
                hi[i] -= v * next.col_upper[j];
            }
            local.push((next.col_cost[j] / v.abs(), j, i, v));
        } else {
            let k = src.next()?;
            if domain_at(old, k) != domain_at(next, j)
                || old.col_lower[k] != next.col_lower[j]
                || old.col_upper[k] != next.col_upper[j]
                || old.col_cost[k] != next.col_cost[j]
            {
                return None;
            }
            *z_j = x[k];
            if x[k] != 0.0 {
                for (&i, &v) in rows.iter().zip(vs) {
                    y[i as usize] += x[k] * v;
                }
            }
        }
    }
    if src.next().is_some() {
        return None;
    }

    let mut bad = vec![false; next.n_row];
    for i in 0..next.n_row {
        if y[i] < lo[i] - 1e-8 || y[i] > hi[i] + 1e-8 {
            if lo[i] != hi[i] {
                return None;
            }
            bad[i] = true;
        }
    }

    // Continuous columns touching only one hard equality can absorb its
    // residual without disturbing another balance.
    let mut moves = Vec::new();
    for j in 0..next.n_col {
        if domain_at(next, j) != VariableDomain::Continuous {
            continue;
        }
        let (rows, vs) = col_slice(next, j);
        let mut eq = rows
            .iter()
            .zip(vs)
            .filter(|&(&i, _)| lo[i as usize] == hi[i as usize]);
        if let Some((&i, &v)) = eq.next() {
            let i = i as usize;
            if bad[i] && eq.next().is_none() && v != 0.0 {
                moves.push((i, next.col_cost[j] * (lo[i] - y[i]) / v, j, v));
            }
        }
    }
    moves.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2)));
    for (i, _, j, v) in moves {
        if (lo[i] - y[i]).abs() <= 1e-9 {
            continue;
        }
        let d = ((lo[i] - y[i]) / v).clamp(next.col_lower[j] - z[j], next.col_upper[j] - z[j]);
        if d.abs() < 1e-10 {
            continue;
        }
        let (rows, vs) = col_slice(next, j);
        let mut f = 1.0_f64;
        for (&r, &w) in rows.iter().zip(vs) {
            let r = r as usize;
            let dy = d * w;
            if dy > 0.0 {
                f = f.min((hi[r] - y[r]) / dy);
            }
            if dy < 0.0 {
                f = f.min((lo[r] - y[r]) / dy);
            }
        }
        if f <= 1e-11 {
            continue;
        }
        z[j] = (z[j] + f * d).clamp(next.col_lower[j], next.col_upper[j]);
        for (&r, &w) in rows.iter().zip(vs) {
            y[r as usize] += f * d * w;
        }
    }

    local.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    for (_, j, i, v) in local {
        let rhs = if v > 0.0 {
            next.row_lower[i]
        } else {
            next.row_upper[i]
        };
        let need = if v > 0.0 {
            (rhs - y[i]) / v
        } else {
            (y[i] - rhs) / (-v)
        };
        if need > 1e-12 {
            let take = need.clamp(0.0, next.col_upper[j]);
            z[j] = take;
            y[i] += take * v;
        }
    }

    checked(next, &z).then_some(z)
}

struct TradeMove {
    col: usize,
    price: f64,
    lower: f64,
    upper: f64,
}

fn choose_trades(moves: &mut [TradeMove], selected: &mut Vec<usize>) {
    moves.sort_unstable_by(|a, b| a.price.total_cmp(&b.price).then(a.col.cmp(&b.col)));
    let mut supply = -moves.iter().map(|a| a.lower).sum::<f64>();
    let Some(pivot) = moves.iter().find(|a| {
        supply -= a.upper - a.lower;
        supply <= 0.0
    }) else {
        return;
    };
    let start = selected.len();
    let mut need_pivot = false;
    for up in [false, true] {
        let mut ranked: Vec<_> = moves
            .iter()
            .filter_map(|a| {
                let gain = (pivot.price - a.price) * if up { a.upper } else { a.lower };
                (gain > 0.01).then_some((gain, a.col))
            })
            .collect();
        ranked.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        need_pivot |= ranked.is_empty();
        selected.extend(ranked.iter().take(80).map(|a| a.1));
    }
    if need_pivot && selected.len() > start {
        selected.push(pivot.col);
    }
}

/// Build a small restricted continuous redispatch subproblem around a checked
/// incumbent `x`, trading continuous columns active in dense security rows.
/// Returns `(subproblem, active_cols)` when a non-empty trade set exists.
pub(super) fn build_restricted_redispatch(
    p: &SparseProblem,
    x: &[f64],
) -> Option<(SparseProblem, Vec<usize>)> {
    let mut activity = vec![0.0; p.n_row];
    let (mut lower, mut upper) = (p.row_lower.clone(), p.row_upper.clone());
    let mut price = vec![0.0; p.n_row];
    let mut local = Vec::new();
    for (j, &value) in x.iter().enumerate() {
        let (rows, vs) = col_slice(p, j);
        if is_penalty_slack(p, j) && vs[0] != 0.0 {
            let (r, w) = (rows[0] as usize, vs[0]);
            local.push((r, j));
            if w > 0.0 {
                lower[r] -= w * p.col_upper[j];
            } else {
                upper[r] -= w * p.col_upper[j];
            }
            if value > 1e-7 && p.col_cost[j] > 0.0 {
                price[r] = p.col_cost[j] / w;
            }
        } else if value != 0.0 {
            for (&i, &a) in rows.iter().zip(vs) {
                activity[i as usize] += a * value;
            }
        }
    }

    let mut groups = BTreeMap::<usize, Vec<TradeMove>>::new();
    for (j, &v) in x.iter().enumerate() {
        let (rows, vs) = col_slice(p, j);
        if rows.len() <= 50 || domain_at(p, j) != VariableDomain::Continuous {
            continue;
        }
        let (mut l, mut u) = (p.col_lower[j] - v, p.col_upper[j] - v);
        let mut eq = None;
        let mut cost = p.col_cost[j];
        for (&i, &a) in rows.iter().zip(vs) {
            if a == 0.0 {
                continue;
            }
            let i = i as usize;
            if lower[i] == upper[i] {
                if eq.is_some() {
                    eq = None;
                    break;
                }
                eq = Some((i, a));
            } else {
                let (b, c) = ((lower[i] - activity[i]) / a, (upper[i] - activity[i]) / a);
                l = l.max(b.min(c));
                u = u.min(b.max(c));
                cost -= price[i] * a;
            }
        }
        if let Some((i, a)) = eq {
            let (b, c) = (l * a, u * a);
            if b.is_finite() && c.is_finite() && (cost / a).is_finite() {
                groups.entry(i).or_default().push(TradeMove {
                    col: j,
                    price: cost / a,
                    lower: b.min(c).min(0.0),
                    upper: b.max(c).max(0.0),
                });
            }
        }
    }

    let mut selected = Vec::new();
    for group in groups.values_mut() {
        choose_trades(group, &mut selected);
    }
    if selected.is_empty() {
        return None;
    }

    let mut touched = vec![false; p.n_row];
    for &j in &selected {
        for &i in col_slice(p, j).0 {
            touched[i as usize] = true;
        }
    }
    selected.extend(local.iter().filter(|(r, _)| touched[*r]).map(|a| a.1));
    selected.sort_unstable();
    selected.dedup();

    let mut is_selected = vec![false; p.n_col];
    for &j in &selected {
        is_selected[j] = true;
    }
    let mut row_map = vec![usize::MAX; p.n_row];
    let mut row_list = Vec::new();
    for (i, &t) in touched.iter().enumerate() {
        if t {
            row_map[i] = row_list.len();
            row_list.push(i);
        }
    }
    if row_list.is_empty() {
        return None;
    }

    // Compute fixed-variable contributions to touched rows.
    let mut fixed_rhs = vec![0.0; row_list.len()];
    for (j, &v) in x.iter().enumerate() {
        if is_selected[j] || v == 0.0 {
            continue;
        }
        let (rows, vs) = col_slice(p, j);
        for (&i, &a) in rows.iter().zip(vs) {
            let r = row_map[i as usize];
            if r != usize::MAX {
                fixed_rhs[r] += v * a;
            }
        }
    }

    let mut a_start = Vec::with_capacity(selected.len() + 1);
    let mut a_index = Vec::new();
    let mut a_value = Vec::new();
    let mut col_cost = Vec::with_capacity(selected.len());
    let mut col_lower = Vec::with_capacity(selected.len());
    let mut col_upper = Vec::with_capacity(selected.len());
    a_start.push(0);
    for &j in &selected {
        col_cost.push(p.col_cost[j]);
        col_lower.push(p.col_lower[j]);
        col_upper.push(p.col_upper[j]);
        let (rows, vs) = col_slice(p, j);
        for (&i, &a) in rows.iter().zip(vs) {
            let r = row_map[i as usize];
            if r != usize::MAX {
                a_index.push(r as i32);
                a_value.push(a);
            }
        }
        a_start.push(a_index.len() as i32);
    }

    let row_lower: Vec<f64> = row_list
        .iter()
        .enumerate()
        .map(|(k, &i)| {
            if p.row_lower[i].is_finite() {
                p.row_lower[i] - fixed_rhs[k]
            } else {
                p.row_lower[i]
            }
        })
        .collect();
    let row_upper: Vec<f64> = row_list
        .iter()
        .enumerate()
        .map(|(k, &i)| {
            if p.row_upper[i].is_finite() {
                p.row_upper[i] - fixed_rhs[k]
            } else {
                p.row_upper[i]
            }
        })
        .collect();

    let sub = SparseProblem {
        n_col: selected.len(),
        n_row: row_list.len(),
        col_cost,
        col_lower,
        col_upper,
        row_lower,
        row_upper,
        a_start,
        a_index,
        a_value,
        q_start: None,
        q_index: None,
        q_value: None,
        col_names: None,
        row_names: None,
        integrality: None,
    };
    Some((sub, selected))
}

/// Apply a restricted LP solution back onto `x` and accept only if it strictly
/// improves the objective and passes full `checked(p, &candidate)`.
pub(super) fn lift_polished(
    p: &SparseProblem,
    x: &[f64],
    selected: &[usize],
    sub_x: &[f64],
) -> Option<Vec<f64>> {
    if sub_x.len() != selected.len() {
        return None;
    }
    let mut z = x.to_vec();
    for (&j, &v) in selected.iter().zip(sub_x) {
        z[j] = v;
    }
    (linear_objective(p, &z) < linear_objective(p, x) && checked(p, &z)).then_some(z)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn propose_maps_core_columns_around_inserted_penalty_slacks() {
        // Old model: min x0 + 2 x1 s.t. x0 + x1 = 4, x0 in [0,3] int, x1 in [0,4]
        let old = SparseProblem {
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
        // New snapshot inserts a penalty slack at col 1 for a new security row 1: x0 - s <= 2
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
        let snapshot = || Some((old.clone(), vec![3.0, 1.0]));
        let cache = std::sync::Mutex::new(snapshot());
        assert!(take_proposal(&cache, &next, true).unwrap().is_none());
        assert!(cache.lock().unwrap().is_none());
        *cache.lock().unwrap() = snapshot();
        let repaired = take_proposal(&cache, &next, false)
            .unwrap()
            .expect("should repair");
        assert!(cache.lock().unwrap().is_none());
        assert!(checked(&next, &repaired));
        assert_eq!(repaired[0], 3.0);
        assert_eq!(repaired[1], 1.0); // penalty absorbs x0 - 2 = 1
        assert_eq!(repaired[2], 1.0);
    }
}
