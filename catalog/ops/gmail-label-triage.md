# Confidence-Gated Gmail Inbox Labeling: setup

Companion to [`gmail-label-triage.star`](gmail-label-triage.star).

Each run lists up to `max_messages` (default 25) inbox messages from the last 2 days that have none of the five
managed labels (`AI/Action`, `AI/FYI`, `AI/Newsletter`, `AI/Receipt`, `AI/Notification`). The Gmail query excludes
those labels, so a scheduled rerun picks up untriaged mail instead of re-listing the batch it already labeled. Each
fetched message is checked for a managed label again before classification, so a retry never labels a message twice.

A message is labeled automatically only when the model picks a label with probability of at least
`confidence_threshold` (default 0.85) **and** answers yes to "unambiguous enough to label without review". Every other
message waits in `awaiting_human`. A managed label that does not exist yet is created the first time it is applied.
Labels are only added (`addLabelIds`); existing labels and message content are never changed.

Skipped messages are only remembered within a run: an unlabeled message you skip is offered again on the next run.

Tools you need: `curl`, `jq`, and `starness`.

## 1. Google OAuth client (one time)

1. In Google Cloud Console, enable the **Gmail API**, configure the OAuth consent screen (add yourself as a test
   user), and create an OAuth client of type **Desktop app**.
2. Get a refresh token with the `gmail.modify` scope. Open this URL, approve, then copy `code=` from the address bar
   it redirects to. The page itself will fail to load; that is expected.

```bash
export GMAIL_CLIENT_ID=...apps.googleusercontent.com GMAIL_CLIENT_SECRET=...
echo "https://accounts.google.com/o/oauth2/v2/auth?client_id=$GMAIL_CLIENT_ID&redirect_uri=http://127.0.0.1:8765&response_type=code&access_type=offline&prompt=consent&scope=https://www.googleapis.com/auth/gmail.modify"
curl -s https://oauth2.googleapis.com/token -d grant_type=authorization_code -d code="$CODE" \
  -d client_id="$GMAIL_CLIENT_ID" -d client_secret="$GMAIL_CLIENT_SECRET" -d redirect_uri=http://127.0.0.1:8765 \
  | jq -r .refresh_token   # -> export GMAIL_REFRESH_TOKEN=...
```

## 2. Access token

The workflow reads the `GMAIL_ACCESS_TOKEN` environment variable on every Gmail request (sent as
`Authorization: Bearer ...` and scrubbed from traces). Access tokens expire after about an hour, so mint a fresh one
right before starting `starness`:

```bash
# gmail-token.sh (needs GMAIL_CLIENT_ID, GMAIL_CLIENT_SECRET, GMAIL_REFRESH_TOKEN); usage: export GMAIL_ACCESS_TOKEN=$(./gmail-token.sh)
curl -sf https://oauth2.googleapis.com/token -d grant_type=refresh_token -d refresh_token="$GMAIL_REFRESH_TOKEN" \
  -d client_id="$GMAIL_CLIENT_ID" -d client_secret="$GMAIL_CLIENT_SECRET" | jq -er .access_token
```

## 3. One-shot run

```bash
export OPENAI_API_KEY=sk-... GMAIL_ACCESS_TOKEN=$(./gmail-token.sh)
starness run catalog/ops/gmail-label-triage.star -i --ui catalog/ops/gmail-label-triage.ui.json
```

Optional settings: `--context '{"confidence_threshold": 0.9, "max_messages": 50, "model": "gpt-6-luna"}'`.

Headless alternative, answering `awaiting_human` on stdin:

```bash
starness run catalog/ops/gmail-label-triage.star --events-stdin --trace -
{"type":"APPROVE_LABEL"}                       # apply the model's suggested label
{"type":"APPROVE_LABEL","label":"AI/Action"}   # apply a different managed label
SKIP_MESSAGE                                   # leave this message unlabeled, go to the next one
CANCEL                                         # stop the run; nothing further is changed
```

`APPROVE_LABEL` is ignored unless the chosen label is one of the five managed names.

## 4. Scheduled polling with `starness serve`

`starness serve` keeps a run waiting for a person for as long as it takes and rehydrates it from SQLite after a
restart. Because the token comes from the server's environment, restart the server with a fresh token before it
expires:

```bash
#!/bin/sh
# serve.sh: restart every 45 minutes with a fresh token; waiting runs resume from triage.db.
while true; do
  GMAIL_ACCESS_TOKEN=$(./gmail-token.sh) starness serve catalog/ops/gmail-label-triage.star \
    --ui catalog/ops/gmail-label-triage.ui.json --db triage.db &
  sleep 2700; kill $!; wait $! 2>/dev/null
done
# Web Studio for awaiting_human: http://127.0.0.1:8080/ui
```

Cron starts the runs. Every run uses the instance id `inbox`, so only one run per mailbox is active at a time:

```bash
#!/bin/sh
# poll.sh  (crontab: */5 * * * * cd /opt/triage && ./poll.sh >> poll.log 2>&1)
set -eu
API=http://127.0.0.1:8080/machines/gmail_label_triage/instances
STATUS=$(curl -s "$API/inbox" | jq -r '.status // "missing"')
case "$STATUS" in
  active|waiting) exit 0 ;;                                         # previous run still working or awaiting a human
  missing) ;;
  *) curl -sf -X DELETE "$API/inbox?purge=true" > /dev/null ;;      # completed|failed|cancelled: recycle the id
esac
curl -s -X POST "$API" -H 'Content-Type: application/json' -d '{"id":"inbox"}' | jq -c '{id, status, error}'
```

If two polls overlap, the second POST gets `409 Conflict` and does nothing. Recycling the id with `?purge=true`
deletes that run's stored history, so copy anything you want to keep from its trace
(`GET $API/inbox/trace?format=jsonl`) before the next poll.
