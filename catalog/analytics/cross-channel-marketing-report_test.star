# Offline tests for `cross-channel-marketing-report.star`. Fixtures follow the documented response shapes of GA4
# runReport (two named dateRanges), Google Ads googleAds:search (daily segments.date rows), Meta insights with
# time_ranges, and Telegram sendMessage. Decision, LLM, SMTP, and Telegram calls are stubbed.
#   starness test catalog/analytics/cross-channel-marketing-report_test.star

load("cross-channel-marketing-report.star", "NA", "S", "chart")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_terminal",
    "decision_answer",
    "scenario",
    "stub_cmd",
    "stub_decision",
    "stub_http",
    "stub_llm",
    "suite",
)

WINDOWS = {"current_start": "2026-11-30", "current_end": "2026-12-06", "prior_start": "2026-11-23", "prior_end": "2026-11-29"}
BASE = dict(WINDOWS, ga4_property_id = "123456789", google_ads_customer_id = "123-456-7890", meta_ad_account_id = "act_1234567890",
            recipient_email = "growth@yourdomain.com", from_email = "reports@yourdomain.com", telegram_chat_id = "-1001234567890")

def ga4_row(name, vals):
    return {"dimensionValues": [{"value": name}], "metricValues": [{"value": v} for v in vals]}

GA4 = {
    "dimensionHeaders": [{"name": "dateRange"}],
    "metricHeaders": [{"name": n, "type": "TYPE_INTEGER"} for n in ["sessions", "totalUsers", "keyEvents"]] + [{"name": "totalRevenue", "type": "TYPE_CURRENCY"}],
    "rows": [ga4_row("current", ["1250", "980", "42", "3150.5"]), ga4_row("prior", ["1000", "800", "0", "2900"])],
    "rowCount": 2, "metadata": {"currencyCode": "USD", "timeZone": "America/New_York"}, "kind": "analyticsData#runReport",
}

def ads_row(date, impressions, clicks, micros, conv, value):
    return {"customer": {"resourceName": "customers/1234567890"}, "segments": {"date": date},
            "metrics": {"impressions": impressions, "clicks": clicks, "costMicros": micros, "conversions": conv, "conversionsValue": value}}

ADS = {"results": [  # prior cost 50, current cost 40 + 20 = 60 (+20%)
    ads_row("2026-11-24", "4000", "100", "50000000", 4.0, 400.0), ads_row("2026-11-30", "3000", "90", "40000000", 3.0, 330.0),
    ads_row("2026-12-05", "2000", "60", "20000000", 2.0, 210.0),
], "fieldMask": "segments.date,metrics.impressions,metrics.clicks,metrics.costMicros,metrics.conversions,metrics.conversionsValue"}

META = {"data": [
    {"spend": "210.5", "impressions": "15000", "clicks": "300", "date_start": "2026-11-30", "date_stop": "2026-12-06",
     "actions": [{"action_type": "link_click", "value": "280"}, {"action_type": "purchase", "value": "12"}]},
    {"spend": "200", "impressions": "14000", "clicks": "250", "date_start": "2026-11-23", "date_stop": "2026-11-29"},
], "paging": {"cursors": {"before": "MAZDZD", "after": "MQZDZD"}}}
META_DENIED = {"error": {"message": "(#200) Missing Permission", "type": "OAuthException", "code": 200, "fbtrace_id": "AbC123"}}
ADS_DENIED = {"error": {"code": 403, "message": "The caller does not have permission", "status": "PERMISSION_DENIED"}}
TG_OK = json.encode({"ok": True, "result": {"message_id": 42, "chat": {"id": -1001234567890, "type": "channel"}, "date": 1796515200}})
TG_BAD = json.encode({"ok": False, "error_code": 400, "description": "Bad Request: chat not found"})
NARRATIVE = {"headline": "Sessions up 25% while Google Ads cost rose 20%", "findings": ["GA4 sessions rose 25.0%."], "caveats": []}

def gate(answer, p = 0.95, refused = False):
    return stub_decision(S.assessing, answers = {"supported": decision_answer(answer, prob = p, refused = refused)})

def report_has(*fragments):
    return assert_context_where(lambda ctx: all([f in ctx.report_text for f in fragments]), label = "report contains " + repr(fragments))

def llm_saw(*fragments):
    return assert_invoked(S.writing, times = 1, check = lambda call: all([f in call.prompt for f in fragments]), label = "LLM prompt contains " + repr(fragments))

