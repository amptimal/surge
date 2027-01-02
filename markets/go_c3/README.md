# GO Competition Challenge 3 — Market Design

The market spec for the ARPA-E / NERC GO Competition Challenge 3.
Two-stage SCUC → AC SCED with full GO C3 penalty tensor (thermal,
voltage, bus balance, ramp, reserves — including reactive), security
screening, and the GO C3 solution export format.

Canonical implementation lives in Rust under ``src/surge-market/`` +
``src/surge-dispatch/``; the Python layer here is thin.

## Quick start

```python
from pathlib import Path
from markets.go_c3 import GoC3Policy, GoC3Problem, solve

report = solve(
    GoC3Problem.load("scenario.json"),
    workdir=Path("out/run-1"),
    policy=GoC3Policy(
        formulation="dc",
        ac_reconcile_mode="ac_dispatch",
        lp_solver="highs",
        nlp_solver="ipopt",
    ),
)
print(report["status"], report["artifacts"]["solution"])
```

The solve writes four files to *workdir*:

| File | Content |
|---|---|
| `solution.json` | GO C3 exported solution (what the validator scores). |
| `workflow-result.json` | Per-stage Rust workflow trace. |
| `run-report.json` | Status, timing, policy, step timings. |
| `solve.log` | Timestamped Python + (optional) Rust/solver log. |

## Time-coupled AC dispatch

To allow dispatch before a peak to depend on later AC constraints, pass
this policy to `solve`. Set `allow_branch_switching=True` for SW1.

```python
policy = GoC3Policy(
    formulation="dc",
    ac_reconcile_mode="ac_dispatch",
    consumer_mode="dispatchable",
    commitment_mode="optimize",
    allow_branch_switching=False,
    lp_solver="xepa",
    commitment_mip_rel_gap=0.01,
    nlp_solver="ipopt",
    ac_sced_period_concurrency=2,
    ac_sced_time_coupled=True,
)
```

Xepa (the `xepa` backend) solves commitment. The 1% target applies to
this MIP. With explicit offline trajectories, a non-storage generator
can produce offline MW only on the modeled startup or shutdown trajectory.
Reserve headroom penalties cannot buy additional energy on that row.
Parallel AC interval solves supply starting points and rounded
controls. If a seed fails, the joint solve uses the request settings for
that interval. Ipopt then minimizes the sum of duration-weighted AC costs
across the horizon with hard P/Q balance. Generator ramps and consumer
ramps connect adjacent intervals, starting from initial dispatch. Consumer
ramps apply to the sum of bid blocks and fixed demand. Convex piecewise
linear generator costs use linear epigraph constraints.

The AC stage takes commitment and network topology from SCUC and omits
DC tracking bands. With dispatchable consumers and active reserve zones,
it replaces the DC active awards. It prices procurement and zonal
shortfalls using actual AC load and the largest realized producer output.
Regulation and synchronized reserves share headroom with online ramp
reserves. Each consumer offers capacity once across its bid blocks.

When all active offers are free and each resource belongs to at most one
zone, Surge first solves the joint energy problem. It accepts that schedule
only if it can allocate zero-cost reserves and verify every reserve row
and bound with zero shortage. Otherwise it solves the full joint model,
which can change earlier dispatch. The two attempts share the joint time
budget. Priced offers go directly into the full model. Other consumer
modes retain the DC active awards.

The nonconvex AC solve can return a local solution. Commitment, switch
decisions and contingency screening remain upstream. Check the competition
evaluator separately for feasibility, physical residuals and score.

The default remains `ac_sced_time_coupled=False`. Budget for a larger
sparse factorization in joint mode. An explicit
`sced_ac_opf_time_limit_secs` limits each solver invocation, including the
whole joint NLP. A failed joint solve is reported as an error.

## Retrying a failed full workflow

Use a fresh output directory and keep the original result. These examples
assume an existing full AC policy with time coupling enabled, a 1% MIP gap
and a 240-second per-call limit. The Event 4 supervisor allows 1000 seconds
to begin export across all divisions and enforces a 55 GiB memory limit.

