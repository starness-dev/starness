# Offline deterministic tests for `chart_author.star` ($0, ~50ms).

load("../starness_gepa/chart_author.star", "S", "chart")
load(
    "@starness/test",
    "assert_context_where",
    "assert_not_visited",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "stub_cmd",
    "stub_llm",
    "stub_sequence",
    "suite",
)

tests = suite(
    machine = chart,
    scenarios = [
        scenario(
            name = "passes_on_first_draft",
            context = {"model": "test-model", "prompt": "Write a simple statechart."},
            stubs = [
                stub_llm(S.drafting, text = "```starlark\nchart = statechart(...)\n```"),
                stub_cmd(S.checking, exit_code = 0, stdout = "OK chart.star\n"),
            ],
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.repairing]),
                assert_context_where(
                    lambda ctx: ctx.verified and ctx.attempt == 1 and ctx.draft_source == "chart = statechart(...)",
                    "verified_on_first_draft_with_fences_stripped",
                ),
            ],
        ),
        scenario(
            name = "repairs_static_check_failure_then_passes",
            context = {"model": "test-model", "prompt": "Improve the Hyper-tau harness.", "max_repairs": 3},
            stubs = [
                stub_llm(S.drafting, text = "You are operating a Starness developer harness..."),
                stub_sequence(
                    S.checking,
                    items = [
                        stub_cmd(exit_code = 1, stderr = "parse error: expected valid Starlark"),
                        stub_cmd(exit_code = 0, stdout = "OK chart.star\nSummary: 2 passed, 0 failed\n"),
                    ],
                ),
                stub_llm(S.repairing, text = "```starlark\nS = state_space('done')\n```"),
            ],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.drafting, S.checking, S.repairing, S.done]),
                assert_context_where(
                    lambda ctx: ctx.verified and ctx.attempt == 2 and ctx.draft_source == "S = state_space('done')",
                    "repaired_and_verified",
                ),
            ],
        ),
        scenario(
            name = "fails_after_exhausting_max_repairs",
            context = {"model": "test-model", "prompt": "Write a chart.", "max_repairs": 1},
            stubs = [
                stub_llm(S.drafting, text = "broken1"),
                stub_sequence(
                    S.checking,
                    items = [
                        stub_cmd(exit_code = 1, stderr = "error 1"),
                        stub_cmd(exit_code = 1, stderr = "error 2"),
                    ],
                ),
                stub_llm(S.repairing, text = "broken2"),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_visited([S.drafting, S.checking, S.repairing, S.failed]),
                assert_context_where(
                    lambda ctx: (not ctx.verified) and ctx.attempt == 2 and "error 2" in ctx.check_error,
                    "failed_after_max_repairs",
                ),
            ],
        ),
    ],
)
