//! Redis fixed-window counter backend — ported from Tachyon's
//! `RedisStore` (`server/middleware/rate_limit.rs`).
//!
//! Decision loop, byte-for-byte the one Tachyon shipped: the window
//! start is the Unix timestamp floored to `window_secs`, the counter
//! key is `rate_limit:{key}:{window_start}`, the request INCRs it (with
//! an EXPIRE on the first increment of each window), and headers are
//! derived from the counter — `remaining = max - count` clamped at 0,
//! `retry_after` = seconds left in the window on denial.
//!
//! This is a *fixed-window* limiter, not token-bucket-with-Redis: it is
//! the distributed backend Tachyon ran in production, kept verbatim so
//! the port preserves observable behavior (a burst at a window boundary
//! admits `2 × max` — the known fixed-window trade-off). For GCRA's
//! continuous semantics use [`RedisBackend`](crate::RedisBackend).
//!
//! Like the GCRA Redis backend, backend errors **fail open**: the
//! request is allowed and the error is logged.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use redis::aio::MultiplexedConnection;

use crate::backend::RateLimitBackend;
use crate::error::RateLimitError;
use crate::metrics::RateLimitResult;
use crate::quota::Quota;

/// Redis fixed-window rate limiter (`INCR` + `EXPIRE` decision loop).
#[derive(Debug, Clone)]
pub struct RedisWindowBackend {
    conn: MultiplexedConnection,
}

impl RedisWindowBackend {
    /// Wrap an existing multiplexed connection.
    pub fn new(conn: MultiplexedConnection) -> Self {
        Self { conn }
    }

    /// Connect to Redis at `url` (e.g. `"redis://127.0.0.1/"`).
    pub async fn connect(url: &str) -> Result<Self, RateLimitError> {
        let client =
            redis::Client::open(url).map_err(|e| RateLimitError::BackendError(e.to_string()))?;
        Self::from_client(client).await
    }

    /// Connect using an existing [`redis::Client`].
    pub async fn from_client(client: redis::Client) -> Result<Self, RateLimitError> {
        let conn = client
            .get_multiplexed_async_connection()
            .await
            .map_err(|e| RateLimitError::BackendError(e.to_string()))?;
        Ok(Self::new(conn))
    }

    /// One windowed counter check; returns the header-grade numbers.
    ///
    /// Mirrors Tachyon's `RedisStore::check_rate_limit` exactly: same
    /// key layout, same INCR/EXPIRE order, same remaining/reset math
    /// (integer seconds; the window boundary is Unix-aligned).
    pub async fn check_rate_limit(
        &self,
        key: &str,
        max_requests: u32,
        window_secs: u64,
    ) -> Result<RateLimitResult, RateLimitError> {
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();
        let window_start = (now_secs / window_secs) * window_secs;
        let redis_key = format!("rate_limit:{key}:{window_start}");

        let mut conn = self.conn.clone();
        let count: i64 = redis::AsyncCommands::incr(&mut conn, &redis_key, 1i64)
            .await
            .map_err(|e| RateLimitError::BackendError(e.to_string()))?;

        if count == 1 {
            let _: () = redis::AsyncCommands::expire(&mut conn, &redis_key, window_secs as i64)
                .await
                .map_err(|e| RateLimitError::BackendError(e.to_string()))?;
        }

        let secs_left = window_secs.saturating_sub(now_secs - window_start);
        let allowed = count <= i64::from(max_requests);
        let remaining = if allowed {
            (max_requests - u32::try_from(count).unwrap_or(0)) as u64
        } else {
            0
        };
        let retry_after = Duration::from_secs(secs_left);
        let reset_at = Instant::now() + retry_after;

        Ok(RateLimitResult {
            allowed,
            remaining,
            reset_at,
            limit: u64::from(max_requests),
            retry_after: if allowed { None } else { Some(retry_after) },
        })
    }
}

impl RateLimitBackend for RedisWindowBackend {
    async fn check(&self, key: &str, quota: &Quota) -> RateLimitResult {
        // Fixed window: the natural window is the quota's interval
        // scaled so `max_requests` fits — use burst requests per the
        // interval, i.e. window = interval, max = burst.
        match self
            .check_rate_limit(key, quota.burst, quota.interval().as_secs().max(1))
            .await
        {
            Ok(result) => result,
            Err(RateLimitError::BackendError(msg)) => {
                // On Redis errors, fail open — allow the request.
                eprintln!("redis window backend error, failing open: {msg}");
                RateLimitResult {
                    allowed: true,
                    remaining: 0,
                    reset_at: Instant::now() + quota.interval(),
                    limit: u64::from(quota.burst),
                    retry_after: None,
                }
            }
            Err(e) => {
                tracing::warn!("unexpected rate limit error, failing open: {e}");
                RateLimitResult {
                    allowed: true,
                    remaining: 0,
                    reset_at: Instant::now() + quota.interval(),
                    limit: u64::from(quota.burst),
                    retry_after: None,
                }
            }
        }
    }
}
