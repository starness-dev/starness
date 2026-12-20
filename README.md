# Starness

[![Docs](https://img.shields.io/badge/docs-starness.dev-7c3aed.svg)](https://starness.dev)
[![CI](https://github.com/starness-dev/starness/actions/workflows/ci.yml/badge.svg)](https://github.com/starness-dev/starness/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/starness-dev/starness)](https://github.com/starness-dev/starness/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

**Code-first, visual state machines for AI agents, harnesses, and workflows.**
*Verified before they run. Visualized by default. Shared as a single file.*

Starness gives you **deterministic control flow** around non-deterministic AI. Declare agents, coding harnesses, and multi-step workflows in [Starlark](https://starlark-lang.org/) (a deterministic, sandboxed subset of Python) using Decision Models, LLMs, Agent Client Protocol (ACP), MCP, HTTP, CLI commands, and secrets — compiled and graph-verified into an immutable statechart before any I/O runs.

**[Read the full documentation at starness.dev →](https://starness.dev)**

---

## Why Starness?

- **Verified before they run** — Every `run` and `serve` statically typechecks your `record` context, validates every state target and graph path, and rejects `secret(...)` values accidentally stored in persisted context.
- **Deterministic offline testing & Harbor-compatible evals** — Author typed test suites with `@starness/test` (`starness test`) for millisecond, \$0 CI verification, and run budgeted live evals with `@starness/eval` (`starness eval`) emitting Harbor-compatible `reward.json` and ATIF `trajectory.json` (`starness run --atif`). Pass `--json` to `check`, `test`, `run`, or `eval` for versioned machine-readable stdout contracts.
- **Visual by default** — Run `starness diagram <file.star>` to render any workflow as a verified Mermaid statechart, or watch live transitions in the built-in Ratatui TUI (`starness run -i --ui`) and embedded Web UI (`starness serve --ui`).
- **Declarative, composable & shareable** — An entire agent, harness, or multi-step workflow fits in a single readable `.star` file with zero compile step, clean Git diffs, multi-file modularity via `load(...)`, and typed vertical sub-statechart composition via `invoke_statechart(...)` (`@starness/statechart`) with automatic cancellation, budget roll-up, and nested tracing.
- **Decision models, LLMs & ACP** — Combine fast calibrated decision models (`@starness/decide`), provider-neutral LLMs & native tool loops (`@starness/llm`), any ACP v1 coding harness (`@starness/acp`), MCP servers, HTTP, and CLI commands in one machine.

---

## Basic Example

Every Starness workflow has the same shape: typed context (`record`), a `state_space`, and a `machine` whose transitions are verified before it runs:

```python
load("@starness/decide", "invoke_decision", "is_yes", "jev", "noul", "prob")
load("@starness/llm", "invoke_llm", "llm_text")

TicketEvent = enum("APPROVE", "REJECT")
Ctx = record(
    model = field(str, "claude-haiku-5-5"),  # Override via --context '{"model":"gpt-6-luna"}'
    ticket = field(str, ""),
    reply = field(str, ""),
    feedback = field(str, ""),
    error = field(str, ""),
)
S = state_space("triaging", "auto_replying", "awaiting_human", "resolved", "rejected", "failed")

def build_chart() -> StateChart:
    return statechart(
        id = "ticket_triage",
        initial = S.triaging,
        context = Ctx(),
        states = {
            # Step 1: Fast decision model checks whether this ticket is routine enough to auto-answer.
            S.triaging: state(
                invoke = invoke_decision(
                    provider = jev(),  # Swap decision providers anytime (e.g., jev(), openai_decision(...))
                    evidence = lambda ctx: {"ticket": ctx.ticket},
                    questions = {"routine": noul("Can this be answered automatically?", threshold = 0.85)},
                    on_done = [
                        outcome(target = S.auto_replying, guard = is_routine),
                        outcome(target = S.awaiting_human),
                    ],
                    on_error = outcome(target = S.awaiting_human),
                ),
            ),
            # Step 2a: High-confidence routine ticket -> draft a reply with an LLM.
            S.auto_replying: state(
                invoke = invoke_llm(
                    model = lambda ctx: ctx.model,
                    prompt = lambda ctx: "Draft a concise reply to:\n" + ctx.ticket,
                    on_done = outcome(target = S.resolved, assign = save_reply),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            # Step 2b: Uncertain ticket -> pause until a human sends APPROVE or REJECT.
            S.awaiting_human: state(
                on = [
                    transition(event = TicketEvent.APPROVE, target = S.auto_replying),
                    transition(
                        event = TicketEvent.REJECT,
                        target = S.rejected,
                        assign = lambda ctx, ev: update(ctx, feedback = str(ev.get("feedback", ""))),
                    ),
                ],
            ),
            S.resolved: final_state(),
            S.rejected: final_state(),
            S.failed: final_state(),
        },
    )

def is_routine(_ctx: Ctx, ev: dict) -> bool:
    return is_yes(ev, "routine") and prob(ev, "routine") >= 0.85

def save_reply(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, reply = llm_text(ev))

def save_error(ctx: Ctx, ev: dict) -> Ctx:
    return update(ctx, error = str(ev.get("error", "")))

chart: StateChart = build_chart()
```

Starness workflows are **statecharts** — state machines with superpowers: nested states (`compound_state`), parallel branches (`parallel_state`), timers (`after`), and pause/resume history (`shallow_history` / `deep_history`). Running `starness diagram <file.star>` renders the verified diagram automatically:

```mermaid
stateDiagram-v2
    [*] --> triaging
    triaging : invoke / decide typesafe (jev-1.14.0)
    auto_replying : invoke / llm

    triaging --> auto_replying : done.invoke.typesafe_decision [is_routine]
    triaging --> awaiting_human : done.invoke.typesafe_decision
    triaging --> awaiting_human : error.invoke.typesafe_decision
    auto_replying --> resolved : done.invoke.llm / assign save_reply
    auto_replying --> failed : error.invoke.llm / assign save_error
    awaiting_human --> auto_replying : APPROVE
    awaiting_human --> rejected : REJECT
    resolved --> [*]
    rejected --> [*]
    failed --> [*]
```

---

## Make Coding Harnesses Collaborate (ACP)

Starness supports the **Agent Client Protocol (ACP)** out of the box, so Claude Code, Codex, Antigravity, OpenCode, or any ACP v1 harness can collaborate through typed, schema-validated MCP handoffs. Below, three harnesses review a pull request in parallel via `parallel_state(branches = ...)`, and the PR auto-merges if at least 2 of 3 agree it is low-risk:

```python
load("@starness/acp", "agy_agent", "artifact", "artifact_tool", "claude_agent", "codex_agent", "invoke_agent")
load("@starness/exec", "invoke_cmd")

Verdict = record(low_risk = bool, reason = str)

Ctx = record(
    pr_number = field(str, "123"),
    approvals = field(int, 0),
    reasons = field(list[str], []),
)

S = state_space("reviewing", "merging", "commenting", "merged", "needs_human", "failed")

verdict_tool = artifact_tool(
    "submit_verdict",
    description = "Record low_risk boolean and reason",
    schema = Verdict,
    required = True,
)

def build_chart() -> StateChart:
    return statechart(
        id = "pr_auto_merge",
        initial = S.reviewing,
        context = Ctx(),
        states = {
            S.reviewing: parallel_state(
                branches = {
                    "claude": reviewer(claude_agent(id = "claude")),
                    "codex": reviewer(codex_agent(id = "codex")),
                    "agy": reviewer(agy_agent(id = "agy")),
                },
                on_done = [
                    outcome(target = S.merging, guard = has_quorum),
                    outcome(target = S.commenting),
                ],
            ),
            S.merging: state(
                invoke = invoke_cmd(
                    cmd = lambda ctx: ["gh", "pr", "merge", ctx.pr_number, "--auto", "--squash"],
                    on_done = S.merged,
                    on_error = S.failed,
                ),
            ),
            S.commenting: state(
                invoke = invoke_cmd(
                    cmd = lambda ctx: [
                        "gh", "pr", "comment", ctx.pr_number, "--body",
                        "Auto-merge skipped:\n- " + "\n- ".join(ctx.reasons or ["Reviewers did not reach quorum."]),
                    ],
                    on_done = S.needs_human,
                    on_error = S.failed,
                ),
            ),
            S.merged: final_state(output = {"status": "merged"}),
            S.needs_human: final_state(output = {"status": "needs_human"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

def reviewer(agent):
    return invoke_agent(
        agent = agent,
        prompt = lambda ctx: "Review PR #" + ctx.pr_number + " and call submit_verdict.",
        tools = [verdict_tool],
        on_done = outcome(assign = record_verdict),
    )

def record_verdict(ctx: Ctx, ev: dict) -> Ctx:
    v = artifact(ev, "submit_verdict", Verdict)
    return update(
        ctx,
        approvals = ctx.approvals + (1 if v.low_risk else 0),
        reasons = ctx.reasons + ([] if v.low_risk else [v.reason]),
    )

def has_quorum(ctx: Ctx, _ev: dict) -> bool:
    return ctx.approvals >= 2

chart: StateChart = build_chart()
```

---

## Get Started

```bash
# 1. Install the starness CLI (Homebrew, shell installer, or Cargo)
brew install starness-dev/tap/starness
# or: curl -fsSL https://starness.dev/install.sh | sh
# or: cargo install --git https://github.com/starness-dev/starness starness-cli

# 2. Optional: install the Starness Agent Skill so your coding agent can author & diagram .star files
npx skills add starness-dev/starness
```

Run your first interactive workflow in the TUI or Web UI:

```bash
# Store your API key once in the OS Keychain (or export OPENAI_API_KEY="sk-...")
starness secrets set OPENAI_API_KEY

# Launch the interactive Ratatui TUI (streaming, Markdown, drag-and-drop file attachments)
starness run -i examples/01_chat_harness.star --ui examples/01_chat_harness.ui.json

# Or serve with SQLite WAL persistence + embedded Web UI at http://127.0.0.1:8080/ui
# Supports pluggable InstanceStore + object_store backends, bearer auth (--auth-token / STARNESS_SERVE_TOKEN),
# strict same-origin CORS default (--cors-origin), and instance-scoped /files attachments.
starness serve examples/01_chat_harness.star --ui examples/01_chat_harness.ui.json --bind 127.0.0.1:8080 --db starness.db

# Run all deterministic offline @starness/test suites (zero API keys required)
starness test examples/

# Discover current LLM & Decisions API models from the local models.dev catalog
starness models list --capability structured_output
starness models list --type decision
```

See the full **[Quickstart](https://starness.dev/getting-started/quickstart/)**, **[Core Language](https://starness.dev/core/statecharts/)**, **[Built-in Modules](https://starness.dev/modules/llm/)**, **[Testing (`@starness/test`)](https://starness.dev/modules/test/)**, and **[CLI & LSP Reference](https://starness.dev/operations/cli-and-lsp/)** on **[starness.dev](https://starness.dev)**.

---

## Examples Gallery

Every example in [`examples/`](examples/) is pure Starlark, passes `starness check examples/*.star`, and ships with a deterministic `@starness/test` suite (`starness test examples/`):

| Example | Modules | Highlights |
| :--- | :--- | :--- |
| [`01_chat_harness.star`](examples/01_chat_harness.star) + [`.ui.json`](examples/01_chat_harness.ui.json) | `llm`, `secrets`, `--ui` | Multi-turn chat harness with typed `LlmMessage` history, streaming tokens, file attachments, and `Esc` interrupt |
| [`02_coding_harness.star`](examples/02_coding_harness.star) + [`.ui.json`](examples/02_coding_harness.ui.json) | `llm`, `decide`, `exec`, `invoke_all`, `--ui` | Coding harness with `@starness/decide` probabilistic permission gate (`ALLOW` / `ASK_HUMAN` / `DENY`) and parallel tool calls |
| [`03_coding_harness_mcp.star`](examples/03_coding_harness_mcp.star) + [`.ui.json`](examples/03_coding_harness_mcp.ui.json) | `llm`, `decide`, `exec`, `mcp`, `invoke_all`, `--ui` | Remote Streamable HTTP MCP server (with OAuth 2.1 PKCE keychain auth) alongside local `bash` tools in mixed `invoke_all` batches |
| [`04_coding_review_acp.star`](examples/04_coding_review_acp.star) + [`.ui.json`](examples/04_coding_review_acp.ui.json) | `acp`, `exec`, `--ui` | Two-harness ACP pipeline: Harness #1 implements, `git diff` runs deterministically, Harness #2 reviews with typed artifacts, human signs off |
| [`05_budget_fallback.star`](examples/05_budget_fallback.star) + [`_eval.star`](examples/05_budget_fallback_eval.star) | `llm`, `budget`, `eval` | Declarative `budget(max_cost_usd=..., warn_at_ratio=0.8, on_exceeded="event")` with a companion `@starness/eval` suite emitting Harbor-compatible `reward.json` + ATIF trajectories |
| [`06_harbor_coding_harness.star`](examples/06_harbor_coding_harness.star) | `llm`, `exec`, `invoke_all`, `budget` | Headless autonomous coding harness for Harbor sandboxed evals (`integrations/harbor`) with ATIF export and graceful 80% budget wrap-up |
| [`07_multi_statechart_orchestrator.star`](examples/07_multi_statechart_orchestrator.star) + [`flows/`](examples/flows/) | `statechart`, `exec`, `budget`, `test` | Vertical multi-statechart orchestrator composing `implement_step.star` → `verify_step.star` with typed `Record` inputs/outputs, rework loops, scoped child budgets, and `stub_statechart` / `real_statechart` tests |
| [`ui_showcase.star`](examples/ui_showcase.star) + [`.ui.json`](examples/ui_showcase.ui.json) | `--ui` | 5-step catalog showcase of all 20 dual-target Web UI (shadcn AI Elements) & Ratatui TUI widgets |

Walkthroughs and diagrams for every example are at **[starness.dev/examples](https://starness.dev/examples/)**.

---

## Cost Reporting & Budgeting

Token and USD cost tracking is **always on** across `@starness/llm`, `@starness/decide`, `@starness/acp`, and nested subcharts — no budget is required to get end-of-run summaries, TUI tickers, `usage_recorded` trace events, or `starness serve` `/usage` reports. Budgets are strictly opt-in via CLI flags (`--max-tokens`, `--max-cost-usd`, `--require-pricing`) or declarative `budget(...)` on `statechart(...)`.

```mermaid
flowchart LR
    Drivers["@starness/llm · @starness/decide · @starness/acp"] --> Tracker["UsageTracker + TraceHub"]
    Pricing["BillingMode -> Provider Cost -> Overrides -> models.dev (24h cache)"] --> Tracker
    Tracker --> Surfaces["CLI summary · TUI ticker · serve /usage · optional budget gate"]
```

Pricing uses a vendored [`models.dev`](https://models.dev) snapshot with automatic daily background cache refresh (`starness pricing status` / `starness pricing update`), explicit `billing = "api" | "subscription" | "local"` separation for ACP agents, and per-model or `~/.config/starness/pricing.json` overrides. See **[Costs, Usage & Budgeting](https://starness.dev/operations/costs-and-budgeting/)** for the full guide.

---

## Built With & Gratitude

Shoutout to [@davidkpiano](https://github.com/davidkpiano) (creator of XState), who introduced me to statecharts, and [@josharian](https://github.com/josharian), who introduced me to Starlark and more. Starness stands on the shoulders of great open-source projects:

- **[`starlark-rust`](https://github.com/facebook/starlark-rust)** — Starlark evaluator, static typechecker, and LSP foundation.
- **[`xstate-statemachine`](https://github.com/basiltt/xstate-statemachine-rs)** — Rust XState v5 / SCXML statechart engine.
- **[`genai`](https://github.com/jeremychone/rust-genai)**, **[`decision-rs`](https://crates.io/crates/decision-rs)**, and **[`rmcp`](https://github.com/modelcontextprotocol/rust-sdk)** — Provider-neutral LLM, calibrated decision model, and MCP clients.
- **[`ratatui`](https://ratatui.rs/)**, **[`json-render`](https://github.com/vercel-labs/json-render)**, **[`shadcn/ui`](https://ui.shadcn.com/) + [AI Elements](https://ai-sdk.dev/elements)**, and **[`mermaid`](https://mermaid.js.org/)** — Dual-target TUI, embedded Web UI, and live diagrams.
- **[`tokio`](https://tokio.rs/)**, **[`rusqlite`](https://github.com/rusqlite/rusqlite)**, **[`reqwest`](https://github.com/seanmonstar/reqwest)**, **[`clap`](https://github.com/clap-rs/clap)**, **[`keyring`](https://github.com/open-source-cooperative/keyring-rs)** & **[`secrecy`](https://github.com/iqlusioninc/crates/tree/main/secrecy)** — Async runtime, SQLite persistence, HTTP, CLI, and OS Keychain secret hygiene.

---

## License

Starness is licensed under the [Apache License, Version 2.0](LICENSE).
