# Offline tests for `market-stock-brief.star`. Fixtures are trimmed copies of live responses captured on 2026-12-03:
# Twelve Data /time_series JSON (AAPL, 20 daily bars, and its error envelope) and the workflow's exact
# `curl | yq` Google News RSS command output. LLM, decision, and Resend calls are stubbed.
#   starness test catalog/finance/market-stock-brief_test.star

load("market-stock-brief.star", "S", "chart")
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

AAPL_CLOSES = [  # newest first, exactly as Twelve Data returns them
    ("2026-12-03", "346.85001"), ("2026-12-02", "350.95001"), ("2026-12-01", "351.19000"), ("2026-11-30", "354"),
    ("2026-11-27", "358.54001"), ("2026-11-25", "355.57999"), ("2026-11-24", "354.070007"), ("2026-11-23", "349.079987"),
    ("2026-11-20", "342.56000"), ("2026-11-19", "349.20999"), ("2026-11-18", "352.45001"), ("2026-11-17", "351.91000"),
    ("2026-11-16", "352.78000"), ("2026-11-13", "356.26999"), ("2026-11-12", "354.88000"), ("2026-11-11", "355.63000"),
    ("2026-11-10", "348.51001"), ("2026-11-09", "350.69000"), ("2026-11-06", "342.37000"), ("2026-11-05", "344.17001"),
]

def series(sym, rows):
    return {"meta": {"symbol": sym, "interval": "1day", "currency": "USD", "exchange": "NASDAQ"},
            "values": [{"datetime": d, "open": c, "close": c} for d, c in rows], "status": "ok"}

TD_RATE_LIMIT = {"code": 429, "message": "You have run out of API credits for the current minute.", "status": "error"}
AAPL_LINK = "https://news.google.com/rss/articles/CBMiSEFVX3lxTE1VbENZRW0tMHdrVVp0RTNab2E1c05HeC1Ca3EzUmw2bHp0NGJzMG9RNG9kQ0FxaFlSU2wzbzJoR3JKQmZtbjVBUQ?oc=5"
MSFT_LINK = "https://news.google.com/rss/articles/CBMiUEFVX3lxTFBQX3dUSG5UYjhqVm1nRmNzS2pFY0VvMjFRVlQ0WWk0RzFlM2NQZ1lnR2M0b1JKOUlFRU1KZTllYnJfODBUd0RKQ0FzT2o2SmFJ?oc=5"
AAPL_NEWS = json.encode([{"title": "Apple Stock Price Forecast. Should You Buy AAPL? - StockInvest.us", "link": AAPL_LINK,
                          "pub_date": "Tue, 01 Dec 2026 08:00:00 GMT", "source": "StockInvest.us"}])
MSFT_NEWS = json.encode([{"title": "MSFT Stock Quote Price and Forecast - CNN", "link": MSFT_LINK,
                          "pub_date": "Tue, 01 Dec 2026 14:56:58 GMT", "source": "CNN"}])
BASE = {"watchlist": [" aapl", "MSFT", "AAPL"], "recipient_email": "pm@yourdomain.com"}
NARRATIVE = "Forecast coverage is mixed."
NO_EMAIL = assert_not_visited([S.deliver_email])

def gate(answer, p = 0.95, refused = False):
    return stub_decision(S.confidence_gate, answers = {"supported": decision_answer(answer, prob = p, refused = refused)})

def emailed(fragment, present = True):
    return assert_invoked(S.deliver_email, times = 1, check = lambda call: call.url == "https://api.resend.com/emails" and
                          call.json["to"] == ["pm@yourdomain.com"] and (fragment in call.json["text"]) == present)

def omitted(name, decision):
    return scenario(name = name, context = BASE, stubs = [decision], expect = [
        assert_terminal(S.sent), assert_context(omitted_conclusions = True),
        emailed("OMISSION NOTICE"), emailed(NARRATIVE, present = False), emailed("(StockInvest.us) " + AAPL_LINK),
    ])

def failed(name, stubs, error, delivered = False):
    return scenario(name = name, context = BASE, stubs = stubs, expect = [
        assert_terminal(S.failed), assert_context(email_id = ""), assert_context_where(lambda ctx: error in ctx.error, label = "error captured"),
    ] + ([] if delivered else [NO_EMAIL]))

