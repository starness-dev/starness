//! Multi-machine, multi-instance HTTP/1.1 + SSE daemon (`starness serve`) backed by SQLite.
//!
//! Routes:
//! - `GET /health` (and `GET /`) — daemon liveness, loaded machines, live actor count, DB target
//! - `GET /trace` — server-wide SSE / JSONL trace firehose across all instances
//! - `GET /machines` — list registered `.star` machine definitions
//! - `GET /machines/:machine` — inspect a machine definition & instance counts
//! - `GET /machines/:machine/diagram` — Harel `stateDiagram-v2` Mermaid definition
//! - `POST /machines/:machine/instances` — create/start an instance (`{"id"?, "context"?, "idempotent"?}`)
//! - `GET /machines/:machine/instances` — list instances (`?status=active|waiting|completed|cancelled|failed`)
//! - `GET /machines/:machine/instances/:id` — inspect an instance snapshot
//! - `POST /machines/:machine/instances/:id/events` (and `/events/:event`) — route an event to an instance
//! - `POST /machines/:machine/instances/:id/files` — upload a file attachment for an instance (`X-Filename`, raw bytes)
//! - `GET /machines/:machine/instances/:id/files` — list uploaded [`crate::BlobRef`] handles for an instance
//! - `GET /machines/:machine/instances/:id/files/:blob_id` — download raw bytes for a stored blob
//! - `POST /machines/:machine/instances/:id/cancel` — cancel a running/waiting instance
//! - `POST /machines/:machine/instances/:id/wake` — idempotent on-demand wakeup for due `WallEpochMs` timers
//! - `POST /internal/timers/tick` — bounded sweep waking due sleeping instances (`{"limit"?: 1..=1000}`)
//! - `DELETE /machines/:machine/instances/:id` — cancel instance (or delete from store & blob store with `?purge=true`)
//! - `GET /machines/:machine/instances/:id/trace` — per-instance SSE (`text/event-stream`) or JSONL (`?format=jsonl`)

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use bytes::Bytes;
use http::{HeaderName, HeaderValue, Response, StatusCode};
use http_body::Frame;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use indexmap::IndexMap;
use rmcp::transport::streamable_http_server::StreamableHttpService;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use starness_ir::{MachineDef, StateId, UiViewSheet};
use starness_starlark::CompiledChart;
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;
use crate::engine::{
    EngineClock, EngineLifecycle, EngineSnapshot, MachineStatus as Status, RealClock,
    TimerDeadline, earliest_wall_epoch_ms,
};
use crate::timer_scheduler::{CloudTimerScheduler, NoopTimerScheduler, TimerScheduler};

use crate::mcp_server::{
    DEFAULT_MCP_SETTLE_TIMEOUT, McpInstanceView, McpMachineBackend, McpMachineEntry,
    StarnessMcpHandler, build_stateless_http_mcp_service, run_ephemeral_event,
    wait_actor_until_settled,
};
use crate::blob_store::{
    ObjectBlobStore, default_blob_root_for_db, sanitize_upload_filename,
};
use crate::serve_auth::{
    AuthAction, AuthError, AuthRequest, ServeAuthenticator, is_loopback_bind_addr,
};
use crate::store::{InstanceSnapshot, InstanceStatus, InstanceStore, SqliteStore};
use crate::{
    HostCallbacks, StarnessActor, active_states_have_autonomous_work, machine_is_completable,
    render_mermaid,
};

/// Human-readable, resumable state snapshot shape used when rehydrating an [`MachineDef`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedChartState {
    pub machine: String,
    pub status: String,
    pub done: bool,
    pub active_states: Vec<String>,
    #[serde(default)]
    pub history: HashMap<String, String>,
    pub context: Value,
    #[serde(default)]
    pub output: Value,
    #[serde(default)]
    pub error: Option<String>,
}

/// Records direct `<compound> -> <child>` pairs observed in `active_states` for history persistence.
pub fn record_compound_history(active_states: &[String], history: &mut HashMap<String, String>) {
    for path in active_states {
        let segs: Vec<&str> = path.split('.').collect();
        for window in segs.windows(2) {
            history.insert(window[0].to_owned(), window[1].to_owned());
        }
    }
}

/// One compiled statechart definition plus host callbacks and optional external view-sheet
/// (`*.ui.json`) to register in [`serve_charts_http`].
#[derive(Clone)]
pub struct ServeDefinition {
    pub chart: CompiledChart,
    pub callbacks: HostCallbacks,
    pub ui_sheet: Option<UiViewSheet>,
}

impl std::fmt::Debug for ServeDefinition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeDefinition")
            .field("machine_id", &self.chart.ir.id)
            .finish_non_exhaustive()
    }
}

/// Configuration for [`serve_charts_http`].
#[derive(Clone)]
pub struct ServeOptions {
    pub bind_addr: String,
    /// SQLite database target (`":memory:"` by default, or file path on disk).
    pub db: String,
    /// Optional shutdown notifier enabling callers/tests to stop the HTTP loop cleanly.
    pub shutdown: Option<Arc<Notify>>,
    /// Optional server-wide default budget override merged strictly with each machine's declared `budget(...)`.
    pub default_budget: Option<starness_ir::BudgetOverride>,
    /// Optional custom instance persistence store (defaults to `SqliteStore::open(&self.db)`).
    pub instance_store: Option<Arc<dyn InstanceStore>>,
    /// Optional custom `object_store::ObjectStore` backend for raw blob bytes (defaults to
    /// `object_store::memory::InMemory` for `:memory:` or `object_store::local::LocalFileSystem`
    /// beside `self.db` for file-backed databases).
    pub object_store: Option<Arc<dyn object_store::ObjectStore>>,
    /// Optional external timer scheduler for scale-to-zero `WallEpochMs` wakeups.
    pub timer_scheduler: Option<Arc<dyn TimerScheduler>>,
    /// Optional engine clock injected into actors and `POST /internal/timers/tick` (defaults to [`RealClock`]).
    pub clock: Option<Arc<dyn EngineClock>>,
    /// Optional pluggable authenticator/authorizer for API routes (public routes remain open).
    pub authenticator: Option<Arc<dyn ServeAuthenticator>>,
    /// Explicitly allow binding without an authenticator on non-loopback interfaces.
    pub allow_unauthenticated_remote: bool,
    /// Allowlisted CORS `Origin` values (empty = same-origin only, no `Access-Control-Allow-Origin`).
    pub cors_allowed_origins: Vec<String>,
    /// Allow `DELETE /machines/:machine/instances/:id?purge=true` on terminal instances.
    pub allow_purge: bool,
    /// Optional `.star` file or directory paths re-compiled on `POST /reload`.
    pub reload_paths: Vec<PathBuf>,
    /// Optional `*.ui.json` file or directory paths reloaded on `POST /reload`.
    pub reload_ui_paths: Vec<PathBuf>,
    /// Optional exported Starlark symbol name used on `POST /reload`.
    pub reload_export: Option<String>,
    /// Optional keep-awake lifecycle hook notified while `in_flight_invokes > 0`.
    /// When `None`, activates [`CommandKeepAwake::from_env`] if `STARNESS_KEEP_AWAKE_CMD` is set,
    /// otherwise defaults to [`NoopKeepAwake`].
    pub keep_awake: Option<Arc<dyn KeepAwakeHook>>,
    /// Optional renewal interval for [`KeepAwakeHook::acquire`] while invokes stay in flight
    /// (defaults to `60 s`).
    pub keep_awake_renew_interval: Option<Duration>,
}

impl std::fmt::Debug for ServeOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeOptions")
            .field("bind_addr", &self.bind_addr)
            .field("db", &self.db)
            .field("has_shutdown", &self.shutdown.is_some())
            .field("default_budget", &self.default_budget)
            .field("has_instance_store", &self.instance_store.is_some())
            .field("has_object_store", &self.object_store.is_some())
            .field("has_timer_scheduler", &self.timer_scheduler.is_some())
            .field("has_clock", &self.clock.is_some())
            .field("has_authenticator", &self.authenticator.is_some())
            .field("allow_unauthenticated_remote", &self.allow_unauthenticated_remote)
            .field("cors_allowed_origins", &self.cors_allowed_origins)
            .field("allow_purge", &self.allow_purge)
            .field("reload_paths", &self.reload_paths)
            .field("reload_ui_paths", &self.reload_ui_paths)
            .field("reload_export", &self.reload_export)
            .field("has_keep_awake", &self.keep_awake.is_some())
            .field("keep_awake_renew_interval", &self.keep_awake_renew_interval)
            .finish()
    }
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8080".to_owned(),
            db: ":memory:".to_owned(),
            shutdown: None,
            default_budget: None,
            instance_store: None,
            object_store: None,
            timer_scheduler: None,
            clock: None,
            authenticator: None,
            allow_unauthenticated_remote: false,
            cors_allowed_origins: Vec::new(),
            allow_purge: false,
            reload_paths: Vec::new(),
            reload_ui_paths: Vec::new(),
            reload_export: None,
            keep_awake: None,
            keep_awake_renew_interval: None,
        }
    }
}

struct RegisteredMachine {
    chart: CompiledChart,
    callbacks: HostCallbacks,
    ui_sheet: Option<UiViewSheet>,
    diagram: String,
    completable: bool,
}

struct MachineCatalog {
    machines: IndexMap<String, Arc<RegisteredMachine>>,
    mcp: Option<Arc<McpEndpoints>>,
}

#[derive(Clone, Default)]
struct ReloadSource {
    paths: Vec<PathBuf>,
    ui_paths: Vec<PathBuf>,
    export: Option<String>,
}

struct InvokeActivityTracker {
    inner: Mutex<(usize, watch::Sender<bool>)>,
}

impl InvokeActivityTracker {
    fn new() -> (Arc<Self>, watch::Receiver<bool>) {
        let (tx, rx) = watch::channel(false);
        (
            Arc::new(Self {
                inner: Mutex::new((0, tx)),
            }),
            rx,
        )
    }

    fn adjust(&self, prev: usize, next: usize) {
        if prev == next {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.0 = guard.0.saturating_sub(prev).saturating_add(next);
        let active = guard.0 > 0;
        guard.1.send_if_modified(|cur| {
            if *cur == active {
                false
            } else {
                *cur = active;
                true
            }
        });
    }

    fn total(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0
    }
}

struct ActorInvokeSlot {
    tracker: Arc<InvokeActivityTracker>,
    current: usize,
}

impl ActorInvokeSlot {
    fn new(tracker: Arc<InvokeActivityTracker>, initial: usize) -> Self {
        if initial > 0 {
            tracker.adjust(0, initial);
        }
        Self {
            tracker,
            current: initial,
        }
    }

    fn update(&mut self, next: usize) {
        if self.current != next {
            let prev = self.current;
            self.current = next;
            self.tracker.adjust(prev, next);
        }
    }
}

impl Drop for ActorInvokeSlot {
    fn drop(&mut self) {
        if self.current > 0 {
            let prev = self.current;
            self.current = 0;
            self.tracker.adjust(prev, 0);
        }
    }
}

struct LiveInstance {
    machine_id: String,
    instance_id: String,
    ir: MachineDef,
    actor: StarnessActor,
    created_at_ms: u64,
    history: Mutex<HashMap<String, String>>,
    deep_history: Mutex<HashMap<String, Vec<String>>>,
    persist_lock: AsyncMutex<()>,
    event_lock: AsyncMutex<()>,
    trace_closed: AtomicBool,
    trace_notify: Arc<Notify>,
    finalized: AtomicBool,
}

type HttpMcpService = StreamableHttpService<StarnessMcpHandler, LocalSessionManager>;

struct McpEndpoints {
    root: Arc<HttpMcpService>,
    per_machine: HashMap<String, Arc<HttpMcpService>>,
    cancel: CancellationToken,
}

type ServeBody = BoxBody<Bytes, std::io::Error>;
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;

struct ServerState {
    catalog: RwLock<Arc<MachineCatalog>>,
    reload_source: ReloadSource,
    reload_lock: AsyncMutex<()>,
    default_budget: Option<starness_ir::BudgetOverride>,
    invoke_tracker: Arc<InvokeActivityTracker>,
    store: Arc<dyn InstanceStore>,
    blob_store: Arc<ObjectBlobStore>,
    timer_scheduler: Arc<dyn TimerScheduler>,
    clock: Arc<dyn EngineClock>,
    scheduled_timers: Mutex<HashMap<(String, String), HashMap<String, i64>>>,
    live_instances: Mutex<HashMap<(String, String), Arc<LiveInstance>>>,
    instance_notifies: Mutex<HashMap<(String, String), Arc<Notify>>>,
    create_lock: AsyncMutex<()>,
    next_id_counter: AtomicU64,
    global_trace_notify: Notify,
    cancel: CancellationToken,
    authenticator: Option<Arc<dyn ServeAuthenticator>>,
    allow_unauthenticated_remote: bool,
    bound_loopback: bool,
    cors_allowed_origins: Vec<String>,
    allow_purge: bool,
}

impl LiveInstance {
    async fn capture_snapshot(&self, forced_status: Option<InstanceStatus>) -> InstanceSnapshot {
        let view = self.actor.subscribe().borrow().clone();
        let active_states = self.actor.active_states();
        let eng_snap = self.actor.snapshot().await.ok();
        let history = {
            let mut h = self
                .history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ref es) = eng_snap {
                for (k, v) in &es.history {
                    h.insert(k.clone(), v.clone());
                }
            }
            record_compound_history(&active_states, &mut h);
            h.clone()
        };
        let deep_history = {
            let mut dh = self
                .deep_history
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ref es) = eng_snap {
                for (k, v) in &es.deep_history {
                    dh.insert(k.clone(), v.clone());
                }
            }
            dh.clone()
        };
        let (context, pending_timers, pending_raises) = match eng_snap {
            Some(es) => (es.context, es.pending_timers, es.pending_raises),
            None => (
                self.actor.context().await.unwrap_or(Value::Null),
                Vec::new(),
                Vec::new(),
            ),
        };
        let computed_status = if let Some(forced) = forced_status {
            forced
        } else if view.error().is_some() {
            InstanceStatus::Failed
        } else if self.actor.is_done() || view.status() == Status::Done {
            InstanceStatus::Completed
        } else if view.status() == Status::Stopped {
            InstanceStatus::Cancelled
        } else if active_states_have_autonomous_work(&self.ir, &active_states) {
            InstanceStatus::Active
        } else {
            InstanceStatus::Waiting
        };

        let next_wake_at_epoch_ms = if computed_status.is_terminal() {
            None
        } else {
            earliest_wall_epoch_ms(&pending_timers, &pending_raises)
        };

        InstanceSnapshot {
            machine: self.machine_id.clone(),
            id: self.instance_id.clone(),
            status: computed_status,
            done: computed_status == InstanceStatus::Completed,
            active_states,
            history,
            deep_history,
            pending_timers,
            pending_raises,
            next_wake_at_epoch_ms,
            context,
            output: self.actor.output(),
            error: view.error().map(str::to_owned),
            created_at_ms: self.created_at_ms,
            updated_at_ms: now_epoch_ms(),
        }
    }
}

impl ServerState {
    fn catalog(&self) -> Arc<MachineCatalog> {
        Arc::clone(
            &self
                .catalog
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn in_flight_invokes(&self) -> usize {
        let live_sum: usize = self
            .live_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|inst| !inst.finalized.load(Ordering::Relaxed))
            .map(|inst| inst.actor.subscribe().borrow().in_flight_invokes)
            .sum();
        live_sum.max(self.invoke_tracker.total())
    }

    fn get_live(&self, machine_id: &str, instance_id: &str) -> Option<Arc<LiveInstance>> {
        let guard = self
            .live_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get(&(machine_id.to_owned(), instance_id.to_owned()))
            .cloned()
    }

    fn notify_instance_waiters(&self, machine_id: &str, instance_id: &str) {
        let notify = self
            .instance_notifies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(machine_id.to_owned(), instance_id.to_owned()))
            .cloned();
        if let Some(n) = notify {
            n.notify_waiters();
        }
    }

    fn remove_live(&self, machine_id: &str, instance_id: &str) -> Option<Arc<LiveInstance>> {
        let mut guard = self
            .live_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.remove(&(machine_id.to_owned(), instance_id.to_owned()))
    }

    fn live_count(&self) -> usize {
        self.live_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter(|inst| !inst.finalized.load(Ordering::Relaxed))
            .count()
    }

    fn generate_instance_id(&self) -> String {
        let seq = self.next_id_counter.fetch_add(1, Ordering::Relaxed) + 1;
        let ms = now_epoch_ms();
        format!("inst-{ms:x}-{seq}")
    }
}

fn now_epoch_ms() -> u64 {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(0)
}

/// Binds a TCP listener for [`serve_charts_http`], returning `(TcpListener, SocketAddr)` so callers
/// can log the bound address (including ephemeral `127.0.0.1:0` ports) before entering the loop.
pub async fn bind_serve_listener(bind_addr: &str) -> anyhow::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed to bind HTTP server on `{bind_addr}`"))?;
    let local = listener.local_addr()?;
    Ok((listener, local))
}

/// Hosts one or more compiled `.star` statechart definitions on `listener`, persisting instance
/// snapshots and execution traces to SQLite (`:memory:` by default, or `options.db` on disk).
/// Any non-terminal (`active` or `waiting`) instances present in `options.db` are automatically
/// rehydrated on startup.
pub async fn serve_charts_http(
    definitions: Vec<ServeDefinition>,
    listener: TcpListener,
    options: ServeOptions,
) -> anyhow::Result<()> {
    if definitions.is_empty() {
        bail!("serve_charts_http requires at least one statechart definition");
    }
    let bound_loopback = listener
        .local_addr()
        .map(|addr| addr.ip().is_loopback())
        .unwrap_or(false);
    if (!bound_loopback || !is_loopback_bind_addr(&options.bind_addr))
        && options.authenticator.is_none()
        && !options.allow_unauthenticated_remote
    {
        bail!(
            "refusing to bind unauthenticated server to non-loopback address `{}`: set STARNESS_SERVE_TOKEN / --auth-token (or pass --insecure-no-auth behind a trusted proxy/Tailscale)",
            options.bind_addr
        );
    }

    let reload_source = resolve_reload_source(&definitions, &options);
    let initial_machines =
        build_registered_machines(definitions, options.default_budget.as_ref())?;

    let store: Arc<dyn InstanceStore> = match options.instance_store {
        Some(custom) => custom,
        None => Arc::new(SqliteStore::open(&options.db)?),
    };
    let blob_store = match options.object_store {
        Some(custom) => Arc::new(ObjectBlobStore::new(Arc::clone(&store), custom)),
        None if store.target() == ":memory:" => {
            Arc::new(ObjectBlobStore::in_memory(Arc::clone(&store)))
        }
        None => Arc::new(ObjectBlobStore::local_dir(
            Arc::clone(&store),
            default_blob_root_for_db(store.target()),
        )?),
    };
    let timer_scheduler: Arc<dyn TimerScheduler> = options
        .timer_scheduler
        .or_else(|| {
            CloudTimerScheduler::from_env().map(|s| Arc::new(s) as Arc<dyn TimerScheduler>)
        })
        .unwrap_or_else(|| Arc::new(NoopTimerScheduler));
    let clock: Arc<dyn EngineClock> = options
        .clock
        .unwrap_or_else(|| Arc::new(RealClock::new()));
    let shutdown = options
        .shutdown
        .unwrap_or_else(|| Arc::new(Notify::new()));
    let cancel = CancellationToken::new();
    let (invoke_tracker, invoke_active_rx) = InvokeActivityTracker::new();
    let keep_awake: Arc<dyn KeepAwakeHook> = options
        .keep_awake
        .or_else(|| CommandKeepAwake::from_env().map(|h| Arc::new(h) as Arc<dyn KeepAwakeHook>))
        .unwrap_or_else(|| Arc::new(NoopKeepAwake));
    let keep_awake_renew = options
        .keep_awake_renew_interval
        .unwrap_or(Duration::from_secs(60));

    let state = Arc::new(ServerState {
        catalog: RwLock::new(Arc::new(MachineCatalog {
            machines: initial_machines,
            mcp: None,
        })),
        reload_source,
        reload_lock: AsyncMutex::new(()),
        default_budget: options.default_budget,
        invoke_tracker,
        store,
        blob_store,
        timer_scheduler,
        clock,
        scheduled_timers: Mutex::new(HashMap::new()),
        live_instances: Mutex::new(HashMap::new()),
        instance_notifies: Mutex::new(HashMap::new()),
        create_lock: AsyncMutex::new(()),
        next_id_counter: AtomicU64::new(0),
        global_trace_notify: Notify::new(),
        cancel: cancel.clone(),
        authenticator: options.authenticator,
        allow_unauthenticated_remote: options.allow_unauthenticated_remote,
        bound_loopback,
        cors_allowed_origins: options.cors_allowed_origins,
        allow_purge: options.allow_purge,
    });

    {
        let current_machines = state.catalog().machines.clone();
        let mcp = build_mcp_endpoints(&current_machines, &Arc::downgrade(&state));
        *state
            .catalog
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(MachineCatalog {
            machines: current_machines,
            mcp: Some(mcp),
        });
    }

    let keep_awake_handle = tokio::spawn(run_keep_awake_loop(
        keep_awake,
        keep_awake_renew,
        invoke_active_rx,
        cancel.clone(),
    ));

    if let Err(err) = state.blob_store.drain_pending_deletes().await {
        eprintln!("[serve] startup pending_blob_deletes sweep failed: {err:#}");
    }
    let drain_state = Arc::clone(&state);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;
        loop {
            tokio::select! {
                _ = drain_state.cancel.cancelled() => break,
                _ = interval.tick() => {
                    if let Err(err) = drain_state.blob_store.drain_pending_deletes().await {
                        eprintln!("[serve] periodic pending_blob_deletes drain failed: {err:#}");
                    }
                }
            }
        }
    });

    let startup_catalog = state.catalog();
    let resumable = state.store.list_resumable_instances()?;
    for saved in resumable {
        if let Some(reg) = startup_catalog.machines.get(&saved.machine).cloned() {
            let _ = spawn_or_rehydrate_instance(&state, &reg, saved.id.clone(), None, Some(&saved))
                .await?;
        }
    }
    drop(startup_catalog);

    let mut conn_tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = shutdown.notified() => {
                cancel.cancel();
                if let Some(ref mcp) = state.catalog().mcp {
                    mcp.cancel.cancel();
                }
                break;
            }
            Some(_) = conn_tasks.join_next(), if !conn_tasks.is_empty() => {}
            accept_res = listener.accept() => {
                let (stream, _peer) = match accept_res {
                    Ok(pair) => pair,
                    Err(_) => continue,
                };
                let _ = stream.set_nodelay(true);
                let conn_state = Arc::clone(&state);
                let conn_cancel = cancel.clone();
                conn_tasks.spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = tower::service_fn(move |req: http::Request<Incoming>| {
                        let st = Arc::clone(&conn_state);
                        async move { Ok::<_, Infallible>(handle_http_request(req, st).await) }
                    });
                    let hyper_svc = TowerToHyperService::new(svc);
                    let conn = http1::Builder::new()
                        .keep_alive(true)
                        .serve_connection(io, hyper_svc);
                    tokio::pin!(conn);
                    tokio::select! {
                        _ = conn.as_mut() => {}
                        _ = conn_cancel.cancelled() => {
                            conn.as_mut().graceful_shutdown();
                            let _ = tokio::time::timeout(
                                Duration::from_millis(250),
                                conn,
                            )
                            .await;
                        }
                    }
                });
            }
        }
    }

    // Gracefully flush and stop all currently live actors on daemon shutdown (preserving their
    // `active`/`waiting` status in SQLite so they resume cleanly on the next startup).
    let remaining: Vec<Arc<LiveInstance>> = {
        let mut map = state
            .live_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.drain().map(|(_, v)| v).collect()
    };
    for live in remaining {
        let _ev_guard = live.event_lock.lock().await;
        {
            let _p_guard = live.persist_lock.lock().await;
            if !live.finalized.swap(true, Ordering::SeqCst) {
                let snap = live.capture_snapshot(None).await;
                let _ = state.store.upsert_instance(&snap);
                sync_timer_scheduler(&state, &snap);
                let usage_snap = live.actor.usage_snapshot();
                if usage_snap.report.totals.calls > 0 || usage_snap.exceeded.is_some() {
                    let _ = state.store.upsert_instance_usage(
                        &live.machine_id,
                        &live.instance_id,
                        &usage_snap,
                        snap.updated_at_ms,
                    );
                }
            }
        }
        live.actor.stop().await;
        live.actor.trace_hub().close();
    }

    state.timer_scheduler.flush().await;

    while conn_tasks.join_next().await.is_some() {}

    let _ = keep_awake_handle.await;

    Ok(())
}

#[derive(Debug)]
struct InvalidLaunchInputError(anyhow::Error);

impl std::fmt::Display for InvalidLaunchInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for InvalidLaunchInputError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

async fn spawn_or_rehydrate_instance(
    server: &Arc<ServerState>,
    reg: &Arc<RegisteredMachine>,
    instance_id: String,
    context_patch: Option<&serde_json::Map<String, Value>>,
    rehydrated: Option<&InstanceSnapshot>,
) -> anyhow::Result<InstanceSnapshot> {
    let mut chart = reg.chart.clone();
    let mut initial_history = HashMap::new();
    let mut initial_deep_history = HashMap::new();
    let rehydrated_timers = rehydrated.map(collect_wall_timers);
    let (created_at_ms, engine_snapshot) = match rehydrated {
        Some(saved) => {
            initial_history = saved.history.clone();
            initial_deep_history = saved.deep_history.clone();
            let snap = EngineSnapshot {
                active_states: saved.active_states.clone(),
                history: saved.history.clone(),
                deep_history: saved.deep_history.clone(),
                context: saved.context.clone(),
                lifecycle: EngineLifecycle::Running,
                pending_timers: saved.pending_timers.clone(),
                pending_raises: saved.pending_raises.clone(),
            };
            (saved.created_at_ms, Some(snap))
        }
        None => {
            if chart.context_init_callable.is_some() || chart.input_record_type.is_some() {
                let raw_input_val = context_patch.map(|m| Value::Object(m.clone()));
                chart.ir.context =
                    crate::eval_initial_context_for_input(&chart, raw_input_val.as_ref())
                        .map_err(InvalidLaunchInputError)?;
            } else if let Some(patch) = context_patch {
                let patch_val = Value::Object(patch.clone());
                if let Some(secret_path) = starness_ir::find_secret_marker_path(&patch_val) {
                    return Err(InvalidLaunchInputError(anyhow::anyhow!(
                        "secret descriptor at `{secret_path}` cannot be passed into statechart `{}` launch input",
                        chart.ir.id
                    ))
                    .into());
                }
                if let Value::Object(ctx_map) = &mut chart.ir.context {
                    for (k, v) in patch {
                        ctx_map.insert(k.clone(), v.clone());
                    }
                }
            }
            (now_epoch_ms(), None)
        }
    };

    let machine_id = chart.ir.id.clone();
    let base_seq = server.store.max_trace_seq(&machine_id, &instance_id)?;
    let instance_ir = chart.ir.clone();
    let actor = match engine_snapshot {
        Some(snap) => {
            let usage_snapshot = server
                .store
                .load_instance_usage_snapshot(&machine_id, &instance_id)?;
            let actor_callbacks = reg
                .callbacks
                .clone()
                .with_blob_store(Arc::clone(&server.blob_store));
            StarnessActor::spawn_instance_from_snapshot_with_clock(
                &chart,
                actor_callbacks,
                instance_id.clone(),
                base_seq,
                snap,
                usage_snapshot,
                Arc::clone(&server.clock),
            )?
        }
        None => {
            let actor_callbacks = reg
                .callbacks
                .clone()
                .with_blob_store(Arc::clone(&server.blob_store));
            StarnessActor::spawn_instance_with_clock(
                &chart,
                actor_callbacks,
                instance_id.clone(),
                base_seq,
                Arc::clone(&server.clock),
            )?
        }
    };
    let mut trace_rx = actor.subscribe_traces();
    let mut view_rx = actor.subscribe();
    let mut invoke_slot = ActorInvokeSlot::new(
        Arc::clone(&server.invoke_tracker),
        view_rx.borrow().in_flight_invokes,
    );

    let live = Arc::new(LiveInstance {
        machine_id: machine_id.clone(),
        instance_id: instance_id.clone(),
        ir: instance_ir,
        actor,
        created_at_ms,
        history: Mutex::new(initial_history),
        deep_history: Mutex::new(initial_deep_history),
        persist_lock: AsyncMutex::new(()),
        event_lock: AsyncMutex::new(()),
        trace_closed: AtomicBool::new(false),
        trace_notify: Arc::new(Notify::new()),
        finalized: AtomicBool::new(false),
    });

    // Persist the `instances` row BEFORE inserting `trace_events` / `instance_usage` (foreign key constraint).
    let initial_snap = {
        let _p_guard = live.persist_lock.lock().await;
        let snap = live.capture_snapshot(None).await;
        server.store.upsert_instance(&snap)?;
        if let Some(prev_timers) = rehydrated_timers {
            let mut map = server
                .scheduled_timers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.entry((machine_id.clone(), instance_id.clone()))
                .or_insert(prev_timers);
        }
        sync_timer_scheduler(server, &snap);
        let usage_snap = live.actor.usage_snapshot();
        if usage_snap.report.totals.calls > 0 || usage_snap.exceeded.is_some() {
            let _ = server.store.upsert_instance_usage(
                &machine_id,
                &instance_id,
                &usage_snap,
                snap.updated_at_ms,
            );
        }
        snap
    };
    server.timer_scheduler.flush().await;

    let initial_traces = trace_rx.drain();
    if !initial_traces.is_empty() {
        let _ = server
            .store
            .insert_trace_records(&machine_id, &instance_id, &initial_traces);
        live.trace_notify.notify_waiters();
        server.notify_instance_waiters(&machine_id, &instance_id);
        server.global_trace_notify.notify_waiters();
    }

    // If the statechart entered a `final_state` immediately during startup, finalize and drop actor now.
    if initial_snap.status.is_terminal() {
        live.finalized.store(true, Ordering::SeqCst);
        live.actor.stop().await;
        live.actor.trace_hub().close();
        let tail = trace_rx.drain();
        if !tail.is_empty() {
            let _ = server
                .store
                .insert_trace_records(&machine_id, &instance_id, &tail);
        }
        live.trace_closed.store(true, Ordering::SeqCst);
        live.trace_notify.notify_waiters();
        server.notify_instance_waiters(&machine_id, &instance_id);
        server.global_trace_notify.notify_waiters();
        return Ok(initial_snap);
    }

    {
        let mut map = server
            .live_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.insert((machine_id.clone(), instance_id.clone()), Arc::clone(&live));
    }
    server.notify_instance_waiters(&machine_id, &instance_id);
    server.global_trace_notify.notify_waiters();

    // Background task 1: stream `TraceRecord`s into SQLite `trace_events` and persist
    // `instance_usage` whenever a `UsageRecorded` record is observed.
    let trace_server = Arc::clone(server);
    let trace_live = Arc::clone(&live);
    tokio::spawn(async move {
        while let Some(first) = trace_rx.recv().await {
            let mut batch = vec![first];
            batch.extend(trace_rx.drain());
            let saw_usage = batch
                .iter()
                .any(|r| matches!(r.event, crate::TraceEvent::UsageRecorded { .. }));
            let _ = trace_server.store.insert_trace_records(
                &trace_live.machine_id,
                &trace_live.instance_id,
                &batch,
            );
            if saw_usage {
                let usage_snap = trace_live.actor.usage_snapshot();
                let _ = trace_server.store.upsert_instance_usage(
                    &trace_live.machine_id,
                    &trace_live.instance_id,
                    &usage_snap,
                    now_epoch_ms(),
                );
            }
            trace_live.trace_notify.notify_waiters();
            trace_server.global_trace_notify.notify_waiters();
        }
        trace_live.trace_closed.store(true, Ordering::SeqCst);
        trace_server.remove_live(&trace_live.machine_id, &trace_live.instance_id);
        trace_live.trace_notify.notify_waiters();
        trace_server.notify_instance_waiters(&trace_live.machine_id, &trace_live.instance_id);
        trace_server.global_trace_notify.notify_waiters();
    });

    let watch_server = Arc::clone(server);
    let watch_live = Arc::clone(&live);
    tokio::spawn(async move {
        let initial_in_flight = view_rx.borrow().in_flight_invokes;
        if initial_in_flight > invoke_slot.current {
            invoke_slot.update(initial_in_flight);
        }
        if !watch_live.finalized.load(Ordering::SeqCst)
            && let Ok(snap) = sync_and_maybe_finalize(&watch_server, &watch_live, None).await
            && snap.status.is_terminal()
        {
            invoke_slot.update(0);
            return;
        }
        invoke_slot.update(initial_in_flight);

        while view_rx.changed().await.is_ok() {
            let next_in_flight = view_rx.borrow().in_flight_invokes;
            // Acquire keep-awake immediately when invokes ramp up (0 -> >0) so the host stays
            // awake during async work. When invokes ramp down (especially -> 0), persist the
            // snapshot, sync wall timers, and flush external timer callbacks FIRST so the
            // external scheduler acknowledges `next_wake_at_epoch_ms` before keep-awake releases.
            if next_in_flight > invoke_slot.current {
                invoke_slot.update(next_in_flight);
            }
            if watch_live.finalized.load(Ordering::SeqCst) {
                invoke_slot.update(next_in_flight);
                break;
            }
            let Ok(snap) = sync_and_maybe_finalize(&watch_server, &watch_live, None).await else {
                invoke_slot.update(next_in_flight);
                continue;
            };
            if snap.status.is_terminal() {
                invoke_slot.update(0);
                break;
            }
            invoke_slot.update(next_in_flight);
        }
    });

    Ok(initial_snap)
}

