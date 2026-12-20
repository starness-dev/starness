//! Pluggable external timer scheduler interface for scale-to-zero `starness serve`.

use std::collections::BTreeMap;
use std::sync::Mutex;

/// Schedules and cancels durable wall-clock wakeups with an external timer backend
/// (e.g. Cloud Tasks, SQS, Redis delayed queues, or test recorders).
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
