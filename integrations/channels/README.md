# `starness-channels`

Multi-channel messaging bridge for [`starness serve`](../../docs/src/content/docs/operations/serve.mdx), built on [`zeroclaw-channels`](https://crates.io/crates/zeroclaw-channels).

Connect **Telegram, Slack, Discord, WhatsApp Cloud, iMessage (macOS), Matrix, Email (IMAP/SMTP), and Webhooks** to any channel-agnostic `.star` workflow hosted by `starness serve` — with zero channel polling code inside your statecharts.

## Quickstart

1. Start your workflow with `starness serve`:

   ```bash
   starness serve workflow.star --bind 127.0.0.1:8080 --db starness.db
   ```

2. Copy `channels.example.toml` to `channels.toml`, enable one or more channels, and store machine-scoped tokens in your OS Keychain (`starness secrets set --machine starness_claw TELEGRAM_BOT_TOKEN`) or environment.

3. Validate config and secrets, then run the bridge:

   ```bash
   cd integrations/channels
   cargo run -- check --config channels.toml
   cargo run -- run --config channels.toml
   ```

## How It Works

- **Pure transport inbound:** Each enabled channel listens for messages, maps `(channel, chat_id, thread_id)` to a deterministic Starness instance ID (`POST /machines/:machine/instances` with `idempotent: true`), and dispatches `routing.message_event` (default `MESSAGE`) with `text` and a unique `turn_id` (`POST /machines/:machine/instances/:id/events`). There is no bridge-level slash-command interception; `.star` workflows parse commands or approvals directly from `ev["text"]`.
- **Outbound & cursor resume:** A per-instance SSE subscriber (`GET /machines/:machine/instances/:id/trace?after=<seq>` with `Last-Event-ID`) routes replies, typing indicators, and reactions using `turn_id` correlation (falling back to the latest turn when omitted). When `routing.state_path` is set, active session cursors persist locally in an atomic `0600` JSON file for restart recovery and are cleaned up automatically once an instance completes or returns `404`.
- **Bearer auth:** Set `server.auth_token` (Keychain or env ref, validated by `starness-channels check`) or pass `--auth-token` / `STARNESS_SERVE_TOKEN` to authenticate against a protected `starness serve` instance.

See the full per-channel setup walkthroughs in the Starness docs under **Channels**.
