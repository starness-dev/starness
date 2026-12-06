# Review one CV with recruiter oversight: setup

Companion to [`cv-review-queue.star`](cv-review-queue.star).

Each run reviews **one** CV, the Drive file you pass as `file_id`. The workflow does not watch a folder. To review a
batch, start one run per file (by hand, or from your own script that lists a folder with Drive `files.list`).

APIs used: Google Drive v3 `files.get` and `files.export`
([docs](https://developers.google.com/workspace/drive/api/guides/manage-downloads)) and Google Sheets v4
`spreadsheets.values.append` with `valueInputOption=RAW`
([docs](https://developers.google.com/workspace/sheets/api/reference/rest/v4/spreadsheets.values/append)).

## What can be reviewed

- Native Google Docs are exported as `text/plain`; `text/plain` and `text/markdown` files are downloaded as-is.
- Anything else (PDF, Word, images) and empty documents are **not parsed**. They go straight to the recruiter as
  `manual_review` with no score. To have a PDF or Word CV analyzed, open it in Drive with **Open with -> Google
  Docs** (or upload it with Drive's "Convert uploads" setting on) and pass the resulting Google Doc's ID.
- The model is told to answer `unknown` when the CV does not say something. In addition, a criterion is forced to
  `unknown` if its evidence quote does not appear in the CV text, and any requested criterion the model skipped is
  added as `unknown`. Extra criteria the model invents are dropped.
- Nothing is written to the sheet until the recruiter chooses Advance, Hold, or Decline. Cancel writes nothing.

## 1. Google Cloud project (one time)

1. In Google Cloud Console, enable the **Google Drive API** and the **Google Sheets API**.
2. Configure the OAuth consent screen (add yourself as a test user) and create an OAuth client of type **Desktop app**.
3. Get a refresh token with both scopes the workflow needs: `drive.readonly` (read the CV) and `spreadsheets`
   (append the review row). Open the printed URL, approve, then copy `code=` from the address bar it redirects to. The
   page itself will fail to load; that is expected.

```bash
export GOOGLE_CLIENT_ID=...apps.googleusercontent.com GOOGLE_CLIENT_SECRET=...
echo "https://accounts.google.com/o/oauth2/v2/auth?client_id=$GOOGLE_CLIENT_ID&redirect_uri=http://127.0.0.1:8765&response_type=code&access_type=offline&prompt=consent&scope=https://www.googleapis.com/auth/drive.readonly%20https://www.googleapis.com/auth/spreadsheets"
curl -s https://oauth2.googleapis.com/token -d grant_type=authorization_code -d code="$CODE" \
  -d client_id="$GOOGLE_CLIENT_ID" -d client_secret="$GOOGLE_CLIENT_SECRET" -d redirect_uri=http://127.0.0.1:8765 \
  | jq -r .refresh_token   # -> export GOOGLE_REFRESH_TOKEN=...
```

`gcloud auth print-access-token` is **not** enough: its default token does not carry the Drive and Sheets scopes.

## 2. Access token

The workflow reads `GOOGLE_ACCESS_TOKEN` on every Google request (sent as `Authorization: Bearer ...` and scrubbed from
traces). Access tokens expire after about an hour, so mint one right before starting `starness`:

```bash
export GOOGLE_ACCESS_TOKEN=$(curl -sf https://oauth2.googleapis.com/token -d grant_type=refresh_token \
  -d refresh_token="$GOOGLE_REFRESH_TOKEN" -d client_id="$GOOGLE_CLIENT_ID" -d client_secret="$GOOGLE_CLIENT_SECRET" \
  | jq -er .access_token)
export OPENAI_API_KEY=sk-...   # or the key for whichever provider you set in `model`
```

## 3. The review sheet

Create a spreadsheet with a tab named **`Candidates`** and this header row in `A1:I1`:

| A | B | C | D | E | F | G | H | I |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| CV file | CV link | Candidate | Email | Decision | Fit score | Unknown criteria | Parse status | Recruiter notes |

Each recruiter decision appends one row. `Fit score` is `manual_review` when no automated score exists. Values are
written with `RAW`, so text from a CV such as `=1+1` stays literal and is never evaluated as a formula. To use another
tab, pass `"sheet_range": "My Tab!A:I"`.

## 4. Run

```bash
starness run -i catalog/people_ops/cv-review-queue.star --ui catalog/people_ops/cv-review-queue.ui.json \
  --context '{"file_id": "<google doc id>", "spreadsheet_id": "<sheet id>", "role_title": "Senior Backend Engineer",
              "criteria": ["5+ years of backend development", "Production Go or Rust", "Led a team"]}'
```

Optional: `"model": "claude-sonnet-4-5"` (or any supported model) and `"max_chars"` (default 60000) in `--context`.

Headless, answering the recruiter gate on stdin:

```bash
starness run catalog/people_ops/cv-review-queue.star --context '{...}' --events-stdin --trace -
{"type":"ADVANCE","recruiter_notes":"Schedule a screen"}
{"type":"HOLD"}
{"type":"DECLINE","recruiter_notes":"Needs on-call experience"}
CANCEL
```

## Testing

`starness test catalog/people_ops/cv-review-queue_test.star` runs offline scenarios with stubbed Drive, Sheets, and
LLM responses. They check routing, the evidence and coverage guards, the recruiter gate, and the exact row sent to
Sheets. They make no Google or model calls, so they do not prove your token, scopes, or sheet are set up correctly;
do one real run against a test sheet for that.
