//! In-memory runtime telemetry: uptime, error counters, and a bounded ring
//! buffer of recent fetch/send failures exposed via admin `/status`.

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const MAX_RECENT_ERRORS: usize = 10;
const MAX_ERROR_DETAIL_CHARS: usize = 120;

static STARTED_AT: LazyLock<Instant> = LazyLock::new(Instant::now);
static FETCH_ERRORS: AtomicU64 = AtomicU64::new(0);
static SEND_ERRORS: AtomicU64 = AtomicU64::new(0);
static RECENT_ERRORS: LazyLock<Mutex<VecDeque<RecentError>>> =
    LazyLock::new(|| Mutex::new(VecDeque::with_capacity(MAX_RECENT_ERRORS)));

#[derive(Clone, Debug)]
pub struct RecentError {
    pub timestamp: i64,
    pub component: String,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct TelemetrySnapshot {
    pub uptime_secs: u64,
    pub fetch_errors: u64,
    pub send_errors: u64,
    pub recent: Vec<RecentError>,
}

fn push_recent_into(
    buf: &mut VecDeque<RecentError>,
    component: &str,
    detail: &str,
    timestamp: i64,
) {
    if buf.len() >= MAX_RECENT_ERRORS {
        buf.pop_front();
    }
    let clean: String = detail
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_ERROR_DETAIL_CHARS)
        .collect();
    buf.push_back(RecentError {
        timestamp,
        component: component.to_string(),
        detail: clean,
    });
}

pub fn record_fetch_error(site: &str, detail: &str) {
    let _ = *STARTED_AT;
    FETCH_ERRORS.fetch_add(1, Ordering::Relaxed);
    let mut buf = RECENT_ERRORS.lock();
    push_recent_into(
        &mut buf,
        &format!("fetch:{site}"),
        detail,
        crate::db::unix_now(),
    );
}

pub fn record_send_error(detail: &str) {
    let _ = *STARTED_AT;
    SEND_ERRORS.fetch_add(1, Ordering::Relaxed);
    let mut buf = RECENT_ERRORS.lock();
    push_recent_into(&mut buf, "send", detail, crate::db::unix_now());
}

pub fn snapshot() -> TelemetrySnapshot {
    let uptime_secs = STARTED_AT.elapsed().as_secs();
    let recent = RECENT_ERRORS.lock().iter().cloned().collect();
    TelemetrySnapshot {
        uptime_secs,
        fetch_errors: FETCH_ERRORS.load(Ordering::Relaxed),
        send_errors: SEND_ERRORS.load(Ordering::Relaxed),
        recent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_error_ring_caps_entries_and_sanitizes_details() {
        let mut buf = VecDeque::with_capacity(MAX_RECENT_ERRORS);
        for i in 0..15 {
            push_recent_into(
                &mut buf,
                "fetch:twitter",
                &format!("err\n{i} {}", "x".repeat(200)),
                i,
            );
        }
        assert_eq!(buf.len(), MAX_RECENT_ERRORS);
        assert_eq!(buf.front().unwrap().timestamp, 5);
        assert_eq!(buf.back().unwrap().timestamp, 14);
        assert!(!buf.back().unwrap().detail.contains('\n'));
        assert_eq!(
            buf.back().unwrap().detail.chars().count(),
            MAX_ERROR_DETAIL_CHARS
        );
    }
}
