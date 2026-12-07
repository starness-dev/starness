# Separate Builder and Adversarial Verifier Loop

Eliminates "grading your own homework" by pairing a **Builder** coding agent with a separate **Adversarial Verifier** coding agent (`read_only = True`). Each round builds, runs tests, captures the `git diff`, and sends it to the verifier. If defects are found, the structured feedback loops back to the builder until clean or escalated to a human.

## Prerequisites
- Authenticated ACP coding agent(s) on your `PATH` (supports `claude`, `codex`, `agy`, `opencode`, or any ACP v1 harness — defaults: `builder = "claude"`, `verifier = "codex"`, overridable via `--context`).
- `git` repository.

## Run
```bash
starness run -i catalog/acp/builder-verifier-loop.star \
  --ui catalog/acp/builder-verifier-loop.ui.json \
  --context '{"task": "Refactor session token refresh to prevent concurrent races"}'
```

Optionally define `verify_cmd` via `--context` (e.g., `"verify_cmd": "npm test"`) to be specific about the test command; otherwise the builder discovers and runs your repository's tests itself.
