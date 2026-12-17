//! Retry timing: exponential backoff with a cap and jitter.

use std::time::Duration;

/// When to try again after a failure.
///
/// The defaults follow the plan's reliability model: start at 2 seconds,
/// double each time, never wait more than 5 minutes, and spread retries by
/// up to 20% so many jobs don't all retry at the same moment.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Backoff {
    /// Wait before the first retry.
    pub initial: Duration,
    /// Longest wait between retries.
    pub max: Duration,
    /// Growth per attempt.
    pub factor: f64,
    /// Random spread, as a fraction of the wait (0.2 = ±20%).
    pub jitter: f64,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(2),
            max: Duration::from_secs(300),
            factor: 2.0,
            jitter: 0.2,
        }
    }
}

impl Backoff {
    /// The wait before retry number `attempt` (0 is the first retry).
    ///
    /// `random` is a number in `[0, 1)` that picks the jitter, so this stays
    /// a pure function that tests can pin down. The result never exceeds
    /// `max`.
    pub fn delay(&self, attempt: u32, random: f64) -> Duration {
        let base = self.initial.as_secs_f64() * self.factor.powi(attempt.min(64) as i32);
        let capped = base.min(self.max.as_secs_f64());
        let spread = 1.0 + self.jitter * (2.0 * random.clamp(0.0, 1.0) - 1.0);
        Duration::from_secs_f64((capped * spread).clamp(0.0, self.max.as_secs_f64()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doubles_from_two_seconds_to_a_five_minute_cap() {
        let b = Backoff::default();
        let secs: Vec<u64> = (0..10).map(|a| b.delay(a, 0.5).as_secs()).collect();
        assert_eq!(secs, [2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
        assert_eq!(b.delay(10_000, 0.5), Duration::from_secs(300));
    }

    #[test]
    fn jitter_stays_in_bounds() {
        let b = Backoff::default();
        assert_eq!(b.delay(0, 0.0), Duration::from_secs_f64(1.6));
        assert_eq!(b.delay(0, 1.0), Duration::from_secs_f64(2.4));
        // Jitter never pushes past the cap.
        assert_eq!(b.delay(20, 1.0), Duration::from_secs(300));
        // Out-of-range randoms are clamped.
        assert_eq!(b.delay(0, 7.0), Duration::from_secs_f64(2.4));
    }
}
