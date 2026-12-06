# Setup: Confidence-Gated Gmail Inbox Labeling

## Prerequisites
- [`uv`](https://docs.astral.sh/uv/getting-started/installation/) (provides `uvx` to run `workspace-mcp@2.8.0`)
- A Google Cloud Desktop OAuth client with the **Gmail API** enabled

## 1. Create Google Desktop OAuth Credentials
1. Open [Google Cloud Console → APIs & Services](https://console.cloud.google.com/apis/library) and enable the **Gmail API**.
2. Go to **APIs & Services → OAuth consent screen**, configure **External** (or Internal), and add your Gmail address as a **Test user**.
3. Go to **APIs & Services → Credentials → Create Credentials → OAuth client ID**, choose **Desktop app**, and copy the **Client ID** and **Client Secret**.

Store them in your OS Keychain (or export as environment variables):

```bash
starness secrets set GOOGLE_OAUTH_CLIENT_ID
starness secrets set GOOGLE_OAUTH_CLIENT_SECRET
starness secrets set OPENAI_API_KEY   # or the key matching ctx.model
```

On the first run, `workspace-mcp` opens a local browser tab to complete Google OAuth consent and caches the refresh token locally.

## 2. Run
```bash
starness run -i catalog/ops/gmail-label-triage.star \
  --ui catalog/ops/gmail-label-triage.ui.json \
  --context '{"user_google_email": "you@gmail.com"}'
```
