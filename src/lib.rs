#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(docsrs, allow(unused_attributes))]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
//! Rate limiting for Rust.
//!
//! Implements the **GCRA** (Generic Cell Rate Algorithm) with pluggable
//! backends (in-memory via `DashMap`, optional Redis) and optional Tower
//! layer integration.
//!
//! # Quick Start
//!
//! ```no_run
//! # #[cfg(feature = "in-memory")]
//! # fn demo() {
//! use throttle_kit::{RateLimiter, Quota, InMemoryBackend};
//!
//! # async fn run() {
//! let backend = InMemoryBackend::new();
//! let limiter = RateLimiter::new(
//!     Quota::per_second(10),
//!     backend,
//! );
//!
//! let result = limiter.check("user-123").await;
//! assert!(result.allowed);
//! # }
//! # }
//! ```

//! # Lean-proven GCRA core
//!
//! The integer-microsecond GCRA cell in [`gcra`] is the estate's
//! authoritative implementation: its semantics are machine-checked in
//! `proofs/` (Lean 4.35.0 + Mathlib, zero `sorry`). [`gcra_decide`] (the
//! millisecond decision core behind the backends) implements the same
//! algorithm under the `τ = (b−1)·T` integer configuration.

//! # Client identity (tower feature)
//!
//! The Tower layer keys requests by the client's socket address by
//! default and ignores `X-Forwarded-For` (secure by default). Behind
//! proxies you control, configure [`ClientIpConfig`]; see the
//! [`client_ip`] module docs for the resolution algorithm and the
//! README for axum wiring (`.into_make_service_with_connect_info`).
//!
//! [`ClientIpConfig`]: client_ip::ClientIpConfig

mod backend;
mod error;
mod gcra;
mod metrics;
mod quota;

#[cfg(feature = "redis")]
mod redis;

#[cfg(feature = "sqlite")]
mod sqlite;

#[cfg(feature = "sliding-window")]
mod sliding_window;

#[cfg(feature = "tower")]
#[cfg_attr(docsrs, doc(cfg(feature = "tower")))]
pub mod client_ip;

#[cfg(feature = "tower")]
mod tower_layer;

#[cfg(feature = "tower")]
#[cfg_attr(docsrs, doc(cfg(feature = "tower")))]
pub use client_ip::{
    ClientIpConfig, ClientIpError, ClientIpSource, IpNet, MissingClientIdentity,
    MissingClientPolicy, ResolvedClient,
};
#[cfg(feature = "tower")]
#[cfg_attr(docsrs, doc(cfg(feature = "tower")))]
pub use tower_layer::{KeyExtractor, RateLimitLayer, RateLimitService};

#[cfg(feature = "in-memory")]
#[cfg_attr(docsrs, doc(cfg(feature = "in-memory")))]
pub use backend::InMemoryBackend;
#[cfg(feature = "test-util")]
#[cfg_attr(docsrs, doc(cfg(feature = "test-util")))]
pub use backend::NoopBackend;
pub use backend::{RateLimitBackend, gcra_decide};
pub use gcra::{GcraCell, GcraOutcome, GcraParams, gcra_conforms_us, gcra_step_us};

pub use error::RateLimitError;
pub use metrics::RateLimitResult;
pub use quota::Quota;
#[cfg(feature = "sliding-window")]
#[cfg_attr(docsrs, doc(cfg(feature = "sliding-window")))]
pub use sliding_window::SlidingWindowBackend;

#[cfg(feature = "redis")]
#[cfg_attr(docsrs, doc(cfg(feature = "redis")))]
pub use redis::RedisBackend;

#[cfg(feature = "token-bucket")]
#[cfg_attr(docsrs, doc(cfg(feature = "token-bucket")))]
mod token_bucket;
#[cfg(feature = "token-bucket")]
#[cfg_attr(docsrs, doc(cfg(feature = "token-bucket")))]
pub use token_bucket::{TokenBucketBackend, TokenBucketState};

#[cfg(feature = "token-bucket-redis")]
#[cfg_attr(docsrs, doc(cfg(feature = "token-bucket-redis")))]
mod redis_window;
#[cfg(feature = "token-bucket-redis")]
#[cfg_attr(docsrs, doc(cfg(feature = "token-bucket-redis")))]
pub use redis_window::RedisWindowBackend;

#[cfg(feature = "sqlite")]
#[cfg_attr(docsrs, doc(cfg(feature = "sqlite")))]
pub use sqlite::SqliteBackend;

