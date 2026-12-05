//! Token-bucket rate limiting — continuous-refill buckets, ported from
//! Tachyon's `server/middleware/rate_limit.rs`.
//!
//! A token bucket starts full (`tokens == max_tokens`) and refills
//! continuously at `max_tokens / window_secs` tokens per second. This is
//! the fixed-window-friendly sibling of GCRA: same allow/deny envelope
//! (burst up to `max_tokens` instantly, then a steady `window/max` pace),
//! but with the *burst-consumed* header semantics consumers ported from
//! token-bucket limiters expect (`remaining = floor(tokens)` after the
//! consume, `reset`/`retry_after` = time until the next whole token).
//!
//! The state primitive ([`TokenBucketState`]) is a plain `f64` struct so
//! consumers can embed it in their own keyed maps (Tachyon's
//! `UserRateLimiter` does exactly that); [`TokenBucketBackend`] is the
//! `DashMap`-keyed [`RateLimitBackend`] wrapper.

use std::time::{Duration, Instant};

use dashmap::DashMap;

use crate::backend::RateLimitBackend;
use crate::metrics::RateLimitResult;
use crate::quota::Quota;

/// Continuous-refill token bucket state.
///
/// Fields are public by design: consumers embedding buckets in their own
/// keyed structures (per-user, per-endpoint) need direct access to
/// `tokens` and `last_refill` for reporting and idle sweeps, exactly as
/// Tachyon's private `TokenBucket` exposed them.
#[derive(Debug, Clone)]
pub struct TokenBucketState {
    /// Tokens currently in the bucket (fractional: refill is continuous).
    pub tokens: f64,
    /// Bucket capacity; also the maximum instant burst.
    pub max_tokens: f64,
    /// Refill pace in tokens per second (`max_tokens / window_secs`).
    pub refill_rate: f64,
    /// Last refill timestamp; used by idle sweeps to drop stale buckets.
    pub last_refill: Instant,
}

impl TokenBucketState {
    /// A full bucket: `max_tokens` capacity refilled over `window_secs`.
    pub fn new(max_tokens: u32, window_secs: u64) -> Self {
        let refill_rate = max_tokens as f64 / window_secs as f64;
        Self {
            tokens: max_tokens as f64,
            max_tokens: max_tokens as f64,
            refill_rate,
            last_refill: Instant::now(),
        }
    }

    /// Refill elapsed tokens (continuous, capped at `max_tokens`).
    pub fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_rate).min(self.max_tokens);
        self.last_refill = now;
    }

    /// Consume `tokens` if available, refilling first.
    ///
    /// Returns `true` (and deducts) only when the full amount is present;
    /// a denied consume leaves the bucket untouched apart from the refill.
    pub fn try_consume(&mut self, tokens: f64) -> bool {
        self.refill();
        if self.tokens >= tokens {
            self.tokens -= tokens;
            true
        } else {
            false
        }
    }

    /// Time until one whole token is available (`ZERO` if already ≥ 1).
    pub fn time_to_next_token(&self) -> Duration {
        if self.tokens >= 1.0 {
            Duration::ZERO
        } else {
            let needed = 1.0 - self.tokens;
            Duration::from_secs_f64(needed / self.refill_rate)
        }
    }
}

/// `DashMap`-keyed token-bucket backend.
///
/// The entry map is `Arc`-backed so clones share state — tower/axum
/// frameworks clone limiters per request, and a deep-copied map would
/// silently never enforce (the 3.0.1 lesson).
#[derive(Debug, Clone)]
pub struct TokenBucketBackend {
    buckets: std::sync::Arc<DashMap<String, TokenBucketState>>,
}

impl Default for TokenBucketBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl TokenBucketBackend {
    /// A new, empty backend.
    pub fn new() -> Self {
        Self {
            buckets: std::sync::Arc::new(DashMap::new()),
        }
    }

    /// Check `key` against an explicit `max_requests`-per-`window_secs`
    /// quota with token-bucket header semantics.
    ///
    /// This is the exact decision loop Tachyon shipped: a fresh key
    /// starts with a full bucket; an allowed consume reports
    /// `remaining = floor(tokens)`; a denied consume reports `remaining
    /// = 0` with `retry_after` = time to the next whole token.
    ///
    /// Consumers that already hold a [`Quota`] can go through the
    /// [`RateLimitBackend`] impl, which derives `(max_tokens, window)`
    /// from `quota.burst` and `quota.interval()`.
    pub fn check_rate_limit(
        &self,
        key: &str,
        max_requests: u32,
        window_secs: u64,
    ) -> RateLimitResult {
        let mut bucket = self
            .buckets
            .entry(key.to_owned())
            .or_insert_with(|| TokenBucketState::new(max_requests, window_secs));

        let allowed = bucket.try_consume(1.0);
        let now = Instant::now();
        if allowed {
            RateLimitResult {
                allowed: true,
                remaining: bucket.tokens.floor() as u64,
                reset_at: now + bucket.time_to_next_token(),
                limit: u64::from(max_requests),
                retry_after: None,
            }
        } else {
            let retry_after = bucket.time_to_next_token();
            RateLimitResult {
                allowed: false,
                remaining: 0,
                reset_at: now + retry_after,
                limit: u64::from(max_requests),
                retry_after: Some(retry_after),
            }
        }
    }

