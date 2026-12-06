# Deterministic offline test suite for `starness-claw.star`.
#
# Run with:
#   starness check catalog/personal/starness-claw_test.star
#   starness test catalog/personal/starness-claw_test.star

load("starness-claw.star", "ClawEvent", "S", "chart")
load(
    "@starness/test",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "assert_state",
    "assert_visited",
    "scenario",
    "send_event",
    "stub_cmd",
    "stub_llm",
    "stub_sequence",
    "suite",
)

tests = suite(
    machine = chart,
    stubs = [
        stub_llm(S.thinking, text = "Hello from Starness Claw!"),
        stub_cmd(S.running_tool, stdout = "OK examples/01_chat_harness.star\n"),
    ],
    scenarios = [
        scenario(
            name = "direct_chat_reply_captures_channel_metadata",
            steps = [
                assert_state(S.listening),
                send_event(
                    ClawEvent.MESSAGE,
                    {
                        "channel": "telegram",
                        "connected_channels": ["telegram", "slack"],
                        "text": "Hi Claw!",
                    },
                ),
            ],
            expect = [
                assert_quiescent(S.listening),
                assert_visited([S.listening, S.thinking, S.listening]),
                assert_not_visited([S.awaiting_approval, S.failed]),
                assert_context_where(
                    lambda ctx: ctx.channel == "telegram" and ctx.reply == "Hello from Starness Claw!",
                    label = "channel metadata and reply captured",
                ),
            ],
        ),
        scenario(
            name = "check_workflow_runs_automatically_without_approval",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            tool_calls = [
                                {"id": "call_1", "name": "check_workflow", "args": {"file": "examples/01_chat_harness.star"}},
                            ],
                        ),
                        stub_llm(text = "Verified examples/01_chat_harness.star cleanly!"),
                    ],
                ),
            ],
            steps = [
                send_event(ClawEvent.MESSAGE, {"channel": "slack", "text": "Check 01_chat_harness"}),
            ],
            expect = [
                assert_quiescent(S.listening),
                assert_not_visited([S.awaiting_approval, S.failed]),
                assert_invoked(S.running_tool, times = 1),
                assert_context_where(
                    lambda ctx: "Verified" in ctx.reply,
                    label = "LLM summarized check output",
                ),
            ],
        ),
        scenario(
            name = "run_workflow_requires_approval_then_executes",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            tool_calls = [
                                {"id": "call_run", "name": "run_workflow", "args": {"file": "examples/01_chat_harness.star"}},
                            ],
                        ),
                        stub_llm(text = "Workflow run completed."),
                    ],
                ),
            ],
            steps = [
                send_event(ClawEvent.MESSAGE, {"channel": "telegram", "text": "Run 01_chat_harness"}),
                assert_state(S.awaiting_approval),
                send_event(ClawEvent.APPROVE, {}),
            ],
            expect = [
                assert_quiescent(S.listening),
                assert_visited([S.listening, S.thinking, S.awaiting_approval, S.running_tool, S.thinking, S.listening]),
                assert_invoked(S.running_tool, times = 1),
                assert_context_where(
                    lambda ctx: ctx.reply == "Workflow run completed.",
                    label = "approved workflow executed and replied",
                ),
            ],
        ),
        scenario(
            name = "rejected_run_workflow_returns_to_llm_without_exec",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            tool_calls = [
                                {"id": "call_run", "name": "run_workflow", "args": {"file": "examples/01_chat_harness.star"}},
                            ],
                        ),
                        stub_llm(text = "Understood, skipping the run."),
                    ],
                ),
            ],
            steps = [
                send_event(ClawEvent.MESSAGE, {"channel": "slack", "text": "Run 01_chat_harness"}),
                assert_state(S.awaiting_approval),
                send_event(ClawEvent.REJECT, {"reason": "Not right now"}),
            ],
            expect = [
                assert_quiescent(S.listening),
                assert_not_visited([S.running_tool]),
                assert_invoked(S.running_tool, times = 0),
                assert_context_where(
                    lambda ctx: "skipping" in ctx.reply,
                    label = "rejection handled gracefully",
                ),
            ],
        ),
        scenario(
            name = "multiple_tool_calls_in_one_turn_all_receive_results",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            tool_calls = [
                                {"id": "call_list", "name": "list_workflows", "args": {}},
                                {"id": "call_check", "name": "check_workflow", "args": {"file": "examples/01_chat_harness.star"}},
                            ],
                        ),
                        stub_llm(text = "Listed workflows and checked 01_chat_harness.star!"),
                    ],
                ),
            ],
            steps = [
                send_event(ClawEvent.MESSAGE, {"channel": "webhook", "text": "List workflows and check 01_chat_harness"}),
            ],
            expect = [
                assert_quiescent(S.listening),
                assert_not_visited([S.awaiting_approval, S.failed]),
                assert_invoked(S.running_tool, times = 2),
                assert_context_where(
                    lambda ctx: len(ctx.messages) == 5 and "Listed workflows" in ctx.reply,
                    label = "both tool calls executed with tool_result messages before second LLM turn",
                ),
            ],
        ),
        scenario(
            name = "llm_error_transitions_to_failed",
            stubs = [
                stub_llm(S.thinking, error = "provider unavailable"),
            ],
            steps = [
                send_event(ClawEvent.MESSAGE, {"channel": "telegram", "text": "Hello"}),
            ],
            expect = [
                assert_quiescent(S.failed),
                assert_context_where(
                    lambda ctx: "provider unavailable" in ctx.error,
                    label = "error recorded in ctx.error",
                ),
            ],
        ),
    ],
)
