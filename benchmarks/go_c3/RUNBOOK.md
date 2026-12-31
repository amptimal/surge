# GO C3 Benchmark Runbook

End-to-end recipes for solving GO Competition Challenge 3 scenarios with the
surge baseline, validating them against the official toolchain, and comparing
results against the public leaderboard.

If you're new to this tree, read the one-page `README.md` next door first; this
runbook picks up where it stops and walks through three concrete flows:
sweep, single-scenario, and leaderboard refresh.

## TL;DR: one sweep, one command

Solve + validate + compare-vs-winner for every 73-bus D1/D2/D3 scenario in the
`3xx` range, streaming a table as each scenario completes:

```bash
uv run python -m benchmarks.go_c3.cli sweep event4_73 \
  --divisions D1,D2,D3 \
  --scenario-range 300-399 \
  --lp-solver highs
```

Each row prints `div sid status solve_s scuc_s scuc_gap our_z winner_z Δ% feas`;
the footer summarises scenario count, feasibility ratio, and Δ range. Switch
the output with `--output jsonl` or `--output tsv` for piping into downstream
analysis.

Pre-reqs (one-time):

```bash
brew install uv suite-sparse ipopt highs pkg-config
uv pip install -e 'src/surge-py[dashboard]'
(cd src/surge-py && uv run maturin develop --release)
uv run python -m benchmarks.go_c3.cli ensure-validator
```

Once the shared library is installed, sweeps reuse the same `surge` bindings
the dashboard and single-scenario CLIs load.

---

## Flow 1 — sweep a range across divisions

Most common use case. The `sweep` subcommand loops over every `(division,
scenario_id)` pair matching the filter, runs `solve_baseline_scenario`,
follows it with `validate_baseline_solution`, looks up the leaderboard
winner via `load_scenario_leaderboard`, and prints one row per scenario.

**All options:**

| Flag | Purpose | Default |
|---|---|---|
| `--divisions` | Comma-separated division filter | `D1,D2,D3` |
| `--scenario-range LO-HI` | Inclusive id range filter | all discovered |
| `--scenarios 303,307,…` | Explicit id list (overrides range) | — |
| `--lp-solver` | `highs`, `gurobi`, `copt`, `cplex` | `highs` |
| `--ac-nlp-solver` | `ipopt`, `copt`, `gurobi` | `ipopt` |
| `--ac-reconcile` | `none`, `acpf`, `ac_dispatch`, `ac_exact_replay` | `ac_dispatch` |
| `--mip-rel-gap` | Override `GoC3Policy.commitment_mip_rel_gap` | policy default `1e-3` |
| `--time-limit-secs` | Override commitment MIP time limit | policy default `300` |
| `--allow-branch-switching` | Enable SW1 (branch switching) | off (SW0) |
| `--no-validate` | Skip official validator invocation | off |
| `--no-winner` | Skip leaderboard lookup | off |
| `--output` | `table` / `jsonl` / `tsv` | `table` |

**Examples:**

```bash
# Every 73-bus scenario, HiGHS, default 0.1% gap, JSONL for post-processing
uv run python -m benchmarks.go_c3.cli sweep event4_73 --output jsonl > sweep.jsonl

# Single division, tighter gap to compare against a winner
uv run python -m benchmarks.go_c3.cli sweep event4_73 --divisions D2 \
  --scenario-range 300-350 --mip-rel-gap 1e-4

# Fast iteration: skip validator to get solve wall times only
uv run python -m benchmarks.go_c3.cli sweep event4_617 --divisions D1 \
  --scenario-range 300-320 --no-validate

# Explicit scenario set (e.g. regression suite)
uv run python -m benchmarks.go_c3.cli sweep event4_73 --scenarios 303,315,349
```

