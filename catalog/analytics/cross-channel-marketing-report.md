# Cross-Channel Marketing Performance Report: setup

Companion to [`cross-channel-marketing-report.star`](cross-channel-marketing-report.star).

Each run compares an explicit current window with a prior window across whichever sources you configure (GA4, Google
Ads, Meta Ads), then emails and/or sends the plain-text report to Telegram. Configure only what you use. An unset
credential, an API error, an empty response, or a malformed response affects only that source: the report lists it
under MISSING SOURCES with the provider's reason. The run fails only if no source returns usable data or a requested
channel fails.

Tools you need: `starness`, `curl` >= 7.76 (SMTP and Telegram delivery), `jq` (only for the token script below).

## 1. Google (GA4 and/or Google Ads)

1. In Google Cloud Console, enable the **Google Analytics Data API** and/or the **Google Ads API**. Configure the OAuth
   consent screen, adding yourself as a test user, and create an OAuth client of type **Desktop app**.
2. Mint a refresh token with the scopes you need. Open the URL, approve, and copy `code=` from the address bar it
   redirects to. The page itself will fail to load; that is expected.

```bash
export GOOGLE_OAUTH_CLIENT_ID=...apps.googleusercontent.com GOOGLE_OAUTH_CLIENT_SECRET=...
SCOPES="https://www.googleapis.com/auth/analytics.readonly%20https://www.googleapis.com/auth/adwords"
echo "https://accounts.google.com/o/oauth2/v2/auth?client_id=$GOOGLE_OAUTH_CLIENT_ID&redirect_uri=http://127.0.0.1:8765&response_type=code&access_type=offline&prompt=consent&scope=$SCOPES"
curl -s https://oauth2.googleapis.com/token -d grant_type=authorization_code -d code="$CODE" \
  -d client_id="$GOOGLE_OAUTH_CLIENT_ID" -d client_secret="$GOOGLE_OAUTH_CLIENT_SECRET" \
  -d redirect_uri=http://127.0.0.1:8765 | jq -r .refresh_token   # -> GOOGLE_OAUTH_REFRESH_TOKEN
```

3. The workflow reads a short-lived `GOOGLE_ACCESS_TOKEN`, which is sent as a Bearer header and scrubbed from traces.
   Mint it right before each run:

```bash
# google-token.sh: usage: export GOOGLE_ACCESS_TOKEN=$(./google-token.sh)
curl -sf https://oauth2.googleapis.com/token -d grant_type=refresh_token -d refresh_token="$GOOGLE_OAUTH_REFRESH_TOKEN" \
  -d client_id="$GOOGLE_OAUTH_CLIENT_ID" -d client_secret="$GOOGLE_OAUTH_CLIENT_SECRET" | jq -er .access_token
```

4. **GA4**: the Google user needs at least Viewer access on the property. `ga4_property_id` is the numeric property ID
   from Admin → Property details, not the `G-` measurement ID.
5. **Google Ads**: get a developer token from the API Center of a manager account and set it as
   `GOOGLE_ADS_DEVELOPER_TOKEN`. A test-access token only works against test accounts, so production accounts need
   Basic (or Explorer) access. Set `google_ads_customer_id`; if you reach it through a manager account, also set
   `google_ads_login_customer_id` to the manager's ID. Dashes are optional in both IDs.

## 2. Meta Ads

Create a System User in Business Settings with access to the ad account, and generate a token with the `ads_read`
permission. Export it as `META_ACCESS_TOKEN`. `meta_ad_account_id` is the numeric ID; the `act_` prefix is optional.

## 3. Delivery

- **Email (SMTPS on port 465)**: set `SMTP_USER` and `SMTP_PASSWORD`. For Gmail, use an App Password, which requires
  2-Step Verification on the account. Set `recipient_email` and `from_email` (usually the `SMTP_USER` address), plus
  `smtp_host` if you aren't using `smtp.gmail.com`.
- **Telegram**: create a bot with @BotFather and export `TELEGRAM_BOT_TOKEN`. Add the bot to the target chat or channel
  (as an admin, for channels), then set `telegram_chat_id`. For groups, read it from
  `https://api.telegram.org/bot<token>/getUpdates` after posting a message. For public channels, use `@channelname`.

The default models (`model`, `decision_model` = `gpt-6-luna`) need `OPENAI_API_KEY`. Override either with `--context`
and export that provider's key.

## 4. Smoke run

Start with one source and one channel. A credential mistake shows up as that source's reason in `ctx.error` or under
MISSING SOURCES, not as a crash:

```bash
export GOOGLE_ACCESS_TOKEN=$(./google-token.sh) TELEGRAM_BOT_TOKEN=... OPENAI_API_KEY=...
starness run catalog/analytics/cross-channel-marketing-report.star --trace run.jsonl --context '{
  "current_start": "2026-11-30", "current_end": "2026-12-06", "prior_start": "2026-11-23", "prior_end": "2026-11-29",
  "ga4_property_id": "123456789", "telegram_chat_id": "-1001234567890"}'
```

With only one source, the evidence floor (`min_sources`, default 2) skips the decision gate and writes a facts-only
summary. Set `"min_sources": 1` to let a single source reach the gate.

## 5. Weekly schedule (cron)

Compute the windows outside the workflow. This example covers the last 7 complete days versus the 7 days before, and
uses GNU `date` (on macOS, use `gdate` from coreutils):

```bash
# crontab: 0 7 * * 1  /path/to/weekly-report.sh
d() { date -u -d "$1 days ago" +%F; }
export GOOGLE_ACCESS_TOKEN=$(./google-token.sh)
starness run catalog/analytics/cross-channel-marketing-report.star --context "{
  \"current_start\": \"$(d 7)\", \"current_end\": \"$(d 1)\", \"prior_start\": \"$(d 14)\", \"prior_end\": \"$(d 8)\",
  \"ga4_property_id\": \"123456789\", \"google_ads_customer_id\": \"123-456-7890\", \"meta_ad_account_id\": \"1234567890\",
  \"recipient_email\": \"growth@yourdomain.com\", \"from_email\": \"reports@yourdomain.com\"}"
```
