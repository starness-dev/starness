# Super-Team Loop (Plan -> Build -> Parallel Review)

End-to-end multi-harness engineering loop: a read-only **Planner** writes an implementation plan and pauses for human approval (`APPROVE` / `REVISE` / `ABORT`), a **Builder** implements and runs your optional `test_cmd`, and two read-only reviewers (**Security** + **Correctness**) inspect the diff in parallel — automatically routing any defects back to the builder.

## Prerequisites
- Authenticated ACP coding agent(s) on your `PATH` (defaults: `planner = "agy"`, `builder = "claude"`, `security_reviewer = "codex"`, `correctness_reviewer = "claude"` — all configurable via `--context`).

## Run
```bash
starness run -i catalog/acp/super-team-loop.star \
  --ui catalog/acp/super-team-loop.ui.json \
  --context '{
    "task": "Add rate-limiting middleware with per-IP token bucket",
    "test_cmd": "pytest"
  }'
```
