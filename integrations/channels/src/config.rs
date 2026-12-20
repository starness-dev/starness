//! Configuration schema for `starness-channels` (`channels.toml`).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Top-level `channels.toml` configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChannelsFile {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub routing: RoutingConfig,
    #[serde(default)]
    pub channels: ChannelsConfig,
}

/// Connection settings for the target `starness serve` daemon.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    /// Base URL of `starness serve` (default: `http://127.0.0.1:8080`).
    #[serde(default = "default_server_url")]
    pub url: String,
    /// Target Starness machine ID registered on `starness serve`.
    #[serde(default = "default_machine")]
    pub machine: String,
    /// Optional initial JSON context merged when creating a new instance.
    #[serde(default)]
    pub initial_context: Option<serde_json::Value>,
    /// Optional bearer token sent as `Authorization: Bearer <token>` on protected `starness serve` routes.
    /// Supports `${ENV_VAR}`, `env:ENV_VAR`, `keychain:KEY`, or literal values (resolved in `main.rs`).
    #[serde(default)]
    pub auth_token: Option<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            url: default_server_url(),
            machine: default_machine(),
            initial_context: None,
            auth_token: None,
        }
    }
}

fn default_server_url() -> String {
    "http://127.0.0.1:8080".to_string()
}

fn default_machine() -> String {
    "starness_claw".to_string()
}

/// Event & reply mapping between messaging channels and Starness statecharts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingConfig {
    /// Event type sent for ordinary inbound chat messages (default: `"MESSAGE"`).
    #[serde(default = "default_message_event")]
    pub message_event: String,
    /// Outbound `emit_event(event = ...)` name that sends a reply message (default: `"REPLY"`).
    #[serde(default = "default_reply_event")]
    pub reply_event: String,
    /// Optional fallback context field names inspected on transitions for legacy charts
    /// that update context instead of calling `emit_event(event = "REPLY", ...)`.
    #[serde(default = "default_reply_fields")]
    pub reply_fields: Vec<String>,
    /// Optional list of state names that trigger an outbound reply when entered.
    /// When empty, any transition that updates a reply field (or produces a final `output`)
    /// sends the reply.
    #[serde(default)]
    pub reply_states: Vec<String>,
    /// When `true`, send typing indicators while a workflow `invoke` service is running.
    #[serde(default = "default_true")]
    pub typing_indicators: bool,
    /// When `true`, map configured slash commands (default `/approve`, `/reject [reason]`,
    /// `/cancel`) to Starness events. Set to `false` to disable interception completely.
    #[serde(default = "default_true")]
    pub slash_commands: bool,
    /// Mapping from slash command prefix (e.g. `"/approve"`) to Starness event name
    /// (e.g. `"APPROVE"`). Defaults to `/approve -> APPROVE`, `/reject -> REJECT`,
    /// `/cancel -> CANCEL`. Set to `{}` to disable all command mappings.
    #[serde(default = "default_slash_command_map")]
    pub slash_command_map: BTreeMap<String, String>,
    /// Whether to isolate Starness instances per platform thread (`thread_ts`).
    #[serde(default = "default_true")]
    pub thread_sessions: bool,
    /// Optional local state directory for channels that persist sync state (e.g. Matrix).
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    /// Optional bridge-local JSON file storing session-to-instance mappings and SSE delivery
    /// cursors so restarts resume cleanly without requiring channel state in `starness serve`.
    #[serde(default)]
    pub state_path: Option<PathBuf>,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            message_event: default_message_event(),
            reply_event: default_reply_event(),
            reply_fields: default_reply_fields(),
            reply_states: Vec::new(),
            typing_indicators: true,
            slash_commands: true,
            slash_command_map: default_slash_command_map(),
            thread_sessions: true,
            state_dir: None,
            state_path: None,
        }
    }
}

/// Default slash-command -> Starness event mapping (backwards-compatible with v1 defaults).
pub fn default_slash_command_map() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("/approve".to_string(), "APPROVE".to_string()),
        ("/reject".to_string(), "REJECT".to_string()),
        ("/cancel".to_string(), "CANCEL".to_string()),
    ])
}

