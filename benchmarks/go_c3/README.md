# GO C3 — Benchmark Harness

Pairs with [`markets/go_c3/`](../../markets/go_c3/) to add the
machinery for running, scoring, and comparing solutions against the
official GO Competition Challenge 3 data.

## What's here

| Module | Purpose |
|---|---|
| `runner.py` | `solve_baseline_scenario`, `validate_baseline_solution`, `run_suite`, `solve_sced_fixed` — suite-level wrappers over `markets.go_c3.solve`. |
| `datasets.py` / `manifests.py` / `paths.py` | GO C3 dataset discovery + on-demand unpack into `target/benchmarks/go-c3/datasets/`. |
| `validator.py` | Official GO C3 validator integration (auto-installs the validator venv). |
| `references.py` / `leaderboard.py` | Winner submissions and competition leaderboard data. |
| `violations.py` | Pi-model violation replica — matches the official validator penny-for-penny. |
| `commitment.py` | `extract_reference_schedule` — pin SCED commitment to a winner solution. |
| `compare.py` / `comparator.py` / `detail_compare.py` / `q_term_diff.py` / `inspector.py` / `ledger.py` | Diff tools. |
| `winner_roundtrip*.py` | Replay a winner's solution through Surge's validator. |
| `cli.py` | Developer CLI (`python -m benchmarks.go_c3.cli ...`). |

## Quick start

```python
from benchmarks.go_c3.cli import _locate_scenario, default_cache_root
from benchmarks.go_c3.runner import solve_baseline_scenario, validate_baseline_solution
from benchmarks.go_c3.validator import ensure_validator_environment
from markets.go_c3 import GoC3Policy

cache_root = default_cache_root()
_, scenario = _locate_scenario("event4_73", "D2", 911, cache_root=cache_root)

policy = GoC3Policy(
    formulation="dc",
    ac_reconcile_mode="ac_dispatch",
    lp_solver="highs",
    nlp_solver="ipopt",
    commitment_mip_rel_gap=0.0001,
    commitment_time_limit_secs=600.0,
)

report = solve_baseline_scenario(scenario, cache_root=cache_root, policy=policy)
print(report["status"], report.get("violation_summary"))

validator_env = ensure_validator_environment(cache_root=cache_root)
validation = validate_baseline_solution(
    scenario, cache_root=cache_root, validator_env=validator_env, policy=policy,
)
print(validation["validation_summary"])
```

## Output layout

Each solve writes to
`{cache_root}/runs/baseline/{dataset}/{division}/{sw0|sw1}/scenario_{id}/`:

| File | Content |
|---|---|
| `solution.json` | GO C3 exported solution (from the market solve). |
| `workflow-result.json` | Per-stage Rust workflow trace. |
| `run-report.json` | Harness-enriched report (status, timings, dispatch summary, violation summary, load-value summary, policy). |
| `solve.log` | Timestamped solve log. |
| `dispatch-result.json` / `dc-dispatch-result.json` | Final AC SCED + intermediate DC SCUC dispatch payloads (for the dashboard). |
| `violation-report.json` | Pi-model violation breakdown (matches validator). |
| `dispatch-load-value-report.json` / `dc-dispatch-load-value-report.json` | Per-consumer served-value reports. |
| `archive/{iso_ts}/` | Prior runs, newest 10 retained. |

Validator runs write to
`{cache_root}/runs/validator-baseline/.../scenario_NNN/` (pop
validation to `runs/validator-pop/`, sced-fixed to `runs/sced-fixed/`).
SCUC root LP/MIP probes from `solve-scuc-root` write to
`{cache_root}/runs/scuc-root/.../scenario_NNN/` and include a
`scuc-root-summary.json` with policy + HiGHS env for repeatable solver
experiments. Optional model diagnostics add compact SCUC row-family and
penalty summaries to `run-report.json`. Exported MPS + primal-start CSV
artifacts can be replayed through `sidecar_mps.py` for HiGHS CLI, SCIP, and
cuOpt CLI comparisons; Local-MIP can also be used as a primal-heuristic
sidecar when installed in the benchmark venv. Commitment-memory probes can pass
`--commitment-warm-start-solution solution.json` to seed SCUC commitment
binaries from prior solutions; trusted seeds can go directly to the MIP, while
rough history can use `--enable-warm-start --commitment-warm-start-overlay on_only`
to keep the load-cover helper feasible.

## Available datasets

