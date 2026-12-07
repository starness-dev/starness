# Best of N Candidates with Automated Checks

Improves pass rates on hard coding tasks by running **N independent candidate implementations** concurrently in isolated `git worktree` checkouts (across Claude Code, Codex, Antigravity, OpenCode, or any ACP v1 harness), running checks on each candidate, having an LLM judge rank passing patches, and pausing for human approval before applying the winner.

## Prerequisites
- Authenticated ACP coding agent(s) on your `PATH` (supports `claude`, `codex`, `agy`, `opencode`, or any ACP v1 harness — override `candidate_1`, `candidate_2`, `candidate_3` via `--context`).
- `git` repository with a clean working tree.
- An LLM API key matching `ctx.model` (default `gpt-6-luna` → `OPENAI_API_KEY`) for the judge step.

## Run
```bash
starness run -i catalog/acp/best-of-n-eval.star \
  --ui catalog/acp/best-of-n-eval.ui.json \
  --context '{"task": "Add retry backoff to the HTTP client with unit tests"}'
```

Optionally define `eval_cmd` via `--context` (e.g., `"eval_cmd": "cargo test"` or `"npm test"`) to be specific about the test command; otherwise each coding agent discovers and runs your repository's tests itself.
