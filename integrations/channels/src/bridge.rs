//! Core bridge routing messages between `zeroclaw-channels` and `starness serve`.

use crate::config::ChannelsFile;
use crate::starness_client::{AuthError, InstanceNotFoundError, StarnessClient, TraceMessage};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use zeroclaw_api::channel::{
    Channel, ChannelMessage, FinalizePartialDelivery, FinalizeUndelivered, SendMessage,
};

/// Maximum number of concurrent/recent inbound turns retained per session for `turn_id` routing.
pub const MAX_TRACKED_TURNS: usize = 256;

/// Maximum consecutive delivery retries per SSE `seq` before dead-lettering and advancing cursor.
pub const MAX_DELIVERY_RETRIES: u32 = 5;

/// Derive a deterministic, URL-safe Starness instance ID for a conversation.
pub fn session_instance_id(
    channel_name: &str,
    reply_target: &str,
    thread_ts: Option<&str>,
    thread_sessions: bool,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(channel_name.as_bytes());
    hasher.update(b"\0");
    hasher.update(reply_target.as_bytes());
    if thread_sessions
        && let Some(thread) = thread_ts
        && thread != reply_target
    {
        hasher.update(b"\0");
        hasher.update(thread.as_bytes());
    }
    let digest = hex::encode(hasher.finalize());
    let clean_channel: String = channel_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("ch-{clean_channel}-{}", &digest[..16])
}

/// Convert an inbound [`ChannelMessage`] into a Starness event JSON payload.
///
/// The bridge is a pure transport and always dispatches `message_event` (default `"MESSAGE"`),
/// leaving command parsing and approval routing to the `.star` workflow.
pub fn inbound_to_event(msg: &ChannelMessage, message_event: &str) -> Value {
    inbound_to_event_with_caps(msg, message_event, None, None, &[])
}

/// Like [`inbound_to_event`], enriched with `turn_id`, channel capability hints, and connected
/// channel names so an orchestrator can correlate concurrent turns and adapt cross-channel routing.
pub fn inbound_to_event_with_caps(
    msg: &ChannelMessage,
    message_event: &str,
    turn_id: Option<&str>,
    channel_caps: Option<Value>,
    connected_channels: &[String],
) -> Value {
    let mut payload = json!({
        "type": message_event,
        "channel": msg.channel,
        "sender": msg.sender,
        "platform_sender_id": msg.platform_sender_id,
        "chat_id": msg.reply_target,
        "thread_id": msg.thread_ts,
        "message_id": msg.id,
        "subject": msg.subject,
        "text": msg.content,
    });
    if let Some(tid) = turn_id {
        payload["turn_id"] = json!(tid);
    }
    if let Some(caps) = channel_caps {
        payload["channel_caps"] = caps;
    }
    if !connected_channels.is_empty() {
        payload["connected_channels"] = json!(connected_channels);
    }
    payload
}

