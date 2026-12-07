# Release Post & Social Announcement Generator

Concurrently gathers `CHANGELOG.md` entries, git commits, GitHub contributors, and the live docs catalog, drafts a release post with **Gemini 4 Neon** (`gemini-4-neon`), renders Starlight MDX with tabbed install commands, and optionally posts to Discord.

## Prerequisites
- `git` repository with `CHANGELOG.md`.
- `GEMINI_API_KEY` for `ctx.model` (default `gemini-4-neon` — override via `--context` to swap models/providers).
- Optional: `DISCORD_WEBHOOK_URL` if you want to post the announcement to Discord.

```bash
starness secrets set GEMINI_API_KEY
# Optional:
starness secrets set DISCORD_WEBHOOK_URL
```

## Run
```bash
starness run catalog/content/release-post-generator.star \
  --context '{"tag": "v0.1.5", "repo": "your-org/your-repo"}'
```
