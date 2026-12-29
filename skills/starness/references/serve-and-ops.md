# Operating, Hosting & Debugging Starness Workflows

When, why, and how to run workflows via CLI, host them as durable HTTP/SSE services (`starness serve`), expose them as ACP agents, or manage secrets.

---

## 1. Local Execution & Interactive Debugging (`starness run`)

Use `starness run` for one-shot automation, CI jobs, or local interactive sessions:

```bash
# Run to completion and stream lossless JSONL traces to stdout
starness run workflow.star --input '{"repo":"starness-dev/starness"}' --trace -

# Agent-friendly structured output (--json, --json --stream NDJSON milestones, or --format markdown handoff)
starness run workflow.star --input '{"topic":"v0.5"}' --until waiting --json
starness run workflow.star --input '{"topic":"v0.5"}' --format markdown
starness inspect workflow.star --format markdown

# Interactive / human-in-the-loop workflow (events sent line-by-line on stdin; validated against typed event schemas)
starness run examples/02_coding_harness.star --events-stdin --trace session.jsonl

# Validate a statechart and its optional external UI view-sheet
starness check examples/01_chat_harness.star --ui examples/01_chat_harness.ui.json

# Interactive terminal session (optional --ui view-sheet)
starness run -i examples/01_chat_harness.star
starness run -i examples/01_chat_harness.star --ui examples/01_chat_harness.ui.json

# Multi-machine HTTP + SSE daemon + zero-config statechart-native Web UI (/ui)
starness serve examples/01_chat_harness.star --bind 127.0.0.1:8080
# Optional: attach thin *.ui.json overrides for specialized widgets (Conversation, MarkdownReview, DiffReview)
starness serve examples/01_chat_harness.star --ui examples/01_chat_harness.ui.json --bind 127.0.0.1:8080
# Export simplified constellation graph JSON IR from the CLI
starness diagram examples/01_chat_harness.star --format json
```

**Stdin event formats (`--events-stdin`):**
- Bare event name: `APPROVE` or `INTERRUPT`
- JSON event with payload: `{"type":"PROMPT","text":"Check git status with bash"}`
- Test pause helper: `sleep:250` (waits 250ms before dispatching the next line)

**Reading JSONL traces (`--trace -` or `--trace file.jsonl`):**
Every record has a `kind`:
- `started` — Initial active states and context.
- `transition` — `event`, `from`, `to`, `actions`, updated `context`, `status`, `output`, `error`.
- `service_started` / `service_finished` — Lifecycle of an `invoke` (secrets redacted as `<secret:NAME>`).
- `service_progress` — Live asynchronous chunks (`stream`: `agent_text`, `agent_thought`, `tool_call`, `artifact`, `stdout`, `stderr`, `http`, `log`).

---

## 2. Durable Multi-Instance HTTP & SSE Hosting (`starness serve`)

**When & Why:** Use `starness serve` whenever workflows need to:
- Survive restarts or pause for hours/days waiting on human approvals or webhooks (`--db starness.db` uses SQLite WAL persistence and automatically rehydrates waiting/active instances on restart).
- Run many concurrent instances of one or more `.star` machines behind a single HTTP API.
- Stream live progress (LLM tokens, tool calls, state transitions) to a web UI, Slack bot, or CLI over Server-Sent Events (SSE).

```bash
# Serve a single file or an entire directory of .star workflows
starness serve examples/ --bind 127.0.0.1:8080 --db starness.db
```

### Lifecycle & Mental Model
1. **Create an instance** (`POST /statecharts/:statechart/instances`; `/machines/:machine/instances` is kept as a temporary alias): Starts the statechart in its initial state and returns an `InstanceSnapshot`. **The instance ID field is `.id`**.
2. **Subscribe to live trace** (`GET /statecharts/:statechart/instances/:id/trace`): Replays history from the start and streams live SSE events (`text/event-stream`, or pass `?format=jsonl`).
3. **Dispatch events** (`POST /statecharts/:statechart/instances/:id/events`): **Non-blocking!** It applies the synchronous transition (e.g., `gather_input` → `working.thinking`), kicks off any `invoke`s asynchronously in the background, and immediately returns the updated `InstanceSnapshot`.
4. **Inspect current state** (`GET /statecharts/:statechart/instances/:id`): Poll or fetch after an SSE `transition` event to read final `context`, `output`, `accepted_events` (names + payload JSON Schemas), `has_ui_view`, and `status`:
   - `active` — Non-final state with an `invoke` or `after` timer currently running.
   - `waiting` — Non-final quiescent state waiting on an external event (e.g., human approval or next `PROMPT`).
   - `completed` — Reached a top-level `final_state` (`done: true`).
   - `failed` — Terminated with an unhandled runtime error (`error` populated).
   - `cancelled` — Stopped via `DELETE /statecharts/:statechart/instances/:id`.