**Reading the output.** Every `Δ%` is computed as `(our_z - winner_z) /
|winner_z| * 100`. z is the GO C3 objective (higher is better — reward minus
costs), so `Δ%` negative means we're behind the leaderboard winner, positive
means we beat them. `feas` is the official validator's feasibility flag; small
penalty-inflated violations can still pass `pass` while setting `feas=0`.

**Artifacts.** Every scenario writes the standard files under
`target/benchmarks/go-c3/runs/baseline/{dataset}/{division}/{sw0|sw1}/scenario_{id}/`
(see README for the full list). Sweep output is in addition to — not instead of — those.

---

## Flow 1b — isolate the SCUC root LP/MIP

Use `solve-scuc-root` when the bottleneck is the commitment root solve itself.
It stops after SCUC, skips AC-SCED, and defaults to no security outer loop. If
you pass preseed counts, it runs exactly one security iteration so the first
MIP includes those cuts but no follow-on screening solve is performed.

```bash
# Hard root: per-bus balance on, no security iterations, HiGHS trace captured
uv run python -m benchmarks.go_c3.cli solve-scuc-root event4_2000 D1 301 \
  --bus-power-balance on \
  --mip-gap 1e-2 \
  --capture-solver-log \
  --capture-model-diagnostics

# Single root solve with a large preseeded cut set but no added-cut iteration
uv run python -m benchmarks.go_c3.cli solve-scuc-root event4_2000 D1 301 \
  --preseed-count-per-period 500 \
  --base-preseed-count-per-period 200 \
  --security-max-iterations 1

# Schedule experiment: accept looser proof later, enforced by the HiGHS callback
uv run python -m benchmarks.go_c3.cli solve-scuc-root event4_2000 D1 301 \
  --bus-power-balance on \
  --mip-gap-schedule '0:0.001,60:0.003,180:0.01'

# Commitment-memory probe: seed HiGHS with on/off values from a prior solution.
# Omit --enable-warm-start when the seed is trusted and should be handed
# directly to the MIP as a sparse start; add --enable-warm-start with
# --commitment-warm-start-overlay on_only for rough history that should only
# turn extra units on in the helper pipeline.
uv run python -m benchmarks.go_c3.cli solve-scuc-root event4_2000 D2 19 \
  --bus-power-balance off \
  --mip-gap 1e-2 \
  --time-limit-secs 180 \
  --commitment-warm-start-solution target/benchmarks/go-c3/runs/baseline/event4_2000/D2/sw0/scuc_only/scenario_019/solution.json

# Warm-start builder probe: change reserve coverage in the synthetic load-cover
# commitment. The default is 0.0 because covering reserve in this heuristic
# over-committed large D2 roots; higher values are intentionally experimental
# and should be compared
# against objective/gap, not only elapsed time, because helper short-circuits
# can produce a fast but weak incumbent.
uv run python -m benchmarks.go_c3.cli solve-scuc-root event4_2000 D2 19 \
  --bus-power-balance off \
  --mip-gap 1e-2 \
  --time-limit-secs 180 \
  --enable-warm-start \
  --warm-start-reserve-multiplier 0.0

# Export the exact loaded MIP to feed SCIP, cuOpt, or HiGHS CLI sidecar trials
uv run python -m benchmarks.go_c3.cli solve-scuc-root event4_2000 D1 301 \
  --bus-power-balance on \
  --mip-gap 1e-2 \
  --enable-warm-start \
  --full-warm-start-polish \
  --write-highs-model target/benchmarks/go-c3/models/event4_2000_D1_301_buspb_on.mps \
  --write-highs-primal-start target/benchmarks/go-c3/models/event4_2000_D1_301_start.csv

# HiGHS option probe; equivalent env vars can also be set outside the CLI
uv run python -m benchmarks.go_c3.cli solve-scuc-root event4_2000 D1 301 \
  --highs-mip-lp-solver ipx \
  --highs-threads 16 \
  --highs-options 'mip_lifting_for_probing=0;mip_heuristic_effort=0'
```

