//! Native Discord adapter backed by `serenity`, implementing `zeroclaw_api::channel::Channel`.
//!
//! Workflows control reactions explicitly via `emit_event(event = "REACT", ...)`,
//! so this adapter never sends automatic ACK emoji reactions on incoming messages.

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serenity::all::{
    Channel as SerenityChannel, ChannelId, ChannelType, Context as SerenityContext, EventHandler,
    GatewayIntents, Http, Message, MessageId, ReactionType, Ready, UserId,
};
use serenity::Client;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};
use zeroclaw_api::channel::{Channel, ChannelConversationScope, ChannelMessage, SendMessage};

/// Discord's maximum character count for a single message.
const DISCORD_MAX_CHARS: usize = 2000;

/// Default maximum number of cached Discord channel-type lookups.
pub const DISCORD_THREAD_CACHE_CAP: usize = 1024;

/// Bounded FIFO (insertion-order) cache mapping Discord channel IDs to whether they are threads.
///
/// Updates to an existing key overwrite its value without changing eviction order.
/// Constructing with `cap == 0` disables caching completely.
#[derive(Debug)]
pub struct BoundedThreadCache {
    cap: usize,
    map: HashMap<ChannelId, bool>,
    order: VecDeque<ChannelId>,
}

impl BoundedThreadCache {
    /// Create a new bounded cache holding at most `cap` channel entries (`0` disables caching).
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            map: HashMap::with_capacity(cap.min(64)),
            order: VecDeque::with_capacity(cap.min(64)),
        }
    }

    /// Look up the cached thread flag for `channel_id`.
    pub fn get(&self, channel_id: &ChannelId) -> Option<bool> {
        self.map.get(channel_id).copied()
    }

    /// Insert or update `channel_id`, evicting the oldest inserted entry when full.
    pub fn insert(&mut self, channel_id: ChannelId, is_thread: bool) {
        if self.cap == 0 {
            return;
        }
        if let std::collections::hash_map::Entry::Occupied(mut e) = self.map.entry(channel_id) {
            e.insert(is_thread);
            return;
        }
        while self.order.len() >= self.cap {
            if let Some(evicted) = self.order.pop_front() {
                self.map.remove(&evicted);
            }
        }
        self.order.push_back(channel_id);
        self.map.insert(channel_id, is_thread);
    }

    /// Return the current number of cached channel entries.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Return `true` when no channel entries are cached.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Resolve whether `channel_id` is a Discord thread, caching only definitive (`Ok`) results
/// so transient REST/network failures return `false` without poisoning the cache.
pub async fn resolve_thread_channel<F, Fut>(
    cache: &Arc<StdMutex<BoundedThreadCache>>,
    channel_id: ChannelId,
    fetch: F,
) -> bool
where
    F: FnOnce(ChannelId) -> Fut,
    Fut: Future<Output = Result<bool>>,
{
    if let Ok(guard) = cache.lock()
        && let Some(cached) = guard.get(&channel_id)
    {
        return cached;
    }

    match fetch(channel_id).await {
        Ok(is_thread) => {
            if let Ok(mut guard) = cache.lock() {
                guard.insert(channel_id, is_thread);
            }
            is_thread
        }
        Err(err) => {
            warn!(
                channel_id = %channel_id,
                "failed checking Discord channel type (not caching transient error): {err:#}"
            );
            false
        }
    }
}

/// Choose the Discord REST target snowflake for an outbound [`SendMessage`] without silently
/// dropping an invalid `thread_ts` onto the parent channel.
///
/// When `thread_ts` is non-empty, it must parse as a valid Discord snowflake or this function
/// fails closed with an error rather than posting to the parent `recipient`.
pub fn resolve_discord_send_target<'a>(
    recipient: &'a str,
    thread_ts: Option<&'a str>,
) -> Result<&'a str> {
    if let Some(thread) = thread_ts.map(str::trim).filter(|t| !t.is_empty()) {
        let _ = parse_discord_snowflake(thread)?;
        return Ok(thread);
    }
    let _ = parse_discord_snowflake(recipient)?;
    Ok(recipient)
}

