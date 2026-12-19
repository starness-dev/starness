"""Tier 2 (LLM Tool-Calling Loop): Direct invoke_llm ReAct loop where the model drives
control flow across read_csv, lookup_account, create_escalation, and submit_report tools."""

load("@starness/exec", "exec_spec")
load("@starness/http", "http_request")
load(
    "@starness/llm",
    "LlmMessage",
    "ToolCall",
    "assistant_msg",
    "has_tool_calls",
    "invoke_llm",
    "llm_tool_calls",
    "tool_def",
    "tool_result",
    "user_msg",
)
load(
    "shared.star",
    "EnrichmentReport",
    "EscalatedInvoice",
    "TASK_INSTRUCTIONS",
)

ReadCsvArgs = record()

LookupAccountArgs = record(
    account_id = str,
)

CreateEscalationArgs = record(
    invoice_id = str,
    account_id = str,
    amount_usd = int,
    days_overdue = int,
)

READ_CSV_TOOL = tool_def(
    name = "read_csv",
    description = "Read the overdue invoices CSV file and return its full text.",
    schema = ReadCsvArgs,
)

LOOKUP_ACCOUNT_TOOL = tool_def(
    name = "lookup_account",
    description = "Look up an account record by account_id from the CRM service.",
    schema = LookupAccountArgs,
)

CREATE_ESCALATION_TOOL = tool_def(
    name = "create_escalation",
    description = "Create an escalation ticket for a matching overdue invoice.",
    schema = CreateEscalationArgs,
)

SUBMIT_REPORT_TOOL = tool_def(
    name = "submit_report",
    description = "Submit the final EnrichmentReport once all matching invoices are enriched and escalated.",
    schema = EnrichmentReport,
)

LlmAgentCtx = record(
    csv_path = field(str, "benchmarks/spreadsheet_enrichment/fixtures/invoices.csv"),
    service_url = field(str, "http://127.0.0.1:18765"),
    model = field(str, "claude-haiku-5-5"),
    max_turns = field(int, 20),
    turn = field(int, 0),
    messages = field(list[LlmMessage], []),
    pending_calls = field(list[ToolCall], []),
    report_json = field(dict, {}),
    submitted = field(bool, False),
    error = field(str, ""),
)

S = state_space("thinking", "acting", "done", "failed")

