# Best of N Candidates with Automated Checks

Improves pass rates on hard coding tasks by running **N independent candidate implementations** concurrently in isolated `git worktree` checkouts (across Claude Code, Codex, and Antigravity — or any harnesses you choose via `--context`), running your repository's test/check command on each candidate, having an LLM judge rank passing patches, and pausing for human approval before applying the winner.

## Prerequisites
- Authenticated ACP coding agent(s) on your `PATH` (default: `claude`, `codex`, `agy` — swap any of them via `--context '{"candidate_1":"claude","candidate_2":"codex","candidate_3":"claude"}'`).
- `git` repository with a clean working tree.
- An LLM API key matching `ctx.model` (default `gpt-6-luna` → `OPENAI_API_KEY`) for the judge step.

## Run
```bash
starness run -i catalog/acp/best-of-n-eval.star \
  --ui catalog/acp/best-of-n-eval.ui.json \
  --context '{
    "task": "Add retry backoff to the HTTP client with unit tests",
    "eval_cmd": "cargo test"
  }'
```

Leave `eval_cmd` empty (`""`) to let each coding agent discover and run your repository's own test command.
