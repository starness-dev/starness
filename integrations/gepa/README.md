# `starness-gepa` — GEPA Reflective Optimization Adapter for Starness

Optimize Starness (`.star`) prompts, `@starness/decide` thresholds, or entire statechart graphs using [**GEPA**](https://github.com/gepa-ai/gepa) (Genetic-Pareto reflective evolution) — powered by Starness's state-attributed ATIF trajectories and `$0` `starness check` + `starness test` safety gates.

## Install

```bash
pip install -e integrations/gepa
```

## Mode A: Optimize Prompts & Thresholds (`mode="params"`)

Keep your `.star` statechart fixed and evolve `Ctx` parameters via `starness eval --context`:

```python
import gepa
from starness_gepa import StarnessEvalTask, StarnessGepaAdapter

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
    reflection_lm="openai/gpt-5",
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
