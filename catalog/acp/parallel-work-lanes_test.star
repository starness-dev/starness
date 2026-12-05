# Offline tests for `parallel-work-lanes.star`. Agent and command outputs are stubs: these scenarios verify routing,
# the production artifact validators (plan shape, canonical disjoint paths, reported edits, issues-on-reject), and
# diagnostics capture for every failure path.
#   starness test catalog/acp/parallel-work-lanes_test.star

load("parallel-work-lanes.star", "IntegrationIssue", "IntegrationVerdict", "LanePlan", "LaneResult", "LaneSpec", "LaneStatus", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "stub_agent",
    "stub_cmd",
    "suite",
)

CTX = {"task": "Add pagination to the users API, client, and CLI", "test_cmd": "cargo test --workspace"}
API = LaneSpec(name = "api", files = ["server/src/users.rs"], instructions = "Add `page` and `per_page` query params.")
CLIENT = LaneSpec(name = "client", files = ["client/src/users.rs"], instructions = "Expose `list_users(page, per_page)`.")
CLI = LaneSpec(name = "cli", files = ["cli/src/users.rs"], instructions = "Add `--page` and `--per-page` flags.")
IFACE = "GET /users?page=<u32>&per_page=<u32> -> {items, next_page}"
PLAN = LanePlan(lanes = [API, CLIENT, CLI], interfaces = IFACE)
SPECS = {"lane_1": API, "lane_2": CLIENT, "lane_3": CLI}
MISMATCH = IntegrationIssue(lanes = ["api", "client"], file = "client/src/users.rs", detail = "Client sends `perPage`; server expects `per_page`.", fix = "Rename the client query param to `per_page`.")

def plan(lanes, interfaces = IFACE):
    return stub_agent(S.planning, artifacts = {"submit_lane_plan": LanePlan(lanes = lanes, interfaces = interfaces)})

def lane(name, status = LaneStatus.DONE, blockers = [], files = None):
    return stub_agent(name, artifacts = {"submit_lane_result": LaneResult(
        status = status, summary = name + " finished.", files_changed = SPECS[name].files if files == None else files, blockers = blockers)})

def verdict(approved, issues = []):
    return stub_agent(S.integrating, artifacts = {"submit_integration_verdict": IntegrationVerdict(approved = approved, summary = "Audit done.", issues = issues)})

def worker_sees(spec):
    return lambda call: all([s in call.prompt for s in ["Owned files: " + spec.files[0], "Shared interfaces: " + IFACE]]) and \
        call.prompt.endswith("Lane instructions:\n" + spec.instructions)

def fails_with(name, stubs, text, never = S.verifying_tests):
    return scenario(name = name, context = CTX, stubs = stubs, expect = [
        assert_terminal(S.failed),
        assert_not_visited([never]),
        assert_context_where(lambda ctx: text in "\n".join([ctx.error] + ctx.blockers), label = "diagnostics contain " + text),
    ])

tests = suite(
    machine = chart,
    stubs = [plan(PLAN.lanes), lane("lane_1"), lane("lane_2"), lane("lane_3"), stub_cmd(S.verifying_tests, stdout = "test result: ok"), verdict(True)],
    scenarios = [
        scenario(
            name = "three_disjoint_lanes_pass_tests_and_integrator_approves",
            context = CTX,
            expect = [
                assert_terminal(S.completed),
                assert_visited([S.planning, S.verifying_tests, S.integrating, S.completed]),
                assert_invoked("lane_1", times = 1, check = worker_sees(API)),
                assert_invoked("lane_2", times = 1, check = worker_sees(CLIENT)),
                assert_invoked("lane_3", times = 1, check = worker_sees(CLI)),
                assert_invoked(S.verifying_tests, check = lambda call: call.cmd == ["sh", "-c", "cargo test --workspace"]),
                assert_invoked(S.integrating, times = 1, check = lambda call: call.tools == ["submit_integration_verdict"]),
                assert_context(test_exit_code = 0, blockers = [], integration_issues = [], error = ""),
            ],
        ),
        # Planning validator and service errors never start a worker.
        fails_with("overlapping_lanes_rejected", [plan([API, CLIENT, LaneSpec(name = "cli", files = CLIENT.files, instructions = "x")])], "lanes must be disjoint", S.executing_lanes),
        fails_with("alias_path_rejected", [plan([API, CLIENT, LaneSpec(name = "cli", files = ["./server/src/users.rs"], instructions = "x")])], "canonical repo-relative path", S.executing_lanes),
        fails_with("wrong_lane_count_rejected", [plan([API, CLIENT])], "exactly 3 lanes, got 2", S.executing_lanes),
        fails_with("empty_lane_inputs_rejected", [plan([API, CLIENT, LaneSpec(name = "cli", files = [], instructions = " ")])], "at least one file", S.executing_lanes),
        fails_with("architect_service_error", [stub_agent(S.planning, error = "agy: command not found")], "agy: command not found", S.executing_lanes),
        scenario(
            name = "blocked_lane_and_crashed_lane_route_to_failed_with_blockers",
            context = CTX,
            stubs = [
                lane("lane_2", status = LaneStatus.BLOCKED, blockers = ["Needs a new field on server/src/users.rs (owned by api)."]),
                stub_agent("lane_3", error = "claude: command not found"),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.verifying_tests, S.integrating]),
                assert_context(error = "2 lane(s) did not complete."),
                assert_context_where(
                    lambda ctx: len(ctx.blockers) == 2 and
                                sorted(ctx.blockers)[0] == "lane_2 (BLOCKED): Needs a new field on server/src/users.rs (owned by api)." and
                                sorted(ctx.blockers)[1].startswith("lane_3 (ERROR): ") and "claude: command not found" in sorted(ctx.blockers)[1],
                    label = "blocked and crashed lanes both reported",
                ),
            ],
        ),
        fails_with("reported_foreign_file_edit_rejected", [lane("lane_1", files = ["server/src/users.rs", "cli/src/users.rs"])], "Reported edits outside this lane: cli/src/users.rs"),
        fails_with("blocked_without_blockers_rejected", [lane("lane_1", status = LaneStatus.BLOCKED)], "A BLOCKED result must list at least one blocker."),
        scenario(
            name = "failing_workspace_tests_capture_exit_code_and_output",
            context = CTX,
            stubs = [stub_cmd(S.verifying_tests, exit_code = 101, stdout = "running 12 tests", stderr = "test users::paginates ... FAILED")],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.integrating, times = 0),
                assert_context(test_exit_code = 101, test_output = "running 12 tests\ntest users::paginates ... FAILED", error = "`cargo test --workspace` exited with code 101."),
            ],
        ),
        fails_with("test_command_error", [stub_cmd(S.verifying_tests, error = "sh: spawn failed")], "sh: spawn failed", S.integrating),
        scenario(
            name = "integrator_flags_cross_lane_mismatch",
            context = CTX,
            stubs = [verdict(False, [MISMATCH])],
            expect = [assert_terminal(S.needs_rework), assert_context(integration_summary = "Audit done.", integration_issues = [MISMATCH], error = "")],
        ),
        fails_with("rejection_without_issues_rejected", [verdict(False)], "at least one integration issue", S.needs_rework),
        fails_with("integrator_service_error", [stub_agent(S.integrating, error = "codex: not logged in")], "codex: not logged in", S.completed),
    ],
)
