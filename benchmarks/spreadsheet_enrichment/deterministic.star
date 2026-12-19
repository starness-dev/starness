"""Tier 3 (Deterministic Statechart): Extract CSV, look up accounts, create escalations at 0 tokens;
call the LLM exactly once for scoped outreach notes & executive summary."""

load("@starness/exec", "exec_result", "invoke_cmd")
load("@starness/http", "http_request")
load("@starness/llm", "invoke_llm", "llm_structured")
load(
    "shared.star",
    "EnrichmentReport",
    "EscalatedInvoice",
    "parse_matching_invoices",
)

OutreachItem = record(
    invoice_id = str,
    outreach_note = str,
)

DraftNotes = record(
    executive_summary = str,
    notes = list[OutreachItem],
)

DetCtx = record(
    csv_path = field(str, "benchmarks/spreadsheet_enrichment/fixtures/invoices.csv"),
    service_url = field(str, "http://127.0.0.1:18765"),
    model = field(str, "claude-haiku-5-5"),
    matches = field(list[dict], []),
    accounts = field(dict[str, dict], {}),
    tickets = field(dict[str, dict], {}),
    executive_summary = field(str, ""),
    outreach_by_invoice = field(dict[str, str], {}),
    error = field(str, ""),
)

S = state_space(
    "read_csv",
    "lookup_accounts",
    "create_escalations",
    "draft_notes",
    "done",
    "failed",
)