The concise output includes `final_gap`, `terminated_by`, nodes, iterations,
rows, variables, nonzeros, and preseed counts. Full artifacts land under
`target/benchmarks/go-c3/runs/scuc-root/...`; `scuc-root-summary.json` echoes
the policy and HiGHS env for reproducibility. Root runs set
`SURGE_HIGHS_MIP_LP_SOLVER=simplex`, `SURGE_SCUC_REQUIRE_MIP_PROOF=1`, and
`SURGE_SCUC_WARM_START_RESERVE_MULTIPLIER=0.0` by default because those are
the fastest proven settings on the 2000-bus D2 hard root. Extra warm-start
experiments can be swept without recompiling via
`--warm-start-capacity-margin-multiplier`, `--warm-start-local-load-bias`,
`--warm-start-local-load-neighbor-weight`,
`--warm-start-pipeline-time-limit-secs`, and `--final-mip-reserve-secs`.
For 2000-bus root-only probes, `--warm-start-capacity-margin-auto` applies the
current measured selector: D1 uses margin 1, D3 uses margin 5, D2 uses margin 5
for lower-peak scenarios and margin 2 for higher-peak scenarios. Treat this as
an experimental benchmark selector, not a general solver default.
The helper pipeline is capped by default so bad warm-start variants cannot
consume the full SCUC budget before final MIP proof. With
`--capture-model-diagnostics`, `run-report.json` also includes compact SCUC row
family counts and active penalty samples so hard roots can be compared by model
shape, not just wall time.

Recent hard-root measurements at `--mip-gap 1e-2`:

- `event4_2000 D1`, bus balance off: margin 5 is not safe. D1 #006 goes from
  94.8s / 0.24% proven gap at margin 1 to 63.7s / 2.89% time limit at margin
  5; D1 #051 goes from 120.8s / 0.05% proven gap to 85.0s / 2.12% time limit.
  Keep D1 at margin 1.
- `event4_2000 D2`, bus balance off: margin 2 is the safe high-load setting,
  while margin 5 is the aggressive hard low/medium-peak setting. D2 #019
  improves from 169.5s / 0.71% at margin 1 to 156.8s / 0.58% at margin 2;
  margin 5 fails at 4.76%. D2 #006 improves from 4.31% gap at margin 1 to
  3.63% at margin 5; D2 #028 improves from 3.20% to 2.66%.
- `event4_2000 D3`, bus balance off: margin 5 is the best measured setting.
  D3 #007 improves from 217.7s / 1.68% time limit to 136.8s / 0.64% proven
  gap. D3 #019 improves from 120.5s / 0.82% to 110.2s / 0.67%.
- `--warm-start-capacity-margin-multipliers 5,1` is a robustness fallback, not
  a speed win. The plural setting now feeds both load-cover and reduced-relaxed
  warm-start builders consistently; on D2 #028 it recovers the margin-5
  incumbent instead of failing, but single margin 5 remains faster for that
  case.
- `event4_2000 D2 #19`, bus balance off, no preseed: old HiGHS warm start
  timed out around 269.7s at 1.535% gap. Current root defaults solve in
  169.5s elapsed / 96.7s MIP at 0.714% gap.
- `event4_2000 D1 #3`, bus balance on: reserve-zero/simplex improves the old
  300s warm-start result from about 5.99% gap to about 2.77% at 246s.
  Capacity margin 5.0 plus local-load bias 0.01 is the best measured
  incumbent so far at about 2.63% gap, but it is still not enough for 1%.
  The remaining gap is incumbent-quality, not proof-quality: node count is 0
  and the bound is stable.
- Sidecar smoke tests on the exported D1 bus-balance root did not beat embedded
  HiGHS locally. SCIP accepted a sparse start but found no feasible solution in
  120s; Local-MIP found no feasible solution in 120s. HiGHS CLI needs a dense
  incumbent export to be a fair comparison.

