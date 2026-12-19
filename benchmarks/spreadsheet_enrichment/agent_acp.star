"""Tier 1 (ACP Coding Harness): Full autonomous coding agent (Claude Code, Codex, OpenCode, etc.)
handed the CSV path, service URL, and a required typed submit_report artifact tool."""

load("@starness/acp", "agent_spec", "artifact", "artifact_tool", "claude_agent", "invoke_agent")
load("shared.star", "EnrichmentReport", "TASK_INSTRUCTIONS")

AcpAgentCtx = record(
    csv_path = field(str, "benchmarks/spreadsheet_enrichment/fixtures/invoices.csv"),
    service_url = field(str, "http://127.0.0.1:18765"),
    agent = field(str, "claude"),
    cwd = field(str, ""),
    report = field(EnrichmentReport | None, None),
    error = field(str, ""),
)

S = state_space("running_agent", "done", "failed")

REPORT_TOOL = artifact_tool(
    "submit_report",
    description = "Submit the final EnrichmentReport after reading the CSV, looking up accounts, and creating escalation tickets.",
    schema = EnrichmentReport,
    required = True,
)

def build_chart() -> StateChart:
    return statechart(
        id = "spreadsheet_agent_acp",
        description = "Autonomous ACP coding harness baseline: delegates CSV reading, HTTP lookups, escalation calls, and report drafting to a coding agent.",
        initial = S.running_agent,
        context = AcpAgentCtx(),
        states = {
            S.running_agent: state(
                invoke = invoke_agent(
                    id = "acp_enrichment_agent",
                    agent = build_agent_binding,
                    prompt = build_agent_prompt,
                    tools = [REPORT_TOOL],
                    on_done = outcome(target = S.done, assign = save_report),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.done: final_state(output = build_final_report, output_type = EnrichmentReport),
            S.failed: final_state(output = build_empty_report, output_type = EnrichmentReport),
        },
    )

def build_agent_binding(ctx: AcpAgentCtx):
    cwd = ctx.cwd if ctx.cwd else None
    norm = ctx.agent.strip().lower()
    if norm in ["claude", "claude-code"]:
        return claude_agent(
            id = "claude",
            permission_mode = "bypassPermissions",
            cwd = cwd,
        )
    return agent_spec(ctx.agent, read_only = False, cwd = cwd)

def build_agent_prompt(ctx: AcpAgentCtx) -> str:
    return (
        TASK_INSTRUCTIONS
        + "\n\nCSV file path: "
        + ctx.csv_path
        + "\nService base URL: "
        + ctx.service_url
        + "\n\nCall the `submit_report` tool with the completed EnrichmentReport."
    )

def save_report(ctx: AcpAgentCtx, ev: dict) -> AcpAgentCtx:
    return update(ctx, report = artifact(ev, "submit_report", EnrichmentReport))

def build_final_report(ctx: AcpAgentCtx) -> EnrichmentReport:
    if ctx.report != None:
        return ctx.report
    return build_empty_report(ctx)

def build_empty_report(_ctx: AcpAgentCtx) -> EnrichmentReport:
    return EnrichmentReport(
        matched_count = 0,
        total_overdue_usd = 0,
        items = [],
        executive_summary = "",
    )

def save_error(ctx: AcpAgentCtx, ev: dict) -> AcpAgentCtx:
    return update(ctx, error = str(ev.get("error", "")))

chart: StateChart = build_chart()