### Complete `curl` Walkthrough

```bash
# 1. Start an instance (optional: {"id":"pr-42","context":{...},"idempotent":true})
ID=$(curl -s -X POST http://127.0.0.1:8080/statecharts/coding_session_llm/instances \
  -H 'content-type: application/json' -d '{}' | jq -r .id)

# 2. Stream live tokens, tool calls, and transitions over SSE
curl -N http://127.0.0.1:8080/statecharts/coding_session_llm/instances/$ID/trace &

# 3. Send an event (non-blocking)
curl -s -X POST http://127.0.0.1:8080/statecharts/coding_session_llm/instances/$ID/events \
  -H 'content-type: application/json' \
  -d '{"type":"PROMPT","text":"Check git status with bash"}' | jq '{status, active_states}'

# 4. Inspect snapshot once status returns to "waiting" or "completed"
curl -s http://127.0.0.1:8080/statecharts/coding_session_llm/instances/$ID | jq '{status, active_states, accepted_events, context}'

# 5. Cancel first, then optionally purge (requires --allow-purge on server startup)
curl -s -X DELETE "http://127.0.0.1:8080/statecharts/coding_session_llm/instances/$ID"
curl -s -X DELETE "http://127.0.0.1:8080/statecharts/coding_session_llm/instances/$ID?purge=true"
```

### Security & Lifecycle Flags
- `--auth-token <TOKEN>` (`env: STARNESS_SERVE_TOKEN`) — Require `Authorization: Bearer <TOKEN>` on all protected API routes (`/health`, `/`, `/ui`, `/ui/*` stay public). Non-loopback binds fail closed unless `--auth-token` or `--insecure-no-auth` is provided.
- `--cors-origin <ORIGIN>` *(repeatable)* — Allowlist CORS origins (empty by default = same-origin only, no `Access-Control-Allow-Origin: *`).
- `--allow-purge` — Enable `DELETE ...?purge=true` on **terminal** instances (`cancelled`, `completed`, `failed`). Atomically queues blob object keys in `pending_blob_deletes` and drains raw bytes from `<db_stem>.blobs/` (or configured `object_store`).

### Child process isolation
- **Daemon env stripping.** Every `@starness/exec`, `@starness/acp`, and stdio `@starness/mcp` child process drops `STARNESS_SERVE_TOKEN`, `STARNESS_AI_GATEWAY_TOKEN`, `STARNESS_TIMER_CALLBACK_URL`, `STARNESS_SERVE_AUTH_HEADER`, `STARNESS_KEEP_AWAKE_CMD`, `STARNESS_KEEP_AWAKE_ACQUIRE_ARGS`, and `STARNESS_KEEP_AWAKE_RELEASE_ARGS`. The runtime keeps `STARNESS_MCP_BRIDGE_TOKEN` for turn-scoped MCP bridges and scrubs `STARNESS_SERVE_TOKEN` and `STARNESS_AI_GATEWAY_TOKEN` from output and traces.
- **Unix privilege drop.** Set `STARNESS_CHILD_UID` and `STARNESS_CHILD_GID` to unsigned 32-bit integers to run workflow child processes under an unprivileged UID and GID. The runtime applies the GID before the UID and returns an error before spawning if either value is invalid or set on a non-Unix host.

