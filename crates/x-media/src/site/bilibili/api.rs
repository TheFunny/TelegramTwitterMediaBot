//! Bilibili dynamic detail HTTP client, anonymous device cookies (`buvid3`/
//! `buvid4` + `bili_ticket`), and business-code / risk-control classification.

use super::{model, ticket};
use crate::site::{ExpiringToken, FetchError};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

const API_URL: &str = "https://api.bilibili.com/x/polymer/web-dynamic/v1/detail";

/// Anonymous device-fingerprint endpoint handing out `buvid3`/`buvid4`.
const SPI_URL: &str = "https://api.bilibili.com/x/frontend/finger/spi";

/// Desktop Chrome User-Agent sent with bilibili API requests so they do not
/// go out with the shared client's minimal `"Mozilla/5.0"` string.
pub(super) const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Sent with every API request: requests without it are the ones bilibili
/// risk-controls (`code -352`, HTTP 412).
pub(super) const REFERER: &str = "https://www.bilibili.com/";

/// Sent alongside `Referer` on bilibili web API requests.
pub(super) const ORIGIN: &str = "https://www.bilibili.com";

/// Web feature flag that makes the detail endpoint serialize an image/text
/// post as `major.opus` instead of the legacy `major.draw` + `desc` pair.
///
/// Not optional: without it an opus post comes back with **no text at all**
/// (`desc: null` and no `major.opus`), which is how the document title and
/// body — the post's actual content — used to be lost (verified 2026-09-17
/// on `opus/1248857553488576532`). The adapter still parses the legacy shape as
/// a fallback, in case the flag is retired.
const OPUS_FEATURE: &str = "itemOpusStyle";

/// Optional `Cookie` header value (`SESSDATA=…; bili_jct=…`) for deployments
/// that need a logged-in session. Unset by default: the adapter fetches
/// bilibili's anonymous device cookies itself (see [`cookie`]) and works
/// without any operator setup, so unlike pixiv the site stays enabled.
static COOKIE: LazyLock<Option<String>> = LazyLock::new(|| {
    std::env::var("BILIBILI_COOKIE")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
});

pub(crate) fn cookie_configured() -> bool {
    COOKIE.is_some()
}

/// TTL for cached anonymous `buvid3`/`buvid4` device cookies before routine
/// rotation. Risk-control responses (`-352`/`-412`/HTTP 412) invalidate them
/// immediately so retries obtain a fresh fingerprint instead of staying pinned.
const BUVID_TTL: Duration = Duration::from_secs(6 * 3600);

/// Cached `buvid3`/`buvid4` header value from [`SPI_URL`], expiring after
/// [`BUVID_TTL`] and cleared on risk-control errors.
static BUVID: ExpiringToken<Arc<str>> = ExpiringToken::new();

struct UsedCookie {
    header: Option<String>,
    buvid: Option<Arc<str>>,
    ticket: Option<Arc<str>>,
}

impl UsedCookie {
    fn invalidate_on_risk_control(&self) {
        if let Some(buvid) = &self.buvid {
            BUVID.invalidate_if_eq(buvid);
        }
        if let Some(ticket) = &self.ticket {
            ticket::invalidate_web_ticket(ticket);
        }
    }
}

/// `Cookie` header for bilibili requests: the operator's `BILIBILI_COOKIE`
/// when set, otherwise the anonymous device cookies (`buvid3`/`buvid4`) paired
/// with an auto-renewing `bili_ticket`.
async fn cookie() -> UsedCookie {
    if let Some(cookie) = COOKIE.as_deref() {
        return UsedCookie {
            header: Some(cookie.to_string()),
            buvid: None,
            ticket: None,
        };
    }
    let (buvid, web_ticket) = tokio::join!(
        cached_buvid(),
        ticket::cached_web_ticket(USER_AGENT, REFERER, ORIGIN)
    );
    let header = assemble_cookie(buvid.as_deref(), web_ticket.as_deref());
    UsedCookie {
        header,
        buvid,
        ticket: web_ticket,
    }
}

async fn cached_buvid() -> Option<Arc<str>> {
    BUVID
        .get_or_refresh_opt(|| async {
            match fetch_buvid().await {
                Ok(Some(cookie)) => Some((Arc::from(cookie), BUVID_TTL)),
                Ok(None) => None,
                Err(e) => {
                    log::debug!("bilibili fingerprint unavailable: {e}");
                    None
                }
            }
        })
        .await
}

