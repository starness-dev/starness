# Offline tests for `deep-research-agent.star`. Tavily responses are trimmed to the fields the workflow reads; the
# planner, sufficiency gate, and report writer are stubbed.
#   starness test catalog/research/deep-research-agent_test.star

load("deep-research-agent.star", "S", "chart")
load(
    "@starness/test",
    "advance_time",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "decision_answer",
    "scenario",
    "send_event",
    "stub_decision",
    "stub_http",
    "stub_llm",
    "stub_sequence",
    "suite",
)

QUESTION = "How are EU AI Act obligations phased in between 2025 and 2027?"
EUR_LEX = "https://eur-lex.europa.eu/eli/reg/2024/1689/oj"
COMMISSION = "https://digital-strategy.ec.europa.eu/en/policies/regulatory-framework-ai"
AI_OFFICE = "https://digital-strategy.ec.europa.eu/en/policies/ai-office"
GPAI = "https://digital-strategy.ec.europa.eu/en/policies/guidelines-gpai-providers"
QUERIES = ["q-0", "q-1", "q-2"]

def tavily(results, target = None):
    return stub_http(target, status = 200, json = {"query": "q", "results": [
        {"title": t, "url": u, "content": c, "score": 0.9, "raw_content": c + " Full page text."} for t, u, c in results]})

def sufficient(answer, target = S.assessing, refused = False):
    return stub_decision(target, answers = {"sufficient": decision_answer(answer, prob = 0.9, refused = refused)})

def research(breadth = "3"):
    return send_event("RESEARCH", {"question": QUESTION, "breadth": breadth})

def each_query(*items):
    return [stub_sequence(q, items = list(items)) for q in QUERIES]

def error_has(text):
    return assert_context_where(lambda ctx: text in ctx.error, label = "error captured: " + text)

DOWN = stub_http(error = "connection reset by peer")
EMPTY = tavily([])
FOLLOWUP = stub_llm(S.planning_followup, output = {"queries": ["AI Act general-purpose AI code of practice"]})

