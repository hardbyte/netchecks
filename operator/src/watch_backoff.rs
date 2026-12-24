//! How long to wait before retrying a failed watch.

use std::time::Duration;

use kube::runtime::utils::Backoff;
use kube::runtime::watcher::DefaultBackoff;

const MAX_DELAY: Duration = Duration::from_secs(5);

/// kube-rs' default backoff, with a lower limit.
///
/// The controller's watches share one backoff, and nothing is reconciled while it
/// waits. The default goes up to a minute, counts the errors of every watch, and
/// takes two minutes without errors to reset. After an API server restart, that
/// can leave the operator idle for well over a minute.
#[derive(Default)]
pub struct WatchBackoff(DefaultBackoff);

impl Iterator for WatchBackoff {
    type Item = Duration;

    fn next(&mut self) -> Option<Duration> {
        self.0.next().map(|delay| delay.min(MAX_DELAY))
    }
}

impl Backoff for WatchBackoff {
    fn reset(&mut self) {
        self.0.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_errors_wait_a_few_seconds_at_most() {
        let delays: Vec<_> = WatchBackoff::default().take(50).collect();
        assert_eq!(delays.len(), 50);
        assert!(delays[0] >= Duration::from_millis(500));
        assert_eq!(delays[49], MAX_DELAY);
    }
}