use std::sync::Arc;

/// Core rate limiter that delegates to a [`RateLimitBackend`].
pub struct RateLimiter<B: RateLimitBackend> {
    quota: Quota,
    backend: Arc<B>,
}

impl<B: RateLimitBackend> Clone for RateLimiter<B> {
    fn clone(&self) -> Self {
        Self {
            // Quota is `Copy`; the backend is shared behind an `Arc`, so
            // cloning costs one refcount bump and needs no `B: Clone`.
            quota: self.quota,
            backend: Arc::clone(&self.backend),
        }
    }
}

impl<B: RateLimitBackend> RateLimiter<B> {
    /// Create a new rate limiter with the given quota and backend.
    pub fn new(quota: Quota, backend: B) -> Self {
        Self {
            quota,
            backend: Arc::new(backend),
        }
    }

    /// Check whether the caller identified by `key` is allowed to proceed.
    pub async fn check(&self, key: &str) -> RateLimitResult {
        self.backend.check(key, &self.quota).await
    }

    /// Synchronous version of [`check`](RateLimiter::check).
    ///
    /// Blocks the current thread until the check completes.
    /// Useful for synchronous frameworks (e.g. Actix, Rocket).
    pub fn check_sync(&self, key: &str) -> RateLimitResult {
        // INVARIANT: building a current-thread runtime fails only on I/O
        // or allocation errors; a synchronous API that owns its runtime
        // has no meaningful recovery path.
        #[allow(clippy::expect_used)]
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("failed to create tokio runtime for sync check");
        rt.block_on(self.check(key))
    }
}

#[cfg(feature = "in-memory")]
pub use keyed::KeyedRateLimiter;

#[cfg(feature = "in-memory")]
mod keyed {
    use std::sync::Arc;

    use dashmap::DashMap;

    use crate::backend::RateLimitBackend;
    use crate::metrics::RateLimitResult;
    use crate::quota::Quota;

    /// Per-key rate limiter that tracks separate rate limits for each key.
    ///
    /// Keys either use the default quota or a per-key override set via
    /// [`with_quota_for_key`](KeyedRateLimiter::with_quota_for_key).
    /// Overrides live in a `DashMap` consulted by borrowed key on every
    /// check; the check decision itself is delegated straight to the
    /// shared backend, so the warm path performs no allocation.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use throttle_kit::{KeyedRateLimiter, Quota, InMemoryBackend};
    ///
    /// #[tokio::main]
    /// async fn main() {
    ///     let backend = InMemoryBackend::new();
    ///     let limiter = KeyedRateLimiter::new(Quota::per_second(100), backend);
    ///
    ///     // Tighter limit for login endpoint
    ///     limiter.with_quota_for_key("login", Quota::per_second(10));
    ///
    ///     let result = limiter.check("192.168.1.1").await;
    ///     assert!(result.allowed);
    /// }
    /// ```
    pub struct KeyedRateLimiter<B: RateLimitBackend> {
        /// Quota overrides for specific keys; keys without an override
        /// use `default_quota`.
        overrides: DashMap<String, Quota>,
        default_quota: Quota,
        // Shared by every key: the backend is behind an `Arc`, so the
        // check path needs no clone of it (or of any limiter wrapper).
        backend: Arc<B>,
    }

    impl<B: RateLimitBackend> KeyedRateLimiter<B> {
        /// Create a new keyed rate limiter with the given default quota and backend.
        pub fn new(default_quota: Quota, backend: B) -> Self {
            Self {
                overrides: DashMap::new(),
                default_quota,
                backend: Arc::new(backend),
            }
        }

        /// Override the rate limit quota for a specific key.
        ///
        /// This replaces any existing override for the key. The next call
        /// to [`check`](KeyedRateLimiter::check) uses this quota.
        pub fn with_quota_for_key(&self, key: &str, quota: Quota) {
            self.overrides.insert(key.to_owned(), quota);
        }

        /// Check whether the caller identified by `key` is allowed to proceed.
        ///
        /// The warm path (any repeated check) is allocation-free: the
        /// override map is read by borrowed key, and the decision comes
        /// straight from the shared backend — no per-key limiter is
        /// materialized or cloned. The map guard is never held across
        /// the backend `await`.
        pub async fn check(&self, key: &str) -> RateLimitResult {
            let quota = match self.overrides.get(key) {
                Some(entry) => *entry.value(),
                None => self.default_quota,
            };
            self.backend.check(key, &quota).await
        }

