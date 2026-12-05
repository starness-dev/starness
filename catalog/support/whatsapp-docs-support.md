# WhatsApp Support Answers from Product Docs: setup

Companion to [`whatsapp-docs-support.star`](whatsapp-docs-support.star).

Each run handles **one inbound WhatsApp message** and ends after one reply. The workflow does not receive webhooks
itself. A small adapter you run must verify Meta's webhook, then start one run per entry in
`entry[].changes[].value.messages[]` (see [Webhook adapter](#4-webhook-adapter)).

APIs used:

- WhatsApp Business Cloud API (Graph v21.0): [retrieve media URL](https://www.postman.com/meta/whatsapp-business-platform/request/ptjyi84/retrieve-media-url)
  `GET /{media_id}`, [download media](https://www.postman.com/meta/whatsapp-business-platform/request/zsq66eh/download-media)
  (authenticated `GET` on the returned URL), and [send message](https://developers.facebook.com/docs/whatsapp/cloud-api/reference/messages)
  `POST /{phone_number_id}/messages`.
- Google Drive v3 [`files.export`](https://developers.google.com/workspace/drive/api/reference/rest/v3/files/export)
  with `mimeType=text/plain`, which returns the Google Doc as plain text, including table text. If the doc has several tabs, check that the export contains every tab you need.
- An LLM through `@starness/llm` (default `gpt-6-luna`) and an OpenAI decision model through `openai_decision()`.

## How replies are checked

1. The whole product doc (up to 300,000 characters) goes to the drafting model. There is no vector store, so this
   suits a single product doc of normal size. A bigger doc fails the run with a clear `error`.
2. The draft must set `answerable` and name a `cited_section` that matches a line of the doc exactly (the heading).
   An invented section name causes an escalation (`unverified_citation`).
3. A calibrated OpenAI decision checks that every claim is supported (`grounded` at probability 0.85 or higher) and that the
   request is a plain docs question (`disposition = answer`).
4. Grounded replies end with `Source: <section heading>`, so the customer sees the citation.

Every other case sends: *"Sorry, I couldn't find a reliable answer to that in our product documentation. For help,
please contact `<support_contact>`."* No ticket is opened and no agent is notified. To get handoffs, watch for runs
with `outcome = "escalated"` (`starness serve` lists them) and route them to your helpdesk.

`escalation_reason` is one of `unsupported_message`, `unclear_attachment`, `not_in_docs`, `unverified_citation`,
`out_of_scope`, `not_grounded`, or `low_confidence`.

## Supported messages and models

| WhatsApp type | Accepted | Needs a model that accepts |
| :--- | :--- | :--- |
| `text` | non-empty body | text |
| `image` | any `image/*` (WhatsApp sends JPEG/PNG) | image input |
| `document` | `application/pdf` only | PDF input |
| `audio` (voice notes) | any `audio/*`; voice notes are `audio/ogg; codecs=opus` | **OGG/Opus audio input** |

Stickers, video, location, contacts, and non-PDF documents are escalated as `unsupported_message`.

The default OpenAI model handles text, images, and PDFs. OpenAI chat models do **not** accept OGG/Opus voice notes, so a
voice note fails at `extracting_media`. If you need voice, use a Gemini model, which accepts `audio/ogg`:
`--context '{"model": "gemini-2.5-flash", ...}'` with `GEMINI_API_KEY` set. Voice support has only been tested with
offline stubs. Send a real voice note through your chosen model before you tell customers it works.

Media is downloaded with `curl` (up to 20 MiB), base64-encoded, and kept in `context.media_b64` only until extraction
finishes. It is cleared on success, on failure, and on `CANCEL`. No temp files are written.

## 1. Prerequisites

- `sh`, `curl`, `base64`, and `tr` on `PATH` (standard on macOS and Linux). They are only used to download media.
- `starness` (see the starness skill).

## 2. Credentials

```bash
export WHATSAPP_ACCESS_TOKEN=EAAG...      # Meta system-user token, whatsapp_business_messaging permission
export GOOGLE_DOCS_ACCESS_TOKEN=ya29...   # Google OAuth token, drive.readonly scope
export OPENAI_API_KEY=sk-...              # drafting/extraction (default model) and the decision gate
# export GEMINI_API_KEY=...               # only if you set "model" to a Gemini model (needed for voice)
```

**WhatsApp.** In [Meta for Developers](https://developers.facebook.com/apps), create a Business app and add the
WhatsApp product. Copy the **Phone number ID** from *WhatsApp -> API Setup*. The temporary token on that page lasts
24 hours. For a lasting one, open *Business Settings -> System users*, add a system user, assign the app and the WhatsApp
account, and generate a token with `whatsapp_business_messaging` (plus `whatsapp_business_management` if you
manage templates). The same token reads media and sends replies. Replies are free-form text, so they only work
within 24 hours of the customer's last message, which is always the case when you reply to an inbound message.

**Google Docs.** Share the product doc with the Google account you authorize. Get an OAuth access token with the
`https://www.googleapis.com/auth/drive.readonly` scope. For a quick test, use the
[OAuth 2.0 Playground](https://developers.google.com/oauthplayground) (*Drive API v3 -> drive.readonly*). For a lasting
setup, refresh the token the same way as in [`../ops/gmail-label-triage.md`](../ops/gmail-label-triage.md), using
`drive.readonly`. Access tokens expire after about an hour.

## 3. Run one message

```bash
starness run catalog/support/whatsapp-docs-support.star --trace - --context '{
  "doc_id": "1AbC...", "phone_number_id": "106540352242922", "support_contact": "help@acme.io",
  "message": {"from": "15551234567", "id": "wamid.HBg...", "type": "text", "text": {"body": "How do I reset my device?"}}}'
```

`doc_id` is the part of the Doc URL after `/d/`. Optional: `model` (default `gpt-6-luna`).

## 4. Webhook adapter

Host the workflow with `starness serve catalog/support/whatsapp-docs-support.star --db starness.db --bind 127.0.0.1:8080`.
Point the WhatsApp webhook (subscribed to `messages`) at your own small endpoint. That endpoint must:

1. Answer Meta's `GET` verification (`hub.mode`, `hub.verify_token`, echo `hub.challenge`), and check
   `X-Hub-Signature-256` on each `POST`.
2. Skip `statuses` updates. For each item in `value.messages[]`, start a run:

```bash
curl -s -X POST http://127.0.0.1:8080/machines/whatsapp_docs_support/instances -H 'content-type: application/json' \
  -d '{"id": "<message.id>", "idempotent": true, "context": {"doc_id": "...", "phone_number_id": "<value.metadata.phone_number_id>",
       "support_contact": "help@acme.io", "message": <message object>}}'
```

3. Return `200` right away. Meta retries webhooks, and using the `wamid` as an idempotent instance ID means a retried
   delivery does not answer twice.