### All HTTP Routes
- `GET /ui` (or `GET /` with `Accept: text/html`) — Embedded statechart-native Web UI (zero-config Layer 1 forms + live streaming + `Mini | Summary | Full` Diagram & Activity Inspector + optional `.ui.json` Layer 2 overrides + bearer token unlock prompt). Single-run deep links use `/ui/#/:statechart/runs/:id`. Set `STARNESS_UI_DIR` to serve a custom local build.
- `GET /health` — Liveness, loaded statecharts, live actor count, DB target (public).
- `GET /trace` — Server-wide SSE / JSONL firehose across all statecharts and instances.
- `GET /statecharts` / `GET /statecharts/:statechart` (includes `input_schema` and `context_schema`) / `GET /statecharts/:statechart/diagram` (`?format=graph` returns `SimplifiedGraph` JSON IR; `/machines/*` kept as temporary alias).
- `POST /statecharts/:statechart/instances` / `GET /statecharts/:statechart/instances` (`?status=active|waiting|completed|failed|cancelled`).
- `GET /statecharts/:statechart/instances/:id` — Returns `InstanceSnapshot` enriched with active `ui`, `has_ui_view`, `allowed_events`, typed `accepted_events` schemas, and `active_state_descriptions`.
- `DELETE /statecharts/:statechart/instances/:id` — Cancel instance. With `?purge=true` (requires `--allow-purge` and terminal status; returns `403` if disabled or `409` if non-terminal), atomically deletes DB rows and drains blob objects from `object_store`.
- `POST /statecharts/:statechart/instances/:id/events` / `POST /statecharts/:statechart/instances/:id/cancel`.
- `POST /statecharts/:statechart/instances/:id/wake` — Idempotent on-demand wakeup for due `WallEpochMs` timers (`next_wake_at_epoch_ms` on snapshots).
- `POST /internal/timers/tick` — Bounded sweep using server clock (`{"limit"?: 1..=1000}`, default `100`; rejects unknown fields and `limit: 0` with `400`); returns `{checked, woken, failed, next_wake_at_epoch_ms}`.
- External timer callbacks: set `STARNESS_TIMER_CALLBACK_URL` to have `starness serve` send idempotent HTTP `PUT` JSON updates (`action`, `machine`, `instance_id`, `timer_id`, `due_at_epoch_ms`, `next_wake_at_epoch_ms`) before releasing keep-awake leases. Set `STARNESS_TIMER_CALLBACK_TOKEN` for `Authorization: Bearer <token>` (falls back to `STARNESS_AI_GATEWAY_TOKEN` when unset).
- `POST /statecharts/:statechart/instances/:id/files` — Upload a file attachment (`X-Filename`, raw bytes up to 16 MiB); stores raw bytes in `<db_stem>.blobs/` (or custom `object_store`) and returns `BlobRef` (`{blob_id, sha256, name, mime, size}`; omits internal `path`) for passing in event payloads (e.g. `PromptInput` with `allow_attachments: true`, `files_field` default `"files"`).
- `GET /statecharts/:statechart/instances/:id/files` — List indexed `BlobRef` handles for the instance.
- `GET /statecharts/:statechart/instances/:id/files/:blob_id` — Download raw blob bytes with SHA-256 verification, `ETag`, `Content-Disposition: attachment`, `X-Content-Type-Options: nosniff`, `Content-Security-Policy: default-src 'none'; sandbox`, and `Cache-Control: private, no-store`.
- `GET /statecharts/:statechart/instances/:id/trace` (SSE or `?format=jsonl`).

---

## 3. Secrets, ACP Server & Editor LSP

- **OS Keychain secrets**:
  ```bash
  pbpaste | starness secrets set OPENAI_API_KEY
  starness secrets check OPENAI_API_KEY
  starness secrets delete OPENAI_API_KEY
  ```
- **Expose any `.star` workflow as an ACP v1 Agent** (for Zed, Neovim, JetBrains, or parent workflows):
  ```bash
  starness acp examples/04_coding_review_acp.star
  ```
- **Export Harbor-compatible ATIF trajectories (`--atif`) & run budgeted evals**:
  ```bash
  # Export ATIF trajectory.json from any single run
  starness run examples/05_budget_fallback.star --atif trajectory.json

  # Run live budgeted evals and compare against a baseline summary.json
  starness eval examples/ --out .starness/evals/run1 --max-cost-usd 1.00
  starness eval examples/ --compare .starness/evals/run1/summary.json --json

  # Skip test or eval files when statically checking globs
  starness check examples/*.star --no-evals

  # Structured JSON contracts on stdout (human logs go to stderr; schema_version = 1)
  starness check examples/*.star --json
  starness run examples/05_budget_fallback.star --json
  ```
