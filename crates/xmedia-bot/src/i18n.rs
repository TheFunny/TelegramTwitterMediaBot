//! Internationalization: supported locales, layered language resolution
//! (`ChatData.language` > Telegram `User.language_code` > `DEFAULT_LANGUAGE` >
//! `en`) and the `tr!` macro enforcing an explicit `Locale` per call site.

use crate::ctx::AppContext;
use serde::{Deserialize, Serialize};

/// Supported UI locales backed by `crates/xmedia-bot/locales/<code>.yml`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Locale {
    #[default]
    #[serde(rename = "en")]
    En,
    #[serde(rename = "zh-CN")]
    ZhCn,
    #[serde(rename = "zh-TW")]
    ZhTw,
    #[serde(rename = "ja")]
    Ja,
}

/// How a [`Locale`] registers its `/` commands and profile texts with Telegram
/// (`setMyCommands` / `setMyDescription` / `setMyShortDescription`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelegramCommandScope {
    /// Unscoped default fallback (`en`).
    Default,
    /// Two-letter ISO 639-1 language code accepted by Telegram Bot API.
    Language(&'static str),
    /// Shares an ISO 639-1 slot already registered by another variant (e.g.
    /// `zh-TW` shares Telegram's single `"zh"` slot with `zh-CN`).
    Skip,
}

impl Locale {
    pub const ALL: &'static [Locale] = &[Locale::En, Locale::ZhCn, Locale::ZhTw, Locale::Ja];

    /// Locale identifier matching the `locales/<code>.yml` filename and
    /// `rust-i18n` locale string.
    pub const fn code(self) -> &'static str {
        match self {
            Locale::En => "en",
            Locale::ZhCn => "zh-CN",
            Locale::ZhTw => "zh-TW",
            Locale::Ja => "ja",
        }
    }

    /// Registration scope for Telegram's `setMyCommands` / `setMyDescription` /
    /// `setMyShortDescription`. Telegram only accepts 2-letter ISO 639-1 codes
    /// (so `zh-TW` cannot register separately from `zh-CN`'s `"zh"` slot).
    pub const fn telegram_command_scope(self) -> TelegramCommandScope {
        match self {
            Locale::En => TelegramCommandScope::Default,
            Locale::ZhCn => TelegramCommandScope::Language("zh"),
            Locale::ZhTw => TelegramCommandScope::Skip,
            Locale::Ja => TelegramCommandScope::Language("ja"),
        }
    }

    pub const fn native_name(self) -> &'static str {
        match self {
            Locale::En => "English",
            Locale::ZhCn => "简体中文",
            Locale::ZhTw => "繁體中文",
            Locale::Ja => "日本語",
        }
    }

    pub fn display_label(self) -> String {
        format!("{} ({})", self.native_name(), self.code())
    }

    pub fn available_codes() -> String {
        Self::ALL
            .iter()
            .map(|locale| locale.code())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Parses an explicit locale code from `/language <code>` or
    /// `DEFAULT_LANGUAGE`.
    pub fn parse_code(raw: &str) -> Option<Locale> {
        let normalized = raw.trim().to_ascii_lowercase().replace('_', "-");
        match normalized.as_str() {
            "en" | "en-us" | "en-gb" => Some(Locale::En),
            "zh" | "zh-cn" | "zh-hans" | "zh-sg" => Some(Locale::ZhCn),
            "zh-tw" | "zh-hant" | "zh-hk" | "zh-mo" | "tw" => Some(Locale::ZhTw),
            "ja" | "ja-jp" | "jp" => Some(Locale::Ja),
            _ => None,
        }
    }

    /// Maps Telegram's `User.language_code` IETF language tag onto a supported
    /// locale (`None` for unsupported tags so resolution falls back to the
    /// configured default).
    pub fn from_telegram_code(code: Option<&str>) -> Option<Locale> {
        let raw = code?.trim();
        if raw.is_empty() {
            return None;
        }
        let lower = raw.to_ascii_lowercase().replace('_', "-");
        if lower == "en" || lower.starts_with("en-") {
            return Some(Locale::En);
        }
        if lower == "zh-hant"
            || lower.starts_with("zh-hant-")
            || lower == "zh-tw"
            || lower == "zh-hk"
            || lower == "zh-mo"
        {
            return Some(Locale::ZhTw);
        }
        if lower == "zh" || lower.starts_with("zh-") {
            return Some(Locale::ZhCn);
        }
        if lower == "ja" || lower.starts_with("ja-") {
            return Some(Locale::Ja);
        }
        None
    }
}

