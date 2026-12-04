//! Postmaster supervision (DESIGN.md §1, §5). Milestone M3.
//!
//! Tracks each instance via `postmaster.pid` + a pidfd, so started and adopted postmasters are
//! handled identically. A health loop restarts dead instances with exponential backoff, up to
//! `max_restart_attempts`, then marks them `failed` (recoverable by refresh).

use std::time::Duration;

/// Backoff before restart attempt `n` (1-based): 1s, 2s, 4s, ... capped at 60s.
pub fn restart_backoff(attempt: u32) -> Duration {
    Duration::from_secs(1u64 << attempt.saturating_sub(1).min(6)).min(Duration::from_secs(60))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(restart_backoff(1), Duration::from_secs(1));
        assert_eq!(restart_backoff(3), Duration::from_secs(4));
        assert_eq!(restart_backoff(20), Duration::from_secs(60));
    }
}
