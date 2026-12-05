# Offline tests for `web-research-chat.star`.
#   starness test catalog/research/web-research-chat_test.star

load("web-research-chat.star", "ChatEvent", "NextAction", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "decision_answer",
    "scenario",
    "send_event",
    "stub_decision",
    "stub_llm",
    "stub_mcp",
    "stub_sequence",
    "suite",
)

SERP = "1. Max Verstappen wins Abu Dhabi GP - formula1.com"

def ask(text):
    return send_event(ChatEvent.PROMPT, {"text": text})

def search_call(query, id = "call_1"):
    return stub_llm(tool_calls = [{"id": id, "name": "web_search", "args": {"query": query}}])

def verdict(supported, action = NextAction.CLARIFY, target = None):
    return stub_decision(target, answers = {
        "supported": decision_answer("yes" if supported else "no", prob = 0.95),
        "next_action": decision_answer(action, prob = 0.9),
    })

def roles(ctx):
    return [m.role for m in ctx.messages]

tests = suite(
    machine = chart,
    stubs = [
        stub_llm(S.responding, text = "Paris is the capital of France."),
        verdict(True, target = S.verifying),
        stub_mcp("serpapi", tool = "search", result = {"text": SERP}),
        stub_llm(S.clarifying, text = "Which race do you mean?"),
    ],
    scenarios = [
        scenario(
            name = "follow_up_answers_from_conversation_without_searching",
            stubs = [stub_sequence(S.responding, items = [
                stub_llm(text = "Lyon sounds lovely."),
                stub_llm(text = "You mentioned Lyon."),
            ])],
            steps = [ask("I'm visiting Lyon next week."), assert_state(S.idle), ask("What city did I just mention?"), ask("/exit")],
            expect = [
                assert_terminal(S.done),
                assert_invoked("serpapi", tool = "search", times = 0),
                assert_invoked(S.verifying, times = 2, label = "follow-up gate receives earlier conversation",
                               check = lambda call: call.evidence["question"] != "What city did I just mention?" or
                                                    "user: I'm visiting Lyon next week." in call.evidence["earlier_conversation"]),
                assert_context(turn_start = 2, search_attempts = 0),
                assert_context_where(lambda ctx: roles(ctx) == ["user", "assistant", "user", "assistant"] and
                                     ctx.messages[-1].text == "You mentioned Lyon.", label = "both turns retained"),
            ],
        ),
        scenario(
            name = "searches_web_then_resets_budget_next_turn",
            context = {"max_searches": 1},
            stubs = [stub_sequence(S.responding, items = [
                search_call("latest F1 race winner"),
                stub_llm(text = "Max Verstappen won the latest race (formula1.com)."),
                search_call("F1 standings"),
                search_call("F1 constructors", id = "call_2"),
            ])],
            steps = [ask("Who won the most recent F1 race?"), assert_state(S.idle), ask("And the standings?")],
            expect = [
                assert_quiescent(S.idle),
                assert_invoked("serpapi", tool = "search", times = 2, label = "second turn searches again after budget reset",
                               check = lambda call: call.args["params"]["q"] in ["latest F1 race winner", "F1 standings"] and
                                                    call.args["params"]["engine"] == "google" and call.args["mode"] == "compact"),
                assert_invoked(S.clarifying, times = 1, label = "tool request over the per-turn cap clarifies"),
                assert_context(search_attempts = 1, pending_calls = []),
                assert_context_where(lambda ctx: roles(ctx) == ["user", "assistant", "tool", "assistant",
                                                                "user", "assistant", "tool", "assistant"],
                                     label = "every tool call paired with its result"),
            ],
        ),
        scenario(
            name = "weak_answer_searches_more_then_succeeds",
            stubs = [
                stub_sequence(S.responding, items = [
                    stub_llm(text = "I think it was Hamilton."),
                    search_call("F1 race winner this weekend"),
                    stub_llm(text = "Verstappen won (formula1.com)."),
                ]),
                stub_sequence(S.verifying, items = [verdict(False, action = NextAction.SEARCH_MORE), verdict(True)]),
            ],
            steps = [ask("Who won the F1 race this weekend?")],
            expect = [
                assert_quiescent(S.idle),
                assert_invoked(S.verifying, times = 2),
                assert_invoked("serpapi", tool = "search", times = 1),
                assert_invoked(S.responding, times = 3),
                assert_not_visited([S.clarifying]),
                assert_context_where(lambda ctx: ctx.messages[-1].text == "Verstappen won (formula1.com)." and
                                     "I think it was Hamilton." not in [m.text for m in ctx.messages],
                                     label = "unsupported draft discarded"),
            ],
        ),
        scenario(
            name = "weak_answer_after_budget_exhausted_asks_to_clarify",
            context = {"max_searches": 1},
            stubs = [
                stub_sequence(S.responding, items = [search_call("race results"), stub_llm(text = "Several races happened.")]),
                verdict(False, action = NextAction.SEARCH_MORE, target = S.verifying),
            ],
            steps = [ask("Who won the race?")],
            expect = [
                assert_quiescent(S.idle),
                assert_visited([S.responding, S.searching, S.responding, S.verifying, S.clarifying, S.idle], exact = False),
                assert_invoked("serpapi", tool = "search", times = 1),
                assert_invoked(S.clarifying, times = 1, check = lambda call: "clarifying question" in call.system),
                assert_context_where(lambda ctx: roles(ctx) == ["user", "assistant", "tool", "assistant"] and
                                     ctx.messages[-1].text == "Which race do you mean?", label = "clarifying question replaces weak draft"),
            ],
        ),
        scenario(
            name = "history_keeps_whole_recent_turns",
            context = {"history_turns": 1},
            stubs = [stub_sequence(S.responding, items = [
                search_call("F1 winner"),
                stub_llm(text = "Verstappen won."),
                stub_llm(text = "Turn two answer."),
                stub_llm(text = "Turn three answer."),
            ])],
            steps = [ask("Who won F1?"), ask("Turn two"), ask("Turn three")],
            expect = [
                assert_quiescent(S.idle),
                assert_context(turn_start = 2),
                assert_context_where(lambda ctx: roles(ctx) == ["user", "assistant", "user", "assistant"] and
                                     ctx.messages[0].text == "Turn two", label = "oldest turn (with its tool pair) dropped whole"),
            ],
        ),
        scenario(
            name = "serpapi_error_routes_to_failed",
            stubs = [
                stub_llm(S.responding, tool_calls = [{"id": "call_1", "name": "web_search", "args": {"query": "news"}}]),
                stub_mcp("serpapi", tool = "search", error = "401 Unauthorized: invalid API key"),
            ],
            steps = [ask("Latest news?")],
            expect = [
                assert_terminal(S.failed),
                assert_context_where(lambda ctx: "401 Unauthorized" in ctx.error, label = "MCP error captured"),
            ],
        ),
    ],
)
