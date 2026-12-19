# Spreadsheet Enrichment Benchmark (3-Way Token & Accuracy Comparison)

A self-contained, reproducible Starness benchmark that runs the **exact same business workflow** across three orchestration tiers and compares **token spend, USD cost, call count, latency, and accuracy**:

1. **`deterministic.star` (Starness Statechart)** — Deterministic Starlark + `@starness/exec` + parallel `@starness/http` (`invoke_all`) handle CSV filtering, account lookups, and escalation creation at **0 tokens**. Calls `@starness/llm` **once** with `schema = DraftNotes` solely for the scoped outreach notes & executive summary.
2. **`agent_llm.star` (`invoke_llm` ReAct Tool Loop)** — Direct LLM API tool-calling loop (`thinking <-> acting`) handed `read_csv`, `lookup_account`, `create_escalation`, and `submit_report`. Isolates the cost of letting the LLM drive control flow without coding-harness overhead.
3. **`agent_acp.star` (`invoke_agent` ACP Coding Harness)** — Autonomous coding harness (Claude Code, Codex, OpenCode, etc.) handed the CSV path, local service URL, and a `required = True` `submit_report` artifact tool. Shows full coding-harness overhead.
4. **`run_benchmark.star` (Orchestrator)** — Composes all three variants in-process via `invoke_statechart`, collects each child's isolated spend & timing with typed `statechart_usage(ev) -> StateChartUsage` and `statechart_duration_ms(ev)`, grades every output against ground truth, prints a Markdown comparison table, and optionally writes `results.json`.

---

## The Task

Given `fixtures/invoices.csv` (30 customer invoices including boundary traps):
1. Filter **only** rows where `status == "overdue"`, `amount_usd >= 2500`, and `days_overdue >= 30` (exact ground truth: **6 rows** totaling **\$49,300**; boundary traps `INV-1016` at `$2,500 / 30d` must be included, while `INV-1026` at `$2,499 / 60d` and `INV-1027` at `$4,000 / 29d` must be excluded).
2. Look up each matching account via `GET /accounts/<account_id>` on the local zero-dependency mock service (`fixtures/mock_service.py`).
3. Create an escalation ticket via `POST /escalations` for each matching invoice.
4. Draft a tailored 1–2 sentence `outreach_note` per escalated invoice (referencing the account's CRM `risk_notes`) plus a 2–3 sentence `executive_summary`, and emit a schema-validated `EnrichmentReport`.

---

## Measured Results (`gpt-6-luna` + `claude` / `codex`)

Recorded on `2026-12-19` via `run_benchmark.star` (`claude` run saved in `results.json`); every variant passed 5/5 ground-truth checks:

| Variant | Pass | Calls | Total Tokens | vs Deterministic | Cost | Duration |
| :--- | :--- | ---: | ---: | ---: | ---: | ---: |
| `deterministic` (`gpt-6-luna`) | PASS | 1 | **983** (491 in / 492 out) | **1.0x** | **\$0.0003** | **3.9s** |
| `agent_llm` (`gpt-6-luna` loop) | PASS | 3 | **5,449** (4,160 in / 1,289 out) | **5.5x** | **\$0.0011** (3.6x) | **9.1s** (2.4x) |
| `agent_acp` (`claude` / `claude-opus-5-5[1m]`) | PASS | 1 | **136,635** (133,519 in / 3,116 out; 114.6k cached) | **139.0x** | **\$0.2364** (sub equiv, 801x) | **27.5s** (7.1x) |
| `agent_acp` (`codex` reference run) | PASS | 1 | **230,868** (228,973 in / 1,895 out; 199.1k cached) | **204.3x** | subscription | **79.2s** (17.2x) |

---

## Quick Start

### 1. Verify statically & run offline tests (\$0 spent)

```bash
starness check benchmarks/spreadsheet_enrichment/run_benchmark.star \
  benchmarks/spreadsheet_enrichment/run_benchmark_test.star
starness test benchmarks/spreadsheet_enrichment/run_benchmark_test.star
```

### 2. Run the full 3-way benchmark live

`run_benchmark.star` automatically starts and stops `fixtures/mock_service.py` on `127.0.0.1:18765`:

```bash
# Full 3-way comparison (deterministic vs invoke_llm vs invoke_agent)
starness run benchmarks/spreadsheet_enrichment/run_benchmark.star

# Swap model / ACP harness and save machine-readable results.json
starness run benchmarks/spreadsheet_enrichment/run_benchmark.star \
  --context '{"model": "gpt-6-luna", "agent": "codex", "out_path": "benchmarks/spreadsheet_enrichment/results.json"}'

# 2-way comparison (skip ACP if no coding harness is installed)
starness run benchmarks/spreadsheet_enrichment/run_benchmark.star \
  --context '{"include_acp": false}'
```

### 3. Inspect the statechart diagrams

```bash
starness diagram benchmarks/spreadsheet_enrichment/deterministic.star
starness diagram benchmarks/spreadsheet_enrichment/agent_llm.star
starness diagram benchmarks/spreadsheet_enrichment/run_benchmark.star
```

---

## Architecture Comparison

### `deterministic.star` (1 scoped LLM call)

```mermaid
stateDiagram-v2
    [*] --> read_csv
    read_csv : invoke / exec
    lookup_accounts : invoke / batch
    create_escalations : invoke / batch
    draft_notes : invoke / llm

    read_csv --> lookup_accounts : done.invoke.read_invoices_csv / assign store_matches
    lookup_accounts --> create_escalations : done.invoke.lookup_accounts_batch / assign store_accounts
    create_escalations --> draft_notes : done.invoke.create_escalations_batch / assign store_tickets
    draft_notes --> done : done.invoke.draft_outreach_notes / assign store_draft_notes
    done --> [*]
```

### `agent_llm.star` (Probabilistic `thinking <-> acting` loop)

```mermaid
stateDiagram-v2
    [*] --> thinking
    thinking : invoke / llm
    acting : invoke / batch

    thinking --> done : done.invoke.llm_agent_turn [has_submit_report_call] / assign capture_submitted_report
    thinking --> acting : done.invoke.llm_agent_turn [should_run_tools] / assign record_tool_turn
    acting --> thinking : done.invoke.execute_llm_tools / assign append_tool_results
    done --> [*]
```

---

## Files

- `fixtures/invoices.csv` — 30-row invoice spreadsheet with boundary test cases.
- `fixtures/accounts.json` — CRM account metadata & `risk_notes`.
- `fixtures/mock_service.py` — Zero-dependency Python 3 stdlib HTTP server (`GET /health`, `GET /accounts/<id>`, `POST /escalations`).
- `shared.star` — Shared `EnrichmentReport` / `VariantResult` / `BenchmarkSummary` records, pure Starlark CSV parser, and deterministic 5-check grader.
- `deterministic.star` — Tier 3 deterministic statechart.
- `agent_llm.star` — Tier 2 direct `invoke_llm` tool-calling loop.
- `agent_acp.star` — Tier 1 `invoke_agent` ACP coding harness baseline.
- `run_benchmark.star` — In-process orchestrator using `invoke_statechart` + `statechart_usage(ev)` + `statechart_duration_ms(ev)`.
- `run_benchmark_test.star` — Offline `@starness/test` verification suite (\$0 in CI).
