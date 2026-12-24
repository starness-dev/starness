# Developing Starness (Agent Contributor Guide)

> **Authoring `.star` workflows?** Read [`skills/starness/SKILL.md`](skills/starness/SKILL.md) (and its `references/`). Do not duplicate DSL docs here.

## Workspace Crates
- `crates/starness-ir` — Pure Rust statechart IR, media sniffing (`media.rs`), and static graph verifier (`MachineDef::validate`).
- `crates/starness-starlark` — Starlark 0.14 DSL, static typechecker, multi-file `load()` compiler, JSON Schema derivation, and `@starness/*` virtual modules.
- `crates/starness-runtime` — `xstate-statemachine` compiler, `StarnessSyncRunner` / `StarnessActor`, `InstanceStore`, `ObjectBlobStore`, `BlobRef`, `ServeAuthenticator`, SQLite HTTP/SSE `serve` daemon, `TraceHub`, Mermaid exporter, and built-in drivers (`http`, `exec`, `mcp`, `acp`, `decide`, `llm`, `secrets`).
- `bins/starness-cli` (`starness`) — CLI (`check`, `test`, `eval`, `diagram`, `run`, `serve`, `secrets`, `auth`, `acp`, `mcp`, `lsp`) and E2E integration tests.

## Architecture Guides (Progressive Disclosure)
- [`architecture/storage-and-media.md`](architecture/storage-and-media.md) — Read when modifying `blob_store.rs`, `store.rs` (`instance_blobs` / `pending_blob_deletes`), `starness_ir::media`, or `http.rs`/`mcp.rs` response decoding.
- [`architecture/serve-security.md`](architecture/serve-security.md) — Read when modifying `serve.rs`, `serve_auth.rs`, CORS headers, `/files/:blob_id` downloads, instance purge lifecycle, `Commands::Serve` flags, or Web Studio auth in `ui/src/api.ts`.

## Verification Checklist
Run before committing Rust or example changes:
```bash
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -q -p starness-cli -- check examples/*.star
cargo run -q -p starness-cli -- test examples/
# When modifying `integrations/channels` (standalone Cargo workspace):
(cd integrations/channels && cargo clippy --all-targets -- -D warnings && cargo test)
```

## Repo Conventions
- **Project name is `starness`** (all crates, CLI, env vars, `@starness/*` modules).
- **Secrets hygiene**: Never store `secret(...)` in persisted `context`; always route credentials through `SecretScrubber` + `secrecy::SecretString`. Pass subprocess bridge/relay tokens (e.g. `STARNESS_MCP_BRIDGE_TOKEN`) via environment or protocol `env`, never CLI `argv` or inline config strings.
- **`serde_json/arbitrary_precision`**: Enabled workspace-wide by `starlark 0.14` — avoid `#[serde(flatten)]` on deserialized structs with numeric fields (`serde-rs/json#505`).
- **Conversation IR**: `CanonicalMessage` (`{ role, parts }`) in `crates/starness-ir/src/conversation.rs` owns the persisted/wire shape; keep `genai` isolated to the lossless adapter in `crates/starness-runtime/src/builtins/llm.rs` (including `ContentPart::Custom` for provider-opaque blocks) with exhaustive `match`es (no `_ =>` wildcards).
- **Clock & timers**: Read wall time through `@starness/clock` / `ExecCtx::clock()` instead of shelling out to OS `date`. Keep persisted `WallEpochMs` deadlines immutable on `PendingTimer` (and derive `next_wake_at_epoch_ms` from `pending_timers`/`pending_raises`) so `TimerScheduler` stays jitter-free and idempotent.
- **Channels boundary**: Keep messaging-channel concepts out of `starness-ir` and `starness-runtime`. `integrations/channels` stays strictly an optional HTTP/SSE client over generic `/statecharts/:m/instances`, `/events`, and `/trace?after=` / `Last-Event-ID`, owns any restart cursor state locally (`routing.state_path`), and dispatches `MESSAGE` without hardcoded workflow slash-command interception.
- **Headless JSON contracts**: Keep `HEADLESS_SCHEMA_VERSION` backwards-compatible, route human logs to `stderr` under `--json`, emit valid JSON with `ok: false` and non-zero exit on every early/error path, fail closed on stdout-owning flag conflicts (`--trace -`, `--interactive`), avoid `#[serde(flatten)]` / internally tagged numeric enums (`serde-rs/json#505`), capture Starlark diagnostic spans directly from `starlark::Error` (no rendered-text scraping), and register programmatic credentials (`LlmCompletionRequest.api_key`) on `ExecCtx` / `SecretScrubber` before driver execution.
- **Logical commits**: Split changes cleanly by layer (`starlark`, `runtime`, `examples/tests/docs`).
- **Model IDs**: Never guess or invent model IDs when editing code, examples, or docs. Verify valid LLM and decision models against `crates/starness-runtime/data/models.dev.json`, `crates/starness-runtime/src/pricing.rs`, or `cargo run -q -p starness-cli -- models list` (note that `gpt-6-luna` is a dual-mode OpenAI model valid for both `invoke_llm` and `invoke_decision`).
- **Local preview servers**: When starting a local dev or preview server (e.g., `docs/` Astro preview or `starness serve` for manual inspection), bind to the host's Tailscale IPv4 address (`tailscale ip -4`, or fallback `ifconfig` `100.x.y.z`) and share `http://<tailscale-ip>:<port>/` links so the preview works from any device on Tailscale.
