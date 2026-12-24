use anyhow::Result;
use async_trait::async_trait;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use proptest::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};
use starness_channels::bridge::{
    ChannelBridge, PersistedSession, extract_reply, inbound_to_event, inbound_to_event_with_caps,
    normalize_reaction_emoji, session_instance_id,
};
use starness_channels::config::ChannelsFile;
use starness_channels::discord::{
    BoundedThreadCache, is_discord_user_allowed, parse_discord_reaction, parse_discord_snowflake,
    resolve_discord_send_target, resolve_thread_channel, split_discord_message, strip_bot_mention,
};
use starness_channels::registry::build_channels;
use starness_channels::secrets::{MemorySecretResolver, resolve_secret_string};
use starness_channels::starness_client::{
    AuthError, SseFrameDecoder, StarnessClient, TraceMessage,
};
use std::collections::{BTreeMap, HashMap};
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};
use zeroclaw_api::channel::{
    Channel, ChannelConversationScope, ChannelMessage, FinalizePartialDelivery,
    FinalizeUndelivered, SendMessage,
};

type RecordedChoice = (String, String, Vec<(String, String)>);

/// In-memory stub `Channel` for deterministic end-to-end bridge tests.
struct StubChannel {
    name: String,
    inbound_rx: Mutex<Option<mpsc::Receiver<ChannelMessage>>>,
    sent: Arc<Mutex<Vec<SendMessage>>>,
    fail_next_sends: Arc<AtomicUsize>,
    typing_recipients: Arc<Mutex<Vec<String>>>,
    reactions: Arc<Mutex<Vec<(String, String, String)>>>,
    choices: Arc<Mutex<Vec<RecordedChoice>>>,
}

impl StubChannel {
    fn new(name: &str) -> (Arc<Self>, mpsc::Sender<ChannelMessage>) {
        let (tx, rx) = mpsc::channel(32);
        let ch = Arc::new(Self {
            name: name.to_string(),
            inbound_rx: Mutex::new(Some(rx)),
            sent: Arc::new(Mutex::new(Vec::new())),
            fail_next_sends: Arc::new(AtomicUsize::new(0)),
            typing_recipients: Arc::new(Mutex::new(Vec::new())),
            reactions: Arc::new(Mutex::new(Vec::new())),
            choices: Arc::new(Mutex::new(Vec::new())),
        });
        (ch, tx)
    }
}

impl Attributable for StubChannel {
    fn role(&self) -> Role {
        Role::Channel(ChannelKind::Cli)
    }

    fn alias(&self) -> &str {
        "stub"
    }
}

#[async_trait]
impl Channel for StubChannel {
    fn name(&self) -> &str {
        &self.name
    }

    async fn send(&self, message: &SendMessage) -> Result<()> {
        if self
            .fail_next_sends
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                n.checked_sub(1)
            })
            .is_ok()
        {
            anyhow::bail!("simulated transient channel send error");
        }
        self.sent.lock().await.push(message.clone());
        Ok(())
    }

    async fn listen(&self, tx: mpsc::Sender<ChannelMessage>) -> Result<()> {
        let Some(mut rx) = self.inbound_rx.lock().await.take() else {
            return Ok(());
        };
        while let Some(msg) = rx.recv().await {
            if tx.send(msg).await.is_err() {
                break;
            }
        }
        Ok(())
    }

    async fn start_typing(&self, recipient: &str) -> Result<()> {
        self.typing_recipients
            .lock()
            .await
            .push(recipient.to_string());
        Ok(())
    }

    async fn add_reaction(&self, channel_id: &str, message_id: &str, emoji: &str) -> Result<()> {
        self.reactions.lock().await.push((
            channel_id.to_string(),
            message_id.to_string(),
            emoji.to_string(),
        ));
        Ok(())
    }

    async fn send_choice(
        &self,
        recipient: &str,
        prompt: &str,
        options: &[(String, String)],
    ) -> Result<()> {
        self.choices.lock().await.push((
            recipient.to_string(),
            prompt.to_string(),
            options.to_vec(),
        ));
        Ok(())
    }
}

fn sample_message(channel: &str, content: &str, thread_ts: Option<&str>) -> ChannelMessage {
    ChannelMessage {
        id: "msg-1".to_string(),
        sender: "alice".to_string(),
        platform_sender_id: Some("u-42".to_string()),
        reply_target: "chat-99".to_string(),
        content: content.to_string(),
        channel: channel.to_string(),
        channel_alias: Some("default".to_string()),
        timestamp: 1_700_000_000,
        thread_ts: thread_ts.map(str::to_string),
        interruption_scope_id: None,
        attachments: vec![],
        subject: None,
        internal_sop_event: None,
        passive_context: false,
        explicitly_addressed: true,
        conversation_scope: ChannelConversationScope::Sender,
        references: vec![],
        voice_origin: false,
    }
}

#[test]
fn secret_resolution_supports_env_keychain_and_fallback() {
    let mut resolver = MemorySecretResolver::default();
    resolver
        .env
        .insert("FROM_ENV".to_string(), "env-secret".to_string());
    resolver
        .keychain
        .insert("FROM_KEYCHAIN".to_string(), "kc-secret".to_string());

    assert_eq!(
        resolve_secret_string("${FROM_ENV}", &resolver).unwrap(),
        "env-secret"
    );
    assert_eq!(
        resolve_secret_string("${FROM_KEYCHAIN}", &resolver).unwrap(),
        "kc-secret"
    );
    assert_eq!(
        resolve_secret_string("keychain:FROM_KEYCHAIN", &resolver).unwrap(),
        "kc-secret"
    );
    assert_eq!(
        resolve_secret_string("env:FROM_ENV", &resolver).unwrap(),
        "env-secret"
    );
    assert!(resolve_secret_string("${MISSING_KEY}", &resolver).is_err());

    // When machine_id is set, keychain lookups are strictly machine-scoped (no silent fallback to global).
    resolver.machine_id = Some("starness_claw".to_string());
    let missing_err = resolve_secret_string("keychain:FROM_KEYCHAIN", &resolver)
        .expect_err("machine-scoped keychain lookup must not silently fall back to global entry");
    assert!(
        missing_err
            .to_string()
            .contains("starness secrets set --machine starness_claw FROM_KEYCHAIN"),
        "unexpected error: {missing_err:#}"
    );
    // Explicit `keychain:global:<KEY>` opts into the unscoped global entry.
    assert_eq!(
        resolve_secret_string("keychain:global:FROM_KEYCHAIN", &resolver).unwrap(),
        "kc-secret"
    );

    resolver.keychain.insert(
        "starness_claw/FROM_KEYCHAIN".to_string(),
        "scoped-kc-secret".to_string(),
    );
    assert_eq!(
        resolve_secret_string("keychain:FROM_KEYCHAIN", &resolver).unwrap(),
        "scoped-kc-secret"
    );
}

#[test]
fn all_inbound_messages_dispatch_message_event_without_slash_interception() {
    let msg = sample_message("slack", "hello world", Some("1700.001"));
    let ev = inbound_to_event(&msg, "MESSAGE");
    assert_eq!(ev["type"], "MESSAGE");
    assert_eq!(ev["text"], "hello world");
    assert_eq!(ev["thread_id"], "1700.001");

    for raw in ["/approve", "/reject looks risky", "/cancel", "/ship prod"] {
        let ev = inbound_to_event_with_caps(
            &sample_message("telegram", raw, None),
            "MESSAGE",
            Some("turn-1"),
            None,
            &[],
        );
        assert_eq!(ev["type"], "MESSAGE");
        assert_eq!(ev["text"], raw);
        assert_eq!(ev["turn_id"], "turn-1");
    }
}

#[test]
fn session_ids_are_deterministic_and_respect_thread_flag() {
    let a = session_instance_id("slack", "C123", Some("t1"), true);
    let b = session_instance_id("slack", "C123", Some("t1"), true);
    let c = session_instance_id("slack", "C123", Some("t2"), true);
    let d = session_instance_id("slack", "C123", Some("t2"), false);
    let e = session_instance_id("slack", "C123", None, false);

    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_eq!(d, e);
    assert!(a.starts_with("ch-slack-"));
}

#[test]
fn extract_reply_respects_fields_states_and_output() {
    let rec = TraceMessage {
        seq: 2,
        kind: "transition".to_string(),
        to: vec!["replying".to_string()],
        context: json!({"reply": "All set!"}),
        status: "running".to_string(),
        output: Value::Null,
        error: None,
        message: None,
        chunk: None,
        state: None,
        event: None,
        payload: Value::Null,
    };

    assert_eq!(
        extract_reply(&rec, &["reply".to_string()], &[]),
        Some("All set!".to_string())
    );
    assert_eq!(
        extract_reply(&rec, &["reply".to_string()], &["replying".to_string()]),
        Some("All set!".to_string())
    );
    assert_eq!(
        extract_reply(&rec, &["reply".to_string()], &["other".to_string()]),
        None
    );
}

