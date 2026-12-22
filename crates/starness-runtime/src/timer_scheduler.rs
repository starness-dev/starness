//! Pluggable external timer scheduler interface for scale-to-zero `starness serve`.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;

/// Environment variable configuring the HTTP endpoint that receives external wakeup schedule
/// updates from [`CloudTimerScheduler`].
pub const TIMER_CALLBACK_URL_ENV: &str = "STARNESS_TIMER_CALLBACK_URL";

/// Optional bearer token sent as `Authorization: Bearer <token>` on [`CloudTimerScheduler`]
/// callbacks. Falls back to `STARNESS_AI_GATEWAY_TOKEN` when unset.
pub const TIMER_CALLBACK_TOKEN_ENV: &str = "STARNESS_TIMER_CALLBACK_TOKEN";

/// Schedules and cancels durable wall-clock wakeups with an external timer backend
/// (e.g. Cloud Tasks, SQS, Redis delayed queues, HTTP callback receivers, or test recorders).
///
/// Implementations must be **idempotent**: `schedule` replaces any existing entry for the same
/// `(machine, instance_id, timer_id)` tuple, and `cancel` is a no-op when no entry exists.
///
/// Canonical `timer_id` formats emitted by `serve`:
/// - `after:<owner_state>:<after_index>` for state `after` timers
/// - `raise:<send_id>` for named delayed `raise` / `sendTo(self)` events
/// - `raise:<event>:<due_at_epoch_ms>:<ordinal>` for unnamed delayed raises
pub trait TimerScheduler: Send + Sync + std::fmt::Debug {
    /// Registers or replaces a wakeup for `(machine, instance_id, timer_id)` at `due_at_epoch_ms`.
    fn schedule(&self, machine: &str, instance_id: &str, timer_id: &str, due_at_epoch_ms: i64);
    /// Removes any pending wakeup for `(machine, instance_id, timer_id)` (no-op if absent).
    fn cancel(&self, machine: &str, instance_id: &str, timer_id: &str);
    /// Awaits completion of any asynchronous notifications enqueued by prior [`Self::schedule`]
    /// or [`Self::cancel`] calls.
    ///
    /// `serve` invokes `flush` after persisting snapshots and syncing timers, and **before**
    /// releasing any keep-awake lease, so scale-to-zero hosts cannot suspend before the external
    /// scheduler receives `next_wake_at_epoch_ms`.
    fn flush(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

/// Default no-op scheduler used when in-process Tokio sleep drives timers.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTimerScheduler;

impl TimerScheduler for NoopTimerScheduler {
    fn schedule(&self, _machine: &str, _instance_id: &str, _timer_id: &str, _due_at_epoch_ms: i64) {}

    fn cancel(&self, _machine: &str, _instance_id: &str, _timer_id: &str) {}
}

/// Recorded schedule or cancel event captured by [`InMemoryTimerScheduler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerSchedulerEvent {
    Schedule {
        machine: String,
        instance_id: String,
        timer_id: String,
        due_at_epoch_ms: i64,
    },
    Cancel {
        machine: String,
        instance_id: String,
        timer_id: String,
    },
}

#[derive(Debug, Default)]
struct InMemoryState {
    pending: BTreeMap<(String, String, String), i64>,
    events: Vec<TimerSchedulerEvent>,
}

/// In-memory [`TimerScheduler`] recording active timers and schedule/cancel calls for tests
/// and hosted adapters.
#[derive(Debug, Default)]
pub struct InMemoryTimerScheduler {
    inner: Mutex<InMemoryState>,
}

impl InMemoryTimerScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending(&self) -> BTreeMap<(String, String, String), i64> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending
            .clone()
    }

    pub fn events(&self) -> Vec<TimerSchedulerEvent> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .events
            .clone()
    }
}

impl TimerScheduler for InMemoryTimerScheduler {
    fn schedule(&self, machine: &str, instance_id: &str, timer_id: &str, due_at_epoch_ms: i64) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pending.insert(
            (
                machine.to_owned(),
                instance_id.to_owned(),
                timer_id.to_owned(),
            ),
            due_at_epoch_ms,
        );
        guard.events.push(TimerSchedulerEvent::Schedule {
            machine: machine.to_owned(),
            instance_id: instance_id.to_owned(),
            timer_id: timer_id.to_owned(),
            due_at_epoch_ms,
        });
    }

    fn cancel(&self, machine: &str, instance_id: &str, timer_id: &str) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pending.remove(&(
            machine.to_owned(),
            instance_id.to_owned(),
            timer_id.to_owned(),
        ));
        guard.events.push(TimerSchedulerEvent::Cancel {
            machine: machine.to_owned(),
            instance_id: instance_id.to_owned(),
            timer_id: timer_id.to_owned(),
        });
    }
}