/// Discord channel adapter powered by `serenity` Gateway + REST.
pub struct DiscordChannel {
    bot_token: String,
    alias: String,
    guild_ids: Vec<String>,
    allowed_users: Vec<String>,
    listen_to_bots: bool,
    mention_only: bool,
    http: Arc<Http>,
    bot_user_id: Arc<StdRwLock<Option<UserId>>>,
    cancel_token: StdMutex<Option<CancellationToken>>,
}

impl DiscordChannel {
    pub fn new(
        bot_token: String,
        guild_ids: Vec<String>,
        alias: impl Into<String>,
        allowed_users: Vec<String>,
        listen_to_bots: bool,
        mention_only: bool,
    ) -> Self {
        let http = Arc::new(Http::new(&bot_token));
        Self {
            bot_token,
            alias: alias.into(),
            guild_ids,
            allowed_users,
            listen_to_bots,
            mention_only,
            http,
            bot_user_id: Arc::new(StdRwLock::new(None)),
            cancel_token: StdMutex::new(None),
        }
    }
}

impl Attributable for DiscordChannel {
    fn role(&self) -> Role {
        Role::Channel(ChannelKind::Discord)
    }

    fn alias(&self) -> &str {
        &self.alias
    }
}

/// Strip an optional `"discord_"` prefix and parse a Discord numeric snowflake ID.
pub fn parse_discord_snowflake(raw: &str) -> Result<u64> {
    let trimmed = raw.trim();
    let id = trimmed.strip_prefix("discord_").unwrap_or(trimmed);
    id.parse::<u64>()
        .with_context(|| format!("invalid Discord snowflake ID `{raw}`"))
}

/// Parse a Unicode emoji or Discord custom emoji (`name:12345` or `<:name:12345>`) into a `ReactionType`.
pub fn parse_discord_reaction(emoji: &str) -> Result<ReactionType> {
    let trimmed = emoji.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("empty reaction emoji"));
    }

    if trimmed.starts_with('<') && trimmed.ends_with('>') {
        return ReactionType::try_from(trimmed)
            .map_err(|err| anyhow!("invalid Discord custom emoji `{emoji}`: {err}"));
    }

    if let Some((name, id_str)) = trimmed.split_once(':')
        && !name.is_empty()
        && let Ok(id) = id_str.parse::<u64>()
    {
        return Ok(ReactionType::Custom {
            animated: false,
            id: id.into(),
            name: Some(name.to_string()),
        });
    }

    Ok(ReactionType::Unicode(trimmed.to_string()))
}

/// Split `content` into chunks of at most `max_chars` Unicode scalar values,
/// preferring newline or whitespace boundaries.
pub fn split_discord_message(content: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 || content.is_empty() {
        return Vec::new();
    }
    if content.chars().count() <= max_chars {
        return vec![content.to_string()];
    }

    let mut chunks = Vec::new();
    let mut remaining = content;

    while !remaining.is_empty() {
        if remaining.chars().count() <= max_chars {
            chunks.push(remaining.to_string());
            break;
        }

        let hard_byte = remaining
            .char_indices()
            .nth(max_chars)
            .map_or(remaining.len(), |(idx, _)| idx);
        let window = &remaining[..hard_byte];

        let min_break = hard_byte / 2;
        let split_at = window
            .rfind('\n')
            .filter(|&i| i >= min_break)
            .or_else(|| window.rfind(' ').filter(|&i| i >= min_break))
            .map(|i| i + 1)
            .unwrap_or(hard_byte);

        chunks.push(remaining[..split_at].trim_end().to_string());
        remaining = remaining[split_at..].trim_start_matches('\n');
    }

    chunks
}

/// Check if `user_id` (or `username`) is permitted by `allowed_users`.
/// Empty list is fail-closed; `"*"` permits all users.
pub fn is_discord_user_allowed(allowed_users: &[String], user_id: &str, username: &str) -> bool {
    if allowed_users.is_empty() {
        return false;
    }
    allowed_users
        .iter()
        .any(|entry| entry == "*" || entry == user_id || entry.eq_ignore_ascii_case(username))
}

