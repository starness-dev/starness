# Release Post & Social Announcement Generator

Reads `CHANGELOG.md` and git commits for a release tag, generates a Starlight release notes `.mdx` page, drafts tailored social announcement copy (X/Twitter, Bluesky, Discord), optionally generates a release banner image with Gemini, and optionally posts to a Discord webhook.

## Prerequisites
- `git` repository with `CHANGELOG.md`.
- LLM API key matching `ctx.model` (default `claude-sonnet-4-5` → `ANTHROPIC_API_KEY`, or override via `--context`).
- Optional: `GEMINI_API_KEY` (for banner image generation) and `DISCORD_WEBHOOK_URL` (for Discord posting).

```bash
starness secrets set ANTHROPIC_API_KEY
# Optional:
starness secrets set GEMINI_API_KEY
starness secrets set DISCORD_WEBHOOK_URL
```

## Run
```bash
starness run catalog/content/release-post-generator.star \
  --context '{"tag": "v0.1.5", "repo": "your-org/your-repo"}'
```
