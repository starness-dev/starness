# Cross-Channel Marketing Performance Report.
# Fetches GA4, Google Ads, and Meta Ads totals for explicit current/prior windows in one bounded fan-out; each source is
# fetched and normalized in isolation (error, empty, or malformed responses mark only that source unavailable). Thin
# evidence (< min_sources usable sources or < min_comparable comparable metrics) skips the decision gate and forces a
# facts-only summary. The deterministic report names unavailable sources and never shows a trend without a valid prior
# period. Delivered by email (SMTPS) and/or Telegram. Setup, secrets, and cron: cross-channel-marketing-report.md.

load("@starness/decide", "invoke_decision", "is_yes", "noul", "prob", "refused")
load("@starness/exec", "exec_spec")
load("@starness/http", "HttpMethod", "http_request")
load("@starness/llm", "invoke_llm", "llm_structured")
load("@starness/secrets", "secret")

# status: ok | missing (request failed) | no_data | malformed | not_configured
SourceResult = record(source = str, status = str, reason = str, current = field(dict[str, float], {}), prior = field(dict[str, float], {}))
MetricRow = record(source = str, metric = str, current = float | None, prior = float | None, delta_pct = float | None, comparable = bool)
Narrative = record(headline = str, findings = list[str], caveats = list[str])

Ctx = record(
    current_start = field(str, ""), current_end = field(str, ""), prior_start = field(str, ""), prior_end = field(str, ""),
    ga4_property_id = field(str, ""), google_ads_customer_id = field(str, ""), meta_ad_account_id = field(str, ""),
    google_ads_login_customer_id = field(str, ""),  # manager account, if accessing through one
    recipient_email = field(str, ""), from_email = field(str, ""), smtp_host = field(str, "smtp.gmail.com"), telegram_chat_id = field(str, ""),
    google_ads_api_version = field(str, "v25"), graph_api_version = field(str, "v25.0"),
    model = field(str, "gpt-6-luna"), decision_model = field(str, "gpt-6-luna"), min_sources = field(int, 2), min_comparable = field(int, 3),  # below either, skip the gate and write facts only
    sources = field(list[SourceResult], []), rows = field(list[MetricRow], []), missing_sources = field(list[str], []),
    narrative_mode = field(str, ""), narrative = field(Narrative | None, None),  # mode: analysis | facts_only
    report_text = field(str, ""), telegram_text = field(str, ""), channels = field(list[str], []), error = field(str, ""),
)

S = state_space("validating", "fetching", "assessing", "writing", "delivering", "delivered", "failed")

LABELS = {"ga4": "Google Analytics 4", "google_ads": "Google Ads", "meta": "Meta Ads"}
METRICS = {"ga4": ["sessions", "totalUsers", "keyEvents", "totalRevenue"], "meta": ["spend", "impressions", "clicks", "purchases"],
           "google_ads": ["impressions", "clicks", "cost", "conversions", "conversions_value"]}
ADS_FIELDS = {"impressions": "impressions", "clicks": "clicks", "cost": "costMicros", "conversions": "conversions", "conversions_value": "conversionsValue"}
GAQL = ("SELECT segments.date, metrics.impressions, metrics.clicks, metrics.cost_micros, metrics.conversions, " +
        "metrics.conversions_value FROM customer WHERE segments.date BETWEEN '%s' AND '%s'")
SCALE = {"cost": 0.000001}  # Google Ads reports cost in micros
SYSTEM = ("You write the summary section of a marketing performance report. All numbers and deltas are precomputed and " +
          "authoritative: never recompute, round differently, or invent figures. Never claim a trend, increase, or decrease for " +
          "anything in incomparable_metrics, and draw no conclusions about missing_sources. In facts_only mode, findings may " +
          "only restate per-source changes from comparable_metrics, with no cross-channel interpretation or recommendations. " +
          "Put data gaps in caveats. Keep the headline under 100 characters.")
