use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Shared byte budget for every transfer of one client, in both directions. 0 means unlimited.
#[derive(Clone, Default)]
pub struct RateLimit(Arc<Mutex<Bucket>>);

#[derive(Default)]
struct Bucket {
    bytes_per_sec: u64,
    available: f64,
    last: Option<Instant>,
}

impl RateLimit {
    pub fn set_kib_per_sec(&self, kib: u32) {
        let mut b = self.0.lock().unwrap();
        b.bytes_per_sec = kib as u64 * 1024;
        b.available = 0.0;
        b.last = None;
    }

    pub fn is_limited(&self) -> bool {
        self.0.lock().unwrap().bytes_per_sec > 0
    }

    /// Charges `n` bytes; returns how long the caller must wait before moving more.
    pub fn take(&self, n: usize) -> Duration {
        let mut b = self.0.lock().unwrap();
        if b.bytes_per_sec == 0 {
            return Duration::ZERO;
        }
        let rate = b.bytes_per_sec as f64;
        let now = Instant::now();
        let burst = rate.max(64.0 * 1024.0);
        let refill = b.last.map_or(burst, |t| now.duration_since(t).as_secs_f64() * rate);
        b.available = (b.available + refill).min(burst) - n as f64;
        b.last = Some(now);
        if b.available >= 0.0 { Duration::ZERO } else { Duration::from_secs_f64(-b.available / rate) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_never_waits() {
        let r = RateLimit::default();
        assert_eq!(r.take(10 << 20), Duration::ZERO);
    }

    #[test]
    fn debt_becomes_wait() {
        let r = RateLimit::default();
        r.set_kib_per_sec(100);
        assert_eq!(r.take(100 * 1024), Duration::ZERO);
        let w = r.take(50 * 1024);
        assert!(w > Duration::from_millis(450) && w <= Duration::from_millis(500), "{w:?}");
        r.set_kib_per_sec(0);
        assert_eq!(r.take(1 << 30), Duration::ZERO);
    }
}
