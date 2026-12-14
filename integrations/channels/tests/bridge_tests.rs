use anyhow::Result;
use async_trait::async_trait;
use axum::extract::{Path, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use serde_json::{Value, json};
use starness_channels::bridge::{
    ChannelBridge, extract_reply, inbound_to_event, normalize_reaction_emoji, session_instance_id,
};
use starness_channels::config::ChannelsFile;
use starness_channels::discord::{
    is_discord_user_allowed, parse_discord_reaction, parse_discord_snowflake,
    split_discord_message, strip_bot_mention,
};
use starness_channels::registry::build_channels;
use starness_channels::secrets::{MemorySecretResolver, resolve_secret_string};
use starness_channels::starness_client::TraceMessage;
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, broadcast, mpsc};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::BroadcastStream;
use tokio_util::sync::CancellationToken;
use zeroclaw_api::attribution::{Attributable, ChannelKind, Role};
use zeroclaw_api::channel::{Channel, ChannelConversationScope, ChannelMessage, SendMessage};

type RecordedChoice = (String, String, Vec<(String, String)>);

/// In-memory stub `Channel` for deterministic end-to-end bridge tests.
struct StubChannel {
    name: String,
    inbound_rx: Mutex<Option<mpsc::Receiver<ChannelMessage>>>,
    sent: Arc<Mutex<Vec<SendMessage>>>,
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
fn slash_commands_and_message_events_map_cleanly() {
    let msg = sample_message("slack", "hello world", Some("1700.001"));
    let ev = inbound_to_event(&msg, "MESSAGE", true);
    assert_eq!(ev["type"], "MESSAGE");
    assert_eq!(ev["text"], "hello world");
    assert_eq!(ev["thread_id"], "1700.001");

    let approve = inbound_to_event(&sample_message("telegram", "/approve", None), "MESSAGE", true);
    assert_eq!(approve["type"], "APPROVE");

    let reject = inbound_to_event(
        &sample_message("telegram", "/reject looks risky", None),
        "MESSAGE",
        true,
    );
    assert_eq!(reject["type"], "REJECT");
    assert_eq!(reject["reason"], "looks risky");
    assert_eq!(reject["feedback"], "looks risky");

    let cancel = inbound_to_event(&sample_message("discord", "/cancel", None), "MESSAGE", true);
    assert_eq!(cancel["type"], "CANCEL");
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

#[derive(Clone, Default)]
struct MockServeState {
    created_instances: Arc<Mutex<Vec<(String, Value)>>>,
    received_events: Arc<Mutex<Vec<(String, Value)>>>,
    trace_channels: Arc<Mutex<HashMap<String, broadcast::Sender<String>>>>,
}

impl MockServeState {
    async fn sender_for(&self, id: &str) -> broadcast::Sender<String> {
        let mut map = self.trace_channels.lock().await;
        map.entry(id.to_string())
            .or_insert_with(|| broadcast::channel(32).0)
            .clone()
    }
}

async fn mock_health() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

async fn mock_create_instance(
    Path(machine): Path<String>,
    State(state): State<MockServeState>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let id = body["id"].as_str().unwrap_or("inst").to_string();
    let _ = state.sender_for(&id).await;
    state.created_instances.lock().await.push((machine, body));
    Json(json!({"id": id, "status": "running"}))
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
    let tx = state.sender_for(&id).await;

    // Simulate a Starness workflow turn using explicit `event_emitted` events (`REACT`, `TYPING`, `REPLY`).
    let event_type = body["type"].as_str().unwrap_or("").to_string();
    let reply = if event_type == "APPROVE" {
        "Approved and executed!".to_string()
    } else {
        format!("Echo: {}", body["text"].as_str().unwrap_or(""))
    };
    let tx_bg = tx.clone();
    tokio::spawn(async move {
        // Give the SSE subscriber a brief moment to attach on the first turn.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = tx_bg.send(
            json!({
                "seq": 1,
                "kind": "event_emitted",
                "event": "REACT",
                "payload": {"emoji": "👀"},
            })
            .to_string(),
        );
        let _ = tx_bg.send(
            json!({
                "seq": 2,
                "kind": "event_emitted",
                "event": "TYPING",
                "payload": {"active": true},
            })
            .to_string(),
        );
        let _ = tx_bg.send(
            json!({
                "seq": 3,
                "kind": "event_emitted",
                "event": "REPLY",
                "payload": {"text": reply},
            })
            .to_string(),
        );
        if event_type == "MESSAGE" {
            let _ = tx_bg.send(
                json!({
                    "seq": 4,
                    "kind": "event_emitted",
                    "event": "CHOICE",
                    "payload": {
                        "prompt": "Deploy workflow?",
                        "options": [
                            {"id": "approve", "label": "Approve"},
                            {"id": "reject", "label": "Reject"}
                        ]
                    },
                })
                .to_string(),
            );
            let _ = tx_bg.send(
                json!({
                    "seq": 5,
                    "kind": "event_emitted",
                    "event": "CHANNEL_SEND",
                    "payload": {
                        "channel": "telegram",
                        "to": "owner-tg-1",
                        "text": "Approval needed from Slack turn"
                    },
                })
                .to_string(),
            );
        }
    });

    Json(json!({"id": id, "status": "running"}))
}

async fn mock_trace_sse(
    Path((_machine, id)): Path<(String, String)>,
    State(state): State<MockServeState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let rx = state.sender_for(&id).await.subscribe();
    let stream = BroadcastStream::new(rx).filter_map(|item| match item {
        Ok(line) => Some(Ok(Event::default().data(line))),
        Err(_) => None,
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[tokio::test]
async fn end_to_end_bridge_routes_messages_typing_and_replies() {
    let serve_state = MockServeState::default();
    let app = Router::new()
        .route("/health", get(mock_health))
        .route("/machines/{machine}/instances", post(mock_create_instance))
        .route(
            "/machines/{machine}/instances/{id}/events",
            post(mock_send_event),
        )
        .route(
            "/machines/{machine}/instances/{id}/trace",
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
    cfg.server.machine = "starness_claw".to_string();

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
    assert_eq!(events[0].1["channel_caps"]["name"], "slack");
    assert_eq!(events[0].1["connected_channels"], json!(["slack", "telegram"]));
    assert_eq!(events[1].1["type"], "APPROVE");
    // Both messages in the same thread share the same Starness instance ID.
    assert_eq!(events[0].0, events[1].0);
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
        let tx = state.sender_for(&id).await;
        let text = body["text"].as_str().unwrap_or("").to_string();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = tx.send(
                json!({
                    "seq": 1,
                    "kind": "event_emitted",
                    "event": "REACT",
                    "payload": {"emoji": ":eyes:"},
                })
                .to_string(),
            );
            let _ = tx.send(
                json!({
                    "seq": 2,
                    "kind": "event_emitted",
                    "event": "REPLY",
                    "payload": {"text": format!("Done: {text}")},
                })
                .to_string(),
            );
        });
        Json(json!({"id": id, "status": "running"}))
    }

    let app = Router::new()
        .route("/health", get(mock_health))
        .route("/machines/{machine}/instances", post(mock_create_instance))
        .route(
            "/machines/{machine}/instances/{id}/events",
            post(mock_send_event_shortcode),
        )
        .route(
            "/machines/{machine}/instances/{id}/trace",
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