/// Strip `<@bot_id>` and `<@!bot_id>` mentions from message content.
/// Returns `(cleaned_content, was_mentioned)`.
pub fn strip_bot_mention(content: &str, bot_user_id: UserId) -> (String, bool) {
    let tag_plain = format!("<@{bot_user_id}>");
    let tag_nick = format!("<@!{bot_user_id}>");
    let mentioned = content.contains(&tag_plain) || content.contains(&tag_nick);
    let cleaned = content
        .replace(&tag_plain, "")
        .replace(&tag_nick, "")
        .trim()
        .to_string();
    (cleaned, mentioned)
}

struct DiscordHandler {
    alias: String,
    guild_ids: Vec<String>,
    allowed_users: Vec<String>,
    listen_to_bots: bool,
    mention_only: bool,
    bot_user_id: Arc<StdRwLock<Option<UserId>>>,
    thread_cache: Arc<StdMutex<BoundedThreadCache>>,
    tx: mpsc::Sender<ChannelMessage>,
}

impl DiscordHandler {
    async fn is_thread_channel(&self, ctx: &SerenityContext, channel_id: ChannelId) -> bool {
        let http = Arc::clone(&ctx.http);
        resolve_thread_channel(&self.thread_cache, channel_id, move |id| async move {
            match id.to_channel(&http).await {
                Ok(SerenityChannel::Guild(gc)) => Ok(matches!(
                    gc.kind,
                    ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::NewsThread
                )),
                Ok(_) => Ok(false),
                Err(err) => Err(err.into()),
            }
        })
        .await
    }
}

#[async_trait]
impl EventHandler for DiscordHandler {
    async fn ready(&self, _ctx: SerenityContext, ready: Ready) {
        if let Ok(mut guard) = self.bot_user_id.write() {
            *guard = Some(ready.user.id);
        }
        info!(
            bot_user = %ready.user.name,
            bot_id = %ready.user.id,
            "Discord gateway connected"
        );
    }

    async fn message(&self, ctx: SerenityContext, msg: Message) {
        let bot_id = self.bot_user_id.read().ok().and_then(|g| *g);

        if Some(msg.author.id) == bot_id {
            return;
        }
        if msg.author.bot && !self.listen_to_bots {
            return;
        }

        if let Some(gid) = msg.guild_id
            && !self.guild_ids.is_empty()
            && !self.guild_ids.iter().any(|g| g == &gid.to_string())
        {
            return;
        }

        let author_id = msg.author.id.to_string();
        if !is_discord_user_allowed(&self.allowed_users, &author_id, &msg.author.name) {
            debug!(
                sender = %author_id,
                username = %msg.author.name,
                "dropping Discord message from non-allowlisted user"
            );
            return;
        }

        let is_dm = msg.guild_id.is_none();
        let (cleaned, mentioned) = match bot_id {
            Some(id) => {
                let (text, text_mention) = strip_bot_mention(&msg.content, id);
                let mentioned = text_mention || msg.mentions.iter().any(|u| u.id == id);
                (text, mentioned)
            }
            None => (msg.content.trim().to_string(), false),
        };

        if !is_dm && self.mention_only && !mentioned {
            return;
        }

        if cleaned.is_empty() {
            return;
        }

        let channel_id_str = msg.channel_id.to_string();
        let thread_ts = if !is_dm && self.is_thread_channel(&ctx, msg.channel_id).await {
            Some(channel_id_str.clone())
        } else {
            None
        };

        let timestamp = u64::try_from(msg.timestamp.unix_timestamp()).unwrap_or(0);
        let channel_msg = ChannelMessage {
            id: msg.id.to_string(),
            sender: author_id.clone(),
            platform_sender_id: Some(author_id),
            reply_target: channel_id_str,
            content: cleaned,
            channel: "discord".to_string(),
            channel_alias: Some(self.alias.clone()),
            timestamp,
            thread_ts: thread_ts.clone(),
            interruption_scope_id: thread_ts,
            explicitly_addressed: is_dm || mentioned,
            conversation_scope: if is_dm {
                ChannelConversationScope::Sender
            } else {
                ChannelConversationScope::ReplyTarget
            },
            ..Default::default()
        };

        if self.tx.send(channel_msg).await.is_err() {
            warn!("Discord inbound channel closed; dropping message");
        }
    }
}