/// Extract `(prompt, options)` from a `CHOICE` / `APPROVAL_PROMPT` event payload.
///
/// Accepts `{"prompt": "...", "options": [{"id": "approve", "label": "Approve"}, ...]}`
/// or string-only options `{"prompt": "...", "options": ["Approve", "Reject"]}`.
pub fn extract_choice_payload(payload: &Value) -> Option<(String, Vec<(String, String)>)> {
    let obj = payload.as_object()?;
    let prompt = obj
        .get("prompt")
        .or_else(|| obj.get("text"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut options = Vec::new();
    if let Some(arr) = obj.get("options").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str() {
                options.push((s.to_string(), s.to_string()));
            } else if let Some(o) = item.as_object() {
                let id = o
                    .get("id")
                    .or_else(|| o.get("value"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let label = o
                    .get("label")
                    .or_else(|| o.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or(id);
                if !label.is_empty() {
                    options.push((id.to_string(), label.to_string()));
                }
            }
        }
    }
    if prompt.trim().is_empty() && options.is_empty() {
        return None;
    }
    Some((prompt, options))
}

/// Normalize a reaction emoji string from a `REACT` event payload.
///
/// Converts common Slack-style `:shortcode:` names (such as `":eyes:"`) to
/// Unicode characters (`"👀"`) so platforms like Discord that require raw
/// Unicode or `name:id` custom emoji accept them, while Slack maps Unicode back
/// to its own shortcodes. Unicode emojis and custom `name:id` emojis pass through.
pub fn normalize_reaction_emoji(emoji: &str) -> String {
    let trimmed = emoji.trim();
    if trimmed.starts_with(':') && trimmed.ends_with(':') && trimmed.len() > 2 {
        let mapped = match trimmed {
            ":eyes:" => Some("👀"),
            ":white_check_mark:" | ":check:" => Some("✅"),
            ":warning:" => Some("⚠️"),
            ":x:" | ":cross_mark:" => Some("❌"),
            ":+1:" | ":thumbsup:" => Some("👍"),
            ":-1:" | ":thumbsdown:" => Some("👎"),
            ":hourglass:" | ":hourglass_flowing_sand:" => Some("⏳"),
            ":star:" => Some("⭐"),
            ":tada:" => Some("🎉"),
            ":thinking:" | ":thinking_face:" => Some("🤔"),
            ":fire:" => Some("🔥"),
            ":wave:" => Some("👋"),
            ":rocket:" => Some("🚀"),
            ":crab:" => Some("🦀"),
            ":heart:" => Some("❤️"),
            ":clap:" => Some("👏"),
            ":ok_hand:" => Some("👌"),
            ":zap:" => Some("⚡️"),
            _ => None,
        };
        if let Some(unicode) = mapped {
            return unicode.to_string();
        }
    }
    trimmed.to_string()
}

/// Extract reply text from an `event_emitted` trace payload (`{"text": "..."}` or `"..."`).
pub fn extract_emitted_reply(payload: &Value) -> Option<String> {
    if let Some(s) = payload.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(obj) = payload.as_object() {
        for key in ["text", "content", "reply", "message"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

/// Extract an assistant reply string from a `Transition` trace record (fallback for charts
/// that write to context instead of emitting `REPLY`).
pub fn extract_reply(
    record: &TraceMessage,
    reply_fields: &[String],
    reply_states: &[String],
) -> Option<String> {
    if record.kind != "transition" {
        return None;
    }

    if !reply_states.is_empty() {
        let matched = record
            .to
            .iter()
            .any(|state| reply_states.iter().any(|target| target == state));
        if !matched {
            return None;
        }
    }

    if let Some(obj) = record.context.as_object() {
        for field in reply_fields {
            if let Some(text) = obj.get(field).and_then(Value::as_str) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }

    if let Some(out) = record.output.as_str() {
        let trimmed = out.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    } else if let Some(obj) = record.output.as_object() {
        for field in reply_fields {
            if let Some(text) = obj.get(field).and_then(Value::as_str) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }

    None
}

#[derive(Debug, Clone)]
struct InboundTurn {
    msg: ChannelMessage,
}

struct TurnTracker {
    turns: HashMap<String, InboundTurn>,
    order: VecDeque<String>,
    latest_turn_id: Option<String>,
    fallback_msg: ChannelMessage,
    cap: usize,
}

impl TurnTracker {
    fn new(fallback_msg: ChannelMessage, cap: usize) -> Self {
        Self {
            turns: HashMap::new(),
            order: VecDeque::new(),
            latest_turn_id: None,
            fallback_msg,
            cap: cap.max(1),
        }
    }

    fn record(&mut self, turn_id: String, msg: ChannelMessage) {
        if self.turns.contains_key(&turn_id) {
            self.turns.insert(turn_id.clone(), InboundTurn { msg: msg.clone() });
        } else {
            while self.order.len() >= self.cap {
                if let Some(evicted) = self.order.pop_front() {
                    self.turns.remove(&evicted);
                }
            }
            self.order.push_back(turn_id.clone());
            self.turns.insert(turn_id.clone(), InboundTurn { msg: msg.clone() });
        }
        self.latest_turn_id = Some(turn_id);
        self.fallback_msg = msg;
    }

    fn resolve(&self, turn_id: Option<&str>) -> ChannelMessage {
        if let Some(tid) = turn_id.map(str::trim).filter(|s| !s.is_empty())
            && let Some(turn) = self.turns.get(tid)
        {
            return turn.msg.clone();
        }
        if let Some(latest_id) = self.latest_turn_id.as_deref()
            && let Some(turn) = self.turns.get(latest_id)
        {
            return turn.msg.clone();
        }
        self.fallback_msg.clone()
    }
}

struct SessionSlot {
    turns: Arc<Mutex<TurnTracker>>,
}

/// Persisted bridge-local record mapping a conversation session to its Starness instance ID
/// and monotonically advancing SSE delivery cursor.
///
/// Entries are removed automatically once the target instance reaches a terminal state or returns
/// `404 Not Found`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedSession {
    /// Target Starness machine ID (`server.machine`).
    pub machine: String,
    /// Originating channel name (e.g. `"slack"`, `"discord"`, `"telegram"`).
    pub channel: String,
    /// Platform chat or channel recipient identifier.
    pub reply_target: String,
    /// Optional platform thread identifier preserved for threaded replies across restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_ts: Option<String>,
    /// Deterministic Starness instance ID assigned to this conversation.
    pub instance_id: String,
    /// Highest delivered SSE trace `seq` persisted for reconnect and restart resumption.
    #[serde(default)]
    pub delivery_cursor: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedBridgeState {
    #[serde(default)]
    sessions: BTreeMap<String, PersistedSession>,
}

struct FlushPlan {
    path: PathBuf,
    tmp_path: PathBuf,
    bytes: Vec<u8>,
    generation: u64,
    last_flushed_gen: Arc<AtomicU64>,
    flush_lock: Arc<Mutex<()>>,
}

async fn persist_snapshot(plan: Option<FlushPlan>) -> Result<()> {
    let Some(plan) = plan else {
        return Ok(());
    };
    let _guard = plan.flush_lock.lock().await;
    if plan.generation <= plan.last_flushed_gen.load(Ordering::Acquire) {
        return Ok(());
    }
    let gen_to_record = plan.generation;
    let last_flushed = Arc::clone(&plan.last_flushed_gen);
    tokio::task::spawn_blocking(move || {
        if let Some(parent) = plan.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed creating parent directory `{}` for bridge state",
                    parent.display()
                )
            })?;
        }
        write_private_file(&plan.tmp_path, &plan.bytes).with_context(|| {
            format!(
                "failed writing temp bridge state `{}`",
                plan.tmp_path.display()
            )
        })?;
        if let Err(err) = std::fs::rename(&plan.tmp_path, &plan.path) {
            let _ = std::fs::remove_file(&plan.tmp_path);
            return Err(err).with_context(|| {
                format!(
                    "failed atomically renaming `{}` to `{}`",
                    plan.tmp_path.display(),
                    plan.path.display()
                )
            });
        }
        Ok(())
    })
    .await
    .context("bridge state persistence task failed")??;
    last_flushed.fetch_max(gen_to_record, Ordering::Release);
    Ok(())
}

fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Bridge-local session and cursor store (in-memory, optionally persisted atomically to JSON).
struct BridgeStateStore {
    path: Option<PathBuf>,
    sessions: BTreeMap<String, PersistedSession>,
    flush_lock: Arc<Mutex<()>>,
    last_flushed_gen: Arc<AtomicU64>,
    generation: u64,
}

impl BridgeStateStore {
    fn load(path: Option<PathBuf>) -> Result<Self> {
        let Some(ref p) = path else {
            return Ok(Self {
                path: None,
                sessions: BTreeMap::new(),
                flush_lock: Arc::new(Mutex::new(())),
                last_flushed_gen: Arc::new(AtomicU64::new(0)),
                generation: 0,
            });
        };
        if !p.exists() {
            return Ok(Self {
                path,
                sessions: BTreeMap::new(),
                flush_lock: Arc::new(Mutex::new(())),
                last_flushed_gen: Arc::new(AtomicU64::new(0)),
                generation: 0,
            });
        }
        let raw = std::fs::read_to_string(p)
            .with_context(|| format!("failed reading bridge state file `{}`", p.display()))?;
        let parsed: PersistedBridgeState = serde_json::from_str(&raw)
            .with_context(|| format!("failed parsing bridge state JSON `{}`", p.display()))?;
        Ok(Self {
            path,
            sessions: parsed.sessions,
            flush_lock: Arc::new(Mutex::new(())),
            last_flushed_gen: Arc::new(AtomicU64::new(0)),
            generation: 0,
        })
    }

    fn sessions_for_machine(&self, machine: &str) -> Vec<PersistedSession> {
        self.sessions
            .values()
            .filter(|s| s.machine == machine)
            .cloned()
            .collect()
    }

    fn get(&self, instance_id: &str) -> Option<&PersistedSession> {
        self.sessions.get(instance_id)
    }

    fn upsert(&mut self, session: PersistedSession) -> u64 {
        let entry = self
            .sessions
            .entry(session.instance_id.clone())
            .or_insert_with(|| session.clone());
        entry.machine = session.machine;
        entry.channel = session.channel;
        entry.reply_target = session.reply_target;
        entry.thread_ts = session.thread_ts;
        entry.delivery_cursor = entry.delivery_cursor.max(session.delivery_cursor);
        entry.delivery_cursor
    }

    fn advance_cursor_in_memory(&mut self, instance_id: &str, seq: u64) -> Option<u64> {
        let entry = self.sessions.get_mut(instance_id)?;
        if seq > entry.delivery_cursor {
            entry.delivery_cursor = seq;
        }
        Some(entry.delivery_cursor)
    }

    fn remove(&mut self, instance_id: &str) -> bool {
        self.sessions.remove(instance_id).is_some()
    }

    fn prepare_flush(&mut self) -> Result<Option<FlushPlan>> {
        let Some(ref path) = self.path else {
            return Ok(None);
        };
        self.generation = self.generation.saturating_add(1);
        let payload = PersistedBridgeState {
            sessions: self.sessions.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&payload)
            .context("failed serializing bridge state JSON")?;
        let tmp_name = format!(
            ".{}.tmp-{}-{}",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("bridge-state"),
            std::process::id(),
            self.generation
        );
        let tmp_path = path.with_file_name(tmp_name);
        Ok(Some(FlushPlan {
            path: path.clone(),
            tmp_path,
            bytes,
            generation: self.generation,
            last_flushed_gen: Arc::clone(&self.last_flushed_gen),
            flush_lock: Arc::clone(&self.flush_lock),
        }))
    }
}

/// Build an outbound reply for `target`, omitting `in_reply_to` and `references` when `target.id`
/// is empty (e.g. a persisted anchor restored after bridge restart) so upstream `EmailChannel`
/// never emits malformed `In-Reply-To: <>` / `References: <>` headers.
fn build_reply(target: &ChannelMessage, content: String) -> SendMessage {
    if !target.id.trim().is_empty() {
        return SendMessage::reply_to(target, content);
    }
    let mut sm = SendMessage::new(content, &target.reply_target).in_thread(target.thread_ts.clone());
    if let Some(ref subj) = target.subject {
        let reply_subject = if subj.to_ascii_lowercase().starts_with("re:") {
            subj.clone()
        } else {
            format!("Re: {subj}")
        };
        sm = sm.subject(reply_subject);
    }
    sm
}

fn is_non_retryable_delivery_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<FinalizePartialDelivery>().is_some()
        || err.downcast_ref::<FinalizeUndelivered>().is_some()
}

fn persisted_anchor_message(session: &PersistedSession) -> ChannelMessage {
    ChannelMessage {
        id: String::new(),
        sender: String::new(),
        platform_sender_id: None,
        reply_target: session.reply_target.clone(),
        content: String::new(),
        channel: session.channel.clone(),
        channel_alias: None,
        timestamp: 0,
        thread_ts: session.thread_ts.clone(),
        interruption_scope_id: session.thread_ts.clone(),
        ..Default::default()
    }
}

fn record_turn_id(rec: &TraceMessage) -> Option<&str> {
    rec.payload
        .get("turn_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            rec.context
                .get("turn_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
}

fn is_terminal_trace(rec: &TraceMessage) -> bool {
    rec.kind == "stopped"
        || matches!(
            rec.status.as_str(),
            "completed" | "failed" | "cancelled" | "done" | "stopped"
        )
}

fn is_terminal_instance(inst: &Value) -> bool {
    inst.get("done").and_then(Value::as_bool) == Some(true)
        || inst.get("status").and_then(Value::as_str).is_some_and(|s| {
            matches!(s, "completed" | "failed" | "cancelled" | "done" | "stopped")
        })
}

async fn flush_state_store(
    state_store: &Arc<Mutex<BridgeStateStore>>,
    inst_id: &str,
    cursor_seq: u64,
) -> bool {
    let plan = match state_store.lock().await.prepare_flush() {
        Ok(p) => p,
        Err(err) => {
            warn!(
                instance = %inst_id,
                seq = cursor_seq,
                "failed serializing local delivery cursor: {err:#}"
            );
            return false;
        }
    };
    if let Err(err) = persist_snapshot(plan).await {
        warn!(
            instance = %inst_id,
            seq = cursor_seq,
            "failed persisting local delivery cursor: {err:#}"
        );
        return false;
    }
    true
}

async fn cleanup_session(
    sessions: &Arc<Mutex<HashMap<String, SessionSlot>>>,
    state_store: &Arc<Mutex<BridgeStateStore>>,
    inst_id: &str,
    turns: &Arc<Mutex<TurnTracker>>,
) {
    {
        let mut guard = sessions.lock().await;
        if guard
            .get(inst_id)
            .is_some_and(|slot| Arc::ptr_eq(&slot.turns, turns))
        {
            guard.remove(inst_id);
        } else {
            return;
        }
    }
    let plan = {
        let mut store = state_store.lock().await;
        if !store.remove(inst_id) {
            return;
        }
        match store.prepare_flush() {
            Ok(p) => p,
            Err(err) => {
                warn!(
                    instance = %inst_id,
                    "failed serializing bridge state after session cleanup: {err:#}"
                );
                return;
            }
        }
    };
    if let Err(err) = persist_snapshot(plan).await {
        warn!(
            instance = %inst_id,
            "failed persisting bridge state after session cleanup: {err:#}"
        );
    }
}

/// Runs all enabled channels concurrently and bridges them to `starness serve`.
pub struct ChannelBridge {
    config: ChannelsFile,
    client: StarnessClient,
    channels: Vec<Arc<dyn Channel>>,
    next_turn_seq: Arc<AtomicU64>,
}

impl ChannelBridge {
    pub fn new(config: ChannelsFile, channels: Vec<Arc<dyn Channel>>) -> Self {
        let client = StarnessClient::with_auth_token(
            config.server.url.clone(),
            config.server.auth_token.clone(),
        );
        Self {
            config,
            client,
            channels,
            next_turn_seq: Arc::new(AtomicU64::new(0)),
        }
    }

    fn allocate_turn_id(&self, msg: &ChannelMessage) -> String {
        let seq = self.next_turn_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let msg_id = msg.id.trim();
        if msg_id.is_empty() {
            format!("turn-{seq}")
        } else {
            format!("turn-{seq}-{msg_id}")
        }
    }

    /// Run all channel listeners and route messages until `cancel` is triggered.
    pub async fn run(self, cancel: CancellationToken) -> Result<()> {
        let (in_tx, mut in_rx) = mpsc::channel::<(Arc<dyn Channel>, ChannelMessage)>(128);
        let mut listener_handles = Vec::new();

        for ch in &self.channels {
            ch.set_cancel_token(cancel.clone());
            let ch_clone = Arc::clone(ch);
            let fwd_tx = in_tx.clone();
            let ch_cancel = cancel.clone();

            listener_handles.push(tokio::spawn(async move {
                let (raw_tx, mut raw_rx) = mpsc::channel::<ChannelMessage>(64);
                let ch_for_listen = Arc::clone(&ch_clone);
                let listen_task = tokio::spawn(async move {
                    if let Err(err) = ch_for_listen.listen(raw_tx).await {
                        error!(channel = ch_for_listen.name(), "channel listen error: {err:#}");
                    }
                });

                loop {
                    tokio::select! {
                        _ = ch_cancel.cancelled() => break,
                        maybe_msg = raw_rx.recv() => {
                            let Some(msg) = maybe_msg else { break };
                            if ch_clone.drop_self_messages(&msg) {
                                debug!(channel = ch_clone.name(), sender = %msg.sender, "dropping self-authored message");
                                continue;
                            }
                            if fwd_tx.send((Arc::clone(&ch_clone), msg)).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                listen_task.abort();
            }));
        }
        drop(in_tx);

        let sessions: Arc<Mutex<HashMap<String, SessionSlot>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let state_store = Arc::new(Mutex::new(BridgeStateStore::load(
            self.config.routing.state_path.clone(),
        )?));
        let channels_by_name: Arc<HashMap<String, Arc<dyn Channel>>> = Arc::new(
            self.channels
                .iter()
                .map(|c| (c.name().to_string(), Arc::clone(c)))
                .collect(),
        );
        let connected_channels: Vec<String> =
            self.channels.iter().map(|c| c.name().to_string()).collect();
        let mut trace_handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();

        // Re-attach SSE listeners for sessions persisted locally in `routing.state_path`.
        {
            let persisted = state_store
                .lock()
                .await
                .sessions_for_machine(&self.config.server.machine);
            let mut guard = sessions.lock().await;
            for session in persisted {
                let Some(ch) = channels_by_name.get(&session.channel).cloned() else {
                    debug!(
                        channel = %session.channel,
                        instance = %session.instance_id,
                        "skipping persisted session for unconnected channel"
                    );
                    continue;
                };
                if guard.contains_key(&session.instance_id) {
                    continue;
                }
                let turns = Arc::new(Mutex::new(TurnTracker::new(
                    persisted_anchor_message(&session),
                    MAX_TRACKED_TURNS,
                )));
                guard.insert(
                    session.instance_id.clone(),
                    SessionSlot {
                        turns: Arc::clone(&turns),
                    },
                );
                trace_handles.push(self.spawn_trace_listener(
                    session.instance_id,
                    session.delivery_cursor,
                    Arc::clone(&sessions),
                    Arc::clone(&state_store),
                    ch,
                    turns,
                    Arc::clone(&channels_by_name),
                    cancel.clone(),
                ));
            }
        }

        info!(
            server = %self.client.base_url(),
            machine = %self.config.server.machine,
            channels = self.channels.len(),
            "starness-channels bridge started"
        );

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    info!("shutdown signal received; stopping starness-channels bridge");
                    break;
                }
                maybe_item = in_rx.recv() => {
                    let Some((channel, msg)) = maybe_item else {
                        break;
                    };
                    trace_handles.retain(|h| !h.is_finished());
                    if let Err(err) = self
                        .handle_inbound(
                            channel,
                            msg,
                            &sessions,
                            &state_store,
                            &channels_by_name,
                            &connected_channels,
                            &mut trace_handles,
                            cancel.clone(),
                        )
                        .await
                    {
                        error!("failed handling inbound message: {err:#}");
                    }
                }
            }
        }

        for h in listener_handles {
            h.abort();
        }
        // Let active trace listeners finish any in-flight outbound delivery and cursor flush.
        for h in trace_handles {
            let _ = h.await;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_trace_listener(
        &self,
        inst_id: String,
        initial_cursor: u64,
        sessions: Arc<Mutex<HashMap<String, SessionSlot>>>,
        state_store: Arc<Mutex<BridgeStateStore>>,
        ch: Arc<dyn Channel>,
        turns: Arc<Mutex<TurnTracker>>,
        all_channels: Arc<HashMap<String, Arc<dyn Channel>>>,
        sub_cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let client = self.client.clone();
        let machine_name = self.config.server.machine.clone();
        let routing = self.config.routing.clone();

        tokio::spawn(async move {
            let mut cursor_seq = initial_cursor;
            let mut last_flushed_cursor = initial_cursor;
            let mut last_sent_reply: Option<(Option<String>, String)> = None;
            let mut backoff = Duration::from_millis(50);
            let mut last_failed_seq: Option<u64> = None;
            let mut failed_seq_attempts: u32 = 0;

            loop {
                if sub_cancel.is_cancelled() {
                    break;
                }
                let (trace_tx, mut trace_rx) = mpsc::channel::<TraceMessage>(128);
                let stream_cancel = sub_cancel.clone();
                let stream_client = client.clone();
                let stream_machine = machine_name.clone();
                let stream_inst = inst_id.clone();
                let since = cursor_seq;
                let stream_task = tokio::spawn(async move {
                    stream_client
                        .stream_trace_since(&stream_machine, &stream_inst, since, trace_tx, stream_cancel)
                        .await
                });

                let mut saw_terminal = false;
                let mut received_any = false;
                let mut delivery_failed = false;

                loop {
                    tokio::select! {
                        _ = sub_cancel.cancelled() => {
                            stream_task.abort();
                            if cursor_seq > last_flushed_cursor {
                                flush_state_store(&state_store, &inst_id, cursor_seq).await;
                            }
                            return;
                        }
                        maybe_rec = trace_rx.recv() => {
                            let Some(rec) = maybe_rec else { break };
                            received_any = true;
                            let turn_id = record_turn_id(&rec).map(str::to_owned);
                            if is_terminal_trace(&rec) {
                                saw_terminal = true;
                            }
                            let mut actionable_delivered = false;
                            let mut failed_this_record = false;
                            match rec.kind.as_str() {
                                "service_started" if routing.typing_indicators => {
                                    let target = turns.lock().await.resolve(turn_id.as_deref());
                                    let _ = ch.start_typing(&target.reply_target).await;
                                }
                                "event_emitted" => {
                                    let Some(ev_name) = rec.event.as_deref() else {
                                        if rec.seq > cursor_seq {
                                            cursor_seq = rec.seq;
                                            state_store
                                                .lock()
                                                .await
                                                .advance_cursor_in_memory(&inst_id, cursor_seq);
                                        }
                                        continue;
                                    };
                                    let target = turns.lock().await.resolve(turn_id.as_deref());
                                    if ev_name == routing.reply_event {
                                        if let Some(reply) = extract_emitted_reply(&rec.payload) {
                                            let outbound = build_reply(&target, reply.clone());
                                            match ch.send_final(&outbound).await {
                                                Ok(()) => {
                                                    last_sent_reply = Some((turn_id.clone(), reply));
                                                    actionable_delivered = true;
                                                }
                                                Err(err) if is_non_retryable_delivery_error(&err) => {
                                                    warn!(channel = ch.name(), instance = %inst_id, "non-retryable reply delivery error (not resending): {err:#}");
                                                    last_sent_reply = Some((turn_id.clone(), reply));
                                                    actionable_delivered = true;
                                                }
                                                Err(err) => {
                                                    error!(channel = ch.name(), instance = %inst_id, "failed sending emitted reply: {err:#}");
                                                    failed_this_record = true;
                                                }
                                            }
                                        }
                                    } else if ev_name == "TYPING" {
                                        let active = rec
                                            .payload
                                            .get("active")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(true);
                                        if active {
                                            let _ = ch.start_typing(&target.reply_target).await;
                                        } else {
                                            let _ = ch.stop_typing(&target.reply_target).await;
                                        }
                                    } else if ev_name == "REACT"
                                        && let Some(emoji) = rec.payload.get("emoji").and_then(Value::as_str)
                                    {
                                        let normalized = normalize_reaction_emoji(emoji);
                                        if !target.id.is_empty()
                                            && let Err(err) = ch
                                                .add_reaction(&target.reply_target, &target.id, &normalized)
                                                .await
                                        {
                                            warn!(
                                                channel = ch.name(),
                                                instance = %inst_id,
                                                channel_id = %target.reply_target,
                                                message_id = %target.id,
                                                emoji = %normalized,
                                                "failed adding reaction: {err:#}"
                                            );
                                        }
                                    } else if ev_name == "CHOICE" || ev_name == "APPROVAL_PROMPT" {
                                        // Upstream `zeroclaw_api::Channel::send_choice` takes only
                                        // `recipient` (no `thread_ts`), so platforms like Slack post
                                        // choices to the parent channel while Discord threads use the
                                        // thread snowflake as `reply_target`.
                                        if let Some((prompt, options)) = extract_choice_payload(&rec.payload) {
                                            match ch.send_choice(&target.reply_target, &prompt, &options).await {
                                                Ok(()) => actionable_delivered = true,
                                                Err(err) if is_non_retryable_delivery_error(&err) => {
                                                    warn!(channel = ch.name(), instance = %inst_id, "non-retryable choice delivery error (not resending): {err:#}");
                                                    actionable_delivered = true;
                                                }
                                                Err(err) => {
                                                    error!(channel = ch.name(), instance = %inst_id, "failed sending choice prompt: {err:#}");
                                                    failed_this_record = true;
                                                }
                                            }
                                        }
                                    } else if ev_name == "CHANNEL_SEND" {
                                        let target_channel = rec
                                            .payload
                                            .get("channel")
                                            .and_then(Value::as_str)
                                            .unwrap_or_else(|| ch.name());
                                        let recipient = rec
                                            .payload
                                            .get("to")
                                            .or_else(|| rec.payload.get("recipient"))
                                            .and_then(Value::as_str)
                                            .unwrap_or(&target.reply_target);
                                        if let Some(text) = extract_emitted_reply(&rec.payload) {
                                            if let Some(dest) = all_channels.get(target_channel) {
                                                if !dest.supports_outbound_send() {
                                                    warn!(channel = target_channel, "channel does not support outbound send; dropping CHANNEL_SEND");
                                                } else {
                                                    let mut outbound = SendMessage::new(text, recipient);
                                                    if let Some(subj) = rec.payload.get("subject").and_then(Value::as_str) {
                                                        outbound = outbound.subject(subj);
                                                    }
                                                    if let Some(thread) = rec.payload.get("thread_id").and_then(Value::as_str) {
                                                        outbound = outbound.in_thread(Some(thread.to_string()));
                                                    }
                                                    match dest.send(&outbound).await {
                                                        Ok(()) => actionable_delivered = true,
                                                        Err(err) if is_non_retryable_delivery_error(&err) => {
                                                            warn!(channel = target_channel, recipient, "non-retryable CHANNEL_SEND error (not resending): {err:#}");
                                                            actionable_delivered = true;
                                                        }
                                                        Err(err) => {
                                                            error!(channel = target_channel, recipient, "failed sending CHANNEL_SEND: {err:#}");
                                                            failed_this_record = true;
                                                        }
                                                    }
                                                }
                                            } else {
                                                warn!(channel = target_channel, "CHANNEL_SEND target channel is not connected");
                                            }
                                        }
                                    }
                                }
                                "transition" => {
                                    if let Some(reply) = extract_reply(&rec, &routing.reply_fields, &routing.reply_states) {
                                        let key = (turn_id.clone(), reply.clone());
                                        if last_sent_reply.as_ref() != Some(&key) {
                                            let target = turns.lock().await.resolve(turn_id.as_deref());
                                            let outbound = build_reply(&target, reply.clone());
                                            match ch.send_final(&outbound).await {
                                                Ok(()) => {
                                                    last_sent_reply = Some(key);
                                                    actionable_delivered = true;
                                                }
                                                Err(err) if is_non_retryable_delivery_error(&err) => {
                                                    warn!(channel = ch.name(), instance = %inst_id, "non-retryable transition reply delivery error (not resending): {err:#}");
                                                    last_sent_reply = Some(key);
                                                    actionable_delivered = true;
                                                }
                                                Err(err) => {
                                                    error!(channel = ch.name(), instance = %inst_id, "failed sending reply: {err:#}");
                                                    failed_this_record = true;
                                                }
                                            }
                                        }
                                    }
                                }
                                "error" => {
                                    if let Some(err_msg) = rec.message.as_deref().or(rec.error.as_deref()) {
                                        let target = turns.lock().await.resolve(turn_id.as_deref());
                                        let outbound = build_reply(
                                            &target,
                                            format!("Workflow error: {err_msg}"),
                                        );
                                        match ch.send(&outbound).await {
                                            Ok(()) => actionable_delivered = true,
                                            Err(err) if is_non_retryable_delivery_error(&err) => {
                                                warn!(channel = ch.name(), instance = %inst_id, "non-retryable workflow error delivery error (not resending): {err:#}");
                                                actionable_delivered = true;
                                            }
                                            Err(err) => {
                                                error!(channel = ch.name(), instance = %inst_id, "failed sending workflow error: {err:#}");
                                                failed_this_record = true;
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }

                            if failed_this_record {
                                if last_failed_seq == Some(rec.seq) {
                                    failed_seq_attempts = failed_seq_attempts.saturating_add(1);
                                } else {
                                    last_failed_seq = Some(rec.seq);
                                    failed_seq_attempts = 1;
                                }
                                if failed_seq_attempts >= MAX_DELIVERY_RETRIES {
                                    error!(
                                        channel = ch.name(),
                                        instance = %inst_id,
                                        seq = rec.seq,
                                        attempts = failed_seq_attempts,
                                        "dead-lettering SSE record after max delivery retries and advancing cursor"
                                    );
                                    last_failed_seq = None;
                                    failed_seq_attempts = 0;
                                    actionable_delivered = true;
                                } else {
                                    delivery_failed = true;
                                    stream_task.abort();
                                    break;
                                }
                            } else if last_failed_seq == Some(rec.seq) {
                                last_failed_seq = None;
                                failed_seq_attempts = 0;
                            }

                            if rec.seq > cursor_seq {
                                cursor_seq = rec.seq;
                                state_store
                                    .lock()
                                    .await
                                    .advance_cursor_in_memory(&inst_id, cursor_seq);
                                if actionable_delivered
                                    && cursor_seq > last_flushed_cursor
                                    && flush_state_store(&state_store, &inst_id, cursor_seq).await
                                {
                                    last_flushed_cursor = cursor_seq;
                                }
                            }
                        }
                    }
                }

                let mut instance_gone = false;
                let mut auth_failed = false;
                let mut stream_clean_eof = false;
                match stream_task.await {
                    Ok(Err(err)) => {
                        if err.downcast_ref::<InstanceNotFoundError>().is_some() {
                            info!(instance = %inst_id, "instance not found (404); cleaning up persisted session");
                            instance_gone = true;
                        } else if err.downcast_ref::<AuthError>().is_some() {
                            error!(instance = %inst_id, "stopping SSE listener after auth error (persisted cursor preserved): {err:#}");
                            auth_failed = true;
                        } else {
                            warn!(instance = %inst_id, after = cursor_seq, "SSE trace stream ended with error: {err:#}");
                        }
                    }
                    Err(join_err) => {
                        if !delivery_failed {
                            warn!(instance = %inst_id, "SSE trace task failed: {join_err}");
                        }
                    }
                    Ok(Ok(())) => {
                        stream_clean_eof = true;
                    }
                }

                if auth_failed {
                    if cursor_seq > last_flushed_cursor {
                        let _ = flush_state_store(&state_store, &inst_id, cursor_seq).await;
                    }
                    let mut guard = sessions.lock().await;
                    if guard
                        .get(&inst_id)
                        .is_some_and(|slot| Arc::ptr_eq(&slot.turns, &turns))
                    {
                        guard.remove(&inst_id);
                    }
                    break;
                }

                if instance_gone || (saw_terminal && !delivery_failed) {
                    cleanup_session(&sessions, &state_store, &inst_id, &turns).await;
                    break;
                }

                if stream_clean_eof && !received_any && !delivery_failed && !sub_cancel.is_cancelled() {
                    match client.get_instance(&machine_name, &inst_id).await {
                        Ok(None) => {
                            info!(instance = %inst_id, "instance missing after empty SSE EOF; cleaning up session");
                            cleanup_session(&sessions, &state_store, &inst_id, &turns).await;
                            break;
                        }
                        Ok(Some(inst)) if is_terminal_instance(&inst) => {
                            info!(instance = %inst_id, "instance already terminal after empty SSE EOF; cleaning up session");
                            cleanup_session(&sessions, &state_store, &inst_id, &turns).await;
                            break;
                        }
                        Ok(Some(_)) => {}
                        Err(err) if err.downcast_ref::<AuthError>().is_some() => {
                            error!(instance = %inst_id, "stopping SSE listener after auth error on status check (persisted cursor preserved): {err:#}");
                            break;
                        }
                        Err(err) => {
                            warn!(instance = %inst_id, "failed checking instance status after empty SSE EOF: {err:#}");
                        }
                    }
                }

                if cursor_seq > last_flushed_cursor
                    && flush_state_store(&state_store, &inst_id, cursor_seq).await
                {
                    last_flushed_cursor = cursor_seq;
                }

                if sub_cancel.is_cancelled() {
                    break;
                }
                if received_any && !delivery_failed {
                    backoff = Duration::from_millis(50);
                }
                tokio::select! {
                    _ = sub_cancel.cancelled() => break,
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_inbound(
        &self,
        channel: Arc<dyn Channel>,
        msg: ChannelMessage,
        sessions: &Arc<Mutex<HashMap<String, SessionSlot>>>,
        state_store: &Arc<Mutex<BridgeStateStore>>,
        channels_by_name: &Arc<HashMap<String, Arc<dyn Channel>>>,
        connected_channels: &[String],
        trace_handles: &mut Vec<tokio::task::JoinHandle<()>>,
        cancel: CancellationToken,
    ) -> Result<()> {
        let machine = &self.config.server.machine;
        let effective_thread = if self.config.routing.thread_sessions {
            msg.thread_ts.as_deref()
        } else {
            None
        };
        let instance_id = session_instance_id(
            channel.name(),
            &msg.reply_target,
            effective_thread,
            self.config.routing.thread_sessions,
        );

        let inst = self
            .client
            .ensure_instance(
                machine,
                &instance_id,
                self.config.server.initial_context.as_ref(),
            )
            .await?;

        if is_terminal_instance(&inst) {
            let status = inst
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("terminal");
            warn!(
                channel = channel.name(),
                instance = %instance_id,
                status,
                "ignoring inbound message for already-terminal instance without replaying trace"
            );
            return Ok(());
        }

        let (initial_cursor, flush_plan) = {
            let mut store = state_store.lock().await;
            let existing_cursor = store
                .get(&instance_id)
                .map(|s| s.delivery_cursor)
                .unwrap_or(0);
            let cursor = store.upsert(PersistedSession {
                machine: machine.clone(),
                channel: channel.name().to_string(),
                reply_target: msg.reply_target.clone(),
                thread_ts: msg.thread_ts.clone(),
                instance_id: instance_id.clone(),
                delivery_cursor: existing_cursor,
            });
            (cursor, store.prepare_flush()?)
        };
        persist_snapshot(flush_plan).await?;
        let turn_id = self.allocate_turn_id(&msg);

        // Record inbound turn in the bounded turn_id map and spawn SSE listener once.
        let mut guard = sessions.lock().await;
        if let Some(slot) = guard.get(&instance_id) {
            slot.turns.lock().await.record(turn_id.clone(), msg.clone());
        } else {
            let mut tracker = TurnTracker::new(msg.clone(), MAX_TRACKED_TURNS);
            tracker.record(turn_id.clone(), msg.clone());
            let turns = Arc::new(Mutex::new(tracker));
            guard.insert(
                instance_id.clone(),
                SessionSlot {
                    turns: Arc::clone(&turns),
                },
            );
            trace_handles.push(self.spawn_trace_listener(
                instance_id.clone(),
                initial_cursor,
                Arc::clone(sessions),
                Arc::clone(state_store),
                Arc::clone(&channel),
                turns,
                Arc::clone(channels_by_name),
                cancel,
            ));
        }
        drop(guard);

        let caps = json!({
            "name": channel.name(),
            "draft_updates": channel.supports_draft_updates(),
            "native_polls": channel.supports_native_polls(),
            "outbound_send": channel.supports_outbound_send(),
        });
        let event = inbound_to_event_with_caps(
            &msg,
            &self.config.routing.message_event,
            Some(&turn_id),
            Some(caps),
            connected_channels,
        );
        self.client.send_event(machine, &instance_id, &event).await?;
        Ok(())
    }
}