def valid_fetch(call):  # batch items are recorded under their state, so dispatch on the request URL
    if "analyticsdata" in call.url:
        return call.url.endswith("/properties/123456789:runReport") and call.json["dateRanges"][1] == \
               {"name": "prior", "startDate": "2026-11-23", "endDate": "2026-11-29"}
    if "googleads" in call.url:
        return call.url == "https://googleads.googleapis.com/v25/customers/1234567890/googleAds:search" and \
               "BETWEEN '2026-11-23' AND '2026-12-06'" in call.json["query"] and "developer-token" in call.headers
    return call.url.startswith("https://graph.facebook.com/v25.0/act_1234567890/insights?level=account&") and \
           call.url.endswith('time_ranges=[{"since":"2026-11-30","until":"2026-12-06"},{"since":"2026-11-23","until":"2026-11-29"}]')

def valid_delivery(call):
    if call.cmd[3] == "smtp":
        return call.cmd[5:] == ["smtp.gmail.com", "reports@yourdomain.com", "growth@yourdomain.com"] and \
               call.cmd[4].startswith("From: reports@yourdomain.com\nTo: growth@yourdomain.com\nSubject: Marketing report 2026-11-30..2026-12-06") and \
               "- cost: 60 vs 50 (+20.0%)" in call.cmd[4] and sorted(call.env_keys) == ["SMTP_PASSWORD", "SMTP_USER"]
    msg = json.decode(call.cmd[4])
    return msg["chat_id"] == "-1001234567890" and "- sessions: 1250 vs 1000 (+25.0%)" in msg["text"] and call.env_keys == ["TELEGRAM_BOT_TOKEN"]

def failed_with(text):
    return assert_context_where(lambda ctx: text in ctx.error, label = "error contains " + text)

