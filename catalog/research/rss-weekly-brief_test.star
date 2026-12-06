# Offline tests for `rss-weekly-brief.star`. Feed stubs are hand-written rss2json-shaped responses (trimmed to the
# fields the workflow reads); they exercise merge, dedupe, retry, and gating logic, not live feed parsing. Decisions,
# the LLM, and workspace-mcp Gmail are stubbed.
#   starness test catalog/research/rss-weekly-brief_test.star

load("rss-weekly-brief.star", "S", "chart")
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
    "stub_decision",
    "stub_http",
    "stub_llm",
    "stub_mcp",
    "stub_sequence",
    "suite",
)

HN = "https://hnrss.org/frontpage"
VERGE = "https://www.theverge.com/rss/ai-artificial-intelligence/index.xml"
AGENTS = "https://simonwillison.net/2026/Nov/30/agent-sandboxes/"
GPU_1 = "https://blog.vllm.ai/?p=101"
GPU_2 = "https://blog.vllm.ai/?p=102"

def feed(items, target = None):
    return stub_http(target, status = 200, json = {"status": "ok", "items": [
        {"title": t, "link": l, "description": d, "pubDate": "2026-12-01 09:00:00"} for t, l, d in items]})

HN_FEED = [
    ("Sandboxing coding agents in practice", AGENTS, "<p>Article URL: " + AGENTS + "</p>"),
    ("Show HN: A sourdough timer app", "https://github.com/bakes/sourdough-timer", "Comments"),
]
VERGE_FEED = [
    ("vLLM speeds up open-weights serving", GPU_1, "Paged attention gains."),
    ("vLLM adds multi-GPU prefix caching", GPU_2, "A different post on the same blog."),
    ("Sandboxing coding agents in practice", AGENTS, "Duplicate of the HN story."),
]
def down(target = None):
    return stub_http(target, status = 422, json = {"status": "error", "message": "Cannot download this RSS feed, make sure the Rss URL is correct."})
BASE = {"feeds": [HN, VERGE], "interests": "AI agents, open models, GPU infrastructure",
        "recipient_email": "reader@gmail.com", "user_google_email": "me@gmail.com"}
DIGEST = {"subject": "AI weekly: agent sandboxes and vLLM", "body": "1. Sandboxing coding agents " + AGENTS}

def by_title(call):
    keep = "sourdough" not in call.evidence["title"]
    return {"relevant": decision_answer("yes" if keep else "no", prob = 0.92)}

def nothing_passes(call):
    t = call.evidence["title"]
    if "Sandboxing" in t:
        return {"relevant": decision_answer("yes", prob = 0.55)}  # below threshold
    if "prefix caching" in t:
        return {"relevant": decision_answer("yes", prob = 0.95, refused = True)}
    return {"relevant": decision_answer("no", prob = 0.97)}

NO_EMAIL = [assert_not_visited([S.send_digest]), assert_invoked("gmail", tool = "send_gmail_message", times = 0)]

