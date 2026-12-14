//! Multi-channel messaging bridge for `starness serve`.
//!
//! Connects messaging platforms powered by `zeroclaw-channels` (Telegram, Slack,
//! Discord, WhatsApp Cloud, iMessage, Matrix, Email, and Webhooks) to any
//! Starness workflow hosted by `starness serve` over HTTP + SSE.

pub mod bridge;
pub mod config;
pub mod discord;
pub mod registry;
pub mod secrets;
pub mod starness_client;
