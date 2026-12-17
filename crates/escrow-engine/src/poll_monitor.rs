//! Indexer poll failure circuit breaker & exponential backoff
//! Resolves Issue #226: alert after repeated poll failures with bounded exponential backoff.

use std::time::Duration;

#[derive(Debug, Clone)]
pub struct PollFailureMonitor {
    consecutive_failures: u32,
    threshold: u32,
    base_backoff: Duration,
    max_backoff: Duration,
    last_error: Option<String>,
}

impl PollFailureMonitor {
    pub fn new(threshold: u32, base_backoff: Duration, max_backoff: Duration) -> Self {
        Self {
            consecutive_failures: 0,
            threshold,
            base_backoff,
            max_backoff,
            last_error: None,
        }
    }

    /// Records a failed poll attempt, computes current backoff delay,
    /// and returns an Alert payload once when consecutive failures reach threshold.
    pub fn on_failure(&mut self, err: String) -> (Duration, Option<String>) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_error = Some(err.clone());

        // Exponential backoff: min(base * 2^(failures - 1), max_backoff)
        // Use Duration arithmetic to avoid u32 overflow: multiply base by powers of 2
        let exp = self.consecutive_failures.saturating_sub(1);
        let backoff = if exp >= 32 {
            self.max_backoff
        } else {
            self.base_backoff.saturating_mul(1 << exp).min(self.max_backoff)
        };

        // Alert only on the threshold, not on every subsequent failure
        let alert = if self.consecutive_failures == self.threshold {
            Some(format!(
                "CRITICAL: Indexer poll failed {} consecutive times. Last error: {}",
                self.consecutive_failures, err
            ))
        } else {
            None
        };

        (backoff, alert)
    }

    /// Resets consecutive failure counter on successful poll.
    pub fn on_success(&mut self) {
        self.consecutive_failures = 0;
        self.last_error = None;
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_alert_fires_once_at_threshold() {
        let mut monitor = PollFailureMonitor::new(3, Duration::from_millis(100), Duration::from_millis(500));

        let (b1, a1) = monitor.on_failure("error 1".into());
        assert_eq!(b1, Duration::from_millis(100));
        assert!(a1.is_none(), "Alert should not fire at failure 1");

        let (b2, a2) = monitor.on_failure("error 2".into());
        assert_eq!(b2, Duration::from_millis(200));
        assert!(a2.is_none(), "Alert should not fire at failure 2");

        // Reaches threshold (3) -> alert fires exactly once
        let (b3, a3) = monitor.on_failure("error 3".into());
        assert_eq!(b3, Duration::from_millis(400));
        assert!(a3.is_some(), "Alert should fire at threshold");
        assert!(a3.unwrap().contains("3 consecutive times"));

        // Alert does NOT fire again on subsequent failures
        let (b4, a4) = monitor.on_failure("error 4".into());
        assert_eq!(b4, Duration::from_millis(500)); // Capped at max_backoff
        assert!(a4.is_none(), "Alert should not fire after threshold");
    }

    #[test]
    fn test_one_consecutive_failure() {
        let mut monitor = PollFailureMonitor::new(5, Duration::from_millis(100), Duration::from_millis(1000));
        let (backoff, alert) = monitor.on_failure("error".into());
        assert_eq!(backoff, Duration::from_millis(100));
        assert!(alert.is_none());
    }

    #[test]
    fn test_ten_consecutive_failures() {
        let mut monitor = PollFailureMonitor::new(5, Duration::from_millis(100), Duration::from_millis(10000));

        for i in 1..=10 {
            let (backoff, alert) = monitor.on_failure(format!("error {}", i));
            if i < 5 {
                assert!(alert.is_none());
            } else if i == 5 {
                assert!(alert.is_some());
            } else {
                assert!(alert.is_none(), "Alert should only fire once at threshold");
            }
            // Verify backoff grows exponentially: 100ms * 2^(i-1)
            let expected = if i >= 11 {
                Duration::from_millis(10000)
            } else {
                Duration::from_millis(100 * (1 << (i - 1)))
            };
            assert_eq!(backoff, expected, "Backoff mismatch at failure {}", i);
        }
    }

    #[test]
    fn test_forty_consecutive_failures() {
        let mut monitor = PollFailureMonitor::new(10, Duration::from_millis(10), Duration::from_millis(5120));

        for i in 1..=40 {
            let (backoff, alert) = monitor.on_failure(format!("error {}", i));
            if i == 10 {
                assert!(alert.is_some(), "Alert should fire at threshold 10");
            } else {
                assert!(alert.is_none());
            }
            // After ~9 doublings (512ms) we hit the cap at 5120ms
            let exp = (i - 1).min(9);
            let expected_base = Duration::from_millis(10 * (1 << exp));
            let expected = expected_base.min(Duration::from_millis(5120));
            assert_eq!(backoff, expected, "Backoff mismatch at failure {}", i);
        }
    }

    #[test]
    fn test_hundred_consecutive_failures() {
        let mut monitor = PollFailureMonitor::new(5, Duration::from_millis(100), Duration::from_secs(60));

        for i in 1..=100 {
            let (backoff, alert) = monitor.on_failure(format!("error {}", i));
            if i == 5 {
                assert!(alert.is_some(), "Alert should fire at threshold 5");
            } else {
                assert!(alert.is_none());
            }
            // After ~9 doublings or max is reached, should be capped at 60s
            if i >= 20 {
                assert_eq!(backoff, Duration::from_secs(60), "Should be capped at max_backoff");
            }
        }
    }

    #[test]
    fn test_success_resets_counter() {
        let mut monitor = PollFailureMonitor::new(3, Duration::from_millis(100), Duration::from_millis(500));

        let (_, a1) = monitor.on_failure("error 1".into());
        assert!(a1.is_none());

        let (_, a2) = monitor.on_failure("error 2".into());
        assert!(a2.is_none());

        // Success resets
        monitor.on_success();
        assert_eq!(monitor.consecutive_failures(), 0);

        // After reset, alert should fire again at threshold
        let (_, a3) = monitor.on_failure("error 3".into());
        assert!(a3.is_none());

        let (_, a4) = monitor.on_failure("error 4".into());
        assert!(a4.is_none());

        let (_, a5) = monitor.on_failure("error 5".into());
        assert!(a5.is_some(), "Alert should fire at threshold again after reset");
    }
}