NA = "n/a – no valid prior period"
SMTP_SH = 'printf "%s" "$1" | curl -sS --ssl-reqd --crlf --url "smtps://$2:465" --user "$SMTP_USER:$SMTP_PASSWORD" --mail-from "$3" --mail-rcpt "$4" --upload-file -'
TELEGRAM_SH = 'curl -sS --fail-with-body -X POST "https://api.telegram.org/bot$TELEGRAM_BOT_TOKEN/sendMessage" -H "Content-Type: application/json" -d "$1"'

def build_chart() -> StateChart:
    return statechart(
        id = "cross_channel_marketing_report",
        initial = S.validating,
        context = Ctx(),
        states = {
            S.validating: state(always = [
                outcome(target = S.fetching, guard = lambda ctx, _ev: validation_error(ctx) == ""),
                outcome(target = S.failed, assign = lambda ctx, _ev: update(ctx, error = validation_error(ctx))),
            ]),
            S.fetching: state(invoke = invoke_all(
                id = "fetch_sources",
                items = source_items,
                max_concurrency = 3,
                on_done = [
                    outcome(target = S.assessing, guard = enough_evidence, assign = reconcile),
                    outcome(target = S.writing, guard = any_source_ok, assign = lambda ctx, ev: update(reconcile(ctx, ev), narrative_mode = "facts_only")),
                    outcome(target = S.failed, assign = no_sources),
                ],
                on_error = outcome(target = S.failed, assign = capture_error),
            )),
            S.assessing: state(invoke = invoke_decision(
                provider = lambda ctx: ctx.decision_model,
                evidence = lambda ctx: dict(llm_evidence(ctx), sources = [{"source": s.source, "status": s.status, "reason": s.reason} for s in ctx.sources]),
                questions = {"supported": noul(
                    "Do the reconciled, comparable metrics support cross-channel performance conclusions?",
                    yes = "Enough sources and comparable period-over-period metrics exist to draw cross-channel conclusions.",
                    no = "Too many sources are missing or too many metrics lack a valid prior period to conclude anything.",
                    threshold = 0.80,
                )},
                on_done = [
                    outcome(target = S.writing, guard = supported, assign = lambda ctx, _ev: update(ctx, narrative_mode = "analysis")),
                    outcome(target = S.writing, assign = lambda ctx, _ev: update(ctx, narrative_mode = "facts_only")),
                ],
                on_error = outcome(target = S.failed, assign = capture_error),
            )),
            S.writing: state(invoke = invoke_llm(
                model = lambda ctx: ctx.model,
                system = SYSTEM,
                prompt = lambda ctx: "Mode: %s\nCurrent %s..%s vs prior %s..%s\n%s" % (
                    ctx.narrative_mode, ctx.current_start, ctx.current_end, ctx.prior_start, ctx.prior_end, json.encode(llm_evidence(ctx))),
                schema = Narrative,
                on_done = outcome(target = S.delivering, assign = compose),
                on_error = outcome(target = S.failed, assign = capture_error),
            )),
            S.delivering: state(invoke = invoke_all(
                id = "deliver",
                items = delivery_items,
                max_concurrency = 2,
                on_done = [
                    outcome(target = S.delivered, guard = lambda _c, ev: all([channel_error(r) == "" for r in ev["output"]["results"]]),
                            assign = lambda ctx, ev: update(ctx, channels = [r["id"] for r in ev["output"]["results"]])),
                    outcome(target = S.failed, assign = delivery_failed),
                ],
                on_error = outcome(target = S.failed, assign = capture_error),
            )),
            S.delivered: final_state(output = {"status": "delivered"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

def is_date(s: str) -> bool:
    p = s.split("-")
    return len(s) == 10 and len(p) == 3 and all([x.isdigit() for x in p]) and "01" <= p[1] and p[1] <= "12" and "01" <= p[2] and p[2] <= "31"

def validation_error(ctx: Ctx) -> str:
    if not all([is_date(d) for d in [ctx.current_start, ctx.current_end, ctx.prior_start, ctx.prior_end]]):
        return "current_start, current_end, prior_start and prior_end must be YYYY-MM-DD dates"
    if not (ctx.prior_start <= ctx.prior_end and ctx.prior_end < ctx.current_start and ctx.current_start <= ctx.current_end):
        return "windows must not overlap: prior_start <= prior_end < current_start <= current_end"
    if not (ctx.ga4_property_id or ctx.google_ads_customer_id or ctx.meta_ad_account_id):
        return "configure at least one of ga4_property_id, google_ads_customer_id, meta_ad_account_id"
    if "@" not in ctx.recipient_email and not ctx.telegram_chat_id:
        return "configure recipient_email and/or telegram_chat_id"
    if "@" in ctx.recipient_email and "@" not in ctx.from_email:
        return "from_email is required for email delivery (usually the SMTP_USER address)"
    return ""

# Secrets are optional so a partial setup runs: an unset credential fails only its own source or channel with the
# provider's auth error, which the report and ctx.error name.
def source_items(ctx: Ctx) -> list:
    google = {"Authorization": secret("GOOGLE_ACCESS_TOKEN", prefix = "Bearer ", optional = True)}
    ads_id, meta_id, items = ctx.google_ads_customer_id.replace("-", ""), ctx.meta_ad_account_id.replace("act_", ""), []
    if ctx.ga4_property_id:
        ranges = [{"name": "current", "startDate": ctx.current_start, "endDate": ctx.current_end},
                  {"name": "prior", "startDate": ctx.prior_start, "endDate": ctx.prior_end}]
        items.append(batch_item(id = "ga4", spec = http_request(
            method = HttpMethod.POST, url = "https://analyticsdata.googleapis.com/v1beta/properties/%s:runReport" % ctx.ga4_property_id,
            headers = google, json = {"dateRanges": ranges, "metrics": [{"name": m} for m in METRICS["ga4"]]}, timeout_ms = 30000)))
    if ads_id:
        headers = dict(google, **{"developer-token": secret("GOOGLE_ADS_DEVELOPER_TOKEN", optional = True)})
        if ctx.google_ads_login_customer_id:
            headers["login-customer-id"] = ctx.google_ads_login_customer_id.replace("-", "")
        items.append(batch_item(id = "google_ads", spec = http_request(
            method = HttpMethod.POST, url = "https://googleads.googleapis.com/%s/customers/%s/googleAds:search" % (ctx.google_ads_api_version, ads_id),
            headers = headers, json = {"query": GAQL % (ctx.prior_start, ctx.current_end)}, timeout_ms = 30000)))
    if meta_id:
        ranges = json.encode([{"since": ctx.current_start, "until": ctx.current_end}, {"since": ctx.prior_start, "until": ctx.prior_end}])
        items.append(batch_item(id = "meta", spec = http_request(
            method = HttpMethod.GET, url = "https://graph.facebook.com/%s/act_%s/insights?level=account&fields=spend,impressions,clicks,actions&time_ranges=%s" % (
                ctx.graph_api_version, meta_id, ranges),
            headers = {"Authorization": secret("META_ACCESS_TOKEN", prefix = "Bearer ", optional = True)}, timeout_ms = 30000)))
    return items

def dig(v, *path):
    for k in path:
        v = (v[k] if k < len(v) else None) if type(v) == "list" and type(k) == "int" else (v.get(k) if type(v) == "dict" else None)
    return v

def as_list(v) -> list:
    return v if type(v) == "list" else []

def ga4_values(ctx: Ctx, body: dict) -> list | None:
    names, out = [dig(h, "name") for h in as_list(body.get("metricHeaders"))], []
    for r in as_list(body.get("rows")):
        vals = as_list(dig(r, "metricValues"))
        if len(vals) != len(names):
            return None
        out.extend([(dig(r, "dimensionValues", 0, "value"), n, dig(v, "value")) for n, v in zip(names, vals)])
    return out

def ads_values(ctx: Ctx, body: dict) -> list | None:
    out = []
    for r in as_list(body.get("results")):
        d = dig(r, "segments", "date")
        if type(d) != "string" or type(dig(r, "metrics")) != "dict":
            return None
        period = "current" if d >= ctx.current_start else ("prior" if d <= ctx.prior_end else "")
        out.extend([(period, m, r["metrics"].get(api, 0)) for m, api in ADS_FIELDS.items()])  # zero metrics are omitted
    return out

def meta_values(ctx: Ctx, body: dict) -> list | None:
    out = []
    for r in as_list(body.get("data")):
        period = {ctx.current_start: "current", ctx.prior_start: "prior"}.get(dig(r, "date_start"), "")
        out.extend([(period, k, r[k]) for k in ["spend", "impressions", "clicks"] if dig(r, k) != None])
        out.extend([(period, "purchases", dig(a, "value")) for a in as_list(dig(r, "actions")) if dig(a, "action_type") == "purchase"])
    return out

NORMALIZE = {"ga4": ga4_values, "google_ads": ads_values, "meta": meta_values}

def number(v) -> float | None:
    if type(v) in ["int", "float"]:
        return float(v)
    s = v.removeprefix("-").replace(".", "", 1) if type(v) == "string" else ""
    return float(v) if s.isdigit() else None

def first_line(s: str) -> str:
    return s.strip().split("\n")[0][:200]

def source_result(ctx: Ctx, src: str, item: dict | None) -> SourceResult:
    if item == None:
        return SourceResult(source = src, status = "not_configured", reason = "not configured")
    out = item["output"] if type(item["output"]) == "dict" else {}
    body = out.get("body")
    if not item["ok"] or not out.get("ok"):
        reason = dig(body, "error", "message") or item["error"] or "HTTP %s" % out.get("status", "error")
        return SourceResult(source = src, status = "missing", reason = first_line(str(reason)))
    vals = NORMALIZE[src](ctx, body) if type(body) == "dict" else None
    nums = [number(v[2]) for v in vals or []]
    if vals == None or None in nums:
        return SourceResult(source = src, status = "malformed", reason = "unexpected response format")
    periods = {"current": {}, "prior": {}}
    for i, v in enumerate(vals):
        if v[0] in periods:
            periods[v[0]][v[1]] = periods[v[0]].get(v[1], 0.0) + nums[i] * SCALE.get(v[1], 1.0)
    if not periods["current"] and not periods["prior"]:
        return SourceResult(source = src, status = "no_data", reason = "no data returned for either window")
    return SourceResult(source = src, status = "ok", reason = "", current = periods["current"], prior = periods["prior"])

def rnd(x: float) -> float:
    return int(x * 100.0 + (0.5 if x >= 0 else -0.5)) / 100.0

def reconcile(ctx: Ctx, ev: dict) -> Ctx:
    by_id = {r["id"]: r for r in ev["output"]["results"]}
    sources = [source_result(ctx, src, by_id.get(src)) for src in ["ga4", "google_ads", "meta"]]
    rows = []
    for s in [s for s in sources if s.status == "ok"]:
        for m in METRICS[s.source]:
            c, p = s.current.get(m), s.prior.get(m)
            ok = c != None and p != None and p > 0
            rows.append(MetricRow(source = s.source, metric = m, current = c, prior = p, delta_pct = rnd((c - p) / p * 100.0) if ok else None, comparable = ok))
    missing = ["%s: %s" % (LABELS[s.source], s.reason) for s in sources if s.status not in ["ok", "not_configured"]]
    return update(ctx, sources = sources, rows = rows, missing_sources = missing)

def any_source_ok(ctx: Ctx, ev: dict) -> bool:
    return len(reconcile(ctx, ev).rows) > 0

def enough_evidence(ctx: Ctx, ev: dict) -> bool:  # deterministic floor before the probabilistic gate
    c = reconcile(ctx, ev)
    return len({r.source: 1 for r in c.rows}) >= ctx.min_sources and len([r for r in c.rows if r.comparable]) >= ctx.min_comparable

def no_sources(ctx: Ctx, ev: dict) -> Ctx:
    srcs = reconcile(ctx, ev).sources
    return update(ctx, sources = srcs, error = "No source returned data: " + "; ".join(["%s: %s" % (LABELS[s.source], s.reason) for s in srcs]))

def llm_evidence(ctx: Ctx) -> dict:
    return {"comparable_metrics": [{"source": LABELS[r.source], "metric": r.metric, "current": r.current, "prior": r.prior, "delta_pct": r.delta_pct}
                                   for r in ctx.rows if r.comparable],
            "incomparable_metrics": ["%s %s" % (LABELS[r.source], r.metric) for r in ctx.rows if not r.comparable],
            "missing_sources": ctx.missing_sources}

def supported(_ctx: Ctx, ev: dict) -> bool:
    return is_yes(ev, "supported") and not refused(ev, "supported") and prob(ev, "supported") >= 0.80

def fmt(v) -> str:
    return "n/a" if v == None else (str(int(v)) if v == int(v) else str(rnd(v)))

def compose(ctx: Ctx, ev: dict) -> Ctx:
    n = llm_structured(ev, Narrative)
    table = []
    for s in [s for s in ctx.sources if s.status == "ok"]:
        table.append(LABELS[s.source])
        for r in [r for r in ctx.rows if r.source == s.source]:
            delta = ("%s%s%%" % ("+" if r.delta_pct >= 0 else "", r.delta_pct)) if r.comparable else NA
            table.append("- %s: %s vs %s (%s)" % (r.metric, fmt(r.current), fmt(r.prior), delta))
    missing = ["MISSING SOURCES"] + (["- " + m for m in ctx.missing_sources] or ["- none"])
    label = "AI SUMMARY" if ctx.narrative_mode == "analysis" else "AI SUMMARY (facts only: evidence too thin for cross-channel conclusions)"
    ai = [label, n.headline] + ["- " + f for f in n.findings] + (["Caveats:"] + ["- " + c for c in n.caveats] if n.caveats else [])
    head = "Marketing performance %s..%s vs %s..%s" % (ctx.current_start, ctx.current_end, ctx.prior_start, ctx.prior_end)
    report = "\n".join([head, "", "METRICS (current vs prior)"] + table + [""] + missing + [""] + ai) + "\n"
    return update(ctx, narrative = n, report_text = report, telegram_text = report if len(report) <= 4000 else report[:3990] + "\n[…]")

def delivery_items(ctx: Ctx) -> list:
    items = []
    if "@" in ctx.recipient_email:
        msg = "From: %s\nTo: %s\nSubject: Marketing report %s..%s\nMIME-Version: 1.0\nContent-Type: text/plain; charset=utf-8\n\n%s" % (
            ctx.from_email, ctx.recipient_email, ctx.current_start, ctx.current_end, ctx.report_text)
        items.append(batch_item(id = "email", spec = exec_spec(
            cmd = ["sh", "-c", SMTP_SH, "smtp", msg, ctx.smtp_host, ctx.from_email, ctx.recipient_email],
            env = {"SMTP_USER": secret("SMTP_USER", optional = True), "SMTP_PASSWORD": secret("SMTP_PASSWORD", optional = True)}, timeout_ms = 60000)))
    if ctx.telegram_chat_id:
        items.append(batch_item(id = "telegram", spec = exec_spec(
            cmd = ["sh", "-c", TELEGRAM_SH, "telegram", json.encode({"chat_id": ctx.telegram_chat_id, "text": ctx.telegram_text})],
            env = {"TELEGRAM_BOT_TOKEN": secret("TELEGRAM_BOT_TOKEN", optional = True)}, timeout_ms = 30000, check = False)))
    return items

def channel_error(r: dict) -> str:
    if not r["ok"]:
        return first_line(r["error"] or "failed")
    if r["id"] != "telegram":
        return ""
    out = r["output"]
    body = json.decode(out["stdout"]) if out["stdout"].startswith("{") else {}
    return "" if out["code"] == 0 and body.get("ok") == True else str(body.get("description") or first_line(out["stderr"]) or "exit %d" % out["code"])

def delivery_failed(ctx: Ctx, ev: dict) -> Ctx:
    res = ev["output"]["results"]
    return update(ctx, channels = [r["id"] for r in res if channel_error(r) == ""],
                  error = "Delivery failed (" + "; ".join(["%s: %s" % (r["id"], channel_error(r) or "sent") for r in res]) + ")")

def capture_error(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, error = str(ev.get("error", "unknown error")))

chart: StateChart = build_chart()
