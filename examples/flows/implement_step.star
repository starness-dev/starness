"""Child statechart: runs a bounded implementation pass and returns a typed ImplementOutput."""

load("@starness/exec", "exec_result", "exec_spec", "invoke_cmd")

ImplementCtx = record(
    workspace_dir = field(str, "."),
    task = field(str, ""),
    feedback = field(str, ""),
)

ImplementOutput = record(
    changed = bool,
    summary = field(str, ""),
)

S = state_space("apply_change", "implemented", "failed")

def save_exec_result(ctx: ImplementCtx, ev: dict) -> ImplementCtx:
    res = exec_result(ev)
    return update(ctx, feedback = res.stdout.strip())

chart = statechart(
    id = "implement_step",
    initial = S.apply_change,
    context = ImplementCtx(),
    states = {
        S.apply_change: state(
            invoke = invoke_cmd(
                id = "run_impl",
                cmd = lambda ctx: exec_spec(
                    cmd = ["sh", "-c", "echo implemented:" + ctx.task],
                    cwd = ctx.workspace_dir,
                ),
                on_done = outcome(target = S.implemented, assign = save_exec_result),
                on_error = outcome(target = S.failed),
            ),
        ),
        S.implemented: final_state(
            output = lambda ctx: ImplementOutput(
                changed = True,
                summary = ctx.feedback,
            ),
        ),
        S.failed: final_state(
            output = ImplementOutput(changed = False, summary = "implementation failed"),
        ),
    },
)
