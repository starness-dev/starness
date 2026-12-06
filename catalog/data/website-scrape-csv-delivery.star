# Scrape queued websites -> CSV email + Google Sheets + Excel (OneDrive) snapshot.
#
# Reads pending URLs from a Google Sheets queue, fetches each page, extracts the configured CSS-selector fields with
# `htmlq` (page on stdin, no shell), sorts the rows, and delivers the batch to three sinks: a fixed-range overwrite of
# the Results tab, the same range in an Excel workbook via Microsoft Graph, and a Gmail message with the CSV attached.
# Queue rows are marked (`done`, `error: http_403`, `error: malformed`, `retry: http_503`) only after all three sinks
# acknowledge. Gmail is resent only on an explicit 429/503; anything ambiguous waits in `awaiting_reconcile`.
#
# Requires `htmlq` on PATH, GOOGLE_OAUTH_TOKEN (spreadsheets + gmail.send) and MS_GRAPH_TOKEN (Files.ReadWrite).
# Setup and recovery: website-scrape-csv-delivery.md. Run one consumer at a time (the queue is not locked):
#   flock -n /tmp/website-scrape.lock starness run catalog/data/website-scrape-csv-delivery.star \
#     --context '{"spreadsheet_id": "1AbC...", "excel_item_id": "01XYZ...", "email_to": "ops@yourco.com"}'

load("@starness/exec", "exec_spec")
load("@starness/http", "HttpMethod", "http_request", "invoke_http")
load("@starness/secrets", "secret")

Field = record(name = str, selector = str, attribute = field(str, ""))
Item = record(row = int, url = str, status = field(str, ""), detail = field(str, ""))
Page = record(row = int, url = str, body = str)

Ctx = record(
    spreadsheet_id = field(str, ""),
    queue_range = field(str, "Queue!A2:D"),
    results_tab = field(str, "Results"),
    excel_item_id = field(str, ""),
    excel_sheet = field(str, "Results"),
    email_to = field(str, ""),
    run_id = field(str, ""),  # appears in the email subject; defaults to "scrape-<run_at>"
    run_at = field(str, ""),  # written to Queue column D; defaults to the Sheets response Date header
    fields = field(list[Field], [
        Field(name = "title", selector = "article.product_pod h3 a", attribute = "title"),
        Field(name = "price", selector = "article.product_pod .price_color"),
    ]),
    sort_field = field(str, "price"),  # numeric-aware ascending sort; "" keeps page order
    batch_size = field(int, 20),
    output_row_cap = field(int, 500),
    max_fetch_attempts = field(int, 3),
    max_export_attempts = field(int, 4),
    base_delay_ms = field(int, 2000),
    max_delay_ms = field(int, 60000),
    # Working state. `marks` is the per-URL outcome committed to the queue.
    to_fetch = field(list[Item], []), pages = field(list[Page], []), retry_urls = field(list[Item], []),
    marks = field(list[Item], []), rows = field(list[list[str]], []),
    delivered = field(list[str], []), pending_sinks = field(list[str], []),
    phase = field(str, "fetch"), fetch_attempt = field(int, 0), export_attempt = field(int, 0),
    error = field(str, ""),
)

S = state_space("load_queue", "scraping", "fetching", "extracting", "backing_off", "exporting", "committing",
                "awaiting_reconcile", "done", "failed")

SHEETS = "https://sheets.googleapis.com/v4/spreadsheets/"
GRAPH = "https://graph.microsoft.com/v1.0/me/drive/items/"
GMAIL_SEND = "https://gmail.googleapis.com/upload/gmail/v1/users/me/messages/send?uploadType=media"
SINKS = ["sheets", "excel", "gmail"]