async fn sync_and_maybe_finalize(
    server: &Arc<ServerState>,
    live: &Arc<LiveInstance>,
    forced_status: Option<InstanceStatus>,
) -> anyhow::Result<InstanceSnapshot> {
    let snap = {
        let _p_guard = live.persist_lock.lock().await;
        if forced_status.is_none()
            && live.finalized.load(Ordering::SeqCst)
            && let Some(existing) = server
                .store
                .get_instance(&live.machine_id, &live.instance_id)?
        {
            drop(_p_guard);
            server.timer_scheduler.flush().await;
            return Ok(existing);
        }
        let snap = live.capture_snapshot(forced_status).await;
        server.store.upsert_instance(&snap)?;
        sync_timer_scheduler(server, &snap);
        let usage_snap = live.actor.usage_snapshot();
        if usage_snap.report.totals.calls > 0 || usage_snap.exceeded.is_some() {
            let _ = server.store.upsert_instance_usage(
                &live.machine_id,
                &live.instance_id,
                &usage_snap,
                snap.updated_at_ms,
            );
        }
        snap
    };

    if snap.status.is_terminal() && !live.finalized.swap(true, Ordering::SeqCst) {
        live.actor.stop().await;
        live.actor.trace_hub().close();
    }

    server.timer_scheduler.flush().await;

    Ok(snap)
}

#[derive(Debug, Default, Deserialize)]
struct CreateInstanceBody {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    context: Option<Value>,
    #[serde(default)]
    idempotent: Option<bool>,
}

async fn handle_http_request(
    req: http::Request<Incoming>,
    state: Arc<ServerState>,
) -> Response<ServeBody> {
    match dispatch_http_request(req, &state).await {
        Ok(resp) => resp,
        Err(err) => {
            eprintln!("[serve] unhandled internal error: {err:#}");
            build_json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": "internal server error" }),
                &[],
                None,
                false,
            )
        }
    }
}

async fn dispatch_http_request(
    req: http::Request<Incoming>,
    state: &Arc<ServerState>,
) -> anyhow::Result<Response<ServeBody>> {
    let (parts, incoming) = req.into_parts();
    let method = parts.method.as_str().to_ascii_uppercase();
    let raw_path = parts.uri.path();
    let query = parts.uri.query().unwrap_or("");
    let raw_target = parts
        .uri
        .path_and_query()
        .map(http::uri::PathAndQuery::as_str)
        .unwrap_or(raw_path);

    let mut content_length: Option<usize> = None;
    let mut accept_header = String::new();
    let mut last_event_id: Option<u64> = None;
    let mut last_event_id_invalid = false;
    let mut raw_headers: Vec<(String, String)> = Vec::with_capacity(parts.headers.len());
    for (name, value) in &parts.headers {
        let bytes = value.as_bytes();
        if bytes
            .iter()
            .any(|&b| b == b'\r' || b == b'\n' || b == b'\0' || (b < 0x20 && b != b'\t'))
        {
            return Ok(build_json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "malformed HTTP header value" }),
                &[],
                None,
                true,
            ));
        }
        let Ok(val_str) = std::str::from_utf8(bytes) else {
            return Ok(build_json_response(
                StatusCode::BAD_REQUEST,
                &json!({ "error": "malformed HTTP header value" }),
                &[],
                None,
                true,
            ));
        };
        let key = name.as_str().to_ascii_lowercase();
        let val = val_str.trim();
        raw_headers.push((key.clone(), val.to_owned()));
        match key.as_str() {
            "content-length" => {
                content_length = val.parse::<usize>().ok();
            }
            "accept" => accept_header = val.to_ascii_lowercase(),
            "last-event-id" if !val.is_empty() => match val.parse::<u64>() {
                Ok(n) => {
                    last_event_id = Some(n);
                    last_event_id_invalid = false;
                }
                Err(_) => last_event_id_invalid = true,
            },
            _ => {}
        }
    }

    let has_unread_body = content_length.unwrap_or(0) > 0
        || parts.headers.contains_key(http::header::TRANSFER_ENCODING);
    let cors_origin = resolve_cors_origin(&state.cors_allowed_origins, &raw_headers);

    if state.authenticator.is_none()
        && !state.allow_unauthenticated_remote
        && state.bound_loopback
        && let Some(host) = raw_headers
            .iter()
            .rev()
            .find(|(k, _)| k == "host")
            .map(|(_, v)| v.as_str())
        && !is_loopback_host_header(host)
    {
        let close = drain_small_rejected_body(incoming, content_length, has_unread_body).await;
        return Ok(build_json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "non-loopback Host header rejected on unauthenticated loopback bind" }),
            &[],
            cors_origin,
            close,
        ));
    }

    if method == "OPTIONS" {
        let mut builder = Response::builder().status(StatusCode::NO_CONTENT);
        if let Some(origin) = cors_origin {
            builder = apply_cors_headers(builder, origin)
                .header(
                    "Access-Control-Allow-Methods",
                    "GET, POST, DELETE, OPTIONS",
                )
                .header(
                    "Access-Control-Allow-Headers",
                    "Authorization, Content-Type, Accept, Last-Event-ID, X-Filename, Mcp-Session-Id, Mcp-Protocol-Version, Mcp-Method, Mcp-Name",
                )
                .header(
                    "Access-Control-Expose-Headers",
                    "Mcp-Session-Id, Mcp-Protocol-Version, Content-Disposition, ETag",
                );
        } else if !state.cors_allowed_origins.is_empty()
            && !state.cors_allowed_origins.iter().any(|o| o == "*")
        {
            builder = builder.header(http::header::VARY, "Origin");
        }
        if has_unread_body {
            builder = builder.header(http::header::CONNECTION, "close");
        }
        return Ok(builder
            .body(full_body(Bytes::new()))
            .expect("valid OPTIONS response"));
    }

    let query_params = parse_query_params(query);
    let segments: Vec<String> = raw_path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .collect();
    let seg_refs: Vec<&str> = segments.iter().map(String::as_str).collect();

    let authorization_header = raw_headers
        .iter()
        .rev()
        .find(|(k, _)| k == "authorization")
        .map(|(_, v)| v.as_str());
    let mut is_authenticated_caller = state.authenticator.is_none();
    if let Some(authenticator) = &state.authenticator {
        if let Some((action, machine_id, instance_id)) =
            classify_auth_route(&method, seg_refs.as_slice(), &query_params)
        {
            let auth_req = AuthRequest {
                method: &method,
                path: raw_path,
                action,
                machine_id,
                instance_id,
                authorization_header,
                headers: &raw_headers,
            };
            if let Err(auth_err) = authenticator.authenticate(&auth_req) {
                let close =
                    drain_small_rejected_body(incoming, content_length, has_unread_body).await;
                return Ok(match auth_err {
                    AuthError::Unauthorized(msg) => build_json_response(
                        StatusCode::UNAUTHORIZED,
                        &json!({ "error": msg }),
                        &[("WWW-Authenticate", "Bearer realm=\"starness\"")],
                        cors_origin,
                        close,
                    ),
                    AuthError::Forbidden(msg) => build_json_response(
                        StatusCode::FORBIDDEN,
                        &json!({ "error": msg }),
                        &[],
                        cors_origin,
                        close,
                    ),
                });
            }
            is_authenticated_caller = true;
        } else {
            // Probe the configured authenticator even when `Authorization` is absent so custom
            // header authenticators (such as `STARNESS_SERVE_AUTH_HEADER`) unlock authenticated
            // telemetry on public routes like `GET /health`.
            let probe = AuthRequest {
                method: &method,
                path: raw_path,
                action: AuthAction::Read,
                machine_id: None,
                instance_id: None,
                authorization_header,
                headers: &raw_headers,
            };
            is_authenticated_caller = authenticator.authenticate(&probe).is_ok();
        }
    }

    if content_length.is_some_and(|len| len > MAX_REQUEST_BODY_BYTES) {
        return Ok(build_json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &json!({"error": "request body exceeds 16 MiB"}),
            &[],
            cors_origin,
            true,
        ));
    }

    let body_bytes = match Limited::new(incoming, MAX_REQUEST_BODY_BYTES).collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(err) => {
            if err
                .downcast_ref::<http_body_util::LengthLimitError>()
                .is_some()
            {
                return Ok(build_json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &json!({"error": "request body exceeds 16 MiB"}),
                    &[],
                    cors_origin,
                    true,
                ));
            }
            return Ok(build_json_response(
                StatusCode::BAD_REQUEST,
                &json!({"error": format!("malformed request body: {err}")}),
                &[],
                cors_origin,
                true,
            ));
        }
    };

    let res = HttpResponder { cors_origin };
    let catalog = state.catalog();

    match (method.as_str(), seg_refs.as_slice()) {
        ("POST", ["reload"]) => Ok(handle_reload_request(state, &body_bytes, res.cors_origin).await),

        (_, ["mcp"]) => {
            let svc = catalog.mcp.as_ref().map(|m| Arc::clone(&m.root));
            if let Some(svc) = svc {
                handle_mcp_http_request(
                    &svc,
                    &method,
                    raw_target,
                    &raw_headers,
                    body_bytes,
                    res.cors_origin,
                )
                .await
            } else {
                Ok(res.not_found("MCP service is not initialized".to_owned()))
            }
        }
        (_, ["statecharts" | "machines", machine_id, "mcp"]) => {
            let svc = catalog
                .mcp
                .as_ref()
                .and_then(|m| m.per_machine.get(*machine_id).cloned());
            if let Some(svc) = svc {
                handle_mcp_http_request(
                    &svc,
                    &method,
                    raw_target,
                    &raw_headers,
                    body_bytes,
                    res.cors_origin,
                )
                .await
            } else {
                Ok(res.not_found(format!("machine `{machine_id}` is not registered")))
            }
        }

        ("GET", ["ui"]) => Ok(serve_web_ui("", res.cors_origin).await),
        ("GET", ["ui", rest @ ..]) => {
            let sub = rest.join("/");
            Ok(serve_web_ui(&sub, res.cors_origin).await)
        }

        ("GET", []) if accept_header.contains("text/html") => {
            Ok(serve_web_ui("", res.cors_origin).await)
        }

        ("GET", [] | ["health"]) => {
            if is_authenticated_caller {
                let machine_ids: Vec<&String> = catalog.machines.keys().collect();
                let target = state.store.target();
                let next_wake_at_epoch_ms =
                    state.store.earliest_next_wake_at_epoch_ms().ok().flatten();
                Ok(res.json(
                    StatusCode::OK,
                    &json!({
                        "ok": true,
                        "db": target,
                        "statecharts": machine_ids,
                        "machines": machine_ids,
                        "live_instances": state.live_count(),
                        "in_flight_invokes": state.in_flight_invokes(),
                        "disk_used_bytes": compute_disk_used_bytes(target),
                        "next_wake_at_epoch_ms": next_wake_at_epoch_ms,
                    }),
                ))
            } else {
                Ok(res.json(StatusCode::OK, &json!({ "ok": true })))
            }
        }

        ("GET", ["trace"]) => {
            let wants_jsonl = query_params.get("format").is_some_and(|v| v == "jsonl")
                || accept_header.contains("application/x-ndjson");
            let after_rowid = match query_params.get("after") {
                Some(raw) => match raw.trim().parse::<u64>() {
                    Ok(n) => i64::try_from(n).unwrap_or(i64::MAX),
                    Err(_) => {
                        return Ok(res.json(
                            StatusCode::BAD_REQUEST,
                            &json!({ "error": format!("invalid `after` query parameter `{raw}`: expected non-negative integer") }),
                        ));
                    }
                },
                None if last_event_id_invalid => {
                    return Ok(res.json(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": "invalid `Last-Event-ID` header: expected non-negative integer" }),
                    ));
                }
                None => last_event_id.and_then(|n| i64::try_from(n).ok()).unwrap_or(0),
            };
            let follow = query_params
                .get("follow")
                .map(|v| v != "false" && v != "0")
                .unwrap_or(true);
            stream_global_trace(state, after_rowid, wants_jsonl, follow, res.cors_origin)
        }

        ("GET", ["statecharts" | "machines"]) => {
            let mut list = Vec::with_capacity(catalog.machines.len());
            for (id, reg) in &catalog.machines {
                let counts = state
                    .store
                    .count_instances_by_status(id)
                    .unwrap_or_default();
                list.push(machine_summary_json(reg, &counts));
            }
            Ok(res.json(
                StatusCode::OK,
                &json!({ "statecharts": list, "machines": list }),
            ))
        }

        ("GET", ["statecharts" | "machines", machine_id]) => {
            let Some(reg) = catalog.machines.get(*machine_id) else {
                return Ok(res.not_found(format!("statechart `{machine_id}` is not registered")));
            };
            let counts = state
                .store
                .count_instances_by_status(machine_id)
                .unwrap_or_default();
            let summary = machine_summary_json(reg, &counts);
            if prefers_agent_markdown(&parts.headers) {
                let md = render_machine_agent_markdown(machine_id, &summary);
                return Ok(res.text(StatusCode::OK, "text/markdown; charset=utf-8", &md));
            }
            Ok(res.json(StatusCode::OK, &summary))
        }

        ("POST", ["statecharts" | "machines", machine_id, "secrets"]) => {
            let Some(reg) = catalog.machines.get(*machine_id) else {
                return Ok(res.not_found(format!("statechart `{machine_id}` is not registered")));
            };
            let body_json: Value = match serde_json::from_slice(&body_bytes) {
                Ok(v) => v,
                Err(err) => {
                    return Ok(res.json(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": format!("invalid JSON body: {err}") }),
                    ));
                }
            };
            let name = body_json
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let value = body_json
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("");
            if name.is_empty() || value.is_empty() {
                return Ok(res.json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "both `name` and non-empty `value` are required" }),
                ));
            }
            let inspection = starness_starlark::inspect_compiled_chart(&reg.chart);
            let Some(req_secret) = inspection.secrets.iter().find(|s| s.name == name) else {
                return Ok(res.json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": format!("secret `{name}` is not declared by statechart `{machine_id}`") }),
                ));
            };
            let account = crate::builtins::secrets::scoped_keychain_account(Some(machine_id), name);
            let secret_val = secrecy::SecretString::from(value.to_owned());
            if let Err(err) =
                crate::builtins::secrets::keychain_set(&req_secret.service, &account, &secret_val)
            {
                return Ok(res.json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "error": format!("failed storing secret `{name}`: {err:#}") }),
                ));
            }
            let secrets = collect_machine_secret_statuses(reg);
            Ok(res.json(StatusCode::OK, &json!({ "ok": true, "secrets": secrets })))
        }

        ("GET", ["statecharts" | "machines", machine_id, "diagram"]) => {
            let Some(reg) = catalog.machines.get(*machine_id) else {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            };
            match query_params.get("format").map(String::as_str) {
                None | Some("mermaid") => {
                    Ok(res.text(StatusCode::OK, "text/plain; charset=utf-8", &reg.diagram))
                }
                Some("graph") | Some("json") => {
                    let graph = starness_ir::simplify_machine(&reg.chart.ir);
                    Ok(res.json(StatusCode::OK, &serde_json::to_value(&graph)?))
                }
                Some(other) => Ok(res.json(
                    StatusCode::BAD_REQUEST,
                    &json!({"error": format!("unsupported diagram format `{other}` (expected `mermaid` or `graph`)")}),
                )),
            }
        }

        ("POST", ["statecharts" | "machines", machine_id, "instances"]) => {
            let Some(reg) = catalog.machines.get(*machine_id).cloned() else {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            };

            let req_body: CreateInstanceBody = if body_bytes.iter().all(u8::is_ascii_whitespace) {
                CreateInstanceBody::default()
            } else {
                match serde_json::from_slice(&body_bytes) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        return Ok(res.json(
                            StatusCode::BAD_REQUEST,
                            &json!({"error": format!("invalid JSON body: {err}")}),
                        ));
                    }
                }
            };

            let context_patch = match (&req_body.input, &req_body.context) {
                (Some(inp), Some(ctx)) if !inp.is_null() && !ctx.is_null() => {
                    return Ok(res.json(
                        StatusCode::BAD_REQUEST,
                        &json!({"error": "specify either `input` or `context`, not both"}),
                    ));
                }
                (Some(Value::Object(map)), _) => Some(map),
                (Some(v), _) if !v.is_null() => {
                    return Ok(res.json(
                        StatusCode::BAD_REQUEST,
                        &json!({"error": "`input` must be a JSON object"}),
                    ));
                }
                (_, Some(Value::Object(map))) => Some(map),
                (_, Some(v)) if !v.is_null() => {
                    return Ok(res.json(
                        StatusCode::BAD_REQUEST,
                        &json!({"error": "`context` override must be a JSON object"}),
                    ));
                }
                _ => None,
            };

            let instance_id = match req_body.id {
                Some(raw_id) => {
                    let trimmed = raw_id.trim().to_owned();
                    if trimmed.is_empty()
                        || trimmed.contains('/')
                        || trimmed.chars().any(char::is_whitespace)
                    {
                        return Ok(res.json(
                            StatusCode::BAD_REQUEST,
                            &json!({"error": "instance `id` must be non-empty and must not contain `/` or whitespace"}),
                        ));
                    }
                    trimmed
                }
                None => state.generate_instance_id(),
            };

            let idempotent = req_body.idempotent.unwrap_or(false)
                || query_params
                    .get("idempotent")
                    .is_some_and(|v| v == "true" || v == "1");

            let _create_guard = state.create_lock.lock().await;
            if let Some(existing) = state.store.get_instance(machine_id, &instance_id)? {
                let status_code = if idempotent {
                    StatusCode::OK
                } else {
                    StatusCode::CONFLICT
                };
                let body = if idempotent {
                    enriched_instance_json(&reg, &existing)?
                } else {
                    json!({
                        "error": format!(
                            "instance `{instance_id}` already exists for machine `{machine_id}`"
                        ),
                        "instance": enriched_instance_json(&reg, &existing)?,
                    })
                };
                return Ok(res.json(status_code, &body));
            }

            let inspection = starness_starlark::inspect_compiled_chart(&reg.chart);
            if let Err(err) = crate::builtins::secrets::preflight_check_chart_secrets(
                &inspection.secrets,
                Some(machine_id),
                crate::builtins::secrets::is_ai_gateway_configured(),
            ) {
                return Ok(res.json(
                    StatusCode::PRECONDITION_FAILED,
                    &json!({"error": format!("{err:#}")}),
                ));
            }

            let created = match spawn_or_rehydrate_instance(
                state,
                &reg,
                instance_id,
                context_patch,
                None,
            )
            .await
            {
                Ok(snap) => snap,
                Err(err) => {
                    let status = if err.downcast_ref::<InvalidLaunchInputError>().is_some() {
                        StatusCode::BAD_REQUEST
                    } else {
                        StatusCode::INTERNAL_SERVER_ERROR
                    };
                    return Ok(res.json(status, &json!({"error": format!("{err:#}")})));
                }
            };

            Ok(res.json(StatusCode::CREATED, &enriched_instance_json(&reg, &created)?))
        }

        ("GET", ["statecharts" | "machines", machine_id, "instances"]) => {
            if !catalog.machines.contains_key(*machine_id) {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            }

            let status_filter = match query_params.get("status") {
                Some(raw_status) => match InstanceStatus::parse_str(raw_status) {
                    Some(st) => Some(st),
                    None => {
                        return Ok(res.json(
                            StatusCode::BAD_REQUEST,
                            &json!({"error": format!("unknown instance status filter `{raw_status}`")}),
                        ));
                    }
                },
                None => None,
            };
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok());

            let instances = state
                .store
                .list_instances(machine_id, status_filter, limit)?;
            Ok(res.json(
                StatusCode::OK,
                &json!({
                    "machine": machine_id,
                    "instances": instances,
                }),
            ))
        }

        ("GET", ["statecharts" | "machines", machine_id, "instances", instance_id]) => {
            let Some(reg) = catalog.machines.get(*machine_id).cloned() else {
                if let Some(live) = state.get_live(machine_id, instance_id)
                    && !live.finalized.load(Ordering::SeqCst)
                {
                    let snap = sync_and_maybe_finalize(state, &live, None).await?;
                    return Ok(res.json(StatusCode::OK, &serde_json::to_value(&snap)?));
                }
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            };
            if let Some(live) = state.get_live(machine_id, instance_id)
                && !live.finalized.load(Ordering::SeqCst)
            {
                let snap = sync_and_maybe_finalize(state, &live, None).await?;
                let enriched = enriched_instance_json(&reg, &snap)?;
                if prefers_agent_markdown(&parts.headers) {
                    let md = render_instance_agent_markdown(machine_id, instance_id, &enriched);
                    return Ok(res.text(StatusCode::OK, "text/markdown; charset=utf-8", &md));
                }
                return Ok(res.json(StatusCode::OK, &enriched));
            }
            match state.store.get_instance(machine_id, instance_id)? {
                Some(snap) => {
                    let enriched = enriched_instance_json(&reg, &snap)?;
                    if prefers_agent_markdown(&parts.headers) {
                        let md = render_instance_agent_markdown(machine_id, instance_id, &enriched);
                        return Ok(res.text(StatusCode::OK, "text/markdown; charset=utf-8", &md));
                    }
                    Ok(res.json(StatusCode::OK, &enriched))
                }
                None => Ok(res.not_found(format!(
                    "instance `{instance_id}` not found for machine `{machine_id}`"
                ))),
            }
        }

        (
            "POST",
            ["statecharts" | "machines", machine_id, "instances", instance_id, "events" | "event"]
            | ["statecharts" | "machines", machine_id, "instances", instance_id, "events", _],
        ) => {
            let Some(reg) = catalog.machines.get(*machine_id).cloned() else {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            };

            let path_event = if seg_refs.len() == 6 {
                Some(seg_refs[5])
            } else {
                None
            };
            let (event_type, payload) = match parse_http_event(path_event, &body_bytes) {
                Ok(pair) => pair,
                Err(err) => {
                    return Ok(res.json(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": format!("{err:#}") }),
                    ));
                }
            };

            if let Some(schema) = reg
                .chart
                .ir
                .schema
                .events
                .get(&event_type)
                .and_then(|ev| ev.payload_schema.as_ref())
                && let Err(msg) = validate_event_payload_schema(&schema.json_schema, &payload)
            {
                return Ok(res.json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": format!("invalid payload for event `{event_type}`: {msg}") }),
                ));
            }

            let live = match ensure_live_instance(state, &reg, machine_id, instance_id).await? {
                EnsureLiveResult::Live(l) => l,
                EnsureLiveResult::Terminal(snap) => {
                    return Ok(res.json(
                        StatusCode::CONFLICT,
                        &json!({
                            "error": format!(
                                "instance `{instance_id}` is `{}` and no longer accepts events",
                                snap.status.as_str()
                            ),
                            "instance": snap,
                        }),
                    ));
                }
                EnsureLiveResult::NotFound => {
                    return Ok(res.not_found(format!(
                        "instance `{instance_id}` not found for machine `{machine_id}`"
                    )));
                }
            };

            let _ev_guard = live.event_lock.lock().await;
            let send_res = if payload.is_null() {
                live.actor.send(&event_type).await
            } else {
                live.actor.send_with_payload(&event_type, payload).await
            };
            if let Err(err) = send_res {
                return Ok(res.json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "error": err.to_string() }),
                ));
            }

            let snap = sync_and_maybe_finalize(state, &live, None).await?;
            Ok(res.json(StatusCode::OK, &enriched_instance_json(&reg, &snap)?))
        }

        ("POST", ["statecharts" | "machines", machine_id, "instances", instance_id, "files"]) => {
            if !catalog.machines.contains_key(*machine_id)
                && state.get_live(machine_id, instance_id).is_none()
            {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            }
            let live_opt = state.get_live(machine_id, instance_id);
            let stored_opt = if live_opt.is_none() {
                state.store.get_instance(machine_id, instance_id)?
            } else {
                None
            };
            if live_opt.is_none() && stored_opt.is_none() {
                return Ok(res.not_found(format!(
                    "instance `{instance_id}` not found for machine `{machine_id}`"
                )));
            }
            if stored_opt.as_ref().is_some_and(|s| s.status.is_terminal())
                || live_opt
                    .as_ref()
                    .is_some_and(|l| l.finalized.load(Ordering::SeqCst))
            {
                return Ok(res.json(
                    StatusCode::CONFLICT,
                    &json!({
                        "error": "cannot upload files to a terminal instance"
                    }),
                ));
            }
            if body_bytes.is_empty() {
                return Ok(res.json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "uploaded file body is empty" }),
                ));
            }

            let raw_name = raw_headers
                .iter()
                .rev()
                .find(|(k, _)| k == "x-filename")
                .map(|(_, v)| percent_decode(v))
                .unwrap_or_else(|| "upload.bin".to_owned());
            let raw_ct = raw_headers
                .iter()
                .rev()
                .find(|(k, _)| k == "content-type")
                .map(|(_, v)| v.as_str());

            let blob_ref = match state
                .blob_store
                .put(machine_id, instance_id, &raw_name, raw_ct, &body_bytes)
                .await
            {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("blob put failed for `{machine_id}/{instance_id}`: {err:#}");
                    return Ok(res.json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &json!({ "error": "failed storing uploaded file" }),
                    ));
                }
            };

            Ok(res.json(StatusCode::CREATED, &serde_json::to_value(&blob_ref)?))
        }

        ("GET", ["statecharts" | "machines", machine_id, "instances", instance_id, "files"]) => {
            if !catalog.machines.contains_key(*machine_id)
                && state.get_live(machine_id, instance_id).is_none()
            {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            }
            let exists = state.get_live(machine_id, instance_id).is_some()
                || state
                    .store
                    .get_instance(machine_id, instance_id)?
                    .is_some();
            if !exists {
                return Ok(res.not_found(format!(
                    "instance `{instance_id}` not found for machine `{machine_id}`"
                )));
            }
            let blobs = match state.blob_store.list(machine_id, instance_id).await {
                Ok(list) => list,
                Err(err) => {
                    eprintln!("blob list failed for `{machine_id}/{instance_id}`: {err:#}");
                    return Ok(res.json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &json!({ "error": "failed listing stored files" }),
                    ));
                }
            };
            Ok(res.json(StatusCode::OK, &serde_json::to_value(&blobs)?))
        }

        (
            "GET",
            ["statecharts" | "machines", machine_id, "instances", instance_id, "files", blob_id],
        ) => {
            if !catalog.machines.contains_key(*machine_id)
                && state.get_live(machine_id, instance_id).is_none()
            {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            }
            let exists = state.get_live(machine_id, instance_id).is_some()
                || state
                    .store
                    .get_instance(machine_id, instance_id)?
                    .is_some();
            if !exists {
                return Ok(res.not_found(format!(
                    "instance `{instance_id}` not found for machine `{machine_id}`"
                )));
            }
            let (meta, bytes) = match state
                .blob_store
                .get(machine_id, instance_id, blob_id)
                .await
            {
                Ok(Some(pair)) => pair,
                Ok(None) => {
                    return Ok(res.not_found(format!(
                        "blob `{blob_id}` not found for `{machine_id}/{instance_id}`"
                    )));
                }
                Err(err) => {
                    eprintln!(
                        "[serve] blob read error for `{machine_id}/{instance_id}/{blob_id}`: {err:#}"
                    );
                    return Ok(res.json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &json!({ "error": "blob integrity or storage error" }),
                    ));
                }
            };
            let disposition = format_content_disposition(&meta.name);
            let etag = format!("\"{}\"", meta.sha256);
            Ok(build_bytes_response(
                StatusCode::OK,
                &meta.mime,
                &[
                    ("Content-Disposition", disposition.as_str()),
                    ("ETag", etag.as_str()),
                    ("X-Content-Type-Options", "nosniff"),
                    ("Content-Security-Policy", "default-src 'none'; sandbox"),
                    ("Cache-Control", "private, no-store"),
                    ("Access-Control-Expose-Headers", "Content-Disposition, ETag"),
                ],
                Bytes::from(bytes),
                res.cors_origin,
                false,
            ))
        }

        ("POST", ["internal", "timers", "tick"]) => {
            #[derive(Default, Deserialize)]
            #[serde(deny_unknown_fields)]
            struct TimerTickBody {
                limit: Option<usize>,
            }
            const DEFAULT_TICK_LIMIT: usize = 100;
            const MAX_TICK_LIMIT: usize = 1_000;

            let body: TimerTickBody = if body_bytes.iter().all(u8::is_ascii_whitespace) {
                TimerTickBody::default()
            } else {
                match serde_json::from_slice::<TimerTickBody>(&body_bytes) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        return Ok(res.json(
                            StatusCode::BAD_REQUEST,
                            &json!({ "error": format!("invalid JSON body: {err}") }),
                        ));
                    }
                }
            };
            let limit = match body.limit {
                Some(0) => {
                    return Ok(res.json(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": "`limit` must be at least 1" }),
                    ));
                }
                Some(n) => n.min(MAX_TICK_LIMIT),
                None => DEFAULT_TICK_LIMIT,
            };
            let now_ms = state
                .clock
                .wall_epoch_ms()
                .unwrap_or_else(|| i64::try_from(now_epoch_ms()).unwrap_or(i64::MAX));
            let machine_ids: Vec<String> = catalog.machines.keys().cloned().collect();
            let mut checked = 0_usize;
            let mut woken = 0_usize;
            let mut failed = 0_usize;
            let mut after_cursor: Option<(i64, String, String)> = None;
            while checked < limit {
                let batch_lim = limit - checked;
                let after_ref = after_cursor
                    .as_ref()
                    .map(|(d, m, id)| (*d, m.as_str(), id.as_str()));
                let due = state
                    .store
                    .list_due_instances_for_machines(now_ms, &machine_ids, after_ref, batch_lim)?;
                if due.is_empty() {
                    break;
                }
                let batch_len = due.len();
                for (machine_id, instance_id, due_ms) in due {
                    checked += 1;
                    after_cursor = Some((due_ms, machine_id.clone(), instance_id.clone()));
                    let Some(reg) = catalog.machines.get(&machine_id).cloned() else {
                        continue;
                    };
                    match wake_instance(state, &reg, &machine_id, &instance_id).await {
                        Ok(WakeOutcome::Checked { woke: true, .. }) => woken += 1,
                        Ok(_) => {}
                        Err(err) => {
                            failed += 1;
                            eprintln!(
                                "WARN /internal/timers/tick failed waking `{machine_id}/{instance_id}`: {err:#}"
                            );
                        }
                    }
                }
                if batch_len < batch_lim {
                    break;
                }
            }
            let next_wake_at_epoch_ms = state.store.earliest_next_wake_at_epoch_ms()?;
            Ok(res.json(
                StatusCode::OK,
                &json!({
                    "checked": checked,
                    "woken": woken,
                    "failed": failed,
                    "next_wake_at_epoch_ms": next_wake_at_epoch_ms,
                }),
            ))
        }

        ("POST", ["statecharts" | "machines", machine_id, "instances", instance_id, "wake"]) => {
            let Some(reg) = catalog.machines.get(*machine_id).cloned() else {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            };
            match wake_instance(state, &reg, machine_id, instance_id).await? {
                WakeOutcome::NotFound => Ok(res.not_found(format!(
                    "instance `{instance_id}` not found for machine `{machine_id}`"
                ))),
                WakeOutcome::Terminal(snap) => Ok(res.json(
                    StatusCode::OK,
                    &json!({
                        "woke": false,
                        "status": snap.status.as_str(),
                        "next_wake_at_epoch_ms": Value::Null,
                    }),
                )),
                WakeOutcome::Checked { woke, instance } => {
                    let next_wake = instance.next_wake_at_epoch_ms;
                    Ok(res.json(
                        StatusCode::OK,
                        &json!({
                            "woke": woke,
                            "status": instance.status.as_str(),
                            "instance": enriched_instance_json(&reg, &instance)?,
                            "next_wake_at_epoch_ms": next_wake,
                        }),
                    ))
                }
            }
        }

        ("DELETE", ["statecharts" | "machines", machine_id, "instances", instance_id])
        | ("POST", ["statecharts" | "machines", machine_id, "instances", instance_id, "cancel"]) => {
            if !catalog.machines.contains_key(*machine_id)
                && state.get_live(machine_id, instance_id).is_none()
            {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            }
            let purge = method == "DELETE"
                && query_params
                    .get("purge")
                    .is_some_and(|v| v == "true" || v == "1");

            if purge {
                if !state.allow_purge {
                    return Ok(res.json(
                        StatusCode::FORBIDDEN,
                        &json!({
                            "error": "instance purge is disabled (start server with --allow-purge)"
                        }),
                    ));
                }
                let _lifecycle_guard = state.create_lock.lock().await;
                if state
                    .get_live(machine_id, instance_id)
                    .is_some_and(|l| !l.finalized.load(Ordering::SeqCst))
                {
                    return Ok(res.json(
                        StatusCode::CONFLICT,
                        &json!({
                            "error": "instance must be in a terminal state (cancelled, completed, or failed) before purging; cancel it first"
                        }),
                    ));
                }
                let Some(existing) = state.store.get_instance(machine_id, instance_id)? else {
                    return Ok(res.not_found(format!(
                        "instance `{instance_id}` not found for machine `{machine_id}`"
                    )));
                };
                match state
                    .store
                    .purge_instance_and_queue_blob_deletes(machine_id, instance_id)?
                {
                    crate::store::PurgeOutcome::NotFound => {
                        return Ok(res.not_found(format!(
                            "instance `{instance_id}` not found for machine `{machine_id}`"
                        )));
                    }
                    crate::store::PurgeOutcome::NotTerminal => {
                        return Ok(res.json(
                            StatusCode::CONFLICT,
                            &json!({
                                "error": "instance must be in a terminal state (cancelled, completed, or failed) before purging; cancel it first"
                            }),
                        ));
                    }
                    crate::store::PurgeOutcome::Purged(_) => {}
                }
                let _ = state.remove_live(machine_id, instance_id);
                cancel_all_timers(state, machine_id, instance_id, Some(&existing));
                drop(_lifecycle_guard);
                state.timer_scheduler.flush().await;
                if let Err(err) = state.blob_store.drain_pending_deletes().await {
                    eprintln!("[serve] post-purge pending_blob_deletes drain failed: {err:#}");
                }
                state.notify_instance_waiters(machine_id, instance_id);
                state.global_trace_notify.notify_waiters();
                return Ok(res.json(
                    StatusCode::OK,
                    &json!({
                        "deleted": true,
                        "machine": machine_id,
                        "id": instance_id,
                    }),
                ));
            }

            let _lifecycle_guard = state.create_lock.lock().await;
            if let Some(live) = state.get_live(machine_id, instance_id) {
                let _ev_guard = live.event_lock.lock().await;
                live.finalized.store(true, Ordering::SeqCst);
                let cancelled_snap = {
                    let _p_guard = live.persist_lock.lock().await;
                    if let Some(existing) = state.store.get_instance(machine_id, instance_id)?
                        && existing.status.is_terminal()
                    {
                        existing
                    } else {
                        let mut snap = live
                            .capture_snapshot(Some(InstanceStatus::Cancelled))
                            .await;
                        cancel_all_timers(state, machine_id, instance_id, Some(&snap));
                        snap.status = InstanceStatus::Cancelled;
                        snap.done = false;
                        snap.next_wake_at_epoch_ms = None;
                        state.store.upsert_instance(&snap)?;
                        snap
                    }
                };
                let _ = state.remove_live(machine_id, instance_id);
                drop(_lifecycle_guard);
                live.actor.stop().await;
                live.actor.trace_hub().close();
                state.timer_scheduler.flush().await;
                state.notify_instance_waiters(machine_id, instance_id);
                state.global_trace_notify.notify_waiters();
                return Ok(res.json(StatusCode::OK, &serde_json::to_value(&cancelled_snap)?));
            }

            let Some(mut existing) = state.store.get_instance(machine_id, instance_id)? else {
                return Ok(res.not_found(format!(
                    "instance `{instance_id}` not found for machine `{machine_id}`"
                )));
            };

            if !existing.status.is_terminal() {
                cancel_all_timers(state, machine_id, instance_id, Some(&existing));
                existing.status = InstanceStatus::Cancelled;
                existing.done = false;
                existing.next_wake_at_epoch_ms = None;
                existing.updated_at_ms = now_epoch_ms();
                state.store.upsert_instance(&existing)?;
                state.notify_instance_waiters(machine_id, instance_id);
                state.global_trace_notify.notify_waiters();
            }
            drop(_lifecycle_guard);
            state.timer_scheduler.flush().await;
            Ok(res.json(StatusCode::OK, &serde_json::to_value(&existing)?))
        }

        ("GET", ["statecharts" | "machines", machine_id, "instances", instance_id, "trace"]) => {
            if !catalog.machines.contains_key(*machine_id)
                && state.get_live(machine_id, instance_id).is_none()
            {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            }
            if state
                .store
                .get_instance(machine_id, instance_id)?
                .is_none()
            {
                return Ok(res.not_found(format!(
                    "instance `{instance_id}` not found for machine `{machine_id}`"
                )));
            }

            let wants_jsonl = query_params.get("format").is_some_and(|v| v == "jsonl")
                || accept_header.contains("application/x-ndjson");
            let after_seq = match query_params.get("after") {
                Some(raw) => match raw.parse::<u64>() {
                    Ok(seq) => seq,
                    Err(_) => {
                        return Ok(res.json(
                            StatusCode::BAD_REQUEST,
                            &json!({
                                "error": format!(
                                    "invalid `after` query parameter `{raw}`: expected a non-negative integer"
                                )
                            }),
                        ));
                    }
                },
                None if last_event_id_invalid => {
                    return Ok(res.json(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": "invalid `Last-Event-ID` header: expected non-negative integer" }),
                    ));
                }
                None => last_event_id.unwrap_or(0),
            };
            let follow = query_params
                .get("follow")
                .map(|v| v != "false" && v != "0")
                .unwrap_or(true);

            stream_instance_trace(
                state,
                machine_id,
                instance_id,
                after_seq,
                wants_jsonl,
                follow,
                res.cors_origin,
            )
            .await
        }

        ("GET", ["statecharts" | "machines", machine_id, "instances", instance_id, "usage"]) => {
            if !catalog.machines.contains_key(*machine_id)
                && state.get_live(machine_id, instance_id).is_none()
            {
                return Ok(res.not_found(format!("machine `{machine_id}` is not registered")));
            }
            if state
                .store
                .get_instance(machine_id, instance_id)?
                .is_none()
            {
                return Ok(res.not_found(format!(
                    "instance `{instance_id}` not found for machine `{machine_id}`"
                )));
            }
            let report = if let Some(live) = state.get_live(machine_id, instance_id) {
                live.actor.usage_report()
            } else {
                state.store.load_instance_usage(machine_id, instance_id)?
            };
            Ok(res.json(StatusCode::OK, &serde_json::to_value(&report)?))
        }

        _ => Ok(res.not_found(format!("route `{method} {raw_path}` not found"))),
    }
}

