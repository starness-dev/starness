# Offline deterministic tests for `01_chat_harness.star` using `@starness/test`.
#
# Run with:
#   starness check examples/01_chat_harness_test.star
#   starness test examples/01_chat_harness_test.star

load("01_chat_harness.star", "ChatEvent", "S", "chart")
load(
    "@starness/test",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "send_event",
    "stub_llm",
    "stub_sequence",
    "suite",
)

tests = suite(
    machine = chart,
    stubs = [
        stub_llm(S.thinking, text = "Hello from stub!"),
    ],
    scenarios = [
        scenario(
            name = "multi_turn_chat_then_exit",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(text = "First reply."),
                        stub_llm(text = "Second reply."),
                    ],
                ),
            ],
            steps = [
                assert_state(S.gather_input),
                send_event(ChatEvent.PROMPT, {"text": "Hi there"}),
                assert_state(S.gather_input),
                send_event(ChatEvent.PROMPT, {"text": "Tell me more"}),
                assert_state(S.gather_input),
                send_event(ChatEvent.PROMPT, {"text": "/exit"}),
            ],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.gather_input, S.thinking, S.gather_input, S.done]),
                assert_not_visited([S.failed]),
                assert_context_where(
                    lambda ctx: len(ctx.messages) == 4,
                    label = "4 messages recorded (2 user + 2 assistant)",
                ),
                assert_invoked(
                    S.thinking,
                    times = 2,
                    check = lambda call: call.kind == "llm" and call.system == "You are a concise, helpful assistant.",
                    label = "system prompt forwarded on every turn",
                ),
            ],
        ),
        scenario(
            name = "empty_prompt_stays_quiescent",
            steps = [
                send_event(ChatEvent.PROMPT, {"text": "   "}),
            ],
            expect = [
                assert_quiescent(S.gather_input),
                assert_invoked(S.thinking, times = 0),
            ],
        ),
        scenario(
            name = "llm_error_routes_to_failed",
            stubs = [
                stub_llm(S.thinking, error = "upstream rate limit"),
            ],
            steps = [
                send_event(ChatEvent.PROMPT, {"text": "Trigger failure"}),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_context_where(
                    lambda ctx: "upstream rate limit" in ctx.error,
                    label = "error message captured in ctx.error",
                ),
                assert_invoked(S.thinking, times = 1),
            ],
        ),
    ],
)
