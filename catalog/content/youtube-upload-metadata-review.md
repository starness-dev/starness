# Prepare and Schedule a YouTube Upload with AI Metadata: setup

Companion to [`youtube-upload-metadata-review.star`](youtube-upload-metadata-review.star).

Each run handles one video, identified by `video_id`. The run moves through these steps:

1. Load the video with `videos.list?part=snippet,status`. If the video is not `private`, or already has a
   `status.publishAt`, the run ends as `skipped` and nothing is written. A public video is never made private.
2. Draft a title (at most 100 characters), a description, and tags from the current title and description, using
   `model` (default `gpt-6-luna`).
3. Wait for a reviewer. The reviewer can edit any field and must enter `publish_at` in canonical UTC form,
   `YYYY-MM-DDTHH:MM:SSZ` (for example `2026-12-08T15:00:00Z`). Other formats, including offsets, are rejected at
   the form.
4. Read the local clock (`date -u`) right before every write, retries included. If `publish_at` is no longer in the
   future, the run goes back to review with a message instead of writing. YouTube publishes a video immediately when
   `publishAt` is in the past.
5. Call `videos.update?part=snippet,status` with `privacyStatus: private` and `publishAt`. Write requests are retried
   on 429, 5xx, and network errors, with backoff of 2 s, 4 s, 8 s, and so on, up to `max_attempts` (default 4). A 4xx,
   such as 400 for an impossible date, ends the run as `failed`.

Tools you need: `curl`, `jq`, `date`, and `starness`.

## What the update writes

`videos.update` replaces the `snippet` and `status` parts and resets any writable field you omit. The PUT therefore
re-sends what the video already had: `categoryId`, `defaultLanguage`, and `defaultAudioLanguage` in the snippet, and
`embeddable`, `license`, `publicStatsViewable`, `selfDeclaredMadeForKids`, and `containsSyntheticMedia` in the status.
Other parts, such as `localizations` and `recordingDetails`, are not in `part=`, so the update does not touch them.
See the [`videos.update` reference](https://developers.google.com/youtube/data/reference/rest/v3/videos/update).

These values are a snapshot from step 1. If someone edits the video in YouTube Studio while the review is open, the
PUT overwrites those edits. A retried PUT sends the same body as the first one. Do not start two runs for the same
video; see [Triggering](#triggering).

## 1. Google OAuth client (one time)

1. In Google Cloud Console, enable **YouTube Data API v3**, configure the OAuth consent screen (add the channel owner
   as a test user), and create an OAuth client of type **Desktop app**.
2. Sign in as the channel owner, or as a manager of the channel, and get a refresh token with the
   `youtube.force-ssl` scope. Open the URL, approve, then copy `code=` from the address bar it redirects to. The page
   itself will fail to load; that is expected. On a Brand Account, choose the channel when Google asks.

```bash
export YT_CLIENT_ID=...apps.googleusercontent.com YT_CLIENT_SECRET=...
echo "https://accounts.google.com/o/oauth2/v2/auth?client_id=$YT_CLIENT_ID&redirect_uri=http://127.0.0.1:8765&response_type=code&access_type=offline&prompt=consent&scope=https://www.googleapis.com/auth/youtube.force-ssl"
curl -s https://oauth2.googleapis.com/token -d grant_type=authorization_code -d code="$CODE" \
  -d client_id="$YT_CLIENT_ID" -d client_secret="$YT_CLIENT_SECRET" -d redirect_uri=http://127.0.0.1:8765 \
  | jq -r .refresh_token   # -> export YT_REFRESH_TOKEN=...
```

## 2. Access token that stays fresh during long reviews

Access tokens expire after about an hour, and a review can take longer. Set `token_file` and keep that file fresh.
The workflow reads the file again on every YouTube request, so a refreshed token is used without a restart. The value
is sent as `Authorization: Bearer ...` and scrubbed from traces.

```bash
#!/bin/sh
# yt-token.sh: refresh every 45 minutes; write-then-rename so a request never reads a half-written file.
umask 077
while true; do
  curl -sf https://oauth2.googleapis.com/token -d grant_type=refresh_token -d refresh_token="$YT_REFRESH_TOKEN" \
    -d client_id="$YT_CLIENT_ID" -d client_secret="$YT_CLIENT_SECRET" | jq -er .access_token > yt-token.tmp \
    && mv yt-token.tmp "$HOME/.config/yt-token"
  sleep 2700
done
```

For short runs you can leave `token_file` empty and export `YOUTUBE_ACCESS_TOKEN` instead. Environment variables are
read once when `starness` starts, so a run that waits longer than the token's lifetime fails with HTTP 401.

The LLM key comes from the environment: `OPENAI_API_KEY` for the default model, or the key for whatever `model` you
choose (for example `GEMINI_API_KEY` with `"model": "gemini-2.5-flash"`).

## 3. Run

```bash
./yt-token.sh &
starness run catalog/content/youtube-upload-metadata-review.star -i \
  --ui catalog/content/youtube-upload-metadata-review.ui.json \
  --context '{"video_id": "dQw4w9WgXcQ", "token_file": "'"$HOME"'/.config/yt-token"}'
```

The video ID is the `v=` part of the watch URL, or the ID shown in YouTube Studio.

Headless, answering the review on stdin:

```bash
starness run catalog/content/youtube-upload-metadata-review.star --events-stdin --trace - \
  --context '{"video_id": "dQw4w9WgXcQ", "token_file": "'"$HOME"'/.config/yt-token"}'
{"type":"APPROVE","publish_at":"2026-12-08T15:00:00Z"}
{"type":"APPROVE","title":"New title","tags_text":"rust, cli","publish_at":"2026-12-08T15:00:00Z"}
REJECT
CANCEL
```

`APPROVE` keeps the drafted title, description, and tags unless the event overrides them.

## Triggering

The chart handles one video and does not scan the channel. To process new uploads every day, list the private videos
in the channel's uploads playlist (`playlistItems.list?playlistId=UU...`) and start one instance per video ID against
`starness serve --db`. The database keeps waiting reviews and backoff timers across restarts. Use a stable instance ID
with `"idempotent": true` so that the same video never gets a second concurrent run:

```bash
starness serve catalog/content/youtube-upload-metadata-review.star \
  --ui catalog/content/youtube-upload-metadata-review.ui.json --db yt.db --bind 127.0.0.1:8080
curl -s -X POST http://127.0.0.1:8080/machines/youtube_upload_metadata_review/instances -H 'content-type: application/json' \
  -d '{"id": "yt-'"$VIDEO_ID"'", "idempotent": true, "context": {"video_id": "'"$VIDEO_ID"'", "token_file": "'"$HOME"'/.config/yt-token"}}'
# Review in Web Studio: http://127.0.0.1:8080/ui
```

A video that was already scheduled by an earlier run is skipped in step 1.

## Outcomes

| Final state | Context |
| :--- | :--- |
| `scheduled` | `video_id`, `title`, `publish_at` |
| `skipped` | `reason`: `not_private_or_already_scheduled` or `rejected` |
| `failed` | `error`: a YouTube HTTP error, `Video not found: <id>`, an LLM or network error after retries, or `Cancelled` |
