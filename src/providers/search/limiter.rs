//! Concurrency and pacing of search requests.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub const MAX_CONCURRENT_SEARCH_REQUESTS: usize = 6;
/// Pacing target below Exa Starter's 10 QPS limit so OS timer jitter cannot breach 10/s.
pub const DEFAULT_MAX_SEARCH_QPS: f64 = 9.0;

/// Enforces both max concurrent in-flight search calls and a strict QPS ceiling across lanes.
pub struct SearchLimiter {
    semaphore: Arc<Semaphore>,
    min_interval: Duration,
    next_slot: Mutex<Option<Instant>>,
}

impl SearchLimiter {
    pub fn new(max_concurrent: usize, max_qps: f64) -> Self {
        let min_interval = if max_qps > 0.0 && max_qps.is_finite() {
            Duration::from_secs_f64(1.0 / max_qps)
        } else {
            Duration::ZERO
        };
        Self {
            semaphore: Arc::new(Semaphore::new(max_concurrent.max(1))),
            min_interval,
            next_slot: Mutex::new(None),
        }
    }

    pub async fn acquire(&self) -> Option<OwnedSemaphorePermit> {
        let permit = self.semaphore.clone().acquire_owned().await.ok()?;
        if !self.min_interval.is_zero() {
            let sleep_until = {
                let mut next = self.next_slot.lock().expect("search_limiter lock poisoned");
                let now = Instant::now();
                let slot = match *next {
                    Some(t) if t > now => t,
                    _ => now,
                };
                *next = Some(slot + self.min_interval);
                slot
            };
            let now = Instant::now();
            if sleep_until > now {
                tokio::time::sleep_until(tokio::time::Instant::from_std(sleep_until)).await;
            }
        }
        Some(permit)
    }
}

impl Default for SearchLimiter {
    fn default() -> Self {
        Self::new(MAX_CONCURRENT_SEARCH_REQUESTS, DEFAULT_MAX_SEARCH_QPS)
    }
}
