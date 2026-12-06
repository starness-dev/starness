# Google Maps prospect queue -> Google Sheets lead list. Setup, sheet layout, and scheduling:
# see maps-place-lead-queue.md.
#
# load_queue -> searching -> appending -> marking -> (backing_off -> searching)* -> done | failed
#
# Each pass searches a batch of pending Queue rows with Places API (New) Text Search (first page only, up to 20
# places per job), appends places not already in Results, then marks each searched row `done` / `error: <status>`.
# 429 / 5xx / transport failures re-query only the affected rows after exponential backoff; rows still failing on
# the last attempt are marked `error: quota_exhausted` (429) or `error: retries_exhausted`.

load("@starness/http", "HttpMethod", "http_request", "invoke_http")
load("@starness/secrets", "secret")

Job = record(row = int, term = str, location = str)
Mark = record(row = int, status = str, detail = field(str, ""))

Ctx = record(
    spreadsheet_id = field(str, ""),
    queue_sheet = field(str, "Queue"),  # rows from A2: term | location | status | updated_at
    results_sheet = field(str, "Results"),  # column A holds place_id
    run_at = field(str, ""),  # timestamp written to Queue column D; defaults to the Sheets response Date header
    batch_size = field(int, 10),
    max_retries = field(int, 3),
    base_delay_ms = field(int, 2000),
    max_delay_ms = field(int, 60000),
    jobs = field(list[Job], []),  # pending jobs not yet searched
    batch = field(list[Job], []),  # jobs in the current search pass
    known_ids = field(list[str], []),
    retry_jobs = field(list[Job], []),
    done_rows = field(list[int], []),
    error_rows = field(list[Mark], []),
    new_rows = field(list[list], []),
    attempt = field(int, 0),
    processed = field(int, 0),
    appended = field(int, 0),
    errored = field(int, 0),
    retried_exhausted = field(int, 0),
    error = field(str, ""),
)

S = state_space("load_queue", "searching", "appending", "marking", "backing_off", "done", "failed")

SHEETS = "https://sheets.googleapis.com/v4/spreadsheets/"
PLACES = "https://places.googleapis.com/v1/places:searchText"
MAX_CONCURRENCY = 4  # parallel Places requests per pass (invoke_all takes a static bound)
FIELD_MASK = ",".join(["places." + f for f in [
    "id", "displayName", "formattedAddress", "nationalPhoneNumber", "websiteUri", "rating", "userRatingCount", "googleMapsUri",
]])

