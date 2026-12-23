//! In-memory runtime telemetry: uptime, error counters, alert tracking, and a
//! bounded ring buffer of recent fetch/send failures exposed via admin
//! `/status`.

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const MAX_RECENT_ERRORS: usize = 10;
const MAX_ERROR_DETAIL_CHARS: usize = 120;
pub(crate) const ALERT_THRESHOLD: u32 = 3;
pub(crate) const ALERT_COOLDOWN_SECS: i64 = 6 * 3600;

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

/// Process (or test-scoped) telemetry container: uptime, fetch/send error
/// counts, recent error ring buffer, and consecutive-failure alert tracker.
pub struct Telemetry {
    started_at: Instant,
    fetch_errors: AtomicU64,
    send_errors: AtomicU64,
    recent_errors: Mutex<VecDeque<RecentError>>,
    alert_tracker: Mutex<AlertTracker>,
}

impl Default for Telemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl Telemetry {
    pub fn new() -> Self {
        Telemetry {
            started_at: Instant::now(),
            fetch_errors: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            recent_errors: Mutex::new(VecDeque::with_capacity(MAX_RECENT_ERRORS)),
            alert_tracker: Mutex::new(AlertTracker::default()),
        }
    }

    pub fn record_fetch_error(&self, site: &str, detail: &str) {
        self.fetch_errors.fetch_add(1, Ordering::Relaxed);
        let mut buf = self.recent_errors.lock();
        push_recent_into(
            &mut buf,
            &format!("fetch:{site}"),
            detail,
            crate::db::unix_now(),
        );
    }

    pub fn record_send_error(&self, detail: &str) {
        self.send_errors.fetch_add(1, Ordering::Relaxed);
        let mut buf = self.recent_errors.lock();
        push_recent_into(&mut buf, "send", detail, crate::db::unix_now());
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        let uptime_secs = self.started_at.elapsed().as_secs();
        let recent = self.recent_errors.lock().iter().cloned().collect();
        TelemetrySnapshot {
            uptime_secs,
            fetch_errors: self.fetch_errors.load(Ordering::Relaxed),
            send_errors: self.send_errors.load(Ordering::Relaxed),
            recent,
        }
    }

    pub fn note_fetch_success(&self, site: &str) {
        self.alert_tracker.lock().note_success(site);
    }