#[derive(Debug, Default, Clone)]
struct CloudTimerState {
    pending: BTreeMap<(String, String, String), i64>,
    outbox: VecDeque<Value>,
}

struct CloudTimerInner {
    callback_url: String,
    bearer_token: Option<SecretString>,
    timeout: Duration,
    client: reqwest::Client,
    state: Mutex<CloudTimerState>,
    /// Serializes outbound HTTP PUT requests so callbacks always arrive in FIFO order
    /// and [`CloudTimerScheduler::flush`] can wait until every prior update is delivered.
    drain_lock: AsyncMutex<()>,
}

impl std::fmt::Debug for CloudTimerInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloudTimerInner")
            .field("callback_url", &self.callback_url)
            .field("has_bearer_token", &self.bearer_token.is_some())
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// Cloud-agnostic HTTP callback [`TimerScheduler`] activated when `STARNESS_TIMER_CALLBACK_URL`
/// is configured.
///
/// Each `schedule` or `cancel` updates an in-memory map of active `WallEpochMs` timers, computes
/// the earliest remaining `next_wake_at_epoch_ms`, and enqueues an idempotent HTTP `PUT` JSON
/// notification:
/// ```json
/// {
///   "action": "schedule" | "cancel",
///   "machine": "<machine_id>",
///   "instance_id": "<instance_id>",
///   "timer_id": "<timer_id>",
///   "due_at_epoch_ms": 1700000000000,
///   "next_wake_at_epoch_ms": 1700000000000
/// }
/// ```
///
/// Outbound callbacks are serialized via an async drain lock so later state transitions never
/// overtake earlier ones, and [`TimerScheduler::flush`] drains all queued callbacks before
/// `serve` releases its keep-awake lease.
#[derive(Debug, Clone)]
pub struct CloudTimerScheduler {
    inner: Arc<CloudTimerInner>,
}

impl CloudTimerScheduler {
    /// Default per-callback HTTP timeout (`5 s`).
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

    fn from_parts(
        callback_url: String,
        bearer_token: Option<SecretString>,
        timeout: Duration,
        client: reqwest::Client,
        state: CloudTimerState,
    ) -> Self {
        Self {
            inner: Arc::new(CloudTimerInner {
                callback_url,
                bearer_token,
                timeout,
                client,
                state: Mutex::new(state),
                drain_lock: AsyncMutex::new(()),
            }),
        }
    }

    /// Creates a new [`CloudTimerScheduler`] targeting `callback_url` with an optional bearer
    /// token stored in [`SecretString`].
    pub fn new(callback_url: impl Into<String>, bearer_token: Option<SecretString>) -> Self {
        Self::from_parts(
            callback_url.into(),
            bearer_token,
            Self::DEFAULT_TIMEOUT,
            reqwest::Client::new(),
            CloudTimerState::default(),
        )
    }

    /// Overrides the per-request HTTP timeout while preserving any pending timer state and
    /// queued callbacks.
    #[must_use]
    pub fn with_timeout(self, timeout: Duration) -> Self {
        match Arc::try_unwrap(self.inner) {
            Ok(inner) => {
                let state = inner
                    .state
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                Self::from_parts(
                    inner.callback_url,
                    inner.bearer_token,
                    timeout,
                    inner.client,
                    state,
                )
            }
            Err(shared) => {
                let state = shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                Self::from_parts(
                    shared.callback_url.clone(),
                    shared.bearer_token.clone(),
                    timeout,
                    shared.client.clone(),
                    state,
                )
            }
        }
    }

    /// Builds a [`CloudTimerScheduler`] from `STARNESS_TIMER_CALLBACK_URL` when set and non-empty.
    ///
    /// Uses `STARNESS_TIMER_CALLBACK_TOKEN` if set and non-empty, falling back to
    /// `STARNESS_AI_GATEWAY_TOKEN` so hosted daemons sharing a single workspace credential work
    /// without duplicating secrets.
    pub fn from_env() -> Option<Self> {
        let raw_url = std::env::var(TIMER_CALLBACK_URL_ENV).ok()?;
        let url = raw_url.trim();
        if url.is_empty() {
            return None;
        }
        let token = std::env::var(TIMER_CALLBACK_TOKEN_ENV)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .or_else(|| {
                std::env::var(crate::builtins::llm::AI_GATEWAY_TOKEN_ENV)
                    .ok()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            })
            .map(SecretString::from);
        Some(Self::new(url.to_owned(), token))
    }