fn assemble_cookie(buvid: Option<&str>, web_ticket: Option<&str>) -> Option<String> {
    let mut parts = Vec::with_capacity(2);
    if let Some(buvid) = buvid.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(buvid.to_string());
    }
    if let Some(ticket) = web_ticket.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(format!("bili_ticket={ticket}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("; "))
    }
}

/// Fetches the device cookies bilibili hands to any visitor. The result is
/// deliberately not an error: an unavailable fingerprint endpoint just means
/// requests go out without a cookie.
async fn fetch_buvid() -> Result<Option<String>, FetchError> {
    let response = crate::site::CLIENT
        .get(SPI_URL)
        .header("User-Agent", USER_AGENT)
        .header("Referer", REFERER)
        .header("Origin", ORIGIN)
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(crate::site::status_error("bilibili", &response));
    }
    let fingerprint: model::Fingerprint = crate::site::response_json(response, "bilibili").await?;
    Ok(buvid_cookie(&fingerprint))
}

/// `buvid3=B; buvid4=B` from a fingerprint response; `None` when it carried
/// no device ids.
fn buvid_cookie(fingerprint: &model::Fingerprint) -> Option<String> {
    let data = fingerprint.data.as_ref()?;
    if data.buvid3.is_empty() && data.buvid4.is_empty() {
        return None;
    }
    Some(format!("buvid3={}; buvid4={}", data.buvid3, data.buvid4))
}

async fn request(url: &str) -> (reqwest::RequestBuilder, UsedCookie) {
    let used = cookie().await;
    let request = crate::site::CLIENT
        .get(url)
        .header("User-Agent", USER_AGENT)
        .header("Referer", REFERER)
        .header("Origin", ORIGIN);
    let request = match used.header.as_deref() {
        Some(cookie) => request.header("Cookie", cookie),
        None => request,
    };
    (request, used)
}

/// Fetches one dynamic by id and returns its item.
///
/// The API answers client-level failures with HTTP 200 + a business `code`
/// (see [`code_error`]); HTTP 412 is bilibili's risk-control page.
pub(super) async fn fetch(dynamic_id: &str) -> Result<model::Item, FetchError> {
    let (req, used_cookie) = request(API_URL).await;
    let response = req
        .query(&[("id", dynamic_id), ("features", OPUS_FEATURE)])
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(match status.as_u16() {
            412 => {
                used_cookie.invalidate_on_risk_control();
                risk_control("412")
            }
            _ => crate::site::status_error("bilibili", &response),
        });
    }
    let detail: model::Detail = crate::site::response_json(response, "bilibili").await?;
    if let Some(err) = code_error(detail.code, detail.message.as_deref().unwrap_or_default()) {
        if matches!(err, FetchError::RiskControl { .. }) {
            used_cookie.invalidate_on_risk_control();
        }
        return Err(err);
    }
    let item = detail
        .data
        .and_then(|data| data.item)
        .map(|item| *item)
        .ok_or(FetchError::NotFound)?;
    // A successful response ends any active risk-control streak so a future
    // relapse logs immediately instead of waiting out the previous cooldown.
    LAST_RISK_CONTROL_LOG.store(0, Ordering::Relaxed);
    Ok(item)
}

/// Maps the API's business code to an error; `None` means success.
fn code_error(code: i64, message: &str) -> Option<FetchError> {
    match code {
        0 => None,
        -352 | -412 => Some(risk_control(&code.to_string())),
        500 | 4101147 => Some(FetchError::NotFound),
        _ => Some(FetchError::Site {
            site: "bilibili",
            error: format!("code {code}: {message}").into(),
        }),
    }
}

/// Minimum interval between repeated bilibili risk-control warnings so a
/// blocked deployment does not flood logs while still re-surfacing persistent
/// or recurring incidents.
const RISK_CONTROL_LOG_COOLDOWN_SECS: u64 = 30 * 60;

fn risk_control(code: &str) -> FetchError {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().max(1))
        .unwrap_or(1);
    if should_log_risk_control(
        &LAST_RISK_CONTROL_LOG,
        now_secs,
        RISK_CONTROL_LOG_COOLDOWN_SECS,
    ) {
        log::warn!("bilibili risk control ({code}); set BILIBILI_COOKIE if this persists");
    }
    FetchError::RiskControl {
        site: "bilibili",
        code: code.to_string(),
    }
}

fn should_log_risk_control(last: &AtomicU64, now_secs: u64, cooldown_secs: u64) -> bool {
    let mut prev = last.load(Ordering::Relaxed);
    loop {
        if prev != 0 && now_secs.saturating_sub(prev) < cooldown_secs {
            return false;
        }
        match last.compare_exchange_weak(prev, now_secs, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => prev = actual,
        }
    }
}