        /// Synchronous version of [`check`](KeyedRateLimiter::check).
        ///
        /// Blocks the current thread until the check completes.
        /// Useful for synchronous frameworks (e.g. Actix, Rocket).
        pub fn check_sync(&self, key: &str) -> RateLimitResult {
            // INVARIANT: building a current-thread runtime fails only on
            // I/O or allocation errors; a synchronous API that owns its
            // runtime has no meaningful recovery path.
            #[allow(clippy::expect_used)]
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("failed to create tokio runtime for sync check");
            rt.block_on(self.check(key))
        }
    }

    #[cfg(test)]
    mod keyed_tests {
        use super::KeyedRateLimiter;

        use crate::backend::InMemoryBackend;
        use crate::quota::Quota;

        #[tokio::test]
        async fn warm_path_inserts_nothing() {
            // Default-quota keys are never materialized in the override
            // map: repeated checks stay a borrowed-key read (no
            // allocation, no per-key limiter objects). Only
            // `with_quota_for_key` writes.
            let limiter = KeyedRateLimiter::new(Quota::per_second(10), InMemoryBackend::new());

            limiter.check("warm").await;
            limiter.check("warm").await;
            assert!(
                limiter.overrides.is_empty(),
                "default-quota checks must not populate the override map"
            );

            limiter.with_quota_for_key("warm", Quota::per_second(2));
            assert_eq!(limiter.overrides.len(), 1);
            let r = limiter.check("warm").await;
            assert!(r.allowed);
            assert_eq!(r.limit, 2, "the override quota must apply");
        }
    }
}

