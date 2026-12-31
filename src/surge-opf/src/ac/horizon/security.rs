// SPDX-License-Identifier: LicenseRef-PolyForm-Noncommercial-1.0.0
//! Branch outage recourse for GO-C3. Reconstruct nodal injections from both
//! AC line terminals, distribute real losses uniformly, then apply the
//! lossless series-susceptance outage model with pre-outage reactive flows.
use super::{AcOpfError, AcOpfOptions, AcOpfProblem, Horizon, Link, NlpSolution};
use crate::ac::types::{branch_flow_from, branch_flow_to, compute_branch_admittance};
use std::time::{Duration, Instant};
use surge_sparse::{CscMatrix, KluSolver, Triplet};

struct Line {
    i: usize,
    j: usize,
    b: f64,
    shift: f64,
    limit: f64,
    p: f64,
    q: f64,
}
impl Line {
    fn flow(&self, theta: &[f64]) -> f64 {
        self.b * (theta[self.i] - theta[self.j])
    }
}
struct Screen {
    loss: f64,
    cuts: Vec<Link>,
}

fn factor(lines: &[Line], n: usize) -> Option<KluSolver> {
    let mut entries = Vec::with_capacity(4 * lines.len() + 1);
    // Choose bus zero as the angle reference, independently of the AC slack.
    entries.push(Triplet {
        row: 0,
        col: 0,
        val: 1.,
    });
    for l in lines {
        for (i, j) in [(l.i, l.j), (l.j, l.i)] {
            if i != 0 {
                entries.push(Triplet {
                    row: i,
                    col: i,
                    val: l.b,
                });
                if j != 0 {
                    entries.push(Triplet {
                        row: i,
                        col: j,
                        val: -l.b,
                    });
                }
            }
        }
    }
    let m = CscMatrix::try_from_triplets(n, n, &entries).ok()?;
    let mut f = KluSolver::from_csc(&m).ok()?;
    f.factor(m.values()).ok()?;
    Some(f)
}