enum WakeOutcome {
    NotFound,
    Terminal(Box<InstanceSnapshot>),
    Checked {
        woke: bool,
        instance: Box<InstanceSnapshot>,
    },
}

fn collect_wall_timers_raw(snap: &InstanceSnapshot) -> HashMap<String, i64> {
    let mut out = HashMap::new();
    for pt in &snap.pending_timers {
        if let TimerDeadline::WallEpochMs { due_at_epoch_ms } = pt.deadline {
            out.insert(
                format!("after:{}:{}", pt.owner_state, pt.after_index),
                due_at_epoch_ms,
            );
        }
    }
    let mut unnamed_counts: HashMap<(&str, i64), usize> = HashMap::new();
    for pr in &snap.pending_raises {
        if let TimerDeadline::WallEpochMs { due_at_epoch_ms } = pr.deadline {
            let id = match &pr.send_id {
                Some(sid) => format!("raise:{sid}"),
                None => {
                    let count = unnamed_counts
                        .entry((pr.event.as_str(), due_at_epoch_ms))
                        .or_insert(0);
                    let ord = *count;
                    *count += 1;
                    format!("raise:{}:{due_at_epoch_ms}:{ord}", pr.event)
                }
            };
            out.insert(id, due_at_epoch_ms);
        }
    }
    out
}

fn collect_wall_timers(snap: &InstanceSnapshot) -> HashMap<String, i64> {
    if snap.status.is_terminal() {
        return HashMap::new();
    }
    collect_wall_timers_raw(snap)
}

fn sync_timer_scheduler(server: &ServerState, snap: &InstanceSnapshot) {
    let desired = collect_wall_timers(snap);
    let key = (snap.machine.clone(), snap.id.clone());
    let (to_cancel, to_schedule) = {
        let mut map = server
            .scheduled_timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = map.get(&key).cloned().unwrap_or_default();
        let mut cancels = Vec::new();
        for timer_id in prev.keys() {
            if !desired.contains_key(timer_id) {
                cancels.push(timer_id.clone());
            }
        }
        let mut schedules = Vec::new();
        for (timer_id, &due_ms) in &desired {
            if prev.get(timer_id) != Some(&due_ms) {
                schedules.push((timer_id.clone(), due_ms));
            }
        }
        if desired.is_empty() {
            map.remove(&key);
        } else {
            map.insert(key, desired);
        }
        (cancels, schedules)
    };
    for timer_id in to_cancel {
        server
            .timer_scheduler
            .cancel(&snap.machine, &snap.id, &timer_id);
    }
    for (timer_id, due_ms) in to_schedule {
        server
            .timer_scheduler
            .schedule(&snap.machine, &snap.id, &timer_id, due_ms);
    }
}

fn cancel_all_timers(
    server: &ServerState,
    machine_id: &str,
    instance_id: &str,
    fallback_snap: Option<&InstanceSnapshot>,
) {
    let key = (machine_id.to_owned(), instance_id.to_owned());
    let mut ids: Vec<String> = {
        let mut map = server
            .scheduled_timers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(&key)
            .map(|m| m.into_keys().collect())
            .unwrap_or_default()
    };
    if let Some(snap) = fallback_snap {
        for id in collect_wall_timers_raw(snap).into_keys() {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    for timer_id in ids {
        server
            .timer_scheduler
            .cancel(machine_id, instance_id, &timer_id);
    }
}

async fn wake_instance(
    state: &Arc<ServerState>,
    reg: &Arc<RegisteredMachine>,
    machine_id: &str,
    instance_id: &str,
) -> anyhow::Result<WakeOutcome> {
    let before = state.store.get_instance(machine_id, instance_id)?;
    if let Some(ref saved) = before
        && saved.status.is_terminal()
    {
        return Ok(WakeOutcome::Terminal(Box::new(saved.clone())));
    }
    if before.is_none() && state.get_live(machine_id, instance_id).is_none() {
        return Ok(WakeOutcome::NotFound);
    }

    let live = match ensure_live_instance(state, reg, machine_id, instance_id).await? {
        EnsureLiveResult::Live(l) => l,
        EnsureLiveResult::Terminal(after) => {
            return Ok(WakeOutcome::Terminal(after));
        }
        EnsureLiveResult::NotFound => return Ok(WakeOutcome::NotFound),
    };

    let _ev_guard = live.event_lock.lock().await;
    let fired = live.actor.fire_due_timers().await.unwrap_or(0);
    let after = sync_and_maybe_finalize(state, &live, None).await?;
    Ok(WakeOutcome::Checked {
        woke: fired > 0,
        instance: Box::new(after),
    })
}

enum EnsureLiveResult {
    Live(Arc<LiveInstance>),
    Terminal(Box<InstanceSnapshot>),
    NotFound,
}

async fn ensure_live_instance(
    state: &Arc<ServerState>,
    reg: &Arc<RegisteredMachine>,
    machine_id: &str,
    instance_id: &str,
) -> anyhow::Result<EnsureLiveResult> {
    if let Some(live) = state.get_live(machine_id, instance_id)
        && !live.finalized.load(Ordering::SeqCst)
    {
        return Ok(EnsureLiveResult::Live(live));
    }

    let _create_guard = state.create_lock.lock().await;
    if let Some(live) = state.get_live(machine_id, instance_id)
        && !live.finalized.load(Ordering::SeqCst)
    {
        return Ok(EnsureLiveResult::Live(live));
    }

    let Some(saved) = state.store.get_instance(machine_id, instance_id)? else {
        return Ok(EnsureLiveResult::NotFound);
    };
    if saved.status.is_terminal() {
        return Ok(EnsureLiveResult::Terminal(Box::new(saved)));
    }

    // Rehydrate on demand if `saved` is `active` or `waiting` in SQLite without a live actor.
    let snap = spawn_or_rehydrate_instance(
        state,
        reg,
        instance_id.to_owned(),
        None,
        Some(&saved),
    )
    .await?;
    if snap.status.is_terminal() {
        return Ok(EnsureLiveResult::Terminal(Box::new(snap)));
    }
    match state.get_live(machine_id, instance_id) {
        Some(live) => Ok(EnsureLiveResult::Live(live)),
        None => Ok(EnsureLiveResult::Terminal(Box::new(snap))),
    }
}

/// Embedded code-split Web Studio assets built from `ui/` (`npm run build`).
#[derive(rust_embed::RustEmbed)]
#[folder = "ui_dist/"]
struct EmbeddedUiAssets;

async fn serve_web_ui(sub_path: &str, cors_origin: Option<&str>) -> Response<ServeBody> {
    let rel = sub_path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };

    if let Ok(ui_dir) = std::env::var("STARNESS_UI_DIR")
        && !ui_dir.trim().is_empty()
        && !rel.contains("..")
    {
        let candidate = std::path::Path::new(ui_dir.trim()).join(rel);
        let target = if candidate.is_file() {
            candidate
        } else {
            std::path::Path::new(ui_dir.trim()).join("index.html")
        };
        if let Ok(bytes) = tokio::fs::read(&target).await {
            let ct = guess_content_type(&target);
            return build_bytes_response(
                StatusCode::OK,
                ct,
                &[],
                Bytes::from(bytes),
                cors_origin,
                false,
            );
        }
    }

    if !rel.contains("..")
        && let Some(file) = EmbeddedUiAssets::get(rel)
    {
        let ct = guess_content_type(std::path::Path::new(rel));
        return build_bytes_response(
            StatusCode::OK,
            ct,
            &[],
            Bytes::copy_from_slice(file.data.as_ref()),
            cors_origin,
            false,
        );
    }

    if let Some(index) = EmbeddedUiAssets::get("index.html") {
        return build_bytes_response(
            StatusCode::OK,
            "text/html; charset=utf-8",
            &[],
            Bytes::copy_from_slice(index.data.as_ref()),
            cors_origin,
            false,
        );
    }

    build_text_response(
        StatusCode::NOT_FOUND,
        "text/plain; charset=utf-8",
        &[],
        "Embedded Web Studio assets not found (run `cd ui && npm run build`).",
        cors_origin,
        false,
    )
}

fn guess_content_type(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|s| s.to_str()).unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "json" => "application/json; charset=utf-8",
        "png" => "image/png",
        "ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

fn is_loopback_host_header(raw_host: &str) -> bool {
    let host = raw_host.trim();
    let host_only = if let Some(rest) = host.strip_prefix('[') {
        match rest.split_once(']') {
            Some((ipv6, port_part)) if port_part.is_empty() || port_part.starts_with(':') => ipv6,
            _ => return false,
        }
    } else if let Some((h, port)) = host.rsplit_once(':') {
        if port.parse::<u16>().is_ok() {
            h
        } else {
            host
        }
    } else {
        host
    };
    host_only.eq_ignore_ascii_case("localhost")
        || host_only
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn resolve_cors_origin<'a>(
    allowed_origins: &'a [String],
    raw_headers: &'a [(String, String)],
) -> Option<&'a str> {
    if allowed_origins.is_empty() {
        return None;
    }
    if allowed_origins.iter().any(|a| a == "*") {
        return Some("*");
    }
    let request_origin = raw_headers
        .iter()
        .rev()
        .find(|(k, _)| k == "origin")
        .map(|(_, v)| v.as_str());
    if let Some(origin) = request_origin
        && allowed_origins.iter().any(|a| a == origin)
    {
        return Some(origin);
    }
    None
}

fn apply_cors_headers(
    mut builder: http::response::Builder,
    origin: &str,
) -> http::response::Builder {
    builder = builder.header(http::header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    if origin != "*" {
        builder = builder.header(http::header::VARY, "Origin");
    }
    builder
}

fn classify_auth_route<'a>(
    method: &str,
    seg_refs: &[&'a str],
    query_params: &HashMap<String, String>,
) -> Option<(AuthAction, Option<&'a str>, Option<&'a str>)> {
    match (method, seg_refs) {
        ("GET", [] | ["health"] | ["ui"] | ["ui", ..]) => None,
        ("POST", ["reload"]) => Some((AuthAction::Reload, None, None)),
        (_, ["mcp"]) => Some((AuthAction::Mcp, None, None)),
        (_, ["statecharts" | "machines", m, "mcp"]) => Some((AuthAction::Mcp, Some(m), None)),
        ("POST", ["statecharts" | "machines", m, "instances", id, "files"]) => {
            Some((AuthAction::UploadBlob, Some(m), Some(id)))
        }
        ("GET", ["statecharts" | "machines", m, "instances", id, "files", _]) => {
            Some((AuthAction::DownloadBlob, Some(m), Some(id)))
        }
        (
            "POST",
            ["statecharts" | "machines", m, "instances", id, "events" | "event"]
            | ["statecharts" | "machines", m, "instances", id, "events", _],
        ) => Some((AuthAction::DispatchEvent, Some(m), Some(id))),
        ("POST", ["statecharts" | "machines", m, "instances"]) => {
            Some((AuthAction::DispatchEvent, Some(m), None))
        }
        ("DELETE", ["statecharts" | "machines", m, "instances", id]) => {
            let purge = query_params
                .get("purge")
                .is_some_and(|v| v == "true" || v == "1");
            let action = if purge {
                AuthAction::PurgeInstance
            } else {
                AuthAction::CancelInstance
            };
            Some((action, Some(m), Some(id)))
        }
        ("POST", ["statecharts" | "machines", m, "instances", id, "cancel"]) => {
            Some((AuthAction::CancelInstance, Some(m), Some(id)))
        }
        ("POST", ["internal", "timers", "tick"]) => {
            Some((AuthAction::InternalTimerTick, None, None))
        }
        ("POST", ["statecharts" | "machines", m, "instances", id, "wake"]) => {
            Some((AuthAction::InternalTimerTick, Some(m), Some(id)))
        }
        ("GET", ["statecharts" | "machines", m, "instances", id, ..]) => {
            Some((AuthAction::Read, Some(m), Some(id)))
        }
        ("GET", ["statecharts" | "machines", m, ..]) => Some((AuthAction::Read, Some(m), None)),
        _ => Some((AuthAction::Read, None, None)),
    }
}

struct HttpResponder<'a> {
    cors_origin: Option<&'a str>,
}

impl HttpResponder<'_> {
    fn json(&self, status: StatusCode, body: &Value) -> Response<ServeBody> {
        build_json_response(status, body, &[], self.cors_origin, false)
    }

    fn text(&self, status: StatusCode, content_type: &str, body: &str) -> Response<ServeBody> {
        build_text_response(status, content_type, &[], body, self.cors_origin, false)
    }

    fn not_found(&self, msg: String) -> Response<ServeBody> {
        build_json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": msg }),
            &[],
            self.cors_origin,
            false,
        )
    }
}

fn full_body(bytes: Bytes) -> ServeBody {
    Full::new(bytes)
        .map_err(|never: Infallible| match never {})
        .boxed()
}

async fn drain_small_rejected_body(
    incoming: Incoming,
    content_length: Option<usize>,
    has_unread_body: bool,
) -> bool {
    const MAX_DRAIN_BYTES: usize = 16 * 1024;
    if let Some(len) = content_length
        && len > 0
        && len <= MAX_DRAIN_BYTES
        && tokio::time::timeout(
            Duration::from_millis(25),
            Limited::new(incoming, MAX_DRAIN_BYTES).collect(),
        )
        .await
        .is_ok_and(|res| res.is_ok())
    {
        return false;
    }
    has_unread_body
}

fn build_bytes_response(
    status: StatusCode,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: Bytes,
    cors_origin: Option<&str>,
    close_connection: bool,
) -> Response<ServeBody> {
    let mut builder = Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, content_type)
        .header(http::header::CONTENT_LENGTH, body.len());
    for (name, val) in extra_headers {
        builder = builder.header(*name, *val);
    }
    if let Some(origin) = cors_origin {
        builder = apply_cors_headers(builder, origin);
    }
    if close_connection {
        builder = builder.header(http::header::CONNECTION, "close");
    }
    builder
        .body(full_body(body))
        .expect("valid HTTP response")
}

fn build_text_response(
    status: StatusCode,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
    cors_origin: Option<&str>,
    close_connection: bool,
) -> Response<ServeBody> {
    build_bytes_response(
        status,
        content_type,
        extra_headers,
        Bytes::copy_from_slice(body.as_bytes()),
        cors_origin,
        close_connection,
    )
}

fn build_json_response(
    status: StatusCode,
    body: &Value,
    extra_headers: &[(&str, &str)],
    cors_origin: Option<&str>,
    close_connection: bool,
) -> Response<ServeBody> {
    let serialized = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    build_bytes_response(
        status,
        "application/json; charset=utf-8",
        extra_headers,
        Bytes::from(serialized),
        cors_origin,
        close_connection,
    )
}

fn format_content_disposition(filename: &str) -> String {
    let clean = sanitize_upload_filename(filename);
    let ascii_fallback: String = clean
        .chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() {
                c
            } else {
                '_'
            }
        })
        .collect();
    let safe_ascii = ascii_fallback
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    if clean.is_ascii() {
        format!("attachment; filename=\"{safe_ascii}\"")
    } else {
        let mut encoded = String::with_capacity(clean.len() * 2);
        for b in clean.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                encoded.push(b as char);
            } else {
                encoded.push_str(&format!("%{b:02X}"));
            }
        }
        format!("attachment; filename=\"{safe_ascii}\"; filename*=UTF-8''{encoded}")
    }
}

/// Enriches an [`InstanceSnapshot`] JSON object with active `allowed_events`, typed
/// `accepted_events` (including JSON payload schemas), `has_ui_view`, and resolved `ui` spec.
fn enriched_instance_json(
    reg: &RegisteredMachine,
    snap: &InstanceSnapshot,
) -> anyhow::Result<Value> {
    let mut val = serde_json::to_value(snap)?;
    if let Some(obj) = val.as_object_mut() {
        let (allowed_events, active_ui) = if snap.status.is_terminal() {
            (Vec::new(), None)
        } else {
            let events = reg
                .chart
                .ir
                .allowed_events_for_active_states(&snap.active_states);
            let ui = reg
                .ui_sheet
                .as_ref()
                .and_then(|sheet| {
                    sheet.resolve_for_active_states(&reg.chart.ir, &snap.active_states, &snap.context)
                });
            (events, ui)
        };
        let accepted_events: Vec<Value> = allowed_events
            .iter()
            .map(|ev_name| {
                let ev_def = reg.chart.ir.schema.events.get(ev_name);
                let mut entry = serde_json::Map::new();
                entry.insert("name".to_owned(), json!(ev_name));
                if let Some(schema) = ev_def
                    .and_then(|d| d.payload_schema.as_ref())
                    .map(|p| &p.json_schema)
                {
                    entry.insert("payload_schema".to_owned(), schema.clone());
                }
                if let Some(desc) = ev_def.and_then(|d| d.description.as_deref()) {
                    entry.insert("description".to_owned(), json!(desc));
                }
                Value::Object(entry)
            })
            .collect();
        let mut active_state_descriptions = serde_json::Map::new();
        for sid in &snap.active_states {
            if let Some(desc) = starness_ir::find_state_by_id(&reg.chart.ir.states, sid)
                .and_then(|node| node.description.as_deref())
            {
                active_state_descriptions.insert(sid.clone(), json!(desc));
            }
        }
        obj.insert("allowed_events".to_owned(), json!(allowed_events));
        obj.insert("accepted_events".to_owned(), json!(accepted_events));
        obj.insert(
            "active_state_descriptions".to_owned(),
            Value::Object(active_state_descriptions),
        );
        obj.insert("has_ui_view".to_owned(), json!(active_ui.is_some()));
        obj.insert("ui".to_owned(), active_ui.unwrap_or(Value::Null));
    }
    Ok(val)
}

fn collect_states_with_ui(
    states: &indexmap::IndexMap<StateId, starness_ir::StateNodeDef>,
    ui_sheet: Option<&UiViewSheet>,
    out: &mut Vec<String>,
) {
    let Some(sheet) = ui_sheet else {
        return;
    };
    for (sid, node) in states {
        let has_direct = sheet.views.contains_key(sid);
        let has_tag = node.tags.iter().any(|t| sheet.tag_views.contains_key(t));
        if has_direct || has_tag {
            out.push(sid.as_str().to_owned());
        }
        if let Some(kids) = node.children() {
            collect_states_with_ui(kids, ui_sheet, out);
        }
    }
}

#[derive(Debug, Serialize)]
struct MachineSecretStatus {
    name: String,
    optional: bool,
    configured: bool,
}

fn collect_machine_secret_statuses(reg: &RegisteredMachine) -> Vec<MachineSecretStatus> {
    let inspection = starness_starlark::inspect_compiled_chart(&reg.chart);
    let gateway_configured = crate::builtins::secrets::is_ai_gateway_configured();
    let machine_id = reg.chart.ir.id.as_str();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for req in &inspection.secrets {
        if !seen.insert(req.name.clone()) {
            continue;
        }
        let configured = if req.implicit
            && gateway_configured
            && req.source == starness_ir::SecretSource::Env
        {
            true
        } else {
            matches!(
                crate::builtins::secrets::check_secret_availability(
                    req.source,
                    &req.name,
                    &req.service,
                    Some(machine_id),
                ),
                crate::builtins::secrets::SecretAvailability::Available { .. }
            )
        };
        out.push(MachineSecretStatus {
            name: req.name.clone(),
            optional: req.optional,
            configured,
        });
    }
    out
}

fn prefers_agent_markdown(headers: &hyper::HeaderMap) -> bool {
    let Some(accept) = headers
        .get(hyper::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let lower = accept.to_ascii_lowercase();
    (lower.contains("text/markdown") || lower.contains("text/plain"))
        && !lower.contains("text/html")
        && !lower.contains("application/json")
}

fn render_machine_agent_markdown(machine_id: &str, summary: &Value) -> String {
    let desc = summary
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("Durable Starness statechart");
    let input_schema = summary
        .get("input_schema")
        .map(|s| serde_json::to_string_pretty(s).unwrap_or_default())
        .unwrap_or_else(|| "{}".to_owned());
    format!(
        "# Starness Workflow: `{machine_id}`\n\n\
         You are interacting with a Starness durable statechart ({desc}).\n\
         Starness exposes typed states, SSE traces, and strict JSON event schemas over HTTP.\n\n\
         - **Start a run**: `POST /statecharts/{machine_id}/instances`\n\
         - **List runs**: `GET /statecharts/{machine_id}/instances`\n\
         - **Diagram IR**: `GET /statecharts/{machine_id}/diagram?format=graph`\n\
         - **Docs**: https://starness.dev/llms.txt\n\n\
         ## Launch Input Schema\n\n```json\n{input_schema}\n```\n"
    )
}

fn render_instance_agent_markdown(machine_id: &str, instance_id: &str, enriched: &Value) -> String {
    let status = enriched
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let active = enriched
        .get("active_states")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    let accepted = enriched
        .get("accepted_events")
        .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
        .unwrap_or_else(|| "[]".to_owned());
    format!(
        "# Starness Run: `{machine_id}` / `{instance_id}`\n\n\
         You are interacting with a Starness durable statechart instance.\n\
         Starness exposes typed states, SSE traces, and strict JSON event schemas over HTTP.\n\n\
         - **Status**: `{status}` in `{active}`\n\
         - **Inspect JSON**: `GET /statecharts/{machine_id}/instances/{instance_id}`\n\
         - **Dispatch event**: `POST /statecharts/{machine_id}/instances/{instance_id}/events` with `{{\"type\": \"<EVENT>\", ...}}`\n\
         - **Live SSE trace**: `GET /statecharts/{machine_id}/instances/{instance_id}/trace`\n\
         - **Docs**: https://starness.dev/llms.txt\n\n\
         ## Accepted Events\n\n```json\n{accepted}\n```\n"
    )
}

#[derive(Debug, Serialize)]
struct MachineSummary<'a> {
    id: &'a str,
    description: Option<&'a str>,
    initial: &'a str,
    completable: bool,
    default_context: &'a Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_schema: Option<&'a Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context_schema: Option<&'a Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    secrets: Vec<MachineSecretStatus>,
    instance_counts: &'a HashMap<String, usize>,
    states_with_ui: Vec<String>,
    initial_ui: Option<Value>,
    initial_allowed_events: Vec<String>,
}

fn machine_summary_json(
    reg: &RegisteredMachine,
    counts: &HashMap<String, usize>,
) -> Value {
    let mut states_with_ui = Vec::new();
    collect_states_with_ui(&reg.chart.ir.states, reg.ui_sheet.as_ref(), &mut states_with_ui);
    let initial_active = vec![reg.chart.ir.initial.as_str().to_owned()];
    let initial_ui = reg.ui_sheet.as_ref().and_then(|sheet| {
        sheet.resolve_for_active_states(&reg.chart.ir, &initial_active, &reg.chart.ir.context)
    });
    let initial_allowed_events = reg
        .chart
        .ir
        .allowed_events_for_active_states(&initial_active);
    let summary = MachineSummary {
        id: &reg.chart.ir.id,
        description: reg.chart.ir.description.as_deref(),
        initial: reg.chart.ir.initial.as_str(),
        completable: reg.completable,
        default_context: &reg.chart.ir.context,
        input_schema: reg
            .chart
            .ir
            .schema
            .input
            .as_ref()
            .map(|i| &i.json_schema),
        context_schema: reg
            .chart
            .ir
            .schema
            .context
            .as_ref()
            .map(|c| &c.json_schema),
        secrets: collect_machine_secret_statuses(reg),
        instance_counts: counts,
        states_with_ui,
        initial_ui,
        initial_allowed_events,
    };
    serde_json::to_value(summary).unwrap_or(Value::Null)
}

