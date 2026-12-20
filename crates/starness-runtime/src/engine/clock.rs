use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Monotonic millisecond clock used by the statechart engine for `after` timers and delayed sends.
pub trait EngineClock: Send + Sync {
    fn now_ms(&self) -> f64;
    fn is_simulated(&self) -> bool {
        false
    }
    /// Current wall-clock Unix epoch time in milliseconds, or `None` for virtual/simulated clocks.
    fn wall_epoch_ms(&self) -> Option<i64> {
        None
    }
}

/// Wall-clock monotonic implementation backed by [`Instant`].
#[derive(Debug, Clone)]
pub struct RealClock {
    epoch: Instant,
}

impl RealClock {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
        }
    }
}

impl Default for RealClock {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineClock for RealClock {
    fn now_ms(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64() * 1000.0
    }

    fn wall_epoch_ms(&self) -> Option<i64> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_millis() as i64)
    }
}

/// Deterministic virtual clock for synchronous runners and scenario tests.
#[derive(Debug, Clone)]
pub struct SimulatedClock {
    now_ms: Arc<Mutex<f64>>,
    wall_epoch_ms: Arc<Mutex<Option<i64>>>,
}

impl SimulatedClock {
    pub fn new() -> Self {
        Self {
            now_ms: Arc::new(Mutex::new(0.0)),
            wall_epoch_ms: Arc::new(Mutex::new(None)),
        }
    }

    /// Creates a simulated clock anchored at `epoch_ms` wall-clock Unix milliseconds (`now_ms` starts at `0.0`).
    /// Both `now_ms` and `wall_epoch_ms` advance together under [`Self::advance_ms`] and [`Self::set_ms`].
    pub fn with_wall_epoch_ms(epoch_ms: i64) -> Self {
        Self {
            now_ms: Arc::new(Mutex::new(0.0)),
            wall_epoch_ms: Arc::new(Mutex::new(Some(epoch_ms))),
        }
    }

    /// Sets the simulated wall-clock Unix epoch time in milliseconds without altering monotonic `now_ms`.
    pub fn set_wall_epoch_ms(&self, epoch_ms: i64) {
        let mut guard = self
            .wall_epoch_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(epoch_ms);
    }

    pub fn advance_ms(&self, delta_ms: f64) -> f64 {
        let mut guard = self
            .now_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if delta_ms.is_finite() && delta_ms > 0.0 {
            *guard += delta_ms;
            let mut wall_guard = self
                .wall_epoch_ms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(wall) = wall_guard.as_mut() {
                *wall = wall.saturating_add(delta_ms.round() as i64);
            }
        }
        *guard
    }

    pub fn set_ms(&self, ms: f64) {
        let mut guard = self
            .now_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let next_ms = if ms.is_finite() && ms >= 0.0 { ms } else { 0.0 };
        let delta_ms = next_ms - *guard;
        *guard = next_ms;
        if delta_ms.is_finite() {
            let mut wall_guard = self
                .wall_epoch_ms
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(wall) = wall_guard.as_mut() {
                *wall = wall.saturating_add(delta_ms.round() as i64);
            }
        }
    }
}

impl Default for SimulatedClock {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineClock for SimulatedClock {
    fn now_ms(&self) -> f64 {
        *self
            .now_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_simulated(&self) -> bool {
        true
    }

    fn wall_epoch_ms(&self) -> Option<i64> {
        *self
            .wall_epoch_ms
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}
