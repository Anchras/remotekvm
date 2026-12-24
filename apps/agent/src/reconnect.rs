use std::hash::{BuildHasher, Hasher};
use std::time::Duration;

const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(60);

/// Doubling delays between connection attempts.
#[derive(Debug, Default)]
pub struct Backoff {
    attempts: u32,
}

impl Backoff {
    /// Start over after a connection that held. One that keeps dropping right
    /// away still backs off.
    pub fn connection_lasted(&mut self, duration: Duration) {
        if duration >= MAX_DELAY {
            self.attempts = 0;
        }
    }

    /// Between half the current step and all of it, so that agents dropped by
    /// one server restart do not all come back at once.
    pub fn next_delay(&mut self) -> Duration {
        let step = FIRST_DELAY
            .saturating_mul(1 << self.attempts.min(6))
            .min(MAX_DELAY);
        self.attempts += 1;
        step.mul_f64(0.5 + random_fraction() / 2.0)
    }
}

fn random_fraction() -> f64 {
    let seed = std::collections::hash_map::RandomState::new();
    seed.build_hasher().finish() as f64 / u64::MAX as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_double_up_to_a_minute_and_start_over_after_a_steady_connection() {
        let mut backoff = Backoff::default();
        for step in [1, 2, 4, 8, 16, 32, 60, 60] {
            let step = Duration::from_secs(step);
            let delay = backoff.next_delay();
            assert!(delay >= step / 2 && delay <= step, "{delay:?} for {step:?}");
            backoff.connection_lasted(Duration::from_secs(5));
        }
        backoff.connection_lasted(MAX_DELAY);
        assert!(backoff.next_delay() <= FIRST_DELAY);
    }
}