fn validate_event_payload_schema(schema: &Value, payload: &Value) -> Result<(), String> {
    let Some(schema_obj) = schema.as_object() else {
        return Ok(());
    };
    let payload_obj = match payload {
        Value::Object(map) => map,
        Value::Null => {
            let req = schema_obj
                .get("required")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
                .unwrap_or_default();
            if req.is_empty() {
                return Ok(());
            }
            return Err(format!("missing required field(s): {}", req.join(", ")));
        }
        _ => return Err("payload must be a JSON object".to_owned()),
    };
    if let Some(req) = schema_obj.get("required").and_then(Value::as_array) {
        let missing: Vec<&str> = req
            .iter()
            .filter_map(Value::as_str)
            .filter(|k| !payload_obj.contains_key(*k) || payload_obj[*k].is_null())
            .collect();
        if !missing.is_empty() {
            return Err(format!("missing required field(s): {}", missing.join(", ")));
        }
    }
    if let Some(props) = schema_obj.get("properties").and_then(Value::as_object) {
        for (field, val) in payload_obj {
            if let Some(prop_schema) = props.get(field).and_then(Value::as_object) {
                if let Some(enum_vals) = prop_schema.get("enum").and_then(Value::as_array)
                    && !enum_vals.contains(val)
                {
                    return Err(format!("field `{field}` must be one of {enum_vals:?}"));
                }
                if let Some(ty) = prop_schema.get("type") {
                    let allowed: Vec<&str> = match ty {
                        Value::String(s) => vec![s.as_str()],
                        Value::Array(arr) => arr.iter().filter_map(Value::as_str).collect(),
                        _ => Vec::new(),
                    };
                    if !allowed.is_empty() {
                        let ok = allowed.iter().any(|t| match *t {
                            "null" => val.is_null(),
                            "boolean" => val.is_boolean(),
                            "integer" => val.is_i64() || val.is_u64(),
                            "number" => val.is_number(),
                            "string" => val.is_string(),
                            "array" => val.is_array(),
                            "object" => val.is_object(),
                            _ => true,
                        });
                        if !ok {
                            return Err(format!(
                                "field `{field}` has invalid type (expected {})",
                                allowed.join(" | ")
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn parse_http_event(path_event: Option<&str>, body: &[u8]) -> anyhow::Result<(String, Value)> {
    let body_str = std::str::from_utf8(body)
        .context("request body must be valid UTF-8")?
        .trim();

    if let Some(ev_from_path) = path_event {
        let ev_name = ev_from_path.trim();
        if ev_name.is_empty() {
            bail!("event name in URL path must not be empty");
        }
        if body_str.is_empty() {
            return Ok((ev_name.to_owned(), Value::Null));
        }
        let parsed: Value = serde_json::from_str(body_str)
            .context("invalid JSON payload in POST .../events/<event>")?;
        return Ok((ev_name.to_owned(), parsed));
    }

    if body_str.is_empty() {
        bail!("POST .../events requires a JSON object `{{\"type\": \"...\"}}` or plain event name");
    }

    if body_str.starts_with('{') {
        let mut val: Value =
            serde_json::from_str(body_str).context("invalid JSON event object")?;
        let obj = val
            .as_object_mut()
            .ok_or_else(|| anyhow::anyhow!("event JSON must be an object"))?;
        let ty = obj
            .remove("type")
            .and_then(|v| v.as_str().map(str::to_owned))
            .ok_or_else(|| anyhow::anyhow!("event JSON object must include string field `type`"))?;
        let payload = if obj.is_empty() {
            Value::Null
        } else if obj.len() == 1 && obj.contains_key("payload") {
            obj.remove("payload").unwrap_or(Value::Null)
        } else {
            Value::Object(std::mem::take(obj))
        };
        Ok((ty, payload))
    } else {
        Ok((body_str.to_owned(), Value::Null))
    }
}

fn format_trace_frame(id: u64, json_line: &str, as_jsonl: bool) -> String {
    if as_jsonl {
        format!("{json_line}\n")
    } else {
        format!("id: {id}\ndata: {json_line}\n\n")
    }
}

fn trace_content_type(as_jsonl: bool) -> &'static str {
    if as_jsonl {
        "application/x-ndjson; charset=utf-8"
    } else {
        "text/event-stream; charset=utf-8"
    }
}

async fn send_instance_trace_batches(
    tx: &mpsc::Sender<Result<Frame<Bytes>, std::io::Error>>,
    state: &Arc<ServerState>,
    machine_id: &str,
    instance_id: &str,
    cursor_seq: &mut u64,
    as_jsonl: bool,
) -> bool {
    loop {
        let Ok(batch) = state
            .store
            .read_instance_traces_after(machine_id, instance_id, *cursor_seq, 256)
        else {
            return false;
        };
        if batch.is_empty() {
            return true;
        }
        for (seq, json_line) in batch {
            let frame = format_trace_frame(seq, &json_line, as_jsonl);
            if tx
                .send(Ok(Frame::data(Bytes::from(frame))))
                .await
                .is_err()
            {
                return false;
            }
            *cursor_seq = seq;
        }
    }
}

async fn stream_instance_trace(
    state: &Arc<ServerState>,
    machine_id: &str,
    instance_id: &str,
    mut cursor_seq: u64,
    as_jsonl: bool,
    follow: bool,
    cors_origin: Option<&str>,
) -> anyhow::Result<Response<ServeBody>> {
    let content_type = trace_content_type(as_jsonl);
    if let Some(live) = state.get_live(machine_id, instance_id)
        && live.finalized.load(Ordering::SeqCst)
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !live.trace_closed.load(Ordering::SeqCst) {
            let notified = live.trace_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if live.trace_closed.load(Ordering::SeqCst) {
                break;
            }
            tokio::select! {
                _ = state.cancel.cancelled() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                _ = notified => {}
            }
        }
    }
    let is_settled_terminal = state
        .get_live(machine_id, instance_id)
        .is_none_or(|l| l.trace_closed.load(Ordering::SeqCst))
        && state
            .store
            .get_instance(machine_id, instance_id)?
            .is_some_and(|snap| snap.status.is_terminal());
    if !follow || is_settled_terminal {
        let mut out = String::new();
        loop {
            let batch =
                state
                    .store
                    .read_instance_traces_after(machine_id, instance_id, cursor_seq, 256)?;
            if batch.is_empty() {
                break;
            }
            for (seq, json_line) in batch {
                out.push_str(&format_trace_frame(seq, &json_line, as_jsonl));
                cursor_seq = seq;
            }
        }
        return Ok(build_bytes_response(
            StatusCode::OK,
            content_type,
            &[("Cache-Control", "no-cache")],
            Bytes::from(out),
            cors_origin,
            follow,
        ));
    }

    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(64);
    let task_state = Arc::clone(state);
    let mid = machine_id.to_owned();
    let iid = instance_id.to_owned();
    tokio::spawn(async move {
        let key = (mid.clone(), iid.clone());
        loop {
            let parked_notify = {
                let mut map = task_state
                    .instance_notifies
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                Arc::clone(map.entry(key.clone()).or_insert_with(|| Arc::new(Notify::new())))
            };
            let parked_notified = parked_notify.notified();
            tokio::pin!(parked_notified);
            parked_notified.as_mut().enable();

            let live_opt = task_state.get_live(&mid, &iid);
            let notify_arc = live_opt.as_ref().map(|l| Arc::clone(&l.trace_notify));
            let mut notified_fut = notify_arc.as_ref().map(|n| Box::pin(n.notified()));
            if let Some(ref mut f) = notified_fut {
                f.as_mut().enable();
            }

            if !send_instance_trace_batches(&tx, &task_state, &mid, &iid, &mut cursor_seq, as_jsonl)
                .await
            {
                break;
            }

            match (live_opt, notified_fut) {
                (Some(live), Some(notified)) => {
                    if live.trace_closed.load(Ordering::SeqCst) {
                        let _ = send_instance_trace_batches(
                            &tx,
                            &task_state,
                            &mid,
                            &iid,
                            &mut cursor_seq,
                            as_jsonl,
                        )
                        .await;
                        break;
                    }
                    tokio::select! {
                        _ = task_state.cancel.cancelled() => break,
                        _ = tx.closed() => break,
                        _ = notified => {}
                        _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                            if !as_jsonl
                                && tx
                                    .send(Ok(Frame::data(Bytes::from_static(b": keepalive\n\n"))))
                                    .await
                                    .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
                _ => {
                    let is_non_terminal = task_state
                        .store
                        .get_instance(&mid, &iid)
                        .ok()
                        .flatten()
                        .is_some_and(|snap| !snap.status.is_terminal());
                    if !is_non_terminal {
                        let _ = send_instance_trace_batches(
                            &tx,
                            &task_state,
                            &mid,
                            &iid,
                            &mut cursor_seq,
                            as_jsonl,
                        )
                        .await;
                        break;
                    }
                    tokio::select! {
                        _ = task_state.cancel.cancelled() => break,
                        _ = tx.closed() => break,
                        _ = parked_notified => {}
                        _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                            if !as_jsonl
                                && tx
                                    .send(Ok(Frame::data(Bytes::from_static(b": keepalive\n\n"))))
                                    .await
                                    .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            }
        }
        let mut map = task_state
            .instance_notifies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map.get(&key).is_some_and(|n| Arc::strong_count(n) == 1) {
            map.remove(&key);
        }
    });

    Ok(build_streaming_response(content_type, cors_origin, rx))
}

fn stream_global_trace(
    state: &Arc<ServerState>,
    mut cursor_rowid: i64,
    as_jsonl: bool,
    follow: bool,
    cors_origin: Option<&str>,
) -> anyhow::Result<Response<ServeBody>> {
    let content_type = trace_content_type(as_jsonl);
    if !follow {
        let mut out = String::new();
        loop {
            let batch = state.store.read_global_traces_after(cursor_rowid, 256)?;
            if batch.is_empty() {
                break;
            }
            for (rowid, _seq, json_line) in batch {
                let sse_id = u64::try_from(rowid).unwrap_or(0);
                out.push_str(&format_trace_frame(sse_id, &json_line, as_jsonl));
                cursor_rowid = rowid;
            }
        }
        return Ok(build_bytes_response(
            StatusCode::OK,
            content_type,
            &[("Cache-Control", "no-cache")],
            Bytes::from(out),
            cors_origin,
            false,
        ));
    }

    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(64);
    let task_state = Arc::clone(state);
    tokio::spawn(async move {
        loop {
            let notified = task_state.global_trace_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            loop {
                let Ok(batch) = task_state.store.read_global_traces_after(cursor_rowid, 256) else {
                    return;
                };
                if batch.is_empty() {
                    break;
                }
                for (rowid, _seq, json_line) in batch {
                    let sse_id = u64::try_from(rowid).unwrap_or(0);
                    let frame = format_trace_frame(sse_id, &json_line, as_jsonl);
                    if tx
                        .send(Ok(Frame::data(Bytes::from(frame))))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    cursor_rowid = rowid;
                }
            }

            tokio::select! {
                _ = task_state.cancel.cancelled() => break,
                _ = tx.closed() => break,
                _ = notified => {}
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                    if !as_jsonl
                        && tx
                            .send(Ok(Frame::data(Bytes::from_static(b": keepalive\n\n"))))
                            .await
                            .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    Ok(build_streaming_response(content_type, cors_origin, rx))
}

fn build_streaming_response(
    content_type: &str,
    cors_origin: Option<&str>,
    rx: mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>,
) -> Response<ServeBody> {
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|frame| (frame, rx))
    });
    let body: ServeBody = StreamBody::new(stream).boxed();
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, content_type)
        .header(http::header::CACHE_CONTROL, "no-cache")
        .header(http::header::CONNECTION, "close");
    if let Some(origin) = cors_origin {
        builder = apply_cors_headers(builder, origin);
    }
    builder.body(body).expect("valid streaming response")
}

fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        match pair.split_once('=') {
            Some((k, v)) => {
                map.insert(percent_decode(k), percent_decode(v));
            }
            None => {
                map.insert(percent_decode(pair), "true".to_owned());
            }
        }
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ============================================================================
// Stateless Streamable HTTP MCP Adapter (`/mcp` & `/machines/:machine/mcp`)
// ============================================================================

struct ServeMcpBackend {
    server: Weak<ServerState>,
    machines: Vec<McpMachineEntry>,
}

impl ServeMcpBackend {
    fn upgrade_server(&self) -> anyhow::Result<Arc<ServerState>> {
        self.server
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("starness serve daemon has shut down"))
    }
}

fn instance_snapshot_to_mcp_view(reg: &RegisteredMachine, snap: InstanceSnapshot) -> McpInstanceView {
    let allowed_events = if snap.status.is_terminal() {
        Vec::new()
    } else {
        reg.chart
            .ir
            .allowed_events_for_active_states(&snap.active_states)
    };
    McpInstanceView {
        machine: snap.machine,
        instance_id: Some(snap.id),
        status: snap.status.as_str().to_owned(),
        done: snap.done,
        active_states: snap.active_states,
        allowed_events,
        context: snap.context,
        output: snap.output,
        error: snap.error,
    }
}

impl McpMachineBackend for ServeMcpBackend {
    fn machines(&self) -> &[McpMachineEntry] {
        &self.machines
    }

    fn start_instance<'a>(
        &'a self,
        machine_id: &'a str,
        requested_id: Option<String>,
        initial_context: Option<Value>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<McpInstanceView>> + Send + 'a>> {
        Box::pin(async move {
            let server = self.upgrade_server()?;
            let reg = server
                .catalog()
                .machines
                .get(machine_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("machine `{machine_id}` is not registered"))?;
            let id = match requested_id {
                Some(explicit) => explicit,
                None => server.generate_instance_id(),
            };
            let ctx_patch = initial_context.as_ref().and_then(Value::as_object);
            let snap = {
                let _create_guard = server.create_lock.lock().await;
                spawn_or_rehydrate_instance(&server, &reg, id.clone(), ctx_patch, None).await?
            };
            if let Some(live) = server.get_live(machine_id, &id) {
                let _ = wait_actor_until_settled(
                    &live.actor,
                    &live.ir,
                    DEFAULT_MCP_SETTLE_TIMEOUT,
                )
                .await;
                let settled = sync_and_maybe_finalize(&server, &live, None).await?;
                return Ok(instance_snapshot_to_mcp_view(&reg, settled));
            }
            Ok(instance_snapshot_to_mcp_view(&reg, snap))
        })
    }

    fn get_state<'a>(
        &'a self,
        machine_id: &'a str,
        instance_id: Option<&'a str>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<McpInstanceView>> + Send + 'a>> {
        Box::pin(async move {
            let server = self.upgrade_server()?;
            let reg = server
                .catalog()
                .machines
                .get(machine_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("machine `{machine_id}` is not registered"))?;
            let Some(inst_id) = instance_id else {
                let ir = &reg.chart.ir;
                let initial_path = format!("{}.{}", ir.id, ir.initial);
                let allowed_events =
                    ir.allowed_events_for_active_states(std::slice::from_ref(&initial_path));
                return Ok(McpInstanceView {
                    machine: ir.id.clone(),
                    instance_id: None,
                    status: "ephemeral".to_owned(),
                    done: false,
                    active_states: vec![initial_path],
                    allowed_events,
                    context: ir.context.clone(),
                    output: Value::Null,
                    error: None,
                });
            };
            if let Some(live) = server.get_live(machine_id, inst_id) {
                let snap = sync_and_maybe_finalize(&server, &live, None).await?;
                return Ok(instance_snapshot_to_mcp_view(&reg, snap));
            }
            let Some(snap) = server.store.get_instance(machine_id, inst_id)? else {
                bail!("instance `{inst_id}` not found for machine `{machine_id}`");
            };
            Ok(instance_snapshot_to_mcp_view(&reg, snap))
        })
    }

    fn dispatch_event<'a>(
        &'a self,
        machine_id: &'a str,
        instance_id: Option<&'a str>,
        event_type: &'a str,
        payload: Value,
        initial_context: Option<Value>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<McpInstanceView>> + Send + 'a>> {
        Box::pin(async move {
            let server = self.upgrade_server()?;
            let reg = server
                .catalog()
                .machines
                .get(machine_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("machine `{machine_id}` is not registered"))?;

            // Stateless / ephemeral execution when `instance_id` is omitted.
            let Some(inst_id) = instance_id else {
                return run_ephemeral_event(
                    &reg.chart,
                    &reg.callbacks,
                    event_type,
                    payload,
                    initial_context,
                    DEFAULT_MCP_SETTLE_TIMEOUT,
                )
                .await;
            };

            let live = match ensure_live_instance(&server, &reg, machine_id, inst_id).await? {
                EnsureLiveResult::Live(l) => l,
                EnsureLiveResult::Terminal(snap) => {
                    bail!(
                        "instance `{inst_id}` is `{}` and no longer accepts events",
                        snap.status.as_str()
                    );
                }
                EnsureLiveResult::NotFound => {
                    let _create_guard = server.create_lock.lock().await;
                    let ctx_patch = initial_context.as_ref().and_then(Value::as_object);
                    let _ = spawn_or_rehydrate_instance(
                        &server,
                        &reg,
                        inst_id.to_owned(),
                        ctx_patch,
                        None,
                    )
                    .await?;
                    match ensure_live_instance(&server, &reg, machine_id, inst_id).await? {
                        EnsureLiveResult::Live(l) => l,
                        EnsureLiveResult::Terminal(snap) => {
                            return Ok(instance_snapshot_to_mcp_view(&reg, *snap));
                        }
                        EnsureLiveResult::NotFound => {
                            bail!("failed to initialize instance `{inst_id}`");
                        }
                    }
                }
            };

            let _ev_guard = live.event_lock.lock().await;
            if payload.is_null() {
                live.actor.send(event_type).await?;
            } else {
                live.actor.send_with_payload(event_type, payload).await?;
            }
            let _ = wait_actor_until_settled(&live.actor, &live.ir, DEFAULT_MCP_SETTLE_TIMEOUT).await;
            let snap = sync_and_maybe_finalize(&server, &live, None).await?;
            Ok(instance_snapshot_to_mcp_view(&reg, snap))
        })
    }
}

async fn handle_mcp_http_request(
    service: &HttpMcpService,
    method: &str,
    raw_target: &str,
    raw_headers: &[(String, String)],
    body_bytes: Bytes,
    cors_origin: Option<&str>,
) -> anyhow::Result<Response<ServeBody>> {
    let http_method = http::Method::from_bytes(method.as_bytes()).unwrap_or(http::Method::POST);
    let mut req_builder = http::Request::builder()
        .method(http_method)
        .uri(raw_target);
    for (k, v) in raw_headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            req_builder = req_builder.header(name, val);
        }
    }
    let http_req = req_builder
        .body(Full::new(body_bytes))
        .context("failed constructing HTTP request for MCP service")?;

    let resp = service.handle(http_req).await;
    let is_sse = resp
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    let (mut parts, body) = resp.into_parts();
    parts.headers.remove(http::header::CONNECTION);
    if is_sse {
        parts.headers.insert(
            http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        );
    }
    if let Some(origin) = cors_origin {
        if let Ok(origin_val) = HeaderValue::from_str(origin) {
            parts
                .headers
                .insert(http::header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_val);
        }
        if origin != "*" {
            parts
                .headers
                .insert(http::header::VARY, HeaderValue::from_static("Origin"));
        }
        parts.headers.insert(
            http::header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("Mcp-Session-Id, Mcp-Protocol-Version"),
        );
    }
    let mapped_body: ServeBody = body
        .map_err(|err| match err {})
        .boxed();
    Ok(Response::from_parts(parts, mapped_body))
}

fn build_registered_machines(
    definitions: Vec<ServeDefinition>,
    default_budget: Option<&starness_ir::BudgetOverride>,
) -> anyhow::Result<IndexMap<String, Arc<RegisteredMachine>>> {
    let mut machines = IndexMap::with_capacity(definitions.len());
    for def in definitions {
        let id = def.chart.ir.id.clone();
        if machines.contains_key(&id) {
            bail!("duplicate machine id `{id}` registered in starness serve");
        }
        if let Some(sheet) = &def.ui_sheet
            && let Err(errs) = sheet.validate_against(&def.chart.ir)
        {
            let joined = errs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n  ");
            bail!("invalid UI view-sheet for machine `{id}`:\n  {joined}");
        }
        let diagram = render_mermaid(&def.chart)
            .with_context(|| format!("failed rendering Mermaid diagram for `{id}`"))?;
        let completable = machine_is_completable(&def.chart.ir);
        let callbacks = match default_budget {
            Some(b) => def.callbacks.with_budget_override(b.clone()),
            None => def.callbacks,
        };
        machines.insert(
            id,
            Arc::new(RegisteredMachine {
                chart: def.chart,
                callbacks,
                ui_sheet: def.ui_sheet,
                diagram,
                completable,
            }),
        );
    }
    Ok(machines)
}

fn build_mcp_endpoints(
    machines: &IndexMap<String, Arc<RegisteredMachine>>,
    server: &Weak<ServerState>,
) -> Arc<McpEndpoints> {
    let mcp_cancel = CancellationToken::new();
    let all_entries: Vec<McpMachineEntry> = machines
        .iter()
        .map(|(id, reg)| McpMachineEntry {
            machine_id: id.clone(),
            chart: reg.chart.clone(),
            diagram: reg.diagram.clone(),
        })
        .collect();
    let root_backend: Arc<dyn McpMachineBackend> = Arc::new(ServeMcpBackend {
        server: Weak::clone(server),
        machines: all_entries.clone(),
    });
    let root_svc = Arc::new(build_stateless_http_mcp_service(
        root_backend,
        mcp_cancel.child_token(),
    ));
    let mut per_machine = HashMap::with_capacity(all_entries.len());
    for entry in all_entries {
        let mid = entry.machine_id.clone();
        let backend: Arc<dyn McpMachineBackend> = Arc::new(ServeMcpBackend {
            server: Weak::clone(server),
            machines: vec![entry],
        });
        per_machine.insert(
            mid,
            Arc::new(build_stateless_http_mcp_service(
                backend,
                mcp_cancel.child_token(),
            )),
        );
    }
    Arc::new(McpEndpoints {
        root: root_svc,
        per_machine,
        cancel: mcp_cancel,
    })
}

fn resolve_reload_source(definitions: &[ServeDefinition], options: &ServeOptions) -> ReloadSource {
    if !options.reload_paths.is_empty() {
        return ReloadSource {
            paths: options.reload_paths.clone(),
            ui_paths: options.reload_ui_paths.clone(),
            export: options.reload_export.clone(),
        };
    }
    if let Some(cli_src) = infer_cli_serve_reload_sources() {
        return cli_src;
    }
    let mut span_paths = Vec::new();
    let mut seen = HashSet::new();
    for def in definitions {
        let Some(ref span) = def.chart.ir.span else {
            return ReloadSource::default();
        };
        let p = PathBuf::from(&span.file);
        if !p.is_file() {
            return ReloadSource::default();
        }
        if seen.insert(p.clone()) {
            span_paths.push(p);
        }
    }
    ReloadSource {
        paths: span_paths,
        ui_paths: options.reload_ui_paths.clone(),
        export: options.reload_export.clone(),
    }
}

fn infer_cli_serve_reload_sources() -> Option<ReloadSource> {
    let args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    if args.get(1).map(String::as_str) != Some("serve") {
        return None;
    }
    let mut paths = Vec::new();
    let mut ui_paths = Vec::new();
    let mut export = None;
    let mut positional_only = false;
    let mut idx = 2;
    while idx < args.len() {
        let arg = &args[idx];
        if !positional_only && arg == "--" {
            positional_only = true;
            idx += 1;
            continue;
        }
        if !positional_only && let Some(flag_rest) = arg.strip_prefix("--") {
            let (name, inline_val) = match flag_rest.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (flag_rest, None),
            };
            match name {
                "ui" => {
                    let val = match inline_val {
                        Some(v) => v,
                        None => {
                            idx += 1;
                            args.get(idx)?.as_str()
                        }
                    };
                    ui_paths.push(PathBuf::from(val));
                }
                "export" => {
                    let val = match inline_val {
                        Some(v) => v,
                        None => {
                            idx += 1;
                            args.get(idx)?.as_str()
                        }
                    };
                    export = Some(val.to_owned());
                }
                "bind" | "db" | "max-tokens" | "max-cost-usd" | "auth-token" | "cors-origin" => {
                    if inline_val.is_none() {
                        idx += 1;
                    }
                }
                "require-pricing" | "insecure-no-auth" | "allow-purge" => {}
                _ => return None,
            }
            idx += 1;
            continue;
        }
        if !positional_only && arg.starts_with('-') {
            return None;
        }
        paths.push(PathBuf::from(arg));
        idx += 1;
    }
    if paths.is_empty() || !paths.iter().all(|p| p.exists()) {
        return None;
    }
    Some(ReloadSource {
        paths,
        ui_paths,
        export,
    })
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReloadRequestBody {
    #[serde(default)]
    files: Option<IndexMap<String, String>>,
    #[serde(default)]
    entrypoints: Option<Vec<String>>,
    #[serde(default)]
    export: Option<String>,
}

enum ReloadError {
    Unprocessable(String),
}

struct TempReloadDir(PathBuf);

impl TempReloadDir {
    fn create() -> std::io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
        let dir = std::env::temp_dir().join(format!(
            "starness-reload-{}-{}-{seq}",
            std::process::id(),
            now_epoch_ms()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempReloadDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn validate_safe_relative_path(raw: &str) -> Result<&Path, String> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(format!("invalid file path `{raw}`"));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Err(format!("file path `{raw}` must be relative"));
    }
    let mut saw_normal = false;
    for comp in path.components() {
        match comp {
            Component::Normal(_) => saw_normal = true,
            Component::CurDir => {}
            _ => {
                return Err(format!(
                    "file path `{raw}` must not traverse parent directories"
                ));
            }
        }
    }
    if !saw_normal {
        return Err(format!("invalid file path `{raw}`"));
    }
    Ok(path)
}

async fn handle_reload_request(
    state: &Arc<ServerState>,
    body_bytes: &[u8],
    cors_origin: Option<&str>,
) -> Response<ServeBody> {
    let res = HttpResponder { cors_origin };
    let _reload_guard = state.reload_lock.lock().await;

    let req_body: ReloadRequestBody = if body_bytes.iter().all(u8::is_ascii_whitespace) {
        ReloadRequestBody::default()
    } else {
        match serde_json::from_slice(body_bytes) {
            Ok(parsed) => parsed,
            Err(err) => {
                return res.json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "ok": false, "error": format!("invalid JSON body: {err}") }),
                );
            }
        }
    };

    let prev_catalog = state.catalog();
    let export_override = req_body
        .export
        .as_deref()
        .or(state.reload_source.export.as_deref());

    let compiled_defs = if let Some(ref files_map) = req_body.files {
        if files_map.is_empty() {
            return res.json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": "`files` map must not be empty" }),
            );
        }
        let temp_dir = match TempReloadDir::create() {
            Ok(d) => d,
            Err(err) => {
                return res.json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "ok": false, "error": format!("failed creating reload scratch dir: {err}") }),
                );
            }
        };
        for (rel_raw, content) in files_map {
            let rel = match validate_safe_relative_path(rel_raw) {
                Ok(p) => p,
                Err(msg) => {
                    return res.json(StatusCode::BAD_REQUEST, &json!({ "ok": false, "error": msg }));
                }
            };
            let full = temp_dir.0.join(rel);
            if let Some(parent) = full.parent()
                && let Err(err) = std::fs::create_dir_all(parent)
            {
                return res.json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "ok": false, "error": format!("failed preparing `{rel_raw}`: {err}") }),
                );
            }
            if let Err(err) = std::fs::write(&full, content) {
                return res.json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "ok": false, "error": format!("failed writing `{rel_raw}`: {err}") }),
                );
            }
        }
        let reload_paths = match resolve_entrypoint_paths(&temp_dir.0, req_body.entrypoints.as_deref()) {
            Ok(p) => p,
            Err(msg) => {
                return res.json(StatusCode::BAD_REQUEST, &json!({ "ok": false, "error": msg }));
            }
        };
        compile_reload_definitions(
            &reload_paths,
            &[],
            export_override,
            &prev_catalog.machines,
            state.default_budget.as_ref(),
        )
    } else {
        if state.reload_source.paths.is_empty() {
            return res.json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": "no reload source paths configured on server" }),
            );
        }
        let reload_paths = if let Some(ref entries) = req_body.entrypoints {
            let Some(base_dir) = state.reload_source.paths.iter().find(|p| p.is_dir()) else {
                return res.json(
                    StatusCode::BAD_REQUEST,
                    &json!({ "ok": false, "error": "`entrypoints` requires a directory reload source" }),
                );
            };
            match resolve_entrypoint_paths(base_dir, Some(entries.as_slice())) {
                Ok(p) => p,
                Err(msg) => {
                    return res.json(StatusCode::BAD_REQUEST, &json!({ "ok": false, "error": msg }));
                }
            }
        } else {
            state.reload_source.paths.clone()
        };
        compile_reload_definitions(
            &reload_paths,
            &state.reload_source.ui_paths,
            export_override,
            &prev_catalog.machines,
            state.default_budget.as_ref(),
        )
    };

    let definitions = match compiled_defs {
        Ok(defs) => defs,
        Err(ReloadError::Unprocessable(msg)) => {
            return res.json(
                StatusCode::UNPROCESSABLE_ENTITY,
                &json!({ "ok": false, "error": msg }),
            );
        }
    };

    let new_machines = match build_registered_machines(definitions, state.default_budget.as_ref()) {
        Ok(m) => m,
        Err(err) => {
            return res.json(
                StatusCode::UNPROCESSABLE_ENTITY,
                &json!({ "ok": false, "error": format!("{err:#}") }),
            );
        }
    };
    let machine_ids: Vec<String> = new_machines.keys().cloned().collect();
    let new_mcp = build_mcp_endpoints(&new_machines, &Arc::downgrade(state));
    let new_catalog = Arc::new(MachineCatalog {
        machines: new_machines,
        mcp: Some(new_mcp),
    });

    // Atomically swap only the machine catalog (`RwLock<Arc<MachineCatalog>>`) without touching
    // `live_instances` or `blob_store`: in-flight `StarnessActor` handles hold their own compiled
    // chart snapshot and finish cleanly, while new instances and MCP routes see the updated catalog.
    let old_catalog = {
        let mut guard = state
            .catalog
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::replace(&mut *guard, new_catalog)
    };
    if let Some(ref old_mcp) = old_catalog.mcp {
        old_mcp.cancel.cancel();
    }

    res.json(
        StatusCode::OK,
        &json!({
            "ok": true,
            "machines": machine_ids,
        }),
    )
}

fn resolve_entrypoint_paths(
    base_dir: &Path,
    entrypoints: Option<&[String]>,
) -> Result<Vec<PathBuf>, String> {
    let Some(entries) = entrypoints else {
        return Ok(vec![base_dir.to_path_buf()]);
    };
    if entries.is_empty() {
        return Err("`entrypoints` list must not be empty".to_owned());
    }
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        let rel = validate_safe_relative_path(entry)?;
        out.push(base_dir.join(rel));
    }
    Ok(out)
}

fn collect_reload_star_candidates(
    paths: &[PathBuf],
) -> Result<Vec<(PathBuf, bool)>, ReloadError> {
    fn walk_star_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), ReloadError> {
        let entries = std::fs::read_dir(dir).map_err(|err| {
            ReloadError::Unprocessable(format!(
                "failed reading directory `{}`: {err}",
                dir.display()
            ))
        })?;
        let mut children: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        children.sort();
        for child in children {
            let Some(name) = child.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if child.is_dir() {
                walk_star_dir(&child, out)?;
            } else if child.is_file()
                && child.extension().and_then(|s| s.to_str()) == Some("star")
                && !name.ends_with("_test.star")
                && !name.ends_with("_eval.star")
            {
                out.push(child);
            }
        }
        Ok(())
    }

    let mut out = Vec::new();
    for path in paths {
        if path.is_dir() {
            let mut dir_files = Vec::new();
            walk_star_dir(path, &mut dir_files)?;
            if dir_files.is_empty() {
                return Err(ReloadError::Unprocessable(format!(
                    "no `.star` files found in directory `{}`",
                    path.display()
                )));
            }
            for f in dir_files {
                out.push((f, false));
            }
        } else if path.is_file() {
            out.push((path.clone(), true));
        } else {
            return Err(ReloadError::Unprocessable(format!(
                "reload source path `{}` does not exist",
                path.display()
            )));
        }
    }
    Ok(out)
}

type LoadedUiSheets = HashMap<String, (PathBuf, UiViewSheet)>;