#[test]
fn all_eight_channels_construct_offline_with_stubbed_secrets() {
    let tmp = tempfile::tempdir().unwrap();
    let example_raw = include_str!("../channels.example.toml");
    // Enable all 8 channels in the example config and point state_dir at tempdir.
    let enabled_toml = example_raw.replace("enabled = false", "enabled = true");
    let mut cfg = ChannelsFile::parse_toml(&enabled_toml).unwrap();
    cfg.routing.state_dir = Some(tmp.path().to_path_buf());

    let mut resolver = MemorySecretResolver::default();
    for (k, v) in [
        ("TELEGRAM_BOT_TOKEN", "123456:TEST_TOKEN"),
        ("SLACK_BOT_TOKEN", "xoxb-test-token"),
        ("SLACK_APP_TOKEN", "xapp-test-token"),
        ("DISCORD_BOT_TOKEN", "discord-test-token"),
        ("WHATSAPP_ACCESS_TOKEN", "wa-test-token"),
        ("WHATSAPP_VERIFY_TOKEN", "wa-verify-token"),
        ("MATRIX_ACCESS_TOKEN", "syt_test_token"),
        ("EMAIL_APP_PASSWORD", "email-test-password"),
        ("WEBHOOK_SECRET", "webhook-test-secret"),
    ] {
        resolver.keychain.insert(k.to_string(), v.to_string());
    }

    let channels = build_channels(&cfg, &resolver).expect("all 8 channels should construct offline");
    assert_eq!(channels.len(), 8);
    let names: Vec<&str> = channels.iter().map(|c| c.name()).collect();
    assert_eq!(
        names,
        vec![
            "telegram",
            "slack",
            "discord",
            "whatsapp",
            "imessage",
            "matrix",
            "email",
            "webhook",
        ]
    );
}

#[test]
fn webhook_channel_requires_secret_at_check_time() {
    let raw = r#"
[channels.webhook]
enabled = true
listen_port = 8090
"#;
    let cfg = ChannelsFile::parse_toml(raw).unwrap();
    let resolver = MemorySecretResolver::default();
    let err = build_channels(&cfg, &resolver)
        .err()
        .expect("expected missing webhook secret error");
    assert!(
        err.to_string().contains("channels.webhook.secret"),
        "unexpected error: {err:#}"
    );
}

type TraceEntry = (u64, String);
type TraceHistoryMap = HashMap<String, Vec<TraceEntry>>;
type TraceChannelMap = HashMap<String, broadcast::Sender<TraceEntry>>;
type TraceRequestLog = Vec<(String, Option<u64>, Option<u64>)>;

#[derive(Clone, Default)]
struct MockServeState {
    instances: Arc<Mutex<Vec<(String, String)>>>,
    received_events: Arc<Mutex<Vec<(String, Value)>>>,
    trace_history: Arc<Mutex<TraceHistoryMap>>,
    trace_channels: Arc<Mutex<TraceChannelMap>>,
    trace_requests: Arc<Mutex<TraceRequestLog>>,
    sse_attempts: Arc<AtomicUsize>,
}

impl MockServeState {
    async fn sender_for(&self, id: &str) -> broadcast::Sender<(u64, String)> {
        let mut map = self.trace_channels.lock().await;
        map.entry(id.to_string())
            .or_insert_with(|| broadcast::channel(64).0)
            .clone()
    }

    async fn emit_trace(&self, id: &str, seq: u64, payload: Value) {
        let json_str = payload.to_string();
        self.trace_history
            .lock()
            .await
            .entry(id.to_string())
            .or_default()
            .push((seq, json_str.clone()));
        let tx = self.sender_for(id).await;
        let _ = tx.send((seq, json_str));
    }
}

async fn mock_health() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

async fn mock_ensure_instance(
    Path(machine): Path<String>,
    State(state): State<MockServeState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let id = body["id"].as_str().unwrap_or("inst-default").to_string();
    let mut instances = state.instances.lock().await;
    if !instances.iter().any(|(m, i)| m == &machine && i == &id) {
        instances.push((machine, id.clone()));
    }
    drop(instances);
    let _ = state.sender_for(&id).await;
    Json(json!({"id": id, "status": "waiting"}))
}

async fn mock_send_event(
    Path((_machine, id)): Path<(String, String)>,
    State(state): State<MockServeState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    state
        .received_events
        .lock()
        .await
        .push((id.clone(), body.clone()));
    let _ = state.sender_for(&id).await;

    // Simulate a Starness workflow turn using explicit `event_emitted` events (`REACT`, `TYPING`, `REPLY`).
    // Workflows parse chat commands themselves from `MESSAGE.text`.
    let text = body["text"].as_str().unwrap_or("").to_string();
    let is_approval = text.trim() == "/approve";
    let turn_id = body["turn_id"].as_str().map(str::to_string);
    let reply = if is_approval {
        "Approved and executed!".to_string()
    } else {
        format!("Echo: {text}")
    };
    let state_bg = state.clone();
    let id_bg = id.clone();
    tokio::spawn(async move {
        // Give the SSE subscriber a brief moment to attach on the first turn.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let base_seq = if is_approval { 10 } else { 1 };
        state_bg
            .emit_trace(
                &id_bg,
                base_seq,
                json!({
                    "seq": base_seq,
                    "kind": "event_emitted",
                    "event": "REACT",
                    "payload": {"emoji": "👀", "turn_id": turn_id},
                }),
            )
            .await;
        state_bg
            .emit_trace(
                &id_bg,
                base_seq + 1,
                json!({
                    "seq": base_seq + 1,
                    "kind": "event_emitted",
                    "event": "TYPING",
                    "payload": {"active": true, "turn_id": turn_id},
                }),
            )
            .await;
        state_bg
            .emit_trace(
                &id_bg,
                base_seq + 2,
                json!({
                    "seq": base_seq + 2,
                    "kind": "event_emitted",
                    "event": "REPLY",
                    "payload": {"text": reply, "turn_id": turn_id},
                }),
            )
            .await;
        if !is_approval {
            state_bg
                .emit_trace(
                    &id_bg,
                    base_seq + 3,
                    json!({
                        "seq": base_seq + 3,
                        "kind": "event_emitted",
                        "event": "CHOICE",
                        "payload": {
                            "prompt": "Deploy workflow?",
                            "options": [
                                {"id": "approve", "label": "Approve"},
                                {"id": "reject", "label": "Reject"}
                            ]
                        },
                    }),
                )
                .await;
            state_bg
                .emit_trace(
                    &id_bg,
                    base_seq + 4,
                    json!({
                        "seq": base_seq + 4,
                        "kind": "event_emitted",
                        "event": "CHANNEL_SEND",
                        "payload": {
                            "channel": "telegram",
                            "to": "owner-tg-1",
                            "text": "Approval needed from Slack turn"
                        },
                    }),
                )
                .await;
        }
    });

    Json(json!({"id": id, "status": "running"}))
}

#[derive(Debug, Default, Deserialize)]
struct TraceQuery {
    after: Option<u64>,
}

async fn mock_trace_sse(
    Path((_machine, id)): Path<(String, String)>,
    Query(query): Query<TraceQuery>,
    headers: HeaderMap,
    State(state): State<MockServeState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let hdr_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());
    state
        .trace_requests
        .lock()
        .await
        .push((id.clone(), query.after, hdr_id));
    let since = query.after.or(hdr_id).unwrap_or(0);
    let rx = state.sender_for(&id).await.subscribe();
    let replay: Vec<(u64, String)> = state
        .trace_history
        .lock()
        .await
        .get(&id)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|(seq, _)| *seq > since)
        .collect();
    let mut last_replayed = since;
    for (seq, _) in &replay {
        last_replayed = last_replayed.max(*seq);
    }
    let replay_stream = tokio_stream::iter(replay).map(|(seq, line)| {
        Ok(Event::default().id(seq.to_string()).data(line))
    });
    let live_stream = BroadcastStream::new(rx).filter_map(move |item| match item {
        Ok((seq, line)) if seq > last_replayed => {
            Some(Ok(Event::default().id(seq.to_string()).data(line)))
        }
        _ => None,
    });
    Sse::new(replay_stream.chain(live_stream)).keep_alive(KeepAlive::default())
}

