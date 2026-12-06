# Offline tests for `website-scrape-csv-delivery.star`. Page fetches, `htmlq` output, and the Sheets / Graph / Gmail
# responses are hand-written stubs trimmed to the fields the workflow reads. Batch items are stubbed by item id
# (`p<row>`, `x<row>-<field>`, `sheets` / `excel` / `gmail`); calls are recorded under the owning state.
#   starness test catalog/data/website-scrape-csv-delivery_test.star

load("website-scrape-csv-delivery.star", "S", "chart")
load(
    "@starness/test",
    "advance_time",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_quiescent",
    "assert_state",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "send_event",
    "stub_cmd",
    "stub_http",
    "stub_sequence",
    "suite",
)

SHEET_ID = "1qScrapeQueueSheet"
DATE = "Sat, 05 Dec 2026 09:00:00 GMT"
P1 = "https://books.toscrape.com/catalogue/page-1.html"
P2 = "https://books.toscrape.com/catalogue/page-2.html"
P3 = "https://books.toscrape.com/catalogue/page-3.html"
CTX = {"spreadsheet_id": SHEET_ID, "excel_item_id": "01BOOKSXLSX", "email_to": "ops@yourco.com", "output_row_cap": 10}
SIGNED = 'Sharp Objects, "Signed"'

def page(target, status = 200):
    return stub_http(target, status = status, headers = {"content-type": "text/html"},
                     body = '<html><body><article class="product_pod">...</article></body></html>')

def ok(target):
    return stub_http(target, json = {"ok": True})

def sink(call):
    if "graph.microsoft.com" in call.url:
        return "excel"
    return "gmail" if "gmail.googleapis.com" in call.url else "sheets"

def sink_request_ok(call):
    if sink(call) == "sheets":
        return (call.method == "PUT" and call.url.endswith("/values/Results%21A1%3AC11?valueInputOption=RAW") and
                len(call.json["values"]) == 11 and call.json["values"][1] == [SIGNED, "£47.82", P3] and
                call.json["values"][10] == ["", "", ""])
    if sink(call) == "excel":
        return (call.method == "PATCH" and call.json["values"][0] == ["title", "price", "source_url"] and call.url ==
                "https://graph.microsoft.com/v1.0/me/drive/items/01BOOKSXLSX/workbook/worksheets/Results/range(address='A1:C11')")
    csv = call.body.split('filename="results.csv"')[1]
    return (call.headers["Content-Type"] == "message/rfc822" and "To: ops@yourco.com\r\n" in call.body and
            "Subject: [scrape-" + DATE + "] Scraped website results\r\n" in call.body and
            'title,price,source_url\r\n"Sharp Objects, ""Signed""",£47.82,' + P3 + "\r\n" in csv)

def marks(ctx):
    return [(m.row, m.status) for m in ctx.marks]

def commit_ranges(call):
    return [(d["range"], d["values"][0][0]) for d in call.json["data"]]

