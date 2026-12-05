# Offline tests for `best-of-n-eval.star`. Harnesses, git, evals, and the judge are stubbed: these scenarios verify
# routing, per-candidate error capture, eval-gated selection, judge validation, the human gate, and cleanup ownership.
# The Git shell helpers themselves (setup rollback, patch capture, apply refusals) need a real disposable repo.
#   starness test catalog/acp/best-of-n-eval_test.star

load("best-of-n-eval.star", "ReviewEvent", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_output",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "scenario",
    "send_event",
    "stub_agent",
    "stub_cmd",
    "stub_llm",
    "suite",
)

BASE = "61ad68fc31f45c670b287d4860725630892491cc"
TASK = {"task": "Make parse_duration accept 1h30m", "eval_cmd": "cargo test"}

def patch(name):
    return "diff --git a/src/duration.rs b/src/duration.rs\n--- a/src/duration.rs\n+++ b/src/duration.rs\n@@ -1 +1 @@\n-old\n+%s\n" % name

def failing_eval(name):
    return stub_cmd("eval_" + name, exit_code = 101, stdout = "test duration::parses_compound ... FAILED\n", stderr = "error: test failed, to rerun pass `--lib`")

def judge(winner):
    return stub_llm(S.ranking, output = {"winner_id": winner, "rationale": "Smallest diff with a regression test."})

def cleaned_up():
    # One removal per run-owned worktree, then `rmdir .best-of-n`; never a repo-wide prune.
    return assert_invoked(S.cleaning_up, times = 4, check = lambda call: call.cmd[:3] == ["git", "worktree", "remove"] or call.cmd == ["rmdir", ".best-of-n/"])