/// Pure layered resolution: explicit chat setting > Telegram user tag >
/// configured default (`DEFAULT_LANGUAGE`, defaulting to `en`).
pub fn resolve_locale_from(
    chat_lang: Option<Locale>,
    user_lang_code: Option<&str>,
    default: Locale,
) -> Locale {
    chat_lang
        .or_else(|| Locale::from_telegram_code(user_lang_code))
        .unwrap_or(default)
}

/// Resolves the effective locale for a live update when `ChatData` has not
/// already been loaded.
pub async fn resolve_locale(
    ctx: &AppContext<'_>,
    chat_id: i64,
    user_lang_code: Option<&str>,
) -> Locale {
    let chat_lang = ctx.chat_store.get(chat_id).await.language;
    resolve_locale_from(chat_lang, user_lang_code, ctx.config.default_language)
}

/// Resolves the effective locale in background paths without a live `User`
/// object (queue retries, dead-letter notices, periodic prompt expiry):
/// captured locale > persisted chat setting > configured default.
pub async fn resolve_background_locale(
    ctx: &AppContext<'_>,
    chat_id: Option<i64>,
    captured: Option<Locale>,
) -> Locale {
    if let Some(locale) = captured {
        return locale;
    }
    if let Some(chat_id) = chat_id
        && let Some(locale) = ctx.chat_store.get(chat_id).await.language
    {
        return locale;
    }
    ctx.config.default_language
}