tests = suite(
    machine = chart,
    stubs = [
        stub_http("market_AAPL", status = 200, json = series("AAPL", AAPL_CLOSES)),
        stub_http("market_MSFT", status = 200, json = series("MSFT", [("2026-12-03", "478.12"), ("2026-12-02", "481.5")])),
        stub_cmd("news_AAPL", stdout = AAPL_NEWS),
        stub_cmd("news_MSFT", stdout = MSFT_NEWS),
        stub_llm(S.synthesize_sentiment, output = {"overview": "Two large-cap tech names.", "symbols": [
            {"symbol": "AAPL", "sentiment": "NEUTRAL", "narrative": NARRATIVE, "cited_urls": [AAPL_LINK, "https://invented.test/x"]},
        ]}),
        gate("yes"),
        stub_http(S.deliver_email, status = 200, json = {"id": "email_123"}),
    ],
    scenarios = [
        scenario(
            name = "grounded_brief_emails_full_report",
            context = BASE,
            expect = [
                assert_terminal(S.sent),
                assert_context(watchlist = ["AAPL", "MSFT"], email_id = "email_123", omitted_conclusions = False, error = "",
                               coverage = {"AAPL": "ok", "MSFT": "partial"}),
                emailed("AAPL: close 346.85001 on 2026-12-03 | 1d -1.17% | period 0.78% | range 342.37-358.54001 | SMA20 351.08"),
                emailed("MSFT [PARTIAL: only 2 daily bars]: close 478.12 on 2026-12-03 | 1d -0.7%"),
                emailed("AAPL [NEUTRAL]: " + NARRATIVE + " Sources: " + AAPL_LINK),
                emailed("invented.test", present = False),
                emailed("MSFT: MSFT Stock Quote Price and Forecast - CNN (CNN) " + MSFT_LINK),
                emailed("Not investment advice"),
            ],
        ),
        omitted("low_confidence_gate_omits_interpretation", gate("yes", p = 0.6)),
        omitted("confident_no_omits_interpretation", gate("no", p = 0.97)),
        omitted("refused_gate_omits_interpretation", gate("yes", refused = True)),
        scenario(
            name = "stale_and_missing_data_flagged_per_symbol",
            context = dict(BASE, min_fresh_date = "2026-12-04"),
            stubs = [
                stub_http("market_MSFT", status = 429, json = TD_RATE_LIMIT),
                stub_cmd("news_MSFT", exit_code = 22, stderr = "curl: (22) The requested URL returned error: 503"),
            ],
            expect = [
                assert_terminal(S.sent),
                assert_context(coverage = {"AAPL": "stale", "MSFT": "missing"}),
                emailed("AAPL [STALE: latest bar 2026-12-03 is older than 2026-12-04]"),
                emailed("MSFT [MISSING: You have run out of API credits for the current minute.]"),
                emailed("MSFT: [MISSING: "),
            ],
        ),
        scenario(
            name = "news_only_brief_still_sends",
            context = BASE,
            stubs = [stub_http("market_AAPL", error = "connection reset"), stub_http("market_MSFT", status = 401, json = TD_RATE_LIMIT)],
            expect = [assert_terminal(S.sent), assert_context(coverage = {"AAPL": "missing", "MSFT": "missing"}), emailed("(CNN) " + MSFT_LINK)],
        ),
        failed("no_usable_data_fails_before_llm", [
            stub_http("market_AAPL", status = 429, json = TD_RATE_LIMIT), stub_http("market_MSFT", status = 429, json = TD_RATE_LIMIT),
            stub_cmd("news_AAPL", stdout = "[]"), stub_cmd("news_MSFT", exit_code = 127, stderr = "bash: yq: command not found"),
        ], "No usable market or news data for any symbol"),
        scenario(
            name = "invalid_request_fails_without_fetching",
            context = {"watchlist": [" "], "recipient_email": ""},
            expect = [assert_terminal(S.failed), assert_not_visited([S.gather]), assert_context(error = "watchlist and recipient_email are required")],
        ),
        failed("llm_error_fails_without_email", [stub_llm(S.synthesize_sentiment, error = "provider 500")], "provider 500"),
        failed("decision_error_fails_without_email", [stub_decision(S.confidence_gate, error = "decision timeout")], "decision timeout"),
        failed("resend_rejection_fails_with_error", [stub_http(S.deliver_email, status = 403, json = {"name": "validation_error",
               "message": "You can only send testing emails to your own email address"})], "Resend HTTP 403", delivered = True),
        failed("resend_transport_error_fails", [stub_http(S.deliver_email, error = "dns error: api.resend.com")], "dns error", delivered = True),
    ],
)