def build_chart() -> StateChart:
    return statechart(
        id = "spreadsheet_deterministic",
        description = "Deterministic Starness statechart: 0 tokens for CSV filtering, parallel HTTP lookups, and escalations; 1 scoped LLM call for outreach drafting.",
        initial = S.read_csv,
        context = DetCtx(),
        states = {
            S.read_csv: state(
                invoke = invoke_cmd(
                    id = "read_invoices_csv",
                    cmd = lambda ctx: ["cat", ctx.csv_path],
                    on_done = outcome(target = S.lookup_accounts, assign = store_matches),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.lookup_accounts: state(
                invoke = invoke_all(
                    id = "lookup_accounts_batch",
                    items = build_account_requests,
                    max_concurrency = 6,
                    on_done = outcome(target = S.create_escalations, assign = store_accounts),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.create_escalations: state(
                invoke = invoke_all(
                    id = "create_escalations_batch",
                    items = build_escalation_requests,
                    max_concurrency = 6,
                    on_done = outcome(target = S.draft_notes, assign = store_tickets),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.draft_notes: state(
                invoke = invoke_llm(
                    id = "draft_outreach_notes",
                    model = lambda ctx: ctx.model,
                    system = "You are a concise revenue operations analyst. Return structured outreach notes and an executive summary for the provided escalated invoices.",
                    prompt = build_draft_prompt,
                    schema = DraftNotes,
                    on_done = outcome(target = S.done, assign = store_draft_notes),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.done: final_state(output = build_final_report, output_type = EnrichmentReport),
            S.failed: final_state(output = build_empty_report, output_type = EnrichmentReport),
        },
    )

def store_matches(ctx: DetCtx, ev: dict) -> DetCtx:
    res = exec_result(ev)
    return update(ctx, matches = parse_matching_invoices(res.stdout))

def build_account_requests(ctx: DetCtx) -> list[dict]:
    seen = {}
    items = []
    for row in ctx.matches:
        acc_id = str(row["account_id"])
        if acc_id in seen:
            continue
        seen[acc_id] = True
        items.append(
            batch_item(
                id = acc_id,
                spec = http_request(
                    url = ctx.service_url + "/accounts/" + acc_id,
                    method = "GET",
                ),
            ),
        )
    return items

def _extract_http_body(item: dict) -> dict:
    out = item.get("output")
    if type(out) != "dict":
        return {}
    body = out.get("body")
    if type(body) == "dict":
        return body
    if type(body) == "str" and body.strip():
        return json.decode(body)
    j = out.get("json")
    if type(j) == "dict":
        return j
    return out

def store_accounts(ctx: DetCtx, ev: dict) -> DetCtx:
    out = ev.get("output") if "output" in ev else ev
    results = out.get("results", []) if type(out) == "dict" else []
    accounts = {}
    for item in results:
        if item.get("ok"):
            accounts[str(item["id"])] = _extract_http_body(item)
    return update(ctx, accounts = accounts)

def build_escalation_requests(ctx: DetCtx) -> list[dict]:
    items = []
    for row in ctx.matches:
        inv_id = str(row["invoice_id"])
        items.append(
            batch_item(
                id = inv_id,
                spec = http_request(
                    url = ctx.service_url + "/escalations",
                    method = "POST",
                    json = {
                        "invoice_id": inv_id,
                        "account_id": str(row["account_id"]),
                        "amount_usd": int(row["amount_usd"]),
                        "days_overdue": int(row["days_overdue"]),
                    },
                ),
            ),
        )
    return items

def store_tickets(ctx: DetCtx, ev: dict) -> DetCtx:
    out = ev.get("output") if "output" in ev else ev
    results = out.get("results", []) if type(out) == "dict" else []
    tickets = {}
    for item in results:
        if item.get("ok"):
            tickets[str(item["id"])] = _extract_http_body(item)
    return update(ctx, tickets = tickets)

def build_draft_prompt(ctx: DetCtx) -> str:
    enriched = []
    for row in ctx.matches:
        inv_id = str(row["invoice_id"])
        acc = ctx.accounts.get(str(row["account_id"]), {})
        tkt = ctx.tickets.get(inv_id, {})
        enriched.append({
            "invoice_id": inv_id,
            "company": acc.get("company", ""),
            "tier": acc.get("tier", ""),
            "amount_usd": row["amount_usd"],
            "days_overdue": row["days_overdue"],
            "priority": tkt.get("priority", ""),
            "csm_name": acc.get("csm_name", ""),
            "risk_notes": acc.get("risk_notes", ""),
        })
    return (
        "Draft a concise 1-2 sentence outreach_note for each escalated invoice below "
        + "(referencing its risk_notes) and a 2-3 sentence executive_summary.\n\n"
        + json.encode(enriched)
    )

def store_draft_notes(ctx: DetCtx, ev: dict) -> DetCtx:
    draft = llm_structured(ev, DraftNotes)
    by_inv = {item.invoice_id: item.outreach_note for item in draft.notes}
    return update(
        ctx,
        executive_summary = draft.executive_summary,
        outreach_by_invoice = by_inv,
    )

def build_final_report(ctx: DetCtx) -> EnrichmentReport:
    items = []
    total = 0
    for row in ctx.matches:
        inv_id = str(row["invoice_id"])
        acc_id = str(row["account_id"])
        amount = int(row["amount_usd"])
        total += amount
        acc = ctx.accounts.get(acc_id, {})
        tkt = ctx.tickets.get(inv_id, {})
        items.append(
            EscalatedInvoice(
                invoice_id = inv_id,
                account_id = acc_id,
                company = str(acc.get("company", "")),
                tier = str(acc.get("tier", "")),
                amount_usd = amount,
                days_overdue = int(row["days_overdue"]),
                ticket_id = str(tkt.get("ticket_id", "")),
                priority = str(tkt.get("priority", "")),
                csm_email = str(tkt.get("owner", acc.get("csm_email", ""))),
                outreach_note = str(ctx.outreach_by_invoice.get(inv_id, "")),
            ),
        )
    return EnrichmentReport(
        matched_count = len(items),
        total_overdue_usd = total,
        items = items,
        executive_summary = ctx.executive_summary,
    )

def build_empty_report(_ctx: DetCtx) -> EnrichmentReport:
    return EnrichmentReport(
        matched_count = 0,
        total_overdue_usd = 0,
        items = [],
        executive_summary = "",
    )

def save_error(ctx: DetCtx, ev: dict) -> DetCtx:
    return update(ctx, error = str(ev.get("error", "")))

chart: StateChart = build_chart()
