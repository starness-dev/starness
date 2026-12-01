# Offline deterministic tests for `ui_showcase.star` using `@starness/test`.
#
# Run with:
#   starness check examples/ui_showcase_test.star
#   starness test examples/ui_showcase_test.star

load("ui_showcase.star", "S", "ShowcaseEvent", "chart")
load(
    "@starness/test",
    "assert_context_where",
    "assert_output",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "send_event",
    "suite",
)

tests = suite(
    machine = chart,
    scenarios = [
        scenario(
            name = "walk_all_five_screens_and_append_prompt",
            steps = [
                assert_state(S.display),
                send_event(ShowcaseEvent.NEXT),
                assert_state(S.inputs),
                send_event(ShowcaseEvent.BACK),
                assert_state(S.display),
                send_event(ShowcaseEvent.NEXT),
                send_event(ShowcaseEvent.NEXT),
                assert_state(S.markdown_review),
                send_event(ShowcaseEvent.REVISE),
                assert_state(S.markdown_review),
                send_event(ShowcaseEvent.APPROVE),
                assert_state(S.diff_review),
                send_event(ShowcaseEvent.APPROVE),
                assert_state(S.ai_elements),
                send_event(ShowcaseEvent.PROMPT, {"text": "Ship it!"}),
                send_event(ShowcaseEvent.FINISH),
            ],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.display, S.inputs, S.markdown_review, S.diff_review, S.ai_elements, S.done]),
                assert_output({"status": "showcase_complete"}),
                assert_context_where(
                    lambda ctx: len(ctx.ai_messages) == 4 and ctx.ai_messages[3]["text"] == "Ship it!",
                    label = "prompt appended to ai_messages",
                ),
            ],
        ),
        scenario(
            name = "early_finish_from_display",
            steps = [
                send_event(ShowcaseEvent.FINISH),
            ],
            expect = [
                assert_terminal(S.done),
                assert_output({"status": "showcase_complete"}),
            ],
        ),
    ],
)
