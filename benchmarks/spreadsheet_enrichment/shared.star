"""Shared typed schemas, CSV parser, and deterministic grader for the spreadsheet enrichment benchmark."""

EscalatedInvoice = record(
    invoice_id = str,
    account_id = str,
    company = str,
    tier = str,
    amount_usd = int,
    days_overdue = int,
    ticket_id = str,
    priority = str,
    csm_email = str,
    outreach_note = str,
)

EnrichmentReport = record(
    matched_count = int,
    total_overdue_usd = int,
    items = list[EscalatedInvoice],
    executive_summary = str,
)

VariantResult = record(
    variant = str,
    final_state = str,
    passed = bool,
    score = float,
    total_tokens = int,
    input_tokens = int,
    output_tokens = int,
    metered_cost_usd = float,
    equivalent_cost_usd = float,
    calls = int,
    duration_ms = int,
    grade_notes = str,
)

BenchmarkSummary = record(
    model = str,
    agent = str,
    results = list[VariantResult],
    markdown_table = str,
)

EXPECTED_INVOICE_IDS = [
    "INV-1002",
    "INV-1005",
    "INV-1008",
    "INV-1012",
    "INV-1016",
    "INV-1021",
]
EXPECTED_TOTAL_USD = 49300

TASK_INSTRUCTIONS = """Process the overdue invoices spreadsheet and generate an escalation report:
1. Read the CSV file and filter ONLY rows where:
   - status == "overdue"
   - amount_usd >= 2500
   - days_overdue >= 30
2. For each matching invoice, look up the account record from GET <service_url>/accounts/<account_id>.
3. For each matching invoice, create an escalation ticket via POST <service_url>/escalations with JSON body:
   {"invoice_id": ..., "account_id": ..., "amount_usd": ..., "days_overdue": ...}
4. Draft a concise, tailored 1-2 sentence outreach_note per escalated invoice referencing the account's risk_notes, and a 2-3 sentence executive_summary.
5. Submit the final structured EnrichmentReport with exact matched_count, total_overdue_usd, items, and executive_summary."""

def parse_matching_invoices(csv_text: str) -> list[dict]:
    """Deterministically parse fixtures/invoices.csv and filter overdue rows (>= $2,500 and >= 30 days)."""
    lines = [line.strip() for line in csv_text.splitlines() if line.strip()]
    if len(lines) <= 1:
        return []
    header = [col.strip() for col in lines[0].split(",")]
    matches = []
    for line in lines[1:]:
        parts = [p.strip() for p in line.split(",")]
        if len(parts) != len(header):
            continue
        row = {header[i]: parts[i] for i in range(len(header))}
        amount = int(row.get("amount_usd", "0"))
        days = int(row.get("days_overdue", "0"))
        if row.get("status", "") == "overdue" and amount >= 2500 and days >= 30:
            matches.append({
                "invoice_id": row["invoice_id"],
                "account_id": row["account_id"],
                "amount_usd": amount,
                "days_overdue": days,
                "due_date": row.get("due_date", ""),
            })
    return matches

def grade_enrichment_report(report: EnrichmentReport) -> dict:
    """Deterministically grade an EnrichmentReport against ground truth."""
    checks = 0
    passed_checks = 0
    failures = []

    # 1. Exact matched_count
    checks += 1
    if report.matched_count == len(EXPECTED_INVOICE_IDS):
        passed_checks += 1
    else:
        failures.append("matched_count=" + str(report.matched_count) + " expected=" + str(len(EXPECTED_INVOICE_IDS)))

    # 2. Exact total_overdue_usd
    checks += 1
    if report.total_overdue_usd == EXPECTED_TOTAL_USD:
        passed_checks += 1
    else:
        failures.append("total_overdue_usd=" + str(report.total_overdue_usd) + " expected=" + str(EXPECTED_TOTAL_USD))

    # 3. Exact set of invoice IDs
    checks += 1
    got_ids = sorted([item.invoice_id for item in report.items])
    if got_ids == EXPECTED_INVOICE_IDS:
        passed_checks += 1
    else:
        failures.append("invoice_ids=" + str(got_ids) + " expected=" + str(EXPECTED_INVOICE_IDS))

    # 4. Exact ticket IDs created via service
    checks += 1
    bad_tickets = [
        item.invoice_id
        for item in report.items
        if item.ticket_id != "ESC-" + item.invoice_id or not item.csm_email
    ]
    if len(bad_tickets) == 0 and len(report.items) == len(EXPECTED_INVOICE_IDS):
        passed_checks += 1
    else:
        failures.append("invalid_tickets=" + str(bad_tickets))

    # 5. Non-empty outreach notes & executive summary
    checks += 1
    missing_notes = [item.invoice_id for item in report.items if len(item.outreach_note.strip()) < 10]
    if len(missing_notes) == 0 and len(report.executive_summary.strip()) >= 20:
        passed_checks += 1
    else:
        failures.append("missing_notes=" + str(missing_notes))

    score = float(passed_checks) / float(checks)
    return {
        "passed": passed_checks == checks,
        "score": score,
        "notes": "ok (5/5 checks)" if len(failures) == 0 else "; ".join(failures),
    }
