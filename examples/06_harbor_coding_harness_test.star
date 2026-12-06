# Offline deterministic tests for `06_harbor_coding_harness.star` using `@starness/test`.

load("06_harbor_coding_harness.star", "S", "chart")
load(
    "@starness/test",
    "assert_context_where",
    "assert_invoked",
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
            name = "runs_bash_tool_then_finishes_cleanly",
            context = {"instruction": "Check Cargo.toml and summarize."},
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            tool_calls = [
                                {"id": "call_ls", "name": "bash", "args": {"command": "ls -la"}},
                            ],
                        ),
                        stub_llm(text = "Workspace checked and verified."),
                    ],
                ),
                stub_cmd("call_ls", exit_code = 0, stdout = "Cargo.toml\nREADME.md\n"),
            ],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.thinking, S.acting, S.thinking, S.done]),
                assert_not_visited([S.failed]),
                assert_context_where(
                    lambda ctx: ctx.summary == "Workspace checked and verified."
                    and ctx.turn == 2
                    and any(["Cargo.toml" in str(m.content) for m in ctx.messages]),
                    label = "summary, turn count, and bash tool stdout recorded",
                ),
                assert_invoked(S.thinking, times = 2),
                assert_invoked(S.acting, times = 1),
            ],
        ),
        scenario(
            name = "llm_error_routes_to_failed",
            context = {"instruction": "Trigger error"},
            stubs = [
                stub_llm(S.thinking, error = "provider unavailable"),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_context_where(
                    lambda ctx: "provider unavailable" in ctx.error,
                    label = "error message captured",
                ),
            ],
        ),
    ],
)