impl RoutingConfig {
    /// Matches `content` against the active slash-command configuration.
    /// Returns `(event_type, trailing_args)` when matched, or `None` when disabled or unmatched.
    pub fn match_slash_command<'a>(&self, content: &'a str) -> Option<(&str, &'a str)> {
        if !self.slash_commands || self.slash_command_map.is_empty() {
            return None;
        }
        let trimmed = content.trim();
        let (cmd, rest) = match trimmed.find(char::is_whitespace) {
            Some(idx) => (&trimmed[..idx], trimmed[idx..].trim()),
            None => (trimmed, ""),
        };
        if !cmd.starts_with('/') {
            return None;
        }
        if let Some(event_name) = self.slash_command_map.get(cmd) {
            return Some((event_name.as_str(), rest));
        }
        if let Some(without_slash) = cmd.strip_prefix('/')
            && let Some(event_name) = self.slash_command_map.get(without_slash)
        {
            return Some((event_name.as_str(), rest));
        }
        None
    }
}

fn default_message_event() -> String {
    "MESSAGE".to_string()
}

fn default_reply_event() -> String {
    "REPLY".to_string()
}

fn default_reply_fields() -> Vec<String> {
    vec![
        "reply".to_string(),
        "reply_text".to_string(),
        "last_reply".to_string(),
    ]
}

fn default_true() -> bool {
    true
}

/// All supported messaging channel configurations.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChannelsConfig {
    #[serde(default)]
    pub telegram: Option<TelegramChannelConfig>,
    #[serde(default)]
    pub slack: Option<SlackChannelConfig>,
    #[serde(default)]
    pub discord: Option<DiscordChannelConfig>,
    #[serde(default)]
    pub whatsapp: Option<WhatsAppChannelConfig>,
    #[serde(default)]
    pub imessage: Option<IMessageChannelConfig>,
    #[serde(default)]
    pub matrix: Option<MatrixChannelConfig>,
    #[serde(default)]
    pub email: Option<EmailChannelConfig>,
    #[serde(default)]
    pub webhook: Option<WebhookChannelConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_alias")]
    pub alias: String,
    /// Bot token from @BotFather (supports `${TELEGRAM_BOT_TOKEN}` or `keychain:TELEGRAM_BOT_TOKEN`).
    pub bot_token: String,
    /// Allowed Telegram user IDs or usernames (`["*"]` allows all; empty enables pairing mode).
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// In group chats, only respond when explicitly mentioned.
    #[serde(default)]
    pub mention_only: bool,
    /// When `true`, let `zeroclaw-channels` add automatic ACK reactions on inbound messages.
    /// Defaults to `false` so workflows control reactions explicitly via `emit_event(event = "REACT", ...)`.
    #[serde(default)]
    pub ack_reactions: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlackChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_alias")]
    pub alias: String,
    /// Slack Bot User OAuth Token (`xoxb-...`, supports `${SLACK_BOT_TOKEN}` or `keychain:...`).
    pub bot_token: String,
    /// Slack App-Level Token (`xapp-...`) for Socket Mode.
    #[serde(default)]
    pub app_token: Option<String>,
    /// Slack channel IDs to listen in (empty = all channels the bot is invited to).
    #[serde(default)]
    pub channel_ids: Vec<String>,
    /// Allowed Slack user IDs (`["*"]` allows all).
    #[serde(default)]
    pub allowed_users: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscordChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_alias")]
    pub alias: String,
    /// Discord Bot token (supports `${DISCORD_BOT_TOKEN}` or `keychain:...`).
    pub bot_token: String,
    /// Discord guild (server) IDs to listen in.
    #[serde(default)]
    pub guild_ids: Vec<String>,
    /// Allowed Discord user IDs (`["*"]` allows all).
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// Whether to accept messages authored by other bots.
    #[serde(default)]
    pub listen_to_bots: bool,
    /// Only respond when the bot is mentioned in guild channels.
    #[serde(default)]
    pub mention_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhatsAppChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_alias")]
    pub alias: String,
    /// Meta WhatsApp Cloud API permanent/system access token.
    pub access_token: String,
    /// WhatsApp Business Phone Number ID (`endpoint_id`).
    pub phone_number_id: String,
    /// Webhook verification token configured in Meta App Dashboard.
    pub verify_token: String,
    /// Allowed sender phone numbers in E.164 format (`["+15551234567"]` or `["*"]`).
    #[serde(default)]
    pub allowed_numbers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IMessageChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_alias")]
    pub alias: String,
    /// Allowed iMessage handles (phone numbers or Apple ID emails; `["*"]` allows all).
    #[serde(default)]
    pub allowed_contacts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_alias")]
    pub alias: String,
    /// Homeserver URL or server name (e.g. `https://matrix.org`).
    pub homeserver: String,
    /// Matrix access token (or omit and use `user_id` + `password`).
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    /// Allowed Matrix room IDs (`!abc:matrix.org`). Empty = all joined rooms.
    #[serde(default)]
    pub allowed_rooms: Vec<String>,
    /// Allowed Matrix user IDs (`@alice:matrix.org` or `["*"]`).
    #[serde(default)]
    pub allowed_users: Vec<String>,
    /// When `true`, let `zeroclaw-channels` add automatic ACK reactions on inbound messages.
    /// Defaults to `false` so workflows control reactions explicitly via `emit_event(event = "REACT", ...)`.
    #[serde(default)]
    pub ack_reactions: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_alias")]
    pub alias: String,
    pub imap_host: String,
    #[serde(default = "default_imap_port")]
    pub imap_port: u16,
    #[serde(default = "default_imap_folder")]
    pub imap_folder: String,
    #[serde(default)]
    pub smtp_host: Option<String>,
    #[serde(default = "default_smtp_port")]
    pub smtp_port: u16,
    #[serde(default = "default_true")]
    pub smtp_tls: bool,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub from_address: Option<String>,
    /// Allowed sender email addresses (`["alice@example.com"]` or `["*"]`).
    #[serde(default)]
    pub allowed_senders: Vec<String>,
}