def build_chart() -> StateChart:
    return statechart(
        id = "spreadsheet_agent_llm",
        description = "Probabilistic invoke_llm tool-calling loop where the LLM drives control flow across CSV read, account lookup, escalation, and report submission.",
        initial = S.thinking,
        context = LlmAgentCtx(),
        states = {
            S.thinking: state(
                invoke = invoke_llm(
                    id = "llm_agent_turn",
                    model = lambda ctx: ctx.model,
                    system = "You are an autonomous operations agent. Use the provided tools step-by-step to complete the request and finish by calling submit_report.",
                    messages = build_messages,
                    tools = [
                        READ_CSV_TOOL,
                        LOOKUP_ACCOUNT_TOOL,
                        CREATE_ESCALATION_TOOL,
                        SUBMIT_REPORT_TOOL,
                    ],
                    on_done = [
                        outcome(
                            target = S.done,
                            guard = has_submit_report_call,
                            assign = capture_submitted_report,
                        ),
                        outcome(
                            target = S.acting,
                            guard = should_run_tools,
                            assign = record_tool_turn,
                        ),
                        outcome(
                            target = S.failed,
                            assign = mark_incomplete,
                        ),
                    ],
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.acting: state(
                invoke = invoke_all(
                    id = "execute_llm_tools",
                    items = build_tool_batch,
                    max_concurrency = 6,
                    on_done = outcome(target = S.thinking, assign = append_tool_results),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.done: final_state(output = build_final_report, output_type = EnrichmentReport),
            S.failed: final_state(output = build_empty_report, output_type = EnrichmentReport),
        },
    )

def build_messages(ctx: LlmAgentCtx) -> list[LlmMessage]:
    if len(ctx.messages) > 0:
        return ctx.messages
    return [
        user_msg(
            TASK_INSTRUCTIONS
            + "\n\nUse `read_csv`, `lookup_account`, `create_escalation`, and finish by calling `submit_report`.",
        ),
    ]

def _find_submit_call(ev: dict):
    for call in llm_tool_calls(ev):
        if call.name == "submit_report":
            return call
    return None

def has_submit_report_call(_ctx: LlmAgentCtx, ev: dict) -> bool:
    return _find_submit_call(ev) != None

def capture_submitted_report(ctx: LlmAgentCtx, ev: dict) -> LlmAgentCtx:
    call = _find_submit_call(ev)
    args = call.args if call != None and type(call.args) == "dict" else {}
    return update(
        ctx,
        messages = build_messages(ctx) + [assistant_msg(ev)],
        report_json = args,
        submitted = True,
    )

def should_run_tools(ctx: LlmAgentCtx, ev: dict) -> bool:
    return has_tool_calls(ev) and ctx.turn < ctx.max_turns

def record_tool_turn(ctx: LlmAgentCtx, ev: dict) -> LlmAgentCtx:
    return update(
        ctx,
        turn = ctx.turn + 1,
        messages = build_messages(ctx) + [assistant_msg(ev)],
        pending_calls = llm_tool_calls(ev),
    )

def build_tool_batch(ctx: LlmAgentCtx) -> list[dict]:
    items = []
    for call in ctx.pending_calls:
        args = call.args if type(call.args) == "dict" else {}
        if call.name == "read_csv":
            items.append(
                batch_item(
                    id = call.id,
                    spec = exec_spec(cmd = ["cat", ctx.csv_path]),
                ),
            )
        elif call.name == "lookup_account":
            acc_id = str(args.get("account_id", ""))
            items.append(
                batch_item(
                    id = call.id,
                    spec = http_request(
                        url = ctx.service_url + "/accounts/" + acc_id,
                        method = "GET",
                    ),
                ),
            )
        elif call.name == "create_escalation":
            items.append(
                batch_item(
                    id = call.id,
                    spec = http_request(
                        url = ctx.service_url + "/escalations",
                        method = "POST",
                        json = {
                            "invoice_id": str(args.get("invoice_id", "")),
                            "account_id": str(args.get("account_id", "")),
                            "amount_usd": int(args.get("amount_usd", 0)),
                            "days_overdue": int(args.get("days_overdue", 0)),
                        },
                    ),
                ),
            )
    return items

def _format_batch_item(item: dict) -> str:
    if not item.get("ok"):
        return json.encode({"error": str(item.get("error", "tool failed"))})
    out = item.get("output")
    if type(out) != "dict":
        return str(out)
    if "stdout" in out:
        return str(out.get("stdout", ""))
    if "json" in out and out.get("json") != None:
        return json.encode(out.get("json"))
    if "body" in out:
        return str(out.get("body", ""))
    return json.encode(out)

def append_tool_results(ctx: LlmAgentCtx, ev: dict) -> LlmAgentCtx:
    out = ev.get("output") if "output" in ev else ev
    results = out.get("results", []) if type(out) == "dict" else []
    by_id = {str(item["id"]): _format_batch_item(item) for item in results}
    new_msgs = list(ctx.messages)
    for call in ctx.pending_calls:
        content = by_id.get(call.id, json.encode({"error": "unknown tool: " + call.name}))
        new_msgs.append(tool_result(call, content))
    return update(ctx, messages = new_msgs, pending_calls = [])

def build_final_report(ctx: LlmAgentCtx) -> EnrichmentReport:
    raw = ctx.report_json
    raw_items = raw.get("items", []) if type(raw.get("items")) == "list" else []
    items = []
    for it in raw_items:
        if type(it) != "dict":
            continue
        items.append(
            EscalatedInvoice(
                invoice_id = str(it.get("invoice_id", "")),
                account_id = str(it.get("account_id", "")),
                company = str(it.get("company", "")),
                tier = str(it.get("tier", "")),
                amount_usd = int(it.get("amount_usd", 0)),
                days_overdue = int(it.get("days_overdue", 0)),
                ticket_id = str(it.get("ticket_id", "")),
                priority = str(it.get("priority", "")),
                csm_email = str(it.get("csm_email", "")),
                outreach_note = str(it.get("outreach_note", "")),
            ),
        )
    return EnrichmentReport(
        matched_count = int(raw.get("matched_count", 0)),
        total_overdue_usd = int(raw.get("total_overdue_usd", 0)),
        items = items,
        executive_summary = str(raw.get("executive_summary", "")),
    )

def build_empty_report(_ctx: LlmAgentCtx) -> EnrichmentReport:
    return EnrichmentReport(
        matched_count = 0,
        total_overdue_usd = 0,
        items = [],
        executive_summary = "",
    )

def mark_incomplete(ctx: LlmAgentCtx, _ev: dict) -> LlmAgentCtx:
    return update(ctx, error = "agent stopped without calling submit_report")

def save_error(ctx: LlmAgentCtx, ev: dict) -> LlmAgentCtx:
    return update(ctx, error = str(ev.get("error", "")))

chart: StateChart = build_chart()