tests = suite(
    machine = chart,
    stubs = [
        stub_cmd(S.creating_worktrees, stdout = BASE + "\n"),
        stub_agent("claude", text = "Done."), stub_agent("codex", text = "Done."), stub_agent("agy", text = "Done."),
        stub_cmd("patch_claude", stdout = patch("claude")), stub_cmd("patch_codex", stdout = patch("codex")), stub_cmd("patch_agy", stdout = patch("agy")),
        stub_cmd("eval_claude", stdout = "test result: ok. 12 passed"), stub_cmd("eval_codex", stdout = "test result: ok. 12 passed"),
        stub_cmd("eval_agy", stdout = "test result: ok. 12 passed"),
        judge("codex"),
        stub_cmd(S.applying_patch),
        stub_cmd("rm_claude"), stub_cmd("rm_codex"), stub_cmd("rm_agy"), stub_cmd("rmdir"),
    ],
    scenarios = [
        scenario(
            name = "multiple_pass_judge_winner_applied_after_approval",
            context = TASK,
            steps = [assert_state(S.awaiting_human), send_event(ReviewEvent.APPROVE)],
            expect = [
                assert_terminal(S.done),
                assert_output({"status": "done"}),
                assert_context(outcome = "applied", selected_id = "codex", selected_patch = patch("codex"),
                               passing_ids = ["claude", "codex", "agy"], base_commit = BASE, cleanup_errors = []),
                assert_invoked("claude", check = lambda call: call.protocol == "CLAUDE_CLI" and "1h30m" in call.prompt),
                assert_invoked(S.evaluating, times = 3, check = lambda call: call.cwd.startswith(".best-of-n/") and call.cmd == ["sh", "-c", "cargo test"]),
                assert_invoked(S.applying_patch, times = 1, check = lambda call: call.cmd[-1] == BASE and call.cwd == None),
                cleaned_up(),
            ],
        ),
        scenario(
            name = "sole_passer_selected_without_judge_invalid_pick_ignored",
            context = TASK,
            stubs = [stub_agent("agy", error = "Antigravity CLI exited with exit status: 1: not signed in"), failing_eval("claude")],
            steps = [
                assert_state(S.awaiting_human),
                send_event(ReviewEvent.SELECT_CANDIDATE, {"candidate_id": "claude"}),
                assert_state(S.awaiting_human),
                send_event(ReviewEvent.APPROVE),
            ],
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.ranking]),
                assert_invoked(S.collecting_patches, times = 2, check = lambda call: call.cwd != ".best-of-n/agy"),
                assert_context(selected_id = "codex", selected_patch = patch("codex"), passing_ids = ["codex"],
                               selection_error = "`claude` is not a passing candidate"),
                assert_context_where(lambda ctx: "not signed in" in ctx.status["agy"] and ctx.status["claude"].startswith("FAIL (exit 101)"),
                                     label = "per-candidate errors recorded"),
            ],
        ),
        scenario(
            name = "all_candidates_fail_evals_cleans_up_and_fails",
            context = TASK,
            stubs = [stub_cmd("patch_agy", stdout = ""), failing_eval("claude"), stub_cmd("eval_codex", error = "timed out after 3600000ms")],
            expect = [
                assert_terminal(S.failed),
                assert_output({"status": "failed"}),
                assert_not_visited([S.ranking, S.awaiting_human, S.applying_patch]),
                assert_invoked(S.evaluating, times = 2),
                cleaned_up(),
                assert_context(outcome = "failed", passing_ids = [], error = "All candidates failed evals"),
                assert_context_where(lambda ctx: ctx.status["agy"] == "no patch: no changes" and "timed out" in ctx.status["codex"] and
                                                 "FAILED" in ctx.logs["claude"], label = "per-candidate logs preserved"),
            ],
        ),
        scenario(
            name = "judge_error_falls_back_and_waits_for_human",
            context = TASK,
            stubs = [stub_llm(S.ranking, error = "503 Service Unavailable")],
            expect = [
                assert_quiescent(S.awaiting_human),
                assert_context(selected_id = "claude", selected_patch = patch("claude")),
                assert_context_where(lambda ctx: ctx.judge_rationale.startswith("WARNING: judge failed:") and "503" in ctx.judge_rationale, label = "judge failure warned"),
                assert_invoked(S.applying_patch, times = 0),
                assert_invoked(S.cleaning_up, times = 0),
            ],
        ),
        scenario(
            name = "invalid_judge_pick_falls_back_then_apply_refused_on_moved_head",
            context = TASK,
            stubs = [judge("gpt"), failing_eval("agy"), stub_cmd(S.applying_patch, exit_code = 3, stderr = "HEAD moved away from base commit"),
                     stub_cmd("rm_agy", error = "fatal: '.best-of-n/agy' is locked")],
            steps = [send_event(ReviewEvent.APPROVE)],
            expect = [
                assert_terminal(S.failed),
                assert_context(outcome = "failed", selected_id = "claude", selected_patch = patch("claude"), passing_ids = ["claude", "codex"]),
                assert_context_where(lambda ctx: ctx.judge_rationale.startswith("WARNING: judge picked non-passing id `gpt`"), label = "judge fallback warned"),
                assert_context_where(lambda ctx: "HEAD moved since base commit (untouched) [exit 3" in ctx.error, label = "apply refusal reported"),
                assert_context_where(lambda ctx: len(ctx.cleanup_errors) == 1 and ctx.cleanup_errors[0].startswith("rm_agy:"),
                                     label = "cleanup error surfaced, other items ran"),
                cleaned_up(),
            ],
        ),
        scenario(
            name = "setup_refused_owns_nothing_so_nothing_is_removed",
            context = TASK,
            stubs = [stub_cmd(S.creating_worktrees, exit_code = 3, stderr = ".best-of-n already exists (another run or leftovers); refusing to touch it")],
            expect = [
                assert_terminal(S.failed),
                assert_invoked("claude", times = 0),
                assert_invoked(S.cleaning_up, times = 0),
                assert_context_where(lambda ctx: ctx.outcome == "failed" and "refusing to touch it" in ctx.error, label = "setup error captured"),
            ],
        ),
    ],
)