tests = suite(
    machine = chart,
    stubs = [
        stub_http(S.load_queue, headers = {"date": DATE}, json = {"range": "Queue!A2:D5", "values": [
            [P1, ""], [P2, "pending"], [P3, "retry: http_503", "", "2026-12-04"], ["https://books.toscrape.com/", "done"]]}),
        page("p2"),
        page("p3"),
        page("p4"),
        stub_cmd("x2-title", stdout = "A Light in the Attic\nTipping the Velvet\n"),
        stub_cmd("x2-price", stdout = "£51.77\n£53.74\n"),
        stub_cmd("x3-title", stdout = "Soumission\n"),
        stub_cmd("x3-price", stdout = "£50.10\n"),
        stub_cmd("x4-title", stdout = SIGNED + "\n"),
        stub_cmd("x4-price", stdout = "£47.82\n"),
        ok("sheets"),
        ok("excel"),
        stub_http("gmail", json = {"id": "18c1f0a", "labelIds": ["SENT"]}),
        stub_http(S.committing, json = {"totalUpdatedRows": 3}),
    ],
    scenarios = [
        scenario(
            name = "queued_pages_are_sorted_delivered_and_marked_done",
            context = CTX,
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.fetching, times = 3),
                assert_invoked(S.extracting, times = 6, check = lambda call: call.cmd[:2] in (
                    ["htmlq", "--text"], ["htmlq", "--attribute"]) and call.cmd[-1].startswith("article.product_pod")),
                assert_invoked(S.exporting, times = 3, check = sink_request_ok),
                assert_invoked(S.committing, times = 1, check = lambda call: commit_ranges(call) ==
                               [("Queue!B2:D2", "done"), ("Queue!B3:D3", "done"), ("Queue!B4:D4", "done")] and
                               call.json["data"][0]["values"][0] == ["done", "2 rows", DATE]),
                assert_context_where(lambda ctx: [r[1] for r in ctx.rows] == ["£47.82", "£50.10", "£51.77", "£53.74"],
                                     label = "rows sorted by numeric price"),
                assert_context(delivered = ["sheets", "excel", "gmail"], error = ""),
            ],
        ),
        scenario(
            name = "blocked_and_malformed_pages_are_marked_without_inventing_values",
            context = CTX,
            stubs = [page("p3", status = 403), stub_cmd("x4-price", stdout = "")],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.extracting, times = 4),
                assert_invoked(S.exporting, times = 3, check = lambda call: sink(call) != "gmail" or (
                    "Sharp Objects" not in call.body and P2 + "  error: http_403" in call.body)),
                assert_invoked(S.committing, times = 1, check = lambda call: commit_ranges(call) ==
                               [("Queue!B3:D3", "error: http_403"), ("Queue!B2:D2", "done"), ("Queue!B4:D4", "error: malformed")]),
                assert_context_where(lambda ctx: len(ctx.rows) == 2 and all([r[2] == P1 for r in ctx.rows]), label = "only page 1 rows"),
            ],
        ),
        scenario(
            name = "throttled_page_is_refetched_once_without_reextracting_others",
            context = CTX,
            stubs = [stub_sequence("p3", items = [page(None, status = 503), page(None)])],
            steps = [assert_state(S.backing_off), advance_time("1999ms"), assert_state(S.backing_off), advance_time("1ms")],
            expect = [
                assert_terminal(S.done),
                assert_invoked(S.fetching, times = 4, label = "three pages, then only the throttled one"),
                assert_invoked(S.extracting, times = 6, label = "each page extracted exactly once"),
                assert_invoked(S.exporting, times = 3),
                assert_context(fetch_attempt = 1, retry_urls = []),
                assert_context_where(lambda ctx: marks(ctx) == [(2, "done"), (4, "done"), (3, "done")], label = "retried page done"),
            ],
        ),
        scenario(
            name = "excel_outage_resends_only_excel",
            context = CTX,
            stubs = [stub_sequence("excel", items = [
                stub_http(None, status = 503, json = {"error": {"code": "serviceNotAvailable"}}), ok(None)])],
            steps = [assert_state(S.backing_off), advance_time("2s")],
            expect = [
                assert_terminal(S.done),
                assert_visited([S.exporting, S.backing_off, S.exporting, S.committing]),
                assert_invoked(S.exporting, times = 4, label = "three sinks, then only Excel"),
                assert_invoked(S.extracting, times = 6),
                assert_context(export_attempt = 1, delivered = ["sheets", "gmail", "excel"]),
            ],
        ),
        scenario(
            name = "ambiguous_gmail_timeout_waits_for_operator_confirmation",
            context = CTX,
            stubs = [stub_http("gmail", error = "operation timed out")],
            steps = [assert_state(S.awaiting_reconcile), send_event("CONFIRM_SENT")],
            expect = [
                assert_terminal(S.done),
                assert_not_visited([S.backing_off]),
                assert_invoked(S.exporting, times = 3, label = "Gmail never resent automatically"),
                assert_invoked(S.committing, times = 1),
                assert_context(delivered = ["sheets", "excel", "gmail"]),
            ],
        ),
        scenario(
            name = "permanent_excel_denial_leaves_queue_uncommitted",
            context = CTX,
            stubs = [stub_http("excel", status = 403, json = {"error": {"code": "accessDenied"}})],
            expect = [
                assert_quiescent(S.awaiting_reconcile),
                assert_not_visited([S.backing_off, S.committing]),
                assert_context(delivered = ["sheets", "gmail"], pending_sinks = ["excel"], error = "excel_403"),
            ],
        ),
    ],
)