// Tests exercise failure paths and invariants directly; unwrap/expect,
// slicing, and panicking asserts are acceptable here — violations
// surface as test failures, not production panics.
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn quota_per_second() {
        let q = Quota::per_second(10);
        assert_eq!(q.burst, 10);
        assert_eq!(q.interval(), Duration::from_millis(100));
    }

    #[test]
    fn quota_per_minute() {
        let q = Quota::per_minute(100);
        assert_eq!(q.burst, 100);
        assert_eq!(q.interval(), Duration::from_millis(600));
    }

    #[test]
    fn quota_per_hour() {
        let q = Quota::per_hour(3600);
        assert_eq!(q.burst, 3600);
        assert_eq!(q.interval(), Duration::from_secs(1));
    }

    #[test]
    fn quota_allow_burst() {
        let q = Quota::per_second(10).allow_burst(20);
        assert_eq!(q.burst, 20);
    }

    #[test]
    fn rate_limit_result_fields() {
        let r = RateLimitResult {
            allowed: true,
            remaining: 5,
            reset_at: std::time::Instant::now(),
            limit: 10,
            retry_after: None,
        };
        assert!(r.allowed);
        assert_eq!(r.remaining, 5);
        assert_eq!(r.limit, 10);
        assert!(r.retry_after.is_none());
    }

    #[test]
    fn rate_limit_result_headers() {
        let r = RateLimitResult {
            allowed: true,
            remaining: 7,
            reset_at: std::time::Instant::now() + Duration::from_secs(30),
            limit: 10,
            retry_after: None,
        };
        let headers = r.headers();
        assert_eq!(headers.len(), 3);
        assert_eq!(headers[0].0, "X-RateLimit-Limit");
        assert_eq!(headers[0].1, "10");
        assert_eq!(headers[1].0, "X-RateLimit-Remaining");
        assert_eq!(headers[1].1, "7");
        assert_eq!(headers[2].0, "X-RateLimit-Reset");
    }

    #[test]
    fn rate_limit_result_retry_after() {
        let r = RateLimitResult {
            allowed: false,
            remaining: 0,
            reset_at: std::time::Instant::now(),
            limit: 10,
            retry_after: Some(Duration::from_millis(100)),
        };
        assert!(!r.allowed);
        assert_eq!(r.retry_after, Some(Duration::from_millis(100)));
    }

    #[cfg(feature = "in-memory")]
    #[test]
    fn in_memory_backend_new() {
        let _ = InMemoryBackend::new();
    }

    #[cfg(feature = "in-memory")]
    #[test]
    fn in_memory_backend_default() {
        let _ = InMemoryBackend::default();
    }

    #[test]
    fn rate_limit_error_display() {
        let e = RateLimitError::RateLimited;
        assert_eq!(e.to_string(), "rate limit exceeded");

        let e = RateLimitError::BackendError("connection refused".into());
        assert_eq!(
            e.to_string(),
            "rate limit backend error: connection refused"
        );
    }

    #[cfg(feature = "in-memory")]
    #[tokio::test]
    async fn first_request_is_allowed() {
        let backend = InMemoryBackend::new();
        let limiter = RateLimiter::new(Quota::per_second(10), backend);
        let result = limiter.check("user-1").await;
        assert!(result.allowed);
        // GCRA remaining (matching the Redis GCRA backend): the number of
        // conforming requests visible right now, floor((new_tat - now) /
        // emission), which is 1 for a fresh key — not the token-bucket
        // `burst - consumed` this backend reported before the pure
        // `gcra_decide` core was extracted.
        assert_eq!(result.remaining, 1);
        assert_eq!(result.limit, 10);
        assert!(result.retry_after.is_none());
    }

    #[cfg(feature = "in-memory")]
    #[tokio::test]
    async fn rate_limit_exhaustion() {
        let backend = InMemoryBackend::new();
        let limiter = RateLimiter::new(Quota::per_second(2), backend);
        let r1 = limiter.check("user-1").await;
        assert!(r1.allowed);
        let r2 = limiter.check("user-1").await;
        assert!(r2.allowed);
        let r3 = limiter.check("user-1").await;
        assert!(!r3.allowed);
        assert!(r3.retry_after.is_some());
    }

    #[cfg(feature = "in-memory")]
    #[tokio::test]
    async fn keyed_limiter_default_quota() {
        use crate::KeyedRateLimiter;
        let backend = InMemoryBackend::new();
        let limiter = KeyedRateLimiter::new(Quota::per_second(5), backend);

        let r = limiter.check("client-1").await;
        assert!(r.allowed);
        assert_eq!(r.limit, 5);
    }

    #[cfg(feature = "in-memory")]
    #[tokio::test]
    async fn keyed_limiter_custom_quota_per_key() {
        use crate::KeyedRateLimiter;
        let backend = InMemoryBackend::new();
        let limiter = KeyedRateLimiter::new(Quota::per_second(100), backend);

        // Tighter limit for login
        limiter.with_quota_for_key("login", Quota::per_second(2));

        let r_login = limiter.check("login").await;
        assert!(r_login.allowed);
        assert_eq!(r_login.limit, 2);

        let r_api = limiter.check("api").await;
        assert!(r_api.allowed);
        assert_eq!(r_api.limit, 100);
    }

    #[cfg(feature = "in-memory")]
    #[tokio::test]
    async fn keyed_limiter_isolation() {
        use crate::KeyedRateLimiter;
        let backend = InMemoryBackend::new();
        let limiter = KeyedRateLimiter::new(Quota::per_second(1), backend);

        let r1 = limiter.check("a").await;
        assert!(r1.allowed);

        // "a" is exhausted but "b" should be fine
        let r1_again = limiter.check("a").await;
        assert!(!r1_again.allowed);

        let r2 = limiter.check("b").await;
        assert!(r2.allowed);
    }

    #[cfg(feature = "in-memory")]
    #[test]
    fn keyed_limiter_sync_check() {
        use crate::KeyedRateLimiter;
        let backend = InMemoryBackend::new();
        let limiter = KeyedRateLimiter::new(Quota::per_second(10), backend);

        let r = limiter.check_sync("client-1");
        assert!(r.allowed);
        assert_eq!(r.limit, 10);
    }

    #[cfg(feature = "in-memory")]
    #[tokio::test]
    async fn keyed_limiter_headers() {
        use crate::KeyedRateLimiter;
        let backend = InMemoryBackend::new();
        let limiter = KeyedRateLimiter::new(Quota::per_second(10), backend);

        let r = limiter.check("client-1").await;
        let headers = r.headers();
        assert!(headers.iter().any(|(k, _)| *k == "X-RateLimit-Limit"));
        assert!(
            headers
                .iter()
                .any(|(k, v)| *k == "X-RateLimit-Remaining" && v == "1")
        );
    }

    #[cfg(feature = "in-memory")]
    #[test]
    fn sync_check_basic() {
        let backend = InMemoryBackend::new();
        let limiter = RateLimiter::new(Quota::per_second(10), backend);
        let r = limiter.check_sync("user-1");
        assert!(r.allowed);
    }
}
