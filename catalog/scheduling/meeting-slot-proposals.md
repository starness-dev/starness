# Email-Based Meeting Slot Proposals: setup

Companion to [`meeting-slot-proposals.star`](meeting-slot-proposals.star).

Each run handles one incoming Gmail message, passed in as `--context`. An `@starness/decide` gate classifies it. A
confident "not a meeting request" ends the run as `ignored`. Otherwise the model extracts the requested window and
duration, and the workflow reads the calendar's busy blocks from the Google Calendar `freeBusy` API. It then drafts a
reply with 2-3 candidate slots.

Every slot is checked in Starlark before anyone sees it. It must be a real UTC `YYYY-MM-DDTHH:MM:SSZ` instant, last
exactly the requested duration, fall inside the window, and not overlap a busy block. A draft that fails these checks
is retried once with the reason, then the run fails. When you approve, the workflow queries free/busy again. If a slot
is now taken, the reply is redrafted and you must approve it again. Nothing is booked: the reply only proposes times.

Tools you need: `curl`, `jq`, `uvx` ([uv](https://docs.astral.sh/uv/)), and `starness`.

## 1. Google OAuth client (one time)

In Google Cloud Console:

1. Enable the **Gmail API** and the **Google Calendar API**.
2. Configure the OAuth consent screen and add yourself as a test user.
3. Create an OAuth client of type **Desktop app**.

```bash
export GOOGLE_OAUTH_CLIENT_ID=...apps.googleusercontent.com GOOGLE_OAUTH_CLIENT_SECRET=...
```

While the consent screen is in **Testing** status, Google expires refresh tokens after 7 days. Repeat steps 2 and 3
below when that happens.

## 2. Calendar free/busy token

Free/busy is read directly from `POST https://www.googleapis.com/calendar/v3/freeBusy`. That call needs only the
`calendar.freebusy` scope, which shows busy times but no event details.

Get a refresh token: open the URL below, approve, then copy the `code=` value from the address bar it redirects to.
The page itself will fail to load; that is expected.

```bash
echo "https://accounts.google.com/o/oauth2/v2/auth?client_id=$GOOGLE_OAUTH_CLIENT_ID&redirect_uri=http://127.0.0.1:8765&response_type=code&access_type=offline&prompt=consent&scope=https://www.googleapis.com/auth/calendar.freebusy"
curl -s https://oauth2.googleapis.com/token -d grant_type=authorization_code -d code="$CODE" \
  -d client_id="$GOOGLE_OAUTH_CLIENT_ID" -d client_secret="$GOOGLE_OAUTH_CLIENT_SECRET" -d redirect_uri=http://127.0.0.1:8765 \
  | jq -r .refresh_token   # -> export GOOGLE_CALENDAR_REFRESH_TOKEN=...
```

The workflow reads `GOOGLE_CALENDAR_ACCESS_TOKEN` on every free/busy request. The token is sent as
`Authorization: Bearer ...` and scrubbed from traces. Access tokens last about an hour, so mint one right before
starting `starness`:

```bash
# calendar-token.sh; usage: export GOOGLE_CALENDAR_ACCESS_TOKEN=$(./calendar-token.sh)
curl -sf https://oauth2.googleapis.com/token -d grant_type=refresh_token -d refresh_token="$GOOGLE_CALENDAR_REFRESH_TOKEN" \
  -d client_id="$GOOGLE_OAUTH_CLIENT_ID" -d client_secret="$GOOGLE_OAUTH_CLIENT_SECRET" | jq -er .access_token
```

## 3. Gmail sending (workspace-mcp)

The reply goes out through [`workspace-mcp`](https://github.com/taylorwilsdon/google_workspace_mcp), pinned to
2.8.0, using its `send_gmail_message` tool. It builds the threaded MIME reply and manages its own Gmail OAuth with the
same client ID and secret.

The first time it sends, workspace-mcp asks you to authorize Gmail in the browser and then stores the credentials for
later runs. Stdio authentication details are in its FAQ: <https://workspacemcp.com/welcome/faq>. Until you have
authorized, the send fails: the run ends in `failed` with workspace-mcp's message, and nothing is sent. Approve the
consent, then start a new run.

The tool's result is plain text, for example `Email sent! Message ID: 19a0c...`. The workflow stores it unchanged as
`send_receipt`.

## 4. Run

```bash
export OPENAI_API_KEY=sk-... GOOGLE_CALENDAR_ACCESS_TOKEN=$(./calendar-token.sh)
starness run -i catalog/scheduling/meeting-slot-proposals.star --ui catalog/scheduling/meeting-slot-proposals.ui.json \
  --context '{"user_google_email": "me@gmail.com", "message_id": "<CAF...@mail.gmail.com>", "thread_id": "18c4f2a9b1",
              "sender": "Ana <ana@acme.io>", "subject": "Quick sync?", "body": "Could we meet Tue afternoon CET?",
              "received_at": "2026-12-03T09:12:00Z"}'
```

| Context field | Meaning |
| :--- | :--- |
| `message_id` | The incoming mail's RFC 2822 `Message-ID` header, used for `In-Reply-To` and `References` |
| `thread_id` | Gmail thread id, so the reply lands in the same conversation |
| `received_at` | Canonical UTC time the mail arrived; relative dates such as "next Tuesday" are resolved against it |
| `calendar_id` | Calendar to check (default `primary`) |
| `model` | Model for extraction and drafting (default `gpt-6-luna`). Any `@starness/llm` model works, e.g. `"claude-sonnet-4-5"` with `ANTHROPIC_API_KEY` set |

Classification always uses `openai_decision()`, so `OPENAI_API_KEY` is required even when `model` points to another
provider.

In `awaiting_approval` the UI shows the request, the candidate slots, and the reply. Without the UI, send events on
stdin with `--events-stdin`:

```
APPROVE                                       # re-check free/busy, then send (or redraft if a slot was taken)
{"type":"REVISE","feedback":"Prefer Wednesday"}
REJECT                                        # do not reply
```

Run it from a Gmail push relay or a poller by POSTing one instance per message to `starness serve`. See
[`../ops/gmail-label-triage.md`](../ops/gmail-label-triage.md) for the serve, token-refresh, and cron pattern.
