//! Lightweight progress reporting callbacks for CLI/worker runs.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub trait RunReporter: Send + Sync {
    fn on_lanes_planned(&self, count: usize);
    fn on_urls_discovered(&self, count: usize);
    fn on_url_done(&self, ok: bool);
    fn on_lane_done(&self, lane_name: &str);
}

#[derive(Default)]
pub struct NoopReporter;

impl RunReporter for NoopReporter {
    fn on_lanes_planned(&self, _count: usize) {}
    fn on_urls_discovered(&self, _count: usize) {}
    fn on_url_done(&self, _ok: bool) {}
    fn on_lane_done(&self, _lane_name: &str) {}
}

#[derive(Default)]
pub struct StdoutReporter {
    queued_any_urls: AtomicBool,
    processed_urls: AtomicUsize,
    fetched_urls: AtomicUsize,
    failed_urls: AtomicUsize,
    planned_lanes: AtomicUsize,
    completed_lanes: AtomicUsize,
}

impl StdoutReporter {
    pub fn new() -> Self {
        Self::default()
    }
}

impl RunReporter for StdoutReporter {
    fn on_lanes_planned(&self, count: usize) {
        self.planned_lanes.store(count, Ordering::Relaxed);
        let noun = if count == 1 { "lane" } else { "lanes" };
        println!("Planned {count} {noun}. Starting crawl.");
    }

    fn on_urls_discovered(&self, count: usize) {
        if count == 0 {
            return;
        }
        if !self.queued_any_urls.swap(true, Ordering::Relaxed) {
            let noun = if count == 1 { "URL" } else { "URLs" };
            println!("Queued {count} {noun} for fetch.");
        }
    }

    fn on_url_done(&self, ok: bool) {
        let processed = self.processed_urls.fetch_add(1, Ordering::Relaxed) + 1;
        let fetched = if ok {
            self.fetched_urls.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            self.fetched_urls.load(Ordering::Relaxed)
        };
        let failed = if !ok {
            self.failed_urls.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            self.failed_urls.load(Ordering::Relaxed)
        };
        if processed == 1 || processed.is_multiple_of(5) {
            println!("Processed {processed} URLs ({fetched} fetched, {failed} failed).");
        }
    }

    fn on_lane_done(&self, lane_name: &str) {
        let completed = self.completed_lanes.fetch_add(1, Ordering::Relaxed) + 1;
        let planned = self.planned_lanes.load(Ordering::Relaxed);
        if planned > 0 {
            println!("Completed lane {completed}/{planned}: {lane_name}");
        } else {
            println!("Completed lane: {lane_name}");
        }
    }
}
