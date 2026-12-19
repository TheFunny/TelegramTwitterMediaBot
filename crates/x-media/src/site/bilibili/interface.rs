//! Site adapter for Bilibili dynamics (图片 / 动图 / 实况图 / 卡片封面): URL
//! pattern, registry entry, and dispatch. HTTP transport & risk-control
//! cookies live in [`super::api`]; response normalization lives in
//! [`super::extract`].
//!
//! `b23.tv` short links are deliberately unmatched: most point at videos,
//! which this adapter does not resolve, and matching them would turn a
//! silently ignored link into a "Failed to fetch media" reply.

use super::api;
use crate::site::{FetchError, Fetched, Site, SiteFuture};
use regex::Regex;
use std::sync::LazyLock;

/// Registry entry for the bilibili adapter (see [`crate::site::Site`]).
pub struct BilibiliSite;

impl Site for BilibiliSite {
    fn id(&self) -> &'static str {
        "bilibili"
    }

    fn pattern(&self) -> &'static Regex {
        &PATTERN
    }

    fn status_label(&self) -> String {
        format!(
            "{}{}",
            if self.enabled() { "on" } else { "off" },
            if api::cookie_configured() {
                "+cookie"
            } else {
                ""
            }
        )
    }

    fn cache_key(&self, url: &str) -> Option<String> {
        cache_key(url)
    }

    fn fetch_from_url<'a>(&'a self, url: &'a str) -> SiteFuture<'a, Fetched> {
        Box::pin(async move { fetch_from_url(url).await })
    }

    fn media_host_suffixes(&self) -> &'static [&'static str] {
        &["hdslb.com", "bilivideo.com", "bilivideo.cn"]
    }
}

/// Every supported link form, with the dynamic id in group 1: the direct
/// dynamic (web / mobile / h5 share) and opus URLs.
pub static PATTERN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:https?://)?(?:www|t|m)\.bilibili\.com/(?:opus/|dynamic/|h5/dynamic/detail/)?(\d+)",
    )
    .unwrap()
});

pub async fn fetch_from_url(url: &str) -> Result<Fetched, FetchError> {
    let dynamic_id = PATTERN
        .captures(url)
        .and_then(|caps| caps.get(1))
        .ok_or(FetchError::NotFound)?
        .as_str();
    let item = api::fetch(dynamic_id).await?;
    Ok(item.into())
}

/// Cache key for a bilibili URL: `"bilibili:<dynamic id>"`. The prefix is the
/// site id used for caption-format lookup and link-cache keys.
pub fn cache_key(url: &str) -> Option<String> {
    PATTERN
        .captures(url)
        .map(|caps| format!("bilibili:{}", &caps[1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_matches_supported_forms() {
        for url in [
            "https://t.bilibili.com/1245284537985925159",
            "t.bilibili.com/1245284537985925159",
            "https://t.bilibili.com/h5/dynamic/detail/1245284537985925159",
            "https://www.bilibili.com/opus/1245284537985925159",
            "https://m.bilibili.com/dynamic/1245284537985925159",
            "https://www.bilibili.com/opus/1245284537985925159?share_source=copy_web",
        ] {
            assert!(PATTERN.is_match(url), "{url}");
        }
    }

    #[test]
    fn pattern_rejects_other_bilibili_pages() {
        for url in [
            "https://www.bilibili.com/video/BV1JTtt6JEZu",
            "https://www.bilibili.com/",
            "https://space.bilibili.com/486906719/dynamic",
            "https://live.bilibili.com/22632424",
            "https://www.bilibili.com/read/cv123456",
            "https://t.bilibili.com/",
            "https://x.com/user/status/1234567890",
        ] {
            assert!(!PATTERN.is_match(url), "{url}");
        }
    }

    #[test]
    fn pattern_ignores_short_links() {
        assert_eq!(cache_key("https://b23.tv/abc123"), None);
    }

    #[test]
    fn cache_key_normalizes_direct_forms() {
        for url in [
            "https://t.bilibili.com/1245284537985925159",
            "https://t.bilibili.com/h5/dynamic/detail/1245284537985925159?utm_source=share",
            "https://www.bilibili.com/opus/1245284537985925159",
            "https://m.bilibili.com/dynamic/1245284537985925159",
        ] {
            assert_eq!(
                cache_key(url),
                Some("bilibili:1245284537985925159".to_string()),
                "{url}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to api.bilibili.com"]
    async fn live_fetch_draw_dynamic() {
        let Some(fetched) = live_fetch("https://www.bilibili.com/opus/1245284537985925159").await
        else {
            return;
        };
        assert_eq!(fetched.site_id, "bilibili");
        assert_eq!(
            fetched.source_url,
            "https://www.bilibili.com/opus/1245284537985925159"
        );
        let urls: Vec<&str> = fetched.media.iter().map(|m| m.url()).collect();
        assert_eq!(urls.len(), 2, "{urls:?}");
        assert!(
            urls.iter().all(|u| u.starts_with("https://i0.hdslb.com/")),
            "{urls:?}"
        );
        assert!(
            fetched.caption.contains("space.bilibili.com"),
            "{}",
            fetched.caption
        );
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to api.bilibili.com"]
    async fn live_fetch_text_only_dynamic() {
        let Some(fetched) = live_fetch("https://t.bilibili.com/1246767523595026450").await else {
            return;
        };
        assert!(fetched.media.is_empty());
        assert!(fetched.title.is_empty());
        assert!(!fetched.content.trim().is_empty());
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to api.bilibili.com"]
    async fn live_fetch_opus_dynamic_has_content() {
        let Some(fetched) = live_fetch("https://www.bilibili.com/opus/1248857553488576532").await
        else {
            return;
        };
        assert_eq!(fetched.title, "");
        assert_eq!(fetched.content, "[doge_金箍]黑白搭配");
        assert!(fetched.caption.ends_with("黑白搭配"), "{}", fetched.caption);
        let urls: Vec<&str> = fetched.media.iter().map(|m| m.url()).collect();
        assert_eq!(urls.len(), 1, "{urls:?}");
        assert!(urls[0].starts_with("https://i0.hdslb.com/"), "{urls:?}");
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to api.bilibili.com"]
    async fn live_fetch_video_dynamic_uses_archive_title() {
        let Some(fetched) = live_fetch("https://t.bilibili.com/1248717597691609105").await else {
            return;
        };
        assert!(!fetched.title.trim().is_empty(), "{fetched:?}");
        assert!(fetched.content.is_empty(), "{fetched:?}");
        assert!(
            fetched.caption.contains(&fetched.title),
            "{}",
            fetched.caption
        );
        let urls: Vec<&str> = fetched.media.iter().map(|m| m.url()).collect();
        assert_eq!(urls.len(), 1, "{urls:?}");
        assert!(urls[0].contains("/bfs/archive/"), "{urls:?}");
    }

    async fn live_fetch(url: &str) -> Option<Fetched> {
        match fetch_from_url(url).await {
            Ok(fetched) => Some(fetched),
            Err(e) if e.to_string().contains("risk control") => {
                eprintln!("SKIP (bilibili risk control): {e}");
                None
            }
            Err(e) => panic!("{e}"),
        }
    }
}
