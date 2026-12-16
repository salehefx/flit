use std::sync::Mutex;
use std::time::Instant;

use tokio_util::sync::CancellationToken;

struct Bucket {
    /// Bytes per second. Zero means unlimited.
    rate: u64,
    tokens: f64,
    last: Instant,
}

/// A dynamic token bucket shared by all workers of a download (or globally).
///
/// `rate == 0` means unlimited. The rate can be changed while transfers are running.
pub struct RateLimiter {
    bucket: Mutex<Bucket>,
}

impl RateLimiter {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            bucket: Mutex::new(Bucket {
                rate: bytes_per_sec,
                tokens: 0.0,
                last: Instant::now(),
            }),
        }
    }

    pub fn unlimited() -> Self {
        Self::new(0)
    }

    pub fn rate(&self) -> u64 {
        self.bucket.lock().unwrap().rate
    }

    pub fn set_rate(&self, bytes_per_sec: u64) {
        let mut bucket = self.bucket.lock().unwrap();
        bucket.rate = bytes_per_sec;
        bucket.tokens = 0.0;
        bucket.last = Instant::now();
    }

    /// Wait until `bytes` may be transferred. Returns false if cancelled while waiting.
    pub async fn acquire(&self, bytes: u64, cancel: &CancellationToken) -> bool {
        if bytes == 0 {
            return !cancel.is_cancelled();
        }
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            let wait = {
                let mut bucket = self.bucket.lock().unwrap();
                let now = Instant::now();
                let elapsed = now.duration_since(bucket.last).as_secs_f64();
                bucket.last = now;
                if bucket.rate == 0 {
                    return true;
                }
                let rate = bucket.rate as f64;
                // Allow building up at most one second of burst, or enough for this request.
                let cap = rate.max(bytes as f64);
                bucket.tokens = (bucket.tokens + elapsed * rate).min(cap);
                let need = bytes as f64;
                if bucket.tokens >= need {
                    bucket.tokens -= need;
                    return true;
                }
                let deficit = need - bucket.tokens;
                // Sleep in small slices so rate changes take effect promptly.
                (deficit / rate).clamp(0.001, 0.1)
            };
            tokio::select! {
                _ = cancel.cancelled() => return false,
                _ = tokio::time::sleep(std::time::Duration::from_secs_f64(wait)) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn unlimited_returns_immediately() {
        let limiter = RateLimiter::unlimited();
        let cancel = CancellationToken::new();
        let start = Instant::now();
        assert!(limiter.acquire(10_000_000, &cancel).await);
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[tokio::test]
    async fn limits_transfer_rate() {
        // 20 kB/s: the first 10 kB waits ~0.5 s, and the next 10 kB another ~0.5 s.
        let limiter = RateLimiter::new(20_000);
        let cancel = CancellationToken::new();
        let start = Instant::now();
        assert!(limiter.acquire(10_000, &cancel).await);
        assert!(limiter.acquire(10_000, &cancel).await);
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(800),
            "elapsed: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(2500),
            "elapsed: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn cancelling_acquire_returns_false() {
        let limiter = RateLimiter::new(1);
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.cancel();
        });
        let start = Instant::now();
        assert!(!limiter.acquire(1_000_000, &cancel).await);
        assert!(start.elapsed() < Duration::from_millis(1000));
    }

    #[tokio::test]
    async fn rate_change_applies_without_restart() {
        let limiter = RateLimiter::new(1);
        let cancel = CancellationToken::new();
        let l = std::sync::Arc::new(limiter);
        let l2 = l.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            l2.set_rate(0);
        });
        let start = Instant::now();
        assert!(l.acquire(10_000_000, &cancel).await);
        assert!(start.elapsed() < Duration::from_millis(800));
    }
}