```python
# A large security model exhausted the case budget.
retry = policy.for_recovery(case_limit_secs=1000)
report = solve(problem, workdir=Path("retry"), policy=retry)
```

The retry caps security screening at two rounds in this example. That
allows one initial commitment and one round with new cuts. It preserves
the per-call MIP gap target. Refits and AC solves still take time. Check
`extras.scuc_security_report.converged` before calling the dispatch
security converged. A time-limited incumbent can miss its gap target.

If a switching case loses the incumbent during a later connectivity
refit, try `max_screening_rounds=1` on a separate attempt. This still
runs connectivity refits in the first round and the full joint AC
dispatch. The round limit does not cap the number of MIP calls.
The first round screens the commitment but does not re-solve with
the new contingency cuts.

For a reactive balance failure, inspect the offending buses and the
input line charging before selecting a recovery option.

* With switching allowed, `parallel_charging_relief=True` selects a
  fixed plan that opens one heavily charging parallel line and keeps
  another in service. The commitment model includes transition costs.
  Dispatch and export use the cleared schedule.
* `charging_support_hops=2` sets a commitment floor on eligible generators
  that can absorb reactive power within two network edges of heavily
  charging lines. Dispatch retains the original power limits. This
  heuristic can increase generation cost or restrict feasibility.
* `economic_charging_support=True` selects a commitment floor from the
  available generators in each affected AC island. The estimate subtracts
  shunt absorption and mandatory generation support from nominal charging.
  Local candidates within two branches of high-charging parallel circuits
  must meet the island median for absorption per minimum MW or have a
  competitive online cost per MVAr. More distant candidates must exceed
  the median efficiency. Selection stops when the charging estimate is
  covered and respects the minimum demand headroom over the horizon.
  This option takes precedence over `charging_support_hops`. The Python
  market driver retries a failed commitment or dispatch without this floor
  when the commitment budget allows. The retry is recorded in
  `extras.charging_retry`. AC dispatch and the evaluator determine the
  actual imbalance.
* `price_q_imbalance=True` uses the input Q mismatch price and keeps
  active power balance exact. This is a scoring fallback. The evaluator
  can report `feas=1` and `phys_feas=0`. Keep these results separate
  from physically balanced exports.

These options are off by default. On macOS large joint KKT systems
use AMD ordering with MUMPS to avoid a crash in the PORD ordering path.

## What this market declares

| Aspect | Value |
|---|---|
| **Problem schema** | GO C3 JSON (see [`problem.py`](problem.py)). |
| **Adapter** | Rust `surge_io::go_c3` — bus/device/branch mapping. |
| **Reserves** | 10-product GO C3 set (reg-up/down, spin, non-spin, ramp ↑/↓ on/off, reactive ↑/↓). |
| **Clearing** | DC SCUC MIP → AC SCED NLP (two-stage, commitment handoff). |
| **Pricing** | LP repricing for LMPs (optional; off by default). |
| **Security** | N-1 contingency screening via iterative flowgate cuts. |
| **Export** | `solution.json` in the GO C3 competition submission format. |

See [`config.py`](config.py) for the `MarketConfig` preset and
[`policy.py`](policy.py) for the full knob list.

## Knobs worth knowing

| Policy field | Purpose |
|---|---|
| `formulation` | `"dc"` or `"ac"` (SCUC formulation). |
| `ac_reconcile_mode` | `"ac_dispatch"` (two-stage), `"acpf"`, or `"none"` (SCUC only). |
| `allow_branch_switching` | SW1 mode — branch on/off becomes MIP decision. |
| `scuc_only` | Stop after SCUC; useful for MIP-tightening benchmarks. |
| `commitment_mip_rel_gap` / `commitment_time_limit_secs` | MIP optimality target and wall-time cap. |
| `commitment_mip_gap_schedule` | Time-varying gap schedule (step function). |
| `reactive_support_pin_factor` | Retry factor applied on NLP degeneracy fallback. |
| `capture_solver_log` | Tee Rust tracing + solver console into `solve.log` (~3000 lines). |
