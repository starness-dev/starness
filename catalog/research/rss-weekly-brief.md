# Setup: Turn RSS Feeds into a Weekly AI Newsletter

## Prerequisites
- [`uv`](https://docs.astral.sh/uv/getting-started/installation/) (provides `uvx` to run `workspace-mcp@2.8.0` for Gmail delivery)

## 1. Credentials
1. **Google Desktop OAuth** (for Gmail sending via `workspace-mcp`):
   - Enable the **Gmail API** in [Google Cloud Console](https://console.cloud.google.com/apis/library), add your Gmail under **OAuth consent screen → Test users**, and create a **Desktop app** OAuth client under **Credentials**.
2. **RSS2JSON API key** *(optional)*: Free tier works without a key for light usage; create a free key at [rss2json.com](https://rss2json.com/) if you need higher rate limits.
3. **LLM provider key**: Set the API key matching `ctx.model` / `ctx.decision_model` (default `gpt-6-luna` → `OPENAI_API_KEY`).

```bash
starness secrets set GOOGLE_OAUTH_CLIENT_ID
starness secrets set GOOGLE_OAUTH_CLIENT_SECRET
starness secrets set OPENAI_API_KEY
# Optional:
starness secrets set RSS2JSON_API_KEY
```

## 2. Run
```bash
starness run catalog/research/rss-weekly-brief.star \
  --context '{
    "user_google_email": "you@gmail.com",
    "recipient_email": "you@gmail.com",
    "feeds": ["https://simonwillison.net/atom/everything/", "https://blog.rust-lang.org/feed.xml"],
    "interests": "AI agents, Rust, developer tools"
  }'
```