Run exported MPS artifacts through sidecar solvers with process-level timeouts:

```bash
uv run python -m benchmarks.go_c3.sidecar_mps highs-cli \
  target/benchmarks/go-c3/models/event4_2000_D1_301_buspb_on.mps \
  --start-csv target/benchmarks/go-c3/models/event4_2000_D1_301_start.csv \
  --mip-gap 1e-2 \
  --time-limit-secs 240

uv pip install pyscipopt
uv run python -m benchmarks.go_c3.sidecar_mps scip \
  target/benchmarks/go-c3/models/event4_2000_D1_301_buspb_on.mps \
  --start-csv target/benchmarks/go-c3/models/event4_2000_D1_301_start.csv \
  --mip-gap 1e-2 \
  --time-limit-secs 240 \
  --timeout-secs 420

uv run python -m benchmarks.go_c3.sidecar_mps cuopt-cli \
  target/benchmarks/go-c3/models/event4_2000_D1_301_buspb_on.mps \
  --start-csv target/benchmarks/go-c3/models/event4_2000_D1_301_start.csv \
  --mip-gap 1e-2 \
  --time-limit-secs 240 \
  --options 'mip-cut-passes=10;num-gpus=1'

uv pip install localmip
uv run python -m benchmarks.go_c3.sidecar_mps localmip \
  target/benchmarks/go-c3/models/event4_2000_D1_301_buspb_on.mps \
  --mip-gap 1e-2 \
  --time-limit-secs 120 \
  --solution-file target/benchmarks/go-c3/sidecars/localmip_D1_301.sol
```

---

## Flow 2 — one scenario, pair-programmed with a debugger

When you need to step into a single solve (inspect diagnostics, rerun with
different policy knobs, compare two solvers), use the Python harness directly.

```python
from benchmarks.go_c3.cli import _locate_scenario, default_cache_root
from benchmarks.go_c3.runner import solve_baseline_scenario, validate_baseline_solution
from benchmarks.go_c3.validator import ensure_validator_environment
from benchmarks.go_c3.references import load_scenario_leaderboard
from markets.go_c3 import GoC3Policy

cache_root = default_cache_root()
_, scenario = _locate_scenario('event4_73', 'D1', 303, cache_root=cache_root)
policy = GoC3Policy(lp_solver='highs', capture_solver_log=True)

# Solve
solve_report = solve_baseline_scenario(scenario, cache_root=cache_root, policy=policy)
print('status:', solve_report['status'],
      'scuc:', solve_report['scuc_mip_stats'],
      'ac_opf_stats:', len(solve_report['ac_opf_stats'] or []), 'periods')

# Validate
env = ensure_validator_environment(cache_root=cache_root)
val = validate_baseline_solution(scenario, cache_root=cache_root, validator_env=env, policy=policy)
summary = val['validation_summary']
print('z:', summary['z'], 'feas:', summary['feas'], 'pass:', summary['pass'])

# Compare against leaderboard winner (SW0 by default; SW-agnostic fallback is automatic)
_, entries = load_scenario_leaderboard(
    scenario.dataset_key, 'D1', scenario.network_model, 303, switching_mode='SW0')
winner_z = max(e.objective for e in entries if e.objective is not None)
print(f'Δ vs winner: {(summary["z"] - winner_z) / winner_z * 100:+.3f}%')
```

Useful diagnostics surfaced on the `solve_report`:
- `solve_report['scuc_mip_stats']` — problem size, MIP gap, node count,
  termination reason (populated on every solve since v0.1.4).
- `solve_report['ac_opf_stats']` — per-period list with Ipopt status,
  iterations, final primal/dual residuals, barrier parameter, attempt label.
- `solve_report['stage_timings_secs']` — per-stage wall breakdown.
- `solve_report['failed_stage_id' / 'failed_stage_role' / 'failed_stage_error']`
  — populated when a stage failed so the error surface is structured rather
  than a stringified exception.