fn load_reload_ui_sheets(
    reload_paths: &[PathBuf],
    explicit_ui_paths: &[PathBuf],
) -> Result<(LoadedUiSheets, bool), ReloadError> {
    fn walk_ui_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), ReloadError> {
        let entries = std::fs::read_dir(dir).map_err(|err| {
            ReloadError::Unprocessable(format!(
                "failed reading directory `{}`: {err}",
                dir.display()
            ))
        })?;
        let mut children: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .collect();
        children.sort();
        for child in children {
            let Some(name) = child.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if child.is_dir() {
                walk_ui_dir(&child, out)?;
            } else if child.is_file() && name.ends_with(".ui.json") {
                out.push(child);
            }
        }
        Ok(())
    }

    let strict_unmatched = !explicit_ui_paths.is_empty();
    let mut ui_files = Vec::new();
    let mut seen_files = HashSet::new();
    if strict_unmatched {
        for path in explicit_ui_paths {
            if path.is_dir() {
                let mut found = Vec::new();
                walk_ui_dir(path, &mut found)?;
                for f in found {
                    if seen_files.insert(f.clone()) {
                        ui_files.push(f);
                    }
                }
            } else if path.is_file() {
                if seen_files.insert(path.clone()) {
                    ui_files.push(path.clone());
                }
            } else {
                return Err(ReloadError::Unprocessable(format!(
                    "UI view-sheet path `{}` does not exist",
                    path.display()
                )));
            }
        }
    } else {
        for path in reload_paths {
            if path.is_dir() {
                let mut found = Vec::new();
                walk_ui_dir(path, &mut found)?;
                for f in found {
                    if seen_files.insert(f.clone()) {
                        ui_files.push(f);
                    }
                }
            } else if path.is_file() {
                let companion = path.with_extension("ui.json");
                if companion.is_file() && seen_files.insert(companion.clone()) {
                    ui_files.push(companion);
                }
            }
        }
    }

    let mut map = HashMap::new();
    for file in ui_files {
        let raw = std::fs::read_to_string(&file).map_err(|err| {
            ReloadError::Unprocessable(format!("failed reading `{}`: {err}", file.display()))
        })?;
        let sheet = UiViewSheet::from_json_str(&raw).map_err(|err| {
            ReloadError::Unprocessable(format!(
                "invalid UI view-sheet JSON in `{}`: {err}",
                file.display()
            ))
        })?;
        if sheet.machine.trim().is_empty() {
            return Err(ReloadError::Unprocessable(format!(
                "UI view-sheet `{}` is missing a non-empty `machine` id",
                file.display()
            )));
        }
        let machine_id = sheet.machine.clone();
        if let Some((prev, _)) = map.insert(machine_id.clone(), (file.clone(), sheet)) {
            return Err(ReloadError::Unprocessable(format!(
                "duplicate UI view-sheet for machine `{machine_id}` in `{}` and `{}`",
                prev.display(),
                file.display()
            )));
        }
    }
    Ok((map, strict_unmatched))
}

fn collect_custom_services(
    states: &IndexMap<StateId, starness_ir::StateNodeDef>,
    services: &mut HashSet<String>,
) {
    for node in states.values() {
        for inv in node.invoke() {
            let svc_ref = inv.service_ref();
            let svc = svc_ref.as_service_name();
            if !starness_starlark::is_builtin_service(svc) {
                services.insert(svc.to_owned());
            }
        }
        if let Some(children) = node.children() {
            collect_custom_services(children, services);
        }
    }
}

fn build_reloaded_callbacks(
    chart: &CompiledChart,
    prev_machines: &IndexMap<String, Arc<RegisteredMachine>>,
    default_budget: Option<&starness_ir::BudgetOverride>,
) -> HostCallbacks {
    let mut callbacks = match prev_machines.get(&chart.ir.id) {
        Some(prev) => prev.callbacks.clone(),
        None => {
            let base = HostCallbacks::with_builtins();
            match default_budget {
                Some(b) => base.with_budget_override(b.clone()),
                None => base,
            }
        }
    };
    let mut custom_services = HashSet::new();
    collect_custom_services(&chart.ir.states, &mut custom_services);
    let mut sorted: Vec<String> = custom_services.into_iter().collect();
    sorted.sort();
    for svc in sorted {
        if !callbacks.sync_services.contains_key(&svc)
            && !callbacks.async_services.contains_key(&svc)
        {
            callbacks = callbacks.on_sync_service(svc, |_exec, _ctx, _input| Ok(json!({})));
        }
    }
    callbacks
}

fn compile_reload_definitions(
    reload_paths: &[PathBuf],
    explicit_ui_paths: &[PathBuf],
    export: Option<&str>,
    prev_machines: &IndexMap<String, Arc<RegisteredMachine>>,
    default_budget: Option<&starness_ir::BudgetOverride>,
) -> Result<Vec<ServeDefinition>, ReloadError> {
    let star_candidates = collect_reload_star_candidates(reload_paths)?;
    let (mut ui_sheets, strict_unmatched_ui) =
        load_reload_ui_sheets(reload_paths, explicit_ui_paths)?;

    let mut definitions = Vec::with_capacity(star_candidates.len());
    let mut seen_ids = HashSet::new();
    for (file, explicit_file) in star_candidates {
        let compiled = match starness_starlark::compile_starlark_file(&file, export) {
            Ok(c) => c,
            Err(starness_starlark::ChartCompileError::NoStateChartExport { .. })
                if !explicit_file =>
            {
                continue;
            }
            Err(err) => {
                return Err(ReloadError::Unprocessable(format!(
                    "{}:\n{err}",
                    file.display()
                )));
            }
        };
        if !seen_ids.insert(compiled.ir.id.clone()) {
            return Err(ReloadError::Unprocessable(format!(
                "duplicate machine id `{}` in `{}`",
                compiled.ir.id,
                file.display()
            )));
        }
        let ui_sheet = ui_sheets.remove(&compiled.ir.id).map(|(_, s)| s);
        let callbacks = build_reloaded_callbacks(&compiled, prev_machines, default_budget);
        definitions.push(ServeDefinition {
            chart: compiled,
            callbacks,
            ui_sheet,
        });
    }

    if definitions.is_empty() {
        return Err(ReloadError::Unprocessable(
            "no exported `statechart(...)` definitions found in reload sources".to_owned(),
        ));
    }
    if strict_unmatched_ui
        && let Some((machine_id, (ui_path, _))) = ui_sheets.into_iter().next()
    {
        return Err(ReloadError::Unprocessable(format!(
            "UI view-sheet `{}` targets machine `{machine_id}`, which was not among the reloaded `.star` files",
            ui_path.display()
        )));
    }
    Ok(definitions)
}

fn compute_disk_used_bytes(db_target: &str) -> u64 {
    if db_target.is_empty() || db_target == ":memory:" {
        return 0;
    }
    fn file_len(path: &Path) -> u64 {
        std::fs::symlink_metadata(path)
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len())
            .unwrap_or(0)
    }
    fn dir_len_recursive(dir: &Path) -> u64 {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        let mut total = 0_u64;
        for entry in entries.flatten() {
            let Ok(meta) = entry.file_type() else {
                continue;
            };
            if meta.is_symlink() {
                continue;
            }
            if meta.is_dir() {
                total = total.saturating_add(dir_len_recursive(&entry.path()));
            } else if meta.is_file() {
                total = total.saturating_add(entry.metadata().map(|m| m.len()).unwrap_or(0));
            }
        }
        total
    }

    let mut total = file_len(Path::new(db_target));
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = format!("{db_target}{suffix}");
        total = total.saturating_add(file_len(Path::new(&sidecar)));
    }
    let blob_root = default_blob_root_for_db(db_target);
    total.saturating_add(dir_len_recursive(&blob_root))
}

/// Environment variable naming an executable invoked by [`CommandKeepAwake`].
///
/// Keep-awake command execution is strictly opt-in: when `STARNESS_KEEP_AWAKE_CMD` is unset or
/// empty, [`serve_charts_http`] defaults to [`NoopKeepAwake`].
pub const KEEP_AWAKE_CMD_ENV: &str = "STARNESS_KEEP_AWAKE_CMD";

/// Optional whitespace-separated arguments passed to `STARNESS_KEEP_AWAKE_CMD` when acquiring or
/// renewing a keep-awake lease (defaults to `["acquire"]`).
pub const KEEP_AWAKE_ACQUIRE_ARGS_ENV: &str = "STARNESS_KEEP_AWAKE_ACQUIRE_ARGS";

/// Optional whitespace-separated arguments passed to `STARNESS_KEEP_AWAKE_CMD` when releasing a
/// keep-awake lease (defaults to `["release"]`).
pub const KEEP_AWAKE_RELEASE_ARGS_ENV: &str = "STARNESS_KEEP_AWAKE_RELEASE_ARGS";

/// Cloud-agnostic lifecycle hook notified while at least one statechart `invoke(...)` is running.
///
/// The serve loop watches `in_flight_invokes` rather than `active_instances` so scale-to-zero
/// hosts can sleep while instances are parked on durable timers or waiting for external events,
/// holding a lease only while active async invokes (LLM calls, HTTP requests, exec jobs) execute.
pub trait KeepAwakeHook: Send + Sync + std::fmt::Debug {
    /// Called when `in_flight_invokes` transitions from `0` to `> 0`, and periodically renewed
    /// while invokes remain active.
    fn acquire(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    /// Called when `in_flight_invokes` returns to `0` or on graceful daemon shutdown.
    fn release(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Default no-op [`KeepAwakeHook`] used when no host keep-awake integration is configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopKeepAwake;

impl KeepAwakeHook for NoopKeepAwake {
    fn acquire(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }

    fn release(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

/// [`KeepAwakeHook`] implementation that invokes an external command configured via
/// `STARNESS_KEEP_AWAKE_CMD` (and optional `STARNESS_KEEP_AWAKE_ACQUIRE_ARGS` /
/// `STARNESS_KEEP_AWAKE_RELEASE_ARGS`).
#[derive(Debug, Clone)]
pub struct CommandKeepAwake {
    pub program: PathBuf,
    pub acquire_args: Vec<String>,
    pub release_args: Vec<String>,
    pub timeout: Duration,
}

impl CommandKeepAwake {
    /// Creates a command-backed keep-awake hook with default `["acquire"]` / `["release"]` args
    /// and a `10 s` per-invocation timeout.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            acquire_args: vec!["acquire".to_owned()],
            release_args: vec!["release".to_owned()],
            timeout: Duration::from_secs(10),
        }
    }

    /// Overrides the arguments passed on lease acquire and renewal.
    #[must_use]
    pub fn with_acquire_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.acquire_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Overrides the arguments passed on lease release.
    #[must_use]
    pub fn with_release_args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.release_args = args.into_iter().map(Into::into).collect();
        self
    }

    /// Builds a [`CommandKeepAwake`] from `STARNESS_KEEP_AWAKE_CMD` when set and non-empty.
    ///
    /// Optional `STARNESS_KEEP_AWAKE_ACQUIRE_ARGS` and `STARNESS_KEEP_AWAKE_RELEASE_ARGS` are
    /// split on ASCII whitespace when present and non-empty.
    pub fn from_env() -> Option<Self> {
        let raw_cmd = std::env::var(KEEP_AWAKE_CMD_ENV).ok()?;
        let trimmed = raw_cmd.trim();
        if trimmed.is_empty() {
            return None;
        }
        let mut hook = Self::new(PathBuf::from(trimmed));
        if let Ok(raw_acquire) = std::env::var(KEEP_AWAKE_ACQUIRE_ARGS_ENV) {
            let parsed: Vec<String> = raw_acquire
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            if !parsed.is_empty() {
                hook.acquire_args = parsed;
            }
        }
        if let Ok(raw_release) = std::env::var(KEEP_AWAKE_RELEASE_ARGS_ENV) {
            let parsed: Vec<String> = raw_release
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            if !parsed.is_empty() {
                hook.release_args = parsed;
            }
        }
        Some(hook)
    }

    async fn run_command(&self, args: &[String]) {
        let fut = tokio::process::Command::new(&self.program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output();
        match tokio::time::timeout(self.timeout, fut).await {
            Ok(Ok(out)) if out.status.success() => {}
            Ok(Ok(out)) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                eprintln!(
                    "[serve] WARN keep-awake `{}` {:?} exited {}: {}",
                    self.program.display(),
                    args,
                    out.status,
                    stderr.trim()
                );
            }
            Ok(Err(err)) => {
                eprintln!(
                    "[serve] WARN failed spawning keep-awake `{}` {:?}: {err}",
                    self.program.display(),
                    args
                );
            }
            Err(_) => {
                eprintln!(
                    "[serve] WARN keep-awake `{}` {:?} timed out after {:?}",
                    self.program.display(),
                    args,
                    self.timeout
                );
            }
        }
    }
}

impl KeepAwakeHook for CommandKeepAwake {
    fn acquire(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.run_command(&self.acquire_args).await;
        })
    }

    fn release(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.run_command(&self.release_args).await;
        })
    }
}

