# Offline tests for `super-team-loop.star`. Agent and command outputs are stubs: these scenarios verify routing,
# the human plan gate, bounded retries, artifact validation, and what each agent is handed on every call.
#   starness test catalog/acp/super-team-loop_test.star

load("super-team-loop.star", "BuildReport", "EngineeringPlan", "LoopEvent", "ReviewVerdict", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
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

CTX = {"task": "Add rate limiting to /login.", "test_cmd": "cargo test -p auth"}
PLAN = EngineeringPlan(summary = "Token bucket per IP", markdown = "## Steps\n1. Add limiter middleware")
PLAN_V2 = EngineeringPlan(summary = "Token bucket per IP+user", markdown = "## Steps\n1. Key limiter on IP and username")
BUILD = BuildReport(summary = "Added limiter.", files_changed = ["src/login.rs"])
OK = ReviewVerdict(approved = True, summary = "LGTM.")
SQLI = ReviewVerdict(approved = False, summary = "Unsafe.", findings = ["Username interpolated into SQL in src/login.rs"])
PASS = stub_cmd(S.verifying, stdout = "test result: ok. 9 passed")
FAIL = stub_cmd(S.verifying, exit_code = 101, stdout = "test login::limits ... FAILED")

def checked(target, respond):
    # Per-call handoff check: `respond(prompt)` returns (artifacts, problems); any problem makes the stubbed agent
    # error with the exact mismatch, so the chart ends in `failed` instead of silently passing.
    def run(req):
        artifacts, bad = respond(req.prompt)
        return {"error": "unexpected %s prompt: %s" % (target, bad)} if bad else {"artifacts": artifacts}
    return stub_agent(target, respond = run)

def problems(prompt, has = [], lacks = []):
    return ["missing " + s for s in has if s not in prompt] + ["unexpected " + s for s in lacks if s in prompt]

def architect_revisions(prompt):
    if "<human_feedback>" not in prompt:
        return {"submit_plan": PLAN}, []
    return {"submit_plan": PLAN_V2}, problems(prompt, has = ["Steps: Also key on username.", "Add limiter middleware"])

def builder_rounds(prompt):
    if '"round":2' in prompt:
        return {"submit_build": BUILD}, problems(prompt, has = ["login::limits ... FAILED"], lacks = ["[security]"])
    if '"round":3' in prompt:
        return {"submit_build": BUILD}, problems(prompt, has = ["[security] Username interpolated", "9 passed"], lacks = ["FAILED"])
    return {"submit_build": BUILD}, problems(prompt, has = ["Add limiter middleware"], lacks = ["previous_round_feedback"])

def reviewer(target, *verdicts):
    return stub_sequence(target, [stub_agent(target, artifacts = {"submit_review": v}) for v in verdicts], repeat_last = True)

def approve_plan():
    return [assert_state(S.awaiting_plan_approval), send_event(LoopEvent.APPROVE)]

tests = suite(
    machine = chart,
    stubs = [
        stub_agent("architect", artifacts = {"submit_plan": PLAN}),
        stub_agent("builder", artifacts = {"submit_build": BUILD}),
        PASS,
        reviewer("security", OK),
        reviewer("correctness", OK),
    ],
    scenarios = [
        scenario(
            name = "approved_plan_builds_passes_tests_and_both_reviewers_approve",
            context = CTX,
            stubs = [checked("builder", builder_rounds)],
            steps = approve_plan(),
            expect = [
                assert_terminal(S.done),
                assert_visited([S.planning, S.awaiting_plan_approval, S.building, S.verifying, S.done]),
                assert_invoked("builder", times = 1),
                assert_invoked(S.verifying, times = 1, check = lambda call: call.cmd == ["sh", "-c", "cargo test -p auth"]),
                assert_invoked("security", times = 1, check = lambda call: "9 passed" in call.prompt and "src/login.rs" in call.prompt),
                assert_invoked("correctness", times = 1, check = lambda call: call.config.get("sandbox") == "read-only"),
                assert_context(round = 1, plan_revision = 1, security_approved = True, correctness_approved = True, review_findings = [], error = ""),
            ],
        ),
        scenario(
            name = "plan_waits_for_human_and_nothing_is_built_before_approve",
            context = CTX,
            expect = [
                assert_quiescent(S.awaiting_plan_approval),
                assert_invoked("architect", times = 1, check = lambda call: call.config.get("sandbox") == "read-only"),
                assert_invoked("builder", times = 0),
                assert_invoked(S.verifying, times = 0),
                assert_context(plan_markdown = PLAN.markdown, plan_summary = PLAN.summary),
            ],
        ),
        scenario(
            name = "human_requests_plan_revisions_before_any_code_is_written",
            context = CTX,
            stubs = [
                checked("architect", architect_revisions),
                checked("builder", lambda p: ({"submit_build": BUILD}, problems(p, has = ["Key limiter on IP and username"], lacks = ["Add limiter"]))),
            ],
            steps = [
                assert_state(S.awaiting_plan_approval),
                send_event(LoopEvent.REQUEST_REVISIONS, {"comments": [{"heading": "Steps", "quote": "", "comment": "Also key on username."}]}),
                assert_state(S.awaiting_plan_approval),
                send_event(LoopEvent.APPROVE),
            ],
            expect = [
                assert_terminal(S.done),
                assert_invoked("architect", times = 2),
                assert_invoked("builder", times = 1),
                assert_context(plan_revision = 2, plan_summary = "Token bucket per IP+user", error = ""),
            ],
        ),
        scenario(
            name = "human_aborts_plan_and_nothing_is_built",
            context = CTX,
            steps = [send_event(LoopEvent.ABORT)],
            expect = [assert_terminal(S.aborted), assert_not_visited([S.building]), assert_invoked("builder", times = 0)],
        ),
        scenario(
            name = "failing_tests_then_reviewer_findings_are_fixed_on_later_rounds",
            context = CTX,
            stubs = [
                stub_sequence(S.verifying, [FAIL, PASS], repeat_last = True),
                reviewer("security", SQLI, OK),
                checked("builder", builder_rounds),
            ],
            steps = approve_plan(),
            expect = [
                assert_terminal(S.done),
                assert_invoked("builder", times = 3),
                assert_invoked(S.verifying, times = 3),
                assert_invoked("security", times = 2),
                assert_context(round = 3, review_findings = [], security_approved = True, error = ""),
            ],
        ),
        scenario(
            name = "tests_keep_failing_until_max_rounds_and_reviewers_never_run",
            context = dict(CTX, max_rounds = 2),
            stubs = [FAIL],
            steps = approve_plan(),
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.reviewing]),
                assert_invoked("builder", times = 2),
                assert_invoked(S.verifying, times = 2),
                assert_invoked("security", times = 0),
                assert_invoked("correctness", times = 0),
                assert_context(round = 2, test_output = "exit 101\ntest login::limits ... FAILED", error = "`cargo test -p auth` still fails after 2 round(s)."),
            ],
        ),
        scenario(
            name = "reviewer_rejections_exhaust_max_rounds_and_fail",
            context = dict(CTX, max_rounds = 2),
            stubs = [reviewer("correctness", SQLI)],
            steps = approve_plan(),
            expect = [
                assert_terminal(S.failed),
                assert_invoked("builder", times = 2),
                assert_invoked("correctness", times = 2),
                assert_context(error = "Reviewers still reject after 2 round(s):\n[correctness] Username interpolated into SQL in src/login.rs"),
            ],
        ),
        scenario(
            name = "security_reviewer_crash_is_captured_as_failure",
            context = CTX,
            stubs = [stub_agent("security", error = "codex: command not found")],
            steps = approve_plan(),
            expect = [assert_terminal(S.failed), assert_invoked("correctness", times = 1),
                      assert_context(error = "service `__starness_builtin_acp__`: STUB_ERROR: codex: command not found")],
        ),
        scenario(
            name = "correctness_rejection_without_findings_fails_artifact_validation",
            context = CTX,
            stubs = [reviewer("correctness", ReviewVerdict(approved = False, summary = "Nope."))],
            steps = approve_plan(),
            expect = [assert_terminal(S.failed), assert_invoked("security", times = 1),
                      assert_context(error = "service `__starness_builtin_acp__`: artifact `submit_review` failed validation: A rejection must list at least one finding.")],
        ),
    ],
)
