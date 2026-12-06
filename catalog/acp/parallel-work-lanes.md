# Parallel Work Lanes with Disjoint File Ownership

An **Architect** agent splits a feature into 3 strictly disjoint file-ownership lanes (validated statically in Starlark before any edits start), 3 **Worker** agents implement their lanes concurrently, your optional `test_cmd` validates the combined workspace, and a read-only **Integrator** agent checks cross-lane contracts before finishing.

## Prerequisites
- Authenticated ACP coding agent(s) on your `PATH` (defaults: `architect = "claude"`, `worker_1 = "claude"`, `worker_2 = "codex"`, `worker_3 = "agy"`, `integrator = "codex"` — all overridable via `--context`).

## Run
```bash
starness run catalog/acp/parallel-work-lanes.star \
  --context '{
    "task": "Add dark-mode toggle across settings API, CLI flag, and web UI",
    "test_cmd": "npm test"
  }'
```
