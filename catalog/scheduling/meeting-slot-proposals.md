# Setup: Email-Based Meeting Slot Proposals

Uses a single `workspace-mcp@2.8.0` session for both **Google Calendar** (`query_freebusy`) and **Gmail** (`send_gmail_message`), so one Google Desktop OAuth consent covers the entire workflow.

## Prerequisites
- [`uv`](https://docs.astral.sh/uv/getting-started/installation/) (provides `uvx` to run `workspace-mcp@2.8.0`)
- A Google Cloud Desktop OAuth client with both the **Gmail API** and **Google Calendar API** enabled

## 1. Create Google Desktop OAuth Credentials
1. Open [Google Cloud Console → APIs & Services](https://console.cloud.google.com/apis/library) and enable both the **Gmail API** and the **Google Calendar API**.
2. Configure **APIs & Services → OAuth consent screen** and add your Gmail address as a **Test user**.
3. Create an **OAuth client ID** of type **Desktop app** under **APIs & Services → Credentials**.

Store the credentials in your OS Keychain (or export as env vars):

```bash
starness secrets set GOOGLE_OAUTH_CLIENT_ID
starness secrets set GOOGLE_OAUTH_CLIENT_SECRET
starness secrets set OPENAI_API_KEY   # or the key matching ctx.model / ctx.decision_model
```

On the first run, `workspace-mcp` opens a browser tab to authorize Gmail + Calendar and caches the refresh token locally.

## 2. Run
```bash
starness run -i catalog/scheduling/meeting-slot-proposals.star \
  --ui catalog/scheduling/meeting-slot-proposals.ui.json \
  --context '{
    "user_google_email": "you@gmail.com",
    "sender": "Ana <ana@acme.io>",
    "subject": "Quick sync next week?",
    "body": "Could we grab 30 minutes Tuesday afternoon CET?",
    "received_at": "2026-12-03T09:12:00Z"
  }'
```
