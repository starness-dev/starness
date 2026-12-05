# Conversational Web Research Assistant (n8n #1954 "AI agent chat").
#
# Multi-turn chat that answers from conversation context when it can, calls a native `web_search`
# tool backed by the official SerpApi MCP server when it needs current facts, and gates every draft
# through `@starness/decide`: weakly supported answers loop back for another search (bounded by
# `max_searches`) or turn into a single clarifying question. `INTERRUPT` cancels any in-flight turn
# and rolls history back to the previous turn boundary.
#
# Run (needs OPENAI_API_KEY and SERPAPI_API_KEY):
#   starness run -i catalog/research/web-research-chat.star --ui catalog/research/web-research-chat.ui.json
#   starness run catalog/research/web-research-chat.star --events-stdin   # {"type":"PROMPT","text":"..."}

load("@starness/decide", "choice", "invoke_decision", "is_yes", "noul", "refused", "selected")
load("@starness/llm", "LlmMessage", "ToolCall", "ToolChoice", "assistant_msg", "has_tool_calls",
     "invoke_llm", "llm_tool_calls", "tool_def", "tool_result", "tool_results_msg", "user_msg")
load("@starness/mcp", "invoke_mcp", "mcp_http_server", "mcp_result")
load("@starness/secrets", "secret")

ChatEvent = enum("PROMPT", "INTERRUPT")
NextAction = enum("SEARCH_MORE", "CLARIFY")

SearchArgs = record(query = str)

Ctx = record(
    model = field(str, "gpt-6-luna"),
    max_searches = field(int, 2),
    history_turns = field(int, 10),  # prior turns kept in `messages`
    messages = field(list[LlmMessage], []),
    turn_start = field(int, 0),  # len(messages) before this turn's user message (INTERRUPT rollback point)
    question = field(str, ""),
    pending_calls = field(list[ToolCall], []),
    pending_reply = field(list[LlmMessage], []),
    search_attempts = field(int, 0),
    snippets = field(str, ""),
    retry_note = field(str, ""),
    error = field(str, ""),
)

S = state_space("idle", "turn", "responding", "searching", "verifying", "clarifying", "done", "failed")

SERPAPI = mcp_http_server(id = "serpapi", url = "https://mcp.serpapi.com/mcp",
                          headers = {"Authorization": secret("SERPAPI_API_KEY", prefix = "Bearer ")})

TOOLS = [tool_def("web_search", description = "Search the live web (Google via SerpApi) for current facts.", schema = SearchArgs)]

SYSTEM = ("You are a concise research assistant. Answer from the conversation when it already contains the facts. " +
          "Call web_search for current events, prices, or anything you are unsure of, then cite source titles/URLs from the results.")

