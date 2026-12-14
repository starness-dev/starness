//! Core bridge routing messages between `zeroclaw-channels` and `starness serve`.

use crate::config::ChannelsFile;
use crate::starness_client::{StarnessClient, TraceMessage};
use anyhow::Result;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use zeroclaw_api::channel::{Channel, ChannelMessage, SendMessage};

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
    if thread_sessions && let Some(thread) = thread_ts {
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

/// Convert an inbound [`ChannelMessage`] into a Starness event JSON payload,
/// including originating channel capabilities and the list of connected channels.
pub fn inbound_to_event(msg: &ChannelMessage, message_event: &str, slash_commands: bool) -> Value {
    inbound_to_event_with_caps(msg, message_event, slash_commands, None, &[])
}

/// Like [`inbound_to_event`], enriched with channel capability hints and connected channel names
/// so an orchestrator (such as `starness-claw`) can adapt UX and cross-channel routing.
pub fn inbound_to_event_with_caps(
    msg: &ChannelMessage,
    message_event: &str,
    slash_commands: bool,
    channel_caps: Option<Value>,
    connected_channels: &[String],
) -> Value {
    let trimmed = msg.content.trim();
    if slash_commands {
        if trimmed == "/approve" {
            return json!({
                "type": "APPROVE",
                "channel": msg.channel,
                "sender": msg.sender,
                "chat_id": msg.reply_target,
                "thread_id": msg.thread_ts,
            });
        }
        if let Some(rest) = trimmed.strip_prefix("/reject")
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return json!({
                "type": "REJECT",
                "reason": rest.trim(),
                "feedback": rest.trim(),
                "channel": msg.channel,
                "sender": msg.sender,
                "chat_id": msg.reply_target,
                "thread_id": msg.thread_ts,
            });
        }
        if trimmed == "/cancel" {
            return json!({
                "type": "CANCEL",
                "channel": msg.channel,
                "sender": msg.sender,
                "chat_id": msg.reply_target,
                "thread_id": msg.thread_ts,
            });
        }
    }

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

struct SessionSlot {
    last_inbound: Arc<Mutex<ChannelMessage>>,
}

/// Runs all enabled channels concurrently and bridges them to `starness serve`.
pub struct ChannelBridge {
    config: ChannelsFile,
    client: StarnessClient,
    channels: Vec<Arc<dyn Channel>>,
}

impl ChannelBridge {
    pub fn new(config: ChannelsFile, channels: Vec<Arc<dyn Channel>>) -> Self {
        let client = StarnessClient::new(config.server.url.clone());
        Self {
            config,
            client,
            channels,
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
        let channels_by_name: Arc<HashMap<String, Arc<dyn Channel>>> = Arc::new(
            self.channels
                .iter()
                .map(|c| (c.name().to_string(), Arc::clone(c)))
                .collect(),
        );
        let connected_channels: Vec<String> =
            self.channels.iter().map(|c| c.name().to_string()).collect();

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
                    if let Err(err) = self
                        .handle_inbound(
                            channel,
                            msg,
                            &sessions,
                            &channels_by_name,
                            &connected_channels,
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
        Ok(())
    }

    async fn handle_inbound(
        &self,
        channel: Arc<dyn Channel>,
        msg: ChannelMessage,
        sessions: &Arc<Mutex<HashMap<String, SessionSlot>>>,
        channels_by_name: &Arc<HashMap<String, Arc<dyn Channel>>>,
        connected_channels: &[String],
        cancel: CancellationToken,
    ) -> Result<()> {
        let instance_id = session_instance_id(
            channel.name(),
            &msg.reply_target,
            msg.thread_ts.as_deref(),
            self.config.routing.thread_sessions,
        );
        let machine = &self.config.server.machine;

        // Ensure durable instance exists (idempotent).
        self.client
            .ensure_instance(
                machine,
                &instance_id,
                self.config.server.initial_context.as_ref(),
            )
            .await?;

        // Track latest inbound message for reply threading, and spawn SSE trace subscriber once.
        let mut guard = sessions.lock().await;
        if let Some(slot) = guard.get(&instance_id) {
            *slot.last_inbound.lock().await = msg.clone();
        } else {
            let last_inbound = Arc::new(Mutex::new(msg.clone()));
            guard.insert(
                instance_id.clone(),
                SessionSlot {
                    last_inbound: Arc::clone(&last_inbound),
                },
            );

            let client = self.client.clone();
            let machine_name = machine.clone();
            let inst_id = instance_id.clone();
            let ch = Arc::clone(&channel);
            let all_channels = Arc::clone(channels_by_name);
            let routing = self.config.routing.clone();
            let sub_cancel = cancel.clone();

            tokio::spawn(async move {
                let (trace_tx, mut trace_rx) = mpsc::channel::<TraceMessage>(128);
                let stream_cancel = sub_cancel.clone();
                let stream_client = client.clone();
                let stream_machine = machine_name.clone();
                let stream_inst = inst_id.clone();
                let stream_task = tokio::spawn(async move {
                    if let Err(err) = stream_client
                        .stream_trace(&stream_machine, &stream_inst, trace_tx, stream_cancel)
                        .await
                    {
                        warn!(instance = %stream_inst, "SSE trace stream ended with error: {err:#}");
                    }
                });

                let mut last_sent_reply: Option<String> = None;

                loop {
                    tokio::select! {
                        _ = sub_cancel.cancelled() => break,
                        maybe_rec = trace_rx.recv() => {
                            let Some(rec) = maybe_rec else { break };
                            match rec.kind.as_str() {
                                "service_started" if routing.typing_indicators => {
                                    let latest = last_inbound.lock().await.clone();
                                    let _ = ch.start_typing(&latest.reply_target).await;
                                }
                                "event_emitted" => {
                                    let Some(ev_name) = rec.event.as_deref() else {
                                        continue;
                                    };
                                    let latest = last_inbound.lock().await.clone();
                                    if ev_name == routing.reply_event {
                                        if let Some(reply) = extract_emitted_reply(&rec.payload) {
                                            let outbound = SendMessage::reply_to(&latest, reply.clone());
                                            if let Err(err) = ch.send_final(&outbound).await {
                                                error!(channel = ch.name(), instance = %inst_id, "failed sending emitted reply: {err:#}");
                                            } else {
                                                last_sent_reply = Some(reply);
                                            }
                                        }
                                    } else if ev_name == "TYPING" {
                                        let active = rec
                                            .payload
                                            .get("active")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(true);
                                        if active {
                                            let _ = ch.start_typing(&latest.reply_target).await;
                                        } else {
                                            let _ = ch.stop_typing(&latest.reply_target).await;
                                        }
                                    } else if ev_name == "REACT"
                                        && let Some(emoji) = rec.payload.get("emoji").and_then(Value::as_str)
                                    {
                                        let normalized = normalize_reaction_emoji(emoji);
                                        if let Err(err) = ch
                                            .add_reaction(&latest.reply_target, &latest.id, &normalized)
                                            .await
                                        {
                                            warn!(
                                                channel = ch.name(),
                                                instance = %inst_id,
                                                channel_id = %latest.reply_target,
                                                message_id = %latest.id,
                                                emoji = %normalized,
                                                "failed adding reaction: {err:#}"
                                            );
                                        }
                                    } else if ev_name == "CHOICE" || ev_name == "APPROVAL_PROMPT" {
                                        if let Some((prompt, options)) = extract_choice_payload(&rec.payload)
                                            && let Err(err) = ch.send_choice(&latest.reply_target, &prompt, &options).await
                                        {
                                            error!(channel = ch.name(), instance = %inst_id, "failed sending choice prompt: {err:#}");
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
                                            .unwrap_or(&latest.reply_target);
                                        if let Some(text) = extract_emitted_reply(&rec.payload) {
                                            if let Some(dest) = all_channels.get(target_channel) {
                                                if !dest.supports_outbound_send() {
                                                    warn!(channel = target_channel, "channel does not support outbound send; dropping CHANNEL_SEND");
                                                    continue;
                                                }
                                                let mut outbound = SendMessage::new(text, recipient);
                                                if let Some(subj) = rec.payload.get("subject").and_then(Value::as_str) {
                                                    outbound = outbound.subject(subj);
                                                }
                                                if let Some(thread) = rec.payload.get("thread_id").and_then(Value::as_str) {
                                                    outbound = outbound.in_thread(Some(thread.to_string()));
                                                }
                                                if let Err(err) = dest.send(&outbound).await {
                                                    error!(channel = target_channel, recipient, "failed sending CHANNEL_SEND: {err:#}");
                                                }
                                            } else {
                                                warn!(channel = target_channel, "CHANNEL_SEND target channel is not connected");
                                            }
                                        }
                                    }
                                }
                                "transition" => {
                                    if let Some(reply) = extract_reply(&rec, &routing.reply_fields, &routing.reply_states)
                                        && last_sent_reply.as_deref() != Some(reply.as_str())
                                    {
                                        let latest = last_inbound.lock().await.clone();
                                        let outbound = SendMessage::reply_to(&latest, reply.clone());
                                        if let Err(err) = ch.send_final(&outbound).await {
                                            error!(channel = ch.name(), instance = %inst_id, "failed sending reply: {err:#}");
                                        } else {
                                            last_sent_reply = Some(reply);
                                        }
                                    }
                                }
                                "error" => {
                                    if let Some(err_msg) = rec.message.as_deref().or(rec.error.as_deref()) {
                                        let latest = last_inbound.lock().await.clone();
                                        let outbound = SendMessage::reply_to(
                                            &latest,
                                            format!("Workflow error: {err_msg}"),
                                        );
                                        let _ = ch.send(&outbound).await;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                stream_task.abort();
            });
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
            self.config.routing.slash_commands,
            Some(caps),
            connected_channels,
        );
        self.client.send_event(machine, &instance_id, &event).await?;
        Ok(())
    }
}