    pub fn note_fetch_failure(
        &self,
        site: &str,
        err: &x_media::site::FetchError,
    ) -> Option<String> {
        self.alert_tracker.lock().note_failure(
            site,
            err,
            crate::db::unix_now(),
            x_media::site::twitter_auth_enabled(),
            x_media::site::bilibili_cookie_configured(),
        )
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertKind {
    TwitterAuth,
    BilibiliRiskControl,
}

#[derive(Default, Debug)]
struct AlertBucket {
    consecutive: u32,
    last_alert_at: Option<i64>,
}

/// Tracks consecutive site-level auth / risk-control failures and rate-limits
/// admin alerts with a cooldown window so outages don't flood admin DMs.
#[derive(Default, Debug)]
pub(crate) struct AlertTracker {
    twitter: AlertBucket,
    bilibili: AlertBucket,
}

pub(crate) fn classify_alert(site: &str, err: &x_media::site::FetchError) -> Option<AlertKind> {
    use x_media::site::FetchError;
    match (site, err) {
        ("twitter", FetchError::Blocked) => Some(AlertKind::TwitterAuth),
        ("bilibili", FetchError::Blocked | FetchError::RiskControl { .. }) => {
            Some(AlertKind::BilibiliRiskControl)
        }
        _ => None,
    }
}

impl AlertTracker {
    pub(crate) fn note_success(&mut self, site: &str) {
        match site {
            "twitter" => self.twitter.consecutive = 0,
            "bilibili" => self.bilibili.consecutive = 0,
            _ => {}
        }
    }

    pub(crate) fn note_failure(
        &mut self,
        site: &str,
        err: &x_media::site::FetchError,
        now_secs: i64,
        twitter_auth_set: bool,
        bilibili_cookie_set: bool,
    ) -> Option<String> {
        let kind = classify_alert(site, err)?;
        let bucket = match kind {
            AlertKind::TwitterAuth => &mut self.twitter,
            AlertKind::BilibiliRiskControl => &mut self.bilibili,
        };
        bucket.consecutive = bucket.consecutive.saturating_add(1);
        if bucket.consecutive < ALERT_THRESHOLD {
            return None;
        }
        if let Some(last) = bucket.last_alert_at
            && now_secs.saturating_sub(last) < ALERT_COOLDOWN_SECS
        {
            return None;
        }
        bucket.last_alert_at = Some(now_secs);
        let count = bucket.consecutive;
        Some(format_alert(
            kind,
            count,
            err,
            twitter_auth_set,
            bilibili_cookie_set,
        ))
    }
}

fn format_alert(
    kind: AlertKind,
    count: u32,
    err: &x_media::site::FetchError,
    twitter_auth_set: bool,
    bilibili_cookie_set: bool,
) -> String {
    match kind {
        AlertKind::TwitterAuth => {
            let hint = if twitter_auth_set {
                "Check whether TWITTER_AUTH_TOKEN has expired or been challenged."
            } else {
                "Consider configuring TWITTER_AUTH_TOKEN."
            };
            format!("⚠️ Alert: Twitter auth/fetch blocked {count} times in a row ({err}). {hint}")
        }
        AlertKind::BilibiliRiskControl => {
            let hint = if bilibili_cookie_set {
                "Check whether BILIBILI_COOKIE needs refreshing."
            } else {
                "Consider configuring BILIBILI_COOKIE."
            };
            format!("⚠️ Alert: Bilibili risk control hit {count} times in a row ({err}). {hint}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x_media::site::FetchError;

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

    #[test]
    fn alert_tracker_respects_threshold_success_reset_and_cooldown() {
        let mut tracker = AlertTracker::default();
        let blocked = FetchError::Blocked;

        assert!(
            tracker
                .note_failure("twitter", &blocked, 100, true, false)
                .is_none()
        );
        assert!(
            tracker
                .note_failure("twitter", &blocked, 101, true, false)
                .is_none()
        );
        // Success resets the consecutive failure streak before threshold.
        tracker.note_success("twitter");
        assert!(
            tracker
                .note_failure("twitter", &blocked, 102, true, false)
                .is_none()
        );
        assert!(
            tracker
                .note_failure("twitter", &blocked, 103, true, false)
                .is_none()
        );

        let first = tracker
            .note_failure("twitter", &blocked, 104, true, false)
            .expect("3rd consecutive failure should alert");
        assert!(first.contains("TWITTER_AUTH_TOKEN"), "{first}");

        // Cooldown blocks repeat alert even after more failures.
        assert!(
            tracker
                .note_failure("twitter", &blocked, 105, true, false)
                .is_none()
        );
        assert!(
            tracker
                .note_failure(
                    "twitter",
                    &blocked,
                    104 + ALERT_COOLDOWN_SECS - 1,
                    true,
                    false
                )
                .is_none()
        );
        // Once cooldown elapses, the next failure alerts again.
        let second = tracker
            .note_failure("twitter", &blocked, 104 + ALERT_COOLDOWN_SECS, false, false)
            .expect("alert after cooldown");
        assert!(
            second.contains("configuring TWITTER_AUTH_TOKEN"),
            "{second}"
        );

        // Bilibili -352 / -412 risk control uses the structured RiskControl variant.
        let risk = FetchError::RiskControl {
            site: "bilibili",
            code: "-352".into(),
        };
        assert!(
            tracker
                .note_failure("bilibili", &risk, 200, false, false)
                .is_none()
        );
        assert!(
            tracker
                .note_failure("bilibili", &risk, 201, false, false)
                .is_none()
        );
        let bili = tracker
            .note_failure("bilibili", &risk, 202, false, false)
            .expect("bilibili alert");
        assert!(bili.contains("BILIBILI_COOKIE"), "{bili}");
        // Unrelated sites/errors never alert.
        assert!(
            tracker
                .note_failure("bsky", &FetchError::NotFound, 203, false, false)
                .is_none()
        );

        // Bilibili Blocked triggers alert too, cookie-configured hint differs,
        // and twitter/bilibili streaks stay isolated.
        let mut isolated = AlertTracker::default();
        assert!(
            isolated
                .note_failure("bilibili", &FetchError::Blocked, 300, false, true)
                .is_none()
        );
        isolated.note_success("twitter");
        assert!(
            isolated
                .note_failure("bilibili", &FetchError::Blocked, 301, false, true)
                .is_none()
        );
        let msg = isolated
            .note_failure("bilibili", &FetchError::Blocked, 302, false, true)
            .expect("twitter success must not reset bilibili streak");
        assert!(msg.contains("needs refreshing"), "{msg}");
    }

    #[test]
    fn telemetry_public_api_counts_records_and_alerts() {
        let tel = Telemetry::new();
        tel.record_fetch_error("pixiv", "err\t1\nline2");
        tel.record_send_error("send boom");
        let snap = tel.snapshot();
        assert_eq!(snap.fetch_errors, 1);
        assert_eq!(snap.send_errors, 1);
        assert_eq!(snap.recent.len(), 2);
        assert_eq!(snap.recent[0].component, "fetch:pixiv");
        assert_eq!(snap.recent[1].component, "send");
        assert!(!snap.recent[0].detail.contains('\n'));

        assert!(
            tel.note_fetch_failure("twitter", &FetchError::Blocked)
                .is_none()
        );
        tel.note_fetch_success("twitter");
        assert!(
            tel.note_fetch_failure("twitter", &FetchError::Blocked)
                .is_none()
        );
        assert!(
            tel.note_fetch_failure("twitter", &FetchError::Blocked)
                .is_none()
        );
        assert!(
            tel.note_fetch_failure("twitter", &FetchError::Blocked)
                .is_some()
        );
    }
}
