# `starness-gepa` — GEPA Reflective Optimization Adapter for Starness

Optimize Starness (`.star`) prompts, `@starness/decide` thresholds, or entire statechart graphs using [**GEPA**](https://github.com/gepa-ai/gepa) (Genetic-Pareto reflective evolution) — powered by Starness's state-attributed ATIF trajectories and `$0` `starness check` + `starness test` safety gates.

## Install & Run (with `uv`)

```bash
uv pip install -e integrations/gepa

# Or run a script directly without a persistent virtualenv (GEPA requires Python >= 3.10):
uv run --python 3.12 --with gepa --with-editable integrations/gepa python3 optimize.py
```

## Mode A: Optimize Prompts & Thresholds (`mode="params"`)

Keep your `.star` statechart fixed and evolve `Ctx` parameters via `starness eval --context`. Using `make_starness_reflection_lm(...)` routes GEPA reflection calls through `starness run`, so API keys stored in the OS Keychain (`starness secrets set ...`) work automatically with zero `litellm` setup:

```python
import gepa
from starness_gepa import (
    StarnessEvalTask,
    StarnessGepaAdapter,
    make_starness_reflection_lm,
)

adapter = StarnessGepaAdapter(
    eval_file="examples/05_budget_fallback_eval.star",
    mode="params",
    trials=1,
    max_cost_usd=0.50,
    cost_penalty_weight=0.25,  # Optional Pareto accuracy-vs-cost trade-off
)

trainset = [StarnessEvalTask("statechart_verification")]
valset = [StarnessEvalTask("harbor_atif_format")]

result = gepa.optimize(
    seed_candidate={"system_prompt": "Be concise and cite key facts."},
    trainset=trainset,
    valset=valset,
    adapter=adapter,
    reflection_lm=make_starness_reflection_lm("gpt-4o"),
    max_metric_calls=40,
)
print("Best candidate:", result.best_candidate)
```

## Mode B: Evolve the `.star` Statechart (`mode="chart"`)

Let GEPA propose structural edits (extra verification states, retry transitions, budget wrap-up logic) while `starness check` + `starness test` act as a millisecond, `$0` safety gate:

```python
adapter = StarnessGepaAdapter(
    eval_file="examples/05_budget_fallback_eval.star",
    mode="chart",
    chart_file="examples/05_budget_fallback.star",
    test_file="examples/05_budget_fallback_test.star",
)
```

Any candidate that fails static typechecking, graph validation, secret hygiene, or offline unit tests is rejected immediately with zero LLM eval spend, and the exact compiler/test diagnostic is fed back to GEPA's reflection LLM.

### Self-Checking Chart Reflection (`make_starness_chart_reflection_lm`)

When evolving full `.star` source code in `mode="chart"`, single-shot reflection LMs can emit syntax errors or prose instead of valid Starlark. `make_starness_chart_reflection_lm(...)` runs the bundled 3-state [chart_author.star](starness_gepa/chart_author.star) statechart (`drafting` → `checking` ↔ `repairing` → `done`/`failed`):

1. Injects `skills/starness/SKILL.md` (when `skill_file` is provided) so the reflection LM follows Starness DSL conventions.
2. Runs `starness check` (and `starness test` when `test_file` is provided) on every draft.
3. Automatically feeds compiler/test diagnostics back into `repairing` (up to `max_repairs` times) before returning the verified `.star` chart to GEPA.

```python
from starness_gepa import make_starness_chart_reflection_lm

# Pass `model` explicitly or set STARNESS_REFLECTION_MODEL / STARNESS_GEPA_MODEL
reflection_lm = make_starness_chart_reflection_lm(
    model="your-reflection-model",
    chart_name="my_agent.star",
    test_file="my_agent_test.star",
    skill_file="skills/starness/SKILL.md",
    max_repairs=3,
    max_cost_usd=1.0,
)
```

## Benchmark Adapters

In addition to `StarnessGepaAdapter` (backed by `starness eval`), `starness-gepa` ships two zero-extra-dependency adapters for containerized coding-agent benchmarks:

- **`StarnessHarborGepaAdapter` (`HarborTask`)**: Evaluates Starness harnesses via `harbor run` (e.g. Terminal-Bench) in `mode="params"` or `mode="chart"`.
- **`StarnessHyperTauGepaAdapter` (`HyperTauTask`)**: Evaluates Starness Developer harnesses on Hyper-τ (`sierra-research/hyper-tau-bench`) via `uv run`:
  - Supports `mode="chart"` (`$0` `starness check` + `starness test` pre-gate) and `mode="params"` (`STARNESS_EXTRA_CONTEXT`).
  - `developer_llm`, `agent_llm`, `user_llm`, and `client_llm` all default to `None` (deferring to `tau2`'s `model_routing.toml` unless explicitly overridden).
  - Caps Phase 4 container concurrency via `inner_max_workers` (`TAU2_HYPER_INNER_MAX_WORKERS`, default `10`).
  - Parses `tau2` recording JSON into reflective feedback (`quality_reward`, `performance_penalty`, `mean_credits/budget`, state visit counts, sandbox tool errors, and held-out eval errors).

```python
from starness_gepa import HyperTauTask, StarnessHyperTauGepaAdapter

adapter = StarnessHyperTauGepaAdapter(
    chart_file="harnesses/mini_swe_hyper_tau.star",
    test_file="harnesses/mini_swe_hyper_tau_test.star",
    bench_dir="/path/to/hyper-tau-bench",
    developer_llm="your-dev-model",  # optional; defaults to tau2 routing manifest
    mode="chart",
    max_cost_usd=3.0,
    inner_max_workers=10,
)
```

## Running Offline Tests

```bash
# Offline deterministic tests for chart_author.star ($0)
starness check integrations/gepa/starness_gepa/chart_author.star integrations/gepa/tests/chart_author_test.star
starness test integrations/gepa/tests/chart_author_test.star

# Python unit tests for all adapters ($0)
cd integrations/gepa && uv run --with pytest pytest -q tests/
```
