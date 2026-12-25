//! Central env handling. The only other places that read env are
//! `Bot::from_env` (TELOXIDE_TOKEN) and x-media (PIXIV_REFRESH_TOKEN,
//! TWITTER_AUTH_TOKEN, BILIBILI_COOKIE).

use crate::i18n::Locale;
use std::env;
use std::net::IpAddr;
use std::time::Duration;

pub struct Config {
    /// BOT_ADMIN: comma-separated ints; empty when unset.
    pub admin_ids: Vec<i64>,
    /// ALLOWED_USERS: comma-separated user IDs; empty means unrestricted (unless
    /// `allowed_chats` is set).
    pub allowed_users: Vec<i64>,
    /// ALLOWED_CHATS: comma-separated chat IDs; empty means unrestricted
    /// (unless `allowed_users` is set).
    pub allowed_chats: Vec<i64>,
    /// True when either `ALLOWED_USERS` or `ALLOWED_CHATS` was configured as a
    /// non-whitespace string. When true and both parsed lists are empty (e.g.
    /// every token failed `i64` parsing), [`Config::is_allowed`] fails closed
    /// to `admin_ids` only instead of silently opening the bot publicly.
    pub allowlist_enforced: bool,
    /// EDIT_MESSAGE_TTL_SECONDS, default 86400 (24h).
    pub edit_message_ttl: Duration,
    /// LINK_CACHE_TTL_SECONDS, default 604800 (7 days).
    pub link_cache_ttl: Duration,
    /// CAPTION_QUOTE_TEXT_CHARS, default 200: a post whose text (title plus
    /// content) is at least this many characters gets that text wrapped in an
    /// expandable blockquote inside its caption. `0` disables the wrap.
    pub caption_quote_text_chars: usize,
    /// DEFAULT_LANGUAGE, default `en`: fallback locale when neither a chat
    /// override nor the sender's Telegram `language_code` matches a supported
    /// locale.
    pub default_language: Locale,
    // Webhook settings (moved out of main; names/defaults unchanged).
    pub webhook_enabled: bool,
    pub webhook_url: Option<url::Url>,
    pub webhook_listen: Option<IpAddr>,
    pub webhook_port: Option<u16>,
    pub webhook_cert: Option<String>,
    pub webhook_secret_token: Option<String>,
}

const DEFAULT_EDIT_MESSAGE_TTL_SECS: u64 = 24 * 3600;
const DEFAULT_LINK_CACHE_TTL_SECS: u64 = 7 * 24 * 3600;
const DEFAULT_CAPTION_QUOTE_TEXT_CHARS: usize = 200;

impl Default for Config {
    fn default() -> Self {
        Config {
            admin_ids: Vec::new(),
            allowed_users: Vec::new(),
            allowed_chats: Vec::new(),
            allowlist_enforced: false,
            edit_message_ttl: Duration::from_secs(DEFAULT_EDIT_MESSAGE_TTL_SECS),
            link_cache_ttl: Duration::from_secs(DEFAULT_LINK_CACHE_TTL_SECS),
            caption_quote_text_chars: DEFAULT_CAPTION_QUOTE_TEXT_CHARS,
            default_language: Locale::En,
            webhook_enabled: false,
            webhook_url: None,
            webhook_listen: None,
            webhook_port: None,
            webhook_cert: None,
            webhook_secret_token: None,
        }
    }
}

fn parse_i64_list_str(raw: &str, name: &str) -> Vec<i64> {
    let mut bad = Vec::new();
    let ids: Vec<i64> = raw
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .filter_map(|part| match part.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => {
                bad.push(part);
                None
            }
        })
        .collect();
    if !bad.is_empty() {
        log::warn!("{name}: ignoring {} non-numeric id(s)", bad.len());
    }
    ids
}

impl Config {
    /// True when the sender/chat may use the bot. When neither allowlist is
    /// configured, access is open; otherwise bot admins always pass and any
    /// matching user ID or chat ID is permitted. When `allowlist_enforced` is
    /// true and both lists are empty (all configured entries failed to parse),
    /// access fails closed to bot admins only.
    pub fn is_allowed(&self, chat_id: Option<i64>, user_id: Option<i64>) -> bool {
        if !self.allowlist_enforced
            && self.allowed_users.is_empty()
            && self.allowed_chats.is_empty()
        {
            return true;
        }
        if user_id.is_some_and(|uid| self.admin_ids.contains(&uid)) {
            return true;
        }
        let user_ok = user_id.is_some_and(|uid| self.allowed_users.contains(&uid));
        let chat_ok = chat_id.is_some_and(|cid| self.allowed_chats.contains(&cid));
        user_ok || chat_ok
    }

