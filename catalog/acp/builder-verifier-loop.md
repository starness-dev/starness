# Separate Builder and Adversarial Verifier Loop

Eliminates "grading your own homework" by pairing a **Builder** coding agent with a separate **Adversarial Verifier** coding agent (`read_only = True`). Each round builds, runs your optional `verify_cmd`, captures the `git diff`, and sends it to the verifier. If defects are found, the structured feedback loops back to the builder until clean or escalated to a human.

## Prerequisites
- Authenticated ACP coding agent(s) on your `PATH` (default: `builder = "claude"`, `verifier = "codex"` — override either via `--context`).
- `git` repository.

## Run
```bash
starness run -i catalog/acp/builder-verifier-loop.star \
  --ui catalog/acp/builder-verifier-loop.ui.json \
  --context '{
    "task": "Refactor session token refresh to prevent concurrent races",
    "verify_cmd": "npm test",
    "builder": "claude",
    "verifier": "codex"
  }'
```

Leave `verify_cmd` empty (`""`) to let the builder discover and run tests itself.
