//! Upload / download speed limits for attachments, like a torrent client's (one limit shared by
//! every transfer). Calls, voice, video and chat are never limited.
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Limits { pub up: Bucket, pub down: Bucket }

/// Token bucket: `rate` bytes per second, bursts of at most one second's worth.
#[derive(Default)]
pub(crate) struct Bucket { st: Mutex<(f64, Option<Instant>)> }
impl Bucket {
    /// Wait until `n` more bytes may go at `kbps` KB/s (0 = unlimited).
    pub async fn take(&self, n: usize, kbps: u32) {
        if kbps == 0 { return; }
        let rate = kbps as f64 * 1024.0;
        loop {
            let wait = {
                let mut s = self.st.lock().unwrap();
                let now = Instant::now();
                let last = s.1.unwrap_or(now);
                s.0 = (s.0 + now.duration_since(last).as_secs_f64() * rate).min(rate);
                s.1 = Some(now);
                // A piece bigger than a second's worth may go once the bucket is full (it goes
                // negative, so the next one waits longer).
                let need = (n as f64).min(rate);
                if s.0 >= need { s.0 -= n as f64; return; }
                Duration::from_secs_f64((need - s.0) / rate)
            };
            tokio::time::sleep(wait.max(Duration::from_millis(5))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn limits_speed() {
        let b = super::Bucket::default();
        let t = std::time::Instant::now();
        for _ in 0..30 { b.take(10 * 1024, 100).await; } // 300 KB at 100 KB/s
        let s = t.elapsed().as_secs_f64();
        assert!(s > 2.5 && s < 4.0, "{s}");
        let t = std::time::Instant::now();
        for _ in 0..30 { b.take(10 * 1024, 0).await; }
        assert!(t.elapsed().as_millis() < 50);
    }
}
