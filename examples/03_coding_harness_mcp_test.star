# Offline deterministic tests for `03_coding_harness_mcp.star` using `@starness/test`.
#
# Run with:
#   starness check examples/03_coding_harness_mcp_test.star
#   starness test examples/03_coding_harness_mcp_test.star

load("03_coding_harness_mcp.star", "HarnessEvent", "PermAction", "S", "chart")
load(
    "@starness/test",
    "assert_context",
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
    "stub_mcp",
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
    ],
    scenarios = [
        scenario(
            name = "mixed_bash_and_remote_mcp_batch_runs_concurrently",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            text = "Checking local git status and Linear issues in parallel.",
                            tool_calls = [
                                {"id": "call_git", "name": "bash", "args": {"command": "git status -s"}},
                                {
                                    "id": "call_linear",
                                    "name": "mcp_call",
                                    "args": {"tool": "list_issues", "arguments": {"team": "ENG"}},
                                },
                            ],
                        ),
                        stub_llm(text = "Workspace is clean and ENG-42 is open."),
                    ],
                ),
                stub_cmd("call_git", exit_code = 0, stdout = "clean"),
                stub_mcp(
                    "linear",
                    tool = "list_issues",
                    result = {"issues": [{"id": "ENG-42", "title": "Add @starness/test"}]},
                ),
            ],
            steps = [
                send_event(HarnessEvent.PROMPT, {"text": "Check status and open issues"}),
                assert_state(S.gather_input),
                send_event(HarnessEvent.EXIT),
            ],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.gather_input, S.thinking, S.classifying_permission, S.acting, S.thinking, S.gather_input, S.done]),
                assert_not_visited([S.awaiting_approval, S.failed]),
                assert_context(tool_runs = 2, tool_errors = 0),
                assert_invoked(
                    "linear",
                    tool = "list_issues",
                    times = 1,
                    check = lambda call: call.args["team"] == "ENG",
                ),
            ],
        ),
        scenario(
            name = "mcp_mutation_pauses_for_human_approval",
            stubs = [
                stub_sequence(
                    S.thinking,
                    items = [
                        stub_llm(
                            tool_calls = [
                                {
                                    "id": "call_create",
                                    "name": "mcp_call",
                                    "args": {"tool": "create_issue", "arguments": {"title": "Ship tests"}},
                                },
                            ],
                        ),
                        stub_llm(text = "Created ENG-99."),
                    ],
                ),
                stub_decision(
                    S.classifying_permission,
                    answers = {
                        "action": decision_answer(PermAction.ASK_HUMAN, prob = 0.91, confidence = 0.9),
                        "destructive": decision_answer("no", prob = 0.98),
                    },
                ),
                stub_mcp("linear", tool = "create_issue", result = {"id": "ENG-99"}),
            ],
            steps = [
                send_event(HarnessEvent.PROMPT, {"text": "File a Linear issue"}),
                assert_state(S.awaiting_approval),
                send_event(HarnessEvent.APPROVE),
            ],
            expect = [
                assert_quiescent(S.gather_input),
                assert_context(tool_runs = 1, tool_errors = 0),
                assert_invoked("linear", tool = "create_issue", times = 1),
            ],
        ),
    ],
)
