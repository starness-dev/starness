# Offline tests for `landing-page-conversion-audit.star`. LLM outputs are stubs: these scenarios verify routing,
# inputs passed to each model call, and stored results, not the semantic quality of deduplication or grounding.
#   starness test catalog/marketing/landing-page-conversion-audit_test.star

load("landing-page-conversion-audit.star", "AuditEvent", "S", "chart")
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
    "stub_http",
    "stub_llm",
    "suite",
)

URL = "https://www.starness.dev/"
PAGE = "<html><h1>Workflows you can verify</h1><a class=cta href=/start>Get started</a></html>"
HTML = {"content-type": "text/html; charset=utf-8"}
FINDING = {"observation": "Single primary CTA", "evidence": "Get started", "recommendation": "Name the outcome: 'Start your first workflow'", "priority": "HIGH"}
NO_TESTIMONIALS = "No testimonials visible in fetched HTML"
BRANCHES = ["analyze_messaging", "analyze_ctas", "analyze_trust_and_friction"]

def analysis(target, assessment = "ASSESSED", missing = []):
    return stub_llm(target, output = {"assessment": assessment, "findings": [FINDING], "missing_evidence": missing})

def audit(unknowns):
    return stub_llm(S.consolidate_findings, output = {"summary": "Sharpen the CTA.", "recommendations": [FINDING], "unknowns": unknowns})

def submit(url = URL):
    return send_event(AuditEvent.SUBMIT_URL, {"url": url})

def inaccessible(name, stub, reason):
    return scenario(name = name, stubs = [stub], steps = [submit()], expect = [
        assert_terminal(S.page_inaccessible),
        assert_not_visited([S.parallel_analyze, S.consolidate_findings]),
        assert_context_where(lambda ctx: reason in ctx.error and "No analysis was run" in ctx.error, label = reason),
    ])

tests = suite(
    machine = chart,
    stubs = [
        stub_http(S.fetch_page, status = 200, body = PAGE, headers = HTML),
        analysis("analyze_messaging"),
        analysis("analyze_ctas"),
        analysis("analyze_trust_and_friction", assessment = "PARTIAL", missing = [NO_TESTIMONIALS]),
        audit([NO_TESTIMONIALS]),
    ],
    scenarios = [
        scenario(
            name = "rejected_url_then_valid_url_is_fetched_once_and_audited",
            steps = [submit("www.starness.dev"), assert_state(S.intake_url), submit()],
            expect = [
                assert_terminal(S.return_audit),
                assert_visited([S.intake_url, S.fetch_page, S.consolidate_findings, S.return_audit]),
                assert_invoked(S.fetch_page, times = 1),
                assert_invoked("analyze_ctas", times = 1, check = lambda call: PAGE in call.prompt),
                assert_invoked(S.consolidate_findings, check = lambda call: call.prompt.count("Get started") == 3 and NO_TESTIMONIALS in call.prompt),
                assert_context_where(lambda ctx: len(ctx.analyses) == 3 and ctx.audit.unknowns == [NO_TESTIMONIALS], label = "audit stored"),
                assert_context(error = "", page = ""),
            ],
        ),
        inaccessible("http_error_is_inaccessible", stub_http(S.fetch_page, status = 403, body = "Forbidden", headers = HTML), "HTTP 403"),
        inaccessible("network_failure_is_inaccessible", stub_http(S.fetch_page, error = "request timed out"), "timed out"),
        inaccessible("non_html_response_is_inaccessible", stub_http(S.fetch_page, body = "%PDF-1.7", headers = {"content-type": "application/pdf"}), "application/pdf"),
        inaccessible("missing_content_type_is_inaccessible", stub_http(S.fetch_page, body = PAGE), "no content type"),
        inaccessible("empty_html_body_is_inaccessible", stub_http(S.fetch_page, body = "  ", headers = HTML), "empty or non-HTML"),
        scenario(
            name = "failed_branch_is_passed_to_consolidation_as_unknown",
            stubs = [stub_llm("analyze_trust_and_friction", error = "rate limited"), audit(["Trust and friction cues could not be assessed (rate limited)."])],
            steps = [submit()],
            expect = [
                assert_terminal(S.return_audit),
                assert_invoked(S.consolidate_findings, times = 1, check = lambda call: "analyze_trust_and_friction could not be assessed" in call.prompt and "rate limited" in call.prompt and "## analyze_trust_and_friction" not in call.prompt),
                assert_context_where(lambda ctx: len(ctx.analyses) == 2 and "rate limited" in ctx.audit.unknowns[0], label = "failed branch in unknowns"),
            ],
        ),
        scenario(
            name = "all_analysts_fail_skips_consolidation",
            stubs = [stub_llm(b, error = "model unavailable") for b in BRANCHES],
            steps = [submit()],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.consolidate_findings]),
                assert_context_where(lambda ctx: "model unavailable" in ctx.error and ctx.audit == None, label = "analyst error captured"),
            ],
        ),
        scenario(
            name = "consolidation_failure_is_captured",
            stubs = [stub_llm(S.consolidate_findings, error = "context length exceeded")],
            steps = [submit()],
            expect = [
                assert_terminal(S.failed),
                assert_invoked(S.consolidate_findings, times = 1),
                assert_context_where(lambda ctx: "context length exceeded" in ctx.error and ctx.audit == None, label = "consolidation error captured"),
            ],
        ),
        scenario(
            name = "truncated_page_is_analyzed_and_disclosed",
            context = {"max_chars": 20},
            stubs = [audit(["Only the first 20 characters were analyzed; later sections were not assessed."])],
            steps = [submit()],
            expect = [
                assert_terminal(S.return_audit),
                assert_invoked("analyze_messaging", check = lambda call: PAGE[:20] + "\n</page>" in call.prompt and "Get started" not in call.prompt),
                assert_invoked(S.consolidate_findings, check = lambda call: "Only the first 20 characters were analyzed" in call.prompt),
                assert_context_where(lambda ctx: "first 20 characters" in ctx.audit.unknowns[0], label = "truncation in unknowns"),
            ],
        ),
    ],
)
