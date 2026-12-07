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

- **Inbound:** Each enabled channel listens for messages, maps `(channel, chat_id, thread_id)` to a deterministic Starness instance ID (`POST /machines/:machine/instances` with `idempotent: true`), and dispatches a `MESSAGE` event (`POST /machines/:machine/instances/:id/events`).
- **Slash commands:** `/approve`, `/reject [reason]`, and `/cancel` automatically map to `APPROVE`, `REJECT`, and `CANCEL` Starness events.
- **Outbound:** A per-instance SSE subscriber (`GET /machines/:machine/instances/:id/trace`) sends typing indicators on `service_started` and delivers replies via `SendMessage::reply_to` (preserving Slack/Discord/Email threading) whenever `reply` / `reply_text` / `last_reply` updates.

See the full per-channel setup walkthroughs in the Starness docs under **Channels**.