async fn run_keep_awake_loop(
    hook: Arc<dyn KeepAwakeHook>,
    renew_interval: Duration,
    mut active_rx: watch::Receiver<bool>,
    cancel: CancellationToken,
) {
    let mut lease_held = false;
    let mut renew_deadline = tokio::time::Instant::now() + renew_interval;
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let want_awake = *active_rx.borrow_and_update();
        if want_awake && !lease_held {
            hook.acquire().await;
            lease_held = true;
            renew_deadline = tokio::time::Instant::now() + renew_interval;
            continue;
        }
        if !want_awake && lease_held {
            hook.release().await;
            lease_held = false;
            continue;
        }
        if lease_held {
            tokio::select! {
                _ = cancel.cancelled() => break,
                changed = active_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                _ = tokio::time::sleep_until(renew_deadline) => {
                    if *active_rx.borrow() {
                        hook.acquire().await;
                        renew_deadline = tokio::time::Instant::now() + renew_interval;
                    }
                }
            }
        } else {
            tokio::select! {
                _ = cancel.cancelled() => break,
                changed = active_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }
    }
    if lease_held {
        hook.release().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    #[test]
    fn machine_summary_includes_context_schema_only_when_typed() {
        let typed_src = r#"
Ctx = record(retries = int, note = str | None)
S = state_space("idle", "done")
chart = statechart(
    id = "typed",
    initial = S.idle,
    context = Ctx(retries = 0, note = None),
    states = {
        S.idle: state(on = [transition(event = "FINISH", target = S.done)]),
        S.done: final_state(),
    },
)
"#;
        let typed_chart =
            starness_starlark::compile_starlark_str("typed.star", typed_src, Some("chart"))
                .expect("compile typed chart");
        let typed_reg = RegisteredMachine {
            chart: typed_chart,
            callbacks: HostCallbacks::default(),
            ui_sheet: None,
            diagram: String::new(),
            completable: true,
        };
        let typed_json = machine_summary_json(&typed_reg, &HashMap::new());
        assert_eq!(
            typed_json["context_schema"]["properties"]["retries"]["type"],
            "integer"
        );
        assert_eq!(
            typed_json["context_schema"]["properties"]["note"]["type"],
            json!(["string", "null"])
        );

        let untyped_src = r#"
S = state_space("idle", "done")
chart = statechart(
    id = "untyped",
    initial = S.idle,
    context = {"retries": 0},
    states = {
        S.idle: state(on = [transition(event = "FINISH", target = S.done)]),
        S.done: final_state(),
    },
)
"#;
        let untyped_chart =
            starness_starlark::compile_starlark_str("untyped.star", untyped_src, Some("chart"))
                .expect("compile untyped chart");
        let untyped_reg = RegisteredMachine {
            chart: untyped_chart,
            callbacks: HostCallbacks::default(),
            ui_sheet: None,
            diagram: String::new(),
            completable: true,
        };
        let untyped_json = machine_summary_json(&untyped_reg, &HashMap::new());
        assert!(untyped_json.get("context_schema").is_none());
    }

    #[tokio::test]
    async fn rehydrated_instance_preserves_exceeded_usage_snapshot() {
        use starness_ir::{
            BudgetExceededAction, BuiltinService, CostSource, ResolvedBilling, TokenUsage,
        };

        let src = r#"
S = state_space("idle", "done")
chart = statechart(
    id = "rehydrate_budget",
    initial = S.idle,
    budget = budget(max_cost_usd = 0.05, on_exceeded = "fail"),
    states = {
        S.idle: state(on = [transition(event = "FINISH", target = S.done)]),
        S.done: final_state(),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("rb.star", src, Some("chart"))
            .expect("compile chart");
        let tracker = crate::UsageTracker::new(chart.ir.budget.clone());
        let _ = tracker.record(
            "prev_call",
            "idle",
            BuiltinService::Llm.service_name(),
            crate::UsageSample {
                provider: "openai".into(),
                model: "gpt-5".into(),
                billing: ResolvedBilling::Api,
                tokens: TokenUsage {
                    input_tokens: 100,
                    output_tokens: 50,
                    total_tokens: 150,
                    ..TokenUsage::default()
                },
                metered_cost_usd: Some(0.10),
                equivalent_cost_usd: None,
                cost_source: CostSource::ProviderReported,
            },
        );
        let usage_snap = tracker.snapshot();
        assert!(usage_snap.exceeded.is_some());
        assert_eq!(
            chart.ir.budget.as_ref().unwrap().on_exceeded,
            BudgetExceededAction::Fail
        );

        let engine_snap = EngineSnapshot {
            active_states: vec!["rehydrate_budget.idle".into()],
            history: HashMap::new(),
            deep_history: HashMap::new(),
            context: json!({}),
            lifecycle: EngineLifecycle::Running,
            pending_timers: Vec::new(),
            pending_raises: Vec::new(),
        };
        let actor = StarnessActor::spawn_instance_from_snapshot(
            &chart,
            HostCallbacks::default(),
            "inst-rehydrated",
            0,
            engine_snap,
            Some(usage_snap),
        )
        .expect("spawn from snapshot");
        assert!(actor.usage_report().budget_exceeded);
        assert_eq!(actor.usage_report().totals.calls, 1);
        assert!(actor.trace_hub().usage_tracker().check_before_invoke().is_err());
        actor.stop().await;
    }

    async fn send_http_raw(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let mut stream = tokio::net::TcpStream::connect(addr)
            .await
            .expect("connect to serve listener");
        let payload = body
            .map(|v| serde_json::to_string(v).expect("serialize request body"))
            .unwrap_or_default();
        let req = if payload.is_empty() {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
            )
        } else {
            format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            )
        };
        stream
            .write_all(req.as_bytes())
            .await
            .expect("write HTTP request");
        let mut buf = Vec::new();
        stream
            .read_to_end(&mut buf)
            .await
            .expect("read HTTP response");
        let raw = String::from_utf8(buf).expect("utf8 HTTP response");
        let (head, body_str) = raw
            .split_once("\r\n\r\n")
            .expect("HTTP response header/body separator");
        let status_line = head.lines().next().expect("HTTP status line");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .expect("HTTP status code");
        let parsed: Value = serde_json::from_str(body_str)
            .unwrap_or_else(|e| panic!("invalid JSON body ({e}): {body_str}"));
        (status, parsed)
    }

    #[tokio::test]
    async fn http_usage_persists_across_restarts_and_completed_instance() {
        use std::time::Duration;
        use starness_ir::{CostSource, ResolvedBilling, TokenUsage};

        let src = r#"
S = state_space("step1", "waiting", "step2", "done", "failed")
chart = statechart(
    id = "usage_e2e",
    initial = S.step1,
    budget = budget(max_cost_usd = 0.05, on_exceeded = "fail"),
    states = {
        S.step1: state(
            invoke = invoke(
                src = "bill",
                on_done = S.waiting,
                on_error = S.failed,
            ),
        ),
        S.waiting: state(
            on = [transition(event = "NEXT", target = S.step2)],
        ),
        S.step2: state(
            invoke = invoke(
                src = "bill",
                on_done = S.done,
                on_error = S.failed,
            ),
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("usage_e2e.star", src, Some("chart"))
            .expect("compile usage_e2e chart");

        let make_callbacks = || {
            HostCallbacks::default().on_async_service("bill", |exec, _ctx, _inp| async move {
                exec.report_usage(crate::UsageSample {
                    provider: "openai".into(),
                    model: "gpt-5".into(),
                    billing: ResolvedBilling::Api,
                    tokens: TokenUsage {
                        input_tokens: 10,
                        output_tokens: 5,
                        total_tokens: 15,
                        ..TokenUsage::default()
                    },
                    metered_cost_usd: Some(0.04),
                    equivalent_cost_usd: None,
                    cost_source: CostSource::ProviderReported,
                })?;
                Ok(json!({"ok": true}))
            })
        };

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!(
            "starness_serve_usage_e2e_{}_{nanos}.sqlite",
            std::process::id()
        ));
        let db_str = db_path.to_string_lossy().into_owned();

        let boot = |db: String, chart: CompiledChart, cbs: HostCallbacks| async move {
            let (listener, addr) = bind_serve_listener("127.0.0.1:0")
                .await
                .expect("bind serve listener");
            let shutdown = Arc::new(Notify::new());
            let task = tokio::spawn(serve_charts_http(
                vec![ServeDefinition {
                    chart,
                    callbacks: cbs,
                    ui_sheet: None,
                }],
                listener,
                ServeOptions {
                    bind_addr: addr.to_string(),
                    db,
                    shutdown: Some(Arc::clone(&shutdown)),
                    default_budget: None,
                    ..ServeOptions::default()
                },
            ));
            (addr, shutdown, task)
        };

        // Server 1: create inst-1, wait for `waiting`, inspect live `/usage`.
        let (addr1, shutdown1, task1) = boot(db_str.clone(), chart.clone(), make_callbacks()).await;
        let (st, created) = send_http_raw(
            addr1,
            "POST",
            "/machines/usage_e2e/instances",
            Some(&json!({"id": "inst-1"})),
        )
        .await;
        assert!(st == 200 || st == 201, "create failed ({st}): {created}");

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (gst, inst) =
                send_http_raw(addr1, "GET", "/machines/usage_e2e/instances/inst-1", None).await;
            assert_eq!(gst, 200, "get instance failed: {inst}");
            if inst["status"] == "waiting"
                || inst["state_ids"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|s| s == "usage_e2e.waiting" || s == "waiting"))
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for `waiting` state; last snapshot: {inst}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let (ust1, usage1) = send_http_raw(
            addr1,
            "GET",
            "/machines/usage_e2e/instances/inst-1/usage",
            None,
        )
        .await;
        assert_eq!(ust1, 200, "usage1 failed: {usage1}");
        assert_eq!(usage1["totals"]["calls"], 1);
        assert!(
            (usage1["totals"]["metered_cost_usd"].as_f64().unwrap() - 0.04).abs() < 1e-9,
            "unexpected usage1 cost: {usage1}"
        );
        assert_eq!(usage1["budget_exceeded"], false);

        shutdown1.notify_waiters();
        task1.await.expect("server 1 join").expect("server 1 exit");

        // Server 2: rehydrate inst-1 from SQLite and verify budget did not reset.
        let (addr2, shutdown2, task2) = boot(db_str.clone(), chart.clone(), make_callbacks()).await;
        let (ust2, usage2) = send_http_raw(
            addr2,
            "GET",
            "/machines/usage_e2e/instances/inst-1/usage",
            None,
        )
        .await;
        assert_eq!(ust2, 200, "usage2 failed: {usage2}");
        assert_eq!(usage2["totals"]["calls"], 1);
        assert!(
            (usage2["totals"]["metered_cost_usd"].as_f64().unwrap() - 0.04).abs() < 1e-9,
            "unexpected usage2 cost after restart: {usage2}"
        );
        assert_eq!(usage2["budget_exceeded"], false);

        // Send NEXT so step2 records another $0.04 (crossing $0.05 cap) and terminates.
        let (est, ev_resp) = send_http_raw(
            addr2,
            "POST",
            "/machines/usage_e2e/instances/inst-1/events/NEXT",
            None,
        )
        .await;
        assert_eq!(est, 200, "send NEXT failed: {ev_resp}");

        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (gst, inst) =
                send_http_raw(addr2, "GET", "/machines/usage_e2e/instances/inst-1", None).await;
            assert_eq!(gst, 200, "get instance failed: {inst}");
            let status = inst["status"].as_str().unwrap_or("");
            if status == "completed" || status == "failed" || status == "done" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline2,
                "timed out waiting for terminal status; last snapshot: {inst}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        shutdown2.notify_waiters();
        task2.await.expect("server 2 join").expect("server 2 exit");

        // Server 3: fresh server where completed instance is NOT live in RAM (`store.load_instance_usage`).
        let (addr3, shutdown3, task3) = boot(db_str.clone(), chart, make_callbacks()).await;
        let (ust3, usage3) = send_http_raw(
            addr3,
            "GET",
            "/machines/usage_e2e/instances/inst-1/usage",
            None,
        )
        .await;
        assert_eq!(ust3, 200, "usage3 failed: {usage3}");
        assert_eq!(usage3["totals"]["calls"], 2, "unexpected usage3: {usage3}");
        assert!(
            (usage3["totals"]["metered_cost_usd"].as_f64().unwrap() - 0.08).abs() < 1e-9,
            "unexpected usage3 cost: {usage3}"
        );
        assert_eq!(usage3["budget_exceeded"], true, "unexpected usage3: {usage3}");

        shutdown3.notify_waiters();
        task3.await.expect("server 3 join").expect("server 3 exit");

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{db_str}-wal"));
        let _ = std::fs::remove_file(format!("{db_str}-shm"));
    }

    #[tokio::test]
    async fn serve_http_cancel_persists_cancelled_and_typed_input_validates_launch() {
        let wait_src = r#"
S = state_space("waiting", "done")
chart = statechart(
    id = "cancel_me",
    initial = S.waiting,
    states = {
        S.waiting: state(on = [transition(event = "FINISH", target = S.done)]),
        S.done: final_state(),
    },
)
"#;
        let typed_src = r#"
In = record(
    item = str,
    count = int,
)
Ctx = record(
    label = str,
    count = int,
)
S = state_space("ready", "done")
chart = statechart(
    id = "typed_http",
    input = In,
    context = lambda inp: Ctx(label = "item:" + inp.item, count = inp.count),
    initial = S.ready,
    states = {
        S.ready: state(on = [transition(event = "FINISH", target = S.done)]),
        S.done: final_state(),
    },
)
"#;
        let wait_chart = starness_starlark::compile_starlark_str("cancel.star", wait_src, Some("chart"))
            .expect("compile cancel chart");
        let typed_chart = starness_starlark::compile_starlark_str("typed.star", typed_src, Some("chart"))
            .expect("compile typed chart");

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!(
            "starness_serve_cancel_input_{}_{nanos}.sqlite",
            std::process::id()
        ));
        let db_str = db_path.to_string_lossy().into_owned();

        let (listener, addr) = bind_serve_listener("127.0.0.1:0")
            .await
            .expect("bind listener");
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(serve_charts_http(
            vec![
                ServeDefinition {
                    chart: wait_chart,
                    callbacks: HostCallbacks::default(),
                    ui_sheet: None,
                },
                ServeDefinition {
                    chart: typed_chart,
                    callbacks: HostCallbacks::default(),
                    ui_sheet: None,
                },
            ],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                db: db_str.clone(),
                shutdown: Some(Arc::clone(&shutdown)),
                default_budget: None,
                ..ServeOptions::default()
            },
        ));

        // 1. Cancel endpoint persists InstanceStatus::Cancelled in SQLite.
        let (st, created) = send_http_raw(
            addr,
            "POST",
            "/machines/cancel_me/instances",
            Some(&json!({"id": "c-1"})),
        )
        .await;
        assert_eq!(st, 201, "create cancel_me failed: {created}");

        let (cst, cancelled) = send_http_raw(
            addr,
            "POST",
            "/machines/cancel_me/instances/c-1/cancel",
            None,
        )
        .await;
        assert_eq!(cst, 200, "cancel failed: {cancelled}");
        assert_eq!(cancelled["status"], "cancelled");

        // 2. Typed input via `input` and `context` run initializer; invalid / secret return 400.
        let (tst, typed_ok) = send_http_raw(
            addr,
            "POST",
            "/machines/typed_http/instances",
            Some(&json!({"id": "t-1", "input": {"item": "bolt", "count": 4}})),
        )
        .await;
        assert_eq!(tst, 201, "typed input create failed: {typed_ok}");
        assert_eq!(typed_ok["context"]["label"], "item:bolt");
        assert_eq!(typed_ok["context"]["count"], 4);

        let (tst2, typed_ctx_ok) = send_http_raw(
            addr,
            "POST",
            "/machines/typed_http/instances",
            Some(&json!({"id": "t-2", "context": {"item": "nut", "count": 7}})),
        )
        .await;
        assert_eq!(tst2, 201, "typed context create failed: {typed_ctx_ok}");
        assert_eq!(typed_ctx_ok["context"]["label"], "item:nut");
        assert_eq!(typed_ctx_ok["context"]["count"], 7);

        let (bad_type_st, bad_type_body) = send_http_raw(
            addr,
            "POST",
            "/machines/typed_http/instances",
            Some(&json!({"id": "t-bad-type", "input": {"item": "bolt", "count": "oops"}})),
        )
        .await;
        assert_eq!(bad_type_st, 400, "expected 400 for bad type: {bad_type_body}");

        let (secret_st, secret_body) = send_http_raw(
            addr,
            "POST",
            "/machines/typed_http/instances",
            Some(&json!({
                "id": "t-secret",
                "input": {
                    "item": {"$starness_secret": {"source": "env", "name": "SECRET_KEY"}},
                    "count": 1
                }
            })),
        )
        .await;
        assert_eq!(secret_st, 400, "expected 400 for secret in input: {secret_body}");

        let (both_st, both_body) = send_http_raw(
            addr,
            "POST",
            "/machines/typed_http/instances",
            Some(&json!({
                "id": "t-both",
                "input": {"item": "a", "count": 1},
                "context": {"item": "b", "count": 2}
            })),
        )
        .await;
        assert_eq!(both_st, 400, "expected 400 when both input & context given: {both_body}");

        shutdown.notify_waiters();
        task.await.expect("serve join").expect("serve exit");

        // Verify persisted Cancelled status survives daemon shutdown (regression guard on e08ec4d).
        let store = SqliteStore::open(&db_str).expect("open sqlite store");
        let saved = store
            .get_instance("cancel_me", "c-1")
            .expect("query")
            .expect("c-1 persisted");
        assert_eq!(saved.status, InstanceStatus::Cancelled);

        drop(store);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{db_str}-wal"));
        let _ = std::fs::remove_file(format!("{db_str}-shm"));
    }

    #[tokio::test]
    async fn serve_budget_on_exceeded_event_does_not_duplicate_warning_or_exceeded_after_restart() {
        use std::time::Duration;
        use starness_ir::{CostSource, ResolvedBilling, TokenUsage};

        let src = r#"
Ctx = record(warns = field(int, 0), hits = field(int, 0))
S = state_space("active", "step1", "waiting", "step2", "done", "failed")
chart = statechart(
    id = "budget_dedup",
    context = Ctx(),
    initial = S.active,
    budget = budget(
        max_cost_usd = 0.05,
        warn_at_ratio = 0.5,
        on_exceeded = "event",
    ),
    states = {
        S.active: compound_state(
            initial = S.step1,
            on = [
                transition(
                    event = "starness.budget.warning",
                    assign = lambda ctx, _ev: update(ctx, warns = ctx.warns + 1),
                ),
                transition(
                    event = "starness.budget.exceeded",
                    assign = lambda ctx, _ev: update(ctx, hits = ctx.hits + 1),
                ),
                transition(event = "FINISH", target = S.done),
            ],
            states = {
                S.step1: state(
                    invoke = invoke(src = "bill_step", input = {}, on_done = S.waiting, on_error = S.failed),
                ),
                S.waiting: state(
                    on = [
                        transition(event = "NEXT", target = S.step2),
                    ],
                ),
                S.step2: state(
                    invoke = invoke(src = "bill_step", input = {}, on_done = S.waiting, on_error = S.failed),
                ),
            },
        ),
        S.done: final_state(),
        S.failed: final_state(),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("budget_dedup.star", src, Some("chart"))
            .expect("compile budget_dedup chart");
        let make_callbacks = || {
            HostCallbacks::default().on_async_service("bill_step", |exec, _ctx, _inp| async move {
                exec.report_usage(crate::UsageSample {
                    provider: "openai".into(),
                    model: "gpt-5".into(),
                    billing: ResolvedBilling::Api,
                    tokens: TokenUsage {
                        input_tokens: 10,
                        output_tokens: 5,
                        total_tokens: 15,
                        ..TokenUsage::default()
                    },
                    metered_cost_usd: Some(0.04),
                    equivalent_cost_usd: None,
                    cost_source: CostSource::ProviderReported,
                })?;
                Ok(json!({"ok": true}))
            })
        };

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let db_path = std::env::temp_dir().join(format!(
            "starness_serve_budget_dedup_{}_{nanos}.sqlite",
            std::process::id()
        ));
        let db_str = db_path.to_string_lossy().into_owned();

        let boot = |db: String, chart: CompiledChart, cbs: HostCallbacks| async move {
            let (listener, addr) = bind_serve_listener("127.0.0.1:0")
                .await
                .expect("bind listener");
            let shutdown = Arc::new(Notify::new());
            let task = tokio::spawn(serve_charts_http(
                vec![ServeDefinition {
                    chart,
                    callbacks: cbs,
                    ui_sheet: None,
                }],
                listener,
                ServeOptions {
                    bind_addr: addr.to_string(),
                    db,
                    shutdown: Some(Arc::clone(&shutdown)),
                    default_budget: None,
                    ..ServeOptions::default()
                },
            ));
            (addr, shutdown, task)
        };

        let (addr1, shutdown1, task1) = boot(db_str.clone(), chart.clone(), make_callbacks()).await;
        let (st, created) = send_http_raw(
            addr1,
            "POST",
            "/machines/budget_dedup/instances",
            Some(&json!({"id": "b-1"})),
        )
        .await;
        assert_eq!(st, 201, "create failed: {created}");

        // Wait until first bill_step completes (0.04 -> warning_emitted = true, warns = 1).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (_, inst) =
                send_http_raw(addr1, "GET", "/machines/budget_dedup/instances/b-1", None).await;
            if inst["status"] == "waiting" && inst["context"]["warns"] == 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for warning on b-1: {inst}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Send NEXT -> second bill_step takes spend to 0.08 -> exceeded_event_emitted = true, hits = 1.
        let (est, _) = send_http_raw(
            addr1,
            "POST",
            "/machines/budget_dedup/instances/b-1/events/NEXT",
            None,
        )
        .await;
        assert_eq!(est, 200);
        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (_, inst) =
                send_http_raw(addr1, "GET", "/machines/budget_dedup/instances/b-1", None).await;
            if inst["status"] == "waiting" && inst["context"]["hits"] == 1 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline2,
                "timed out waiting for exceeded event on b-1: {inst}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        shutdown1.notify_waiters();
        task1.await.expect("s1 join").expect("s1 exit");

        // Restart server, rehydrate b-1 (already warned=true, exceeded_event_emitted=true),
        // and send NEXT once more (spend 0.12). Neither warning nor exceeded may re-fire!
        let (addr2, shutdown2, task2) = boot(db_str.clone(), chart, make_callbacks()).await;
        let (est2, _) = send_http_raw(
            addr2,
            "POST",
            "/machines/budget_dedup/instances/b-1/events/NEXT",
            None,
        )
        .await;
        assert_eq!(est2, 200);
        let deadline3 = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let (_, usage) = send_http_raw(
                addr2,
                "GET",
                "/machines/budget_dedup/instances/b-1/usage",
                None,
            )
            .await;
            if usage["totals"]["calls"] == 3 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline3,
                "timed out waiting for 3rd call on b-1: {usage}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Wait briefly for any queued internal events to settle.
        tokio::time::sleep(Duration::from_millis(40)).await;
        let (_, inst_after) =
            send_http_raw(addr2, "GET", "/machines/budget_dedup/instances/b-1", None).await;
        assert_eq!(
            inst_after["context"]["warns"], 1,
            "warning must NOT duplicate after restart: {inst_after}"
        );
        assert_eq!(
            inst_after["context"]["hits"], 1,
            "exceeded event must NOT duplicate after restart: {inst_after}"
        );

        shutdown2.notify_waiters();
        task2.await.expect("s2 join").expect("s2 exit");

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{db_str}-wal"));
        let _ = std::fs::remove_file(format!("{db_str}-shm"));
    }

    async fn send_http_bytes(
        addr: SocketAddr,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).await.expect("connect test serve");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.expect("write head");
        if !body.is_empty() {
            stream.write_all(body).await.expect("write body");
        }
        stream.flush().await.expect("flush");
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.expect("read resp");
        let sep = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP header separator");
        let head = String::from_utf8_lossy(&resp[..sep]);
        let mut lines = head.split("\r\n");
        let status: u16 = lines
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .unwrap_or(0);
        let resp_headers = lines
            .filter_map(|l| {
                let (k, v) = l.split_once(':')?;
                Some((k.trim().to_ascii_lowercase(), v.trim().to_owned()))
            })
            .collect();
        let resp_body = resp[sep + 4..].to_vec();
        (status, resp_headers, resp_body)
    }

    fn simple_wait_chart(id: &str) -> CompiledChart {
        let src = format!(
            r#"
S = state_space("waiting", "done")
chart = statechart(
    id = "{id}",
    initial = S.waiting,
    states = {{
        S.waiting: state(on = [transition(event = "DONE", target = S.done)]),
        S.done: final_state(),
    }},
)
"#
        );
        starness_starlark::compile_starlark_str(&format!("{id}.star"), &src, Some("chart"))
            .expect("compile wait chart")
    }

    #[tokio::test]
    async fn serve_blobs_isolate_cross_machine_round_trip_and_survive_restart() {
        let unique = uuid::Uuid::new_v4();
        let db_path = std::env::temp_dir().join(format!("starness_blob_srv_{unique}.sqlite"));
        let db_str = db_path.to_string_lossy().into_owned();
        let blob_root = default_blob_root_for_db(&db_str);

        let boot_pair = |db: String| async move {
            let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
            let shutdown = Arc::new(Notify::new());
            let defs = vec![
                ServeDefinition {
                    chart: simple_wait_chart("m1"),
                    callbacks: HostCallbacks::default(),
                    ui_sheet: None,
                },
                ServeDefinition {
                    chart: simple_wait_chart("m2"),
                    callbacks: HostCallbacks::default(),
                    ui_sheet: None,
                },
            ];
            let opts = ServeOptions {
                bind_addr: addr.to_string(),
                db,
                shutdown: Some(Arc::clone(&shutdown)),
                allow_purge: true,
                ..ServeOptions::default()
            };
            let task = tokio::spawn(serve_charts_http(defs, listener, opts));
            (addr, shutdown, task)
        };

        let (addr1, shutdown1, task1) = boot_pair(db_str.clone()).await;
        for m in ["m1", "m2"] {
            let (st, _, _) = send_http_bytes(
                addr1,
                "POST",
                &format!("/machines/{m}/instances"),
                &[("Content-Type", "application/json")],
                br#"{"id":"shared-id"}"#,
            )
            .await;
            assert_eq!(st, 201);
        }

        let m1_bytes: &[u8] = b"\x89PNG\r\n\x1a\n\xff\x00m1-first";
        let m2_bytes: &[u8] = b"m2-payload-binary\x00\xfe";
        let (st1, _, b1_raw) = send_http_bytes(
            addr1,
            "POST",
            "/machines/m1/instances/shared-id/files",
            &[
                ("X-Filename", "../../evil/notes.txt"),
                ("Content-Type", "text/plain"),
            ],
            m1_bytes,
        )
        .await;
        assert_eq!(st1, 201);
        let b1_json: serde_json::Value = serde_json::from_slice(&b1_raw).unwrap();
        assert!(
            b1_json.get("path").is_none(),
            "Option A omits BlobRef.path consistently: {b1_json}"
        );
        let b1: crate::BlobRef = serde_json::from_value(b1_json).unwrap();
        assert_eq!(b1.name, "notes.txt");
        assert_eq!(b1.mime, "image/png");
        assert_eq!(b1.size, m1_bytes.len() as u64);
        assert_eq!(b1.sha256, crate::sha256_hex(m1_bytes));

        let (st2, _, b2_raw) = send_http_bytes(
            addr1,
            "POST",
            "/machines/m2/instances/shared-id/files",
            &[("X-Filename", "note.txt"), ("Content-Type", "text/plain")],
            m2_bytes,
        )
        .await;
        assert_eq!(st2, 201);
        let b2: crate::BlobRef = serde_json::from_slice(&b2_raw).unwrap();
        assert_eq!(b2.mime, "application/octet-stream");

        shutdown1.notify_waiters();
        task1.await.unwrap().unwrap();

        // Restart against the same SQLite DB; prior uploads survive and new uploads never overwrite them.
        let (addr2, shutdown2, task2) = boot_pair(db_str.clone()).await;
        let m1_bytes_2: &[u8] = b"m1-second-upload";
        let (st1b, _, b1b_raw) = send_http_bytes(
            addr2,
            "POST",
            "/machines/m1/instances/shared-id/files",
            &[("X-Filename", "pic.png"), ("Content-Type", "image/png")],
            m1_bytes_2,
        )
        .await;
        assert_eq!(st1b, 201);
        let b1b: crate::BlobRef = serde_json::from_slice(&b1b_raw).unwrap();
        assert_ne!(b1.blob_id, b1b.blob_id);

        let (lst_st, _, lst_raw) =
            send_http_bytes(addr2, "GET", "/machines/m1/instances/shared-id/files", &[], &[]).await;
        assert_eq!(lst_st, 200);
        let m1_list: Vec<crate::BlobRef> = serde_json::from_slice(&lst_raw).unwrap();
        assert_eq!(m1_list.len(), 2);
        assert!(m1_list.iter().any(|b| b.blob_id == b1.blob_id));
        assert!(m1_list.iter().any(|b| b.blob_id == b1b.blob_id));

        // Byte-for-byte download preserves Content-Type, Content-Disposition, ETag, and nosniff.
        let (dl_st, dl_hdrs, dl_body) = send_http_bytes(
            addr2,
            "GET",
            &format!("/machines/m1/instances/shared-id/files/{}", b1.blob_id),
            &[],
            &[],
        )
        .await;
        assert_eq!(dl_st, 200);
        assert_eq!(dl_body, m1_bytes);
        assert!(dl_hdrs.iter().any(|(k, v)| k == "content-type" && v == "image/png"));
        assert!(
            dl_hdrs
                .iter()
                .any(|(k, v)| k == "content-disposition" && v.contains("filename=\"notes.txt\""))
        );
        let expected_etag = format!("\"{}\"", b1.sha256);
        assert!(
            dl_hdrs.iter().any(|(k, v)| k == "etag" && v == &expected_etag),
            "missing ETag {expected_etag}: {dl_hdrs:?}"
        );
        assert!(
            dl_hdrs
                .iter()
                .any(|(k, v)| k == "x-content-type-options" && v == "nosniff"),
            "missing X-Content-Type-Options: nosniff: {dl_hdrs:?}"
        );
        assert!(
            dl_hdrs
                .iter()
                .any(|(k, v)| k == "content-security-policy" && v == "default-src 'none'; sandbox"),
            "missing CSP sandbox header: {dl_hdrs:?}"
        );
        assert!(
            dl_hdrs
                .iter()
                .any(|(k, v)| k == "cache-control" && v == "private, no-store"),
            "missing Cache-Control: private, no-store: {dl_hdrs:?}"
        );

        // Cross-machine lookup must 404.
        let (cross_st, _, _) = send_http_bytes(
            addr2,
            "GET",
            &format!("/machines/m1/instances/shared-id/files/{}", b2.blob_id),
            &[],
            &[],
        )
        .await;
        assert_eq!(cross_st, 404);

        // Cancel m1/shared-id first, then purge: must delete BOTH DB metadata rows AND local
        // ObjectStore files, while leaving m2/shared-id intact.
        let (cancel_st, _, _) = send_http_bytes(
            addr2,
            "DELETE",
            "/machines/m1/instances/shared-id",
            &[],
            &[],
        )
        .await;
        assert_eq!(cancel_st, 200);
        let (del_st, _, _) = send_http_bytes(
            addr2,
            "DELETE",
            "/machines/m1/instances/shared-id?purge=true",
            &[],
            &[],
        )
        .await;
        assert_eq!(del_st, 200);
        let local_obj = object_store::local::LocalFileSystem::new_with_prefix(&blob_root).unwrap();
        let remaining_keys: Vec<_> = {
            use futures::TryStreamExt as _;
            use object_store::ObjectStore as _;
            local_obj.list(None).try_collect().await.unwrap()
        };
        assert_eq!(
            remaining_keys.len(),
            1,
            "expected only m2's blob object to remain: {remaining_keys:?}"
        );

        let (m2_dl_st, _, m2_dl_body) = send_http_bytes(
            addr2,
            "GET",
            &format!("/machines/m2/instances/shared-id/files/{}", b2.blob_id),
            &[],
            &[],
        )
        .await;
        assert_eq!(m2_dl_st, 200);
        assert_eq!(m2_dl_body, m2_bytes);

        shutdown2.notify_waiters();
        task2.await.unwrap().unwrap();

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{db_str}-wal"));
        let _ = std::fs::remove_file(format!("{db_str}-shm"));
        let _ = std::fs::remove_dir_all(&blob_root);
    }

    #[tokio::test]
    async fn serve_supports_custom_object_store_detects_tampering_and_purges_objects() {
        use futures::TryStreamExt as _;
        use object_store::ObjectStoreExt as _;

        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let mem_objects: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let store: Arc<dyn InstanceStore> = Arc::new(SqliteStore::open(":memory:").unwrap());
        let defs = vec![ServeDefinition {
            chart: simple_wait_chart("mem_m"),
            callbacks: HostCallbacks::default(),
            ui_sheet: None,
        }];
        let opts = ServeOptions {
            bind_addr: addr.to_string(),
            db: ":memory:".to_owned(),
            shutdown: Some(Arc::clone(&shutdown)),
            instance_store: Some(Arc::clone(&store)),
            object_store: Some(Arc::clone(&mem_objects)),
            allow_purge: true,
            ..ServeOptions::default()
        };
        let task = tokio::spawn(serve_charts_http(defs, listener, opts));

        let (st, _, _) = send_http_bytes(
            addr,
            "POST",
            "/machines/mem_m/instances",
            &[("Content-Type", "application/json")],
            br#"{"id":"i1"}"#,
        )
        .await;
        assert_eq!(st, 201);

        let payload = b"\x89PNG\r\n\x1a\nin-memory-blob-\xff\xfe";
        let (up_st, _, up_body) = send_http_bytes(
            addr,
            "POST",
            "/machines/mem_m/instances/i1/files",
            &[("X-Filename", "spoofed.txt"), ("Content-Type", "text/plain")],
            payload,
        )
        .await;
        assert_eq!(up_st, 201);
        let uploaded: serde_json::Value = serde_json::from_slice(&up_body).unwrap();
        assert!(uploaded.get("path").is_none(), "ObjectBlobStore omits path: {uploaded}");
        assert_eq!(uploaded["mime"], "image/png");
        let blob_id = uploaded["blob_id"].as_str().unwrap();
        let sha256 = uploaded["sha256"].as_str().unwrap();

        let (dl_st, dl_hdrs, dl_body) = send_http_bytes(
            addr,
            "GET",
            &format!("/machines/mem_m/instances/i1/files/{blob_id}"),
            &[],
            &[],
        )
        .await;
        assert_eq!(dl_st, 200);
        assert_eq!(dl_body, payload);
        assert!(dl_hdrs.iter().any(|(k, v)| k == "content-type" && v == "image/png"));
        assert!(dl_hdrs.iter().any(|(k, v)| k == "etag" && v == &format!("\"{sha256}\"")));
        assert!(
            dl_hdrs
                .iter()
                .any(|(k, v)| k == "x-content-type-options" && v == "nosniff")
        );

        // Tamper directly with raw bytes in ObjectStore; GET must return 500 rather than serving corrupt bytes.
        let meta = store.get_blob("mem_m", "i1", blob_id).unwrap().unwrap();
        let key = object_store::path::Path::parse(&meta.object_key).unwrap();
        mem_objects
            .put(&key, object_store::PutPayload::from_bytes(Bytes::from_static(b"corrupted!")))
            .await
            .unwrap();
        let (bad_st, _, bad_body) = send_http_bytes(
            addr,
            "GET",
            &format!("/machines/mem_m/instances/i1/files/{blob_id}"),
            &[],
            &[],
        )
        .await;
        assert_eq!(bad_st, 500);
        let bad_json: serde_json::Value = serde_json::from_slice(&bad_body).unwrap();
        assert_eq!(
            bad_json["error"].as_str(),
            Some("blob integrity or storage error"),
            "expected sanitized 500 error without leaking internal paths/keys: {bad_json}"
        );

        // Cancel before purging (live instances cannot be purged directly).
        let (conflict_st, _, _) = send_http_bytes(
            addr,
            "DELETE",
            "/machines/mem_m/instances/i1?purge=true",
            &[],
            &[],
        )
        .await;
        assert_eq!(conflict_st, 409);
        let (cancel_st, _, _) = send_http_bytes(
            addr,
            "DELETE",
            "/machines/mem_m/instances/i1",
            &[],
            &[],
        )
        .await;
        assert_eq!(cancel_st, 200);

        // Purge deletes both DB metadata rows and underlying ObjectStore objects.
        let (del_st, _, _) = send_http_bytes(
            addr,
            "DELETE",
            "/machines/mem_m/instances/i1?purge=true",
            &[],
            &[],
        )
        .await;
        assert_eq!(del_st, 200);
        assert!(store.list_blobs("mem_m", "i1").unwrap().is_empty());
        assert!(store.list_pending_blob_deletes(100).unwrap().is_empty());
        let remaining: Vec<_> = mem_objects.list(None).try_collect().await.unwrap();
        assert!(
            remaining.is_empty(),
            "expected ObjectStore to be empty after purge: {remaining:?}"
        );

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    #[derive(Debug)]
    struct LazyWakeStore(Arc<SqliteStore>);

    impl InstanceStore for LazyWakeStore {
        fn target(&self) -> &str {
            self.0.target()
        }
        fn insert_new_instance(&self, snap: &InstanceSnapshot) -> anyhow::Result<bool> {
            self.0.insert_new_instance(snap)
        }
        fn upsert_instance(&self, snap: &InstanceSnapshot) -> anyhow::Result<()> {
            self.0.upsert_instance(snap)
        }
        fn get_instance(
            &self,
            machine_id: &str,
            instance_id: &str,
        ) -> anyhow::Result<Option<InstanceSnapshot>> {
            self.0.get_instance(machine_id, instance_id)
        }
        fn list_instances(
            &self,
            machine_id: &str,
            status_filter: Option<InstanceStatus>,
            limit: Option<usize>,
        ) -> anyhow::Result<Vec<InstanceSnapshot>> {
            self.0.list_instances(machine_id, status_filter, limit)
        }
        fn count_instances_by_status(
            &self,
            machine_id: &str,
        ) -> anyhow::Result<HashMap<String, usize>> {
            self.0.count_instances_by_status(machine_id)
        }
        fn list_resumable_instances(&self) -> anyhow::Result<Vec<InstanceSnapshot>> {
            Ok(Vec::new())
        }
        fn earliest_next_wake_at_epoch_ms(&self) -> anyhow::Result<Option<i64>> {
            self.0.earliest_next_wake_at_epoch_ms()
        }
        fn list_due_instances(
            &self,
            now_epoch_ms: i64,
            limit: usize,
        ) -> anyhow::Result<Vec<(String, String)>> {
            self.0.list_due_instances(now_epoch_ms, limit)
        }
        fn delete_instance(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<bool> {
            self.0.delete_instance(machine_id, instance_id)
        }
        fn insert_trace_records(
            &self,
            machine_id: &str,
            instance_id: &str,
            records: &[crate::TraceRecord],
        ) -> anyhow::Result<()> {
            self.0.insert_trace_records(machine_id, instance_id, records)
        }
        fn max_trace_seq(&self, machine_id: &str, instance_id: &str) -> anyhow::Result<u64> {
            self.0.max_trace_seq(machine_id, instance_id)
        }
        fn read_instance_traces_after(
            &self,
            machine_id: &str,
            instance_id: &str,
            after_seq: u64,
            limit: usize,
        ) -> anyhow::Result<Vec<(u64, String)>> {
            self.0
                .read_instance_traces_after(machine_id, instance_id, after_seq, limit)
        }
        fn read_global_traces_after(
            &self,
            after_rowid: i64,
            limit: usize,
        ) -> anyhow::Result<Vec<(i64, u64, String)>> {
            self.0.read_global_traces_after(after_rowid, limit)
        }
        fn upsert_instance_usage(
            &self,
            machine_id: &str,
            instance_id: &str,
            snapshot: &crate::UsageSnapshot,
            updated_at_ms: u64,
        ) -> anyhow::Result<()> {
            self.0
                .upsert_instance_usage(machine_id, instance_id, snapshot, updated_at_ms)
        }
        fn load_instance_usage_snapshot(
            &self,
            machine_id: &str,
            instance_id: &str,
        ) -> anyhow::Result<Option<crate::UsageSnapshot>> {
            self.0.load_instance_usage_snapshot(machine_id, instance_id)
        }
        fn load_instance_usage(
            &self,
            machine_id: &str,
            instance_id: &str,
        ) -> anyhow::Result<crate::UsageReport> {
            self.0.load_instance_usage(machine_id, instance_id)
        }
        fn insert_blob(&self, record: &crate::blob_store::StoredBlobMeta) -> anyhow::Result<()> {
            self.0.insert_blob(record)
        }
        fn get_blob(
            &self,
            machine_id: &str,
            instance_id: &str,
            blob_id: &str,
        ) -> anyhow::Result<Option<crate::blob_store::StoredBlobMeta>> {
            self.0.get_blob(machine_id, instance_id, blob_id)
        }
        fn list_blobs(
            &self,
            machine_id: &str,
            instance_id: &str,
        ) -> anyhow::Result<Vec<crate::blob_store::StoredBlobMeta>> {
            self.0.list_blobs(machine_id, instance_id)
        }
        fn delete_blob(
            &self,
            machine_id: &str,
            instance_id: &str,
            blob_id: &str,
        ) -> anyhow::Result<bool> {
            self.0.delete_blob(machine_id, instance_id, blob_id)
        }
        fn delete_blobs_for_instance(
            &self,
            machine_id: &str,
            instance_id: &str,
        ) -> anyhow::Result<usize> {
            self.0.delete_blobs_for_instance(machine_id, instance_id)
        }
        fn purge_instance_and_queue_blob_deletes(
            &self,
            machine_id: &str,
            instance_id: &str,
        ) -> anyhow::Result<crate::store::PurgeOutcome> {
            self.0
                .purge_instance_and_queue_blob_deletes(machine_id, instance_id)
        }
        fn list_pending_blob_deletes(&self, limit: usize) -> anyhow::Result<Vec<String>> {
            self.0.list_pending_blob_deletes(limit)
        }
        fn ack_pending_blob_delete(&self, object_key: &str) -> anyhow::Result<()> {
            self.0.ack_pending_blob_delete(object_key)
        }
    }

    fn after_timer_chart(machine_id: &str, delay_ms: u64) -> CompiledChart {
        let src = format!(
            r#"
S = state_space("waiting", "exited", "done")
chart = statechart(
    id = "{machine_id}",
    initial = S.waiting,
    states = {{
        S.waiting: state(
            on = [transition(event = "ABORT", target = S.exited)],
            after = [after(delay = {delay_ms}, outcomes = S.done)],
        ),
        S.exited: final_state(output = {{"reason": "aborted"}}),
        S.done: final_state(output = {{"reason": "timer"}}),
    }},
)
"#
        );
        starness_starlark::compile_starlark_str("timer.star", &src, Some("chart"))
            .expect("compile after timer chart")
    }

    #[tokio::test]
    async fn timer_scheduler_records_schedule_and_cancel_on_exit_and_cancel() {
        let scheduler = Arc::new(crate::timer_scheduler::InMemoryTimerScheduler::new());
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let defs = vec![ServeDefinition {
            chart: after_timer_chart("sched_m", 60_000),
            callbacks: HostCallbacks::default(),
            ui_sheet: None,
        }];
        let opts = ServeOptions {
            bind_addr: addr.to_string(),
            db: ":memory:".to_owned(),
            shutdown: Some(Arc::clone(&shutdown)),
            timer_scheduler: Some(Arc::clone(&scheduler) as Arc<dyn TimerScheduler>),
            ..ServeOptions::default()
        };
        let task = tokio::spawn(serve_charts_http(defs, listener, opts));

        let (st1, body1) = send_http_raw(
            addr,
            "POST",
            "/machines/sched_m/instances",
            Some(&json!({"id": "i-exit"})),
        )
        .await;
        assert_eq!(st1, 201);
        assert!(body1["next_wake_at_epoch_ms"].as_i64().is_some());
        assert_eq!(scheduler.pending().len(), 1);

        let (st_ev, _) = send_http_raw(
            addr,
            "POST",
            "/machines/sched_m/instances/i-exit/events/ABORT",
            None,
        )
        .await;
        assert_eq!(st_ev, 200);
        assert!(scheduler.pending().is_empty(), "exit should cancel timer");

        let (st2, _) = send_http_raw(
            addr,
            "POST",
            "/machines/sched_m/instances",
            Some(&json!({"id": "i-cancel"})),
        )
        .await;
        assert_eq!(st2, 201);
        assert_eq!(scheduler.pending().len(), 1);

        let (st_cancel, _) = send_http_raw(
            addr,
            "POST",
            "/machines/sched_m/instances/i-cancel/cancel",
            None,
        )
        .await;
        assert_eq!(st_cancel, 200);
        assert!(scheduler.pending().is_empty(), "cancel should cancel timer");

        let events = scheduler.events();
        let sched_count = events
            .iter()
            .filter(|e| matches!(e, crate::TimerSchedulerEvent::Schedule { .. }))
            .count();
        let cancel_count = events
            .iter()
            .filter(|e| matches!(e, crate::TimerSchedulerEvent::Cancel { .. }))
            .count();
        assert_eq!(sched_count, 2);
        assert_eq!(cancel_count, 2);

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn scale_to_zero_wake_and_tick_fire_overdue_sleeping_timers_idempotently() {
        let sqlite = Arc::new(SqliteStore::open(":memory:").unwrap());
        let lazy_store = Arc::new(LazyWakeStore(Arc::clone(&sqlite)));
        let chart = after_timer_chart("s2z_m", 60_000);

        // Server 1: create two instances with 60s WallEpochMs timers, then shut down.
        let (listener1, addr1) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown1 = Arc::new(Notify::new());
        let task1 = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: chart.clone(),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener1,
            ServeOptions {
                bind_addr: addr1.to_string(),
                shutdown: Some(Arc::clone(&shutdown1)),
                instance_store: Some(Arc::clone(&lazy_store) as Arc<dyn InstanceStore>),
                ..ServeOptions::default()
            },
        ));

        let (st1, b1) = send_http_raw(
            addr1,
            "POST",
            "/machines/s2z_m/instances",
            Some(&json!({"id": "wake-one"})),
        )
        .await;
        assert_eq!(st1, 201);
        assert!(b1["next_wake_at_epoch_ms"].as_i64().is_some());

        let (st2, b2) = send_http_raw(
            addr1,
            "POST",
            "/machines/s2z_m/instances",
            Some(&json!({"id": "tick-one"})),
        )
        .await;
        assert_eq!(st2, 201);
        assert!(b2["next_wake_at_epoch_ms"].as_i64().is_some());

        shutdown1.notify_waiters();
        task1.await.unwrap().unwrap();

        // Rewrite both sleeping instances in store to have overdue WallEpochMs deadlines.
        let past_ms = i64::try_from(now_epoch_ms()).unwrap_or(0) - 5_000;
        for id in ["wake-one", "tick-one"] {
            let mut saved = sqlite.get_instance("s2z_m", id).unwrap().unwrap();
            for pt in &mut saved.pending_timers {
                pt.deadline = TimerDeadline::WallEpochMs {
                    due_at_epoch_ms: past_ms,
                };
            }
            saved.next_wake_at_epoch_ms = Some(past_ms);
            sqlite.upsert_instance(&saved).unwrap();
        }

        // Server 2: boots with 0 live actors (LazyWakeStore simulates scale-to-zero).
        let (listener2, addr2) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown2 = Arc::new(Notify::new());
        let task2 = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart,
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener2,
            ServeOptions {
                bind_addr: addr2.to_string(),
                shutdown: Some(Arc::clone(&shutdown2)),
                instance_store: Some(Arc::clone(&lazy_store) as Arc<dyn InstanceStore>),
                ..ServeOptions::default()
            },
        ));

        let (_, health) = send_http_raw(addr2, "GET", "/health", None).await;
        assert_eq!(health["live_instances"], 0);

        // Unknown instance returns 404.
        let (st_404, _) = send_http_raw(
            addr2,
            "POST",
            "/machines/s2z_m/instances/missing/wake",
            None,
        )
        .await;
        assert_eq!(st_404, 404);

        // Wake `wake-one` -> rehydrates, fires overdue timer, completes.
        let (st_w1, w1) = send_http_raw(
            addr2,
            "POST",
            "/machines/s2z_m/instances/wake-one/wake",
            None,
        )
        .await;
        assert_eq!(st_w1, 200);
        assert_eq!(w1["woke"], true);
        assert_eq!(w1["instance"]["status"], "completed");
        assert!(w1["next_wake_at_epoch_ms"].is_null());

        // Second wake safely no-ops with HTTP 200 { woke: false }.
        let (st_w2, w2) = send_http_raw(
            addr2,
            "POST",
            "/machines/s2z_m/instances/wake-one/wake",
            None,
        )
        .await;
        assert_eq!(st_w2, 200);
        assert_eq!(w2["woke"], false);
        assert_eq!(w2["status"], "completed");
        assert!(w2["next_wake_at_epoch_ms"].is_null());

        // Tick wakes remaining overdue sleeping instance `tick-one`.
        let (st_t1, t1) = send_http_raw(addr2, "POST", "/internal/timers/tick", None).await;
        assert_eq!(st_t1, 200);
        assert_eq!(t1["checked"], 1);
        assert_eq!(t1["woken"], 1);

        let (_, after_tick) = send_http_raw(
            addr2,
            "GET",
            "/machines/s2z_m/instances/tick-one",
            None,
        )
        .await;
        assert_eq!(after_tick["status"], "completed");
        assert!(after_tick["next_wake_at_epoch_ms"].is_null());

        // Second tick finds nothing due.
        let (st_t2, t2) = send_http_raw(addr2, "POST", "/internal/timers/tick", None).await;
        assert_eq!(st_t2, 200);
        assert_eq!(t2["checked"], 0);
        assert_eq!(t2["woken"], 0);

        shutdown2.notify_waiters();
        task2.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn tick_validates_body_enforces_limit_uses_server_clock_and_isolates_errors() {
        let sqlite = Arc::new(SqliteStore::open(":memory:").unwrap());
        let lazy_store = Arc::new(LazyWakeStore(Arc::clone(&sqlite)));
        let sim_clock = Arc::new(crate::engine::SimulatedClock::with_wall_epoch_ms(10_000));
        let chart = after_timer_chart("tick_opt_a", 5_000);

        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart,
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                shutdown: Some(Arc::clone(&shutdown)),
                instance_store: Some(Arc::clone(&lazy_store) as Arc<dyn InstanceStore>),
                clock: Some(Arc::clone(&sim_clock) as Arc<dyn EngineClock>),
                ..ServeOptions::default()
            },
        ));

        // Reject malformed JSON, unknown `now_epoch_ms` field, and `limit: 0` with 400.
        let (st_bad_field, _) = send_http_raw(
            addr,
            "POST",
            "/internal/timers/tick",
            Some(&json!({"now_epoch_ms": 999_999})),
        )
        .await;
        assert_eq!(st_bad_field, 400);

        let (st_zero, _) = send_http_raw(
            addr,
            "POST",
            "/internal/timers/tick",
            Some(&json!({"limit": 0})),
        )
        .await;
        assert_eq!(st_zero, 400);

        // Create two instances due at epoch 15_000 (server clock starts at 10_000).
        for id in ["a", "b"] {
            let (st, _) = send_http_raw(
                addr,
                "POST",
                "/machines/tick_opt_a/instances",
                Some(&json!({"id": id})),
            )
            .await;
            assert_eq!(st, 201);
        }

        // Not due yet at 10_000 -> wake returns woke: false and tick checks 0.
        let (st_nd, nd) = send_http_raw(
            addr,
            "POST",
            "/machines/tick_opt_a/instances/a/wake",
            None,
        )
        .await;
        assert_eq!(st_nd, 200);
        assert_eq!(nd["woke"], false);

        let (_, early_tick) = send_http_raw(addr, "POST", "/internal/timers/tick", None).await;
        assert_eq!(early_tick["checked"], 0);
        assert_eq!(early_tick["woken"], 0);
        assert_eq!(early_tick["failed"], 0);

        // Advance server clock past 15_000; `limit: 1` wakes exactly one instance.
        sim_clock.advance_ms(6_000.0);
        let (st_lim, lim) = send_http_raw(
            addr,
            "POST",
            "/internal/timers/tick",
            Some(&json!({"limit": 1})),
        )
        .await;
        assert_eq!(st_lim, 200);
        assert_eq!(lim["checked"], 1);
        assert_eq!(lim["woken"], 1);
        assert_eq!(lim["failed"], 0);

        // Concurrent duplicate wakes on `b` remain safe and idempotent.
        let (r1, r2) = tokio::join!(
            send_http_raw(addr, "POST", "/machines/tick_opt_a/instances/b/wake", None),
            send_http_raw(addr, "POST", "/machines/tick_opt_a/instances/b/wake", None),
        );
        assert_eq!(r1.0, 200);
        assert_eq!(r2.0, 200);

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn tick_isolates_per_instance_error_and_wakes_healthy_instances() {
        #[derive(Debug)]
        struct PoisonWakeStore {
            inner: Arc<SqliteStore>,
            poison_id: String,
            armed: AtomicBool,
        }
        impl InstanceStore for PoisonWakeStore {
            fn target(&self) -> &str { self.inner.target() }
            fn insert_new_instance(&self, snap: &InstanceSnapshot) -> anyhow::Result<bool> {
                self.inner.insert_new_instance(snap)
            }
            fn upsert_instance(&self, snap: &InstanceSnapshot) -> anyhow::Result<()> {
                self.inner.upsert_instance(snap)
            }
            fn get_instance(&self, m: &str, id: &str) -> anyhow::Result<Option<InstanceSnapshot>> {
                if self.armed.load(Ordering::SeqCst) && id == self.poison_id {
                    anyhow::bail!("simulated storage read failure for `{id}`");
                }
                self.inner.get_instance(m, id)
            }
            fn list_instances(
                &self,
                m: &str,
                s: Option<InstanceStatus>,
                l: Option<usize>,
            ) -> anyhow::Result<Vec<InstanceSnapshot>> {
                self.inner.list_instances(m, s, l)
            }
            fn count_instances_by_status(&self, m: &str) -> anyhow::Result<HashMap<String, usize>> {
                self.inner.count_instances_by_status(m)
            }
            fn list_resumable_instances(&self) -> anyhow::Result<Vec<InstanceSnapshot>> {
                Ok(Vec::new())
            }
            fn earliest_next_wake_at_epoch_ms(&self) -> anyhow::Result<Option<i64>> {
                self.inner.earliest_next_wake_at_epoch_ms()
            }
            fn list_due_instances(&self, now: i64, limit: usize) -> anyhow::Result<Vec<(String, String)>> {
                self.inner.list_due_instances(now, limit)
            }
            fn delete_instance(&self, m: &str, id: &str) -> anyhow::Result<bool> {
                self.inner.delete_instance(m, id)
            }
            fn insert_trace_records(&self, m: &str, id: &str, r: &[crate::TraceRecord]) -> anyhow::Result<()> {
                self.inner.insert_trace_records(m, id, r)
            }
            fn max_trace_seq(&self, m: &str, id: &str) -> anyhow::Result<u64> {
                self.inner.max_trace_seq(m, id)
            }
            fn read_instance_traces_after(
                &self,
                m: &str,
                id: &str,
                a: u64,
                l: usize,
            ) -> anyhow::Result<Vec<(u64, String)>> {
                self.inner.read_instance_traces_after(m, id, a, l)
            }
            fn read_global_traces_after(&self, a: i64, l: usize) -> anyhow::Result<Vec<(i64, u64, String)>> {
                self.inner.read_global_traces_after(a, l)
            }
            fn upsert_instance_usage(
                &self,
                m: &str,
                id: &str,
                s: &crate::UsageSnapshot,
                t: u64,
            ) -> anyhow::Result<()> {
                self.inner.upsert_instance_usage(m, id, s, t)
            }
            fn load_instance_usage_snapshot(
                &self,
                m: &str,
                id: &str,
            ) -> anyhow::Result<Option<crate::UsageSnapshot>> {
                self.inner.load_instance_usage_snapshot(m, id)
            }
            fn load_instance_usage(&self, m: &str, id: &str) -> anyhow::Result<crate::UsageReport> {
                self.inner.load_instance_usage(m, id)
            }
            fn insert_blob(&self, r: &crate::blob_store::StoredBlobMeta) -> anyhow::Result<()> {
                self.inner.insert_blob(r)
            }
            fn get_blob(&self, m: &str, id: &str, b: &str) -> anyhow::Result<Option<crate::blob_store::StoredBlobMeta>> {
                self.inner.get_blob(m, id, b)
            }
            fn list_blobs(&self, m: &str, id: &str) -> anyhow::Result<Vec<crate::blob_store::StoredBlobMeta>> {
                self.inner.list_blobs(m, id)
            }
            fn delete_blob(&self, m: &str, id: &str, b: &str) -> anyhow::Result<bool> {
                self.inner.delete_blob(m, id, b)
            }
            fn delete_blobs_for_instance(&self, m: &str, id: &str) -> anyhow::Result<usize> {
                self.inner.delete_blobs_for_instance(m, id)
            }
            fn purge_instance_and_queue_blob_deletes(
                &self,
                m: &str,
                id: &str,
            ) -> anyhow::Result<crate::store::PurgeOutcome> {
                self.inner.purge_instance_and_queue_blob_deletes(m, id)
            }
            fn list_pending_blob_deletes(&self, limit: usize) -> anyhow::Result<Vec<String>> {
                self.inner.list_pending_blob_deletes(limit)
            }
            fn ack_pending_blob_delete(&self, object_key: &str) -> anyhow::Result<()> {
                self.inner.ack_pending_blob_delete(object_key)
            }
        }

        let sqlite = Arc::new(SqliteStore::open(":memory:").unwrap());
        let poison_store = Arc::new(PoisonWakeStore {
            inner: Arc::clone(&sqlite),
            poison_id: "bad-1".to_owned(),
            armed: AtomicBool::new(false),
        });
        let sim_clock = Arc::new(crate::engine::SimulatedClock::with_wall_epoch_ms(1_000));
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: after_timer_chart("iso_m", 1_000),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                shutdown: Some(Arc::clone(&shutdown)),
                instance_store: Some(Arc::clone(&poison_store) as Arc<dyn InstanceStore>),
                clock: Some(Arc::clone(&sim_clock) as Arc<dyn EngineClock>),
                ..ServeOptions::default()
            },
        ));

        for id in ["bad-1", "good-1"] {
            let (st, _) = send_http_raw(
                addr,
                "POST",
                "/machines/iso_m/instances",
                Some(&json!({"id": id})),
            )
            .await;
            assert_eq!(st, 201);
        }
        poison_store.armed.store(true, Ordering::SeqCst);
        sim_clock.advance_ms(2_000.0);

        let (st, res) = send_http_raw(addr, "POST", "/internal/timers/tick", None).await;
        assert_eq!(st, 200);
        assert_eq!(res["checked"], 2);
        assert_eq!(res["woken"], 1);
        assert_eq!(res["failed"], 1);

        let (_, good) = send_http_raw(addr, "GET", "/machines/iso_m/instances/good-1", None).await;
        assert_eq!(good["status"], "completed");

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn wake_detects_periodic_self_transition_and_scheduler_has_no_churn() {
        let src = r#"
Ctx = record(ticks = field(int, 0))
S = state_space("loop")
chart = statechart(
    id = "periodic_m",
    initial = S.loop,
    context = Ctx(),
    states = {
        S.loop: state(
            on = [transition(event = "NOOP", actions = [raise_event(event = "INNER", delay = 60000)])],
            after = [after(
                delay = 10000,
                outcomes = outcome(
                    target = S.loop,
                    reenter = True,
                    assign = lambda ctx, _ev: update(ctx, ticks = ctx.ticks + 1),
                ),
            )],
        ),
    },
)
"#;
        let chart = starness_starlark::compile_starlark_str("periodic.star", src, Some("chart"))
            .expect("compile periodic chart");
        let sim_clock = Arc::new(crate::engine::SimulatedClock::with_wall_epoch_ms(1_000));
        let scheduler = Arc::new(crate::timer_scheduler::InMemoryTimerScheduler::new());
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart,
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                shutdown: Some(Arc::clone(&shutdown)),
                timer_scheduler: Some(Arc::clone(&scheduler) as Arc<dyn TimerScheduler>),
                clock: Some(Arc::clone(&sim_clock) as Arc<dyn EngineClock>),
                ..ServeOptions::default()
            },
        ));

        let (st, created) = send_http_raw(
            addr,
            "POST",
            "/machines/periodic_m/instances",
            Some(&json!({"id": "p1"})),
        )
        .await;
        assert_eq!(st, 201);
        assert_eq!(created["next_wake_at_epoch_ms"], 11_000);
        let initial_events = scheduler.events().len();
        assert_eq!(initial_events, 1);

        // Unrelated NOOP adds one unnamed raise without churning the existing `after` timer.
        let (st_noop, _) = send_http_raw(
            addr,
            "POST",
            "/machines/periodic_m/instances/p1/events/NOOP",
            None,
        )
        .await;
        assert_eq!(st_noop, 200);
        assert_eq!(scheduler.events().len(), 2, "only the new raise should schedule");
        assert!(
            !scheduler
                .events()
                .iter()
                .any(|e| matches!(e, crate::TimerSchedulerEvent::Cancel { .. })),
            "unrelated event must not cancel existing timers"
        );

        // Advance past 11_000 -> periodic self-transition fires and moves `next_wake_at_epoch_ms`.
        sim_clock.advance_ms(10_500.0);
        let (st_w, w) = send_http_raw(
            addr,
            "POST",
            "/machines/periodic_m/instances/p1/wake",
            None,
        )
        .await;
        assert_eq!(st_w, 200);
        assert_eq!(w["woke"], true);
        assert_eq!(w["instance"]["context"]["ticks"], 1);
        assert_eq!(w["next_wake_at_epoch_ms"], 21_500);

        // Cancel clears pending wall timers from scheduler even when snapshot is terminal.
        let (st_c, _) = send_http_raw(
            addr,
            "POST",
            "/machines/periodic_m/instances/p1/cancel",
            None,
        )
        .await;
        assert_eq!(st_c, 200);
        assert!(scheduler.pending().is_empty());

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    async fn read_sse_events(
        addr: SocketAddr,
        path_and_query: &str,
        extra_headers: &[(&str, &str)],
    ) -> (u16, Vec<(Option<u64>, Value)>) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut req = format!("GET {path_and_query} HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\nConnection: close\r\n");
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").expect("valid HTTP response");
        let status = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap();
        let mut events = Vec::new();
        let mut cur_id: Option<u64> = None;
        let mut cur_data: Vec<String> = Vec::new();
        for line in body.lines() {
            let line = line.trim_end_matches('\r');
            if line.is_empty() {
                if !cur_data.is_empty() {
                    let parsed: Value = serde_json::from_str(&cur_data.join("\n")).unwrap();
                    events.push((cur_id, parsed));
                    cur_id = None;
                    cur_data.clear();
                }
            } else if let Some(rest) = line.strip_prefix("id:") {
                cur_id = rest.trim().parse::<u64>().ok();
            } else if let Some(rest) = line.strip_prefix("data:") {
                cur_data.push(rest.trim_start().to_owned());
            }
        }
        (status, events)
    }

    #[tokio::test]
    async fn sse_after_and_last_event_id_resume_without_gaps_or_duplicates() {
        let src = r#"
S = state_space("idle", "stepping", "done")
chart = statechart(
    id = "sse_m",
    initial = S.idle,
    context = {"count": 0},
    states = {
        S.idle: state(on = [transition(event = "PING", target = S.stepping)]),
        S.stepping: state(on = [
            transition(event = "PING", target = S.stepping, reenter = True),
            transition(event = "FINISH", target = S.done),
        ]),
        S.done: final_state(output = {"ok": True}),
    },
)
"#;
        let chart =
            starness_starlark::compile_starlark_str("sse_m.star", src, Some("chart")).unwrap();
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart,
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                db: ":memory:".to_owned(),
                shutdown: Some(Arc::clone(&shutdown)),
                ..ServeOptions::default()
            },
        ));

        // Create instance via the generic instances endpoint.
        let (st_create, created) = send_http_raw(
            addr,
            "POST",
            "/machines/sse_m/instances",
            Some(&json!({
                "id": "inst-sse-1",
                "idempotent": true,
                "context": {"count": 1},
            })),
        )
        .await;
        assert_eq!(st_create, 201);
        let inst_id = created["id"].as_str().unwrap().to_owned();

        // Generate several trace records.
        for ev in ["PING", "PING", "FINISH"] {
            let (st_ev, _) = send_http_raw(
                addr,
                "POST",
                &format!("/machines/sse_m/instances/{inst_id}/events/{ev}"),
                None,
            )
            .await;
            assert_eq!(st_ev, 200);
        }

        // Wait briefly for the async trace writer task to flush all records.
        let (st_all, all_events) = {
            let mut last = (0, Vec::new());
            for _ in 0..40 {
                last = read_sse_events(
                    addr,
                    &format!("/machines/sse_m/instances/{inst_id}/trace?follow=false"),
                    &[],
                )
                .await;
                if last.1.len() >= 4 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
            last
        };
        assert_eq!(st_all, 200);
        assert!(all_events.len() >= 4, "got events: {all_events:?}");
        for (id_opt, rec) in &all_events {
            assert_eq!(*id_opt, rec["seq"].as_u64(), "SSE id must match record seq");
        }
        let all_seqs: Vec<u64> = all_events.iter().map(|(id, _)| id.unwrap()).collect();
        let split_seq = all_seqs[1];

        // Resume via `?after=` and assert exact suffix with zero duplicates or gaps.
        let expected_tail: Vec<u64> = all_seqs.into_iter().filter(|&s| s > split_seq).collect();
        let (st_after, after_events) = read_sse_events(
            addr,
            &format!("/machines/sse_m/instances/{inst_id}/trace?follow=false&after={split_seq}"),
            &[],
        )
        .await;
        assert_eq!(st_after, 200);
        let after_seqs: Vec<u64> = after_events.iter().map(|(id, _)| id.unwrap()).collect();
        assert_eq!(after_seqs, expected_tail);

        // Resume via `Last-Event-ID` header.
        let (st_hdr, hdr_events) = read_sse_events(
            addr,
            &format!("/machines/sse_m/instances/{inst_id}/trace?follow=false"),
            &[("Last-Event-ID", &split_seq.to_string())],
        )
        .await;
        assert_eq!(st_hdr, 200);
        let hdr_seqs: Vec<u64> = hdr_events.iter().map(|(id, _)| id.unwrap()).collect();
        assert_eq!(hdr_seqs, expected_tail);

        // `?after=` takes precedence over `Last-Event-ID`.
        let higher_seq = expected_tail[0];
        let (st_prec, prec_events) = read_sse_events(
            addr,
            &format!("/machines/sse_m/instances/{inst_id}/trace?follow=false&after={higher_seq}"),
            &[("Last-Event-ID", "0")],
        )
        .await;
        assert_eq!(st_prec, 200);
        let prec_seqs: Vec<u64> = prec_events.iter().map(|(id, _)| id.unwrap()).collect();
        assert_eq!(
            prec_seqs,
            expected_tail
                .iter()
                .copied()
                .filter(|&s| s > higher_seq)
                .collect::<Vec<_>>()
        );

        // JSONL parity: `?format=jsonl&after=<split_seq>` returns the exact same suffix.
        let mut jsonl_stream = TcpStream::connect(addr).await.unwrap();
        let jsonl_req = format!(
            "GET /machines/sse_m/instances/{inst_id}/trace?follow=false&format=jsonl&after={split_seq} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        );
        jsonl_stream.write_all(jsonl_req.as_bytes()).await.unwrap();
        let mut raw_jsonl = String::new();
        jsonl_stream.read_to_string(&mut raw_jsonl).await.unwrap();
        let (j_head, j_body) = raw_jsonl.split_once("\r\n\r\n").unwrap();
        assert!(j_head.starts_with("HTTP/1.1 200 OK"), "got: {j_head}");
        let jsonl_seqs: Vec<u64> = j_body
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(jsonl_seqs, expected_tail);

        // Malformed `?after=` fails closed with 400 Bad Request instead of silently falling back to 0.
        for bad in ["not-a-number", "-1", ""] {
            let (st_bad, body_bad) = send_http_raw(
                addr,
                "GET",
                &format!("/machines/sse_m/instances/{inst_id}/trace?follow=false&after={bad}"),
                None,
            )
            .await;
            assert_eq!(st_bad, 400, "bad after={bad:?} returned {st_bad}: {body_bad}");
        }

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn sse_trace_follows_parked_non_terminal_instance_until_woken_and_completed() {
        let src = r#"
S = state_space("waiting", "done")
chart = statechart(
    id = "parked_sse",
    initial = S.waiting,
    context = {"step": 0},
    states = {
        S.waiting: state(on = [transition(event = "COMPLETE", target = S.done)]),
        S.done: final_state(output = {"ok": True}),
    },
)
"#;
        let chart =
            starness_starlark::compile_starlark_str("parked_sse.star", src, Some("chart")).unwrap();
        let store = Arc::new(SqliteStore::open(":memory:").unwrap());
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart,
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                db: ":memory:".to_owned(),
                instance_store: Some(Arc::clone(&store) as Arc<dyn InstanceStore>),
                shutdown: Some(Arc::clone(&shutdown)),
                ..ServeOptions::default()
            },
        ));

        // Wait until the server is accepting requests so startup rehydration has finished.
        for _ in 0..40 {
            if TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let (st_health, _) = send_http_raw(addr, "GET", "/health", None).await;
        assert_eq!(st_health, 200);

        // Insert parked instance after startup so it exists in SQLite but NOT in `live_instances`.
        let parked = InstanceSnapshot {
            machine: "parked_sse".to_owned(),
            id: "parked-1".to_owned(),
            status: InstanceStatus::Waiting,
            active_states: vec!["waiting".to_owned()],
            context: json!({"step": 1}),
            output: Value::Null,
            error: None,
            done: false,
            history: std::collections::HashMap::new(),
            deep_history: std::collections::HashMap::new(),
            pending_timers: Vec::new(),
            pending_raises: Vec::new(),
            next_wake_at_epoch_ms: None,
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        };
        store.upsert_instance(&parked).unwrap();

        // Open SSE stream BEFORE the parked instance is rehydrated into `live_instances`.
        let sse_task = tokio::spawn(read_sse_events(
            addr,
            "/machines/parked_sse/instances/parked-1/trace",
            &[],
        ));

        // Give the server a moment to accept the SSE stream and wait on the parked instance.
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(!sse_task.is_finished(), "SSE stream must stay open for parked non-terminal instance");

        // Send COMPLETE event, waking/rehydrating the instance and finishing it.
        let (st_ev, _) = send_http_raw(
            addr,
            "POST",
            "/machines/parked_sse/instances/parked-1/events/COMPLETE",
            None,
        )
        .await;
        assert_eq!(st_ev, 200);

        let (status, events) = tokio::time::timeout(std::time::Duration::from_secs(5), sse_task)
            .await
            .expect("SSE stream should close once instance completes")
            .unwrap();
        assert_eq!(status, 200);
        assert!(!events.is_empty(), "expected live trace frames after wakeup");
        assert!(
            events.iter().any(|(_, rec)| rec["kind"] == "stopped" || rec["to"] == json!(["done"])),
            "expected completion trace frame, got: {events:?}"
        );

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn sse_trace_closes_parked_follower_on_non_live_cancel_and_purge() {
        let src = r#"
S = state_space("waiting", "done")
chart = statechart(
    id = "parked_close",
    initial = S.waiting,
    context = {},
    states = {
        S.waiting: state(on = [transition(event = "DONE", target = S.done)]),
        S.done: final_state(output = {"ok": True}),
    },
)
"#;
        let chart =
            starness_starlark::compile_starlark_str("parked_close.star", src, Some("chart"))
                .unwrap();
        let store = Arc::new(SqliteStore::open(":memory:").unwrap());
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart,
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                db: ":memory:".to_owned(),
                instance_store: Some(Arc::clone(&store) as Arc<dyn InstanceStore>),
                shutdown: Some(Arc::clone(&shutdown)),
                ..ServeOptions::default()
            },
        ));

        for _ in 0..40 {
            if TcpStream::connect(addr).await.is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(send_http_raw(addr, "GET", "/health", None).await.0, 200);

        for id in ["parked-cancel", "parked-purge"] {
            store
                .upsert_instance(&InstanceSnapshot {
                    machine: "parked_close".to_owned(),
                    id: id.to_owned(),
                    status: InstanceStatus::Waiting,
                    active_states: vec!["waiting".to_owned()],
                    context: json!({}),
                    output: Value::Null,
                    error: None,
                    done: false,
                    history: std::collections::HashMap::new(),
                    deep_history: std::collections::HashMap::new(),
                    pending_timers: Vec::new(),
                    pending_raises: Vec::new(),
                    next_wake_at_epoch_ms: None,
                    created_at_ms: 1_000,
                    updated_at_ms: 1_000,
                })
                .unwrap();
        }

        let sse_cancel = tokio::spawn(read_sse_events(
            addr,
            "/machines/parked_close/instances/parked-cancel/trace",
            &[],
        ));
        let sse_purge = tokio::spawn(read_sse_events(
            addr,
            "/machines/parked_close/instances/parked-purge/trace",
            &[],
        ));

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        assert!(!sse_cancel.is_finished());
        assert!(!sse_purge.is_finished());

        let (st_c, _) = send_http_raw(
            addr,
            "DELETE",
            "/machines/parked_close/instances/parked-cancel",
            None,
        )
        .await;
        assert_eq!(st_c, 200);
        // Under opt-in terminal-only purge, purging a non-terminal parked instance fails closed;
        // cancelling it closes the parked SSE follower cleanly and allows subsequent purge.
        let (st_p_reject, _) = send_http_raw(
            addr,
            "DELETE",
            "/machines/parked_close/instances/parked-purge?purge=true",
            None,
        )
        .await;
        assert_eq!(st_p_reject, 403);
        let (st_p_cancel, _) = send_http_raw(
            addr,
            "DELETE",
            "/machines/parked_close/instances/parked-purge",
            None,
        )
        .await;
        assert_eq!(st_p_cancel, 200);

        let (st_sse_c, _) = tokio::time::timeout(std::time::Duration::from_secs(3), sse_cancel)
            .await
            .expect("parked SSE follower must close on non-live cancel")
            .unwrap();
        assert_eq!(st_sse_c, 200);
        let (st_sse_p, _) = tokio::time::timeout(std::time::Duration::from_secs(3), sse_purge)
            .await
            .expect("parked SSE follower must close on non-live purge")
            .unwrap();
        assert_eq!(st_sse_p, 200);

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_refuses_unauthenticated_non_loopback_bind_unless_configured() {
        let (listener, _addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let err = serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("m_guard"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: "0.0.0.0:0".to_owned(),
                ..ServeOptions::default()
            },
        )
        .await
        .expect_err("non-loopback bind without auth must fail closed");
        let msg = format!("{err:#}");
        assert!(msg.contains("STARNESS_SERVE_TOKEN"), "unexpected error: {msg}");

        // Allowed when allow_unauthenticated_remote is true.
        let (listener2, addr2) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown2 = Arc::new(Notify::new());
        let opts2 = ServeOptions {
            bind_addr: "0.0.0.0:0".to_owned(),
            allow_unauthenticated_remote: true,
            shutdown: Some(Arc::clone(&shutdown2)),
            ..ServeOptions::default()
        };
        let t2 = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("m_guard"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener2,
            opts2,
        ));
        let (h2, _, _) = send_http_bytes(addr2, "GET", "/health", &[], &[]).await;
        assert_eq!(h2, 200);
        shutdown2.notify_one();
        t2.await.unwrap().unwrap();

        // Allowed when an authenticator is provided.
        let (listener3, addr3) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown3 = Arc::new(Notify::new());
        let opts3 = ServeOptions {
            bind_addr: "0.0.0.0:0".to_owned(),
            authenticator: Some(Arc::new(crate::BearerTokenAuthenticator::from_str_secret(
                "tok",
            ))),
            shutdown: Some(Arc::clone(&shutdown3)),
            ..ServeOptions::default()
        };
        let t3 = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("m_guard"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener3,
            opts3,
        ));
        let (h3, _, _) = send_http_bytes(addr3, "GET", "/health", &[], &[]).await;
        assert_eq!(h3, 200);
        shutdown3.notify_one();
        t3.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_enforces_bearer_auth_and_keeps_health_and_ui_public() {
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("auth_m"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                shutdown: Some(Arc::clone(&shutdown)),
                authenticator: Some(Arc::new(crate::BearerTokenAuthenticator::from_str_secret(
                    "super-secret-token",
                ))),
                ..ServeOptions::default()
            },
        ));

        // Public endpoints remain accessible without token.
        let (h_st, _, _) = send_http_bytes(addr, "GET", "/health", &[], &[]).await;
        assert_eq!(h_st, 200);
        let (ui_st, _, _) = send_http_bytes(addr, "GET", "/ui", &[], &[]).await;
        assert_eq!(ui_st, 200);

        let auth_hdr = [("Authorization", "Bearer super-secret-token")];
        let bad_hdr = [("Authorization", "Bearer wrong-token")];

        // Protected endpoints reject missing and wrong tokens with 401 + WWW-Authenticate.
        for (method, path) in [
            ("GET", "/machines"),
            ("POST", "/machines/auth_m/instances"),
            ("GET", "/trace?follow=false"),
            ("POST", "/internal/timers/tick"),
        ] {
            let (st_miss, hdrs_miss, _) = send_http_bytes(addr, method, path, &[], &[]).await;
            assert_eq!(st_miss, 401, "{method} {path} should 401 without token");
            assert!(
                hdrs_miss
                    .iter()
                    .any(|(k, v)| k == "www-authenticate" && v.starts_with("Bearer")),
                "missing WWW-Authenticate on {method} {path}: {hdrs_miss:?}"
            );
            let (st_bad, _, _) = send_http_bytes(addr, method, path, &bad_hdr, &[]).await;
            assert_eq!(st_bad, 401, "{method} {path} should 401 with wrong token");
        }

        // Valid token succeeds across all API routes including blob upload/list/download.
        let (m_st, _, _) = send_http_bytes(addr, "GET", "/machines", &auth_hdr, &[]).await;
        assert_eq!(m_st, 200);
        let (c_st, _, _) = send_http_bytes(
            addr,
            "POST",
            "/machines/auth_m/instances",
            &[
                ("Authorization", "Bearer super-secret-token"),
                ("Content-Type", "application/json"),
            ],
            br#"{"id":"i1"}"#,
        )
        .await;
        assert_eq!(c_st, 201);

        let (up_miss, _, _) = send_http_bytes(
            addr,
            "POST",
            "/machines/auth_m/instances/i1/files",
            &[("X-Filename", "a.txt")],
            b"hello",
        )
        .await;
        assert_eq!(up_miss, 401);

        let (up_st, _, up_body) = send_http_bytes(
            addr,
            "POST",
            "/machines/auth_m/instances/i1/files",
            &[
                ("Authorization", "Bearer super-secret-token"),
                ("X-Filename", "a.txt"),
            ],
            b"hello",
        )
        .await;
        assert_eq!(up_st, 201);
        let blob: crate::BlobRef = serde_json::from_slice(&up_body).unwrap();

        let (ls_st, _, _) = send_http_bytes(
            addr,
            "GET",
            "/machines/auth_m/instances/i1/files",
            &auth_hdr,
            &[],
        )
        .await;
        assert_eq!(ls_st, 200);
        let dl_path = format!("/machines/auth_m/instances/i1/files/{}", blob.blob_id);
        let (dl_miss, _, _) = send_http_bytes(addr, "GET", &dl_path, &[], &[]).await;
        assert_eq!(dl_miss, 401);
        let (dl_ok, _, dl_body) = send_http_bytes(addr, "GET", &dl_path, &auth_hdr, &[]).await;
        assert_eq!(dl_ok, 200);
        assert_eq!(dl_body, b"hello");

        let (tr_st, _, _) =
            send_http_bytes(addr, "GET", "/trace?follow=false", &auth_hdr, &[]).await;
        assert_eq!(tr_st, 200);
        let (tick_st, _, _) =
            send_http_bytes(addr, "POST", "/internal/timers/tick", &auth_hdr, &[]).await;
        assert_eq!(tick_st, 200);

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_custom_authenticator_enforces_rbac_forbidden() {
        #[derive(Debug)]
        struct ReadAndCancelOnly;
        impl crate::ServeAuthenticator for ReadAndCancelOnly {
            fn authenticate(
                &self,
                req: &crate::AuthRequest<'_>,
            ) -> Result<crate::AuthIdentity, crate::AuthError> {
                match req.action {
                    crate::AuthAction::Read
                    | crate::AuthAction::CancelInstance
                    | crate::AuthAction::DispatchEvent
                    | crate::AuthAction::UploadBlob => Ok(crate::AuthIdentity {
                        subject: "operator".to_owned(),
                    }),
                    crate::AuthAction::DownloadBlob | crate::AuthAction::PurgeInstance => {
                        Err(crate::AuthError::Forbidden("action denied by policy".to_owned()))
                    }
                    _ => Err(crate::AuthError::Unauthorized("denied".to_owned())),
                }
            }
        }

        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("rbac_m"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                shutdown: Some(Arc::clone(&shutdown)),
                authenticator: Some(Arc::new(ReadAndCancelOnly)),
                allow_purge: true,
                ..ServeOptions::default()
            },
        ));

        let (c_st, _, _) = send_http_bytes(
            addr,
            "POST",
            "/machines/rbac_m/instances",
            &[("Content-Type", "application/json")],
            br#"{"id":"i1"}"#,
        )
        .await;
        assert_eq!(c_st, 201);

        let (up_st, _, up_body) = send_http_bytes(
            addr,
            "POST",
            "/machines/rbac_m/instances/i1/files",
            &[("X-Filename", "secret.txt")],
            b"classified",
        )
        .await;
        assert_eq!(up_st, 201);
        let blob: crate::BlobRef = serde_json::from_slice(&up_body).unwrap();

        let (dl_st, _, _) = send_http_bytes(
            addr,
            "GET",
            &format!("/machines/rbac_m/instances/i1/files/{}", blob.blob_id),
            &[],
            &[],
        )
        .await;
        assert_eq!(dl_st, 403);

        let (cancel_st, _, _) =
            send_http_bytes(addr, "DELETE", "/machines/rbac_m/instances/i1", &[], &[]).await;
        assert_eq!(cancel_st, 200);

        let (purge_st, _, _) = send_http_bytes(
            addr,
            "DELETE",
            "/machines/rbac_m/instances/i1?purge=true",
            &[],
            &[],
        )
        .await;
        assert_eq!(purge_st, 403);

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_cors_is_same_origin_by_default_and_honors_allowlist() {
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("cors_m"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                shutdown: Some(Arc::clone(&shutdown)),
                cors_allowed_origins: vec!["https://app.example".to_owned()],
                ..ServeOptions::default()
            },
        ));

        // Disallowed origin gets NO Access-Control-Allow-Origin on GET or OPTIONS.
        let evil = [("Origin", "https://evil.example")];
        let (g1, h1, _) = send_http_bytes(addr, "GET", "/machines", &evil, &[]).await;
        assert_eq!(g1, 200);
        assert!(
            !h1.iter().any(|(k, _)| k == "access-control-allow-origin"),
            "unexpected CORS header for disallowed origin: {h1:?}"
        );
        let (o1, oh1, _) = send_http_bytes(addr, "OPTIONS", "/machines", &evil, &[]).await;
        assert_eq!(o1, 204);
        assert!(
            !oh1.iter().any(|(k, _)| k == "access-control-allow-origin"),
            "unexpected CORS header on OPTIONS for disallowed origin: {oh1:?}"
        );

        // Allowlisted origin gets reflected ACAO + Vary: Origin, and Authorization in OPTIONS.
        let good = [("Origin", "https://app.example")];
        let (g2, h2, _) = send_http_bytes(addr, "GET", "/machines", &good, &[]).await;
        assert_eq!(g2, 200);
        assert!(
            h2.iter()
                .any(|(k, v)| k == "access-control-allow-origin" && v == "https://app.example"),
            "missing ACAO for allowlisted origin: {h2:?}"
        );
        assert!(
            h2.iter().any(|(k, v)| k == "vary" && v == "Origin"),
            "missing Vary: Origin: {h2:?}"
        );
        let (o2, oh2, _) = send_http_bytes(addr, "OPTIONS", "/machines", &good, &[]).await;
        assert_eq!(o2, 204);
        assert!(
            oh2.iter()
                .any(|(k, v)| k == "access-control-allow-origin" && v == "https://app.example")
        );
        assert!(
            oh2.iter()
                .any(|(k, v)| k == "access-control-allow-headers" && v.contains("Authorization")),
            "missing Authorization in Allow-Headers: {oh2:?}"
        );

        // No Origin header -> no ACAO emitted.
        let (g3, h3, _) = send_http_bytes(addr, "GET", "/machines", &[], &[]).await;
        assert_eq!(g3, 200);
        assert!(!h3.iter().any(|(k, _)| k == "access-control-allow-origin"));

        shutdown.notify_waiters();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_purge_is_opt_in_terminal_only_and_recovers_via_outbox_on_restart() {
        use futures::TryStreamExt as _;
        use object_store::ObjectStore as _;

        #[derive(Debug)]
        struct ToggleFailStore {
            inner: Arc<dyn object_store::ObjectStore>,
            fail_delete: Arc<AtomicBool>,
        }
        impl std::fmt::Display for ToggleFailStore {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "ToggleFailStore")
            }
        }
        #[async_trait::async_trait]
        impl object_store::ObjectStore for ToggleFailStore {
            async fn put_opts(
                &self,
                loc: &object_store::path::Path,
                payload: object_store::PutPayload,
                opts: object_store::PutOptions,
            ) -> object_store::Result<object_store::PutResult> {
                self.inner.put_opts(loc, payload, opts).await
            }
            async fn put_multipart_opts(
                &self,
                loc: &object_store::path::Path,
                opts: object_store::PutMultipartOptions,
            ) -> object_store::Result<Box<dyn object_store::MultipartUpload>> {
                self.inner.put_multipart_opts(loc, opts).await
            }
            async fn get_opts(
                &self,
                loc: &object_store::path::Path,
                opts: object_store::GetOptions,
            ) -> object_store::Result<object_store::GetResult> {
                self.inner.get_opts(loc, opts).await
            }
            fn delete_stream(
                &self,
                locs: futures::stream::BoxStream<
                    'static,
                    object_store::Result<object_store::path::Path>,
                >,
            ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::path::Path>>
            {
                use futures::StreamExt as _;
                use object_store::ObjectStoreExt as _;
                let inner = Arc::clone(&self.inner);
                let fail = Arc::clone(&self.fail_delete);
                locs.then(move |res| {
                    let inner = Arc::clone(&inner);
                    let fail = Arc::clone(&fail);
                    async move {
                        let loc = res?;
                        if fail.load(Ordering::SeqCst) {
                            return Err(object_store::Error::Generic {
                                store: "toggle",
                                source: Box::new(std::io::Error::other("transient outage")),
                            });
                        }
                        inner.delete(&loc).await?;
                        Ok(loc)
                    }
                })
                .boxed()
            }
            fn list(
                &self,
                prefix: Option<&object_store::path::Path>,
            ) -> futures::stream::BoxStream<'static, object_store::Result<object_store::ObjectMeta>>
            {
                self.inner.list(prefix)
            }
            async fn list_with_delimiter(
                &self,
                prefix: Option<&object_store::path::Path>,
            ) -> object_store::Result<object_store::ListResult> {
                self.inner.list_with_delimiter(prefix).await
            }
            async fn copy_opts(
                &self,
                from: &object_store::path::Path,
                to: &object_store::path::Path,
                options: object_store::CopyOptions,
            ) -> object_store::Result<()> {
                self.inner.copy_opts(from, to, options).await
            }
        }

        // 1. Default allow_purge: false rejects purge with 403 leaving instance & blobs intact.
        let store: Arc<dyn InstanceStore> = Arc::new(SqliteStore::open(":memory:").unwrap());
        let mem: Arc<dyn object_store::ObjectStore> =
            Arc::new(object_store::memory::InMemory::new());
        let fail_flag = Arc::new(AtomicBool::new(false));
        let flaky: Arc<dyn object_store::ObjectStore> = Arc::new(ToggleFailStore {
            inner: Arc::clone(&mem),
            fail_delete: Arc::clone(&fail_flag),
        });

        let (l1, addr1) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let s1 = Arc::new(Notify::new());
        let t1 = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("purge_m"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            l1,
            ServeOptions {
                bind_addr: addr1.to_string(),
                shutdown: Some(Arc::clone(&s1)),
                instance_store: Some(Arc::clone(&store)),
                object_store: Some(Arc::clone(&flaky)),
                ..ServeOptions::default()
            },
        ));
        let (c_st, _, _) = send_http_bytes(
            addr1,
            "POST",
            "/machines/purge_m/instances",
            &[("Content-Type", "application/json")],
            br#"{"id":"i1"}"#,
        )
        .await;
        assert_eq!(c_st, 201);
        let (up_st, _, _) = send_http_bytes(
            addr1,
            "POST",
            "/machines/purge_m/instances/i1/files",
            &[("X-Filename", "keep.bin")],
            b"important",
        )
        .await;
        assert_eq!(up_st, 201);
        let (deny_st, _, _) = send_http_bytes(
            addr1,
            "DELETE",
            "/machines/purge_m/instances/i1?purge=true",
            &[],
            &[],
        )
        .await;
        assert_eq!(deny_st, 403);
        assert!(store.get_instance("purge_m", "i1").unwrap().is_some());
        assert_eq!(store.list_blobs("purge_m", "i1").unwrap().len(), 1);
        s1.notify_waiters();
        t1.await.unwrap().unwrap();

        // 2. Restart with allow_purge: true and simulate transient object delete failure.
        let (l2, addr2) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let s2 = Arc::new(Notify::new());
        let t2 = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("purge_m"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            l2,
            ServeOptions {
                bind_addr: addr2.to_string(),
                shutdown: Some(Arc::clone(&s2)),
                instance_store: Some(Arc::clone(&store)),
                object_store: Some(Arc::clone(&flaky)),
                allow_purge: true,
                ..ServeOptions::default()
            },
        ));
        // Live waiting instance must return 409 without cancelling it.
        let (live_purge_st, _, _) = send_http_bytes(
            addr2,
            "DELETE",
            "/machines/purge_m/instances/i1?purge=true",
            &[],
            &[],
        )
        .await;
        assert_eq!(live_purge_st, 409);
        assert_eq!(
            store.get_instance("purge_m", "i1").unwrap().unwrap().status,
            InstanceStatus::Waiting
        );

        // Cancel first, then purge while ObjectStore delete fails transiently.
        let (cancel_st, _, _) =
            send_http_bytes(addr2, "DELETE", "/machines/purge_m/instances/i1", &[], &[]).await;
        assert_eq!(cancel_st, 200);
        fail_flag.store(true, Ordering::SeqCst);
        let (purge_st, _, _) = send_http_bytes(
            addr2,
            "DELETE",
            "/machines/purge_m/instances/i1?purge=true",
            &[],
            &[],
        )
        .await;
        assert_eq!(purge_st, 200);
        // DB rows are gone, outbox retains key, raw object still awaits sweep.
        assert!(store.get_instance("purge_m", "i1").unwrap().is_none());
        assert_eq!(store.list_pending_blob_deletes(100).unwrap().len(), 1);
        assert_eq!(
            mem.list(None).try_collect::<Vec<_>>().await.unwrap().len(),
            1
        );
        s2.notify_waiters();
        t2.await.unwrap().unwrap();

        // 3. ObjectStore recovers; restarting serve drains the outbox automatically.
        fail_flag.store(false, Ordering::SeqCst);
        let (l3, addr3) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let s3 = Arc::new(Notify::new());
        let t3 = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("purge_m"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            l3,
            ServeOptions {
                bind_addr: addr3.to_string(),
                shutdown: Some(Arc::clone(&s3)),
                instance_store: Some(Arc::clone(&store)),
                object_store: Some(Arc::clone(&flaky)),
                allow_purge: true,
                ..ServeOptions::default()
            },
        ));
        let (h3_st, _, _) = send_http_bytes(addr3, "GET", "/health", &[], &[]).await;
        assert_eq!(h3_st, 200);
        assert!(store.list_pending_blob_deletes(100).unwrap().is_empty());
        assert!(
            mem.list(None)
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
                .is_empty()
        );
        s3.notify_one();
        t3.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_hardens_host_header_crlf_health_wildcard_cors_and_terminal_uploads() {
        // 1. Unauthenticated loopback bind rejects non-loopback Host headers (DNS rebinding guard)
        //    and allows reading blobs from terminal instances while rejecting new uploads.
        let (l1, addr1) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let s1 = Arc::new(Notify::new());
        let t1 = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("sec_m"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            l1,
            ServeOptions {
                bind_addr: addr1.to_string(),
                shutdown: Some(Arc::clone(&s1)),
                cors_allowed_origins: vec!["*".to_owned()],
                ..ServeOptions::default()
            },
        ));

        let (rebinding_st, _, _) = send_http_bytes(
            addr1,
            "GET",
            "/health",
            &[("Host", "evil.example:8080")],
            &[],
        )
        .await;
        assert_eq!(rebinding_st, 403);

        // Wildcard CORS returns literal "*" instead of reflecting Origin.
        let (wc_st, wc_headers, _) = send_http_bytes(
            addr1,
            "GET",
            "/health",
            &[("Origin", "https://random.example")],
            &[],
        )
        .await;
        assert_eq!(wc_st, 200);
        assert!(
            wc_headers
                .iter()
                .any(|(k, v)| k == "access-control-allow-origin" && v == "*"),
            "wildcard CORS must emit literal '*', got: {wc_headers:?}"
        );

        // Invalid header containing raw CR in value returns 400.
        let mut raw_stream = tokio::net::TcpStream::connect(addr1).await.unwrap();
        raw_stream
            .write_all(
                b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Bad: a\rb\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut raw_resp = String::new();
        raw_stream.read_to_string(&mut raw_resp).await.unwrap();
        assert!(
            raw_resp.starts_with("HTTP/1.1 400 "),
            "expected 400 for CR in header, got: {raw_resp:?}"
        );

        // Upload before cancel succeeds; after cancel, POST fails 409 while GET list/download stay 200.
        let (c_st, _, _) = send_http_bytes(
            addr1,
            "POST",
            "/machines/sec_m/instances",
            &[("Content-Type", "application/json")],
            br#"{"id":"i1"}"#,
        )
        .await;
        assert_eq!(c_st, 201);
        let (up1_st, _, up1_body) = send_http_bytes(
            addr1,
            "POST",
            "/machines/sec_m/instances/i1/files",
            &[("X-Filename", "report.txt")],
            b"ok-bytes",
        )
        .await;
        assert_eq!(up1_st, 201);
        let blob: crate::BlobRef = serde_json::from_slice(&up1_body).unwrap();

        let (cancel_st, _, _) =
            send_http_bytes(addr1, "DELETE", "/machines/sec_m/instances/i1", &[], &[]).await;
        assert_eq!(cancel_st, 200);

        let (up2_st, _, _) = send_http_bytes(
            addr1,
            "POST",
            "/machines/sec_m/instances/i1/files",
            &[("X-Filename", "late.txt")],
            b"nope",
        )
        .await;
        assert_eq!(up2_st, 409);

        let (list_st, _, list_body) =
            send_http_bytes(addr1, "GET", "/machines/sec_m/instances/i1/files", &[], &[]).await;
        assert_eq!(list_st, 200);
        assert!(String::from_utf8_lossy(&list_body).contains(&blob.blob_id));

        let (dl_st, dl_headers, dl_body) = send_http_bytes(
            addr1,
            "GET",
            &format!("/machines/sec_m/instances/i1/files/{}", blob.blob_id),
            &[],
            &[],
        )
        .await;
        assert_eq!(dl_st, 200);
        assert_eq!(dl_body, b"ok-bytes");
        assert!(
            dl_headers.iter().any(|(k, v)| {
                k == "access-control-expose-headers"
                    && v.to_ascii_lowercase().contains("content-disposition")
            }),
            "missing Access-Control-Expose-Headers on file download: {dl_headers:?}"
        );

        s1.notify_waiters();
        t1.await.unwrap().unwrap();

        // 2. Authenticated server redacts /health for unauthenticated callers.
        let (l2, addr2) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let s2 = Arc::new(Notify::new());
        let t2 = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("auth_health_m"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            l2,
            ServeOptions {
                bind_addr: addr2.to_string(),
                shutdown: Some(Arc::clone(&s2)),
                authenticator: Some(Arc::new(crate::BearerTokenAuthenticator::new(
                    secrecy::SecretString::from("tok-health".to_owned()),
                ))),
                ..ServeOptions::default()
            },
        ));

        let (h_unauth_st, _, h_unauth_body) =
            send_http_bytes(addr2, "GET", "/health", &[], &[]).await;
        assert_eq!(h_unauth_st, 200);
        let h_unauth_json: Value = serde_json::from_slice(&h_unauth_body).unwrap();
        assert_eq!(h_unauth_json, json!({ "ok": true }));

        let (h_auth_st, _, h_auth_body) = send_http_bytes(
            addr2,
            "GET",
            "/health",
            &[("Authorization", "Bearer tok-health")],
            &[],
        )
        .await;
        assert_eq!(h_auth_st, 200);
        let h_auth_json: Value = serde_json::from_slice(&h_auth_body).unwrap();
        assert_eq!(h_auth_json["ok"], true);
        assert!(h_auth_json.get("machines").is_some());

        s2.notify_waiters();
        t2.await.unwrap().unwrap();
    }

    #[test]
    fn loopback_host_header_handles_ipv4_ipv6_ports_and_spoofs() {
        assert!(is_loopback_host_header("localhost"));
        assert!(is_loopback_host_header("LOCALHOST:8080"));
        assert!(is_loopback_host_header("127.0.0.1:8080"));
        assert!(is_loopback_host_header("[::1]:8080"));
        assert!(is_loopback_host_header("[::1]"));
        assert!(!is_loopback_host_header("evil.example"));
        assert!(!is_loopback_host_header("localhost.evil.example"));
        assert!(!is_loopback_host_header("[::1]evil"));
    }

    #[tokio::test]
    async fn hyper_accepts_chunked_bodies_rejects_unauth_before_body_and_caps_at_16_mib() {
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let server_task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: simple_wait_chart("chunk_m"),
                callbacks: HostCallbacks::default(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                shutdown: Some(Arc::clone(&shutdown)),
                authenticator: Some(Arc::new(crate::BearerTokenAuthenticator::new(
                    secrecy::SecretString::from("tok-chunk".to_owned()),
                ))),
                ..ServeOptions::default()
            },
        ));

        let mut unauth_stream = TcpStream::connect(addr).await.unwrap();
        unauth_stream
            .write_all(
                b"POST /machines/chunk_m/instances HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
        let mut unauth_buf = vec![0_u8; 2048];
        let n = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            unauth_stream.read(&mut unauth_buf),
        )
        .await
        .expect("pre-body 401 should arrive before any chunk is sent")
        .unwrap();
        let unauth_resp = String::from_utf8_lossy(&unauth_buf[..n]);
        assert!(
            unauth_resp.starts_with("HTTP/1.1 401 "),
            "expected pre-body 401, got: {unauth_resp:?}"
        );
        drop(unauth_stream);

        let mut chunk_stream = TcpStream::connect(addr).await.unwrap();
        let part1 = br#"{"id":"chunk-1","#;
        let part2 = br#""context":{"count":7}}"#;
        let raw_req = format!(
            "POST /machines/chunk_m/instances HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok-chunk\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            part1.len(),
            std::str::from_utf8(part1).unwrap(),
            part2.len(),
            std::str::from_utf8(part2).unwrap(),
        );
        chunk_stream.write_all(raw_req.as_bytes()).await.unwrap();
        let mut chunk_resp = String::new();
        chunk_stream.read_to_string(&mut chunk_resp).await.unwrap();
        assert!(
            chunk_resp.starts_with("HTTP/1.1 201 "),
            "expected 201 for chunked instance create, got: {chunk_resp:?}"
        );
        let (_, body_str) = chunk_resp.split_once("\r\n\r\n").unwrap();
        let created: Value = serde_json::from_str(body_str).unwrap();
        assert_eq!(created["id"], "chunk-1");
        assert_eq!(created["context"]["count"], 7);

        let mut blob_stream = TcpStream::connect(addr).await.unwrap();
        blob_stream
            .write_all(
                b"POST /machines/chunk_m/instances/chunk-1/files HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok-chunk\r\nX-Filename: chunked.txt\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n-world\r\n0\r\n\r\n",
            )
            .await
            .unwrap();
        let mut blob_resp = String::new();
        blob_stream.read_to_string(&mut blob_resp).await.unwrap();
        assert!(
            blob_resp.starts_with("HTTP/1.1 201 "),
            "expected 201 for chunked file upload, got: {blob_resp:?}"
        );
        let (_, blob_json_str) = blob_resp.split_once("\r\n\r\n").unwrap();
        let blob_ref: crate::BlobRef = serde_json::from_str(blob_json_str).unwrap();
        assert_eq!(blob_ref.size, 11);

        let mut huge_stream = TcpStream::connect(addr).await.unwrap();
        huge_stream
            .write_all(
                b"POST /machines/chunk_m/instances/chunk-1/files HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer tok-chunk\r\nX-Filename: huge.bin\r\nTransfer-Encoding: chunked\r\n\r\n",
            )
            .await
            .unwrap();
        let one_mib = vec![b'a'; 1024 * 1024];
        let chunk_hdr = format!("{:x}\r\n", one_mib.len());
        for _ in 0..17 {
            if huge_stream.write_all(chunk_hdr.as_bytes()).await.is_err() {
                break;
            }
            if huge_stream.write_all(&one_mib).await.is_err() {
                break;
            }
            if huge_stream.write_all(b"\r\n").await.is_err() {
                break;
            }
        }
        let mut huge_buf = vec![0_u8; 4096];
        let hn = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            huge_stream.read(&mut huge_buf),
        )
        .await
        .expect("413 response should arrive once 16 MiB cap is exceeded")
        .unwrap();
        let huge_resp = String::from_utf8_lossy(&huge_buf[..hn]);
        assert!(
            huge_resp.starts_with("HTTP/1.1 413 "),
            "expected 413 for >16 MiB chunked upload, got: {huge_resp:?}"
        );

        shutdown.notify_waiters();
        server_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn reload_swaps_catalog_atomically_preserves_live_actors_blobs_and_rejects_bad_star() {
        let dir = std::env::temp_dir().join(format!(
            "starness-test-reload-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("reload.db");
        let star_path = dir.join("flow.star");
        let ui_path = dir.join("flow.ui.json");

        let v1_star = r#"
S = state_space("review", "done")
chart = statechart(
    id = "flow",
    initial = S.review,
    context = {"version": 1},
    states = {
        S.review: state(on = [transition(event = "APPROVE", target = S.done)]),
        S.done: final_state(),
    },
)
"#;
        let v1_ui = r#"{
  "machine": "flow",
  "views": {
    "review": {
      "root": "card",
      "elements": {
        "card": { "type": "Card", "props": { "title": "Review v1" } }
      }
    }
  }
}"#;
        std::fs::write(&star_path, v1_star).unwrap();
        std::fs::write(&ui_path, v1_ui).unwrap();

        let compiled_v1 = starness_starlark::compile_starlark_file(&star_path, None).unwrap();
        let sheet_v1 = UiViewSheet::from_json_str(v1_ui).unwrap();

        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let server_task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: compiled_v1,
                callbacks: HostCallbacks::with_builtins(),
                ui_sheet: Some(sheet_v1),
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                db: db_path.to_string_lossy().into_owned(),
                shutdown: Some(Arc::clone(&shutdown)),
                reload_paths: vec![dir.clone()],
                authenticator: Some(Arc::new(crate::BearerTokenAuthenticator::new(
                    secrecy::SecretString::from("tok-reload".to_owned()),
                ))),
                ..ServeOptions::default()
            },
        ));

        let auth_hdr = ("Authorization", "Bearer tok-reload");

        let (unauth_rel_st, _, _) = send_http_bytes(addr, "POST", "/reload", &[], &[]).await;
        assert_eq!(unauth_rel_st, 401);

        let (c1_st, _, _) = send_http_bytes(
            addr,
            "POST",
            "/machines/flow/instances",
            &[auth_hdr, ("Content-Type", "application/json")],
            br#"{"id":"live-1"}"#,
        )
        .await;
        assert_eq!(c1_st, 201);

        let (up_st, _, up_body) = send_http_bytes(
            addr,
            "POST",
            "/machines/flow/instances/live-1/files",
            &[auth_hdr, ("X-Filename", "artifact.txt")],
            b"persisted-across-reload",
        )
        .await;
        assert_eq!(up_st, 201);
        let blob: crate::BlobRef = serde_json::from_slice(&up_body).unwrap();

        let (h1_st, _, h1_body) =
            send_http_bytes(addr, "GET", "/health", &[auth_hdr], &[]).await;
        assert_eq!(h1_st, 200);
        let h1: Value = serde_json::from_slice(&h1_body).unwrap();
        assert_eq!(h1["in_flight_invokes"], 0);
        assert!(
            h1["disk_used_bytes"].as_u64().unwrap_or(0) >= 23,
            "expected disk_used_bytes > 0 for SQLite + blob dir, got: {h1}"
        );
        assert_eq!(h1["next_wake_at_epoch_ms"], Value::Null);

        std::fs::write(&star_path, "this is not valid starlark ((((").unwrap();
        let (bad_st, _, bad_body) =
            send_http_bytes(addr, "POST", "/reload", &[auth_hdr], &[]).await;
        assert_eq!(bad_st, 422);
        let bad_json: Value = serde_json::from_slice(&bad_body).unwrap();
        assert_eq!(bad_json["ok"], false);

        let (still_st, _, still_body) =
            send_http_bytes(addr, "GET", "/machines/flow", &[auth_hdr], &[]).await;
        assert_eq!(still_st, 200);
        let still_m: Value = serde_json::from_slice(&still_body).unwrap();
        assert_eq!(still_m["default_context"]["version"], 1);

        let v2_star = r#"