    /// Returns the earliest currently tracked wakeup deadline across all instances, if any.
    pub fn next_wake_at_epoch_ms(&self) -> Option<i64> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pending
            .values()
            .copied()
            .min()
    }

    fn enqueue_payload(&self, payload: Value) {
        {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.outbox.push_back(payload);
        }
        // Kick off asynchronous delivery immediately when running inside a Tokio runtime; callers
        // that require delivery before releasing a keep-awake lease also await `flush()`.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let inner = Arc::clone(&self.inner);
            handle.spawn(async move {
                drain_outbox(&inner).await;
            });
        }
    }
}

async fn drain_outbox(inner: &CloudTimerInner) {
    let _guard = inner.drain_lock.lock().await;
    loop {
        let next_payload = {
            let mut state = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.outbox.pop_front()
        };
        let Some(payload) = next_payload else {
            break;
        };
        let mut req = inner
            .client
            .put(&inner.callback_url)
            .timeout(inner.timeout)
            .header("Content-Type", "application/json")
            .json(&payload);
        if let Some(ref token) = inner.bearer_token {
            req = req.header(
                "Authorization",
                format!("Bearer {}", token.expose_secret()),
            );
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => {
                eprintln!(
                    "[serve] WARN timer callback PUT `{}` returned HTTP {}",
                    inner.callback_url,
                    resp.status()
                );
            }
            Err(err) => {
                eprintln!(
                    "[serve] WARN timer callback PUT `{}` failed: {err}",
                    inner.callback_url
                );
            }
        }
    }
}

impl TimerScheduler for CloudTimerScheduler {
    fn schedule(&self, machine: &str, instance_id: &str, timer_id: &str, due_at_epoch_ms: i64) {
        let next_wake = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.pending.insert(
                (
                    machine.to_owned(),
                    instance_id.to_owned(),
                    timer_id.to_owned(),
                ),
                due_at_epoch_ms,
            );
            guard.pending.values().copied().min()
        };
        self.enqueue_payload(json!({
            "action": "schedule",
            "machine": machine,
            "instance_id": instance_id,
            "timer_id": timer_id,
            "due_at_epoch_ms": due_at_epoch_ms,
            "next_wake_at_epoch_ms": next_wake,
        }));
    }

    fn cancel(&self, machine: &str, instance_id: &str, timer_id: &str) {
        let (removed, next_wake) = {
            let mut guard = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed = guard
                .pending
                .remove(&(
                    machine.to_owned(),
                    instance_id.to_owned(),
                    timer_id.to_owned(),
                ))
                .is_some();
            (removed, guard.pending.values().copied().min())
        };
        if removed {
            self.enqueue_payload(json!({
                "action": "cancel",
                "machine": machine,
                "instance_id": instance_id,
                "timer_id": timer_id,
                "due_at_epoch_ms": Value::Null,
                "next_wake_at_epoch_ms": next_wake,
            }));
        }
    }

    fn flush(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            drain_outbox(&self.inner).await;
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    use super::*;

    #[tokio::test]
    async fn with_timeout_preserves_state_and_enforces_timeout() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received_put = Arc::new(AtomicBool::new(false));
        let received_notify = Arc::new(Notify::new());
        let received_put_srv = Arc::clone(&received_put);
        let received_notify_srv = Arc::clone(&received_notify);

        // Accept the callback PUT and stall without responding so the timeout must fire.
        let server = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut buf = vec![0u8; 4096];
            if let Ok(n) = sock.read(&mut buf).await
                && n > 0
            {
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("PUT /timers ") {
                    received_put_srv.store(true, Ordering::SeqCst);
                    received_notify_srv.notify_waiters();
                }
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        // Enqueue a timer on a plain OS thread (no Tokio runtime) so the callback stays in the
        // outbox until `with_timeout` runs and `flush()` drains it.
        let url = format!("http://{addr}/timers");
        let scheduler = std::thread::spawn(move || {
            let sched = CloudTimerScheduler::new(url, None);
            sched.schedule("orders", "inst-1", "after:wait:0", 1_500_000);
            sched.with_timeout(Duration::from_millis(100))
        })
        .join()
        .expect("builder thread");

        // Pending timer state must survive `with_timeout`.
        assert_eq!(scheduler.next_wake_at_epoch_ms(), Some(1_500_000));

        // Queued outbox payload must be delivered and bounded by the 100ms timeout (not 5s).
        let started = Instant::now();
        scheduler.flush().await;
        let elapsed = started.elapsed();

        assert!(
            received_put.load(Ordering::SeqCst),
            "queued outbox callback should be preserved across with_timeout and sent on flush"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "flush should obey with_timeout(100ms), took {elapsed:?}"
        );

        server.abort();
    }
}
