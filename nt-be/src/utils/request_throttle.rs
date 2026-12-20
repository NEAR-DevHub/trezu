//! Per-IP + global rate limiting for public HTTP endpoints.
//!
//! [`KeyedThrottle`] pairs a governor keyed limiter (one bucket per client key,
//! typically an IP) with a shared [`RateLimiter`] global backstop:
//!
//! - If the per-IP bucket is exhausted for the caller, that caller is rejected.
//! - If the global bucket is exhausted, everyone is rejected until it refills.
//!   This prevents an attacker from rotating IPs to exhaust the global budget.
//!
//! Typical use:
//! ```rust,no_run
//! # use nt_be::utils::request_throttle::KeyedThrottle;
//! # let throttle = KeyedThrottle::new("whitelist", 2, 1, 20, 20);
//! # let key = "1.2.3.4".to_string();
//! if throttle.check(&key) {
//!     // handle request
//! } else {
//!     // return 429
//! }
//! ```

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter as Governor};

use crate::utils::rate_limiter::RateLimiter;

/// How often keyed limiters drop buckets for keys that have fully refilled.
pub const PRUNE_INTERVAL_MS: u64 = 5_000;

/// Rate-limits `retain_recent` calls. That call walks every stored key, so
/// running it on each request makes every request pay for the whole map.
pub struct PruneSchedule {
    interval_ms: u64,
    last_ms: AtomicU64,
}

impl PruneSchedule {
    pub const fn new(interval_ms: u64) -> Self {
        Self {
            interval_ms,
            last_ms: AtomicU64::new(0),
        }
    }

    /// True for exactly one caller once per interval.
    pub fn due(&self) -> bool {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        self.due_at(now_ms)
    }

    fn due_at(&self, now_ms: u64) -> bool {
        let last = self.last_ms.load(Ordering::Relaxed);
        if now_ms.saturating_sub(last) < self.interval_ms {
            return false;
        }
        self.last_ms
            .compare_exchange(last, now_ms, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }
}

/// Combined per-key + global rate limiter.
///
/// `Clone` shares the same underlying buckets (via `Arc`) so a single instance
/// on `AppState` caps every concurrent handler correctly.
#[derive(Clone)]
pub struct KeyedThrottle {
    name: &'static str,
    per_key: Arc<DefaultKeyedRateLimiter<String>>,
    global: RateLimiter,
    prune: Arc<PruneSchedule>,
}

impl KeyedThrottle {
    /// Create a new throttle.
    ///
    /// - `per_key_per_minute`: max requests per minute per key (before burst).
    /// - `per_key_burst`: additional burst allowed per key (0 = same as rate).
    /// - `global_per_minute`: max requests per minute across all callers.
    /// - `global_burst`: additional burst for the global bucket (0 = same as rate).
    pub fn new(
        name: &'static str,
        per_key_per_minute: u32,
        per_key_burst: u32,
        global_per_minute: u32,
        global_burst: u32,
    ) -> Self {
        let rate = NonZeroU32::new(per_key_per_minute.max(1)).unwrap();
        let burst = NonZeroU32::new(per_key_burst.max(1)).expect("burst is clamped to >= 1");
        let per_key = Arc::new(Governor::keyed(Quota::per_minute(rate).allow_burst(burst)));

        Self {
            name,
            per_key,
            global: RateLimiter::per_minute(name, global_per_minute, global_burst),
            prune: Arc::new(PruneSchedule::new(PRUNE_INTERVAL_MS)),
        }
    }

    /// Returns `true` if the request is allowed, `false` if it should be rejected
    /// with 429.
    ///
    /// Neither bucket can be checked without consuming from it, so the order
    /// decides who pays for a rejection. The per-key bucket goes first and the
    /// global one is only touched when it passes: a caller already over its
    /// own limit must not keep draining the budget every other caller shares.
    pub fn check(&self, key: &str) -> bool {
        if self.prune.due() {
            self.per_key.retain_recent();
        }
        let per_key_ok = self.per_key.check_key(&key.to_string()).is_ok();
        let global_ok = per_key_ok && self.global.try_acquire();
        if !global_ok || !per_key_ok {
            tracing::debug!(
                throttle = self.name,
                key,
                per_key_ok,
                global_ok,
                "request throttled"
            );
            return false;
        }
        true
    }

    pub fn name(&self) -> &'static str {
        self.name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_up_to_burst_then_rejects() {
        // 1 per minute, burst of 2
        let t = KeyedThrottle::new("test", 1, 2, 100, 100);
        assert!(t.check("ip1"), "first permit ok");
        assert!(t.check("ip1"), "burst permit ok");
        assert!(!t.check("ip1"), "burst exhausted");
    }

    #[test]
    fn different_keys_are_independent() {
        let t = KeyedThrottle::new("test2", 1, 1, 100, 100);
        assert!(t.check("ip_a"));
        assert!(!t.check("ip_a"), "ip_a exhausted");
        assert!(t.check("ip_b"), "ip_b still allowed");
    }

    #[test]
    fn global_cap_blocks_all_keys() {
        // global cap of 2 across all keys
        let t = KeyedThrottle::new("test3", 10, 10, 2, 2);
        assert!(t.check("ip1"));
        assert!(t.check("ip2"));
        // global is now exhausted regardless of per-key bucket
        assert!(!t.check("ip3"), "global cap blocks new key");
    }

    #[test]
    fn a_caller_over_its_own_limit_does_not_drain_the_global_budget() {
        // global cap of 3; ip1 may only send 1
        let t = KeyedThrottle::new("test5", 1, 1, 3, 3);
        assert!(t.check("ip1"));
        for _ in 0..10 {
            assert!(!t.check("ip1"), "ip1 stays blocked");
        }
        assert!(t.check("ip2"), "global still has room for ip2");
        assert!(t.check("ip3"), "global still has room for ip3");
    }

    #[test]
    fn prune_runs_once_per_interval() {
        let schedule = PruneSchedule::new(5_000);
        assert!(schedule.due_at(10_000), "first call prunes");
        assert!(
            !schedule.due_at(10_001),
            "second call inside the interval skips"
        );
        assert!(!schedule.due_at(14_999));
        assert!(schedule.due_at(15_000), "next interval prunes again");
    }

    #[test]
    fn clone_shares_budget() {
        let t = KeyedThrottle::new("test4", 1, 1, 5, 5);
        let t2 = t.clone();
        assert!(t.check("x"));
        assert!(!t.check("x"), "t sees exhausted bucket");
        assert!(!t2.check("x"), "clone sees same exhausted bucket");
    }
}