/// Translates `$key` for an explicit [`Locale`]. Always passing `locale` avoids
/// relying on `rust_i18n`'s process-global locale under concurrent async tasks.
#[macro_export]
macro_rules! tr {
    ($locale:expr, $key:literal $(, $name:ident = $val:expr)* $(,)?) => {
        rust_i18n::t!($key, locale = ($locale).code() $(, $name = $val)*).into_owned()
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_support::TestStores;
    use crate::media_sender::test_support::MockSender;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    fn locales_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("locales")
    }

    fn flatten_yaml(value: &serde_json::Value, prefix: &str, out: &mut BTreeMap<String, String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, v) in map {
                    let full = if prefix.is_empty() {
                        key.to_string()
                    } else {
                        format!("{prefix}.{key}")
                    };
                    flatten_yaml(v, &full, out);
                }
            }
            serde_json::Value::String(s) => {
                assert!(
                    !s.trim().is_empty(),
                    "locale key {prefix:?} must not be empty"
                );
                let prev = out.insert(prefix.to_string(), s.clone());
                assert!(prev.is_none(), "duplicate locale key {prefix:?}");
            }
            other => panic!("unexpected non-string YAML value at {prefix:?}: {other:?}"),
        }
    }

    fn load_locale_map(code: &str) -> BTreeMap<String, String> {
        let path = locales_dir().join(format!("{code}.yml"));
        let raw = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let parsed: serde_json::Value = serde_saphyr::from_str(&raw)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));
        let mut flat = BTreeMap::new();
        flatten_yaml(&parsed, "", &mut flat);
        flat
    }

    fn extract_placeholders(template: &str) -> BTreeSet<String> {
        let mut vars = BTreeSet::new();
        let mut rest = template;
        while let Some(idx) = rest.find("%{") {
            let after = &rest[idx + 2..];
            let end = after
                .find('}')
                .unwrap_or_else(|| panic!("unclosed placeholder in {template:?}"));
            let name = &after[..end];
            assert!(
                !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "invalid placeholder name {name:?} in {template:?}"
            );
            vars.insert(name.to_string());
            rest = &after[end + 1..];
        }
        vars
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    /// Scans Rust source for `tr!(<expr>, "<key>"` macro calls and returns all
    /// referenced translation keys.
    fn collect_tr_keys(src_root: &Path) -> BTreeSet<String> {
        let mut files = Vec::new();
        collect_rs_files(src_root, &mut files);
        let mut keys = BTreeSet::new();
        for path in files {
            // Skip this test module's own scanner comments/examples.
            if path.file_name().is_some_and(|n| n == "i18n.rs") {
                continue;
            }
            let content = std::fs::read_to_string(&path).unwrap();
            let mut rest = content.as_str();
            while let Some(idx) = rest.find("tr!(") {
                let after = &rest[idx + 4..];
                // Advance past the first argument (`locale`) to the comma, then
                // grab the string literal key.
                if let Some(comma) = after.find(',') {
                    let after_comma = after[comma + 1..].trim_start();
                    if let Some(after_quote) = after_comma.strip_prefix('"')
                        && let Some(end_quote) = after_quote.find('"')
                    {
                        keys.insert(after_quote[..end_quote].to_string());
                    }
                }
                rest = after;
            }
        }
        keys
    }

    #[test]
    fn all_locale_files_match_locale_enum_and_english_keys() {
        let dir = locales_dir();
        let disk_codes: BTreeSet<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| {
                let path = e.unwrap().path();
                (path.extension().and_then(|s| s.to_str()) == Some("yml"))
                    .then(|| path.file_stem().unwrap().to_string_lossy().into_owned())
            })
            .collect();
        let enum_codes: BTreeSet<String> =
            Locale::ALL.iter().map(|l| l.code().to_string()).collect();
        assert_eq!(
            disk_codes, enum_codes,
            "locales/*.yml files and Locale::ALL must stay in 1-to-1 sync"
        );

        let en = load_locale_map(Locale::En.code());
        let en_keys: BTreeSet<&String> = en.keys().collect();
        assert!(!en_keys.is_empty());

        for &locale in Locale::ALL {
            if locale == Locale::En {
                continue;
            }
            let other = load_locale_map(locale.code());
            let other_keys: BTreeSet<&String> = other.keys().collect();
            let missing: Vec<_> = en_keys.difference(&other_keys).collect();
            let extra: Vec<_> = other_keys.difference(&en_keys).collect();
            assert!(
                missing.is_empty() && extra.is_empty(),
                "locale {} key mismatch — missing: {missing:?}, extra: {extra:?}",
                locale.code()
            );
        }
    }

    #[test]
    fn all_locales_match_english_placeholders() {
        let en = load_locale_map(Locale::En.code());
        for &locale in Locale::ALL {
            if locale == Locale::En {
                continue;
            }
            let other = load_locale_map(locale.code());
            for (key, en_val) in &en {
                let en_vars = extract_placeholders(en_val);
                let other_val = other.get(key).expect("checked by key parity test");
                let other_vars = extract_placeholders(other_val);
                assert_eq!(
                    other_vars,
                    en_vars,
                    "placeholder mismatch in {}.yml for key {key:?}",
                    locale.code()
                );
            }
        }
    }

    #[test]
    fn every_tr_key_in_source_exists_and_no_unused_keys_remain() {
        let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let used = collect_tr_keys(&src_root);
        let en = load_locale_map(Locale::En.code());
        let defined: BTreeSet<String> = en.keys().cloned().collect();

        let unknown: Vec<_> = used.difference(&defined).collect();
        let unused: Vec<_> = defined.difference(&used).collect();
        assert!(
            unknown.is_empty(),
            "tr! references key(s) missing from en.yml: {unknown:?}"
        );
        assert!(
            unused.is_empty(),
            "en.yml contains unused key(s) not referenced by tr!: {unused:?}"
        );
    }

    #[test]
    fn telegram_limits_hold_for_every_locale() {
        for &locale in Locale::ALL {
            let desc = crate::tr!(locale, "bot.description");
            let short = crate::tr!(locale, "bot.short_description");
            assert!(
                !desc.is_empty() && desc.chars().count() <= 512,
                "{} bot.description length out of bounds: {}",
                locale.code(),
                desc.chars().count()
            );
            assert!(
                !short.is_empty() && short.chars().count() <= 120,
                "{} bot.short_description length out of bounds: {}",
                locale.code(),
                short.chars().count()
            );
        }
    }

    #[test]
    fn locale_parsing_and_layered_resolution() {
        assert_eq!(Locale::parse_code("en"), Some(Locale::En));
        assert_eq!(Locale::parse_code("EN_US"), Some(Locale::En));
        assert_eq!(Locale::parse_code("zh"), Some(Locale::ZhCn));
        assert_eq!(Locale::parse_code("zh-CN"), Some(Locale::ZhCn));
        assert_eq!(Locale::parse_code("zh_Hans"), Some(Locale::ZhCn));
        assert_eq!(Locale::parse_code("zh-TW"), Some(Locale::ZhTw));
        assert_eq!(Locale::parse_code("zh_Hant"), Some(Locale::ZhTw));
        assert_eq!(Locale::parse_code("zh-HK"), Some(Locale::ZhTw));
        assert_eq!(Locale::parse_code("ja"), Some(Locale::Ja));
        assert_eq!(Locale::parse_code("ja-JP"), Some(Locale::Ja));
        assert_eq!(Locale::parse_code("jp"), Some(Locale::Ja));
        assert_eq!(Locale::parse_code("fr"), None);

        assert_eq!(
            Locale::from_telegram_code(Some("zh-hans")),
            Some(Locale::ZhCn)
        );
        assert_eq!(
            Locale::from_telegram_code(Some("zh-hant")),
            Some(Locale::ZhTw)
        );
        assert_eq!(
            Locale::from_telegram_code(Some("zh-TW")),
            Some(Locale::ZhTw)
        );
        assert_eq!(
            Locale::from_telegram_code(Some("zh-hk")),
            Some(Locale::ZhTw)
        );
        assert_eq!(Locale::from_telegram_code(Some("ja")), Some(Locale::Ja));
        assert_eq!(Locale::from_telegram_code(Some("ja-JP")), Some(Locale::Ja));
        assert_eq!(Locale::from_telegram_code(Some("en-GB")), Some(Locale::En));
        assert_eq!(Locale::from_telegram_code(Some("fr")), None);
        assert_eq!(Locale::from_telegram_code(None), None);

        // Telegram command scopes must never duplicate an ISO 639-1 slot or Default.
        let mut defaults = 0usize;
        let mut langs = BTreeSet::new();
        for &locale in Locale::ALL {
            match locale.telegram_command_scope() {
                TelegramCommandScope::Default => defaults += 1,
                TelegramCommandScope::Language(code) => {
                    assert_eq!(
                        code.len(),
                        2,
                        "Telegram requires 2-letter ISO 639-1: {code}"
                    );
                    assert!(
                        langs.insert(code),
                        "duplicate Telegram language_code: {code}"
                    );
                }
                TelegramCommandScope::Skip => {}
            }
        }
        assert_eq!(
            defaults, 1,
            "exactly one default locale must register unscoped commands"
        );

        // Chat override wins over user language and config default.
        assert_eq!(
            resolve_locale_from(Some(Locale::En), Some("zh-hans"), Locale::ZhCn),
            Locale::En
        );
        // User language wins over config default when chat is auto (`None`).
        assert_eq!(
            resolve_locale_from(None, Some("zh-hans"), Locale::En),
            Locale::ZhCn
        );
        assert_eq!(
            resolve_locale_from(None, Some("zh-hant"), Locale::En),
            Locale::ZhTw
        );
        assert_eq!(
            resolve_locale_from(None, Some("ja"), Locale::En),
            Locale::Ja
        );
        // Unsupported user language falls back to config default.
        assert_eq!(
            resolve_locale_from(None, Some("fr"), Locale::ZhCn),
            Locale::ZhCn
        );
        assert_eq!(resolve_locale_from(None, None, Locale::En), Locale::En);
    }

    #[tokio::test]
    async fn background_locale_prefers_captured_then_chat_then_default() {
        let sender = MockSender::empty();
        let mut stores = TestStores::new();
        stores.config_mut().default_language = Locale::En;
        stores
            .chat_store()
            .update(1, |data| {
                data.language = Some(Locale::ZhCn);
            })
            .await
            .unwrap();
        let ctx = stores.ctx(&sender);

        assert_eq!(
            resolve_background_locale(&ctx, Some(1), Some(Locale::En)).await,
            Locale::En
        );
        assert_eq!(
            resolve_background_locale(&ctx, Some(1), None).await,
            Locale::ZhCn
        );
        assert_eq!(
            resolve_background_locale(&ctx, Some(99), None).await,
            Locale::En
        );
    }
}