- **Harbor sandboxed evals & GEPA optimization**:
  - Run `.star` workflows and coding harnesses inside Harbor sandboxes with `integrations/harbor` (`StarnessInstalledAgent` or `StarnessHostAgent`, `--ak chart=... --ak max_cost_usd=...`).
  - Optimize prompts, thresholds, or `.star` graphs with `integrations/gepa` (`StarnessGepaAdapter`, `StarnessHarborGepaAdapter`, or `StarnessHyperTauGepaAdapter`, gated by `starness check` + `starness test`). For `mode="chart"`, use `make_starness_chart_reflection_lm` (`chart_author.star`) so GEPA drafts and self-repairs `.star` code against `SKILL.md`, `starness check`, and `starness test` before returning candidates.
- **Starness Editor LSP** (live static typechecking & autocomplete for the Starness DSL and `@starness/*` modules):
  ```bash
  starness lsp
  ```

---

## 4. Starness Cloud Operations (`starness login` & `starness cloud`)

Starness Cloud hosts `.star` workflows in managed workspaces with the same `schema_version: 1` `--json` stdout contract used by `starness check` and `starness run`. Human messages go to `stderr` when `--json` is set.

### Authentication
- **Interactive login**: `starness login` runs OAuth 2.0 Device Authorization and stores the bearer token in the OS keyring under `starness.cloud` (distinct from `starness auth`, which manages OAuth 2.1 tokens for remote MCP servers). Check status with `starness login --status --json` and clear credentials with `starness logout`.
- **Non-interactive / CI authentication**: export `STARNESS_CLOUD_TOKEN` (`st_pat_...`). `STARNESS_CLOUD_TOKEN` takes precedence over the OS keyring. Unauthenticated non-TTY calls fail immediately with exit code `1` and `{"schema_version": 1, "ok": false, "error": "auth_required"}`.

### Six-Step Local-to-Cloud Loop
```bash
# 1-2. Verify locally with zero network I/O
starness check workflow.star --json
starness test workflow_test.star --json

# 3. Confirm org, wallet, and projects
starness cloud status --json

# 4. Bundle transitive load(...) files + sibling .ui.json and deploy (upserts project from --project, starness.toml, or filename)
starness cloud deploy workflow.star --json

# 5. Execute remotely and stream typed milestones until waiting or terminal (--until final|<state>, --detach, --json --stream)
starness cloud run my_statechart --input '{"prompt":"hello"}' --json

# 6. Dispatch events, inspect traces, run one-shot commands, or open a terminal
starness cloud send my_statechart <instance_id> APPROVE --payload '{"reviewer":"alice"}' --json
starness cloud logs my_statechart <instance_id> --after 0 --limit 50 --json
starness cloud logs my_statechart <instance_id> -f
starness cloud exec -- ls -la
starness console
```

### Handling `422 missing_secrets` (Browser Secret Hand-Off)
When a deployed workflow declares a required `secret("NAME")` that is not yet stored in the target workspace, `starness cloud deploy --json` exits `1` with:
```json
{
  "schema_version": 1,
  "ok": false,
  "error": "missing_secrets",
  "status": 422,
  "missing": ["LINEAR_API_KEY"],
  "secrets_url": "https://app.starness.cloud/<org>/<workspace>/secrets?required=LINEAR_API_KEY",
  "next_steps": ["..."]
}
```
- **For coding agents**: hand `secrets_url` directly to the user so they can enter secret values in the browser without pasting credentials into chat or terminal history, then re-run `starness cloud deploy`.
- **For local shells / CI**: pass values only via `--from-env` or stdin (never as a positional CLI argument):
  ```bash
  starness cloud secrets set LINEAR_API_KEY --from-env LINEAR_API_KEY --json
  printf '%s' "$OPENAI_API_KEY" | starness cloud secrets set OPENAI_API_KEY --kind byok --json
  starness cloud secrets list --json
  starness cloud secrets delete OPENAI_API_KEY --json
  ```

### Triggers, Custom Domains, Exec & Console
```bash
# Webhook and cron triggers
starness cloud triggers create --machine my_machine --event PR_OPENED --preset github --json
starness cloud triggers create --machine my_machine --cron "0 9 * * 1-5" --timezone UTC --json
starness cloud triggers list --json
starness cloud triggers delete <trigger_id> --json

# Custom domains
starness cloud domains add workflows.example.com --machine my_machine --json
starness cloud domains verify workflows.example.com --json
starness cloud domains list --json
starness cloud domains delete workflows.example.com --json

# One-shot command (propagates remote exit code) and interactive remote terminal
starness cloud exec --project default -- uname -a
starness console --project default
```