#[tokio::test]
async fn end_to_end_bridge_routes_messages_typing_and_replies() {
    let serve_state = MockServeState::default();
    let app = Router::new()
        .route("/health", get(mock_health))
        .route("/statecharts/{machine}/instances", post(mock_ensure_instance))
        .route(
            "/statecharts/{machine}/instances/{id}/events",
            post(mock_send_event),
        )
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(mock_trace_sse),
        )
        .with_state(serve_state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let tmp_dir = tempfile::tempdir().unwrap();
    let state_path = tmp_dir.path().join("bridge-state.json");

    let mut cfg = ChannelsFile::default();
    cfg.server.url = format!("http://{addr}");
    cfg.server.machine = "starness_claw".to_string();
    cfg.routing.state_path = Some(state_path.clone());

    let (slack_channel, inbound_tx) = StubChannel::new("slack");
    let (telegram_channel, _tg_tx) = StubChannel::new("telegram");
    let cancel = CancellationToken::new();
    let bridge = ChannelBridge::new(
        cfg,
        vec![slack_channel.clone(), telegram_channel.clone()],
    );
    let bridge_task = tokio::spawn({
        let c = cancel.clone();
        async move { bridge.run(c).await }
    });

    // Send a threaded chat message followed by a slash command `/approve`.
    inbound_tx
        .send(sample_message("slack", "build me a triage chart", Some("1700.42")))
        .await
        .unwrap();

    // Wait for first reply, CHOICE prompt, and cross-channel Telegram alert to arrive.
    for _ in 0..40 {
        if !slack_channel.sent.lock().await.is_empty()
            && !slack_channel.choices.lock().await.is_empty()
            && !telegram_channel.sent.lock().await.is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    inbound_tx
        .send(sample_message("slack", "/approve", Some("1700.42")))
        .await
        .unwrap();

    for _ in 0..40 {
        if slack_channel.sent.lock().await.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    cancel.cancel();
    let _ = bridge_task.await;
    server_task.abort();

    let sent = slack_channel.sent.lock().await;
    assert_eq!(sent.len(), 2, "expected 2 outbound replies, got {sent:?}");
    assert_eq!(sent[0].content, "Echo: build me a triage chart");
    assert_eq!(sent[0].recipient, "chat-99");
    assert_eq!(sent[0].thread_ts.as_deref(), Some("1700.42"));
    assert_eq!(sent[1].content, "Approved and executed!");

    let typing = slack_channel.typing_recipients.lock().await;
    assert!(!typing.is_empty(), "expected typing indicator to fire");
    assert_eq!(typing[0], "chat-99");

    let reactions = slack_channel.reactions.lock().await;
    assert!(!reactions.is_empty(), "expected reaction to fire");
    assert_eq!(reactions[0], ("chat-99".to_string(), "msg-1".to_string(), "👀".to_string()));

    let choices = slack_channel.choices.lock().await;
    assert_eq!(choices.len(), 1);
    assert_eq!(choices[0].1, "Deploy workflow?");
    assert_eq!(
        choices[0].2,
        vec![
            ("approve".to_string(), "Approve".to_string()),
            ("reject".to_string(), "Reject".to_string()),
        ]
    );

    let tg_sent = telegram_channel.sent.lock().await;
    assert_eq!(tg_sent.len(), 1);
    assert_eq!(tg_sent[0].recipient, "owner-tg-1");
    assert_eq!(tg_sent[0].content, "Approval needed from Slack turn");

    let events = serve_state.received_events.lock().await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].1["type"], "MESSAGE");
    assert!(events[0].1["turn_id"].as_str().is_some());
    assert_eq!(events[0].1["channel_caps"]["name"], "slack");
    assert_eq!(events[0].1["connected_channels"], json!(["slack", "telegram"]));
    assert_eq!(events[1].1["type"], "MESSAGE");
    assert_eq!(events[1].1["text"], "/approve");
    assert_ne!(events[0].1["turn_id"], events[1].1["turn_id"]);
    // Both messages in the same thread share the same deterministic Starness instance ID.
    assert_eq!(events[0].0, events[1].0);
    assert_eq!(serve_state.instances.lock().await.len(), 1);
    let persisted: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    let cursor = persisted["sessions"][&events[0].0]["delivery_cursor"]
        .as_u64()
        .unwrap_or(0);
    assert!(cursor >= 12, "expected local delivery cursor to advance, got {persisted}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&state_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "bridge state file must be private (0600), got {mode:o}");
    }
}

#[test]
fn react_emoji_normalization_handles_shortcodes_unicode_and_custom_discord() {
    assert_eq!(normalize_reaction_emoji(":eyes:"), "👀");
    assert_eq!(normalize_reaction_emoji(" :white_check_mark: "), "✅");
    assert_eq!(normalize_reaction_emoji("👀"), "👀");
    assert_eq!(
        normalize_reaction_emoji("my_emoji:123456789012345678"),
        "my_emoji:123456789012345678"
    );
    assert_eq!(
        normalize_reaction_emoji("<:my_emoji:123456789012345678>"),
        "<:my_emoji:123456789012345678>"
    );
}

#[test]
fn discord_adapter_helpers_parse_snowflakes_reactions_mentions_and_chunks() {
    assert_eq!(
        parse_discord_snowflake("123456789012345678").unwrap(),
        123_456_789_012_345_678
    );
    assert_eq!(
        parse_discord_snowflake("discord_123456789012345678").unwrap(),
        123_456_789_012_345_678
    );
    assert!(parse_discord_snowflake("not-a-snowflake").is_err());

    assert!(matches!(
        parse_discord_reaction("👀").unwrap(),
        serenity::all::ReactionType::Unicode(ref u) if u == "👀"
    ));
    assert!(matches!(
        parse_discord_reaction("party:9876543210").unwrap(),
        serenity::all::ReactionType::Custom { animated: false, .. }
    ));
    assert!(matches!(
        parse_discord_reaction("<a:spin:9876543210>").unwrap(),
        serenity::all::ReactionType::Custom { animated: true, .. }
    ));
    assert!(parse_discord_reaction("   ").is_err());

    assert!(!is_discord_user_allowed(&[], "42", "alice"));
    assert!(is_discord_user_allowed(&["*".to_string()], "42", "alice"));
    assert!(is_discord_user_allowed(&["42".to_string()], "42", "alice"));
    assert!(is_discord_user_allowed(&["Alice".to_string()], "42", "alice"));
    assert!(!is_discord_user_allowed(&["99".to_string()], "42", "alice"));

    let bot_id = serenity::all::UserId::new(111222333);
    assert_eq!(
        strip_bot_mention("<@111222333> hello there", bot_id),
        ("hello there".to_string(), true)
    );
    assert_eq!(
        strip_bot_mention("<@!111222333> status", bot_id),
        ("status".to_string(), true)
    );
    assert_eq!(
        strip_bot_mention("plain message", bot_id),
        ("plain message".to_string(), false)
    );

    let long = "word ".repeat(500);
    let chunks = split_discord_message(&long, 2000);
    assert_eq!(chunks.len(), 2);
    assert!(chunks.iter().all(|c| c.chars().count() <= 2000));
}

#[test]
fn rustls_aws_lc_rs_crypto_provider_installs_cleanly() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    assert!(rustls::crypto::CryptoProvider::get_default().is_some());
}

struct FailingReactionChannel {
    inner: Arc<StubChannel>,
}

impl Attributable for FailingReactionChannel {
    fn role(&self) -> Role {
        Role::Channel(ChannelKind::Discord)
    }

    fn alias(&self) -> &str {
        "discord-test"
    }
}

#[async_trait]
impl Channel for FailingReactionChannel {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn send(&self, message: &SendMessage) -> Result<()> {
        self.inner.send(message).await
    }

    async fn listen(&self, tx: mpsc::Sender<ChannelMessage>) -> Result<()> {
        self.inner.listen(tx).await
    }

    async fn add_reaction(&self, channel_id: &str, message_id: &str, emoji: &str) -> Result<()> {
        self.inner.add_reaction(channel_id, message_id, emoji).await?;
        anyhow::bail!("simulated Discord 403 Missing Permissions")
    }
}

