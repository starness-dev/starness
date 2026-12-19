"""Benchmark orchestrator: runs deterministic.star, agent_llm.star, and agent_acp.star
in-process via invoke_statechart, measures isolated token/USD spend and latency with
typed statechart_usage(ev) / statechart_duration_ms(ev), grades every output against
ground truth, and prints a side-by-side Markdown comparison table."""

load("@starness/exec", "exec_result", "invoke_cmd")
load(
    "@starness/statechart",
    "StateChartUsage",
    "invoke_statechart",
    "statechart_duration_ms",
    "statechart_final_state",
    "statechart_output",
    "statechart_usage",
)
load("agent_acp.star", "AcpAgentCtx", acp_chart = "chart")
load("agent_llm.star", "LlmAgentCtx", llm_chart = "chart")
load("deterministic.star", "DetCtx", det_chart = "chart")
load(
    "shared.star",
    "BenchmarkSummary",
    "EnrichmentReport",
    "VariantResult",
    "grade_enrichment_report",
)

BenchCtx = record(
    csv_path = field(str, "benchmarks/spreadsheet_enrichment/fixtures/invoices.csv"),
    service_script = field(str, "benchmarks/spreadsheet_enrichment/fixtures/mock_service.py"),
    service_port = field(int, 18765),
    service_url = field(str, "http://127.0.0.1:18765"),
    manage_service = field(bool, True),
    service_pid = field(str, ""),
    model = field(str, "claude-haiku-5-5"),
    agent = field(str, "claude"),
    cwd = field(str, ""),
    include_acp = field(bool, True),
    out_path = field(str, ""),
    results = field(list[VariantResult], []),
    markdown_table = field(str, ""),
    error = field(str, ""),
)

S = state_space(
    "setup",
    "start_service",
    "run_deterministic",
    "run_agent_llm",
    "maybe_run_acp",
    "run_agent_acp",
    "stop_service",
    "emit_report",
    "done",
    "failed",
)