// One streamed transfer solve per active outage. Never form a dense
// branch-by-outage table or cache a factorization for every period.
fn screen(
    h: &Horizon<'_>,
    models: &[AcOpfProblem<'_>],
    x: &[f64],
    outages: &[usize],
    deadline: Instant,
) -> Option<Screen> {
    let mut result = Screen {
        loss: 0.,
        cuts: vec![],
    };
    for (block, m) in h.blocks.iter().zip(models) {
        if Instant::now() >= deadline {
            return None;
        }
        let net = m.network;
        let base = net.base_mva;
        let map = net.bus_index_map();
        let (va, vm, _, _) = m.mapping.extract_voltages_and_dispatch(&x[block.x.clone()]);
        let n = va.len();
        let mut theta = vec![0.; n];
        let mut lines = Vec::with_capacity(net.branches.len());
        let mut active = vec![None; net.branches.len()];
        for (idx, br) in net
            .branches
            .iter()
            .enumerate()
            .filter(|(_, br)| br.in_service)
        {
            let i = *map.get(&br.from_bus)?;
            let j = *map.get(&br.to_bus)?;
            let y = compute_branch_admittance(br, i, j, base);
            let (pf, qf) = branch_flow_from(&y, vm, &va);
            let (pt, qt) = branch_flow_to(&y, vm, &va);
            let b = br.x / (br.r * br.r + br.x * br.x);
            if !b.is_finite() {
                return None;
            }
            let shift = br.phase_shift_rad;
            theta[i] += pf + b * shift;
            theta[j] += pt - b * shift;
            active[idx] = Some(lines.len());
            lines.push(Line {
                i,
                j,
                b,
                shift,
                limit: br.rating_c_mva / base,
                p: 0.,
                q: qf.abs().max(qt.abs()),
            });
        }
        let slack = theta.iter().sum::<f64>() / n as f64;
        for v in &mut theta {
            *v -= slack;
        }
        theta[0] = 0.;
        let mut f = factor(&lines, n)?;
        f.solve(&mut theta).ok()?;
        for line in &mut lines {
            line.p = line.flow(&theta) - line.b * line.shift;
        }
        let mut rhs = vec![0.; n];
        let mut worst = 0_f64;
        let mut sum = 0.;
        let mut targets = vec![(0., 0., 0., 0usize); lines.len()];
        for &idx in outages {
            if Instant::now() >= deadline {
                return None;
            }
            let Some(k) = *active.get(idx)? else { continue };
            let outage = &lines[k];
            rhs.fill(0.);
            rhs[outage.i] = 1.;
            rhs[outage.j] = -1.;
            rhs[0] = 0.;
            f.solve(&mut rhs).ok()?;
            let d = 1. - outage.flow(&rhs);
            if !d.is_finite() || d.abs() < 1e-9 {
                return None;
            }
            let mut cost = 0.;
            for (j, l) in lines.iter().enumerate() {
                if j == k || l.limit <= 0. {
                    continue;
                }
                let lodf = l.flow(&rhs) / d;
                let post = l.p + lodf * outage.p;
                if post * post + l.q * l.q <= l.limit * l.limit {
                    continue;
                }
                let excess = post.hypot(l.q) - l.limit;
                cost += excess;
                if excess > targets[j].0 {
                    targets[j] = (excess, post, lodf, k);
                }
            }
            worst = worst.max(cost);
            sum += cost;
        }
        result.loss += (worst + sum / outages.len() as f64) * base * m.dt_hours;
        // Linearize the change in transfer using just the two angle
        // differences. The base dispatch, voltages, bids and ramps remain
        // free. These sparse rows guide a trial, never certify its quality.
        for (l, (excess, post, lodf, k)) in lines.iter().zip(targets) {
            if excess * base < 0.1 || l.q >= l.limit {
                continue;
            }
            let mut terms: Vec<(usize, f64)> = vec![];
            for (a, scale) in [(l, 1.), (&lines[k], lodf)] {
                for (bus, sign) in [(a.i, 1.), (a.j, -1.)] {
                    if let Some(j) = m.mapping.va_var(bus) {
                        let col = block.x.start + j;
                        let weight = scale * a.b * sign * post.signum();
                        if let Some(t) = terms.iter_mut().find(|t| t.0 == col) {
                            t.1 += weight;
                        } else {
                            terms.push((col, weight));
                        }
                    }
                }
            }
            terms.retain(|t| t.1.abs() > 1e-10);
            if terms.is_empty() {
                continue;
            }
            let mut row = Link {
                terms,
                lower: -1e19,
                upper: 0.,
            };
            row.upper = row.value(x) + (l.limit * l.limit - l.q * l.q).sqrt() - post.abs();
            result.cuts.push(row);
        }
    }
    result.loss.is_finite().then_some(result)
}

pub(super) fn refine(
    h: &mut Horizon<'_>,
    models: &[AcOpfProblem<'_>],
    sol: &mut NlpSolution,
    options: &AcOpfOptions,
    trace: bool,
    mut solve: impl FnMut(&Horizon<'_>) -> Result<NlpSolution, AcOpfError>,
) {
    let remaining = || super::refinement_remaining().unwrap_or(f64::INFINITY);
    let price = options.thermal_limit_slack_penalty_per_mva;
    let assess = |h: &Horizon<'_>, x: &[f64]| {
        let budget = remaining().min(10.);
        if budget <= 0. {
            return None;
        }
        screen(
            h,
            models,
            x,
            &options.branch_outages,
            Instant::now() + Duration::from_secs_f64(budget),
        )
    };
    let Some(mut current) = assess(h, &sol.x) else {
        return;
    };
    for _ in 0..3 {
        if trace {
            eprintln!(
                "AC outage screen MVAh={} cuts={}",
                current.loss,
                current.cuts.len()
            );
        }
        if current.cuts.is_empty() || remaining() <= 0. {
            break;
        }
        let first = h.links.len();
        let nnz = h.jac.0.len();
        for cut in current.cuts {
            h.link(cut);
        }
        h.start = Some(sol.x.clone());
        h.anchor_intervals(models[0].base_mva * 100.);
        let attempt = solve(h);
        h.weight = 0.;
        h.links.truncate(first);
        h.jac.0.truncate(nnz);
        h.jac.1.truncate(nnz);
        let Ok(mut trial) = attempt else { break };
        h.settle_thermal(models, &mut trial.x);
        let Some(next) = assess(h, &trial.x) else {
            break;
        };
        let change = h.dispatch_cost(&trial.x) - h.dispatch_cost(&sol.x);
        let gain = (current.loss - next.loss) * price - change;
        if trace {
            eprintln!(
                "AC outage trial MVAh={} cost_change={change} gain={gain}",
                next.loss
            );
        }
        if !gain.is_finite() || gain <= 0. || next.loss >= current.loss {
            break;
        }
        *sol = trial;
        current = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ac::types::{AcOpfRunContext, AcOpfRuntime};
    use crate::nlp::NlpProblem;
    use surge_network::{
        Network,
        market::CostCurve,
        network::{Branch, Bus, BusType, Generator},
    };

    #[test]
    fn parallel_outage_matches_terminal_mva_and_coalesces_angles() {
        let mut net = Network::new("parallel_outage");
        net.base_mva = 100.;
        net.buses.push(Bus::new(1, BusType::Slack, 138.));
        net.buses.push(Bus::new(2, BusType::PQ, 138.));
        let mut g = Generator::new(1, 40., 1.);
        g.pmax = 200.;
        g.qmin = -100.;
        g.qmax = 100.;
        g.cost = Some(CostCurve::Polynomial {
            startup: 0.,
            shutdown: 0.,
            coeffs: vec![5., 0.],
        });
        net.generators.push(g);
        for j in 1..=2 {
            let mut br = Branch::new_line(1, 2, 0., 0.1, 0.);
            br.circuit = j.to_string();
            br.rating_a_mva = 60.;
            br.rating_c_mva = 80.;
            net.branches.push(br);
        }
        let rt = AcOpfRuntime::default();
        let context = AcOpfRunContext::from_runtime(&rt);
        let opts = AcOpfOptions::default();
        let models = [AcOpfProblem::new(&net, &opts, &context, None, None).unwrap()];
        let m = &models[0];
        let mut h = Horizon::default();
        h.push(m);
        let mut x = m.initial_point();
        for i in 0..2 {
            x[m.mapping.vm_var(i)] = 1.;
        }
        let angle = m.mapping.va_var(1).unwrap();
        x[angle] = -0.05;
        let end = Instant::now() + Duration::from_secs(5);
        let trial = screen(&h, &models, &x, &[0], end).unwrap();
        let excess = (20. * 0.05_f64.sin()).hypot(10. * (1. - 0.05_f64.cos())) - 0.8;
        assert!((trial.loss - 2. * excess * 100. * m.dt_hours).abs() < 1e-7);
        assert_eq!(trial.cuts.len(), 1);
        let row = &trial.cuts[0];
        assert_eq!(row.terms.len(), 1);
        assert!(row.value(&x) > row.upper);
        x[angle] = -0.03;
        assert!(row.value(&x) < row.upper);
        assert!(screen(&h, &models, &x, &[0], end).unwrap().cuts.is_empty());
        assert!(screen(&h, &models, &x, &[0], Instant::now()).is_none());
    }
}