#[tokio::test]
async fn bridge_normalizes_discord_react_shortcode_and_survives_reaction_errors() {
    let serve_state = MockServeState::default();

    async fn mock_send_event_shortcode(
        Path((_machine, id)): Path<(String, String)>,
        State(state): State<MockServeState>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let state_bg = state.clone();
        let id_bg = id.clone();
        let text = body["text"].as_str().unwrap_or("").to_string();
        let turn_id = body["turn_id"].as_str().map(str::to_string);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            state_bg
                .emit_trace(
                    &id_bg,
                    1,
                    json!({
                        "seq": 1,
                        "kind": "event_emitted",
                        "event": "REACT",
                        "payload": {"emoji": ":eyes:", "turn_id": turn_id},
                    }),
                )
                .await;
            state_bg
                .emit_trace(
                    &id_bg,
                    2,
                    json!({
                        "seq": 2,
                        "kind": "event_emitted",
                        "event": "REPLY",
                        "payload": {"text": format!("Done: {text}"), "turn_id": turn_id},
                    }),
                )
                .await;
        });
        Json(json!({"id": id, "status": "running"}))
    }

    let app = Router::new()
        .route("/health", get(mock_health))
        .route("/statecharts/{machine}/instances", post(mock_ensure_instance))
        .route(
            "/statecharts/{machine}/instances/{id}/events",
            post(mock_send_event_shortcode),
        )
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(mock_trace_sse),
        )
        .with_state(serve_state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let mut cfg = ChannelsFile::default();
    cfg.server.url = format!("http://{addr}");
    cfg.server.machine = "starness_claw".to_string();

    let (stub, inbound_tx) = StubChannel::new("discord");
    let discord_ch: Arc<dyn Channel> = Arc::new(FailingReactionChannel {
        inner: Arc::clone(&stub),
    });

    let cancel = CancellationToken::new();
    let bridge = ChannelBridge::new(cfg, vec![discord_ch]);
    let bridge_task = tokio::spawn({
        let c = cancel.clone();
        async move { bridge.run(c).await }
    });

    let mut msg = sample_message("discord", "check reactions", None);
    msg.id = "123456789012345678".to_string();
    msg.reply_target = "999888777666555444".to_string();
    inbound_tx.send(msg).await.unwrap();

    for _ in 0..40 {
        if !stub.sent.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    cancel.cancel();
    let _ = bridge_task.await;
    server_task.abort();

    let reactions = stub.reactions.lock().await;
    assert_eq!(
        *reactions,
        vec![(
            "999888777666555444".to_string(),
            "123456789012345678".to_string(),
            "👀".to_string(),
        )]
    );

    let sent = stub.sent.lock().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].content, "Done: check reactions");
}

#[tokio::test]
async fn concurrent_overlapping_turns_route_by_turn_id_with_latest_fallback() {
    let serve_state = MockServeState::default();

    async fn mock_overlapping_events(
        Path((_machine, id)): Path<(String, String)>,
        State(state): State<MockServeState>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        state
            .received_events
            .lock()
            .await
            .push((id.clone(), body.clone()));
        let text = body["text"].as_str().unwrap_or("").to_string();
        let turn_id = body["turn_id"].as_str().unwrap_or("").to_string();
        let state_bg = state.clone();
        let id_bg = id.clone();

        if text == "first" {
            tokio::spawn(async move {
                // Wait so "second" arrives before "first" replies.
                tokio::time::sleep(Duration::from_millis(80)).await;
                state_bg
                    .emit_trace(
                        &id_bg,
                        1,
                        json!({
                            "seq": 1,
                            "kind": "event_emitted",
                            "event": "REACT",
                            "payload": {"emoji": "👀", "turn_id": turn_id},
                        }),
                    )
                    .await;
                state_bg
                    .emit_trace(
                        &id_bg,
                        2,
                        json!({
                            "seq": 2,
                            "kind": "event_emitted",
                            "event": "REPLY",
                            "payload": {"text": "reply-to-first", "turn_id": turn_id},
                        }),
                    )
                    .await;
                // Outbound event omitting `turn_id` falls back to latest turn (`msg-2`).
                state_bg
                    .emit_trace(
                        &id_bg,
                        3,
                        json!({
                            "seq": 3,
                            "kind": "event_emitted",
                            "event": "REACT",
                            "payload": {"emoji": "✅"},
                        }),
                    )
                    .await;
            });
        }
        Json(json!({"id": id, "status": "running"}))
    }

    let app = Router::new()
        .route("/health", get(mock_health))
        .route("/statecharts/{machine}/instances", post(mock_ensure_instance))
        .route(
            "/statecharts/{machine}/instances/{id}/events",
            post(mock_overlapping_events),
        )
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(mock_trace_sse),
        )
        .with_state(serve_state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let mut cfg = ChannelsFile::default();
    cfg.server.url = format!("http://{addr}");
    cfg.server.machine = "overlap_m".to_string();
    // Disable thread session isolation so both messages share one instance.
    cfg.routing.thread_sessions = false;

    let (slack, inbound_tx) = StubChannel::new("slack");
    let cancel = CancellationToken::new();
    let bridge_task = tokio::spawn({
        let c = cancel.clone();
        let ch = slack.clone();
        async move { ChannelBridge::new(cfg, vec![ch]).run(c).await }
    });

    let mut msg1 = sample_message("slack", "first", Some("thread-1"));
    msg1.id = "msg-1".to_string();
    let mut msg2 = sample_message("slack", "second", Some("thread-2"));
    msg2.id = "msg-2".to_string();

    inbound_tx.send(msg1).await.unwrap();
    tokio::time::sleep(Duration::from_millis(15)).await;
    inbound_tx.send(msg2).await.unwrap();

    for _ in 0..50 {
        if !slack.sent.lock().await.is_empty() && slack.reactions.lock().await.len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    cancel.cancel();
    let _ = bridge_task.await;
    server_task.abort();

    let sent = slack.sent.lock().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].content, "reply-to-first");
    assert_eq!(
        sent[0].thread_ts.as_deref(),
        Some("thread-1"),
        "turn_id-scoped reply must preserve originating thread metadata"
    );

    let reactions = slack.reactions.lock().await;
    assert_eq!(
        *reactions,
        vec![
            ("chat-99".to_string(), "msg-1".to_string(), "👀".to_string()),
            ("chat-99".to_string(), "msg-2".to_string(), "✅".to_string()),
        ]
    );
}