| Network | Divisions | Scenarios | Notes |
|---|---|---|---|
| 73-bus | D1, D2, D3 | 88 | Primary dev/test target |
| 617-bus | D1, D2, D3 | 175 | |
| 1576-bus | D1, D3 | 48 | |
| 2000-bus | D1, D2, D3 | 39 | |
| 4224-bus | D1, D2, D3 | 72 | |
| 6049-bus | D1, D2, D3 | 78 | |
| 6717-bus | D1, D2, D3 | 57 | |
| 8316-bus | D1, D2, D3 | 116 | 3 dataset archives |
| 23643-bus | D1, D2, D3 | 6 | |

Each scenario has SW0 (non-switching) and SW1 (branch switching)
variants — 1358 total cases.

## Tests

```bash
uv run pytest tests/go_c3/ -x -v --tb=short
```

## Validator cache backups

Avoid re-downloading winner submissions (~9.4 GB):

```bash
cd target/benchmarks && tar xzf go-c3-dashboard-cache-backup.tar.gz
cd target/benchmarks && tar xzf go-c3-reference-submissions-backup.tar.gz
```

### Event 4 Xepa profile

The local Event 4 supervisors share one 55 GiB RSS budget on a 64 GiB
machine. Acquire `event4.exclusive_solver` on the same lock path in both
track drivers before starting a case. Enforce `event4.RSS_LIMIT_MIB`
against `event4.process_memory_mib(child.pid)`. Use
`event4.case_timeout_secs(workbook_limit_s)` for the supervisor deadline.
Every division and network size has a 1000-second cap from launch until
the successful solver hands off to export. Create a `SolveDeadline` before
launch and call `start_export` from the worker via the market's `on_export`
callback. Once the same worker enters export on time, let conversion,
solution, trace and report writes finish under the memory limit. Record
the full wall time including export for speed comparisons. Run external
validation separately. Preserve the published clocks for leaderboard comparisons. On macOS this reads the higher of resident
memory and physical footprint, which includes compressed private pages.
A missing reading can mean the child has just exited.
While the lock is held, macOS drivers inhibit idle system sleep so that
the supervisor and Ipopt account for the same elapsed time. The display
can still sleep. An explicit sleep or lid closure can still interrupt a run.

The driver gives Xepa 47 GiB for estimating sparse model storage and
reserves 8 GiB for the IPM factorization. Set `XEPA_UC_WORKSPACE_MIB`
before starting the driver to use a different estimate. This affects
heuristic selection only. Keep the RSS supervisor enabled. Xepa checks
storage before converting the matrix and again after factoring common
reserve sums. There is no bus-count or horizon-length admission table.

`event4.event4_policy` runs full commitment and joint AC dispatch. It
requests a 1% MIP gap, with at most two security screening rounds.
Check security convergence separately.
Pass the loaded problem to detect online parallel circuits with nominal
charging above their individual ratings. Drivers without a loaded problem
can pass the result of `has_parallel_charging` explicitly. Detection is
independent of network size, endpoint order and device names. SW1 tries
opening one parallel circuit. SW0 keeps the topology fixed and prices Q
imbalance with reactive support. Always report both evaluator feasibility flags.

Call `event4.case_environment(limit_s)` immediately before each child launch.
Its monotonic cutoff, measured on the supervisor clock, limits optional joint AC refinement once a
feasible dispatch exists. This leaves the last 10% of the case budget for
incumbent recovery and solution extraction. If the first joint dispatch
is still optimizing at the cutoff, the adaptive IPM hands a near-feasible
iterate to full feasibility restoration. Without such an iterate the initial
solve continues. Only a fully checked solution may proceed to export. The supervisor still enforces the full monotonic case deadline.
Each Xepa commitment MILP gets one third of the solve budget, up to 240 seconds.
AC dispatch shares the remaining time under the same supervisor deadline.
The optional DC security refit runs when elapsed commitment time plus the
last measured solve fits in 40% of the clock. This projection includes
connectivity refits and applies to loss-factor updates even when the
contingency screen is clean.
If the next solve exceeds the budget, the last dispatch retains its observed
violations and is marked unconverged. Pricing runs keep their original policy. Read the child log for AC
seed and joint phase boundaries, local solve errors and Ipopt residuals
every ten iterations. With `XEPA_UC_TIMING=1`, Xepa logs model loading,
session updates, commitment and remaining search time to stderr. Individual
sparse factorizations can run past a cooperative solver deadline.

