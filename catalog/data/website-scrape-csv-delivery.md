# Scrape Queued Websites and Deliver Structured Results: setup

Companion to [`website-scrape-csv-delivery.star`](website-scrape-csv-delivery.star).

Each run takes up to `batch_size` (default 20) pending URLs from a Google Sheets queue and works through them in
this order:

1. Fetch every page (4 at a time, 20 s timeout). Responses with status 401, 403 or 404, and responses that are not
   HTML, are marked `error: http_<status>` or `error: not_html`. A 429, a 5xx or a network error re-fetches only
   that URL, with a backoff of 2 s, 4 s and so on. A URL that still fails after `max_fetch_attempts` (default 3) is
   marked `retry: http_<status>` and is picked up again by the next run.
2. Extract each configured field with [`htmlq`](https://github.com/mgdm/htmlq). The page is passed on stdin; no
   shell is used and nothing is written to disk. Each selector must match once per record. If a page has zero
   matches, an empty cell, or fields with different match counts, it is marked `error: malformed`. No values are
   filled in.
3. Sort the rows by `sort_field`. Numbers sort by value, so `£9.99` comes before `£10.00`.
4. Deliver the batch to three sinks: the Sheets `Results` tab, a worksheet in an Excel workbook on OneDrive, and a
   Gmail message with `results.csv` attached.
5. Once all three sinks have acknowledged, write `status | detail | updated_at` to each queue row.

## Sheet layout

| Tab | Columns |
| --- | --- |
| `Queue` (header in row 1) | A `url` · B `status` (`""`, `pending` and `retry…` are picked up) · C `detail` · D `updated_at` |
| `Results` | Overwritten each run: `title, price, source_url` (one column per field, then the URL) |

Sheets and Excel receive a fixed range, `A1:<last col><output_row_cap + 1>`, padded with blanks. This clears any
rows left over from the previous run and makes a resend an idempotent overwrite rather than a duplicate append. A
batch that produces more rows than `output_row_cap` (default 500) fails with `row_cap_exceeded`, and nothing is
delivered. Both tabs hold the latest batch only. Earlier batches remain in the emailed CSVs and in the run trace.

## Fields

The defaults scrape [books.toscrape.com](https://books.toscrape.com) listing pages:

```json
{"fields": [
  {"name": "title", "selector": "article.product_pod h3 a", "attribute": "title"},
  {"name": "price", "selector": "article.product_pod .price_color"}
], "sort_field": "price"}
```

A field with `attribute` runs `htmlq --attribute <attr> <selector>`. A field without it runs
`htmlq --text <selector>`. `htmlq` prints one line per match, so a selector must match single-line values. A
multi-line match changes the line count, and the page is marked `malformed` rather than producing misaligned rows.

## Credentials

Tokens are minted by the caller for each run. They are sent as `Bearer` headers and scrubbed from traces.

- `GOOGLE_OAUTH_TOKEN`: one access token with the `https://www.googleapis.com/auth/spreadsheets` and
  `https://www.googleapis.com/auth/gmail.send` scopes. Exchange a refresh token at
  `https://oauth2.googleapis.com/token`, or use `gcloud auth print-access-token` with those scopes.
- `MS_GRAPH_TOKEN`: a Microsoft Graph delegated token with `Files.ReadWrite`. `excel_item_id` is the drive item ID of
  the workbook (from `GET /me/drive/root:/path/to/file.xlsx`). The `excel_sheet` worksheet must already exist.

Install `htmlq` with `cargo install htmlq` or `brew install htmlq`.

## Running

The queue is read without a lock, so run only one consumer at a time. From cron, put this in a script, because
crontab treats `%` as a newline:

```bash
flock -n /tmp/website-scrape.lock starness run catalog/data/website-scrape-csv-delivery.star \
  --context '{"spreadsheet_id": "1AbC...", "excel_item_id": "01XYZ...", "email_to": "ops@yourco.com"}' \
  --trace "runs/scrape-$(date +%s).jsonl"
```

If you need the operator gate described below, host the workflow with `starness serve --db` so that a waiting run
survives restarts.

## Partial delivery (`awaiting_reconcile`)

Sheets and Excel writes are retried with backoff (up to `max_export_attempts`, default 4) on network errors, 408,
429 and 5xx. Other 4xx responses, such as an expired token or a missing worksheet, go straight to the gate.

Sending through Gmail is not idempotent, so it is retried automatically only on an explicit 429 or 503. A timeout
or network error might have sent the message anyway, so the run stops at `awaiting_reconcile` and leaves every
queue row unchanged. The extracted rows and the list of sinks that already succeeded are kept. Choose one of these
events:

| Event | Effect |
| --- | --- |
| `CONFIRM_SENT` | You found the `[run_id]` subject in Gmail **Sent**. Gmail is recorded as delivered and the run continues to the queue update. |
| `RETRY` | Resends only the sinks that have not succeeded. Nothing is re-scraped. If Gmail is pending and you did not check Sent, this can send a second email. The `run_id` in the subject identifies the duplicate. |
| `ABANDON` | Ends the run as `failed`. Queue rows stay pending, so the next run scrapes them again. |

If the queue update itself fails, the run also waits here. `RETRY` resends that update, which is idempotent.
