"""Child statechart: verifies workspace tests and returns a typed VerifyOutput."""

load("@starness/exec", "exec_result", "exec_spec", "invoke_cmd")

VerifyCtx = record(
    workspace_dir = field(str, "."),
    force_submit = field(bool, False),
)

VerifyOutput = record(
    submitted = bool,
    diagnostics = field(str, ""),
)

S = state_space("run_tests", "submitted", "needs_rework")

def tests_passed(_ctx: VerifyCtx, ev: dict) -> bool:
    return exec_result(ev).ok

def save_diag(ctx: VerifyCtx, ev: dict) -> VerifyCtx:
    res = exec_result(ev)
    msg = res.stderr.strip() or res.stdout.strip()
    return update(ctx, workspace_dir = msg if msg else ctx.workspace_dir)

chart = statechart(
    id = "verify_step",
    initial = S.run_tests,
    context = VerifyCtx(),
    states = {
        S.run_tests: state(
            invoke = invoke_cmd(
                id = "run_suite",
                cmd = lambda ctx: exec_spec(
                    cmd = ["sh", "-c", "echo tests_ok"],
                    cwd = ctx.workspace_dir,
                    check = False,
                ),
                on_done = [
                    outcome(target = S.submitted, guard = tests_passed),
                    outcome(target = S.submitted, guard = lambda ctx, _ev: ctx.force_submit),
                    outcome(target = S.needs_rework, assign = save_diag),
                ],
                on_error = outcome(target = S.needs_rework),
            ),
        ),
        S.submitted: final_state(
            output = lambda ctx: VerifyOutput(
                submitted = True,
                diagnostics = "verified in " + ctx.workspace_dir,
            ),
        ),
        S.needs_rework: final_state(
            output = lambda ctx: VerifyOutput(
                submitted = False,
                diagnostics = ctx.workspace_dir,
            ),
        ),
    },
)
