# Setup: YouTube Video Summarizer & Analysis

## Prerequisites
- [`yt-dlp`](https://github.com/yt-dlp/yt-dlp#installation) on your `PATH` (e.g., `brew install yt-dlp` or `uv tool install yt-dlp`) to fetch public caption tracks.

## 1. Get API Keys
1. **YouTube Data API v3 key** *(API key only — no OAuth needed)*:
   - Open [Google Cloud Console → APIs & Services](https://console.cloud.google.com/apis/library) and enable **YouTube Data API v3**.
   - Go to **APIs & Services → Credentials → Create Credentials → API key** and copy the key.
2. **LLM provider key**: Set the API key matching `ctx.model` (default `gpt-6-luna` → `OPENAI_API_KEY`).

```bash
starness secrets set YOUTUBE_API_KEY
starness secrets set OPENAI_API_KEY
```

## 2. Run
```bash
starness run catalog/research/youtube-video-summarizer.star \
  --context '{"video_id": "dQw4w9WgXcQ"}'
```
