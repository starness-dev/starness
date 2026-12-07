# Multi-Harness Specialist PR Review

Fetches a GitHub PR diff via `gh`, fans out 3 read-only specialist reviewers concurrently (**Security**, **Correctness**, and **Maintainability**), deduplicates and synthesizes their structured findings into one clean review, and pauses in `awaiting_human` before posting anything to GitHub.

## Prerequisites
- Authenticated [`gh`](https://cli.github.com/) CLI (`gh auth login`), or `GH_TOKEN` in your OS Keychain / environment.
- Authenticated ACP coding agent(s) on your `PATH` (supports `claude`, `codex`, `agy`, `opencode`, or any ACP v1 harness — override `security_reviewer`, `correctness_reviewer`, `maintainability_reviewer` via `--context`).
- An LLM API key matching `ctx.model` (default `gpt-6-luna` → `OPENAI_API_KEY`) for review synthesis.

## Run
```bash
starness run -i catalog/acp/pr-specialist-review.star \
  --ui catalog/acp/pr-specialist-review.ui.json \
  --context '{"pr_number": "42"}'
```
