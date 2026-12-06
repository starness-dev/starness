# Process Queued Google Maps Prospect Searches: setup

Companion to [`maps-place-lead-queue.star`](maps-place-lead-queue.star).

Each run reads pending search jobs (a term and a location) from a Google Sheet. It searches each job with the
[Places API (New) Text Search](https://developers.google.com/maps/documentation/places/web-service/reference/rest/v1/places/searchText)
endpoint and appends businesses not already listed to a Results sheet. Then it marks each job row as finished.

1. **load_queue**: one [`values:batchGet`](https://developers.google.com/workspace/sheets/api/guides/values) call reads
   the queue and the place IDs already in Results.
2. **searching**: up to `batch_size` jobs are searched in parallel, at most 4 at a time.
3. **appending**: new places are deduplicated by place ID (against Results and within the run) and written with
   `values:append`. This step is skipped when there are no new places.
4. **marking**: `values:batchUpdate` writes `done` or `error: <http status>` plus a timestamp to each searched row.
5. **backing_off**: jobs that got a 429, a 5xx, or a network error are searched again after 2 s, 4 s, 8 s, and so on,
   capped at `max_delay_ms`. Only those jobs are searched again. Jobs that still fail after `max_retries` retries are
   marked `error: quota_exhausted` (429) or `error: retries_exhausted`.

Rows are appended before statuses are written. If a run dies between the two steps, the next run searches those jobs
again, and deduplication against Results column A keeps the sheet free of duplicate rows.

**Limit:** each job reads only the first page of Text Search results, so it gets at most 20 places, and the job is
still marked `done`. The workflow does not follow `nextPageToken`. To cover more ground, queue narrower jobs: split a
city into neighborhoods or ZIP codes, or a broad term into subcategories.

## Spreadsheet layout

Create one spreadsheet with two tabs. Row 1 of each tab is a header, and data starts on row 2.

| Tab | Columns |
| :--- | :--- |
| `Queue` | A `term` · B `location` · C `status` · D `updated_at` |
| `Results` | A `place_id` · B `name` · C `address` · D `phone` · E `website` · F `rating` · G `rating_count` · H `maps_url` · I `source_query` · J `queue_row` |

A Queue row is picked up when both `term` and `location` are filled in and `status` is empty, `pending`, or `retry`.
To search a row again, set its status back to `retry`.

You can rename the tabs with `queue_sheet` / `results_sheet`, but the names may only contain letters, digits, and `_`.
They are placed in request URLs as-is, so the run fails before making any request if a name contains anything else.

## Secrets

| Variable | Used for |
| :--- | :--- |
| `GOOGLE_MAPS_API_KEY` | A Maps Platform API key with **Places API (New)** enabled on a billing-enabled project. It is sent only in the `X-Goog-Api-Key` header. |
| `GOOGLE_SHEETS_TOKEN` | An OAuth2 access token with the `https://www.googleapis.com/auth/spreadsheets` scope. Enable the **Google Sheets API** in the token's project and share the spreadsheet (Editor) with the token's principal. Tokens expire after about an hour, so mint one per run (see below). |

Secrets are resolved only when a request is sent. They are scrubbed from traces and never stored in context.

A service account is the simplest token source. Share the sheet with the service account's email, give your own
account `roles/iam.serviceAccountTokenCreator` on that service account, and mint a token with:

```bash
gcloud auth print-access-token --impersonate-service-account=leads-bot@PROJECT_ID.iam.gserviceaccount.com \
  --scopes=https://www.googleapis.com/auth/spreadsheets
```

## Running

```bash
starness run catalog/sales/maps-place-lead-queue.star --trace - --context '{"spreadsheet_id": "1AbC...xyz"}'
```

These context settings are optional:

| Setting | Default | Notes |
| :--- | :--- | :--- |
| `queue_sheet` / `results_sheet` | `"Queue"` / `"Results"` | Tab names (letters, digits, `_`) |
| `batch_size` | `10` | Jobs searched per pass. Remaining jobs run in later passes of the same run. |
| `max_retries` | `3` | Backoff retries per job on 429 / 5xx / network errors |
| `base_delay_ms` / `max_delay_ms` | `2000` / `60000` | Exponential backoff base and cap |
| `run_at` | Sheets `Date` header | Timestamp written to Queue column D |

The run ends in `done` or `failed`. The final context holds `processed`, `appended`, `errored`, `retried_exhausted`,
and `error`. A failed Sheets read or write records the HTTP status and response body in `error`.

## Scheduling

The workflow has no built-in timer, and `starness serve` does not schedule runs. Save this as
`run-lead-queue.sh` and make it executable:

```sh
#!/bin/sh
set -eu
cd /path/to/repo
export GOOGLE_MAPS_API_KEY="$(cat /etc/leads/maps-api-key)"
export GOOGLE_SHEETS_TOKEN="$(gcloud auth print-access-token \
  --impersonate-service-account=leads-bot@PROJECT_ID.iam.gserviceaccount.com \
  --scopes=https://www.googleapis.com/auth/spreadsheets)"
mkdir -p runs
starness run catalog/sales/maps-place-lead-queue.star \
  --context "{\"spreadsheet_id\": \"1AbC...xyz\", \"run_at\": \"$(date -u +%Y-%m-%dT%H:%M:%SZ)\"}" \
  --trace "runs/$(date -u +%Y%m%dT%H%M%SZ).jsonl"
```

Then run it hourly from cron:

```
0 * * * * /path/to/run-lead-queue.sh >> /var/log/lead-queue.log 2>&1
```

Each run's JSONL trace records every request and status, with secrets scrubbed.