Set `SURGE_OBJECTIVE_AUDIT=1` in the env if you want the objective-ledger
audit block populated (`audit` / `audit_passed` / `ledger_mismatches` on the
`OpfSolution` / `DispatchSolution` JSON). Off by default since it's a
development-time check.

---

## Flow 3 — bring up a fresh box

If you landed on a clean machine:

```bash
# System deps (macOS)
brew install uv suite-sparse ipopt highs pkg-config

# Python env + editable install of the bindings
uv venv .venv --python 3.13
uv pip install -e 'src/surge-py[dashboard]'
export IPOPT_LIB_DIR=/opt/homebrew/lib

# Build the native extension
cd src/surge-py && uv run maturin develop --release && cd -

# Datasets + validator
uv run python -m benchmarks.go_c3.cli fetch event4_73
uv run python -m benchmarks.go_c3.cli ensure-validator

# Optional: restore cached validator + reference winner solutions (~9 GB)
cd target/benchmarks && tar xzf go-c3-dashboard-cache-backup.tar.gz
cd target/benchmarks && tar xzf go-c3-reference-submissions-backup.tar.gz

# Sanity: solve + validate + compare one scenario
uv run python -m benchmarks.go_c3.cli sweep event4_73 --scenarios 303
```

The last command should finish in ~10 seconds and print one row with `feas=✓`
and a Δ% within ±0.25% of winner.

---

## Common pitfalls

- **Python loads a stale .so after `maturin develop`.** If edits to Rust
  don't take effect, double-check that `python -c "from surge import _surge;
  print(_surge.__file__)"` points into the source tree (or the venv's
  `site-packages/surge/_surge.*.so` matches). A non-editable install copy in
  `site-packages` can shadow an editable build. Solution: clean the venv and
  reinstall with `uv pip install --force-reinstall -e src/surge-py`.

- **Policy override silently applied.** If you wrap `GoC3Policy` and pass
  non-default values (`commitment_mip_rel_gap`, `commitment_time_limit_secs`,
  `ac_reconcile_mode`), they'll ship to HiGHS/Ipopt with no prompt. The full
  policy dict is written into each `solve.log` header — double-check there
  when comparing runs.

- **Winner lookup returns zero entries.** The leaderboard workbook's
  switching-mode inference can misclassify entries; explicit `switching_mode=
  "SW0"` may filter everything out. `load_scenario_leaderboard` now falls back
  to SW-agnostic results when the strict filter returns empty. Pass
  `fallback_switching_mode=False` to opt out.

- **Validator z is absent.** `validate_baseline_solution` returns a dict where
  the canonical validator summary sits at `report['validation_summary']`
  (flattened alias) or `report['validation']['summary_metrics']`. The raw
  GO C3 `summary.json` is at `report['validation']['summary']` (nested under
  `evaluation`) — use that for deep forensics, use the flattened paths for
  quick `z / feas / pass` reads.

- **`ac_reconcile` field in run-report is None.** Historic field wired into
  the CLI/dashboard printer but never produced by any current writer. The
  per-period AC OPF stats now land on `run-report['ac_opf_stats']` (list,
  one entry per period) — use that instead of waiting for `ac_reconcile` to
  populate.

---

## Where things live

| Topic | Path |
|---|---|
| Market spec | `markets/go_c3/` |
| Benchmark harness (CLI, runner, validator, leaderboard) | `benchmarks/go_c3/` |
| Dashboard | `dashboards/go_c3/` |
| Test data cache | `target/benchmarks/go-c3/datasets/` |
| Per-scenario solve outputs | `target/benchmarks/go-c3/runs/baseline/` |
| Per-scenario validator outputs | `target/benchmarks/go-c3/runs/validator-baseline/` |
| Leaderboard workbooks | `target/benchmarks/go-c3/reference/*.xlsx` |
