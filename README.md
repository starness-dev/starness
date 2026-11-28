# Starness

[![CI](https://github.com/starness-dev/starness/actions/workflows/ci.yml/badge.svg)](https://github.com/starness-dev/starness/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/starness-dev/starness)](https://github.com/starness-dev/starness/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

**A typed DSL for deterministic AI workflows, agents, and harnesses, written in Rust.**

Declare AI workflows in <a href="https://starlark-lang.org/" target="_blank" rel="noopener noreferrer">Starlark</a> (a battle-tested subset of Python backed by Google and Meta), using LLMs, Decision Models, Agent Client Protocol (ACP), and MCP, with built-in support for HTTP, CLI commands, and secrets. Starness files are small, easy to read and reason about — parsed and verified into an immutable, graph-verified hierarchical state machine before it runs.

---

## Basic Example

Every Starness workflow has the same shape: typed context (`record`), a `state_space`, and a `machine` whose transitions are automatically typechecked and graph-verified whenever you `run` or `serve` it (or ahead of time with `starness check`):

```python
load("@starness/decide", "invoke_decision", "is_yes", "jev", "noul", "prob")
load("@starness/llm", "invoke_llm", "llm_text")

TicketEvent = enum("APPROVE", "REJECT")
Ctx = record(
    ticket = field(str, ""),
    reply = field(str, ""),
    error = field(str, ""),
)
S = state_space("triaging", "auto_replying", "awaiting_human", "resolved", "rejected", "failed")

def build_machine() -> StateMachine:
    return machine(
        id = "ticket_triage",
        initial = S.triaging,
        context = Ctx(),
        states = {
            # Step 1: Fast decision model checks whether this ticket is routine enough to auto-answer.
            S.triaging: state(
                invoke = invoke_decision(
                    provider = jev(),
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
                    model = "gpt-6-luna",
                    prompt = lambda ctx: "Draft a concise reply to:\n" + ctx.ticket,
                    on_done = outcome(target = S.resolved, assign = save_reply),
                    on_error = outcome(target = S.failed, assign = save_error),
                ),
            ),
            # Step 2b: Uncertain ticket -> pause until a human sends APPROVE or REJECT.
            S.awaiting_human: state(
                on = [
                    transition(event = TicketEvent.APPROVE, target = S.auto_replying),
                    transition(event = TicketEvent.REJECT, target = S.rejected),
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

chart: StateMachine = build_machine()
```

Starness diagrams are built-in (`starness diagram <file.star>`) — here is the verified diagram for the machine above (see more about [Starness Diagrams](#starness-diagrams) below, or [see more examples](examples/)).

```mermaid
stateDiagram-v2
    [*] --> triaging
    triaging : invoke / decide typesafe (jev-1.14.0)
    auto_replying : invoke / llm gpt-6-luna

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

## Example: Multi-Harness ACP PR Auto-Approval Quorum

Starness supports the Agent Client Protocol (ACP) out of the box, so you can orchestrate coding harnesses (Claude Code, Codex, Antigravity, OpenCode, or any ACP v1 agent) together to build complex workflows. Below, three harnesses review a pull request in parallel, each must submit a typed `Verdict` artifact, and the PR auto-merges if at least 2 of 3 agree it is low-risk — otherwise a PR comment is posted listing the dissenting reasons:

```python
load("@starness/acp", "agy_agent", "artifact", "artifact_tool", "claude_agent", "codex_agent", "invoke_agent")
load("@starness/exec", "invoke_cmd")

# Typed schema each coding harness must submit via turn-scoped MCP before its turn completes
Verdict = record(low_risk = bool, reason = str)

# Immutable workflow context (override pr_number at runtime with --context)
Ctx = record(
    pr_number = field(str, "123"),  # GitHub PR number to review
    approvals = field(int, 0),      # Count of harnesses that voted low_risk = True
    reasons = field(list[str], []), # Dissenting reasons posted to the PR if quorum fails
)

# Only domain states are needed — parallel_state(branches=...) synthesizes each branch lifecycle
S = state_space("reviewing", "merging", "commenting", "merged", "needs_human", "failed")

# `required = True` guarantees invoke_agent routes to `on_error` if a harness exits without calling
# `submit_verdict`, so `artifact(ev, ...)` in `on_done` is always present and schema-validated.
verdict_tool = artifact_tool(
    "submit_verdict",
    description = "Record low_risk boolean and reason",
    schema = Verdict,
    required = True,
)

def build_machine() -> StateMachine:
    return machine(
        id = "pr_auto_merge",
        initial = S.reviewing,
        context = Ctx(),
        states = {
            # Fan out all 3 coding harnesses concurrently; `on_done` fires once every branch finishes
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
        # Omitting `on_error` completes the branch without incrementing `approvals`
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

chart: StateMachine = build_machine()
```

---

## Get Started

Install the `starness` CLI and the built-in Agent Skill so your coding agent (Antigravity, Claude Code, Codex, Cursor, etc.) can author, diagram, and run Starness workflows out of the box:

```bash
# 1. Install the starness CLI (Homebrew, shell installer, or from source)
brew install starness-dev/tap/starness
# or: curl -fsSL https://github.com/starness-dev/starness/releases/latest/download/install.sh | sh
# or: cargo install --path bins/starness-cli

# 2. Install the Starness Agent Skill (skills/starness/SKILL.md)
npx skills add starness-dev/starness
```

Or copy the skill directly from this repo:

```bash
# Antigravity (global)
cp -r skills/starness ~/.gemini/antigravity/skills/starness

# Claude Code (global)
cp -r skills/starness ~/.claude/skills/starness

# Project-local (.agents/skills)
cp -r skills/starness .agents/skills/starness
```

*(If running from a local clone without installing, substitute `cargo run -p starness-cli --` for `starness`.)*

---

## Starness Diagrams

`starness diagram <file.star>` renders any verified state machine directly as a Mermaid `stateDiagram-v2` — including parallel regions (`--`), named guards (`[has_quorum]`), reducers (`assign record_verdict`), and invoked services:

```mermaid
stateDiagram-v2
    [*] --> reviewing
    state reviewing {
        [*] --> claude
        state claude {
            [*] --> claude_run
            claude_run : invoke / acp claude (claude)
        }
        --
        [*] --> codex
        state codex {
            [*] --> codex_run
            codex_run : invoke / acp codex (codex)
        }
        --
        [*] --> agy
        state agy {
            [*] --> agy_run
            agy_run : invoke / acp agy (agy)
        }
    }
    merging : invoke / exec
    commenting : invoke / exec

    claude_run --> claude_done : done.invoke.claude / assign record_verdict
    claude_run --> claude_done : error.invoke.claude
    claude_done --> [*]
    codex_run --> codex_done : done.invoke.codex / assign record_verdict
    codex_run --> codex_done : error.invoke.codex
    codex_done --> [*]
    agy_run --> agy_done : done.invoke.agy / assign record_verdict
    agy_run --> agy_done : error.invoke.agy
    agy_done --> [*]
    reviewing --> merging : onDone [has_quorum]
    reviewing --> commenting : onDone
    merging --> merged : done.invoke.exec
    merging --> failed : error.invoke.exec
    commenting --> needs_human : done.invoke.exec
    commenting --> failed : error.invoke.exec
    merged --> [*]
    needs_human --> [*]
    failed --> [*]
```

---

## Why Starness?

- **Easy yet powerful way to declare and share AI-powered workflows using decision models, LLMs, and ACP** — Hierarchical state machines with an API small enough for both humans and agents to grok quickly, while supporting complex multi-step and parallel workflow shapes.
- **Zero-compile, modular, and easy to share** — Start with a single readable `.star` (Starlark) file, or split shared types, guards, and models across multiple `.star` files with `load(...)`. No build step, easy to diff in Git, share with a teammate, or drop into `starness serve`.
- **Automatic static typechecking & graph verification** — Every `run` and `serve` automatically typechecks and verifies the machine before execution (catching typos in state names, dangling targets, wrong `record(...)` / `enum(...)` field types, and `secret(...)` values accidentally stored in persisted `context`), or run `starness check` ahead of time.
- **Mix decision models, LLMs, and ACP** — Combine decision models, direct LLM calls, coding harnesses via Agent Client Protocol (ACP), MCP servers, HTTP APIs, and CLI commands without writing or compiling Rust.
- **Easy-to-prototype TUI & Web UIs outside the workflow** — Keep `.star` workflows 100% headless while declaring optional `*.ui.json` views for the built-in Ratatui TUI (`starness run -i --ui`) and embedded Web Studio (`starness serve --ui`), or plug in your own custom UI over the HTTP + SSE API.

---

## Hierarchical State Machine Features

Starness gives you structured control flow primitives that keep complex agent workflows predictable and visualizable:

- **Nested states (`compound_state`)** — Group related steps under a parent state (for example, `working { thinking <-> acting }`). A single `INTERRUPT` or `CANCEL` transition on `working` handles cancellation across every child state without repeating transitions.
- **Concurrent branches (`parallel_state`)** — Run multiple independent regions at the same time (such as multi-harness PR reviews or simultaneous smoke + security checks). Pass single-invoke branches concisely via `branches = { ... }` or full multi-step regions via `states = { ... }`; `on_done` fires automatically once every region completes.
- **Pause & resume (`shallow_history` / `deep_history`)** — Temporarily leave a multi-step flow (e.g., `PAUSE` during a deployment rollout) and transition back to a history node to resume in the exact substate you left off.
- **Timers & exponential backoff (`after`)** — Schedule fixed delays (`after(delay = 5000, ...)`) or dynamic context-driven delays (`after(delay = lambda ctx: 500 * (2 ** ctx.attempts), ...)`) for polling, timeouts, and retries. Timers cancel automatically if another event transitions the state first.
- **Automatic cancellation on state exit** — Every `invoke` (subprocesses, HTTP calls, streaming LLMs, and ACP agents) is bound to the lifetime of its state. Exiting or interrupting a state tears down in-flight work cleanly.
- **Guarded transitions & immutable reducers** — Express branching logic with typed `record(...)` context, `enum(...)` events, `update(ctx, ...)` shallow copies, `always` transitions, `internal_transition`, and `forbid`.

> Shoutout to [David K Piano](https://x.com/DavidKPiano) (creator of XState), who introduced me to statecharts. Starness's runtime is powered by [`xstate-statemachine`](https://github.com/basiltt/xstate-statemachine-rs), a Rust implementation of XState v5 / SCXML statecharts.

---

## Built-in, Powerful Capabilities

| Category | Module | Key Primitives | Use when you need… |
| :--- | :--- | :--- | :--- |
| **Decision Models** | `@starness/decide` | `noul`, `choice`, `score`, `jev`, `invoke_decision`, `is_yes`, `selected`, `prob` | Fast yes/no, enum choice, and scored routing with calibrated probabilities and human fallback |
| **LLMs & Tools** | `@starness/llm` | `llm_model`, `invoke_llm`, `LlmMessage`, `user_msg`, `assistant_msg`, `tool_def`, `tool_result`, `attachments_from`, `llm_structured` | Single-shot or multi-turn chat, native tool calling, structured `Record` extraction, file/image attachments, and prompt caching across providers |
| **ACP / Coding Harnesses** | `@starness/acp` | `acp_agent`, `agy_agent`, `claude_agent`, `codex_agent`, `invoke_agent`, `artifact_tool`, `read_tool` | Delegate multi-turn coding tasks to any ACP v1 coding harness with turn-scoped MCP read/artifact tools (or expose a workflow via `starness acp`) |
| **MCP** | `@starness/mcp` | `mcp_stdio_server`, `mcp_http_server`, `invoke_mcp` | Call tools on local (`stdio`) or remote (Streamable HTTP) MCP servers directly |
| **HTTP** | `@starness/http` | `http_request`, `invoke_http`, `HttpMethod` | Call REST/JSON APIs, webhooks, health checks, and internal services |
| **CLI** | `@starness/exec` | `exec_spec`, `invoke_cmd` | Run shell commands, builds, test suites, or CLIs with automatic cancellation on state exit |
| **External UI View-Sheets** | `*.ui.json` (`--ui`) | `views`, `tag_views`, `$state` bindings | Keep `.star` workflows 100% headless while attaching optional `json-render` UIs to Web Studio (`/ui`) and Ratatui TUI (`starness run -i --ui`), verified automatically on run/serve |
| **Secrets** | `@starness/secrets` | `secret`, `SecretSource` (`env`, `file`, `keychain`) | Load API keys and tokens from env vars, files, or the OS keychain with automatic `<secret:NAME>` redaction in traces and errors |

---

## Built-in AI Module Examples

### 1. Decision Models (`@starness/decide`) — Calibrated Routing & Human Fallback

Ask structured yes/no (`noul`), enum (`choice`), and rated (`score`) questions, then gate autonomous actions on probability thresholds:

```python
# Typed enum of allowed routing targets — enforced by the decision model and static typechecker
Team = enum("BILLING", "TECHNICAL", "SECURITY")

invoke_decision(
    provider = jev(),
    # Evidence dict passed to the decision model (evaluated lazily from current `ctx`)
    evidence = lambda ctx: {"subject": ctx.subject, "body": ctx.body},
    questions = {
        # Binary predicate (`noul`): returns calibrated probability + `is_yes(ev, "refund")`
        "refund": noul("Is the customer asking for a refund?", threshold = 0.85),
        # Multi-class `choice` over `Team` (`optional = True` lets the model refuse if unsure)
        "team": choice("Which team owns this ticket?", options = {
            Team.BILLING: "Invoices and refunds",
            Team.TECHNICAL: "Bugs and outages",
            Team.SECURITY: "Account takeover or vulnerabilities",
        }, optional = True),
        # Ordinal `score` across named urgency levels
        "urgency": score("How urgent is this?", levels = ["routine", "today", "urgent", "critical"]),
    },
    on_done = [
        # Only auto-refund when both the refund predicate and team probability pass our confidence bar
        outcome(target = S.auto_refund, guard = lambda _c, ev: is_yes(ev, "refund") and prob(ev, "team") >= 0.8),
        # Otherwise fail safe by pausing for a human reviewer
        outcome(target = S.awaiting_human),
    ],
)
```

### 2. LLMs & Native Tool Loops (`@starness/llm`) — Structured Records or Multi-Turn Harnesses

Extract typed Starlark `Record`s in a single call (`schema = MyRecord`), or build a custom multi-turn tool-using agent where `assistant_msg(ev)` preserves tool calls, reasoning blocks, and thought signatures across turns:

```python
# Typed Starlark `record` automatically compiled into a JSON Schema for the `bash` tool
BashArgs = record(command = str)

invoke_llm(
    model = "gpt-6-luna",
    system = "You are a pragmatic coding assistant.",
    # Cache the system prompt across turns on supported providers (Anthropic, OpenAI, Gemini)
    system_cache = CachePolicy.ephemeral,
    # Pass typed `list[LlmMessage]` history from immutable context
    messages = lambda ctx: ctx.messages,
    tools = [tool_def("bash", description = "Run a shell command", schema = BashArgs)],
    on_done = [
        # Branch 1: model requested one or more tool calls -> save turn & transition to tool execution
        outcome(
            target = S.acting,
            guard = lambda _ctx, ev: has_tool_calls(ev),
            assign = lambda ctx, ev: update(
                ctx,
                # `assistant_msg(ev)` round-trips tool calls + reasoning blocks losslessly
                messages = ctx.messages + [assistant_msg(ev)],
                # `llm_tool_call(ev)` returns a typed `ToolCall(id, name, args)` record
                pending_call = llm_tool_call(ev),
            ),
        ),
        # Branch 2: final text answer -> append assistant turn and wait for the next user prompt
        outcome(
            target = S.gather_input,
            assign = lambda ctx, ev: update(ctx, messages = ctx.messages + [assistant_msg(ev)]),
        ),
    ],
)
```

### 3. Make Coding Harnesses Collaborate (`@starness/acp`) — Any ACP Harness

Orchestrate **any ACP v1 coding harness** (Claude Code, Codex, Antigravity, OpenCode, or another `starness acp` workflow) and connect different harnesses together with **structured, schema-validated handoffs** via turn-scoped MCP tools (`read_tool` / `artifact_tool`):

```python
# Typed contract the harness must submit via MCP before its turn is allowed to succeed
Plan = record(summary = str, files = list[str])

invoke_agent(
    # Swap freely between `claude_agent`, `codex_agent`, `agy_agent`, or any `acp_agent(...)`
    agent = claude_agent(id = "planner"),
    prompt = lambda ctx: "Plan the fix for: " + ctx.task,
    tools = [
        # Injects a turn-scoped MCP tool validated against `Plan`; `required = True` routes missing calls to `on_error`
        artifact_tool("submit_plan", description = "Submit implementation plan", schema = Plan, required = True),
    ],
    on_done = outcome(
        target = S.implementing,
        # Extract the validated `Plan` record cleanly to hand off to the next harness
        assign = lambda ctx, ev: update(ctx, plan_summary = artifact(ev, "submit_plan", Plan).summary),
    ),
)
```

---

## Quickstart

### 1. Run interactively in the TUI (`starness run -i`)

```bash
# Store your API key once in the OS Keychain (or export OPENAI_API_KEY="sk-...")
starness secrets set OPENAI_API_KEY

# Launch the interactive Ratatui TUI (supports live streaming, Markdown, and drag-and-drop files)
starness run -i examples/01_chat_harness.star --ui examples/01_chat_harness.ui.json
```

### 2. Optional: check and diagram without running

Every `run` and `serve` automatically typechecks and verifies your machine, or you can validate and visualize ahead of time without executing anything:

```bash
# Statically typecheck and graph-verify every example (no I/O)
starness check examples/*.star

# Render a Mermaid stateDiagram-v2 graph
starness diagram examples/02_coding_harness.star
```

### 3. Host durable multi-instance workflows & Web Studio (`starness serve`)

```bash
# Serve a workflow with SQLite WAL persistence and the embedded Web Studio at http://127.0.0.1:8080/ui
starness serve examples/01_chat_harness.star --ui examples/01_chat_harness.ui.json --bind 127.0.0.1:8080 --db starness.db
```

Or interact over HTTP + SSE from another terminal:

```bash
# Start an instance (returns InstanceSnapshot with `.id`)
ID=$(curl -s -X POST http://127.0.0.1:8080/machines/chat_harness/instances \
  -H 'content-type: application/json' -d '{}' | jq -r .id)

# Stream live tokens, tool calls, and transitions (SSE)
curl -N http://127.0.0.1:8080/machines/chat_harness/instances/$ID/trace &

# Send an event (non-blocking — transitions immediately and runs invokes asynchronously)
curl -s -X POST http://127.0.0.1:8080/machines/chat_harness/instances/$ID/events \
  -H 'content-type: application/json' \
  -d '{"type":"PROMPT","text":"Explain Harel statecharts in two sentences."}' | jq '{status, active_states}'

# Inspect snapshot once status returns to "waiting"
curl -s http://127.0.0.1:8080/machines/chat_harness/instances/$ID | jq '{status, active_states, context}'
```

### 4. Secrets, ACP server, and Editor LSP

```bash
# Manage secrets in the OS Keychain (macOS Keychain, Windows Credential Manager, Linux Secret Service)
starness secrets set OPENAI_API_KEY
starness secrets check OPENAI_API_KEY

# Expose any workflow as an ACP v1 Agent over stdio (for Zed, Neovim, JetBrains, or parent workflows)
starness acp examples/04_coding_review_acp.star

# Launch the Starness LSP server (real-time typechecking & autocomplete for Starness DSL + @starness/* modules)
starness lsp
```

---

## Examples Gallery

Every example in [`examples/`](examples/) is pure Starlark (no custom Rust required) and passes `starness check examples/*.star`:

| Example | Modules Used | Highlights |
| :--- | :--- | :--- |
| [`examples/01_chat_harness.star`](examples/01_chat_harness.star) + [`.ui.json`](examples/01_chat_harness.ui.json) | `llm`, `secrets`, `--ui` | Minimal multi-turn chat harness with typed `LlmMessage` history, streaming tokens, drag-and-drop file attachments (`attachments_from`), `Esc` interrupt shortcut, and visible error alerts |
| [`examples/02_coding_harness.star`](examples/02_coding_harness.star) + [`.ui.json`](examples/02_coding_harness.ui.json) | `llm`, `decide`, `exec`, `invoke_all`, `secrets`, `--ui` | Multi-turn coding harness with `@starness/decide` probabilistic permission gate (`ALLOW` / `ASK_HUMAN` / `DENY`), bounded-concurrency `invoke_all` bash execution, and human approval UI |
| [`examples/03_coding_harness_mcp.star`](examples/03_coding_harness_mcp.star) + [`.ui.json`](examples/03_coding_harness_mcp.ui.json) | `llm`, `decide`, `exec`, `mcp`, `invoke_all`, `secrets`, `--ui` | Connects a remote Streamable HTTP MCP server (with OAuth 2.1 PKCE keychain auth via `starness auth login`) alongside local `bash` tools in mixed parallel `invoke_all` batches |
| [`examples/04_coding_review_acp.star`](examples/04_coding_review_acp.star) + [`.ui.json`](examples/04_coding_review_acp.ui.json) | `acp`, `exec`, `--ui` | Two-harness ACP pipeline: Harness #1 implements a task, `git diff` runs deterministically, Harness #2 peer-reviews with typed `Finding` + `ReviewVerdict` artifacts, and humans sign off in `DiffReview` |
| [`examples/ui_showcase.star`](examples/ui_showcase.star) + [`.ui.json`](examples/ui_showcase.ui.json) | `--ui` | 5-step catalog showcase exercising all 20 dual-target Web Studio (shadcn AI Elements) & Ratatui TUI widgets (`Conversation`, `PromptInput`, `ToolCall`, `Reasoning`, `TaskList`, `Terminal`, `MarkdownReview`, `DiffReview`, `Table`, and form controls) |

---

## Starlark Language Highlights

<a href="https://starlark-lang.org/" target="_blank" rel="noopener noreferrer">Starlark</a> is the deterministic Python dialect originally created for Google's Bazel and Meta's Buck build systems. It is an ideal foundation for AI workflow definitions because:

- **Familiar syntax, zero surprises**: Looks and reads like typed Python (`def`, `lambda`, list comprehensions, `record(...)`, `enum(...)`), so both developers and LLMs already know it.
- **Deterministic & sandboxed**: Evaluation cannot perform arbitrary filesystem or network I/O at load time — all side effects happen explicitly through Starness `invoke` declarations.
- **Modular via `load(...)`**: Keep small workflows in a single `.star` file, or share reusable `record` schemas, `enum` types, model configs, and guard helpers across files with `load("common.star", ...)`.
- **Ahead-of-time typechecked**: Starness runs static typechecking on every module and top-level DSL call before evaluation, catching structural bugs before it runs.

---

## Built With & Acknowledgements

Starness stands on the shoulders of great open-source projects:

- **[`starlark-rust`](https://github.com/facebook/starlark-rust)** — Starlark evaluator, static typechecker, and LSP foundation.
- **[`xstate-statemachine`](https://github.com/basiltt/xstate-statemachine-rs)** — Rust XState v5 / SCXML statechart engine.
- **[`genai`](https://github.com/jeremychone/rust-genai)** — Provider-neutral Rust LLM client powering `@starness/llm`.
- **[`decision-rs`](https://crates.io/crates/decision-rs)** — Calibrated decision-model client powering `@starness/decide`.
- **[`rmcp`](https://github.com/modelcontextprotocol/rust-sdk)** — Rust Model Context Protocol SDK powering `@starness/mcp` and turn-scoped agent tools.
- **[`ratatui`](https://ratatui.rs/)** & **[`crossterm`](https://github.com/crossterm-rs/crossterm)** — Interactive terminal UI (`starness run -i`).
- **[`tokio`](https://tokio.rs/)**, **[`rusqlite`](https://github.com/rusqlite/rusqlite)**, **[`reqwest`](https://github.com/seanmonstar/reqwest)**, **[`clap`](https://github.com/clap-rs/clap)**, **[`keyring`](https://github.com/open-source-cooperative/keyring-rs)** & **[`secrecy`](https://github.com/iqlusioninc/crates/tree/main/secrecy)** — Async runtime, bundled SQLite persistence, HTTP, CLI, and OS Keychain secret hygiene.
- **[`json-render`](https://github.com/vercel-labs/json-render)**, **[`shadcn/ui`](https://ui.shadcn.com/) + [AI Elements](https://ai-sdk.dev/elements)**, and **[`mermaid`](https://mermaid.js.org/)** — Embedded Web Studio (`/ui`) and live statechart diagrams.

---

## Development Tips

### Rebuilding Embedded Web Studio
Web Studio (`ui/`) uses Vite code-splitting + shadcn AI Elements and embeds `crates/starness-runtime/ui_dist/` into the `starness` binary via `rust-embed`:

```bash
cd ui && npm run build
```

### Avoiding Repeated macOS Keychain Prompts During Local Dev
On macOS, Keychain **"Always Allow"** permissions are bound to a binary's code-signature hash. Because `cargo build` produces an ad-hoc signed binary whose hash changes on every recompile, macOS will re-prompt for Keychain access after each rebuild unless you sign dev builds with a stable local certificate:

1. Open **Keychain Access** → *Certificate Assistant* → *Create a Certificate…*
   - Choose **Self Signed Root** and **Code Signing** (stored in your **login** keychain; e.g. 3650 days validity).
2. Double-click the new certificate under **My Certificates** → expand **Trust** → set **Code Signing** to **Always Trust**.
3. Sign your local dev binary after building (replace `<Cert Name>` with the certificate's Common Name):
   ```bash
   codesign --force --sign "<Cert Name>" --identifier com.starness.cli target/debug/starness
   ```
4. Run `./target/debug/starness serve ...` once and click **Always Allow** — macOS will remember it across all future rebuilds without touching any runtime code or weakening Keychain ACLs.

---

## License

Starness is licensed under the [Apache License, Version 2.0](LICENSE).