def build_chart() -> StateChart:
    return statechart(
        id = "website_scrape_csv_delivery",
        initial = S.load_queue,
        context = Ctx(),
        states = {
            S.load_queue: state(invoke = invoke_http(
                request = lambda ctx: sheets(ctx, HttpMethod.GET, "/values/" + enc(ctx.queue_range)),
                on_done = [
                    outcome(target = S.failed, guard = not_ok, assign = http_error("sheets queue read")),
                    outcome(target = S.done, guard = lambda _c, ev: len(pending(_c, ev)) == 0),
                    outcome(target = S.scraping, assign = load_batch),
                ],
                on_error = outcome(target = S.failed, assign = capture_error),
            )),
            S.scraping: compound_state(
                initial = S.fetching,
                on = [transition(event = "CANCEL", target = S.failed, assign = lambda c, _e: update(c, error = "cancelled"))],
                states = {
                    S.fetching: state(invoke = invoke_all(
                        id = "pages", items = fetch_items, max_concurrency = 4,
                        on_done = outcome(target = S.extracting, assign = classify_pages),
                        on_error = outcome(target = S.failed, assign = capture_error),
                    )),
                    S.extracting: state(invoke = invoke_all(
                        id = "fields", items = extract_items, max_concurrency = 4,
                        on_done = [
                            outcome(target = S.failed, guard = then(extracted, lambda c: c.error != ""), assign = extracted),
                            outcome(target = S.backing_off, guard = then(extracted, lambda c: len(c.retry_urls) > 0), assign = extracted),
                            outcome(target = S.exporting, assign = extracted),
                        ],
                        on_error = outcome(target = S.failed, assign = capture_error),
                    )),
                },
            ),
            S.backing_off: state(after = after(
                delay = backoff_ms,
                outcomes = [
                    outcome(target = S.fetching, guard = lambda c, _e: c.phase == "fetch", assign = lambda c, _e: update(
                        c, to_fetch = c.retry_urls, retry_urls = [], fetch_attempt = c.fetch_attempt + 1)),
                    outcome(target = S.exporting, assign = lambda c, _e: update(c, export_attempt = c.export_attempt + 1)),
                ],
            )),
            S.exporting: state(
                always = outcome(target = S.committing, guard = lambda c, _e: all_delivered(c)),
                invoke = invoke_all(
                    id = "sinks", items = export_items, max_concurrency = 3,
                    on_done = [
                        outcome(target = S.committing, guard = then(exported, all_delivered), assign = exported),
                        outcome(target = S.backing_off, guard = then(exported, lambda c: c.phase == "export"), assign = exported),
                        outcome(target = S.awaiting_reconcile, assign = exported),
                    ],
                    on_error = outcome(target = S.failed, assign = capture_error),
                ),
            ),
            S.committing: state(invoke = invoke_http(
                request = lambda ctx: sheets(ctx, HttpMethod.POST, "/values:batchUpdate", {
                    "valueInputOption": "RAW",
                    "data": [{"range": "%s!B%d:D%d" % (ctx.queue_range.split("!")[0], m.row, m.row),
                              "values": [[m.status, m.detail, ctx.run_at]]} for m in ctx.marks],
                }),
                on_done = [outcome(target = S.awaiting_reconcile, guard = not_ok, assign = commit_failed), outcome(target = S.done)],
                on_error = outcome(target = S.awaiting_reconcile, assign = commit_failed),
            )),
            # Durable operator gate: rows stay pending in the queue; extracted rows and `delivered` are kept.
            S.awaiting_reconcile: state(on = [
                transition(event = "RETRY", target = S.exporting, assign = lambda c, _e: update(c, export_attempt = 0)),
                transition(event = "CONFIRM_SENT", target = S.exporting, guard = lambda c, _e: "gmail" in c.pending_sinks,
                           assign = lambda c, _e: update(c, delivered = c.delivered + ["gmail"])),
                transition(event = "ABANDON", target = S.failed, assign = lambda c, _e: update(c, error = "abandoned: " + c.error)),
            ]),
            # Counts, rows, marks (failed URLs), delivered sinks, and `error` live in the final context.
            S.done: final_state(output = {"status": "done"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

def backoff_ms(ctx: Ctx, _ev) -> int:
    return min(ctx.base_delay_ms << (ctx.fetch_attempt if ctx.phase == "fetch" else ctx.export_attempt), ctx.max_delay_ms)

def then(reduce, pred):
    return lambda ctx, ev: pred(reduce(ctx, ev))

# ── Queue ───────────────────────────────────────────────────────────────────

def cell(row: list, i: int) -> str:
    return str(row[i]).strip() if i < len(row) else ""

def pending(ctx: Ctx, ev: dict) -> list[Item]:
    rows = (ev["output"]["body"] or {}).get("values") or []
    start = int(ctx.queue_range.split("!")[1].split(":")[0][1:] or "1")
    items = [Item(row = start + i, url = cell(r, 0)) for i, r in enumerate(rows)
             if cell(r, 0).startswith("http") and (cell(r, 1).lower() in ("", "pending") or cell(r, 1).lower().startswith("retry"))]
    return items[:ctx.batch_size]

def load_batch(ctx: Ctx, ev: dict) -> Ctx:
    run_at = ctx.run_at or ev["output"]["headers"].get("date", "")
    return update(ctx, to_fetch = pending(ctx, ev), run_at = run_at, run_id = ctx.run_id or "scrape-" + run_at)

# ── Fetch + extract ─────────────────────────────────────────────────────────

def fetch_items(ctx: Ctx) -> list:
    return [batch_item(id = "p%d" % it.row, spec = http_request(
        url = it.url, headers = {"Accept": "text/html", "User-Agent": "starness-scraper/1.0"}, timeout_ms = 20000,
    )) for it in ctx.to_fetch]

def classify_pages(ctx: Ctx, ev: dict) -> Ctx:
    pages, retry, marks = [], [], list(ctx.marks)
    for it, res in zip(ctx.to_fetch, ev["output"]["results"]):
        out = res["output"] if res["ok"] else None
        st = out["status"] if out else 0
        if out == None or st == 429 or st >= 500:
            retry.append(update(it, status = "retry: http_%d" % st if st else "retry: transport", detail = res["error"] or ""))
        elif not out["ok"]:
            marks.append(update(it, status = "error: http_%d" % st))
        elif "html" not in out["headers"].get("content-type", "") or type(out["body"]) != "string":
            marks.append(update(it, status = "error: not_html", detail = out["headers"].get("content-type", "")))
        else:
            pages.append(Page(row = it.row, url = it.url, body = out["body"]))
    return update(ctx, pages = pages, retry_urls = retry, marks = marks, to_fetch = [])

def extract_items(ctx: Ctx) -> list:
    return [batch_item(id = "x%d-%s" % (pg.row, f.name), spec = exec_spec(
        cmd = ["htmlq", "--attribute", f.attribute, f.selector] if f.attribute else ["htmlq", "--text", f.selector],
        stdin = pg.body, timeout_ms = 30000, check = True,
    )) for pg in ctx.pages for f in ctx.fields]

def page_rows(ctx: Ctx, pg: Page, out: dict):
    cols = []
    for f in ctx.fields:
        s = out["x%d-%s" % (pg.row, f.name)]
        cols.append([v.strip() for v in s.strip("\n").split("\n")] if s.strip() else [])
    n = len(cols[0])
    if n == 0 or any([len(c) != n or "" in c for c in cols]):
        return None
    return [[c[i] for c in cols] + [pg.url] for i in range(n)]

def extracted(ctx: Ctx, ev: dict) -> Ctx:
    results = ev["output"]["results"]
    bad = [r for r in results if not r["ok"]]
    if bad:
        return update(ctx, pages = [], error = "htmlq %s: %s" % (bad[0]["id"], bad[0]["error"]))
    out = {r["id"]: r["output"]["stdout"] for r in results}
    rows, marks = list(ctx.rows), list(ctx.marks)
    for pg in ctx.pages:
        got = page_rows(ctx, pg, out)
        rows += got or []
        marks.append(Item(row = pg.row, url = pg.url, status = "done" if got else "error: malformed",
                          detail = "%d rows" % len(got) if got else "selector counts mismatched or empty"))
    ctx = update(ctx, pages = [], rows = sort_rows(ctx, rows), marks = marks)
    if len(rows) > ctx.output_row_cap:
        return update(ctx, error = "row_cap_exceeded: %d rows > output_row_cap %d" % (len(rows), ctx.output_row_cap))
    if ctx.retry_urls and ctx.fetch_attempt + 1 < ctx.max_fetch_attempts:
        return update(ctx, phase = "fetch")
    return update(ctx, phase = "export", marks = marks + ctx.retry_urls, retry_urls = [])

def num(v: str):
    t = "".join([c for c in v.elems() if c.isdigit() or c in ".-"])
    ok = t.replace(".", "").replace("-", "").isdigit() and t.count(".") <= 1 and "-" not in t[1:]
    return float(t) if ok else None

def sort_rows(ctx: Ctx, rows: list) -> list:
    names = [f.name for f in ctx.fields]
    if ctx.sort_field not in names:
        return rows
    i = names.index(ctx.sort_field)
    return sorted(rows, key = lambda r: (0, num(r[i]), "") if num(r[i]) != None else (1, 0.0, r[i]))

# ── Export ──────────────────────────────────────────────────────────────────

def col_letter(n: int) -> str:
    s = ""
    for _ in range(3):
        if n > 0:
            s, n = "ABCDEFGHIJKLMNOPQRSTUVWXYZ"[(n - 1) % 26] + s, (n - 1) // 26
    return s

def header(ctx: Ctx) -> list[str]:
    return [f.name for f in ctx.fields] + ["source_url"]

def csv(rows: list) -> str:
    def q(v):
        return '"' + v.replace('"', '""') + '"' if any([c in v for c in ',"\r\n'.elems()]) else v
    return "".join([",".join([q(v) for v in r]) + "\r\n" for r in rows])

def mime(ctx: Ctx) -> str:
    b = "starness-" + ctx.run_id.replace(" ", "_").replace(",", "")
    failed = [m for m in ctx.marks if m.status != "done"]
    text = "%d rows from %d pages. %d URLs failed:\r\n" % (len(ctx.rows), len(ctx.marks) - len(failed), len(failed)) + \
           "".join(["  %s  %s\r\n" % (m.url, m.status) for m in failed])
    return "\r\n".join([
        "To: " + ctx.email_to, "Subject: [%s] Scraped website results" % ctx.run_id, "MIME-Version: 1.0",
        'Content-Type: multipart/mixed; boundary="%s"' % b, "",
        "--" + b, "Content-Type: text/plain; charset=UTF-8", "", text,
        "--" + b, 'Content-Type: text/csv; charset=UTF-8; name="results.csv"',
        'Content-Disposition: attachment; filename="results.csv"', "Content-Transfer-Encoding: 8bit", "",
        csv([header(ctx)] + ctx.rows), "--" + b + "--", "",
    ])

def export_items(ctx: Ctx) -> list:
    n = len(header(ctx))
    grid = [header(ctx)] + ctx.rows + [[""] * n] * (ctx.output_row_cap - len(ctx.rows))
    a1 = "A1:%s%d" % (col_letter(n), ctx.output_row_cap + 1)
    google = {"Authorization": secret("GOOGLE_OAUTH_TOKEN", prefix = "Bearer ")}
    specs = {
        "sheets": sheets(ctx, HttpMethod.PUT, "/values/%s?valueInputOption=RAW" % enc(ctx.results_tab + "!" + a1), {"values": grid}),
        "excel": http_request(
            method = HttpMethod.PATCH, json = {"values": grid}, timeout_ms = 30000,
            url = GRAPH + "%s/workbook/worksheets/%s/range(address='%s')" % (ctx.excel_item_id, enc(ctx.excel_sheet), a1),
            headers = {"Authorization": secret("MS_GRAPH_TOKEN", prefix = "Bearer ")},
        ),
        "gmail": http_request(method = HttpMethod.POST, url = GMAIL_SEND, body = mime(ctx), timeout_ms = 30000,
                              headers = google | {"Content-Type": "message/rfc822"}),
    }
    return [batch_item(id = k, spec = specs[k]) for k in SINKS if k not in ctx.delivered]

def exported(ctx: Ctx, ev: dict) -> Ctx:
    delivered, pend, reasons, retryable = list(ctx.delivered), [], [], True
    for r in ev["output"]["results"]:
        out = r["output"] if r["ok"] else None
        st = out["status"] if out else 0
        if out and out["ok"]:
            delivered.append(r["id"])
            continue
        pend.append(r["id"])
        reasons.append(r["id"] + ("_%d" % st if out else "_ambiguous" if r["id"] == "gmail" else "_transport"))
        # Gmail send is not idempotent: only an explicit throttle/unavailable response is safe to resend.
        retryable = retryable and (st in (429, 503) if r["id"] == "gmail" else out == None or st in (408, 429) or st >= 500)
    retry = pend and retryable and ctx.export_attempt + 1 < ctx.max_export_attempts
    return update(ctx, delivered = delivered, pending_sinks = pend, error = ", ".join(reasons),
                  phase = "export" if retry else "reconcile")

def commit_failed(ctx: Ctx, ev: dict) -> Ctx:
    out = ev.get("output")
    return update(ctx, pending_sinks = [], error = "commit_%d" % out["status"] if out else "commit_transport: " + str(ev.get("error", "")))

def all_delivered(ctx: Ctx) -> bool:
    return all([k in ctx.delivered for k in SINKS])

# ── HTTP helpers ────────────────────────────────────────────────────────────

def enc(a1: str) -> str:
    return a1.replace("%", "%25").replace(" ", "%20").replace("!", "%21").replace(":", "%3A").replace("'", "%27")

def sheets(ctx: Ctx, method, path: str, body = None):
    return http_request(method = method, url = SHEETS + ctx.spreadsheet_id + path, json = body, timeout_ms = 30000,
                        headers = {"Authorization": secret("GOOGLE_OAUTH_TOKEN", prefix = "Bearer ")})

def not_ok(_ctx: Ctx, ev: dict) -> bool:
    return not ev["output"]["ok"]

def http_error(label: str):
    def save_http_error(ctx: Ctx, ev: dict) -> Ctx:
        return update(ctx, error = "%s HTTP %d: %s" % (label, ev["output"]["status"], json.encode(ev["output"]["body"])[:500]))
    return save_http_error

def capture_error(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, error = str(ev.get("error", "unknown error")))

chart: StateChart = build_chart()