    /// Loads configuration from the process environment.
    pub fn load() -> Config {
        Self::from_lookup(|name| env::var(name).ok())
    }

    /// Parses configuration from a key-value lookup closure. Pure and
    /// race-free, so tests can exercise every setting without mutating process
    /// environment variables.
    pub fn from_lookup<F>(lookup: F) -> Config
    where
        F: Fn(&str) -> Option<String>,
    {
        // Fail-fast helpers: a misspelled value must not silently fall back
        // to a default and run with different behavior than the operator
        // intended — log a loud warning naming the variable instead.
        let parse_i64_list = |name: &str| {
            lookup(name)
                .map(|s| parse_i64_list_str(&s, name))
                .unwrap_or_default()
        };

        let parse_u64 = |name: &str, default: u64| match lookup(name) {
            Some(v) => v.trim().parse::<u64>().unwrap_or_else(|_| {
                log::warn!("invalid {name}; using default {default}");
                default
            }),
            None => default,
        };

        // A setting that must parse when it is set: an unparseable value warns
        // (naming the variable) and counts as unset.
        fn parse_opt<T: std::str::FromStr>(
            lookup: &impl Fn(&str) -> Option<String>,
            name: &str,
        ) -> Option<T> {
            lookup(name).and_then(|s| {
                s.trim().parse::<T>().ok().or_else(|| {
                    log::warn!("invalid {name}");
                    None
                })
            })
        }

        let admin_ids = parse_i64_list("BOT_ADMIN");
        let raw_allowed_users = lookup("ALLOWED_USERS");
        let raw_allowed_chats = lookup("ALLOWED_CHATS");
        let allowlist_enforced = raw_allowed_users
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || raw_allowed_chats
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        let allowed_users = raw_allowed_users
            .map(|s| parse_i64_list_str(&s, "ALLOWED_USERS"))
            .unwrap_or_default();
        let allowed_chats = raw_allowed_chats
            .map(|s| parse_i64_list_str(&s, "ALLOWED_CHATS"))
            .unwrap_or_default();
        if allowlist_enforced && allowed_users.is_empty() && allowed_chats.is_empty() {
            log::error!(
                "ALLOWED_USERS/ALLOWED_CHATS configured with no valid numeric IDs; \
                 failing closed (admins only)"
            );
        }

        let edit_message_ttl = Duration::from_secs(parse_u64(
            "EDIT_MESSAGE_TTL_SECONDS",
            DEFAULT_EDIT_MESSAGE_TTL_SECS,
        ));
        let link_cache_ttl = Duration::from_secs(parse_u64(
            "LINK_CACHE_TTL_SECONDS",
            DEFAULT_LINK_CACHE_TTL_SECS,
        ));
        let caption_quote_text_chars = parse_u64(
            "CAPTION_QUOTE_TEXT_CHARS",
            DEFAULT_CAPTION_QUOTE_TEXT_CHARS as u64,
        ) as usize;
        let default_language = match lookup("DEFAULT_LANGUAGE") {
            Some(v) if !v.trim().is_empty() => Locale::parse_code(&v).unwrap_or_else(|| {
                log::warn!(
                    "invalid DEFAULT_LANGUAGE={v:?}; using default {} (supported: {})",
                    Locale::En.code(),
                    Locale::available_codes()
                );
                Locale::En
            }),
            _ => Locale::En,
        };

        let webhook_enabled = lookup("WEBHOOK").is_some_and(|v| {
            matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1")
        });
        // The webhook settings are consumed by `.expect()` in main when
        // WEBHOOK=true, so an unparseable value fails fast at startup with a
        // clear message; still log here for the WEBHOOK=false case.
        let webhook_url = parse_opt::<url::Url>(&lookup, "WEBHOOK_URL");
        let webhook_listen = parse_opt::<IpAddr>(&lookup, "WEBHOOK_LISTEN");
        let webhook_port = parse_opt::<u16>(&lookup, "WEBHOOK_PORT");
        // Empty strings count as unset (e.g. `-e WEBHOOK_CERT=` to disable a
        // value that would otherwise come from `.env`).
        let webhook_cert = lookup("WEBHOOK_CERT")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let webhook_secret_token = lookup("WEBHOOK_SECRET_TOKEN")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        Config {
            admin_ids,
            allowed_users,
            allowed_chats,
            allowlist_enforced,
            edit_message_ttl,
            link_cache_ttl,
            caption_quote_text_chars,
            default_language,
            webhook_enabled,
            webhook_url,
            webhook_listen,
            webhook_port,
            webhook_cert,
            webhook_secret_token,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config_from(pairs: &[(&str, &str)]) -> Config {
        Config::from_lookup(|name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, val)| (*val).to_string())
        })
    }

    /// Numeric id lists (`BOT_ADMIN`, `ALLOWED_CHATS`, etc.): blanks dropped,
    /// non-numeric entries skipped, negative chat ids and order preserved.
    #[test]
    fn numeric_id_lists_keep_valid_ids_including_negative_chat_ids_in_order() {
        let cfg = config_from(&[
            ("BOT_ADMIN", " 7 ,abc,42, ,"),
            ("ALLOWED_CHATS", " 7 , -100123, bad , 42 "),
        ]);
        assert_eq!(cfg.admin_ids, vec![7, 42]);
        assert_eq!(cfg.allowed_chats, vec![7, -100123, 42]);
    }

    /// The webhook truth table: `Config::from_lookup` enables webhook mode only
    /// for a case-insensitive `true|yes|1`, and everything else — including the
    /// classic misspelling "on", which an operator would expect to work — is
    /// polling. Without this pin a typo silently ran a different transport
    /// (with P0's fail-fast secret check, or with no listener at all).
    #[test]
    fn webhook_flag_is_a_case_insensitive_truth_table() {
        for (value, expected) in [
            ("true", true),
            ("true ", true),
            (" TRUE\r", true),
            ("TRUE", true),
            ("Yes", true),
            ("1", true),
            ("false", false),
            ("on", false),
            ("", false),
        ] {
            assert_eq!(
                config_from(&[("WEBHOOK", value)]).webhook_enabled,
                expected,
                "WEBHOOK={value:?}"
            );
        }
    }

    /// A malformed TTL warns and falls back to the default instead of being
    /// parsed as 0 — the difference between a 24h edit-prompt expiry and a
    /// prompt that expires instantly, which an operator would only notice
    /// when the buttons stop working.
    #[test]
    fn invalid_ttl_falls_back_to_the_default() {
        let invalid = config_from(&[("EDIT_MESSAGE_TTL_SECONDS", "not-a-number")]).edit_message_ttl;
        let valid = config_from(&[("EDIT_MESSAGE_TTL_SECONDS", "120")]).edit_message_ttl;
        assert_eq!(
            invalid,
            Duration::from_secs(DEFAULT_EDIT_MESSAGE_TTL_SECS),
            "an unparseable value falls back to the default"
        );
        assert_eq!(
            valid,
            Duration::from_secs(120),
            "a valid value is taken as-is"
        );
    }

    /// A blank WEBHOOK_CERT / WEBHOOK_SECRET_TOKEN counts as unset — compose
    /// injects `${VAR:-}` as an empty string for a commented-out template
    /// line — while a present value is kept (the `-e VAR=` disable idiom).
    #[test]
    fn blank_webhook_cert_and_secret_count_as_unset() {
        let blank = config_from(&[("WEBHOOK_CERT", ""), ("WEBHOOK_SECRET_TOKEN", "")]);
        let present = config_from(&[
            ("WEBHOOK_CERT", "/x/cert.pem"),
            ("WEBHOOK_SECRET_TOKEN", "s3cret"),
        ]);
        assert_eq!(blank.webhook_cert, None, "blank must read as unset");
        assert_eq!(blank.webhook_secret_token, None, "blank must read as unset");
        assert_eq!(present.webhook_cert.as_deref(), Some("/x/cert.pem"));
        assert_eq!(present.webhook_secret_token.as_deref(), Some("s3cret"));
    }

    #[test]
    fn allowlist_truth_table() {
        let mut cfg = Config {
            admin_ids: vec![1],
            ..Config::default()
        };

        // Open when both lists are empty.
        assert!(cfg.is_allowed(Some(-100), Some(99)));
        assert!(cfg.is_allowed(None, Some(99)));

        // Restricted to users: admin + listed user pass, others fail.
        cfg.allowed_users = vec![2];
        assert!(cfg.is_allowed(Some(2), Some(1)));
        assert!(cfg.is_allowed(None, Some(1)));
        assert!(cfg.is_allowed(Some(99), Some(2)));
        assert!(!cfg.is_allowed(Some(99), Some(3)));
        assert!(!cfg.is_allowed(Some(99), None));

        // Combined user + chat allowlists allow either match.
        cfg.allowed_chats = vec![-100];
        assert!(cfg.is_allowed(Some(-100), Some(3)));
        assert!(!cfg.is_allowed(Some(-200), Some(3)));
        assert!(!cfg.is_allowed(None, Some(3)));
    }

    #[test]
    fn default_language_parses_valid_and_falls_back_on_invalid() {
        assert_eq!(
            config_from(&[("DEFAULT_LANGUAGE", "zh-CN")]).default_language,
            Locale::ZhCn
        );
        assert_eq!(
            config_from(&[("DEFAULT_LANGUAGE", "zh-TW")]).default_language,
            Locale::ZhTw
        );
        assert_eq!(
            config_from(&[("DEFAULT_LANGUAGE", "ja")]).default_language,
            Locale::Ja
        );
        assert_eq!(
            config_from(&[("DEFAULT_LANGUAGE", "unknown-lang")]).default_language,
            Locale::En
        );
        assert_eq!(
            config_from(&[("DEFAULT_LANGUAGE", "")]).default_language,
            Locale::En
        );
    }

    #[test]
    fn empty_lookup_matches_default_config() {
        let from_empty = config_from(&[]);
        let default = Config::default();
        assert_eq!(from_empty.admin_ids, default.admin_ids);
        assert_eq!(from_empty.allowed_users, default.allowed_users);
        assert_eq!(from_empty.allowed_chats, default.allowed_chats);
        assert_eq!(from_empty.allowlist_enforced, default.allowlist_enforced);
        assert_eq!(from_empty.edit_message_ttl, default.edit_message_ttl);
        assert_eq!(from_empty.link_cache_ttl, default.link_cache_ttl);
        assert_eq!(
            from_empty.caption_quote_text_chars,
            default.caption_quote_text_chars
        );
        assert_eq!(from_empty.default_language, default.default_language);
        assert_eq!(from_empty.webhook_enabled, default.webhook_enabled);
        assert_eq!(from_empty.webhook_url, default.webhook_url);
        assert_eq!(from_empty.webhook_listen, default.webhook_listen);
        assert_eq!(from_empty.webhook_port, default.webhook_port);
        assert_eq!(from_empty.webhook_cert, default.webhook_cert);
        assert_eq!(
            from_empty.webhook_secret_token,
            default.webhook_secret_token
        );
    }

    #[test]
    fn webhook_and_ttl_and_quote_threshold_parse_valid_and_fallback_on_invalid() {
        let valid = config_from(&[
            ("WEBHOOK_URL", "https://bot.example/hook"),
            ("WEBHOOK_LISTEN", "127.0.0.1"),
            ("WEBHOOK_PORT", "9443"),
            ("LINK_CACHE_TTL_SECONDS", "1800"),
            ("CAPTION_QUOTE_TEXT_CHARS", "0"),
        ]);
        assert_eq!(
            valid.webhook_url.as_ref().map(url::Url::as_str),
            Some("https://bot.example/hook")
        );
        assert_eq!(
            valid.webhook_listen,
            Some("127.0.0.1".parse::<std::net::IpAddr>().unwrap())
        );
        assert_eq!(valid.webhook_port, Some(9443));
        assert_eq!(valid.link_cache_ttl, Duration::from_secs(1800));
        assert_eq!(valid.caption_quote_text_chars, 0);

        let invalid = config_from(&[
            ("WEBHOOK_PORT", "not-a-port"),
            ("LINK_CACHE_TTL_SECONDS", "-5"),
            ("CAPTION_QUOTE_TEXT_CHARS", "oops"),
        ]);
        let def = Config::default();
        assert_eq!(invalid.webhook_port, def.webhook_port);
        assert_eq!(invalid.link_cache_ttl, def.link_cache_ttl);
        assert_eq!(
            invalid.caption_quote_text_chars,
            def.caption_quote_text_chars
        );
    }

    #[test]
    fn unparseable_allowlist_fails_closed_to_admins_only() {
        for (var, val) in [
            ("ALLOWED_USERS", "@alice"),
            ("ALLOWED_CHATS", "bad"),
            ("ALLOWED_USERS", " , , "),
        ] {
            let cfg = config_from(&[("BOT_ADMIN", "1"), (var, val)]);
            assert!(
                cfg.allowlist_enforced,
                "{var}={val:?} must enforce allowlist"
            );
            assert!(cfg.allowed_users.is_empty());
            assert!(cfg.allowed_chats.is_empty());
            assert!(
                cfg.is_allowed(Some(99), Some(1)),
                "admin must still be permitted for {var}={val:?}"
            );
            assert!(
                cfg.is_allowed(None, Some(1)),
                "admin inline query must still be permitted for {var}={val:?}"
            );
            assert!(
                !cfg.is_allowed(Some(99), Some(2)),
                "regular user must be denied when {var}={val:?}"
            );
            assert!(
                !cfg.is_allowed(None, Some(2)),
                "regular user inline query must be denied when {var}={val:?}"
            );
            assert!(
                !cfg.is_allowed(Some(-100), None),
                "anonymous sender must be denied when {var}={val:?}"
            );
        }

        // Whitespace-only or empty allowlist env vars remain unset (open access).
        let blank = config_from(&[("ALLOWED_USERS", "  "), ("ALLOWED_CHATS", "")]);
        assert!(!blank.allowlist_enforced);
        assert!(blank.is_allowed(Some(-100), Some(99)));
    }
}
