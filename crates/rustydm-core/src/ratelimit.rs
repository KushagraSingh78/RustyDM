use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

struct BucketState {
    limit_bps: Option<u64>,
    tokens: f64,
    last_refill: Instant,
}

/// Non-polling async token-bucket rate limiter.
/// When `limit_bps` is `None` (or `0`), `acquire` returns immediately.
pub struct TokenBucket {
    state: Mutex<BucketState>,
}

impl TokenBucket {
    pub fn new(limit_bps: Option<u64>) -> Self {
        let normalized = limit_bps.filter(|&v| v > 0);
        let initial_tokens = normalized.map(|v| v as f64).unwrap_or(0.0);
        Self {
            state: Mutex::new(BucketState {
                limit_bps: normalized,
                tokens: initial_tokens,
                last_refill: Instant::now(),
            }),
        }
    }

    pub async fn set_limit(&self, limit_bps: Option<u64>) {
        let normalized = limit_bps.filter(|&v| v > 0);
        let mut guard = self.state.lock().await;
        guard.limit_bps = normalized;
        guard.last_refill = Instant::now();
        if let Some(bps) = normalized {
            guard.tokens = guard.tokens.min(bps as f64);
        } else {
            guard.tokens = 0.0;
        }
    }

    pub async fn limit(&self) -> Option<u64> {
        self.state.lock().await.limit_bps
    }

    /// Reserves `bytes` tokens, sleeping without holding the lock if the bucket is depleted.
    pub async fn acquire(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }

        let sleep_duration = {
            let mut guard = self.state.lock().await;
            let Some(bps) = guard.limit_bps else {
                return;
            };
            let rate = bps as f64;
            let now = Instant::now();
            let elapsed = now.duration_since(guard.last_refill).as_secs_f64();
            guard.last_refill = now;
            // Cap positive burst accumulation to 1 second of bandwidth.
            guard.tokens = (guard.tokens + elapsed * rate).min(rate);
            guard.tokens -= bytes as f64;

            if guard.tokens < 0.0 {
                let deficit = -guard.tokens;
                Duration::from_secs_f64(deficit / rate)
            } else {
                Duration::ZERO
            }
        };

        if !sleep_duration.is_zero() {
            tokio::time::sleep(sleep_duration).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unlimited_returns_immediately() {
        let bucket = TokenBucket::new(None);
        let start = Instant::now();
        bucket.acquire(10_000_000).await;
        assert!(start.elapsed() < Duration::from_millis(50));
    }

    #[tokio::test]
    async fn limited_throttles_when_burst_exceeded() {
        let bucket = TokenBucket::new(Some(100_000));
        // Consume initial 1-second burst (100 KB) + 25 KB extra -> ~250ms sleep.
        let start = Instant::now();
        bucket.acquire(100_000).await;
        bucket.acquire(25_000).await;
        assert!(start.elapsed() >= Duration::from_millis(200));
    }
}
