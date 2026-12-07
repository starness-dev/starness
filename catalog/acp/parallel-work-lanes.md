# Parallel Work Lanes with Disjoint File Ownership

An **Architect** agent splits a feature into 3 strictly disjoint file-ownership lanes (validated statically in Starlark before any edits start), 3 **Worker** agents implement their lanes concurrently, the workspace is verified, and a read-only **Integrator** agent checks cross-lane contracts before finishing.

## Prerequisites
- Authenticated ACP coding agent(s) on your `PATH` (supports `claude`, `codex`, `agy`, `opencode`, or any ACP v1 harness — defaults: `architect = "claude"`, `worker_1 = "claude"`, `worker_2 = "codex"`, `worker_3 = "agy"`, `integrator = "codex"`, all overridable via `--context`).

## Run
```bash
starness run catalog/acp/parallel-work-lanes.star \
  --context '{"task": "Add dark-mode toggle across settings API, CLI flag, and web UI"}'
```

Optionally define `test_cmd` via `--context` (e.g., `"test_cmd": "npm test"`) to be specific about the test command run across the combined workspace.
