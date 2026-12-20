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

#[derive(Debug, Clone, Copy)]
struct SimulatedClockState {
    now_ms: f64,
    wall_origin_epoch_ms: Option<i64>,
}

/// Deterministic virtual clock for synchronous runners and scenario tests.
#[derive(Debug, Clone)]
pub struct SimulatedClock {
    state: Arc<Mutex<SimulatedClockState>>,
}

impl SimulatedClock {
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(SimulatedClockState {
                now_ms: 0.0,
                wall_origin_epoch_ms: None,
            })),
        }
    }

    /// Creates a simulated clock anchored at `epoch_ms` wall-clock Unix milliseconds (`now_ms` starts at `0.0`).
    /// Both `now_ms` and `wall_epoch_ms` advance together under [`Self::advance_ms`] and [`Self::set_ms`].
    pub fn with_wall_epoch_ms(epoch_ms: i64) -> Self {
        Self {
            state: Arc::new(Mutex::new(SimulatedClockState {
                now_ms: 0.0,
                wall_origin_epoch_ms: Some(epoch_ms),
            })),
        }
    }

    /// Sets the simulated wall-clock Unix epoch time in milliseconds without altering monotonic `now_ms`.
    pub fn set_wall_epoch_ms(&self, epoch_ms: i64) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.wall_origin_epoch_ms = Some(epoch_ms.saturating_sub(guard.now_ms.round() as i64));
    }

    pub fn advance_ms(&self, delta_ms: f64) -> f64 {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if delta_ms.is_finite() && delta_ms > 0.0 {
            guard.now_ms += delta_ms;
        }
        guard.now_ms
    }

    pub fn set_ms(&self, ms: f64) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.now_ms = if ms.is_finite() && ms >= 0.0 { ms } else { 0.0 };
    }
}

impl Default for SimulatedClock {
    fn default() -> Self {
        Self::new()
    }
}

impl EngineClock for SimulatedClock {
    fn now_ms(&self) -> f64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .now_ms
    }

    fn is_simulated(&self) -> bool {
        true
    }

    fn wall_epoch_ms(&self) -> Option<i64> {
        let guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .wall_origin_epoch_ms
            .map(|origin| origin.saturating_add(guard.now_ms.round() as i64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simulated_clock_fractional_advances_do_not_drift_wall_time() {
        let clock = SimulatedClock::with_wall_epoch_ms(1_000);
        for _ in 0..10 {
            clock.advance_ms(0.4);
        }
        assert!((clock.now_ms() - 4.0).abs() < 1e-9);
        assert_eq!(clock.wall_epoch_ms(), Some(1_004));
        clock.set_wall_epoch_ms(5_000);
        assert_eq!(clock.wall_epoch_ms(), Some(5_000));
        clock.advance_ms(25.0);
        assert_eq!(clock.wall_epoch_ms(), Some(5_025));
    }
}