#[tokio::test]
async fn startup_reattaches_local_state_sessions_and_resumes_from_delivery_cursor() {
    let serve_state = MockServeState::default();
    let inst_id = "prebound-inst-1".to_string();
    let tmp_dir = tempfile::tempdir().unwrap();
    let state_path = tmp_dir.path().join("bridge-state.json");
    let seed_session = PersistedSession {
        machine: "reattach_m".to_string(),
        channel: "slack".to_string(),
        reply_target: "C-resume".to_string(),
        thread_ts: Some("1700.77".to_string()),
        instance_id: inst_id.clone(),
        delivery_cursor: 2,
    };
    let mut seed_map = BTreeMap::new();
    seed_map.insert(inst_id.clone(), seed_session);
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&json!({"sessions": seed_map})).unwrap(),
    )
    .unwrap();

    serve_state
        .emit_trace(
            &inst_id,
            1,
            json!({
                "seq": 1,
                "kind": "event_emitted",
                "event": "REPLY",
                "payload": {"text": "already-delivered-1"},
            }),
        )
        .await;
    serve_state
        .emit_trace(
            &inst_id,
            2,
            json!({
                "seq": 2,
                "kind": "event_emitted",
                "event": "REPLY",
                "payload": {"text": "already-delivered-2"},
            }),
        )
        .await;
    serve_state
        .emit_trace(
            &inst_id,
            3,
            json!({
                "seq": 3,
                "kind": "event_emitted",
                "event": "REPLY",
                "payload": {"text": "missed-while-restarting-3"},
            }),
        )
        .await;

    let app = Router::new()
        .route("/health", get(mock_health))
        .route("/statecharts/{machine}/instances", post(mock_ensure_instance))
        .route(
            "/statecharts/{machine}/instances/{id}/events",
            post(mock_send_event),
        )
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(mock_trace_sse),
        )
        .with_state(serve_state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let mut cfg = ChannelsFile::default();
    cfg.server.url = format!("http://{addr}");
    cfg.server.machine = "reattach_m".to_string();
    cfg.routing.state_path = Some(state_path.clone());

    let (slack, _inbound_tx) = StubChannel::new("slack");
    let cancel = CancellationToken::new();
    let bridge = ChannelBridge::new(cfg, vec![slack.clone()]);
    let bridge_task = tokio::spawn({
        let c = cancel.clone();
        async move { bridge.run(c).await }
    });

    for _ in 0..40 {
        let raw = std::fs::read_to_string(&state_path).unwrap_or_default();
        let val: Value = serde_json::from_str(&raw).unwrap_or_default();
        let cursor = val["sessions"][&inst_id]["delivery_cursor"]
            .as_u64()
            .unwrap_or(0);
        if !slack.sent.lock().await.is_empty() && cursor >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    cancel.cancel();
    let _ = bridge_task.await;
    server_task.abort();

    let sent = slack.sent.lock().await;
    assert_eq!(sent.len(), 1, "only seq > 2 should be delivered, got {sent:?}");
    assert_eq!(sent[0].content, "missed-while-restarting-3");
    assert_eq!(sent[0].recipient, "C-resume");
    assert_eq!(sent[0].thread_ts.as_deref(), Some("1700.77"));

    let trace_reqs = serve_state.trace_requests.lock().await;
    assert_eq!(trace_reqs[0], (inst_id.clone(), Some(2), Some(2)));
    let final_state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(final_state["sessions"][&inst_id]["delivery_cursor"], 3);
}

#[tokio::test]
async fn sse_reconnect_resumes_from_local_cursor_without_replaying_old_frames() {
    let serve_state = MockServeState::default();

    async fn mock_flaky_sse(
        Path((_machine, id)): Path<(String, String)>,
        Query(query): Query<TraceQuery>,
        headers: HeaderMap,
        State(st): State<MockServeState>,
    ) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
        let hdr_id = headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        st.trace_requests
            .lock()
            .await
            .push((id.clone(), query.after, hdr_id));
        let since = query.after.or(hdr_id).unwrap_or(0);
        let attempt = st.sse_attempts.fetch_add(1, Ordering::SeqCst);

        let frames: Vec<Result<Event, Infallible>> = if attempt == 0 {
            vec![
                Ok(Event::default().id("1").data(
                    json!({
                        "seq": 1,
                        "kind": "event_emitted",
                        "event": "REPLY",
                        "payload": {"text": "part-1"},
                    })
                    .to_string(),
                )),
            ]
        } else {
            vec![
                // Intentionally include boundary frame seq == 1 to verify client dedupe too.
                Ok(Event::default().id("1").data(
                    json!({
                        "seq": 1,
                        "kind": "event_emitted",
                        "event": "REPLY",
                        "payload": {"text": "part-1-dup"},
                    })
                    .to_string(),
                )),
                Ok(Event::default().id("2").data(
                    json!({
                        "seq": 2,
                        "kind": "event_emitted",
                        "event": "REPLY",
                        "payload": {"text": "part-2"},
                        "status": "completed",
                    })
                    .to_string(),
                )),
            ]
            .into_iter()
            .filter(|_| since <= 2)
            .collect()
        };
        Sse::new(tokio_stream::iter(frames))
    }

    let tmp_dir = tempfile::tempdir().unwrap();
    let state_path = tmp_dir.path().join("bridge-state.json");
    let mut seed_map = BTreeMap::new();
    seed_map.insert(
        "flaky-1".to_string(),
        PersistedSession {
            machine: "flaky_m".to_string(),
            channel: "slack".to_string(),
            reply_target: "C-flaky".to_string(),
            thread_ts: None,
            instance_id: "flaky-1".to_string(),
            delivery_cursor: 0,
        },
    );
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&json!({"sessions": seed_map})).unwrap(),
    )
    .unwrap();

    let app = Router::new()
        .route("/health", get(mock_health))
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(mock_flaky_sse),
        )
        .with_state(serve_state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let mut cfg = ChannelsFile::default();
    cfg.server.url = format!("http://{addr}");
    cfg.server.machine = "flaky_m".to_string();
    cfg.routing.state_path = Some(state_path.clone());

    let (slack, _inbound_tx) = StubChannel::new("slack");
    let cancel = CancellationToken::new();
    let bridge_task = tokio::spawn({
        let c = cancel.clone();
        let ch = slack.clone();
        async move { ChannelBridge::new(cfg, vec![ch]).run(c).await }
    });

    for _ in 0..50 {
        let raw = std::fs::read_to_string(&state_path).unwrap_or_default();
        let val: Value = serde_json::from_str(&raw).unwrap_or_default();
        let cleaned = val["sessions"].get("flaky-1").is_none();
        if slack.sent.lock().await.len() >= 2 && cleaned {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    cancel.cancel();
    let _ = bridge_task.await;
    server_task.abort();

    let contents: Vec<String> = slack
        .sent
        .lock()
        .await
        .iter()
        .map(|m| m.content.clone())
        .collect();
    assert_eq!(contents, vec!["part-1", "part-2"]);

    let reqs = serve_state.trace_requests.lock().await;
    assert!(reqs.len() >= 2, "expected reconnect request, got {reqs:?}");
    assert_eq!(reqs[0].1, Some(0));
    assert_eq!(reqs[1].1, Some(1));
    assert_eq!(reqs[1].2, Some(1));
    let final_state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert!(
        final_state["sessions"].get("flaky-1").is_none(),
        "completed session must be cleaned from bridge state, got {final_state}"
    );
}

#[tokio::test]
async fn completed_and_purged_sessions_cleanup_state_and_do_not_spin_reconnects() {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let serve_state = MockServeState::default();
    let status_checks = Arc::new(AtomicUsize::new(0));
    let checks_for_route = Arc::clone(&status_checks);

    async fn mock_empty_or_404_sse(
        Path((_machine, id)): Path<(String, String)>,
        Query(query): Query<TraceQuery>,
        headers: HeaderMap,
        State(st): State<MockServeState>,
    ) -> axum::response::Response {
        let hdr_id = headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        st.trace_requests
            .lock()
            .await
            .push((id.clone(), query.after, hdr_id));
        if id == "purged-1" {
            return (StatusCode::NOT_FOUND, Json(json!({"error": "not found"}))).into_response();
        }
        // Empty clean EOF for already-completed session.
        let empty = tokio_stream::iter(Vec::<Result<Event, Infallible>>::new());
        Sse::new(empty).into_response()
    }

    let app = Router::new()
        .route("/health", get(mock_health))
        .route(
            "/statecharts/{machine}/instances/{id}",
            get(move |Path((_m, id)): Path<(String, String)>| {
                let c = Arc::clone(&checks_for_route);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    if id == "completed-1" {
                        (
                            StatusCode::OK,
                            Json(json!({"id": id, "status": "completed", "done": true})),
                        )
                    } else {
                        (StatusCode::NOT_FOUND, Json(json!({"error": "not found"})))
                    }
                }
            }),
        )
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(mock_empty_or_404_sse),
        )
        .with_state(serve_state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let tmp_dir = tempfile::tempdir().unwrap();
    let state_path = tmp_dir.path().join("bridge-state.json");
    let mut seed = BTreeMap::new();
    for id in ["completed-1", "purged-1"] {
        seed.insert(
            id.to_string(),
            PersistedSession {
                machine: "clean_m".to_string(),
                channel: "slack".to_string(),
                reply_target: "C-clean".to_string(),
                thread_ts: None,
                instance_id: id.to_string(),
                delivery_cursor: 5,
            },
        );
    }
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&json!({"sessions": seed})).unwrap(),
    )
    .unwrap();

    let mut cfg = ChannelsFile::default();
    cfg.server.url = format!("http://{addr}");
    cfg.server.machine = "clean_m".to_string();
    cfg.routing.state_path = Some(state_path.clone());

    let (slack, _inbound_tx) = StubChannel::new("slack");
    let cancel = CancellationToken::new();
    let bridge_task = tokio::spawn({
        let c = cancel.clone();
        async move { ChannelBridge::new(cfg, vec![slack]).run(c).await }
    });

    for _ in 0..40 {
        let raw = std::fs::read_to_string(&state_path).unwrap_or_default();
        let val: Value = serde_json::from_str(&raw).unwrap_or_default();
        if val["sessions"]
            .as_object()
            .is_some_and(|m| m.is_empty())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Give time to confirm neither session reconnect-loops.
    tokio::time::sleep(Duration::from_millis(180)).await;
    cancel.cancel();
    let _ = bridge_task.await;
    server_task.abort();

    let final_state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(final_state["sessions"], json!({}));
    assert_eq!(status_checks.load(Ordering::SeqCst), 1);

    let reqs = serve_state.trace_requests.lock().await;
    assert_eq!(
        reqs.iter().filter(|(id, _, _)| id == "completed-1").count(),
        1
    );
    assert_eq!(
        reqs.iter().filter(|(id, _, _)| id == "purged-1").count(),
        1
    );
}

