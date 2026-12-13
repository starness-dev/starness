load("@starness/exec", "invoke_cmd", "exec_spec")
load("@starness/llm", "invoke_llm", "llm_structured", "system_msg", "user_msg")

# Automated release documentation drift audit workflow.
# Compares recent code/CLI changes against docs/ and runs deterministic docs lint.

S = state_space("collect_diff", "lint_docs", "audit_drift", "clean", "action_required", "failed")

AuditReport = record(
    needs_updates = field(bool, False),
    summary = field(str, ""),
    findings = field(list[str], []),
)

Ctx = record(
    base_ref = field(str, "origin/main"),
    model = field(str, "gpt-6-luna"),
    diff_stat = field(str, ""),
    lint_output = field(str, ""),
    lint_failed = field(bool, False),
    needs_updates = field(bool, False),
    summary = field(str, ""),
    findings = field(list[str], []),
    error = field(str, ""),
)

def build_diff_cmd(ctx):
    return exec_spec(cmd = ["git", "diff", "--stat", ctx.base_ref + "...HEAD"])

def save_diff(ctx, ev):
    return update(ctx, diff_stat = ev.get("stdout", ""))

def save_lint_ok(ctx, ev):
    return update(ctx, lint_output = ev.get("stdout", ""), lint_failed = False)

def save_lint_fail(ctx, ev):
    out = ev.get("stderr", "") or ev.get("stdout", "") or str(ev)
    return update(ctx, lint_output = out, lint_failed = True)

def build_audit_messages(ctx):
    sys = (
        "You audit Starness documentation for drift after code or release changes. " +
        "Flag stale counts, missing CLI/HTTP endpoints, removed widgets, broken links, " +
        "or Quickstart steps invalidated by the diff or lint output."
    )
    body = (
        "Git diff stat since " + ctx.base_ref + ":\n" + ctx.diff_stat +
        "\n\nDocs lint failed: " + str(ctx.lint_failed) +
        "\nDocs lint output:\n" + ctx.lint_output
    )
    return [system_msg(sys), user_msg(body)]

def needs_action(ctx, ev):
    report = llm_structured(ev, AuditReport)
    return ctx.lint_failed or report.needs_updates

def save_report(ctx, ev):
    report = llm_structured(ev, AuditReport)
    return update(
        ctx,
        needs_updates = ctx.lint_failed or report.needs_updates,
        summary = report.summary,
        findings = report.findings,
    )

def save_error(ctx, ev):
    return update(ctx, error = str(ev))

def build_chart() -> StateChart:
    return statechart(
        id = "docs_audit",
        initial = S.collect_diff,
        context = Ctx(),
        states = {
            S.collect_diff: state(
                invoke = invoke_cmd(
                    cmd = build_diff_cmd,
                    id = "git_diff_stat",
                    on_done = outcome(target = S.lint_docs, assign = save_diff),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.lint_docs: state(
                invoke = invoke_cmd(
                    cmd = ["npm", "--prefix", "docs", "run", "lint-docs"],
                    check = True,
                    id = "docs_lint",
                    on_done = outcome(target = S.audit_drift, assign = save_lint_ok),
                    on_error = outcome(target = S.audit_drift, assign = save_lint_fail),
                ),
            ),
            S.audit_drift: state(
                invoke = invoke_llm(
                    model = lambda ctx: ctx.model,
                    messages = build_audit_messages,
                    schema = AuditReport,
                    id = "audit_llm",
                    on_done = [
                        outcome(target = S.action_required, guard = needs_action, assign = save_report),
                        outcome(target = S.clean, assign = save_report),
                    ],
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.clean: final_state(),
            S.action_required: final_state(),
            S.failed: final_state(),
        },
    )

chart: StateChart = build_chart()