fn default_imap_port() -> u16 {
    993
}

fn default_imap_folder() -> String {
    "INBOX".to_string()
}

fn default_smtp_port() -> u16 {
    587
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookChannelConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_alias")]
    pub alias: String,
    /// Local TCP port for inbound webhook POSTs (default: `8090`).
    #[serde(default = "default_webhook_port")]
    pub listen_port: u16,
    /// Path for inbound webhook POSTs (default: `"/webhook"`).
    #[serde(default)]
    pub listen_path: Option<String>,
    /// Optional outbound URL to POST replies to.
    #[serde(default)]
    pub send_url: Option<String>,
    /// Optional HTTP method for outbound replies (default: `"POST"`).
    #[serde(default)]
    pub send_method: Option<String>,
    /// Optional `Authorization` header value for outbound replies.
    #[serde(default)]
    pub auth_header: Option<String>,
    /// Optional shared HMAC/bearer secret for inbound webhook verification.
    #[serde(default)]
    pub secret: Option<String>,
}

fn default_webhook_port() -> u16 {
    8090
}

fn default_alias() -> String {
    "default".to_string()
}

impl ChannelsFile {
    /// Load and parse a `channels.toml` file from disk.
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed reading channels config `{}`", path.display()))?;
        Self::parse_toml(&raw)
            .with_context(|| format!("failed parsing TOML in `{}`", path.display()))
    }

    /// Parse a `channels.toml` string.
    pub fn parse_toml(raw: &str) -> Result<Self> {
        Ok(toml::from_str(raw)?)
    }

    /// Return the names of all channels currently marked `enabled = true`.
    pub fn enabled_channel_names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.channels.telegram.as_ref().is_some_and(|c| c.enabled) {
            names.push("telegram");
        }
        if self.channels.slack.as_ref().is_some_and(|c| c.enabled) {
            names.push("slack");
        }
        if self.channels.discord.as_ref().is_some_and(|c| c.enabled) {
            names.push("discord");
        }
        if self.channels.whatsapp.as_ref().is_some_and(|c| c.enabled) {
            names.push("whatsapp");
        }
        if self.channels.imessage.as_ref().is_some_and(|c| c.enabled) {
            names.push("imessage");
        }
        if self.channels.matrix.as_ref().is_some_and(|c| c.enabled) {
            names.push("matrix");
        }
        if self.channels.email.as_ref().is_some_and(|c| c.enabled) {
            names.push("email");
        }
        if self.channels.webhook.as_ref().is_some_and(|c| c.enabled) {
            names.push("webhook");
        }
        names
    }
}