load("helper.star", "VERSION")
S = state_space("triage", "done")
chart = statechart(
    id = "flow",
    initial = S.triage,
    context = {"version": VERSION},
    states = {
        S.triage: state(on = [transition(event = "SHIP", target = S.done)]),
        S.done: final_state(),
    },
)
"#;
        let v2_ui = r#"{
  "machine": "flow",
  "views": {
    "triage": {
      "root": "card",
      "elements": {
        "card": { "type": "Card", "props": { "title": "Triage v2" } }
      }
    }
  }
}"#;
        std::fs::write(dir.join("helper.star"), "VERSION = 2\n").unwrap();
        std::fs::write(&star_path, v2_star).unwrap();
        std::fs::write(&ui_path, v2_ui).unwrap();
        std::fs::write(
            dir.join("extra.star"),
            r#"
S = state_space("idle")
chart = statechart(id = "extra", initial = S.idle, states = {S.idle: state()})
"#,
        )
        .unwrap();

        let (ok_st, _, ok_body) =
            send_http_bytes(addr, "POST", "/reload", &[auth_hdr], &[]).await;
        assert_eq!(ok_st, 200, "reload failed: {}", String::from_utf8_lossy(&ok_body));
        let ok_json: Value = serde_json::from_slice(&ok_body).unwrap();
        assert_eq!(ok_json["ok"], true);
        let reloaded_machines = ok_json["machines"].as_array().unwrap();
        assert!(reloaded_machines.contains(&json!("flow")));
        assert!(reloaded_machines.contains(&json!("extra")));

        let (m2_st, _, m2_body) =
            send_http_bytes(addr, "GET", "/machines/flow", &[auth_hdr], &[]).await;
        assert_eq!(m2_st, 200);
        let m2: Value = serde_json::from_slice(&m2_body).unwrap();
        assert_eq!(m2["initial"], "triage");
        assert_eq!(m2["default_context"]["version"], 2);
        assert_eq!(
            m2["initial_ui"]["elements"]["card"]["props"]["title"],
            "Triage v2"
        );

        let (c2_st, _, c2_body) = send_http_bytes(
            addr,
            "POST",
            "/machines/flow/instances",
            &[auth_hdr, ("Content-Type", "application/json")],
            br#"{"id":"live-2"}"#,
        )
        .await;
        assert_eq!(c2_st, 201);
        let c2: Value = serde_json::from_slice(&c2_body).unwrap();
        assert_eq!(c2["active_states"], json!(["triage"]));

        let (dl_st, _, dl_bytes) = send_http_bytes(
            addr,
            "GET",
            &format!("/machines/flow/instances/live-1/files/{}", blob.blob_id),
            &[auth_hdr],
            &[],
        )
        .await;
        assert_eq!(dl_st, 200);
        assert_eq!(dl_bytes, b"persisted-across-reload");

        let (ev_st, _, ev_body) = send_http_bytes(
            addr,
            "POST",
            "/machines/flow/instances/live-1/events/APPROVE",
            &[auth_hdr],
            &[],
        )
        .await;
        assert_eq!(
            ev_st,
            200,
            "unexpected event response: {}",
            String::from_utf8_lossy(&ev_body)
        );
        let ev_snap: Value = serde_json::from_slice(&ev_body).unwrap();
        assert_eq!(ev_snap["status"], "completed");

        shutdown.notify_waiters();
        server_task.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn keep_awake_hook_acquires_renews_releases_and_tolerates_nonzero_exit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "starness-test-keepawake-{}-{}",
            std::process::id(),
            now_epoch_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("keepawake.log");
        let fail_flag = dir.join("fail.flag");
        let bin_path = dir.join("fake-keep-awake");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> \"{}\"\nif [ -f \"{}\" ]; then\n  echo \"simulated failure\" >&2\n  exit 1\nfi\nexit 0\n",
            log_path.display(),
            fail_flag.display(),
        );
        std::fs::write(&bin_path, script).unwrap();
        let mut perms = std::fs::metadata(&bin_path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin_path, perms).unwrap();

        let chart_src = r#"
