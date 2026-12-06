# Draft AI Replies to Incoming Gmail: setup

Companion to [`gmail-draft-responder.star`](gmail-draft-responder.star).

Each run handles one message: the newest one matching `query` (default `in:inbox is:unread -from:me newer_than:1h`).
An `@starness/decide` gate looks at the headers workspace-mcp returns (including `List-Unsubscribe` and `Precedence`)
and the body. It skips the message, without drafting anything, when the message:

- doesn't need a reply,
- is a newsletter, marketing mail, notification, or comes from a no-reply sender,
- looks like a prompt-injection attempt, or
- makes the classifier refuse to answer.

Otherwise the model writes a typed `Reply` (subject and body), and the reply is saved as a Gmail draft in the same
thread.

| `review` | After the draft is saved |
| :--- | :--- |
| `true` (default) | The run waits in `awaiting_human`. **APPROVE** sends the reply text, including your edits. **REJECT** sends nothing. |
| `false` | The run stops with `outcome = "drafted"`, and you send the draft from Gmail yourself. |

Each run ends in `completed`, with `outcome` set to `no_mail`, `skipped` (plus a `reason`), `drafted`, `discarded`,
or `sent`. If anything fails, the run ends in `failed` with the message in `error`.

Known trade-offs:

- **The saved draft stays in Gmail Drafts.** APPROVE sends a new message with `send_gmail_message`, in the same
  thread. workspace-mcp 2.8.0 has no tool to send or delete an existing draft. After you approve or reject, delete
  the leftover draft in Gmail.
- **There is no dedupe store.** Running twice inside the query window drafts the same unread message twice. Schedule
  runs no more often than the `newer_than:` window, or tighten `query`. Gmail search syntax works, for example
  `in:inbox is:unread -category:promotions newer_than:1h`.

Tools you need: `uvx` ([uv](https://docs.astral.sh/uv/)) and `starness`.

## 1. Google OAuth client (one time)

In Google Cloud Console:

1. Enable the **Gmail API**.
2. Configure the OAuth consent screen and add yourself as a test user.
3. Create an OAuth client of type **Desktop app**.

```bash
export GOOGLE_OAUTH_CLIENT_ID=...apps.googleusercontent.com GOOGLE_OAUTH_CLIENT_SECRET=...
```

Gmail goes through [`workspace-mcp`](https://github.com/taylorwilsdon/google_workspace_mcp), pinned to 2.8.0 and
started as `uvx workspace-mcp@2.8.0 --tools gmail --single-user`. The workflow passes your client ID and secret to
it as environment variables, and they are scrubbed from traces.

On the first Gmail call, workspace-mcp opens a browser consent page and then stores the credentials for later runs.
Until you have consented, the run ends in `failed` with workspace-mcp's message, and nothing is drafted or sent.
Approve the consent, then start a new run. Stdio authentication details are in the workspace-mcp FAQ:
<https://workspacemcp.com/welcome/faq>.

While the consent screen is in **Testing** status, Google expires refresh tokens after 7 days, so you will need to
consent again then.

## 2. Run with review

```bash
export OPENAI_API_KEY=sk-...
starness run -i catalog/ops/gmail-draft-responder.star --ui catalog/ops/gmail-draft-responder.ui.json \
  --context '{"user_google_email": "me@gmail.com"}'
```

The review sheet shows the original email and an editable reply. **Send reply** sends exactly what is in the text
box. **Don't send** ends the run as `discarded`.

Optional context:

```json
{"model": "gpt-6-luna", "decision_model": "gpt-6-luna", "tone": "brief and warm",
 "signature": "-- Sam", "query": "in:inbox is:unread -from:me newer_than:1h", "review": true}
```

Notes on these settings:

- `model` and `decision_model` take any provider-neutral model name. Set that provider's API key env var (for
  example `GEMINI_API_KEY` for `gemini-2.5-flash`). Keys are resolved and scrubbed automatically.
- workspace-mcp already appends your Gmail settings signature. Only set `signature` if you don't have one, or you
  will get two.

Headless alternative, answering `awaiting_human` on stdin:

```bash
starness run catalog/ops/gmail-draft-responder.star --events-stdin --trace - --context '{"user_google_email": "me@gmail.com"}'
APPROVE                                                   # send the drafted reply as is
{"type":"APPROVE","reply_body":"Hi Ana, attached now."}   # send edited text instead
REJECT                                                    # send nothing
```

APPROVE with an empty `reply_body` is ignored.

## 3. Draft-only on a schedule

To only stage drafts, run with `"review": false` hourly to match the default `newer_than:1h` window:

```bash
# crontab: 0 * * * * cd /opt/replies && ./draft.sh >> draft.log 2>&1
OPENAI_API_KEY=sk-... starness run catalog/ops/gmail-draft-responder.star \
  --context '{"user_google_email": "me@gmail.com", "review": false}' --trace runs.jsonl
```

To keep reviewed runs waiting for a person across restarts, host the workflow with
`starness serve catalog/ops/gmail-draft-responder.star --ui catalog/ops/gmail-draft-responder.ui.json --db replies.db`
and start one instance per poll with `POST /machines/gmail_draft_responder/instances`, passing the same `context`.
