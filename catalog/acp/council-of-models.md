# Council of Coding Models for Architecture Decisions

Fans out a complex architecture or debugging question to three independent read-only coding harnesses concurrently, collects structured opinions with confidence scores and tradeoffs via turn-scoped MCP artifacts, and synthesizes a recommendation. Unanimous high-confidence councils conclude automatically; split or low-confidence councils pause in `awaiting_human` so you can pick or adopt the chair's synthesis.

## Prerequisites
- Authenticated ACP coding agent(s) on your `PATH` (supports `claude`, `codex`, `agy`, `opencode`, or any ACP v1 harness — defaults: `member_1 = "claude"`, `member_2 = "codex"`, `member_3 = "agy"`, `chair = "claude"`, all overridable via `--context`).

## Run
```bash
starness run -i catalog/acp/council-of-models.star \
  --ui catalog/acp/council-of-models.ui.json \
  --context '{"problem": "Should we store workflow traces in SQLite WAL or append-only JSONL?"}'
```
