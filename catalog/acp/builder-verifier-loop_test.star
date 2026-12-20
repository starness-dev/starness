# Offline tests for `builder-verifier-loop.star`. Agent and command outputs are stubs: these scenarios verify routing,
# round accounting, what each agent is handed, and the human escalation — not the quality of the code produced.
# Stubs resolve instantly, so the loop-level ABORT (which kills a running agent/command) is not exercised here.
#   starness test catalog/acp/builder-verifier-loop_test.star

load("builder-verifier-loop.star", "DIFF_CMD", "Defect", "LoopEvent", "S", "VerificationReport", "chart")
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

TASK = "Add a --dry-run flag to `deploy`."
CTX = {"task": TASK, "verify_cmd": "cargo test -p deploy"}
DIFF = "diff --git a/src/deploy.rs b/src/deploy.rs\n+    if args.dry_run { return Ok(()); }"
APPROVE = VerificationReport(approved = True, summary = "Flag implemented and tested.")
UPLOADS = Defect(severity = "high", file = "src/deploy.rs", detail = "--dry-run still uploads artifacts.")
REJECT = VerificationReport(approved = False, summary = "Dry run has side effects.", defects = [UPLOADS])
FAIL = stub_cmd(S.running_checks, exit_code = 101, stdout = "test deploy::dry_run ... FAILED", stderr = "error: test failed")
PASS = stub_cmd(S.running_checks, stdout = "test result: ok. 12 passed")

def verifier(*reports):
    return stub_sequence("verifier", [stub_agent("verifier", artifacts = {"submit_verification": r}) for r in reports], repeat_last = True)

def builder_gets(*needles):
    """Every Builder call is either the task verbatim (round 1) or a retry carrying all of `needles`."""
    return lambda call: call.prompt == TASK or all([n in call.prompt for n in needles])

def verifier_sees_submission(call):
    return call.tools == ["submit_verification"] and all([s in call.prompt for s in [TASK, "dry_run { return", "12 passed", "Do not edit files"]])

