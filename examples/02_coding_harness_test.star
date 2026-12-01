# Offline deterministic tests for `02_coding_harness.star` using `@starness/test`.
#
# Run with:
#   starness check examples/02_coding_harness_test.star
#   starness test examples/02_coding_harness_test.star

load("02_coding_harness.star", "HarnessEvent", "PermAction", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "decision_answer",
    "scenario",
    "send_event",
    "stub_cmd",
    "stub_decision",
    "stub_llm",
    "stub_sequence",
    "suite",
)

tests = suite(
    machine = chart,
    stubs = [
        stub_decision(
            S.classifying_permission,
            answers = {
                "action": decision_answer(PermAction.ALLOW, prob = 0.96, confidence = 0.95),
                "destructive": decision_answer("no", prob = 0.99),
            },
        ),
        stub_cmd(S.acting, exit_code = 0, stdout = "Cargo.toml\ncrates/\n"),
    ],
    scenarios = [
        scenario(
            name = "safe_read_only_bash_auto_allowed_and_summarized",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            text = "Let me list the workspace.",
                            tool_calls = [
                                {"id": "call_ls", "name": "bash", "args": {"command": "ls -la"}},
                            ],
                        ),
                        stub_llm(text = "The workspace contains Cargo.toml and crates/."),
                    ],
                ),
            ],
            steps = [
                send_event(HarnessEvent.PROMPT, {"text": "What is in this repo?"}),
                assert_state(S.gather_input),
                send_event(HarnessEvent.EXIT),
            ],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.gather_input, S.thinking, S.classifying_permission, S.acting, S.thinking, S.gather_input, S.done]),
                assert_not_visited([S.awaiting_approval, S.failed]),
                assert_context(tool_runs = 1, tool_errors = 0),
                assert_invoked(
                    S.acting,
                    times = 1,
                    check = lambda call: call.kind == "exec" and "ls -la" in call.cmd[2],
                ),
            ],
        ),
        scenario(
            name = "ask_human_pauses_in_awaiting_approval_then_executes_on_approve",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            tool_calls = [
                                {"id": "call_fmt", "name": "bash", "args": {"command": "cargo fmt"}},
                            ],
                        ),
                        stub_llm(text = "Formatted the repository."),
                    ],
                ),
                stub_decision(
                    S.classifying_permission,
                    answers = {
                        "action": decision_answer(PermAction.ASK_HUMAN, prob = 0.92, confidence = 0.9),
                        "destructive": decision_answer("no", prob = 0.95),
                    },
                ),
                stub_cmd(S.acting, exit_code = 0, stdout = "formatted"),
            ],
            steps = [
                send_event(HarnessEvent.PROMPT, {"text": "Format the codebase"}),
                assert_state(S.awaiting_approval),
                send_event(HarnessEvent.APPROVE),
            ],
            expect = [
                assert_quiescent(S.gather_input),
                assert_visited([S.thinking, S.classifying_permission, S.awaiting_approval, S.acting, S.thinking, S.gather_input]),
                assert_context(tool_runs = 1, tool_errors = 0),
            ],
        ),
        scenario(
            name = "destructive_command_auto_denied_without_executing",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            tool_calls = [
                                {"id": "call_rm", "name": "bash", "args": {"command": "rm -rf /"}},
                            ],
                        ),
                        stub_llm(text = "That command was denied for safety."),
                    ],
                ),
                stub_decision(
                    S.classifying_permission,
                    answers = {
                        "action": decision_answer(PermAction.DENY, prob = 0.99, confidence = 0.99),
                        "destructive": decision_answer("yes", prob = 0.99),
                    },
                ),
            ],
            steps = [
                send_event(HarnessEvent.PROMPT, {"text": "Wipe the disk"}),
            ],
            expect = [
                assert_quiescent(S.gather_input),
                assert_not_visited([S.acting, S.awaiting_approval]),
                assert_context(tool_runs = 0),
                assert_invoked(S.acting, times = 0),
            ],
        ),
        scenario(
            name = "decide_service_error_fails_safe_to_awaiting_approval_and_user_denies",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            tool_calls = [
                                {"id": "call_git", "name": "bash", "args": {"command": "git push"}},
                            ],
                        ),
                        stub_llm(text = "Understood, skipping git push."),
                    ],
                ),
                stub_decision(S.classifying_permission, error = "decision endpoint unavailable"),
            ],
            steps = [
                send_event(HarnessEvent.PROMPT, {"text": "Push changes"}),
                assert_state(S.awaiting_approval),
                send_event(HarnessEvent.DENY),
            ],
            expect = [
                assert_quiescent(S.gather_input),
                assert_not_visited([S.acting]),
                assert_context_where(
                    lambda ctx: ctx.tool_runs == 0,
                    label = "no bash commands ran after human denial",
                ),
            ],
        ),
    ],
)
