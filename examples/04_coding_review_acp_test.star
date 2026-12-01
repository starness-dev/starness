# Offline deterministic tests for `04_coding_review_acp.star` using `@starness/test`.
#
# Run with:
#   starness check examples/04_coding_review_acp_test.star
#   starness test examples/04_coding_review_acp_test.star

load(
    "04_coding_review_acp.star",
    "Finding",
    "ImplementationReport",
    "ReviewEvent",
    "ReviewVerdict",
    "S",
    "chart",
)
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "send_event",
    "stub_agent",
    "stub_cmd",
    "stub_sequence",
    "suite",
)

tests = suite(
    machine = chart,
    stubs = [
        stub_agent(
            "implementer",
            text = "Implemented changes.",
            artifacts = {
                "submit_implementation": ImplementationReport(
                    summary = "Added retry backoff",
                    files_changed = ["src/retry.rs"],
                ),
            },
        ),
        stub_cmd(S.capturing_diff, exit_code = 0, stdout = "diff --git a/src/retry.rs b/src/retry.rs\n+pub fn backoff() {}"),
        stub_agent(
            "reviewer",
            text = "Looks good.",
            artifacts = {
                "add_finding": [],
                "submit_verdict": ReviewVerdict(approved = True, summary = "Clean implementation"),
            },
        ),
    ],
    scenarios = [
        scenario(
            name = "reviewer_rejects_first_attempt_then_approves_second_and_human_signs_off",
            stubs = [
                stub_sequence(
                    "reviewer",
                    items = [
                        stub_agent(
                            text = "Found an edge case.",
                            artifacts = {
                                "add_finding": [
                                    Finding(
                                        severity = "high",
                                        file = "src/retry.rs",
                                        message = "Guard against zero jitter",
                                    ),
                                ],
                                "submit_verdict": ReviewVerdict(
                                    approved = False,
                                    summary = "Needs edge-case fix",
                                ),
                            },
                        ),
                        stub_agent(
                            text = "Fixed cleanly.",
                            artifacts = {
                                "add_finding": [],
                                "submit_verdict": ReviewVerdict(
                                    approved = True,
                                    summary = "LGTM after fix",
                                ),
                            },
                        ),
                    ],
                ),
            ],
            steps = [
                send_event(ReviewEvent.SUBMIT_TASK, {"text": "Add exponential backoff"}),
                assert_state(S.human_review),
                send_event(ReviewEvent.APPROVE),
            ],
            expect = [
                assert_terminal(S.approved),
                assert_visited([S.gather_task, S.implementing, S.capturing_diff, S.reviewing, S.implementing, S.capturing_diff, S.reviewing, S.human_review, S.approved]),
                assert_not_visited([S.failed, S.aborted]),
                assert_context(
                    attempt = 2,
                    reviewer_approved = True,
                    reviewer_summary = "LGTM after fix",
                ),
                assert_invoked("implementer", times = 2),
                assert_invoked(S.capturing_diff, times = 2),
                assert_invoked("reviewer", times = 2),
            ],
        ),
        scenario(
            name = "human_requests_changes_loops_back_with_feedback_then_aborts",
            steps = [
                send_event(ReviewEvent.SUBMIT_TASK, {"text": "Add retry"}),
                assert_state(S.human_review),
                send_event(ReviewEvent.REQUEST_CHANGES, {"comment": "Add unit tests too"}),
                assert_state(S.human_review),
                send_event(ReviewEvent.ABORT),
            ],
            expect = [
                assert_terminal(S.aborted),
                assert_context(attempt = 2, human_feedback = "Add unit tests too"),
                assert_invoked("implementer", times = 2),
            ],
        ),
        scenario(
            name = "missing_required_implementation_artifact_routes_to_failed",
            stubs = [
                stub_agent("implementer", text = "Forgot to submit report", artifacts = {}),
            ],
            steps = [
                send_event(ReviewEvent.SUBMIT_TASK, {"text": "Refactor parser"}),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.capturing_diff, S.reviewing]),
                assert_context_where(
                    lambda ctx: "submit_implementation" in ctx.error,
                    label = "missing required artifact surfaced in ctx.error",
                ),
            ],
        ),
    ],
)
