"""Offline test suite for 07_multi_statechart_orchestrator.star."""

load(
    "07_multi_statechart_orchestrator.star",
    "ImplementOutput",
    "S",
    "VerifyOutput",
    "chart",
)
load(
    "@starness/test",
    "assert_context",
    "assert_invoked",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "stub_cmd",
    "stub_sequence",
    "stub_statechart",
    "suite",
)

tests = suite(
    machine = chart,
    stubs = [
        stub_statechart(
            S.implement,
            final_state = "implemented",
            output = ImplementOutput(changed = True, summary = "patched handler"),
        ),
        stub_statechart(
            S.verify,
            final_state = "submitted",
            output = VerifyOutput(submitted = True, diagnostics = "all green"),
        ),
    ],
    scenarios = [
        scenario(
            name = "happy_path_submits_on_first_pass",
            expect = [
                assert_terminal(S.done),
                assert_visited([S.implement, S.verify, S.done]),
                assert_context(submitted = True, rework_round = 0, summary = "patched handler"),
                assert_invoked(S.implement, times = 1),
                assert_invoked(S.verify, times = 1),
            ],
        ),
        scenario(
            name = "rework_loop_recovers_on_second_verify",
            stubs = [
                stub_sequence(
                    S.verify,
                    items = [
                        stub_statechart(
                            final_state = "needs_rework",
                            output = VerifyOutput(submitted = False, diagnostics = "lint failed"),
                        ),
                        stub_statechart(
                            final_state = "submitted",
                            output = VerifyOutput(submitted = True, diagnostics = "lint fixed"),
                        ),
                    ],
                ),
            ],
            expect = [
                assert_terminal(S.done),
                assert_context(submitted = True, rework_round = 1, feedback = "lint failed"),
                assert_invoked(S.implement, times = 2),
                assert_invoked(S.verify, times = 2),
            ],
        ),
        scenario(
            name = "real_child_statechart_executes_with_nested_stubs",
            stubs = [
                stub_statechart(
                    S.verify,
                    real_statechart = True,
                    stubs = [
                        stub_cmd("run_suite", exit_code = 0, stdout = "all unit tests passed"),
                    ],
                ),
            ],
            expect = [
                assert_terminal(S.done),
                assert_context(submitted = True, rework_round = 0),
            ],
        ),
    ],
)