def build_chart() -> StateChart:
    return statechart(
        id = "maps_place_lead_queue",
        initial = S.load_queue,
        context = Ctx(),
        states = {
            S.load_queue: state(
                always = outcome(target = S.failed, guard = bad_config, assign = config_error),
                invoke = invoke_http(
                    request = lambda ctx: sheets(ctx, HttpMethod.GET, "/values:batchGet?ranges=%s!A2:D&ranges=%s!A2:A" % (
                        ctx.queue_sheet, ctx.results_sheet)),
                    on_done = [
                        outcome(target = S.failed, guard = not_ok, assign = http_error("sheets batchGet")),
                        outcome(target = S.done, guard = queue_empty),
                        outcome(target = S.searching, assign = load_jobs),
                    ],
                    on_error = outcome(target = S.failed, assign = capture_error),
                ),
            ),
            S.searching: state(invoke = invoke_all(
                id = "places_batch",
                items = build_place_specs,
                max_concurrency = MAX_CONCURRENCY,
                on_done = outcome(target = S.appending, assign = classify_batch),
                on_error = outcome(target = S.failed, assign = capture_error),
            )),
            S.appending: state(
                always = outcome(target = S.marking, guard = no_new_rows),
                invoke = invoke_http(
                    request = lambda ctx: sheets(ctx, HttpMethod.POST, "/values/%s!A1:append?valueInputOption=RAW&insertDataOption=INSERT_ROWS" %
                                                 ctx.results_sheet, {"values": ctx.new_rows}),
                    on_done = [
                        outcome(target = S.failed, guard = not_ok, assign = http_error("sheets append")),
                        outcome(target = S.marking, assign = record_append),
                    ],
                    on_error = outcome(target = S.failed, assign = capture_error),
                ),
            ),
            S.marking: state(
                # Every searched row is done, errored, or queued for retry; nothing to mark means all are retrying.
                always = outcome(target = S.backing_off, guard = nothing_to_mark),
                invoke = invoke_http(
                    request = lambda ctx: sheets(ctx, HttpMethod.POST, "/values:batchUpdate", {
                        "valueInputOption": "RAW",
                        "data": [mark_range(ctx, m) for m in [Mark(row = r, status = "done") for r in ctx.done_rows] + ctx.error_rows],
                    }),
                    on_done = [
                        outcome(target = S.failed, guard = not_ok, assign = http_error("sheets batchUpdate")),
                        outcome(target = S.backing_off, guard = has_retry_jobs),
                        outcome(target = S.searching, guard = has_more_jobs, assign = next_batch),
                        outcome(target = S.done),
                    ],
                    on_error = outcome(target = S.failed, assign = capture_error),
                ),
            ),
            S.backing_off: state(after = after(
                delay = lambda ctx, _ev: min(ctx.base_delay_ms << ctx.attempt, ctx.max_delay_ms),  # 2s, 4s, 8s ... capped
                target = S.searching,
                assign = retry_batch,
            )),
            # Counts (processed / appended / errored / retried_exhausted) and `error` live in the final context.
            S.done: final_state(output = {"status": "done"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

# ── Config & queue loading ──────────────────────────────────────────────────

def safe_name(s: str, extra: str) -> bool:
    # Names are interpolated into Sheets URLs unescaped, so only letters, digits, and `extra` are allowed.
    for c in extra.elems():
        s = s.replace(c, "")
    return s.isalnum()

def bad_config(ctx: Ctx, _ev) -> bool:
    return not (safe_name(ctx.spreadsheet_id, "-_") and safe_name(ctx.queue_sheet, "_") and safe_name(ctx.results_sheet, "_"))

def config_error(ctx: Ctx, _ev) -> Ctx:
    return update(ctx, error = "spreadsheet_id is required; spreadsheet_id and sheet names must be letters, digits, or _ (- in ids)")

def cell(row: list, i: int) -> str:
    return str(row[i]).strip() if i < len(row) else ""

def value_range(ev: dict, i: int) -> list:
    ranges = (ev["output"]["body"] or {}).get("valueRanges") or []
    return (ranges[i].get("values") or []) if i < len(ranges) else []

def pending_jobs(ev: dict) -> list[Job]:
    return [Job(row = i + 2, term = cell(r, 0), location = cell(r, 1)) for i, r in enumerate(value_range(ev, 0))
            if cell(r, 0) and cell(r, 1) and cell(r, 2).lower() in ("", "pending", "retry")]

def queue_empty(_ctx: Ctx, ev: dict) -> bool:
    return len(pending_jobs(ev)) == 0

def load_jobs(ctx: Ctx, ev: dict) -> Ctx:
    return next_batch(update(ctx, jobs = pending_jobs(ev), known_ids = [cell(r, 0) for r in value_range(ev, 1) if cell(r, 0)],
                             run_at = ctx.run_at or ev["output"]["headers"].get("date", "")), ev)

# ── Places search fan-out ───────────────────────────────────────────────────

def build_place_specs(ctx: Ctx) -> list:
    return [batch_item(id = "row-%d" % j.row, spec = http_request(
        method = HttpMethod.POST,
        url = PLACES,
        headers = {"X-Goog-Api-Key": secret("GOOGLE_MAPS_API_KEY"), "X-Goog-FieldMask": FIELD_MASK},
        json = {"textQuery": j.term + " in " + j.location, "pageSize": 20},
        timeout_ms = 20000,
    )) for j in ctx.batch]

def place_row(p: dict, job: Job) -> list:
    return [p.get("id", ""), (p.get("displayName") or {}).get("text", ""), p.get("formattedAddress", ""),
            p.get("nationalPhoneNumber", ""), p.get("websiteUri", ""), p.get("rating", ""), p.get("userRatingCount", ""),
            p.get("googleMapsUri", ""), job.term + " in " + job.location, job.row]

def api_message(out: dict) -> str:
    err = out["body"].get("error") if type(out["body"]) == "dict" else None
    return err.get("message", "") if type(err) == "dict" else json.encode(out["body"])[:300]

def classify_batch(ctx: Ctx, ev: dict) -> Ctx:
    # Replaces the per-pass lists so a retry pass never re-appends or re-marks earlier successes.
    done, errors, retry, rows, seen = [], [], [], [], list(ctx.known_ids)
    last_try = ctx.attempt >= ctx.max_retries
    for job, res in zip(ctx.batch, ev["output"]["results"]):
        out = res["output"] if res["ok"] else None
        status = out["status"] if out else 0
        transient = out == None or status == 429 or status >= 500
        if transient and not last_try:
            retry.append(job)
        elif transient:
            errors.append(Mark(row = job.row, status = "error: quota_exhausted" if status == 429 else "error: retries_exhausted",
                               detail = api_message(out) if out else str(res.get("error", ""))))
        elif out["ok"]:
            done.append(job.row)
            for p in (out["body"] or {}).get("places") or []:
                if p.get("id") and p["id"] not in seen:
                    seen.append(p["id"])
                    rows.append(place_row(p, job))
        else:
            errors.append(Mark(row = job.row, status = "error: %d" % status, detail = api_message(out)))
    exhausted = len([e for e in errors if e.status.endswith("_exhausted")])
    return update(ctx, done_rows = done, error_rows = errors, retry_jobs = retry, new_rows = rows,
                  processed = ctx.processed + len(done) + len(errors), errored = ctx.errored + len(errors),
                  retried_exhausted = ctx.retried_exhausted + exhausted)

# ── Writing back & routing ──────────────────────────────────────────────────

def sheets(ctx: Ctx, method, path: str, body = None):
    return http_request(method = method, url = SHEETS + ctx.spreadsheet_id + path, json = body, timeout_ms = 20000,
                        headers = {"Authorization": secret("GOOGLE_SHEETS_TOKEN", prefix = "Bearer ")})

def no_new_rows(ctx: Ctx, _ev) -> bool:
    return len(ctx.new_rows) == 0

def record_append(ctx: Ctx, _ev) -> Ctx:
    # Later retry passes dedupe against what this run already wrote.
    return update(ctx, known_ids = ctx.known_ids + [r[0] for r in ctx.new_rows], appended = ctx.appended + len(ctx.new_rows))

def mark_range(ctx: Ctx, m: Mark) -> dict:
    return {"range": "%s!C%d:D%d" % (ctx.queue_sheet, m.row, m.row), "values": [[m.status, ctx.run_at]]}

def nothing_to_mark(ctx: Ctx, _ev) -> bool:
    return len(ctx.done_rows) == 0 and len(ctx.error_rows) == 0

def has_retry_jobs(ctx: Ctx, _ev) -> bool:
    return len(ctx.retry_jobs) > 0

def has_more_jobs(ctx: Ctx, _ev) -> bool:
    return len(ctx.jobs) > 0

def retry_batch(ctx: Ctx, _ev) -> Ctx:
    return update(ctx, attempt = ctx.attempt + 1, batch = ctx.retry_jobs)

def next_batch(ctx: Ctx, _ev) -> Ctx:
    return update(ctx, batch = ctx.jobs[:ctx.batch_size], jobs = ctx.jobs[ctx.batch_size:], attempt = 0,
                  done_rows = [], error_rows = [], retry_jobs = [], new_rows = [])

def not_ok(_ctx: Ctx, ev: dict) -> bool:
    return not ev["output"]["ok"]

def http_error(label: str):
    def save_http_error(ctx: Ctx, ev: dict) -> Ctx:
        return update(ctx, error = "%s HTTP %d: %s" % (label, ev["output"]["status"], json.encode(ev["output"]["body"])[:500]))
    return save_http_error

def capture_error(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, error = str(ev.get("error", "unknown error")))

chart: StateChart = build_chart()
