//! Reconnect delays: capped exponential growth with jitter.

use std::time::Duration;

/// Reconnect delay policy.
///
/// Attempt `n` (starting at 0) waits a random duration in
/// `[ceiling / 2, ceiling]` where `ceiling = min(max, initial * 2^n)`.
/// Keeping half of the ceiling as a floor ("equal jitter") avoids a burst of
/// near-zero retries when edgeHub restarts and every module on the gateway
/// reconnects at once, while the random half still spreads them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconnectPolicy {
    /// Ceiling of the first retry delay.
    pub initial_delay: Duration,
    /// Upper bound for any delay.
    pub max_delay: Duration,
}

/// 500 ms for the first retry, 10 s at most: the ceiling of the default retry
/// policy of Microsoft's C# device SDK. edgeHub usually listens again a few
/// seconds after a restart, and a longer ceiling makes modules sleep through
/// its return.
impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            initial_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(10),
        }
    }
}

/// Stateful iterator over the delays of one outage.
#[derive(Debug)]
pub(crate) struct Backoff {
    policy: ReconnectPolicy,
    attempt: u32,
    rng: fastrand::Rng,
}

impl Backoff {
    pub(crate) fn new(policy: ReconnectPolicy) -> Self {
        Self {
            policy,
            attempt: 0,
            rng: fastrand::Rng::new(),
        }
    }

    #[cfg(test)]
    fn with_seed(policy: ReconnectPolicy, seed: u64) -> Self {
        Self {
            policy,
            attempt: 0,
            rng: fastrand::Rng::with_seed(seed),
        }
    }

    /// Delay before the next attempt.
    pub(crate) fn next_delay(&mut self) -> Duration {
        let factor = 1u32.checked_shl(self.attempt.min(31)).unwrap_or(u32::MAX);
        let ceiling = self
            .policy
            .initial_delay
            .saturating_mul(factor)
            .min(self.policy.max_delay);
        self.attempt = self.attempt.saturating_add(1);
        let half = ceiling / 2;
        let jitter_nanos =
            u64::try_from(ceiling.saturating_sub(half).as_nanos()).unwrap_or(u64::MAX);
        half + Duration::from_nanos(self.rng.u64(0..=jitter_nanos))
    }

    /// Number of attempts made since the last reset.
    pub(crate) fn attempts(&self) -> u32 {
        self.attempt
    }

    /// Starts over after a successful connection.
    pub(crate) fn reset(&mut self) {
        self.attempt = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_grow_then_stay_within_the_cap() {
        let policy = ReconnectPolicy {
            initial_delay: Duration::from_millis(100),
            max_delay: Duration::from_secs(2),
        };
        let mut backoff = Backoff::with_seed(policy, 7);
        let ceilings = [100, 200, 400, 800, 1600, 2000, 2000, 2000];
        for ceiling in ceilings {
            let delay = backoff.next_delay();
            let ceiling = Duration::from_millis(ceiling);
            assert!(
                delay >= ceiling / 2 && delay <= ceiling,
                "{delay:?} outside [{:?}, {ceiling:?}]",
                ceiling / 2
            );
        }
    }

    #[test]
    fn many_attempts_never_overflow() {
        let mut backoff = Backoff::with_seed(ReconnectPolicy::default(), 1);
        for _ in 0..1_000 {
            assert!(backoff.next_delay() <= ReconnectPolicy::default().max_delay);
        }
    }

    #[test]
    fn default_delays_stay_between_five_and_ten_seconds_once_capped() {
        let mut backoff = Backoff::with_seed(ReconnectPolicy::default(), 5);
        let delays: Vec<_> = (0..20).map(|_| backoff.next_delay()).collect();
        assert!(delays.iter().all(|delay| *delay <= Duration::from_secs(10)));
        assert!(delays[19] >= Duration::from_secs(5));
    }

    #[test]
    fn reset_returns_to_the_initial_delay() {
        let policy = ReconnectPolicy::default();
        let mut backoff = Backoff::with_seed(policy, 3);
        for _ in 0..10 {
            backoff.next_delay();
        }
        backoff.reset();
        assert_eq!(backoff.attempts(), 0);
        assert!(backoff.next_delay() <= policy.initial_delay);
    }

    #[test]
    fn jitter_spreads_simultaneous_clients() {
        let policy = ReconnectPolicy::default();
        let delays: std::collections::BTreeSet<_> = (0..32)
            .map(|seed| Backoff::with_seed(policy, seed).next_delay())
            .collect();
        assert!(
            delays.len() > 16,
            "32 clients restarting together should not retry in lockstep"
        );
    }
}