tests = suite(
    machine = chart,
    stubs = [
        stub_http("ga4", json = GA4),
        stub_http("google_ads", json = ADS),
        stub_http("meta", json = META),
        gate("yes"),
        stub_llm(S.writing, output = NARRATIVE),
        stub_cmd("email", stdout = ""),
        stub_cmd("telegram", stdout = TG_OK),
    ],
    scenarios = [
        scenario(
            name = "all_sources_delivered_to_every_channel",
            context = BASE,
            expect = [
                assert_terminal(S.delivered),
                assert_context(missing_sources = [], narrative_mode = "analysis", channels = ["email", "telegram"], error = ""),
                report_has("Marketing performance 2026-11-30..2026-12-06 vs 2026-11-23..2026-11-29",
                           "- sessions: 1250 vs 1000 (+25.0%)", "- totalRevenue: 3150.5 vs 2900 (+8.64%)",
                           "- cost: 60 vs 50 (+20.0%)", "- clicks: 300 vs 250 (+20.0%)", "MISSING SOURCES\n- none",
                           "AI SUMMARY\nSessions up 25%"),
                assert_invoked(S.fetching, times = 3, check = valid_fetch, label = "one request per source covering both windows"),
                assert_invoked(S.assessing, times = 1, check = lambda call: len(call.evidence["sources"]) == 3 and len(call.evidence["comparable_metrics"]) == 11),
                llm_saw("Mode: analysis", '"missing_sources":[]'),
                assert_invoked(S.delivering, times = 2, check = valid_delivery, label = "email and telegram payloads carry the report"),
            ],
        ),
        scenario(
            name = "metric_without_valid_prior_period_shows_no_trend",
            context = BASE,
            expect = [
                assert_terminal(S.delivered),
                report_has("- keyEvents: 42 vs 0 (%s)" % NA, "- purchases: 12 vs n/a (%s)" % NA),
                assert_context_where(lambda ctx: [r.metric for r in ctx.rows if not r.comparable] == ["keyEvents", "purchases"], label = "only zero/absent priors incomparable"),
                llm_saw('"incomparable_metrics":["Google Analytics 4 keyEvents","Meta Ads purchases"]'),
                assert_invoked(S.writing, check = lambda call: '"metric":"keyEvents"' not in call.prompt, label = "incomparable metric not offered as comparable"),
            ],
        ),
        scenario(
            name = "unavailable_ad_platforms_named_and_thin_evidence_forces_facts_only",
            context = BASE,
            stubs = [stub_http("meta", status = 400, json = META_DENIED), stub_http("google_ads", status = 403, json = ADS_DENIED)],
            expect = [
                assert_terminal(S.delivered),
                assert_not_visited([S.assessing]),
                assert_context(narrative_mode = "facts_only",
                               missing_sources = ["Google Ads: The caller does not have permission", "Meta Ads: (#200) Missing Permission"]),
                report_has("MISSING SOURCES\n- Google Ads: The caller does not have permission", "- Meta Ads: (#200) Missing Permission",
                           "- sessions: 1250 vs 1000", "AI SUMMARY (facts only"),
                llm_saw("Mode: facts_only", "Meta Ads: (#200) Missing Permission"),
            ],
        ),
        scenario(
            name = "empty_and_malformed_sources_isolated_beside_healthy_source",
            context = BASE,
            stubs = [stub_http("google_ads", json = {"fieldMask": "segments.date"}), stub_http("meta", body = "<html>Service Unavailable</html>")],
            expect = [
                assert_terminal(S.delivered),
                assert_not_visited([S.assessing]),
                assert_context(narrative_mode = "facts_only", channels = ["email", "telegram"],
                               missing_sources = ["Google Ads: no data returned for either window", "Meta Ads: unexpected response format"]),
                report_has("- sessions: 1250 vs 1000 (+25.0%)", "- Google Ads: no data returned", "- Meta Ads: unexpected response format"),
            ],
        ),
        scenario(
            name = "all_sources_empty_or_malformed_fails",
            context = BASE,
            stubs = [stub_http("google_ads", json = {"fieldMask": "segments.date"}), stub_http("meta", json = {"data": []}),
                     stub_http("ga4", json = dict(GA4, rows = [ga4_row("current", ["1250", "980", "42", "3150.5"]), ga4_row("prior", ["1000", "800", "N/A", "2900"])]))],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.assessing, S.writing]),
                assert_context_where(lambda ctx: [s.status for s in ctx.sources] == ["malformed", "no_data", "no_data"], label = "each source classified alone"),
                failed_with("No source returned data: Google Analytics 4: unexpected response format; Google Ads: no data returned"),
            ],
        ),
        scenario(
            name = "low_confidence_gate_downgrades_to_facts_only",
            context = BASE,
            stubs = [gate("yes", p = 0.6)],
            expect = [assert_terminal(S.delivered), assert_context(narrative_mode = "facts_only"), report_has("AI SUMMARY (facts only"), llm_saw("Mode: facts_only")],
        ),
        scenario(
            name = "gate_answering_no_writes_facts_only",
            context = BASE,
            stubs = [gate("no")],
            expect = [assert_terminal(S.delivered), assert_context(narrative_mode = "facts_only")],
        ),
        scenario(
            name = "refused_gate_writes_facts_only",
            context = BASE,
            stubs = [gate("yes", refused = True)],
            expect = [assert_terminal(S.delivered), assert_context(narrative_mode = "facts_only")],
        ),
        scenario(
            name = "decision_error_fails",
            context = BASE,
            stubs = [stub_decision(S.assessing, error = "decision provider returned 503")],
            expect = [assert_terminal(S.failed), assert_not_visited([S.writing]), failed_with("decision provider returned 503")],
        ),
        scenario(
            name = "llm_error_fails_before_delivery",
            context = BASE,
            stubs = [stub_llm(S.writing, error = "rate limited")],
            expect = [assert_terminal(S.failed), assert_not_visited([S.delivering]), failed_with("rate limited")],
        ),
        scenario(
            name = "telegram_only_delivery",
            context = dict(BASE, recipient_email = "", from_email = ""),
            expect = [
                assert_terminal(S.delivered),
                assert_context(channels = ["telegram"]),
                assert_invoked(S.delivering, times = 1, check = valid_delivery),
            ],
        ),
        scenario(
            name = "telegram_rejection_fails_with_per_channel_detail",
            context = BASE,
            stubs = [stub_cmd("telegram", exit_code = 22, stdout = TG_BAD, stderr = "curl: (22) The requested URL returned error: 400")],
            expect = [
                assert_terminal(S.failed),
                assert_context(channels = ["email"], error = "Delivery failed (email: sent; telegram: Bad Request: chat not found)"),
            ],
        ),
        scenario(
            name = "all_sources_down_fails_before_ai",
            context = dict(BASE, meta_ad_account_id = ""),
            stubs = [stub_http("ga4", status = 401, json = {"error": {"code": 401, "message": "Request had invalid authentication credentials."}}),
                     stub_http("google_ads", error = "connection reset")],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.assessing, S.writing, S.delivering]),
                failed_with("No source returned data: Google Analytics 4: Request had invalid authentication credentials.; Google Ads: "),
                assert_context_where(lambda ctx: "Meta Ads: not configured" in ctx.error, label = "unconfigured source listed"),
            ],
        ),
        scenario(
            name = "overlapping_windows_fail_without_fetching",
            context = dict(BASE, prior_end = "2026-11-30"),
            expect = [assert_terminal(S.failed), assert_not_visited([S.fetching]),
                      assert_context(error = "windows must not overlap: prior_start <= prior_end < current_start <= current_end")],
        ),
    ],
)
