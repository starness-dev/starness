# Setup: Batch AI Reply Drafter for Gmail

Processes up to `batch_size` (default **5**) unread inbox messages in parallel via `workspace-mcp`, skips newsletters/automated mail, drafts replies in one LLM pass, and saves threaded Gmail drafts concurrently.

## Prerequisites
- [`uv`](https://docs.astral.sh/uv/getting-started/installation/) (provides `uvx` to run `workspace-mcp@2.8.0`)
- A Google Cloud Desktop OAuth client with the **Gmail API** enabled

## 1. Create Google Desktop OAuth Credentials
1. Open [Google Cloud Console → APIs & Services](https://console.cloud.google.com/apis/library) and enable the **Gmail API**.
2. Configure **APIs & Services → OAuth consent screen** and add your Gmail address under **Test users**.
3. Create an **OAuth client ID** of type **Desktop app** under **APIs & Services → Credentials** and copy the **Client ID** and **Client Secret**.

Store them in your OS Keychain (or export as env vars):

```bash
starness secrets set GOOGLE_OAUTH_CLIENT_ID
starness secrets set GOOGLE_OAUTH_CLIENT_SECRET
starness secrets set OPENAI_API_KEY   # or the key matching ctx.model
```

On the first run, `workspace-mcp` opens your browser for Google OAuth consent and caches the refresh token locally for subsequent runs.

## 2. Run
```bash
# Interactive review before sending (default)
starness run -i catalog/ops/gmail-draft-responder.star \
  --ui catalog/ops/gmail-draft-responder.ui.json \
  --context '{"user_google_email": "you@gmail.com", "batch_size": 5}'

# Headless: save Gmail drafts only, do not send
starness run catalog/ops/gmail-draft-responder.star \
  --context '{"user_google_email": "you@gmail.com", "review": false}'
```
