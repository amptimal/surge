// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Bounded per-unit commitment projection for primal guidance only.
//! Scores use either seed disagreement or LP reduced costs. Neither the
//! restricted path nor its score is a bound on the system MIP.
#[derive(Clone, Copy)]
pub(super) struct Period {
    pub hours: f64,
    pub allowed: [bool; 2],
    pub start: [bool; 2],
    pub stop: [bool; 2],
    pub target: f64,
}

#[derive(Debug)]
pub(super) struct Path {
    pub on: Vec<bool>,
    pub conditional: Vec<[f64; 2]>,
}

struct State {
    on: bool,
    age: f64,
    prefix: f64,
    deviation: f64,
    parent: usize,
}
struct Arc {
    from: usize,
    to: usize,
    cost: f64,
}

/// Merge equal remaining dwell times. Once the minimum duration has
/// elapsed, additional history cannot affect any future choice here.
pub(super) fn project(
    initial: bool,
    age: f64,
    minimum: [f64; 2],
    periods: &[Period],
) -> Option<Path> {
    project_priced(initial, age, minimum, periods, None)
}

/// Linear scores for (on, startup, shutdown) from a single LP relaxation.
/// Its reduced costs already account for period durations. Dwell times
/// constrain the path, while seed disagreement breaks ties. The dispatch
/// solve still checks generation, ramps, reserves and network feasibility.
pub(super) fn project_priced(
    initial: bool,
    age: f64,
    minimum: [f64; 2],
    periods: &[Period],
    prices: Option<&[[f64; 3]]>,
) -> Option<Path> {
    if prices
        .is_some_and(|v| v.len() != periods.len() || v.iter().flatten().any(|p| !p.is_finite()))
    {
        return None;
    }
    if periods.is_empty()
        || periods.len() > 256
        || !age.is_finite()
        || age < 0.
        || minimum.iter().any(|v| !v.is_finite() || *v < 0.)
    {
        return None;
    }
    let mut layers = vec![vec![State {
        on: initial,
        age: age.min(minimum[initial as usize]),
        prefix: 0.,
        deviation: 0.,
        parent: 0,
    }]];
    let mut graph = Vec::new();
    for (t, p) in periods.iter().enumerate() {
        if !p.hours.is_finite() || p.hours <= 0. || !p.target.is_finite() {
            return None;
        }
        let mut next: Vec<State> = Vec::new();
        let mut edges = Vec::new();
        for (from, prev) in layers.last()?.iter().enumerate() {
            for on in [false, true] {
                let k = on as usize;
                if !p.allowed[k]
                    || !p.start[(on && !prev.on) as usize]
                    || !p.stop[(!on && prev.on) as usize]
                    || (prev.on != on && prev.age + 1e-9 < minimum[prev.on as usize])
                {
                    continue;
                }
                let age = (if on == prev.on {
                    prev.age + p.hours
                } else {
                    p.hours
                })
                .min(minimum[k]);
                let distance = (p.target - k as f64).abs() * p.hours;
                let deviation = prev.deviation + distance;
                let cost = prices.map_or(distance, |v| {
                    let [running, start, stop] = v[t];
                    running * k as f64
                        + start * f64::from(on && !prev.on)
                        + stop * f64::from(!on && prev.on)
                });
                let prefix = prev.prefix + cost;
                if !prefix.is_finite() || !deviation.is_finite() {
                    return None;
                }
                let to = if let Some(t) = next
                    .iter()
                    .position(|s| s.on == on && (s.age - age).abs() <= 1e-9)
                {
                    if (prefix, deviation) < (next[t].prefix, next[t].deviation) {
                        next[t].deviation = deviation;
                        next[t].prefix = prefix;
                        next[t].parent = from
                    }
                    t
                } else {
                    next.push(State {
                        on,
                        age,
                        prefix,
                        deviation,
                        parent: from,
                    });
                    next.len() - 1
                };
                edges.push(Arc { from, to, cost });
            }
        }
        if next.is_empty() || next.len() > 128 {
            return None;
        }
        layers.push(next);
        graph.push(edges);
    }
    let mut best = layers
        .last()?
        .iter()
        .enumerate()
        .min_by(|a, b| {
            a.1.prefix
                .total_cmp(&b.1.prefix)
                .then_with(|| a.1.deviation.total_cmp(&b.1.deviation))
        })?
        .0;
    let mut suffix = vec![0.; layers.last()?.len()];
    let mut path = Path {
        on: vec![false; periods.len()],
        conditional: vec![[f64::INFINITY; 2]; periods.len()],
    };
    for t in (0..periods.len()).rev() {
        path.on[t] = layers[t + 1][best].on;
        best = layers[t + 1][best].parent;
        let mut back = vec![f64::INFINITY; layers[t].len()];
        for arc in &graph[t] {
            let remaining = arc.cost + suffix[arc.to];
            back[arc.from] = back[arc.from].min(remaining);
            let k = layers[t + 1][arc.to].on as usize;
            path.conditional[t][k] =
                path.conditional[t][k].min(layers[t][arc.from].prefix + remaining);
        }
        suffix = back;
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn projected_costs_match_every_conditioned_schedule() {
        for seed in 0..64usize {
            let p: Vec<_> = (0..6)
                .map(|i| Period {
                    hours: if i % 2 == 0 { 0.5 } else { 1. },
                    target: ((seed + 3 * i) % 9) as f64 / 8.,
                    allowed: [i != seed % 8, true],
                    start: [true, i != 2],
                    stop: [true, i != 4],
                })
                .collect();
            let mut exact = [[f64::INFINITY; 2]; 6];
            let minimum = [1., 1.5];
            let initial = seed % 2 == 0;
            'trial: for mask in 0..64usize {
                let mut prior = initial;
                let mut age = 0.5;
                let mut cost = 0.;
                for (i, h) in p.iter().enumerate() {
                    let k = mask >> i & 1;
                    let on = k != 0;
                    if !h.allowed[k]
                        || !h.start[(on && !prior) as usize]
                        || !h.stop[(!on && prior) as usize]
                    {
                        continue 'trial;
                    }
                    if on != prior {
                        if age < minimum[prior as usize] {
                            continue 'trial;
                        }
                        prior = on;
                        age = 0.;
                    }
                    age += h.hours;
                    cost += h.hours * (h.target - k as f64).abs();
                }
                for (i, c) in exact.iter_mut().enumerate() {
                    let k = mask >> i & 1;
                    c[k] = c[k].min(cost)
                }
            }
            match project(initial, 0.5, minimum, &p) {
                Some(path) => {
                    assert_eq!(path.conditional, exact);
                    let cost: f64 = p
                        .iter()
                        .zip(&path.on)
                        .map(|(h, &on)| h.hours * (h.target - on as u8 as f64).abs())
                        .sum();
                    assert_eq!(cost, exact[0][0].min(exact[0][1]));
                }
                None => assert!(exact[0].iter().all(|v| v.is_infinite())),
            }
        }
    }

    #[test]
    fn non_binary_exact_period_hours_merge_equivalent_ages() {
        // 20-minute intervals (1/3 hr): 0.333... + 0.333... + 0.333... can drift
        // by 1 ULP; tolerance-based state merging should keep state counts bounded
        // across long horizons.
        let dt = 1.0 / 3.0;
        let periods: Vec<_> = (0..72)
            .map(|t| Period {
                hours: dt,
                allowed: [true, true],
                start: [true, true],
                stop: [true, true],
                target: if (t / 6) % 2 == 0 { 1.0 } else { 0.0 },
            })
            .collect();
        let path = project(true, 1.0, [2.0, 2.0], &periods)
            .expect("20-min intervals over 24h should merge cleanly within state cap");
        assert_eq!(path.on.len(), 72);
    }
    #[test]
    fn prices_and_transition_penalties_match_enumeration() {
        for seed in 0..64 {
            let initial = seed % 2 == 0;
            let periods: Vec<_> = (0..6)
                .map(|t| Period {
                    hours: if t % 2 == 0 { 0.5 } else { 1. },
                    allowed: [t != seed % 7, t != (seed + 1) % 7],
                    start: [true, t != 2],
                    stop: [true, t != 4],
                    target: f64::from(t % 3 == 0),
                })
                .collect();
            let prices: Vec<_> = (0..6)
                .map(|t| [((t * 5 + seed) % 11) as f64 - 5., (t % 3) as f64, -1.])
                .collect();
            let mut exact = [[f64::INFINITY; 2]; 6];
            let mut best = (f64::INFINITY, f64::INFINITY);
            let mut feasible = vec![];
            'trial: for mask in 0..64 {
                let mut prev = initial;
                let mut age = 0.5;
                let mut score = (0., 0.);
                for (t, p) in periods.iter().enumerate() {
                    let k = (mask >> t) & 1usize;
                    let on = k != 0;
                    if !p.allowed[k]
                        || !p.start[(on && !prev) as usize]
                        || !p.stop[(!on && prev) as usize]
                        || (prev != on && age < [1., 1.5][prev as usize])
                    {
                        continue 'trial;
                    }
                    if on {
                        score.0 += prices[t][0];
                    }
                    if prev != on {
                        score.0 += prices[t][if on { 1 } else { 2 }];
                        age = 0.;
                    }
                    score.1 += (p.target - k as f64).abs() * p.hours;
                    age += p.hours;
                    prev = on;
                }
                for (t, row) in exact.iter_mut().enumerate() {
                    let k = (mask >> t) & 1;
                    row[k] = row[k].min(score.0);
                }
                if score < best {
                    best = score;
                }
                feasible.push((mask, score));
            }
            if let Some(path) = project_priced(initial, 0.5, [1., 1.5], &periods, Some(&prices)) {
                assert_eq!(path.conditional, exact);
                let mask = path
                    .on
                    .iter()
                    .enumerate()
                    .fold(0, |m, (t, &v)| m | ((v as usize) << t));
                assert!(feasible.contains(&(mask, best)));
            } else {
                assert!(feasible.is_empty());
            }
            assert!(
                project_priced(initial, 0.5, [1., 1.5], &periods, Some(&prices[..5])).is_none()
            );
        }
    }
}
