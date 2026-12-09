"""07 — Vertical Multi-StateChart Orchestrator.

Composes two independent child `.star` statecharts (`flows/implement_step.star` and
`flows/verify_step.star`) with statically checked `Record` inputs, typed `final_state`
outputs (`statechart_output`), terminal-state branching (`statechart_final_state`),
rework loop, and scoped per-child USD budget caps.
"""

load("flows/implement_step.star", "ImplementCtx", "ImplementOutput", implement_chart = "chart")
load("flows/verify_step.star", "VerifyCtx", "VerifyOutput", verify_chart = "chart")

OrchestratorCtx = record(
    workspace_dir = field(str, "."),
    task = field(str, "fix-issue"),
    rework_round = field(int, 0),
    max_rework_rounds = field(int, 2),
    feedback = field(str, ""),
    summary = field(str, ""),
    submitted = field(bool, False),
    error = field(str, ""),
)

OrchestratorResult = record(
    submitted = bool,
    rounds = int,
    summary = str,
)

S = state_space("implement", "verify", "done", "failed")

def save_impl(ctx: OrchestratorCtx, ev: dict) -> OrchestratorCtx:
    out = statechart_output(ev, ImplementOutput)
    return update(ctx, summary = out.summary)

def can_rework(ctx: OrchestratorCtx, ev: dict) -> bool:
    return (
        statechart_final_state(ev) == "needs_rework"
        and ctx.rework_round < ctx.max_rework_rounds
    )

def save_rework(ctx: OrchestratorCtx, ev: dict) -> OrchestratorCtx:
    out = statechart_output(ev, VerifyOutput)
    return update(
        ctx,
        rework_round = ctx.rework_round + 1,
        feedback = out.diagnostics,
    )

def mark_submitted(ctx: OrchestratorCtx, _ev: dict) -> OrchestratorCtx:
    return update(ctx, submitted = True)

def save_error(ctx: OrchestratorCtx, ev: dict) -> OrchestratorCtx:
    return update(ctx, error = str(ev.get("error", "")))

chart = statechart(
    id = "multi_statechart_orchestrator",
    initial = S.implement,
    context = OrchestratorCtx(),
    budget = budget(max_cost_usd = 2.00, on_exceeded = "event"),
    states = {
        S.implement: state(
            invoke = invoke_statechart(
                id = "run_implement_flow",
                chart = implement_chart,
                input = lambda ctx: ImplementCtx(
                    workspace_dir = ctx.workspace_dir,
                    task = ctx.task,
                    feedback = ctx.feedback,
                ),
                budget = budget(max_cost_usd = 0.75),
                on_done = [
                    outcome(
                        target = S.verify,
                        guard = lambda _c, ev: statechart_output(ev, ImplementOutput).changed,
                        assign = save_impl,
                    ),
                    outcome(target = S.failed),
                ],
                on_error = outcome(target = S.failed, assign = save_error),
            ),
            on = [transition(event = "starness.budget.exceeded", target = S.failed)],
        ),
        S.verify: state(
            invoke = invoke_statechart(
                id = "run_verify_flow",
                chart = verify_chart,
                input = lambda ctx: VerifyCtx(
                    workspace_dir = ctx.workspace_dir,
                    force_submit = ctx.rework_round >= ctx.max_rework_rounds,
                ),
                budget = budget(max_cost_usd = 0.50),
                on_done = [
                    outcome(
                        target = S.done,
                        guard = lambda _c, ev: statechart_output(ev, VerifyOutput).submitted,
                        assign = mark_submitted,
                    ),
                    outcome(
                        target = S.implement,
                        guard = can_rework,
                        assign = save_rework,
                    ),
                    outcome(target = S.failed),
                ],
                on_error = outcome(target = S.failed, assign = save_error),
            ),
            on = [transition(event = "starness.budget.exceeded", target = S.failed)],
        ),
        S.done: final_state(
            output = lambda ctx: OrchestratorResult(
                submitted = ctx.submitted,
                rounds = ctx.rework_round,
                summary = ctx.summary,
            ),
        ),
        S.failed: final_state(
            output = lambda ctx: OrchestratorResult(
                submitted = False,
                rounds = ctx.rework_round,
                summary = ctx.error or "failed",
            ),
        ),
    },
)
