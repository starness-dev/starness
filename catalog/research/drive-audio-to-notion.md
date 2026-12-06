# Transcribe and Summarize New Drive Audio: setup

Companion to [`drive-audio-to-notion.star`](drive-audio-to-notion.star).

Each run handles one Google Drive audio file. The run moves through these steps:

1. Read the file's Drive metadata. Unsupported formats, empty files, and files over 25 MB fail here, before any download.
2. Download and transcribe the file in one step. The audio goes to a private `mktemp -d` directory that is removed when
   the step exits, whether it succeeded, failed, or was cancelled. A retry downloads the file again, so no audio file is
   needed after this step.
3. Summarize the transcript with `model` (default `gpt-6-luna`).
4. Look up the target Notion data source by `Drive File ID`. If a page already exists, reuse it. If not, create one.

Tools you need: `sh`, `curl` (7.x or newer), and `starness`.

## Secrets

| Variable | Used for |
| :--- | :--- |
| `GOOGLE_DRIVE_ACCESS_TOKEN` | OAuth bearer token with the `drive.readonly` scope. It expires after about an hour, so mint a fresh one per run (see [`../knowledge/drive-docs-rag.md`](../knowledge/drive-docs-rag.md) for a refresh-token script). |
| `OPENAI_API_KEY` | `POST /v1/audio/transcriptions`, plus the summary when `model` is an OpenAI model. To summarize with another provider, set `model` (for example `"claude-sonnet-4-5"`) and export that provider's key. |
| `NOTION_TOKEN` | Internal integration secret. Share the target database with the integration (`•••` → **Connections**). |

The secrets are resolved only when a step runs. They are scrubbed from traces and never stored in context.

## Notion data source

The workflow uses Notion API version `2025-09-03`, so it addresses a **data source**, not a database. This works for
databases that have more than one data source. The data source needs these two properties:

- `Name`: the title property
- `Drive File ID`: a text (rich_text) property, used as the idempotency key

To find `data_source_id`, open the database settings in Notion and choose **Manage data sources → Copy data source ID**.
You can also call the API:

```bash
curl -s https://api.notion.com/v1/databases/$DATABASE_ID -H "Authorization: Bearer $NOTION_TOKEN" \
  -H "Notion-Version: 2025-09-03" | jq -r '.data_sources[] | "\(.id)  \(.name)"'
```

## Running

```bash
starness run catalog/research/drive-audio-to-notion.star --trace - \
  --context '{"file_id": "1Zx9QeYv4kTn2bWcR8sLmPaHd7uF3gJ0o", "data_source_id": "1f3c9c2e-5d8a-4b6f-9e1d-2c3b4a5f6e7d"}'
```

These context settings are optional:

| Setting | Default | Notes |
| :--- | :--- | :--- |
| `model` | `"gpt-6-luna"` | Model that writes the summary |
| `transcribe_model` | `"whisper-1"` | Also accepts `"gpt-4o-transcribe"` and `"gpt-4o-mini-transcribe"` |
| `max_attempts` | `6` | Retries per stage, with backoff of 2 s, 4 s, 8 s, and so on, capped at 5 min |

## Detecting new files

The chart does not watch Drive. Start one run per new file ID from whatever detects new files: a Drive
[`changes.watch`](https://developers.google.com/workspace/drive/api/guides/push) webhook, or a cron job that diffs
`files.list?q='<folder_id>' in parents and mimeType contains 'audio/'`. With `starness serve --db`, post one instance
per file. Starting the same file twice is safe, because the second run finds the existing page and reuses it
(`reused: true`).

## Outcomes

The final context reports the result:

- `done`: `page_id`, `url`, and `reused`
- `failed`: `stage` and `reason`

| Reason | Meaning |
| :--- | :--- |
| `invalid_input` | `file_id` or `data_source_id` is missing or contains characters outside `[A-Za-z0-9_-]` |
| `unsupported_format` | The file extension is not one of flac, m4a, mp3, mp4, mpeg, mpga, oga, ogg, wav, webm |
| `empty_audio` / `file_too_large` | The Drive file is 0 bytes or over 25 MB (checked in the metadata, and again by `curl --max-filesize` during download) |
| `transcription_rejected` | OpenAI returned a non-retryable 4xx, for example corrupt audio |
| `empty_transcript` | No speech was recognized, so no summary was written |
| `transcript_too_large` | The page would exceed Notion's limit of 100 child blocks or 500 KB per request |
| `drive_http_*` / `notion_http_*` | Permanent API errors, such as 401, 403, or a schema mismatch |
| `retries_exhausted:<stage>` | A temporary failure (404/429/5xx, timeout, or network) outlasted `max_attempts` |
| `cancelled` | A `CANCEL` event was received |
