// Live-gated wire tests: unwrap/expect, slicing, and panicking asserts are
// the test signal here.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic
)]
#![cfg(feature = "token-bucket-redis")]

//! Live Redis fixed-window integration tests for [`RedisWindowBackend`] —
//! the INCR/EXPIRE decision loop cannot run against the in-memory mock,
//! so these are fixture-gated like `redis_gcra_live.rs`:
//!
//! ```sh
//! docker run -d --name throttle-kit-redis -p 6379:6379 redis:7
//! cargo test --features token-bucket-redis --test redis_window_live -- --ignored --nocapture
//! ```
//!
//! What these prove beyond the unit tests:
//! - the fixed-window counter admits exactly `max_requests` per window;
//! - denials carry a positive `retry_after` and a zero `remaining`;
//! - distinct keys are fully independent counters.

use std::time::Duration;

use throttle_kit::{Quota, RateLimitBackend, RedisWindowBackend};

/// Default matches the documented fixture; override with
/// `THROTTLE_KIT_REDIS_URL` when 6379 is taken (CI uses the service port).
fn redis_url() -> String {
    std::env::var("THROTTLE_KIT_REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379/".into())
}

async fn backend() -> RedisWindowBackend {
    RedisWindowBackend::connect(&redis_url()).await.unwrap()
}

async fn reset_keys(prefixes: &[&str]) {
    let client = redis::Client::open(redis_url()).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    for prefix in prefixes {
        let pattern = format!("rate_limit:{prefix}:*");
        let keys: Vec<String> = redis::cmd("KEYS")
            .arg(&pattern)
            .query_async(&mut conn)
            .await
            .unwrap();
        if !keys.is_empty() {
            let _: () = redis::cmd("DEL")
                .arg(keys)
                .query_async(&mut conn)
                .await
                .unwrap();
        }
    }
}

#[tokio::test]
#[ignore = "requires a live Redis server (docker run -p 6379:6379 redis:7)"]
async fn fixed_window_admits_exactly_max_requests() {
    let backend = backend().await;
    reset_keys(&["win-live"]).await;

    let quota = Quota::per_minute(3);
    let mut denials = 0;
    for i in 0..5 {
        let result = backend.check("win-live", &quota).await;
        if i < 3 {
            assert!(
                result.allowed,
                "request {i} must be allowed in a fresh window"
            );
            assert!(result.retry_after.is_none());
        } else {
            denials += 1;
            assert!(!result.allowed, "request {i} must be denied past the limit");
            let retry_after = result.retry_after.expect("denials must carry retry_after");
            assert!(
                retry_after <= Duration::from_secs(60),
                "retry_after stays in-window"
            );
            assert_eq!(result.remaining, 0, "denied checks have nothing left");
        }
    }
    assert_eq!(denials, 2);
}

#[tokio::test]
#[ignore = "requires a live Redis server (docker run -p 6379:6379 redis:7)"]
async fn distinct_keys_are_independent_counters() {
    let backend = backend().await;
    reset_keys(&["win-a", "win-b"]).await;

    let quota = Quota::per_minute(1);
    assert!(backend.check("win-a", &quota).await.allowed);
    // win-a is now exhausted; win-b must still have its own budget.
    let b = backend.check("win-b", &quota).await;
    assert!(b.allowed, "separate key must not share the counter");
    let a2 = backend.check("win-a", &quota).await;
    assert!(!a2.allowed, "exhausted key stays denied");
}