S = state_space("working", "done")
chart = statechart(
    id = "work_m",
    initial = S.working,
    states = {
        S.working: state(
            invoke = invoke(
                src = "slow_job",
                on_done = [outcome(target = S.done)],
            ),
        ),
        S.done: final_state(),
    },
)
"#;
        let compiled = starness_starlark::compile_starlark_str("work.star", chart_src, None).unwrap();
        let release_job = Arc::new(Notify::new());
        let job_started = Arc::new(Notify::new());
        let rel_clone = Arc::clone(&release_job);
        let started_clone = Arc::clone(&job_started);
        let callbacks = HostCallbacks::new().on_async_service(
            "slow_job",
            move |_exec, _ctx, _input| {
                let rel = Arc::clone(&rel_clone);
                let st = Arc::clone(&started_clone);
                Box::pin(async move {
                    st.notify_waiters();
                    rel.notified().await;
                    Ok(json!({"ok": true}))
                })
            },
        );

        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let server_task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: compiled,
                callbacks,
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                shutdown: Some(Arc::clone(&shutdown)),
                keep_awake: Some(Arc::new(CommandKeepAwake::new(bin_path.clone()))),
                keep_awake_renew_interval: Some(Duration::from_millis(60)),
                ..ServeOptions::default()
            },
        ));

        let started_fut = job_started.notified();
        let (c_st, _, _) = send_http_bytes(
            addr,
            "POST",
            "/machines/work_m/instances",
            &[("Content-Type", "application/json")],
            br#"{"id":"job-1"}"#,
        )
        .await;
        assert_eq!(c_st, 201);
        tokio::time::timeout(Duration::from_secs(2), started_fut)
            .await
            .expect("slow_job should start");

        let (h_st, _, h_body) = send_http_bytes(addr, "GET", "/health", &[], &[]).await;
        assert_eq!(h_st, 200);
        let h_json: Value = serde_json::from_slice(&h_body).unwrap();
        assert_eq!(h_json["in_flight_invokes"], 1);
        assert_eq!(h_json["disk_used_bytes"], 0);

        tokio::time::sleep(Duration::from_millis(160)).await;
        std::fs::write(&fail_flag, "1").unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        let _ = std::fs::remove_file(&fail_flag);

        release_job.notify_waiters();

        let mut released_seen = false;
        for _ in 0..40 {
            if let Ok(contents) = std::fs::read_to_string(&log_path)
                && contents.lines().any(|l| l.trim() == "release")
            {
                released_seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            released_seen,
            "expected release after invoke completed, log={:?}",
            std::fs::read_to_string(&log_path)
        );

        let lines: Vec<String> = std::fs::read_to_string(&log_path)
            .unwrap()
            .lines()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let hold_count = lines
            .iter()
            .filter(|l| l.as_str() == "acquire")
            .count();
        assert!(
            hold_count >= 2,
            "expected initial acquire plus at least one renewal, got lines: {lines:?}"
        );
        assert_eq!(lines.last().map(String::as_str), Some("release"));

        let (h2_st, _, h2_body) = send_http_bytes(addr, "GET", "/health", &[], &[]).await;
        assert_eq!(h2_st, 200);
        let h2_json: Value = serde_json::from_slice(&h2_body).unwrap();
        assert_eq!(h2_json["in_flight_invokes"], 0);

        shutdown.notify_waiters();
        server_task.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn statecharts_routes_and_accepted_events_schemas_work_with_machines_alias() {
        let src = r#"
S = state_space("review", "approved")
ReviewCtx = record(note = str)

def on_approve(ctx, ev):
    return ReviewCtx(note = ev.get("note", "approved"))

chart = statechart(
    id = "approval_flow",
    initial = S.review,
    context = ReviewCtx(note = ""),
    states = {
        S.review: state(on = [
            transition(event = "APPROVE", target = S.approved, assign = on_approve),
        ]),
        S.approved: final_state(),
    },
)
"#;
        let compiled =
            starness_starlark::compile_starlark_str("approval_flow.star", src, Some("chart"))
                .unwrap();
        let (listener, addr) = bind_serve_listener("127.0.0.1:0").await.unwrap();
        let shutdown = Arc::new(Notify::new());
        let server_task = tokio::spawn(serve_charts_http(
            vec![ServeDefinition {
                chart: compiled,
                callbacks: HostCallbacks::new(),
                ui_sheet: None,
            }],
            listener,
            ServeOptions {
                bind_addr: addr.to_string(),
                shutdown: Some(Arc::clone(&shutdown)),
                ..ServeOptions::default()
            },
        ));

        let (list_st, _, list_body) = send_http_bytes(addr, "GET", "/statecharts", &[], &[]).await;
        assert_eq!(list_st, 200);
        let list_json: Value = serde_json::from_slice(&list_body).unwrap();
        assert_eq!(list_json["statecharts"][0]["id"], "approval_flow");
        assert_eq!(list_json["machines"][0]["id"], "approval_flow");

        let (create_st, _, create_body) = send_http_bytes(
            addr,
            "POST",
            "/statecharts/approval_flow/instances",
            &[("content-type", "application/json")],
            br#"{"id":"inst-1"}"#,
        )
        .await;
        assert_eq!(create_st, 201);
        let created: Value = serde_json::from_slice(&create_body).unwrap();
        assert_eq!(created["status"], "waiting");
        assert_eq!(created["has_ui_view"], false);
        let accepted = created["accepted_events"].as_array().unwrap();
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0]["name"], "APPROVE");

        // Deprecated `/machines/...` alias still works and advances the same instance.
        let (ev_st, _, ev_body) = send_http_bytes(
            addr,
            "POST",
            "/machines/approval_flow/instances/inst-1/events/APPROVE",
            &[("content-type", "application/json")],
            br#"{"note":"lgtm"}"#,
        )
        .await;
        assert_eq!(
            ev_st,
            200,
            "unexpected event response: {}",
            String::from_utf8_lossy(&ev_body)
        );
        let after: Value = serde_json::from_slice(&ev_body).unwrap();
        assert_eq!(after["status"], "completed");
        assert_eq!(after["context"]["note"], "lgtm");
        assert_eq!(after["accepted_events"], json!([]));

        shutdown.notify_waiters();
        server_task.await.unwrap().unwrap();
    }
}