For runs using `SURGE_AC_ADAPTIVE_SEEDS=1`, the first parallel batch
samples an evenly spaced set of intervals including both endpoints.
The count is the ceiling of the square root of the horizon length.
If a majority of probes fail or two consecutive probes fail, retry by
minimizing squared movement from the requested point subject to AC balance.
Omit thermal limits only in these preliminary solves. Retain successful
original starts if a retry fails.
For mixed results, try one midpoint in each gap between failed probes.
Run the remaining local solves only in gaps bordering a successful
sample. Other intervals use the same voltage and compatible shunt
starts as a failed seed. This can change the rounded controls and the
final score. If all initial samples succeed, try every interval.
If all samples still fail,
the remaining intervals use request initial values and Ipopt can begin
with feasibility restoration. All intervals, bid costs, ramp rows and
thermal limits remain in the joint optimization. A seed is never exported.

Surge-IPM includes all ramps from the first iteration when the estimated
fill from time coupling fits within the sparse Jacobian size. Wider models
can add ramp rows during the solve and must still pass every ramp check.
When synchronized reserve requirements grow faster than the largest
generator output, the adaptive solver prices synchronized shortfalls in
the initial joint dispatch even if reserve offers are free. The full
reserve market still clears against the resulting dispatch.

During refinement with grouped demand bids, Surge-IPM keeps isolated
diagonal curvature in the barrier system. This lets dispatch move when
the voltage equations need a large stabilizing shift. Stronger shifts
remain available if factorization fails. The solver still evaluates the
original bids, constraints and physical overloads before export.

With projected starts, the joint problem initially includes a quadratic
penalty on movement of physical variables. Check every additional reserve
bound and row before keeping a dispatch. For unpaid offers in a single zone
per device, reserve extensions can include explicit, priced shortages.
A shortage triggers a stabilized solve with all reserve variables before
the final economic pass. Cap the first refinement at 120 iterations. An
iteration-limited point may initialize a separate repair of up to 60
iterations with all original constraints and bounds, including reserve and
bid rows. It is never exported directly. If stabilization was used for
reserves, allow up to 60 more iterations without movement penalties. All
passes share the configured NLP time budget where present. Keep a converged
candidate only if its original cost does not exceed the incumbent cost.
The progress log records whether the candidate came from the unregularized
economic solve. A retained dispatch does not certify economic optimality.

### AC feedback experiment

Run `python -m benchmarks.go_c3.feedback INPUT.json NEW_OUTPUT_DIR --track SW1`
from the repository root with the Event 4 solver environment and an installed
competition validator. Use `--track SW0` for fixed topology. If the validator
is outside the default cache, pass `--checker /path/to/check_data.py` and
`--validator-python /path/to/python` with its dependencies installed.

Add `--initial-ac` for a single checked solve. This estimates branch losses
and reactive loading from the input voltages, angles, line status and
transformer settings once, then uses that snapshot in every DC interval.
The joint AC dispatch still uses the original network. This option needs
no earlier solution. Its estimate can be inaccurate when the initial load
differs from the rest of the day. The Python equivalent is
`markets.go_c3.solve(..., ac_feedback="initial")`.

By default the first solve uses the standard Event 4 policy. After a successful check,
one further commitment and joint AC dispatch can run if the measured first
pass fits in the remaining time. Both solves share one 1000-second deadline. The first
export and check consume time available for a retry. An on-time export can
finish after the deadline and each checker gets its own 1000-second limit.
The normal per-process memory limit applies throughout. Use `--seconds`
to request a shorter solve deadline.

For the second commitment, each in-service branch contributes half its
observed real loss to each endpoint. This replaces the generic loss estimate.
The larger absolute terminal MVAr reduces the DC transfer rating according to
the MVA circle. If reactive loading already meets or exceeds the rating, keep
the original rating because a zero derate opens the circuit. Final AC dispatch
uses the original problem. These estimates depend on the initial operating
point and can become inaccurate after redispatch.

The runner saves both attempts separately. The top-level `solution.json` is
the checked incumbent. It changes only when the second solution passes both
feasibility checks and improves Z. See `comparison.json` for selection, errors,
and elapsed time. For manual experiments, `markets.go_c3.solve` also accepts an
`ac_feedback` path to a previous solution from the same input. Use an independent
output directory and validate that candidate before adopting it.