def build_chart() -> StateChart:
    return statechart(
        id = "spreadsheet_enrichment_benchmark",
        description = "Runs the 3-way spreadsheet enrichment benchmark (deterministic statechart vs invoke_llm tool loop vs invoke_agent ACP harness) and compares token spend, cost, latency, and accuracy.",
        initial = S.setup,
        context = BenchCtx(),
        states = {
            S.setup: state(
                always = [
                    outcome(target = S.start_service, guard = lambda ctx, _ev: ctx.manage_service),
                    outcome(target = S.run_deterministic),
                ],
            ),
            S.start_service: state(
                invoke = invoke_cmd(
                    id = "start_mock_service",
                    cmd = build_start_service_cmd,
                    on_done = outcome(target = S.run_deterministic, assign = save_service_pid),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.run_deterministic: state(
                invoke = invoke_statechart(
                    id = "deterministic",
                    chart = det_chart,
                    input = lambda ctx: DetCtx(
                        csv_path = ctx.csv_path,
                        service_url = ctx.service_url,
                        model = ctx.model,
                    ),
                    on_done = outcome(target = S.run_agent_llm, assign = record_deterministic),
                    on_error = outcome(target = S.run_agent_llm, assign = record_deterministic_error),
                ),
            ),
            S.run_agent_llm: state(
                invoke = invoke_statechart(
                    id = "agent_llm",
                    chart = llm_chart,
                    input = lambda ctx: LlmAgentCtx(
                        csv_path = ctx.csv_path,
                        service_url = ctx.service_url,
                        model = ctx.model,
                    ),
                    on_done = outcome(target = S.maybe_run_acp, assign = record_agent_llm),
                    on_error = outcome(target = S.maybe_run_acp, assign = record_agent_llm_error),
                ),
            ),
            S.maybe_run_acp: state(
                always = [
                    outcome(target = S.run_agent_acp, guard = lambda ctx, _ev: ctx.include_acp),
                    outcome(target = S.stop_service, guard = lambda ctx, _ev: ctx.manage_service),
                    outcome(target = S.emit_report, assign = prepare_markdown),
                ],
            ),
            S.run_agent_acp: state(
                invoke = invoke_statechart(
                    id = "agent_acp",
                    chart = acp_chart,
                    input = lambda ctx: AcpAgentCtx(
                        csv_path = ctx.csv_path,
                        service_url = ctx.service_url,
                        agent = ctx.agent,
                        cwd = ctx.cwd,
                    ),
                    on_done = [
                        outcome(target = S.stop_service, guard = lambda ctx, _ev: ctx.manage_service, assign = record_agent_acp),
                        outcome(target = S.emit_report, assign = record_agent_acp_and_render),
                    ],
                    on_error = [
                        outcome(target = S.stop_service, guard = lambda ctx, _ev: ctx.manage_service, assign = record_agent_acp_error),
                        outcome(target = S.emit_report, assign = record_agent_acp_error_and_render),
                    ],
                ),
            ),
            S.stop_service: state(
                invoke = invoke_cmd(
                    id = "stop_mock_service",
                    cmd = build_stop_service_cmd,
                    check = False,
                    on_done = outcome(target = S.emit_report, assign = prepare_markdown),
                    on_error = outcome(target = S.emit_report, assign = prepare_markdown),
                ),
            ),
            S.emit_report: state(
                invoke = invoke_cmd(
                    id = "print_benchmark_table",
                    cmd = build_emit_report_cmd,
                    on_done = outcome(target = S.done),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            S.done: final_state(output = build_summary, output_type = BenchmarkSummary),
            S.failed: final_state(output = build_summary, output_type = BenchmarkSummary),
        },
    )

def build_start_service_cmd(ctx: BenchCtx) -> list[str]:
    port = str(ctx.service_port)
    script = (
        "python3 "
        + ctx.service_script
        + " "
        + port
        + " >/dev/null 2>&1 & "
        + "PID=$!; "
        + "for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do "
        + "curl -fsS "
        + ctx.service_url
        + "/health >/dev/null 2>&1 && echo $PID && exit 0; "
        + "sleep 0.1; "
        + "done; "
        + "kill $PID 2>/dev/null || true; exit 1"
    )
    return ["sh", "-c", script]

def save_service_pid(ctx: BenchCtx, ev: dict) -> BenchCtx:
    return update(ctx, service_pid = exec_result(ev).stdout.strip())

def build_stop_service_cmd(ctx: BenchCtx) -> list[str]:
    if not ctx.service_pid:
        return ["true"]
    return ["sh", "-c", "kill " + ctx.service_pid + " 2>/dev/null || true"]

def _record_variant(ctx: BenchCtx, name: str, ev: dict) -> BenchCtx:
    final_st = statechart_final_state(ev)
    usage: StateChartUsage = statechart_usage(ev)
    duration_ms = statechart_duration_ms(ev)
    report = statechart_output(ev, EnrichmentReport)
    grade = grade_enrichment_report(report) if final_st == "done" else {
        "passed": False,
        "score": 0.0,
        "notes": "child finished in `" + final_st + "`",
    }
    row = VariantResult(
        variant = name,
        final_state = final_st,
        passed = bool(grade["passed"]),
        score = float(grade["score"]),
        total_tokens = usage.totals.tokens.total_tokens,
        input_tokens = usage.totals.tokens.input_tokens,
        output_tokens = usage.totals.tokens.output_tokens,
        metered_cost_usd = usage.totals.metered_cost_usd,
        equivalent_cost_usd = usage.totals.equivalent_cost_usd,
        calls = usage.totals.calls,
        duration_ms = duration_ms,
        grade_notes = str(grade["notes"]),
    )
    return update(ctx, results = ctx.results + [row])

def _record_variant_error(ctx: BenchCtx, name: str, ev: dict) -> BenchCtx:
    row = VariantResult(
        variant = name,
        final_state = "error",
        passed = False,
        score = 0.0,
        total_tokens = 0,
        input_tokens = 0,
        output_tokens = 0,
        metered_cost_usd = 0.0,
        equivalent_cost_usd = 0.0,
        calls = 0,
        duration_ms = 0,
        grade_notes = str(ev.get("error", "child error")),
    )
    return update(ctx, results = ctx.results + [row])

def record_deterministic(ctx: BenchCtx, ev: dict) -> BenchCtx:
    return _record_variant(ctx, "deterministic", ev)

def record_deterministic_error(ctx: BenchCtx, ev: dict) -> BenchCtx:
    return _record_variant_error(ctx, "deterministic", ev)

def record_agent_llm(ctx: BenchCtx, ev: dict) -> BenchCtx:
    return _record_variant(ctx, "agent_llm", ev)

def record_agent_llm_error(ctx: BenchCtx, ev: dict) -> BenchCtx:
    return _record_variant_error(ctx, "agent_llm", ev)

def record_agent_acp(ctx: BenchCtx, ev: dict) -> BenchCtx:
    return _record_variant(ctx, "agent_acp", ev)

def record_agent_acp_and_render(ctx: BenchCtx, ev: dict) -> BenchCtx:
    next_ctx = _record_variant(ctx, "agent_acp", ev)
    return update(next_ctx, markdown_table = render_markdown_table(next_ctx.results))

def record_agent_acp_error(ctx: BenchCtx, ev: dict) -> BenchCtx:
    return _record_variant_error(ctx, "agent_acp", ev)

def record_agent_acp_error_and_render(ctx: BenchCtx, ev: dict) -> BenchCtx:
    next_ctx = _record_variant_error(ctx, "agent_acp", ev)
    return update(next_ctx, markdown_table = render_markdown_table(next_ctx.results))

def _fmt_usd(val: float) -> str:
    scaled = int(val * 10000.0 + 0.5)
    whole = scaled // 10000
    frac = str(scaled % 10000)
    pad = "0" * (4 - len(frac))
    return "$" + str(whole) + "." + pad + frac

def _fmt_ratio(numer: int, denom: int) -> str:
    if denom <= 0 or numer <= 0:
        return "—"
    tenths = int((float(numer) / float(denom)) * 10.0 + 0.5)
    return str(tenths // 10) + "." + str(tenths % 10) + "x"

def render_markdown_table(results: list[VariantResult]) -> str:
    det_tokens = 0
    for r in results:
        if r.variant == "deterministic":
            det_tokens = r.total_tokens

    lines = [
        "| Variant | Pass | Score | Calls | Total Tokens | vs Deterministic | Metered Cost | Duration | Notes |",
        "| :--- | :--- | ---: | ---: | ---: | ---: | ---: | ---: | :--- |",
    ]
    for r in results:
        status = "PASS" if r.passed else "FAIL"
        ratio = "1.0x" if r.variant == "deterministic" else _fmt_ratio(r.total_tokens, det_tokens)
        cost_str = _fmt_usd(r.metered_cost_usd)
        if r.metered_cost_usd == 0.0 and r.equivalent_cost_usd > 0.0:
            cost_str = _fmt_usd(r.equivalent_cost_usd) + " (sub)"
        lines.append(
            "| `"
            + r.variant
            + "` | "
            + status
            + " | "
            + str(int(r.score * 100.0 + 0.5))
            + "% | "
            + str(r.calls)
            + " | "
            + str(r.total_tokens)
            + " | "
            + ratio
            + " | "
            + cost_str
            + " | "
            + str(r.duration_ms)
            + "ms | "
            + r.grade_notes
            + " |",
        )
    return "\n".join(lines)

def prepare_markdown(ctx: BenchCtx, _ev: dict) -> BenchCtx:
    return update(ctx, markdown_table = render_markdown_table(ctx.results))

def build_emit_report_cmd(ctx: BenchCtx) -> list[str]:
    summary_json = json.encode({
        "model": ctx.model,
        "agent": ctx.agent,
        "results": [
            {
                "variant": r.variant,
                "final_state": r.final_state,
                "passed": r.passed,
                "score": r.score,
                "total_tokens": r.total_tokens,
                "input_tokens": r.input_tokens,
                "output_tokens": r.output_tokens,
                "metered_cost_usd": r.metered_cost_usd,
                "equivalent_cost_usd": r.equivalent_cost_usd,
                "calls": r.calls,
                "duration_ms": r.duration_ms,
                "grade_notes": r.grade_notes,
            }
            for r in ctx.results
        ],
    })
    if ctx.out_path:
        return [
            "sh",
            "-c",
            "printf '%s\\n' \"$1\" > \"$2\" && printf '%s\\n' \"$3\"",
            "_",
            summary_json,
            ctx.out_path,
            ctx.markdown_table,
        ]
    return ["printf", "%s\n", ctx.markdown_table]

def build_summary(ctx: BenchCtx) -> BenchmarkSummary:
    return BenchmarkSummary(
        model = ctx.model,
        agent = ctx.agent,
        results = ctx.results,
        markdown_table = ctx.markdown_table,
    )

def save_error(ctx: BenchCtx, ev: dict) -> BenchCtx:
    return update(ctx, error = str(ev.get("error", "")))

chart: StateChart = build_chart()
