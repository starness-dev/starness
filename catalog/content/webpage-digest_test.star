# Offline tests for `webpage-digest.star`. LLM outputs are stubs: these scenarios verify routing, retries, link
# selection, failure reporting, deterministic Markdown rendering, and what each model call receives, not summary quality.
#   starness test catalog/content/webpage-digest_test.star

load("webpage-digest.star", "DigestEvent", "S", "chart")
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

BASE = "http://www.paulgraham.com/"
INDEX = BASE + "articles.html"
GREAT, SMART, KIDS, WEALTH = BASE + "greatwork.html", BASE + "smart.html", BASE + "kids.html", BASE + "wealth.html"
HTML = "<html><title>Essays</title><a href=greatwork.html>How to Do Great Work</a><a href=smart.html>Smart</a></html>"

def extraction(urls):
    return stub_llm(S.extract_source, output = {"title": "Essays", "main_text": "Index of essays.", "related_urls": urls})

def related(url, title):
    return {"url": url, "title": title, "summary": title + " in brief."}

def digest(related_reading = []):
    return stub_llm(S.compose_digest, output = {
        "headline": "Paul Graham essays", "overview": "An index of essays.",
        "key_takeaways": ["Work on what excites you"], "related_reading": related_reading,
    })

def has_line(text):
    return lambda ctx: text in ctx.digest.markdown

