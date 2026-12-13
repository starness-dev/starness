load("./docs-audit.star", "chart", "S")
load("@starness/test", "suite", "scenario", "stub_cmd", "stub_llm", "assert_terminal", "assert_context_where")

tests = suite(
    machine = chart,
    scenarios = [
        scenario(
            name = "clean_when_lint_and_audit_pass",
            stubs = [
                stub_cmd(S.collect_diff, stdout = "docs/src/sidebar.mjs | 2 +-"),
                stub_cmd(S.lint_docs, stdout = "docs lint passed"),
                stub_llm(S.audit_drift, output = {
                    "needs_updates": False,
                    "summary": "All documentation is up to date.",
                    "findings": [],
                }),
            ],
            steps = [],
            expect = [
                assert_terminal(S.clean),
                assert_context_where(
                    lambda ctx: not ctx.needs_updates and not ctx.lint_failed,
                    label = "no drift or lint errors",
                ),
            ],
        ),
        scenario(
            name = "action_required_when_drift_detected",
            stubs = [
                stub_cmd(S.collect_diff, stdout = "crates/starness-runtime/src/serve.rs | 40 ++"),
                stub_cmd(S.lint_docs, exit_code = 1, stderr = "broken internal link /foo/"),
                stub_llm(S.audit_drift, output = {
                    "needs_updates": True,
                    "summary": "New serve endpoint missing from docs.",
                    "findings": ["Document GET /usage in operations/serve.mdx"],
                }),
            ],
            steps = [],
            expect = [
                assert_terminal(S.action_required),
                assert_context_where(
                    lambda ctx: ctx.needs_updates and ctx.lint_failed and len(ctx.findings) == 1,
                    label = "drift and lint failure recorded",
                ),
            ],
        ),
    ],
)