tests = suite(
    machine = chart,
    stubs = [stub_agent("builder", text = "Done."), stub_cmd(S.capturing_diff, stdout = DIFF), PASS, verifier(APPROVE)],
    scenarios = [
        scenario(
            name = "clean_first_round_is_verified",
            context = CTX,
            expect = [
                assert_terminal(S.verified),
                assert_invoked("builder", times = 1, check = lambda call: call.prompt == TASK),
                assert_visited([S.loop, S.building, S.capturing_diff, S.running_checks, S.verifying, S.verified], exact = True),
                # Agents take no cwd, so both commands must also run in the launch directory (the target repo).
                assert_invoked(S.capturing_diff, times = 1, check = lambda call: call.cmd == DIFF_CMD and call.cwd == None),
                assert_invoked(S.running_checks, times = 1, check = lambda call: call.cmd == ["sh", "-c", "cargo test -p deploy"] and call.cwd == None),
                assert_invoked("verifier", times = 1, check = verifier_sees_submission),
                assert_context(round = 1, verdict_summary = "Flag implemented and tested.", diff = DIFF),
            ],
        ),
        scenario(
            name = "failing_tests_skip_verifier_and_round_two_passes",
            context = CTX,
            stubs = [stub_sequence(S.running_checks, [FAIL, PASS])],
            expect = [
                assert_terminal(S.verified),
                assert_invoked("builder", times = 2, check = builder_gets("dry_run ... FAILED", "error: test failed", "\"test_exit_code\":101")),
                assert_invoked("verifier", times = 1),
                assert_context(round = 2, test_exit_code = 0),
            ],
        ),
        scenario(
            name = "verifier_rejects_with_defects_and_builder_fixes_them",
            context = CTX,
            stubs = [verifier(REJECT, APPROVE)],
            expect = [
                assert_terminal(S.verified),
                assert_invoked("builder", times = 2, check = builder_gets("still uploads artifacts", "src/deploy.rs")),
                assert_invoked("verifier", times = 2),
                assert_context(round = 2, defect_rows = []),
            ],
        ),
        scenario(
            name = "exhausted_rounds_pause_for_human_then_retry_with_comments",
            context = dict(CTX, max_rounds = 2),
            stubs = [verifier(REJECT, REJECT, APPROVE)],
            steps = [
                assert_state(S.awaiting_human),
                send_event(LoopEvent.RETRY, {"comments": [{"line": 2, "comment": "Gate the upload on dry_run too."}]}),
            ],
            expect = [
                assert_terminal(S.verified),
                assert_invoked("builder", times = 3, check = builder_gets("still uploads artifacts")),
                assert_invoked("builder", times = 3, check = lambda call: "Gate the upload" not in call.prompt or "line 2: Gate the upload on dry_run too." in call.prompt),
                assert_context(round = 3, max_rounds = 3, human_feedback = "line 2: Gate the upload on dry_run too.", escalation_reason = ""),
            ],
        ),
        scenario(
            # Chain scenarios above can't tell which call is which; seed round 2 to prove a retry is never the bare task.
            name = "retry_prompt_always_carries_feedback",
            context = dict(CTX, round = 2, max_rounds = 2, test_exit_code = 101, test_output = "dry_run ... FAILED", defect_rows = [["high", "src/deploy.rs", "uploads"]]),
            expect = [
                assert_terminal(S.verified),
                assert_invoked("builder", times = 1, check = lambda call: call.prompt != TASK and builder_gets("<previous_round_feedback>", "dry_run ... FAILED", "uploads")(call)),
            ],
        ),
        scenario(
            name = "exhausted_rounds_human_approves_as_is",
            context = dict(CTX, max_rounds = 1),
            stubs = [verifier(REJECT)],
            steps = [assert_state(S.awaiting_human), send_event(LoopEvent.APPROVE)],
            expect = [
                assert_terminal(S.verified),
                assert_invoked("verifier", times = 1),
                assert_context(escalation_reason = "Verifier still rejects after 1 round(s).", defect_rows = [["high", "src/deploy.rs", "--dry-run still uploads artifacts."]]),
            ],
        ),
        scenario(
            name = "exhausted_test_failures_escalate_then_human_aborts",
            context = dict(CTX, max_rounds = 1),
            stubs = [FAIL],
            steps = [assert_state(S.awaiting_human), send_event(LoopEvent.ABORT)],
            expect = [
                assert_terminal(S.aborted),
                assert_not_visited([S.verifying]),
                assert_context(round = 1, test_exit_code = 101, escalation_reason = "`cargo test -p deploy` still fails after 1 round(s)."),
            ],
        ),
        scenario(
            name = "rejection_without_defects_fails",
            context = CTX,
            stubs = [verifier(VerificationReport(approved = False, summary = "Not good."))],
            expect = [assert_terminal(S.failed), assert_context_where(lambda ctx: "at least one defect" in ctx.error, label = "validator error captured")],
        ),
        scenario(
            name = "missing_verification_artifact_fails",
            context = CTX,
            stubs = [stub_agent("verifier", text = "Looks good to me.")],
            expect = [assert_terminal(S.failed), assert_context_where(lambda ctx: "submit_verification" in ctx.error, label = "missing artifact captured")],
        ),
        scenario(
            name = "diff_capture_failure_stops_before_checks",
            context = CTX,
            stubs = [stub_cmd(S.capturing_diff, exit_code = 128, stderr = "fatal: ambiguous argument 'HEAD': unknown revision")],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.running_checks, times = 0),
                assert_invoked("verifier", times = 0),
                assert_context_where(lambda ctx: "unknown revision" in ctx.error, label = "diff error captured"),
            ],
        ),
        scenario(
            name = "builder_crash_is_captured",
            context = CTX,
            stubs = [stub_agent("builder", error = "claude: command not found")],
            expect = [assert_terminal(S.failed), assert_context_where(lambda ctx: "claude: command not found" in ctx.error, label = "builder error captured")],
        ),
    ],
)