tests = suite(
    machine = chart,
    stubs = [
        stub_http(S.fetch_source, status = 200, body = HTML),
        stub_decision(S.screen_source, answers = {"prompt_injection": decision_answer("no", prob = 0.96)}),
        # Relative, non-http, self, and duplicate URLs are dropped; three eligible absolute URLs remain.
        extraction(["greatwork.html", GREAT, INDEX, "mailto:pg@paulgraham.com", " " + GREAT + " ", SMART, KIDS]),
        digest(),
    ],
    scenarios = [
        scenario(
            name = "source_only_digest_when_links_disabled",
            context = {"include_links": False},
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.retry_fetch, S.fetch_links]),
                assert_invoked(S.extract_source, check = lambda call: HTML in call.prompt),
                assert_invoked(S.compose_digest, times = 1, check = lambda call: "Index of essays." in call.prompt),
                assert_context(selected_urls = [], fetch_failures = [], error = "", source_body = ""),
                assert_context_where(lambda ctx: ctx.digest.markdown.startswith("# Paul Graham essays\n\nSource: <%s>" % INDEX), label = "rendered markdown"),
                assert_context_where(lambda ctx: "Could not fetch" not in ctx.digest.markdown, label = "no failure section"),
            ],
        ),
        scenario(
            name = "no_eligible_links_skips_fanout",
            stubs = [extraction(["greatwork.html", "/smart.html", INDEX, "mailto:pg@paulgraham.com"])],
            expect = [assert_terminal(S.done), assert_not_visited([S.fetch_links]), assert_context(selected_urls = [])],
        ),
        scenario(
            name = "max_links_truncates_selection",
            context = {"max_links": 2},
            stubs = [
                extraction([GREAT, SMART, KIDS, WEALTH]),
                stub_http("link_0", status = 200, body = "<p>Great</p>"),
                stub_http("link_1", status = 200, body = "<p>Smart</p>"),
                digest([related(GREAT, "Great Work"), related(SMART, "Smart"), related(WEALTH, "Invented")]),
            ],
            expect = [
                assert_terminal(S.done),
                assert_context(selected_urls = [GREAT, SMART]),
                assert_context_where(lambda ctx: [s.url for s in ctx.digest.related_reading] == [GREAT, SMART], label = "invented url dropped"),
                assert_context_where(has_line("- [Smart](%s): Smart in brief." % SMART), label = "related link rendered"),
            ],
        ),
        scenario(
            name = "linked_fanout_reports_404_network_error_and_unsummarized",
            context = {"max_links": 4},
            stubs = [
                extraction([GREAT, SMART, KIDS, WEALTH]),
                stub_http("link_0", status = 200, body = "<p>Great work essay</p>"),
                stub_http("link_1", status = 404, body = "Not Found"),
                stub_http("link_2", status = 200, body = "<p>Kids essay</p>"),
                stub_http("link_3", error = "request timed out"),
                digest([related(GREAT, "How to Do Great Work")]),
            ],
            expect = [
                assert_terminal(S.done),
                assert_context(selected_urls = [GREAT, SMART, KIDS, WEALTH]),
                assert_invoked(S.compose_digest, check = lambda call: "Great work essay" in call.prompt and "Not Found" not in call.prompt),
                assert_context_where(lambda ctx: [f.url for f in ctx.digest.failed_urls] == [SMART, WEALTH, KIDS] and "timed out" in ctx.digest.failed_urls[1].reason, label = "failures reported"),
                assert_context_where(has_line("## Could not fetch\n- <%s>: HTTP 404\n- <%s>: " % (SMART, WEALTH)), label = "failures rendered"),
                assert_context_where(has_line("- <%s>: not summarized" % KIDS), label = "unsummarized rendered"),
            ],
        ),
        scenario(
            name = "transient_source_failure_retries_with_backoff",
            context = {"include_links": False},
            stubs = [stub_sequence(S.fetch_source, items = [stub_http(error = "connection reset"), stub_http(status = 200, body = HTML)])],
            steps = [assert_state(S.retry_fetch), advance_time("499ms"), assert_state(S.retry_fetch), advance_time("1ms")],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.retry_fetch, S.fetch_source, S.extract_source, S.done]),
                assert_invoked(S.fetch_source, times = 2),
                assert_context(attempt = 1, error = ""),
            ],
        ),
        scenario(
            name = "retry_exhaustion_fails_with_error",
            stubs = [stub_http(S.fetch_source, status = 503, body = "Service Unavailable")],
            steps = [advance_time("500ms"), advance_time("1s")],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.fetch_source, times = 3),
                assert_not_visited([S.extract_source]),
                assert_context(attempt = 2, error = "Fetching %s failed: HTTP 503" % INDEX),
            ],
        ),
        scenario(
            name = "cancel_during_backoff",
            stubs = [stub_http(S.fetch_source, error = "dns failure")],
            steps = [assert_state(S.retry_fetch), send_event(DigestEvent.CANCEL)],
            expect = [assert_terminal(S.failed), assert_invoked(S.fetch_source, times = 1), assert_context(error = "Cancelled")],
        ),
        scenario(
            name = "extraction_error_fails",
            stubs = [stub_llm(S.extract_source, error = "invalid api key")],
            expect = [assert_terminal(S.failed), assert_not_visited([S.compose_digest]), assert_context(digest = None), assert_context_where(lambda ctx: "invalid api key" in ctx.error, label = "error captured")],
        ),
        scenario(
            name = "composition_error_fails",
            context = {"include_links": False},
            stubs = [stub_llm(S.compose_digest, error = "rate limited")],
            expect = [assert_terminal(S.failed), assert_context(digest = None), assert_context_where(lambda ctx: "rate limited" in ctx.error, label = "error captured")],
        ),
        scenario(
            name = "prompt_injection_blocks_extraction",
            stubs = [stub_decision(S.screen_source, answers = {"prompt_injection": decision_answer("yes", prob = 0.91)})],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.extract_source, S.fetch_links, S.compose_digest]),
                assert_context(source_body = "", digest = None),
                assert_context_where(lambda ctx: "prompt injection" in ctx.error, label = "injection blocked"),
            ],
        ),
        scenario(
            name = "screen_refusal_blocks_extraction",
            stubs = [stub_decision(S.screen_source, answers = {"prompt_injection": decision_answer("no", prob = 0.5, refused = True)})],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.extract_source, S.compose_digest]),
                assert_context_where(lambda ctx: "prompt injection" in ctx.error, label = "refusal fails closed"),
            ],
        ),
    ],
)
