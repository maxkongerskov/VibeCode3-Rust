//! Resident-set-size measurement for the bench process (the harness runs
//! in-process here exactly like it does inside the VibeCode3 app, so the
//! bench process's RSS is a faithful stand-in for the harness's memory
//! contribution to the host app).
//!
//! `ps -o rss=` gives the kernel-reported RSS in KiB on both macOS and Linux
//! with no extra dependencies and no privileges; the peak sampler polls it on
//! a background thread so multi-second turns get a real high-water mark.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// Current RSS of this process in KiB, as the kernel reports it.
pub fn rss_kib() -> u64 {
    let pid = std::process::id().to_string();
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output();
    let Ok(output) = output else {
        return 0;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim().parse::<u64>().unwrap_or(0)
}

/// Background high-water-mark sampler: polls RSS on a thread while the
/// benchmark drives a turn, and folds in one final synchronous read when
/// stopped (the poll may have missed the last allocation window).
pub struct PeakRssSampler {
    stop: Arc<AtomicBool>,
    peak: Arc<AtomicU64>,
    handle: Option<JoinHandle<()>>,
}

impl PeakRssSampler {
    pub fn start(interval: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(0));
        let thread_stop = Arc::clone(&stop);
        let thread_peak = Arc::clone(&peak);
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                let current = rss_kib();
                if current > 0 {
                    thread_peak.fetch_max(current, Ordering::SeqCst);
                }
                std::thread::sleep(interval);
            }
        });
        Self {
            stop,
            peak,
            handle: Some(handle),
        }
    }

    /// High-water mark so far (never below a fresh synchronous read, so a
    /// single-shot measurement before/after works even without polling).
    pub fn peak_kib(&self) -> u64 {
        self.peak.load(Ordering::SeqCst).max(rss_kib())
    }

    /// Final high-water mark: signal the poller, join it, fold in one last
    /// synchronous read.
    pub fn stop(mut self) -> u64 {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        self.peak_kib()
    }
}