tests = suite(
    machine = chart,
    stubs = [
        stub_llm(S.decomposing, output = {"queries": ["AI Act application timeline", "AI Act prohibited practices date",
                                                      "AI Act general-purpose AI obligations 2025"]}),
        tavily([("Regulation (EU) 2024/1689", EUR_LEX, "Entered into force 1 August 2024.")], "q-0"),
        tavily([("AI Act | Shaping Europe's digital future", COMMISSION, "Prohibitions apply from 2 February 2025."),
                ("Regulation (EU) 2024/1689", EUR_LEX, "Duplicate of the official text.")], "q-1"),
        tavily([("European AI Office", AI_OFFICE, "GPAI obligations apply from 2 August 2025.")], "q-2"),
        sufficient("yes"),
        stub_llm(S.synthesizing, text = "## Timeline\nProhibitions apply from February 2025 [2].\n\n## Sources\n[1] ..."),
    ],
    scenarios = [
        scenario(
            name = "sufficient_first_round_produces_cited_report",
            steps = [assert_state(S.awaiting_question), research()],
            expect = [
                assert_terminal(S.reported),
                assert_not_visited([S.planning_followup, S.retry_wait]),
                assert_invoked(S.searching, times = 3, label = "Tavily request shape", check = lambda call:
                    call.url == "https://api.tavily.com/search" and call.json["include_raw_content"] and
                    call.json["search_depth"] == "advanced" and call.json["max_results"] == 5),
                assert_invoked(S.synthesizing, check = lambda call: "[3] European AI Office" in call.prompt and
                                                                     "Failed queries:\n(none)" in call.prompt),
                assert_context(round = 0, gaps = [], breadth = 3),
                assert_context_where(lambda ctx: [s.url for s in ctx.sources] == [EUR_LEX, COMMISSION, AI_OFFICE] and
                                     [s.id for s in ctx.sources] == [1, 2, 3], label = "deduped by url with stable [n] ids"),
                assert_context_where(lambda ctx: ctx.report.startswith("## Timeline"), label = "report stored"),
            ],
        ),
        scenario(
            name = "empty_first_round_triggers_targeted_followup",
            stubs = [FOLLOWUP, stub_sequence("q-0", items = [EMPTY, tavily([("GPAI guidelines", GPAI, "Code of practice.")])]),
                     tavily([], "q-1"), tavily([], "q-2")],
            steps = [research()],
            expect = [
                assert_terminal(S.reported),
                assert_visited([S.searching, S.planning_followup, S.searching, S.assessing, S.synthesizing], exact = False),
                assert_invoked(S.assessing, times = 1),
                assert_invoked(S.planning_followup, check = lambda call: "Sources so far:\n(none)" in call.prompt),
                assert_context(round = 1),
                assert_context_where(lambda ctx: [s.url for s in ctx.sources] == [GPAI], label = "follow-up sources kept"),
            ],
        ),
        scenario(
            name = "insufficient_gate_allows_only_one_followup_round",
            stubs = [
                sufficient("no"),
                FOLLOWUP,
                stub_sequence("q-0", items = [
                    tavily([("Regulation (EU) 2024/1689", EUR_LEX, "Official text.")]),
                    tavily([("GPAI guidelines", GPAI, "Code of practice."), ("European AI Office", AI_OFFICE, "Cited.")]),
                ]),
            ],
            steps = [research()],
            expect = [
                assert_terminal(S.reported),
                assert_invoked(S.planning_followup, times = 1, check = lambda call: "[2] AI Act" in call.prompt),
                assert_invoked(S.assessing, times = 2, label = "max_rounds caps the loop even when still insufficient"),
                assert_context(round = 1),
                assert_context_where(lambda ctx: [s.url for s in ctx.sources] == [EUR_LEX, COMMISSION, AI_OFFICE, GPAI] and
                                     ctx.sources[-1].id == 4, label = "follow-up sources take the next citation id"),
            ],
        ),
        scenario(
            name = "partial_search_errors_are_recorded_as_gaps",
            stubs = [stub_http("q-2", status = 432, json = {"detail": {"error": "Usage limit exceeded"}})],
            steps = [research()],
            expect = [
                assert_terminal(S.reported),
                assert_not_visited([S.retry_wait]),
                assert_context_where(lambda ctx: len(ctx.gaps) == 1 and ctx.gaps[0].query.startswith("AI Act general") and
                                     "HTTP 432" in ctx.gaps[0].error and "Usage limit" in ctx.gaps[0].error,
                                     label = "failed query recorded with error"),
                assert_invoked(S.synthesizing, check = lambda call: "HTTP 432" in call.prompt),
            ],
        ),
        scenario(
            name = "total_search_failure_retries_after_delay_then_succeeds",
            stubs = each_query(DOWN, tavily([("Regulation (EU) 2024/1689", EUR_LEX, "Official text.")])),
            steps = [research(), assert_state(S.retry_wait), advance_time("1999ms"), assert_state(S.retry_wait),
                     advance_time("1ms")],
            expect = [
                assert_terminal(S.reported),
                assert_invoked(S.searching, times = 6),
                assert_context(gaps = [], search_retries = 1),
                assert_context_where(lambda ctx: len(ctx.sources) == 1, label = "retry results merged"),
            ],
        ),
        scenario(
            name = "total_search_failure_after_retry_fails_run",
            stubs = [stub_http(q, error = "connection reset by peer") for q in QUERIES],
            steps = [research(), advance_time("2s")],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.searching, times = 6),
                assert_not_visited([S.assessing, S.planning_followup, S.synthesizing]),
                error_has("No usable sources found after 1 round(s)"), error_has("connection reset"),
            ],
        ),
        scenario(
            name = "failed_followup_round_still_reports_prior_sources_with_gaps",
            stubs = [sufficient("no"), FOLLOWUP, stub_sequence("q-0", items = [
                tavily([("Regulation (EU) 2024/1689", EUR_LEX, "Official text.")]), DOWN], repeat_last = True)],
            steps = [research(), assert_state(S.retry_wait), advance_time("2s")],
            expect = [
                assert_terminal(S.reported),
                assert_invoked(S.searching, times = 5),
                assert_context_where(lambda ctx: len(ctx.sources) == 3 and len(ctx.gaps) == 1 and
                                     ctx.gaps[0].query.endswith("code of practice"), label = "gap noted, sources kept"),
                assert_invoked(S.synthesizing, check = lambda call: "Failed queries:\n- AI Act general-purpose AI code of practice: " in call.prompt),
            ],
        ),
        scenario(
            name = "no_usable_sources_in_any_round_fails_instead_of_reporting",
            stubs = [FOLLOWUP] + [tavily([], q) for q in QUERIES],
            steps = [research()],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.planning_followup, times = 1),
                assert_not_visited([S.assessing, S.synthesizing]),
                assert_context(gaps = [], round = 1),
                error_has("No usable sources found after 2 round(s)"),
            ],
        ),
    ] + [
        scenario(
            name = "gate_" + name + "_proceeds_to_report",
            stubs = [gate],
            steps = [research()],
            expect = [assert_terminal(S.reported), assert_not_visited([S.planning_followup])] + check,
        )
        for name, gate, check in [
            ("refusal", sufficient("no", refused = True), []),
            ("error", stub_decision(S.assessing, error = "decision provider unavailable"), [error_has("provider unavailable")]),
        ]
    ] + [
        scenario(
            name = "followup_planner_error_reports_with_existing_sources",
            stubs = [sufficient("no"), stub_llm(S.planning_followup, error = "503 overloaded")],
            steps = [research()],
            expect = [assert_terminal(S.reported), assert_invoked(S.searching, times = 3), error_has("503 overloaded")],
        ),
        scenario(
            name = "synthesis_error_fails_with_captured_error",
            stubs = [stub_llm(S.synthesizing, error = "context length exceeded")],
            steps = [research()],
            expect = [assert_terminal(S.failed), error_has("context length exceeded")],
        ),
        scenario(
            name = "planner_error_fails_with_captured_error",
            stubs = [stub_llm(S.decomposing, error = "429 rate limit exceeded")],
            steps = [research(breadth = "9")],
            expect = [
                assert_terminal(S.failed),
                assert_context(breadth = 5),
                error_has("429 rate limit exceeded"),
                assert_invoked(S.searching, times = 0),
            ],
        ),
    ],
)