#[tokio::test]
async fn failed_outbound_delivery_does_not_advance_cursor_and_retries_on_reconnect() {
    let serve_state = MockServeState::default();

    async fn mock_retry_sse(
        Path((_machine, id)): Path<(String, String)>,
        Query(query): Query<TraceQuery>,
        headers: HeaderMap,
        State(st): State<MockServeState>,
    ) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
        let hdr_id = headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        st.trace_requests
            .lock()
            .await
            .push((id, query.after, hdr_id));
        let since = query.after.or(hdr_id).unwrap_or(0);
        let all = vec![
            (
                1u64,
                json!({
                    "seq": 1,
                    "kind": "event_emitted",
                    "event": "REPLY",
                    "payload": {"text": "first-ok"},
                }),
            ),
            (
                2u64,
                json!({
                    "seq": 2,
                    "kind": "event_emitted",
                    "event": "REPLY",
                    "payload": {"text": "retry-me"},
                }),
            ),
        ];
        let frames: Vec<Result<Event, Infallible>> = all
            .into_iter()
            .filter(|(seq, _)| *seq > since)
            .map(|(seq, body)| Ok(Event::default().id(seq.to_string()).data(body.to_string())))
            .collect();
        Sse::new(tokio_stream::iter(frames))
    }

    let tmp_dir = tempfile::tempdir().unwrap();
    let state_path = tmp_dir.path().join("bridge-state.json");
    let mut seed = BTreeMap::new();
    seed.insert(
        "retry-1".to_string(),
        PersistedSession {
            machine: "retry_m".to_string(),
            channel: "slack".to_string(),
            reply_target: "C-retry".to_string(),
            thread_ts: None,
            instance_id: "retry-1".to_string(),
            delivery_cursor: 0,
        },
    );
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&json!({"sessions": seed})).unwrap(),
    )
    .unwrap();

    let app = Router::new()
        .route("/health", get(mock_health))
        .route(
            "/statecharts/{machine}/instances/{id}",
            get(|| async { Json(json!({"id": "retry-1", "status": "waiting", "done": false})) }),
        )
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(mock_retry_sse),
        )
        .with_state(serve_state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let mut cfg = ChannelsFile::default();
    cfg.server.url = format!("http://{addr}");
    cfg.server.machine = "retry_m".to_string();
    cfg.routing.state_path = Some(state_path.clone());

    let (slack, _tx) = StubChannel::new("slack");
    // Fail seq=1 once and assert reconnect starts at after=0 without advancing the cursor.
    slack.fail_next_sends.store(1, Ordering::SeqCst);

    let cancel = CancellationToken::new();
    let bridge_task = tokio::spawn({
        let c = cancel.clone();
        let ch = slack.clone();
        async move { ChannelBridge::new(cfg, vec![ch]).run(c).await }
    });

    for _ in 0..60 {
        let raw = std::fs::read_to_string(&state_path).unwrap_or_default();
        let val: Value = serde_json::from_str(&raw).unwrap_or_default();
        let cursor = val["sessions"]["retry-1"]["delivery_cursor"]
            .as_u64()
            .unwrap_or(0);
        if slack.sent.lock().await.len() >= 2 && cursor >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    cancel.cancel();
    let _ = bridge_task.await;
    server_task.abort();

    let contents: Vec<String> = slack
        .sent
        .lock()
        .await
        .iter()
        .map(|m| m.content.clone())
        .collect();
    assert_eq!(contents, vec!["first-ok", "retry-me"]);

    let reqs = serve_state.trace_requests.lock().await;
    assert!(reqs.len() >= 2, "expected retry reconnect, got {reqs:?}");
    assert_eq!(reqs[0].1, Some(0));
    assert_eq!(reqs[1].1, Some(0), "failed seq 1 must not advance cursor");

    let final_state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(final_state["sessions"]["retry-1"]["delivery_cursor"], 2);
}

#[tokio::test]
async fn starness_client_sends_bearer_token_when_configured() {
    type AuthLog = Arc<Mutex<Vec<(String, Option<String>)>>>;
    let seen_auth: AuthLog = Arc::new(Mutex::new(Vec::new()));
    let log_ensure = Arc::clone(&seen_auth);
    let log_get = Arc::clone(&seen_auth);
    let log_event = Arc::clone(&seen_auth);
    let log_trace = Arc::clone(&seen_auth);

    let app = Router::new()
        .route(
            "/statecharts/{machine}/instances",
            post(move |headers: HeaderMap| {
                let l = Arc::clone(&log_ensure);
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    l.lock().await.push(("ensure".to_string(), auth));
                    Json(json!({"id": "i1", "status": "waiting"}))
                }
            }),
        )
        .route(
            "/statecharts/{machine}/instances/{id}",
            get(move |headers: HeaderMap| {
                let l = Arc::clone(&log_get);
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    l.lock().await.push(("get".to_string(), auth));
                    Json(json!({"id": "i1", "status": "waiting", "done": false}))
                }
            }),
        )
        .route(
            "/statecharts/{machine}/instances/{id}/events",
            post(move |headers: HeaderMap| {
                let l = Arc::clone(&log_event);
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    l.lock().await.push(("event".to_string(), auth));
                    Json(json!({"id": "i1", "status": "running"}))
                }
            }),
        )
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(move |headers: HeaderMap| {
                let l = Arc::clone(&log_trace);
                async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    l.lock().await.push(("trace".to_string(), auth));
                    Sse::new(tokio_stream::iter(Vec::<Result<Event, Infallible>>::new()))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = StarnessClient::with_auth_token(format!("http://{addr}"), Some("secret-tok".into()));
    client.ensure_instance("m", "i1", None).await.unwrap();
    assert!(client.get_instance("m", "i1").await.unwrap().is_some());
    client
        .send_event("m", "i1", &json!({"type": "PING"}))
        .await
        .unwrap();
    let (tx, _rx) = mpsc::channel(4);
    client
        .stream_trace_since("m", "i1", 0, tx, CancellationToken::new())
        .await
        .unwrap();
    server_task.abort();

    let logged = seen_auth.lock().await;
    assert_eq!(
        *logged,
        vec![
            ("ensure".to_string(), Some("Bearer secret-tok".to_string())),
            ("get".to_string(), Some("Bearer secret-tok".to_string())),
            ("event".to_string(), Some("Bearer secret-tok".to_string())),
            ("trace".to_string(), Some("Bearer secret-tok".to_string())),
        ]
    );
}

#[tokio::test]
async fn discord_thread_cache_is_bounded_and_never_caches_transient_errors() {
    let cache = Arc::new(std::sync::Mutex::new(BoundedThreadCache::new(2)));
    let ch1 = serenity::all::ChannelId::new(1);
    let ch2 = serenity::all::ChannelId::new(2);
    let ch3 = serenity::all::ChannelId::new(3);

    // Transient REST error returns false but is NOT cached.
    let res1 = resolve_thread_channel(&cache, ch1, |_| async {
        anyhow::bail!("simulated Discord 503")
    })
    .await;
    assert!(!res1);
    assert_eq!(cache.lock().unwrap().len(), 0);

    // Subsequent successful call fetches again and caches `true`.
    let res2 = resolve_thread_channel(&cache, ch1, |_| async { Ok(true) }).await;
    assert!(res2);
    assert_eq!(cache.lock().unwrap().get(&ch1), Some(true));

    // Cache eviction caps size at 2 (evicts ch1 when ch3 is inserted).
    let _ = resolve_thread_channel(&cache, ch2, |_| async { Ok(false) }).await;
    let _ = resolve_thread_channel(&cache, ch3, |_| async { Ok(true) }).await;
    let guard = cache.lock().unwrap();
    assert_eq!(guard.len(), 2);
    assert_eq!(guard.get(&ch1), None);
    assert_eq!(guard.get(&ch2), Some(false));
    assert_eq!(guard.get(&ch3), Some(true));
    drop(guard);

    // Send target resolution keeps thread vs parent distinct and fails closed on invalid thread_ts.
    assert_eq!(
        resolve_discord_send_target("111", Some("222")).unwrap(),
        "222"
    );
    assert_eq!(resolve_discord_send_target("111", None).unwrap(), "111");
    assert!(resolve_discord_send_target("111", Some("not-a-snowflake")).is_err());
}

#[tokio::test]
async fn re_messaging_terminal_instance_does_not_replay_or_send_event() {
    let serve_state = MockServeState::default();
    let inst_id = session_instance_id("slack", "chat-99", Some("1700.term"), true);
    serve_state
        .emit_trace(
            &inst_id,
            1,
            json!({
                "seq": 1,
                "kind": "event_emitted",
                "event": "REPLY",
                "payload": {"text": "old-historical-reply"},
            }),
        )
        .await;

    let app = Router::new()
        .route("/health", get(mock_health))
        .route(
            "/statecharts/{machine}/instances",
            post(|Json(body): Json<Value>| async move {
                let id = body["id"].as_str().unwrap_or("inst").to_string();
                Json(json!({"id": id, "status": "completed", "done": true}))
            }),
        )
        .route(
            "/statecharts/{machine}/instances/{id}/events",
            post(mock_send_event),
        )
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(mock_trace_sse),
        )
        .with_state(serve_state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let tmp_dir = tempfile::tempdir().unwrap();
    let state_path = tmp_dir.path().join("bridge-state.json");
    let mut cfg = ChannelsFile::default();
    cfg.server.url = format!("http://{addr}");
    cfg.server.machine = "term_m".to_string();
    cfg.routing.state_path = Some(state_path.clone());

    let (slack, inbound_tx) = StubChannel::new("slack");
    let cancel = CancellationToken::new();
    let bridge_task = tokio::spawn({
        let c = cancel.clone();
        let ch = slack.clone();
        async move { ChannelBridge::new(cfg, vec![ch]).run(c).await }
    });

    inbound_tx
        .send(sample_message("slack", "hello again", Some("1700.term")))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    cancel.cancel();
    let _ = bridge_task.await;
    server_task.abort();

    assert!(
        slack.sent.lock().await.is_empty(),
        "re-messaging a completed instance must NOT replay historical replies"
    );
    assert!(
        serve_state.received_events.lock().await.is_empty(),
        "re-messaging a completed instance must NOT dispatch POST /events"
    );
    assert!(
        serve_state.trace_requests.lock().await.is_empty(),
        "re-messaging a completed instance must NOT open a trace stream"
    );
    assert!(
        !state_path.exists(),
        "terminal re-message must not persist a fresh cursor entry"
    );
}

struct NonRetryableDeliveryChannel {
    mode: &'static str,
    calls: Arc<AtomicUsize>,
    inbound_rx: Mutex<Option<mpsc::Receiver<ChannelMessage>>>,
}

impl NonRetryableDeliveryChannel {
    fn new(mode: &'static str) -> (Arc<Self>, mpsc::Sender<ChannelMessage>) {
        let (tx, rx) = mpsc::channel(8);
        let ch = Arc::new(Self {
            mode,
            calls: Arc::new(AtomicUsize::new(0)),
            inbound_rx: Mutex::new(Some(rx)),
        });
        (ch, tx)
    }
}

impl Attributable for NonRetryableDeliveryChannel {
    fn role(&self) -> Role {
        Role::Channel(ChannelKind::Cli)
    }

    fn alias(&self) -> &str {
        "nonretry"
    }
}

#[async_trait]
impl Channel for NonRetryableDeliveryChannel {
    fn name(&self) -> &str {
        "slack"
    }

    async fn send(&self, _message: &SendMessage) -> Result<()> {
        Ok(())
    }

    async fn send_final(&self, _message: &SendMessage) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.mode == "partial" {
            Err(anyhow::Error::new(FinalizePartialDelivery { delivered: 1 }))
        } else {
            Err(anyhow::Error::new(FinalizeUndelivered {
                reason: "Telegram retry_after=30".to_string(),
            }))
        }
    }

    async fn listen(&self, tx: mpsc::Sender<ChannelMessage>) -> Result<()> {
        let Some(mut rx) = self.inbound_rx.lock().await.take() else {
            return Ok(());
        };
        while let Some(msg) = rx.recv().await {
            if tx.send(msg).await.is_err() {
                break;
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn send_final_partial_delivery_and_undelivered_do_not_resend_and_advance_cursor() {
    for mode in ["partial", "undelivered"] {
        let serve_state = MockServeState::default();
        let inst_id = format!("nonretry-{mode}");
        serve_state
            .emit_trace(
                &inst_id,
                1,
                json!({
                    "seq": 1,
                    "kind": "event_emitted",
                    "event": "REPLY",
                    "payload": {"text": "chunked-answer"},
                }),
            )
            .await;

        let app = Router::new()
            .route("/health", get(mock_health))
            .route(
                "/statecharts/{machine}/instances/{id}",
                get(|| async { Json(json!({"id": "nr", "status": "waiting", "done": false})) }),
            )
            .route(
                "/statecharts/{machine}/instances/{id}/trace",
                get(mock_trace_sse),
            )
            .with_state(serve_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let tmp_dir = tempfile::tempdir().unwrap();
        let state_path = tmp_dir.path().join("bridge-state.json");
        let mut seed = BTreeMap::new();
        seed.insert(
            inst_id.clone(),
            PersistedSession {
                machine: "nr_m".to_string(),
                channel: "slack".to_string(),
                reply_target: "C-nr".to_string(),
                thread_ts: None,
                instance_id: inst_id.clone(),
                delivery_cursor: 0,
            },
        );
        std::fs::write(
            &state_path,
            serde_json::to_vec_pretty(&json!({"sessions": seed})).unwrap(),
        )
        .unwrap();

        let mut cfg = ChannelsFile::default();
        cfg.server.url = format!("http://{addr}");
        cfg.server.machine = "nr_m".to_string();
        cfg.routing.state_path = Some(state_path.clone());

        let (ch, _tx) = NonRetryableDeliveryChannel::new(mode);
        let cancel = CancellationToken::new();
        let bridge_task = tokio::spawn({
            let c = cancel.clone();
            let ch_c = ch.clone();
            async move { ChannelBridge::new(cfg, vec![ch_c]).run(c).await }
        });

        for _ in 0..40 {
            let raw = std::fs::read_to_string(&state_path).unwrap_or_default();
            let val: Value = serde_json::from_str(&raw).unwrap_or_default();
            if val["sessions"][&inst_id]["delivery_cursor"].as_u64() == Some(1) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
        cancel.cancel();
        let _ = bridge_task.await;
        server_task.abort();

        assert_eq!(
            ch.calls.load(Ordering::SeqCst),
            1,
            "{mode} error must not resend full reply"
        );
        let final_state: Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(final_state["sessions"][&inst_id]["delivery_cursor"], 1);
    }
}

#[tokio::test]
async fn restarted_persisted_anchor_omits_empty_in_reply_to_and_references() {
    let serve_state = MockServeState::default();
    let inst_id = "email-restart-1".to_string();
    serve_state
        .emit_trace(
            &inst_id,
            1,
            json!({
                "seq": 1,
                "kind": "event_emitted",
                "event": "REPLY",
                "payload": {"text": "post-restart-email"},
            }),
        )
        .await;

    let app = Router::new()
        .route("/health", get(mock_health))
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(mock_trace_sse),
        )
        .with_state(serve_state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let tmp_dir = tempfile::tempdir().unwrap();
    let state_path = tmp_dir.path().join("bridge-state.json");
    let mut seed = BTreeMap::new();
    seed.insert(
        inst_id.clone(),
        PersistedSession {
            machine: "email_m".to_string(),
            channel: "email".to_string(),
            reply_target: "user@example.com".to_string(),
            thread_ts: None,
            instance_id: inst_id.clone(),
            delivery_cursor: 0,
        },
    );
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&json!({"sessions": seed})).unwrap(),
    )
    .unwrap();

    let mut cfg = ChannelsFile::default();
    cfg.server.url = format!("http://{addr}");
    cfg.server.machine = "email_m".to_string();
    cfg.routing.state_path = Some(state_path);

    let (email, _tx) = StubChannel::new("email");
    let cancel = CancellationToken::new();
    let bridge_task = tokio::spawn({
        let c = cancel.clone();
        let ch = email.clone();
        async move { ChannelBridge::new(cfg, vec![ch]).run(c).await }
    });

    for _ in 0..40 {
        if !email.sent.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    cancel.cancel();
    let _ = bridge_task.await;
    server_task.abort();

    let sent = email.sent.lock().await;
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].recipient, "user@example.com");
    assert_eq!(
        sent[0].in_reply_to, None,
        "empty persisted anchor id must not produce in_reply_to: Some(\"\")"
    );
    assert!(
        sent[0].references.is_empty(),
        "empty persisted anchor id must not produce references: vec![\"\"]"
    );
}

#[tokio::test]
async fn sse_auth_error_401_stops_retrying_and_preserves_persisted_cursor() {
    use axum::http::StatusCode;

    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_route = Arc::clone(&attempts);
    let app = Router::new()
        .route("/health", get(mock_health))
        .route(
            "/statecharts/{machine}/instances/{id}/trace",
            get(move || {
                let c = Arc::clone(&attempts_route);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::UNAUTHORIZED, Json(json!({"error": "bad token"})))
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let tmp_dir = tempfile::tempdir().unwrap();
    let state_path = tmp_dir.path().join("bridge-state.json");
    let mut seed = BTreeMap::new();
    seed.insert(
        "auth-1".to_string(),
        PersistedSession {
            machine: "auth_m".to_string(),
            channel: "slack".to_string(),
            reply_target: "C-auth".to_string(),
            thread_ts: None,
            instance_id: "auth-1".to_string(),
            delivery_cursor: 7,
        },
    );
    std::fs::write(
        &state_path,
        serde_json::to_vec_pretty(&json!({"sessions": seed})).unwrap(),
    )
    .unwrap();

    let mut cfg = ChannelsFile::default();
    cfg.server.url = format!("http://{addr}");
    cfg.server.machine = "auth_m".to_string();
    cfg.server.auth_token = Some("wrong-token".to_string());
    cfg.routing.state_path = Some(state_path.clone());

    let (slack, _tx) = StubChannel::new("slack");
    let cancel = CancellationToken::new();
    let bridge_task = tokio::spawn({
        let c = cancel.clone();
        async move { ChannelBridge::new(cfg, vec![slack]).run(c).await }
    });

    tokio::time::sleep(Duration::from_millis(200)).await;
    cancel.cancel();
    let _ = bridge_task.await;
    server_task.abort();

    assert_eq!(
        attempts.load(Ordering::SeqCst),
        1,
        "401 Unauthorized must stop retrying immediately"
    );
    let final_state: Value =
        serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
    assert_eq!(
        final_state["sessions"]["auth-1"]["delivery_cursor"], 7,
        "auth failure must preserve persisted cursor for recovery after token fix"
    );
}

#[tokio::test]
async fn starness_client_debug_redacts_auth_token_and_rejects_invalid_path_segments() {
    let client = StarnessClient::with_auth_token(
        "http://127.0.0.1:9999",
        Some("super-secret-bearer".to_string()),
    );
    let debug_str = format!("{client:?}");
    assert!(!debug_str.contains("super-secret-bearer"));
    assert!(debug_str.contains("<redacted>"));

    let mut cfg = ChannelsFile::default();
    cfg.server.auth_token = Some("another-secret".to_string());
    let cfg_debug = format!("{:?}", cfg.server);
    assert!(!cfg_debug.contains("another-secret"));
    assert!(cfg_debug.contains("<redacted>"));

    for bad in ["", ".", "..", "a/b", "a?x=1", "a#frag", "a%2fb", "a\nb"] {
        assert!(client.get_instance(bad, "ok").await.is_err());
        assert!(client.get_instance("ok", bad).await.is_err());
        let (tx, _rx) = mpsc::channel(1);
        assert!(
            client
                .stream_trace_since("ok", bad, 0, tx, CancellationToken::new())
                .await
                .is_err()
        );
    }

    // Verify 403 maps cleanly to typed `AuthError`.
    let app = Router::new().route(
        "/statecharts/{machine}/instances/{id}",
        get(|| async { (axum::http::StatusCode::FORBIDDEN, "denied") }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let authed = StarnessClient::with_auth_token(format!("http://{addr}"), Some("tok".into()));
    let err = authed.get_instance("m", "i").await.unwrap_err();
    let auth_err = err.downcast_ref::<AuthError>().expect("expected AuthError");
    assert_eq!(auth_err.status, 403);
    server_task.abort();
}

#[tokio::test]
async fn sse_stream_decodes_split_multibyte_utf8_chunks_and_eof_frame() {
    use axum::body::Body;
    use axum::http::header::CONTENT_TYPE;
    use axum::response::Response;

    let app = Router::new().route(
        "/statecharts/{machine}/instances/{id}/trace",
        get(|| async {
            let wire = concat!(
                "id: 1\n",
                "data: {\"seq\":1,\"kind\":\"event_emitted\",\"event\":\"REPLY\",\"payload\":{\"text\":\"Hello 👀 ✅ 日本語\"}}\n\n",
                // Final frame without trailing blank line at EOF.
                "id: 2\n",
                "data: {\"seq\":2,\"kind\":\"event_emitted\",\"event\":\"REPLY\",\"payload\":{\"text\":\"tail 🚀\"}}"
            );
            // Emit 1 byte per chunk to force splits right through 4-byte UTF-8 emojis and CRLF.
            let byte_chunks: Vec<Result<Vec<u8>, Infallible>> =
                wire.as_bytes().iter().map(|&b| Ok(vec![b])).collect();
            let body = Body::from_stream(tokio_stream::iter(byte_chunks));
            Response::builder()
                .header(CONTENT_TYPE, "text/event-stream")
                .body(body)
                .unwrap()
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = StarnessClient::new(format!("http://{addr}"));
    let (tx, mut rx) = mpsc::channel(8);
    client
        .stream_trace_since("m", "i", 0, tx, CancellationToken::new())
        .await
        .unwrap();
    server_task.abort();

    let mut received = Vec::new();
    while let Some(rec) = rx.recv().await {
        received.push(rec);
    }
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].seq, 1);
    assert_eq!(received[0].payload["text"], "Hello 👀 ✅ 日本語");
    assert_eq!(received[1].seq, 2);
    assert_eq!(received[1].payload["text"], "tail 🚀");
}

proptest! {
    #[test]
    fn prop_bounded_thread_cache_respects_capacity_and_fifo(
        cap in 0usize..=8,
        ops in proptest::collection::vec((1u64..=16, any::<bool>()), 0..64),
    ) {
        let mut cache = BoundedThreadCache::new(cap);
        let mut expected_order: Vec<u64> = Vec::new();
        let mut expected_map: HashMap<u64, bool> = HashMap::new();

        for (id_num, is_thread) in ops {
            let ch_id = serenity::all::ChannelId::new(id_num);
            cache.insert(ch_id, is_thread);

            if cap > 0 {
                if let Some(v) = expected_map.get_mut(&id_num) {
                    *v = is_thread;
                } else {
                    if expected_order.len() >= cap {
                        let evicted = expected_order.remove(0);
                        expected_map.remove(&evicted);
                    }
                    expected_order.push(id_num);
                    expected_map.insert(id_num, is_thread);
                }
            }

            prop_assert!(cache.len() <= cap);
            prop_assert_eq!(cache.len(), expected_map.len());
            for (&k, &v) in &expected_map {
                prop_assert_eq!(cache.get(&serenity::all::ChannelId::new(k)), Some(v));
            }
        }
    }

    #[test]
    fn prop_sse_decoder_arbitrary_chunk_splits_match_single_chunk(
        texts in proptest::collection::vec("[^\r\n]{1,24}", 1..6),
        split_sizes in proptest::collection::vec(1usize..=7, 1..32),
        use_crlf in any::<bool>(),
        since_seq in 0u64..=3,
    ) {
        let sep = if use_crlf { "\r\n" } else { "\n" };
        let mut wire = String::new();
        for (idx, text) in texts.iter().enumerate() {
            let seq = (idx as u64) + 1;
            let payload = json!({
                "seq": seq,
                "kind": "event_emitted",
                "event": "REPLY",
                "payload": {"text": format!("{text} 👀")},
            });
            wire.push_str(&format!("id: {seq}{sep}data: {payload}{sep}{sep}"));
        }

        let mut single = SseFrameDecoder::new(since_seq);
        let mut expected = single.push_bytes(wire.as_bytes());
        expected.extend(single.finish());

        let mut chunked = SseFrameDecoder::new(since_seq);
        let mut actual = Vec::new();
        let bytes = wire.as_bytes();
        let mut offset = 0;
        let mut step_idx = 0;
        while offset < bytes.len() {
            let size = split_sizes[step_idx % split_sizes.len()];
            let end = (offset + size).min(bytes.len());
            actual.extend(chunked.push_bytes(&bytes[offset..end]));
            offset = end;
            step_idx += 1;
        }
        actual.extend(chunked.finish());

        prop_assert_eq!(actual, expected);
    }

    #[test]
    fn prop_persisted_session_serde_round_trip(
        machine in "[a-z0-9_]{1,16}",
        channel in "[a-z0-9_-]{1,12}",
        reply_target in "[A-Za-z0-9_@.-]{1,24}",
        thread_ts in proptest::option::of("[A-Za-z0-9_.-]{1,16}"),
        instance_id in "[a-z0-9_-]{1,24}",
        delivery_cursor in any::<u64>(),
    ) {
        let session = PersistedSession {
            machine,
            channel,
            reply_target,
            thread_ts,
            instance_id,
            delivery_cursor,
        };
        let encoded = serde_json::to_string(&session).unwrap();
        let decoded: PersistedSession = serde_json::from_str(&encoded).unwrap();
        prop_assert_eq!(decoded, session);
    }

    #[test]
    fn prop_discord_send_target_snowflake_invariants(
        parent in 1u64..u64::MAX,
        thread in proptest::option::of(1u64..u64::MAX),
    ) {
        let p_str = parent.to_string();
        let t_str = thread.map(|t| t.to_string());
        let resolved = resolve_discord_send_target(&p_str, t_str.as_deref()).unwrap();
        match t_str.as_deref() {
            Some(t) => prop_assert_eq!(resolved, t),
            None => prop_assert_eq!(resolved, p_str.as_str()),
        }
    }
}
