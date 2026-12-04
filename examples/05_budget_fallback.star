load("@starness/llm", "invoke_llm", "llm_model", "llm_text")

S = state_space("researching", "step_gate", "summarizing", "completed")

Ctx = record(
    topic = field(str, "statechart verification"),
    step = field(int, 0),
    max_steps = field(int, 3),
    notes = field(list[str], []),
    summary = field(str, ""),
    budget_warning = field(bool, False),
    budget_exceeded = field(bool, False),
)

PRIMARY_MODEL = llm_model(model = "claude-sonnet-4-6")
FALLBACK_MODEL = llm_model(model = "claude-haiku-4-5")

def _record_note(ctx: Ctx, ev: dict) -> Ctx:
    return update(
        ctx,
        step = ctx.step + 1,
        notes = ctx.notes + [llm_text(ev)],
    )

def _mark_warning(ctx: Ctx, _ev: dict) -> Ctx:
    return update(ctx, budget_warning = True)

def _stop_on_exceeded(ctx: Ctx, _ev: dict) -> Ctx:
    joined = "; ".join(ctx.notes) if len(ctx.notes) > 0 else "no notes collected yet"
    return update(
        ctx,
        budget_exceeded = True,
        summary = "Stopped at budget cap (" + str(len(ctx.notes)) + " notes): " + joined,
    )

def _save_summary(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, summary = llm_text(ev))

def _has_more_steps(ctx: Ctx, _ev: dict) -> bool:
    return ctx.step < ctx.max_steps

budget_fallback = statechart(
    id = "budget_fallback",
    description = "Wraps up with a cheaper model at 80% budget warning and stops with zero further LLM calls if the cap is exceeded.",
    initial = S.researching,
    context = Ctx(),
    budget = budget(
        max_cost_usd = 0.05,
        warn_at_ratio = 0.8,
        on_exceeded = "event",
    ),
    states = {
        S.researching: state(
            invoke = invoke_llm(
                id = "research_step",
                model = PRIMARY_MODEL,
                prompt = lambda ctx: "Research step " + str(ctx.step + 1) + " on " + ctx.topic,
                on_done = [
                    outcome(
                        target = S.step_gate,
                        guard = _has_more_steps,
                        assign = _record_note,
                    ),
                    outcome(
                        target = S.summarizing,
                        assign = _record_note,
                    ),
                ],
                on_error = outcome(target = S.completed, assign = _stop_on_exceeded),
            ),
            on = [
                transition(event = "starness.budget.warning", target = S.summarizing, assign = _mark_warning),
                transition(event = "starness.budget.exceeded", target = S.completed, assign = _stop_on_exceeded),
            ],
        ),
        S.step_gate: state(
            on = [
                transition(event = "starness.budget.warning", target = S.summarizing, assign = _mark_warning),
                transition(event = "starness.budget.exceeded", target = S.completed, assign = _stop_on_exceeded),
            ],
            after = [
                after(delay = 10, target = S.researching),
            ],
        ),
        S.summarizing: state(
            invoke = invoke_llm(
                id = "final_summary",
                model = FALLBACK_MODEL,
                prompt = lambda ctx: "Summarize notes (" + str(len(ctx.notes)) + " items) on " + ctx.topic,
                on_done = outcome(target = S.completed, assign = _save_summary),
                on_error = outcome(target = S.completed, assign = _stop_on_exceeded),
            ),
            on = [
                transition(event = "starness.budget.exceeded", target = S.completed, assign = _stop_on_exceeded),
            ],
        ),
        S.completed: final_state(),
    },
)