static LAST_RISK_CONTROL_LOG: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::site::{Site, bilibili::BilibiliSite};

    #[test]
    fn code_error_classifies_api_codes() {
        assert!(code_error(0, "0").is_none());
        for code in [-352, -412] {
            let expected = code.to_string();
            let err = code_error(code, &expected).unwrap();
            assert!(
                matches!(err, FetchError::RiskControl { site: "bilibili", ref code } if code == &expected),
                "expected RiskControl({expected}), got {err:?}"
            );
            assert!(BilibiliSite.is_retryable(&err), "{err}");
        }
        assert!(matches!(code_error(500, ""), Some(FetchError::NotFound)));
        assert!(matches!(
            code_error(4101147, ""),
            Some(FetchError::NotFound)
        ));
        let err = code_error(-400, "param parsing failed").unwrap();
        assert!(!BilibiliSite.is_retryable(&err), "{err}");
        assert!(err.to_string().contains("-400"), "{err}");
    }

    #[test]
    fn buvid_cookie_needs_device_ids() {
        let fingerprint: model::Fingerprint = serde_json::from_value(serde_json::json!({
            "code": 0,
            "data": { "b_3": "ABCinfoc", "b_4": "DEF-Au1eCYnrGyhSrD" },
        }))
        .unwrap();
        assert_eq!(
            buvid_cookie(&fingerprint).as_deref(),
            Some("buvid3=ABCinfoc; buvid4=DEF-Au1eCYnrGyhSrD")
        );

        for json in [
            serde_json::json!({ "code": 0, "data": { "b_3": "", "b_4": "" } }),
            serde_json::json!({ "code": -352 }),
        ] {
            let fingerprint: model::Fingerprint = serde_json::from_value(json).unwrap();
            assert_eq!(buvid_cookie(&fingerprint), None);
        }
    }

    #[test]
    fn assemble_cookie_handles_all_combinations() {
        assert_eq!(assemble_cookie(None, None), None);
        assert_eq!(assemble_cookie(Some("   "), Some("")), None);
        assert_eq!(
            assemble_cookie(Some("buvid3=A; buvid4=B"), None).as_deref(),
            Some("buvid3=A; buvid4=B")
        );
        assert_eq!(
            assemble_cookie(None, Some("ticket-jwt")).as_deref(),
            Some("bili_ticket=ticket-jwt")
        );
        assert_eq!(
            assemble_cookie(Some("buvid3=A; buvid4=B"), Some("ticket-jwt")).as_deref(),
            Some("buvid3=A; buvid4=B; bili_ticket=ticket-jwt")
        );
    }

    #[test]
    fn risk_control_log_cooldown_suppresses_repeats_and_resets_after_recovery() {
        let last = AtomicU64::new(0);
        let cooldown = 1800;

        assert!(should_log_risk_control(&last, 1000, cooldown));
        assert!(!should_log_risk_control(
            &last,
            1000 + cooldown - 1,
            cooldown
        ));
        assert!(should_log_risk_control(&last, 1000 + cooldown, cooldown));

        last.store(0, Ordering::Relaxed);
        assert!(should_log_risk_control(
            &last,
            1000 + cooldown + 5,
            cooldown
        ));
    }

    #[test]
    fn risk_control_invalidates_stale_buvid_without_evicting_fresher_one() {
        let now = std::time::Instant::now();
        let stale: Arc<str> = Arc::from("buvid3=old; buvid4=old");
        BUVID.store_at(Arc::clone(&stale), now + BUVID_TTL);
        let used = UsedCookie {
            header: Some(stale.to_string()),
            buvid: Some(Arc::clone(&stale)),
            ticket: None,
        };
        used.invalidate_on_risk_control();
        assert!(BUVID.read_at(now).is_none());

        let fresher: Arc<str> = Arc::from("buvid3=new; buvid4=new");
        BUVID.store_at(Arc::clone(&fresher), now + BUVID_TTL);
        used.invalidate_on_risk_control();
        assert_eq!(
            BUVID.read_at(now).as_deref(),
            Some("buvid3=new; buvid4=new")
        );
        BUVID.clear();
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to api.bilibili.com"]
    async fn live_fingerprint_yields_device_cookies() {
        let cookie = fetch_buvid().await.unwrap();
        let cookie = cookie.expect("fingerprint endpoint returned no device ids");
        assert!(cookie.contains("buvid3="), "{cookie}");
        assert!(cookie.contains("buvid4="), "{cookie}");
    }
}
