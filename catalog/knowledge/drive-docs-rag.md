# Grounded Answers from Company Drive Documents: setup

Companion to [`drive-docs-rag.star`](drive-docs-rag.star).

The workflow is a long-running service with two inputs:

- `DRIVE_FILE_CHANGED {file_id, file_name, mime_type}` re-indexes one Drive file.
- `ASK_QUESTION {question}` answers from the indexed passages.

It does **not** watch Drive by itself. You send `DRIVE_FILE_CHANGED` for each file you want indexed, by hand or from your
own relay (for example, a script that polls the Drive `changes.list` API). There is no automatic sync.

APIs used: Google Drive v3 file download/export
([docs](https://developers.google.com/workspace/drive/api/guides/manage-downloads)), Gemini `gemini-embedding-001`
`embedContent` / `batchEmbedContents` ([docs](https://ai.google.dev/api/embeddings)), and the Pinecone **legacy
Vectors API** (`/vectors/delete`, `/vectors/upsert`, `/query`, `X-Pinecone-Api-Version: 2026-07`,
[docs](https://docs.pinecone.io/guides/legacy/vectors-api/delete-vectors)).

## What gets indexed

- Native Google Docs (`application/vnd.google-apps.document`) are exported as `text/plain`.
- Any other file is downloaded as-is (`?alt=media`). Use this only for plain-text or Markdown files. PDFs, Word files,
  and spreadsheets are not parsed; convert them to Google Docs first.
- Text is whitespace-normalized and split into 1,200-character chunks that start every 1,000 characters (200
  characters of overlap). A file that would produce more than 100 chunks (about 100,000 characters) is rejected
  before anything is deleted, because one Gemini batch request takes at most 100 texts.
- Vector IDs are `{file_id}#chunk_{i}`. Metadata holds `file_id`, `file_name`, `chunk_index`, and `text`.

**Re-indexing is not atomic.** All of a file's vectors are deleted (metadata filter on `file_id`), then the new ones are
upserted. If the delete fails, nothing is upserted and the old vectors stay. If the upsert fails (or you `CANCEL`)
after the delete succeeded, the file is missing from the index until you send `DRIVE_FILE_CHANGED` again. A file that
is now empty only has its vectors deleted. Pinecone is eventually consistent, so a query just after re-indexing may
briefly return old chunks.

## How answers are checked

1. Matches scoring below `min_score` (default 0.6) are dropped. If none remain, the assistant declines.
2. A calibrated Gemini decision asks whether the passages are enough to answer. Anything other than a non-refused
   "yes" at probability 0.75 or higher is declined.
3. The answer model must cite passage IDs with verbatim quotes. The whole answer is rejected
   (`status = "unverified_citations"`) if it has no citations, or if any citation names a passage that was not
   retrieved or quotes text that is not in that passage. File names in `citations` come from Pinecone metadata, not
   from the model.

These checks confirm that the sources are real. They cannot prove that every sentence of the answer follows from them.

## 1. Credentials

```bash
export GEMINI_API_KEY=...        # https://aistudio.google.com/apikey (embeddings, evidence gate, default answer model)
export PINECONE_API_KEY=...      # Pinecone console -> API keys
export GOOGLE_DRIVE_ACCESS_TOKEN=ya29...
```

`GOOGLE_DRIVE_ACCESS_TOKEN` is an OAuth access token with the `https://www.googleapis.com/auth/drive.readonly` scope.
For a quick test, get one from the [OAuth 2.0 Playground](https://developers.google.com/oauthplayground) (select
"Drive API v3 -> drive.readonly", then "Exchange authorization code for tokens"). For a lasting setup, create a
Desktop OAuth client and refresh the token the same way as in
[`../ops/gmail-label-triage.md`](../ops/gmail-label-triage.md), using the `drive.readonly` scope. Access tokens expire
after about an hour; restart `starness` with a fresh one.

## 2. Pinecone index (one time)

Create a dense **legacy vector index** with dimension 768 and the cosine metric. Document indexes and integrated
(hosted-embedding) indexes will not work with this workflow.

```bash
pc index create --name company-docs --vector-type dense --dimension 768 --metric cosine --cloud aws --region us-east-1
pc index describe --name company-docs   # copy the host, e.g. company-docs-abc123.svc.aped-4627-b74a.pinecone.io
```

## 3. Run

```bash
starness run catalog/knowledge/drive-docs-rag.star -i --ui catalog/knowledge/drive-docs-rag.ui.json \
  --context '{"pinecone_host": "company-docs-abc123.svc.aped-4627-b74a.pinecone.io"}'
```

Headless, with events on stdin:

```bash
starness run catalog/knowledge/drive-docs-rag.star --events-stdin --trace - \
  --context '{"pinecone_host": "company-docs-abc123.svc.aped-4627-b74a.pinecone.io"}'
{"type":"DRIVE_FILE_CHANGED","file_id":"1AbC...","file_name":"PTO Policy","mime_type":"application/vnd.google-apps.document"}
{"type":"ASK_QUESTION","question":"How many vacation days carry over into next year?"}
```

The file ID is the part of the Drive URL after `/d/`.

Optional context: `namespace` (default `company-docs`), `top_k` (6), `min_score` (0.6), and `model`
(`gemini-2.5-flash`; for example `{"model": "claude-sonnet-4-5"}` with `ANTHROPIC_API_KEY` set).

For a durable service that your relay can post events to, use `starness serve` (see the starness skill's
`references/serve-and-ops.md`).