tests = suite(
    machine = chart,
    stubs = [
        feed(HN_FEED, "feed_0"),
        feed(VERGE_FEED, "feed_1"),
        stub_decision(S.screen_item, respond = by_title),
        stub_llm(S.compose_digest, output = DIGEST),
        stub_mcp("gmail", tool = "send_gmail_message", result = "Email sent! Message ID: 18c9f0e2"),
    ],
    scenarios = [
        scenario(
            name = "relevant_deduped_items_are_emailed",
            context = BASE,
            expect = [
                assert_terminal(S.sent),
                assert_not_visited([S.retry_wait]),
                assert_invoked(S.screen_item, times = 4),
                assert_invoked(S.fetch_feeds, times = 2, check = lambda call: call.url.startswith(
                               "https://api.rss2json.com/v1/api.json?rss_url=https%3A%2F%2F")),
                assert_context_where(lambda ctx: [a.link for a in ctx.kept] == [AGENTS, GPU_1, GPU_2],
                                     label = "sourdough dropped, shared story once, distinct ?p= posts both kept"),
                assert_invoked(S.compose_digest, times = 1, check = lambda call: call.prompt.count("title: Sandboxing") == 1 and
                               "sourdough" not in call.prompt and GPU_2 in call.prompt),
                assert_invoked("gmail", tool = "send_gmail_message", times = 1, check = lambda call: call.args == {
                    "user_google_email": "me@gmail.com", "to": "reader@gmail.com", "subject": DIGEST["subject"], "body": DIGEST["body"]}),
                assert_context(send_receipt = "Email sent! Message ID: 18c9f0e2", error = ""),
            ],
        ),
        scenario(
            name = "unavailable_feed_retries_without_blocking_others",
            context = BASE,
            stubs = [stub_sequence("feed_1", items = [down(), feed(VERGE_FEED)])],
            steps = [assert_state(S.retry_wait), advance_time("1999ms"), assert_state(S.retry_wait), advance_time("1ms")],
            expect = [
                assert_terminal(S.sent),
                assert_visited([S.fetch_feeds, S.retry_wait, S.fetch_feeds, S.screen_item, S.send_digest]),
                assert_invoked(S.fetch_feeds, times = 3, label = "both feeds, then only the failed one"),
                assert_context(attempt = 1, failed_feeds = []),
                assert_context_where(lambda ctx: len(ctx.items) == 4 and len(ctx.kept) == 3, label = "earlier items kept, dupes merged"),
            ],
        ),
        scenario(
            name = "retries_exhausted_continue_with_partial_results",
            context = dict(BASE, max_attempts = 2),
            stubs = [stub_http("feed_1", error = "request timed out")],
            steps = [advance_time("2s")],
            expect = [assert_terminal(S.sent), assert_invoked(S.fetch_feeds, times = 3), assert_context(failed_feeds = [VERGE]),
                      assert_context_where(lambda ctx: [a.link for a in ctx.kept] == [AGENTS], label = "HN item only")],
        ),
        scenario(
            name = "low_confidence_off_topic_or_refused_items_send_no_email",
            context = BASE,
            stubs = [stub_decision(S.screen_item, respond = nothing_passes)],
            expect = [assert_terminal(S.no_news), assert_invoked(S.screen_item, times = 4),
                      assert_not_visited([S.compose_digest]), assert_context(kept = [])] + NO_EMAIL,
        ),
        scenario(
            name = "empty_feeds_skip_without_model_or_email_calls",
            context = BASE,
            stubs = [feed([], "feed_0"), feed([], "feed_1")],
            expect = [assert_terminal(S.no_news), assert_invoked(S.screen_item, times = 0),
                      assert_invoked(S.compose_digest, times = 0)] + NO_EMAIL,
        ),
        scenario(
            name = "no_feeds_configured_fails",
            context = dict(BASE, feeds = []),
            expect = [assert_terminal(S.failed), assert_context(error = "No feeds configured"),
                      assert_invoked(S.screen_item, times = 0)] + NO_EMAIL,
        ),
        scenario(
            name = "all_feeds_down_fails_with_error",
            context = dict(BASE, max_attempts = 1),
            stubs = [down("feed_0"), down("feed_1")],
            expect = [assert_terminal(S.failed), assert_not_visited([S.screen_item]),
                      assert_context(error = "All 2 feeds were unavailable after 1 attempts")] + NO_EMAIL,
        ),
        scenario(
            name = "decision_error_fails_without_sending",
            context = BASE,
            stubs = [stub_decision(S.screen_item, error = "decision provider returned HTTP 429")],
            expect = [assert_terminal(S.failed), assert_context_where(lambda ctx: "HTTP 429" in ctx.error, label = "error captured")] + NO_EMAIL,
        ),
        scenario(
            name = "compose_error_fails_without_sending",
            context = BASE,
            stubs = [stub_llm(S.compose_digest, error = "LLM request failed: context length exceeded")],
            expect = [assert_terminal(S.failed), assert_context_where(lambda ctx: "context length" in ctx.error, label = "error captured")] + NO_EMAIL,
        ),
        scenario(
            name = "gmail_error_is_captured",
            context = BASE,
            stubs = [stub_mcp("gmail", tool = "send_gmail_message", error = "MCP tool `gmail.send_gmail_message` failed: HttpError 403: Insufficient Permission")],
            expect = [assert_terminal(S.failed), assert_context_where(lambda ctx: "Insufficient Permission" in ctx.error, label = "error captured")],
        ),
    ],
)
