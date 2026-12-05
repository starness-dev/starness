# Offline tests for `pr-specialist-review.star`. Agent and LLM outputs are stubs: these scenarios verify routing,
# the commands sent to `gh`, error capture, and that CANCEL never posts — not the semantic quality of the reviews.
#   starness test catalog/acp/pr-specialist-review_test.star

load("pr-specialist-review.star", "Finding", "HumanEvent", "S", "Severity", "SpecialistVerdict", "chart")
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
    "stub_llm",
    "suite",
)

PR = {"pr_number": "42", "repo": "floodfx/starchart"}
DIFF = "diff --git a/src/db.rs b/src/db.rs\n+let q = format!(\"SELECT * FROM users WHERE id = {}\", id);"
SQLI = Finding(severity = Severity.CRITICAL, file = "src/db.rs", line = 1, title = "SQL injection", detail = "User id is interpolated into SQL.")
MERGED = {"severity": "CRITICAL", "file": "src/db.rs", "line": 1, "title": "SQL injection", "specialists": ["security", "correctness"]}
BRANCHES = ["security", "correctness", "maintainability"]

def clean(target):
    return stub_agent(target, artifacts = {"add_finding": [], "submit_verdict": SpecialistVerdict(approve = True, summary = "No issues.")})

def synth(action, rows = []):
    return stub_llm(S.synthesizing, output = {"action": action, "findings": rows, "body": "Review body for " + action})

def failed_with(text):
    return assert_context_where(lambda ctx: text in ctx.error, label = "error contains " + text)

tests = suite(
    machine = chart,
    stubs = [stub_cmd(S.loading_diff, stdout = DIFF), stub_cmd(S.posting_review)] + [clean(b) for b in BRANCHES] + [synth("APPROVE")],
    scenarios = [
        scenario(
            name = "clean_diff_all_approve_then_human_posts_approval",
            context = PR,
            steps = [assert_state(S.awaiting_human), send_event(HumanEvent.APPROVE)],
            expect = [
                assert_terminal(S.posted),
                assert_invoked(S.loading_diff, check = lambda call: call.cmd == ["gh", "pr", "diff", "42", "--repo", "floodfx/starchart", "--color", "never"]),
                assert_invoked("security", times = 1, check = lambda call: "security specialist" in call.prompt),
                assert_invoked(S.posting_review, times = 1, check = lambda call: call.cmd == ["gh", "pr", "review", "42", "--repo", "floodfx/starchart", "--approve", "--body", "Review body for APPROVE"]),
                assert_context(recommended = "APPROVE", action = "APPROVE", finding_rows = [], error = ""),
            ],
        ),
        scenario(
            name = "duplicate_critical_findings_reach_synthesis_and_human_requests_changes",
            context = PR,
            stubs = [
                stub_agent("security", artifacts = {"add_finding": [SQLI], "submit_verdict": SpecialistVerdict(approve = False, summary = "SQLi.")}),
                stub_agent("correctness", artifacts = {"add_finding": [SQLI], "submit_verdict": SpecialistVerdict(approve = False, summary = "Unsafe query.")}),
                synth("REQUEST_CHANGES", [MERGED]),
            ],
            steps = [send_event(HumanEvent.REQUEST_CHANGES, {"body": "Please parameterize the query."})],
            expect = [
                assert_terminal(S.posted),
                assert_invoked(S.synthesizing, check = lambda call: call.prompt.count("SQL injection") == 2),
                assert_invoked(S.posting_review, check = lambda call: "--request-changes" in call.cmd and call.cmd[-1] == "Please parameterize the query."),
                assert_context(recommended = "REQUEST_CHANGES", finding_rows = [["CRITICAL", "src/db.rs:1", "SQL injection", "security, correctness"]]),
            ],
        ),
        scenario(
            name = "human_cancels_and_nothing_is_posted",
            stubs = [synth("COMMENT")],
            steps = [send_event(HumanEvent.CANCEL)],
            expect = [
                assert_terminal(S.cancelled),
                assert_invoked(S.loading_diff, check = lambda call: call.cmd == ["git", "diff", "--no-color"]),
                assert_invoked(S.posting_review, times = 0),
            ],
        ),
        scenario(
            name = "reviewer_error_and_missing_verdict_do_not_block_peers",
            context = PR,
            stubs = [
                stub_agent("maintainability", error = "agy: command not found"),
                stub_agent("correctness", artifacts = {"add_finding": [SQLI]}),  # never calls required submit_verdict
                synth("COMMENT"),
            ],
            steps = [send_event(HumanEvent.COMMENT)],
            expect = [
                assert_terminal(S.posted),
                assert_invoked(S.synthesizing, check = lambda call: "agy: command not found" in call.prompt),
                assert_context_where(lambda ctx: ctx.reports["correctness"].error != "" and ctx.reports["security"].approve, label = "missing verdict recorded as reviewer error"),
                assert_invoked(S.posting_review, check = lambda call: "--comment" in call.cmd),
            ],
        ),
        scenario(
            name = "all_reviewers_fail_skips_synthesis",
            context = PR,
            stubs = [stub_agent(b, error = "harness crashed") for b in BRANCHES],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.synthesizing, S.awaiting_human]),
                failed_with("All specialist reviewers failed"),
            ],
        ),
        scenario(
            name = "empty_diff_ends_in_failed_without_review",
            context = PR,
            stubs = [stub_cmd(S.loading_diff, stdout = "  \n")],
            expect = [
                assert_terminal(S.failed),
                assert_visited([S.loading_diff, S.failed], exact = True),
                assert_context(error = "The diff is empty; nothing to review."),
            ],
        ),
        scenario(
            name = "gh_pr_diff_failure_stops_before_reviewers",
            context = PR,
            stubs = [stub_cmd(S.loading_diff, exit_code = 1, stderr = "no pull requests found")],
            expect = [
                assert_terminal(S.failed),
                assert_visited([S.loading_diff, S.failed], exact = True),
                assert_invoked("security", times = 0),
                failed_with("no pull requests found"),
            ],
        ),
        scenario(
            name = "synthesis_llm_failure_ends_in_failed",
            context = PR,
            stubs = [stub_llm(S.synthesizing, error = "rate limited")],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.awaiting_human]),
                assert_invoked(S.posting_review, times = 0),
                failed_with("rate limited"),
            ],
        ),
        scenario(
            name = "gh_pr_review_failure_ends_in_failed",
            context = PR,
            stubs = [stub_cmd(S.posting_review, exit_code = 1, stderr = "Can not approve your own pull request")],
            steps = [send_event(HumanEvent.APPROVE)],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.posted]),
                failed_with("Can not approve your own pull request"),
            ],
        ),
    ],
)