def build_chart() -> StateChart:
    return statechart(
        id = "web_research_chat",
        description = "Conversational web research assistant with SerpApi MCP search and a decide-based confidence gate",
        initial = S.idle,
        context = Ctx(),
        states = {
            S.idle: state(on = [
                transition(event = ChatEvent.PROMPT, guard = is_exit, target = S.done),
                transition(event = ChatEvent.PROMPT, guard = has_text, target = S.turn, assign = begin_turn),
            ]),
            S.turn: compound_state(
                initial = S.responding,
                on = [transition(event = ChatEvent.INTERRUPT, target = S.idle, assign = cancel_turn)],
                states = {
                    S.responding: state(invoke = invoke_llm(
                        model = lambda ctx: ctx.model,
                        system = lambda ctx: SYSTEM + ("\nReviewer feedback: " + ctx.retry_note if ctx.retry_note else ""),
                        messages = lambda ctx: ctx.messages,
                        tools = TOOLS,
                        on_done = [
                            outcome(target = S.searching, guard = can_search, assign = request_search),
                            outcome(target = S.clarifying, guard = lambda _c, ev: has_tool_calls(ev)),
                            outcome(target = S.verifying, assign = lambda ctx, ev: update(ctx, pending_reply = [assistant_msg(ev)])),
                        ],
                        on_error = outcome(target = S.failed, assign = record_error),
                    )),
                    S.searching: state(invoke = invoke_mcp(
                        server = SERPAPI,
                        tool = "search",
                        arguments = lambda ctx: {"params": {"engine": "google", "q": search_query(ctx)}, "mode": "compact"},
                        on_done = outcome(target = S.responding, assign = save_results),
                        on_error = outcome(target = S.failed, assign = record_error),
                    )),
                    S.verifying: state(invoke = invoke_decision(
                        provider = lambda ctx: ctx.model,
                        evidence = lambda ctx: {
                            "earlier_conversation": transcript(ctx.messages[:ctx.turn_start]) or "(first turn)",
                            "question": ctx.question,
                            "draft_answer": ctx.pending_reply[0].text,
                            "search_results": ctx.snippets or "(no web search this turn)",
                        },
                        questions = {
                            "supported": noul(
                                "Is the draft a direct, well-supported answer to an unambiguous question?",
                                yes = "Grounded in the earlier conversation or the search results and fully answers the question.",
                                no = "Speculative, outdated, contradicted by the evidence, or the question is ambiguous.",
                                threshold = 0.8,
                            ),
                            "next_action": choice("If the draft is weak, what should happen next?", options = {
                                NextAction.SEARCH_MORE: "The question is clear; a more targeted web search would likely fix the gap.",
                                NextAction.CLARIFY: "The request or evidence is ambiguous; ask the user to clarify.",
                            }),
                        },
                        on_done = [
                            outcome(target = S.idle, guard = lambda _c, ev: is_yes(ev, "supported"), assign = commit_reply),
                            outcome(target = S.responding, guard = should_search_more, assign = set_retry_note),
                            outcome(target = S.clarifying),
                        ],
                        on_error = outcome(target = S.failed, assign = record_error),
                    )),
                    S.clarifying: state(invoke = invoke_llm(
                        model = lambda ctx: ctx.model,
                        system = "The request or available evidence is ambiguous. Ask the user ONE concise clarifying question; do not answer yet.",
                        messages = lambda ctx: ctx.messages,
                        tools = TOOLS,
                        tool_choice = ToolChoice.none,
                        on_done = outcome(target = S.idle, assign = lambda ctx, ev: finish_turn(ctx, assistant_msg(ev))),
                        on_error = outcome(target = S.failed, assign = record_error),
                    )),
                },
            ),
            S.done: final_state(output = {"status": "done"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

def prompt_text(ev: dict) -> str:
    return str(ev.get("text", "")).strip()

def is_exit(_ctx: Ctx, ev: dict) -> bool:
    return prompt_text(ev).lower() == "/exit"

def has_text(_ctx: Ctx, ev: dict) -> bool:
    return prompt_text(ev) != ""

def begin_turn(ctx: Ctx, ev: dict) -> Ctx:
    # Keep whole prior turns (each starts at a user message), so assistant tool calls keep their results.
    starts = [i for i in range(len(ctx.messages)) if ctx.messages[i].role == "user"][-ctx.history_turns:]
    history = ctx.messages[starts[0]:] if starts else []
    q = prompt_text(ev)
    return update(ctx, messages = history + [user_msg(q)], turn_start = len(history), question = q, pending_calls = [],
                  pending_reply = [], search_attempts = 0, snippets = "", retry_note = "", error = "")

def transcript(msgs: list[LlmMessage]) -> str:
    return "\n".join([m.role + ": " + m.text for m in msgs if m.role in ["user", "assistant"] and m.text])

def can_search(ctx: Ctx, ev: dict) -> bool:
    return has_tool_calls(ev) and ctx.search_attempts < ctx.max_searches

def request_search(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, messages = ctx.messages + [assistant_msg(ev)], pending_calls = llm_tool_calls(ev))

def search_query(ctx: Ctx) -> str:
    return str(ctx.pending_calls[0].args.get("query", "")) or ctx.question

def save_results(ctx: Ctx, ev: dict) -> Ctx:
    # One SerpApi search per round; every requested call gets the labelled result so tool pairing stays valid.
    text = "Results for \"" + search_query(ctx) + "\":\n" + mcp_result(ev).text[:6000]
    return update(ctx, messages = ctx.messages + [tool_results_msg([tool_result(c, text) for c in ctx.pending_calls])],
                  pending_calls = [], snippets = ctx.snippets + "\n---\n" + text,
                  search_attempts = ctx.search_attempts + 1, retry_note = "")

def should_search_more(ctx: Ctx, ev: dict) -> bool:
    return (not refused(ev, "next_action") and selected(ev, "next_action") == NextAction.SEARCH_MORE.value and
            ctx.search_attempts < ctx.max_searches and ctx.retry_note == "")

def set_retry_note(ctx: Ctx, _ev: dict) -> Ctx:
    return update(ctx, pending_reply = [], retry_note = "Your draft was not well supported; run a more specific web_search before answering.")

def commit_reply(ctx: Ctx, _ev: dict) -> Ctx:
    return finish_turn(ctx, ctx.pending_reply[0])

def finish_turn(ctx: Ctx, reply: LlmMessage) -> Ctx:
    return update(ctx, messages = ctx.messages + [reply], pending_reply = [], retry_note = "")

def cancel_turn(ctx: Ctx, _ev: dict) -> Ctx:
    return update(ctx, messages = ctx.messages[:ctx.turn_start], pending_calls = [], pending_reply = [], retry_note = "")

def record_error(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, error = str(ev.get("error", "unknown error")))

chart: StateChart = build_chart()