    /// Drop buckets whose last refill is older than `2 * window_secs`
    /// (Tachyon's cleanup cadence; call periodically, e.g. every 60 s).
    ///
    /// Synchronous and bounded by the map size — no locks are held
    /// across awaits, so it is safe to call from the async context.
    /// An absurdly large `window_secs` (whose cutoff would predate the
    /// monotonic clock) is a no-op rather than a panic: nothing is stale.
    pub fn sweep(&self, window_secs: u64) {
        let Some(cutoff) =
            Instant::now().checked_sub(Duration::from_secs(window_secs.saturating_mul(2)))
        else {
            return;
        };
        self.buckets
            .retain(|_, bucket| bucket.last_refill >= cutoff);
    }
}

impl RateLimitBackend for TokenBucketBackend {
    async fn check(&self, key: &str, quota: &Quota) -> RateLimitResult {
        // Invert Quota: `interval` is the steady-state spacing, `burst`
        // the capacity, so the refill window is `interval * burst`.
        let window_secs = (quota.interval().as_secs_f64() * f64::from(quota.burst))
            .ceil()
            .max(1.0) as u64;
        self.check_rate_limit(key, quota.burst, window_secs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Verbatim from Tachyon's middleware unit tests (`rate_limit.rs`).
    #[test]
    fn new_bucket_starts_full() {
        let bucket = TokenBucketState::new(10, 60);
        assert_eq!(bucket.tokens, 10.0);
        assert_eq!(bucket.max_tokens, 10.0);
    }

    #[test]
    fn consume_drains_then_denies() {
        let mut bucket = TokenBucketState::new(5, 60);
        assert!(bucket.try_consume(1.0));
        assert!((bucket.tokens - 4.0).abs() < 0.01);

        assert!(bucket.try_consume(3.0));
        assert!((bucket.tokens - 1.0).abs() < 0.01);

        assert!(bucket.try_consume(1.0));
        assert!(bucket.tokens < 0.01);

        assert!(!bucket.try_consume(1.0));
    }

    #[tokio::test]
    async fn backend_allows_until_exhausted_then_reports_retry_after() {
        let backend = TokenBucketBackend::new();
        for _ in 0..10 {
            let info = backend.check_rate_limit("k", 10, 60);
            assert!(info.allowed);
            assert!(info.retry_after.is_none());
        }
        let denied = backend.check_rate_limit("k", 10, 60);
        assert!(!denied.allowed);
        assert!(denied.retry_after.is_some());
        assert_eq!(denied.remaining, 0);
    }

    #[tokio::test]
    async fn backend_keys_are_independent() {
        let backend = TokenBucketBackend::new();
        let _ = backend.check_rate_limit("a", 1, 60);
        let b = backend.check_rate_limit("b", 1, 60);
        assert!(b.allowed, "a separate key must have its own bucket");
    }

    #[test]
    fn sweep_keeps_fresh_buckets_and_no_ops_on_huge_windows() {
        let backend = TokenBucketBackend::new();
        let _ = backend.check_rate_limit("fresh", 10, 60);
        backend.sweep(60);
        let info = backend.check_rate_limit("fresh", 10, 60);
        assert!(info.allowed);
        assert_eq!(
            info.remaining, 8,
            "fresh bucket survives a normal sweep"
        );
        // Cutoff would predate the monotonic epoch: must not panic.
        backend.sweep(u64::MAX / 4);
        let info = backend.check_rate_limit("fresh", 10, 60);
        assert!(info.allowed);
        assert_eq!(
            info.remaining, 7,
            "bucket still present after huge-window no-op"
        );
    }

    #[tokio::test]
    async fn backend_trait_impl_maps_quota() {
        let backend = TokenBucketBackend::new();
        let quota = Quota::per_minute(4);
        let result = backend.check("q", &quota).await;
        assert!(result.allowed);
        assert_eq!(result.limit, 4);
    }
}
