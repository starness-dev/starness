# Offline tests for `council-of-models.star`. Harness outputs are stubs: these scenarios verify routing, quorum,
# read-only harness configuration, per-member error isolation, and the human tie-break — not the quality of the
# advice. Real `agy` output decoding is covered by the runtime's `agy_read_only_cli_driver_*` test.
#   starness test catalog/acp/council-of-models_test.star

load("council-of-models.star", "ChairSynthesis", "CouncilEvent", "CouncilOpinion", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "scenario",
    "send_event",
    "stub_agent",
    "suite",
)

PROBLEM = {"problem": "Should our job queue move from Redis lists to Postgres SKIP LOCKED?"}
PG = "Move the queue to Postgres SKIP LOCKED."
HYBRID = "Keep Redis for hot jobs; move durable jobs to Postgres."

def opinion(position = PG, confidence = 0.85):
    return CouncilOpinion(position = position, confidence = confidence, rationale = "Transactional enqueue.", risks = ["Vacuum load"])

def member(name, **kw):
    return stub_agent(name, artifacts = {"submit_opinion": opinion(**kw)})

def chair(consensus, recommended = PG):
    return stub_agent(S.synthesizing, artifacts = {"submit_synthesis": ChairSynthesis(
        consensus = consensus, recommended_position = recommended, decision_brief = "## Decision\n" + recommended, dissent = "")})

def read_only(protocol, key, value):
    return lambda call: call.protocol == protocol and call.config.get(key) == value and PROBLEM["problem"] in call.prompt

def kept_siblings_and_failed(name, needle):
    return assert_context_where(lambda ctx: sorted(ctx.opinions.keys()) == ["claude", "codex"] and needle in ctx.member_errors.get(name, ""),
                                label = "%s failure isolated, sibling opinions kept" % name)

tests = suite(
    machine = chart,
    stubs = [member("claude"), member("codex"), member("agy", confidence = 0.8), chair(True)],
    scenarios = [
        scenario(
            name = "unanimous_council_chair_decides",
            context = PROBLEM,
            expect = [
                assert_terminal(S.decided),
                assert_not_visited([S.awaiting_human]),
                assert_invoked("claude", times = 1, check = read_only("CLAUDE_CLI", "permission_mode", "plan")),
                assert_invoked("codex", times = 1, check = read_only("CODEX_CLI", "sandbox", "read-only")),
                assert_invoked("agy", times = 1, check = read_only("AGY_CLI", "sandbox", "read-only")),
                assert_invoked(S.synthesizing, check = lambda call: call.protocol == "CODEX_CLI" and call.config.get("sandbox") == "read-only"),
                assert_context(consensus = True, chosen_by = "chair", chosen_position = PG, member_errors = {}),
            ],
        ),
        scenario(
            name = "problem_submitted_from_ui_then_split_council_user_picks_codex",
            stubs = [member("codex", position = "Keep Redis; add a dead-letter stream.", confidence = 0.7), chair(False)],
            steps = [
                assert_state(S.gather_problem),
                send_event(CouncilEvent.SUBMIT_PROBLEM, {"text": "  Queue: Redis or Postgres?  "}),
                assert_state(S.awaiting_human),
                send_event(CouncilEvent.SELECT_OPTION, {"member": "codex"}),
            ],
            expect = [
                assert_terminal(S.decided),
                assert_context(problem = "Queue: Redis or Postgres?", consensus = False, chosen_by = "codex",
                               chosen_position = "Keep Redis; add a dead-letter stream."),
            ],
        ),
        scenario(
            name = "low_confidence_member_blocks_auto_decision_user_adopts_chair",
            context = PROBLEM,
            stubs = [member("claude", position = HYBRID, confidence = 0.4), chair(True, recommended = HYBRID)],
            steps = [assert_state(S.awaiting_human), send_event(CouncilEvent.SELECT_OPTION, {"member": "chair"})],
            expect = [assert_terminal(S.decided), assert_context(consensus = False, chosen_by = "chair", chosen_position = HYBRID)],
        ),
        scenario(
            # Quorum (2 of 3) is enough for the Chair to synthesize, but never for an automatic decision.
            name = "agy_errors_two_member_consensus_still_needs_human",
            context = PROBLEM,
            stubs = [stub_agent("agy", error = "Antigravity CLI exited with exit status: 1: authentication required")],
            steps = [
                assert_state(S.awaiting_human),
                send_event(CouncilEvent.SELECT_OPTION, {"member": "agy"}),  # a failed member cannot be picked
                assert_state(S.awaiting_human),
                send_event(CouncilEvent.ABORT),
            ],
            expect = [
                assert_terminal(S.aborted),
                kept_siblings_and_failed("agy", "authentication required"),
                assert_invoked(S.synthesizing, times = 1),
                assert_context(chosen_position = ""),
            ],
        ),
        scenario(
            name = "agy_exit_zero_without_structured_output_is_a_member_failure",
            context = PROBLEM,
            stubs = [stub_agent("agy", artifacts = {}), chair(False)],
            expect = [assert_quiescent(S.awaiting_human), kept_siblings_and_failed("agy", "submit_opinion")],
        ),
        scenario(
            name = "agy_incomplete_opinion_fails_schema_validation",
            context = PROBLEM,
            # The runtime's AGY_CLI driver validates `structured_output` against CouncilOpinion and fails the invoke.
            stubs = [stub_agent("agy", error = "Validation failed for `submit_opinion`: missing required field `confidence`"), chair(False)],
            expect = [assert_quiescent(S.awaiting_human), kept_siblings_and_failed("agy", "missing required field")],
        ),
        scenario(
            name = "two_members_fail_no_quorum",
            context = PROBLEM,
            stubs = [stub_agent("claude", error = "claude crashed"), stub_agent("codex", artifacts = {})],  # codex never submits
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.synthesizing, times = 0),
                assert_context_where(lambda ctx: ctx.error.startswith("No quorum: only 1 of 3") and "claude crashed" in ctx.error, label = "no quorum"),
            ],
        ),
        scenario(
            name = "chair_failure_ends_in_failed",
            context = PROBLEM,
            stubs = [stub_agent(S.synthesizing, error = "codex rate limited")],
            expect = [assert_terminal(S.failed), assert_context_where(lambda ctx: "codex rate limited" in ctx.error, label = "chair error captured")],
        ),
    ],
)