#[async_trait]
impl Channel for DiscordChannel {
    fn name(&self) -> &str {
        "discord"
    }

    fn set_cancel_token(&self, token: CancellationToken) {
        if let Ok(mut guard) = self.cancel_token.lock() {
            *guard = Some(token);
        }
    }

    fn uses_cancel_token(&self) -> bool {
        true
    }

    fn self_handle(&self) -> Option<String> {
        self.bot_user_id
            .read()
            .ok()
            .and_then(|g| g.map(|id| id.to_string()))
    }

    fn self_addressed_mention(&self) -> Option<String> {
        self.bot_user_id
            .read()
            .ok()
            .and_then(|g| g.map(|id| format!("<@{id}>")))
    }

    async fn send(&self, message: &SendMessage) -> Result<()> {
        let target = resolve_discord_send_target(&message.recipient, message.thread_ts.as_deref())?;
        let channel_id = ChannelId::new(parse_discord_snowflake(target)?);

        for chunk in split_discord_message(&message.content, DISCORD_MAX_CHARS) {
            if chunk.is_empty() {
                continue;
            }
            channel_id
                .say(&self.http, &chunk)
                .await
                .with_context(|| format!("Discord send failed for channel `{target}`"))?;
        }
        Ok(())
    }

    async fn listen(&self, tx: mpsc::Sender<ChannelMessage>) -> Result<()> {
        let intents = GatewayIntents::GUILD_MESSAGES
            | GatewayIntents::DIRECT_MESSAGES
            | GatewayIntents::MESSAGE_CONTENT;

        let handler = DiscordHandler {
            alias: self.alias.clone(),
            guild_ids: self.guild_ids.clone(),
            allowed_users: self.allowed_users.clone(),
            listen_to_bots: self.listen_to_bots,
            mention_only: self.mention_only,
            bot_user_id: Arc::clone(&self.bot_user_id),
            thread_cache: Arc::new(StdMutex::new(BoundedThreadCache::new(
                DISCORD_THREAD_CACHE_CAP,
            ))),
            tx,
        };

        let mut client = Client::builder(&self.bot_token, intents)
            .event_handler(handler)
            .await
            .context("failed initializing Discord serenity client")?;

        let cancel_opt = self.cancel_token.lock().ok().and_then(|g| g.clone());
        let shutdown_task = cancel_opt.map(|token| {
            let shard_manager = Arc::clone(&client.shard_manager);
            tokio::spawn(async move {
                token.cancelled().await;
                shard_manager.shutdown_all().await;
            })
        });

        let result = client
            .start()
            .await
            .context("Discord gateway client exited with error");

        if let Some(handle) = shutdown_task {
            handle.abort();
        }
        result
    }

    async fn start_typing(&self, recipient: &str) -> Result<()> {
        let channel_id = ChannelId::new(parse_discord_snowflake(recipient)?);
        channel_id
            .broadcast_typing(&self.http)
            .await
            .with_context(|| format!("Discord start_typing failed for channel `{recipient}`"))?;
        Ok(())
    }

    async fn add_reaction(&self, channel_id: &str, message_id: &str, emoji: &str) -> Result<()> {
        let ch_id = ChannelId::new(parse_discord_snowflake(channel_id)?);
        let msg_id = MessageId::new(parse_discord_snowflake(message_id)?);
        let reaction = parse_discord_reaction(emoji)?;
        ch_id
            .create_reaction(&self.http, msg_id, reaction)
            .await
            .with_context(|| {
                format!(
                    "Discord add_reaction failed (channel={channel_id}, message={message_id}, emoji={emoji})"
                )
            })?;
        Ok(())
    }

    async fn remove_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<()> {
        let ch_id = ChannelId::new(parse_discord_snowflake(channel_id)?);
        let msg_id = MessageId::new(parse_discord_snowflake(message_id)?);
        let reaction = parse_discord_reaction(emoji)?;
        ch_id
            .delete_reaction(&self.http, msg_id, None, reaction)
            .await
            .with_context(|| {
                format!(
                    "Discord remove_reaction failed (channel={channel_id}, message={message_id}, emoji={emoji})"
                )
            })?;
        Ok(())
    }
}
