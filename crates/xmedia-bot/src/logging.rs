//! Process logger setup: `env_logger` with UTC millisecond timestamps,
//! layered noise suppression for HTTP/TLS crates, and centralized single-line
//! control-character escaping so no crate can forge or split a log entry.

use std::fmt::Write as _;
use std::io::Write as _;
use std::str::FromStr;

const DEFAULT_LOG_LEVEL: &str = "info";
const NOISY_MODULES: &[&str] = &["hyper_util", "reqwest", "h2", "rustls"];

/// Computes the effective `env_logger` filter string from `RUST_LOG`.
///
/// - Unset or blank falls back to `info` with noisy HTTP/TLS crates capped at `warn`.
/// - When the user sets a global level above `warn` (e.g. `RUST_LOG=debug`),
///   any noisy crate not explicitly configured by the user stays capped at `warn`
///   so `RUST_LOG=debug` remains usable without HTTP client spam.
/// - When the user sets a quieter global level (`warn`/`error`/`off`) or only
///   targets specific modules (`xmedia_bot=debug`), the user string is left untouched
///   so noisy crates are never made *more* verbose than requested.
pub(crate) fn effective_log_filter(rust_log: Option<&str>) -> String {
    let Some(user) = rust_log.map(str::trim).filter(|s| !s.is_empty()) else {
        let mut filter = String::from(DEFAULT_LOG_LEVEL);
        for module in NOISY_MODULES {
            let _ = write!(filter, ",{module}=warn");
        }
        return filter;
    };

    // `env_logger` supports an optional `/regex` suffix after the directives.
    let directives_part = user.split('/').next().unwrap_or(user);
    let mut global_level: Option<log::LevelFilter> = None;
    let mut explicit_targets: Vec<&str> = Vec::new();

    for raw in directives_part.split(',') {
        let directive = raw.trim();
        if directive.is_empty() {
            continue;
        }
        if let Some((target, _)) = directive.split_once('=') {
            explicit_targets.push(target.trim());
        } else if let Ok(level) = log::LevelFilter::from_str(directive) {
            global_level = Some(level);
        }
    }

    if !global_level.is_some_and(|level| level > log::LevelFilter::Warn) {
        return user.to_string();
    }

    let mut prefix = String::new();
    for &module in NOISY_MODULES {
        if explicit_targets.contains(&module) {
            continue;
        }
        if !prefix.is_empty() {
            prefix.push(',');
        }
        let _ = write!(prefix, "{module}=warn");
    }
    if prefix.is_empty() {
        user.to_string()
    } else {
        format!("{prefix},{user}")
    }
}

fn needs_line_escape(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') || (c != '\t' && c.is_control())
}

/// Zero-allocation `fmt::Write` adapter that forwards UTF-8 slices directly to
/// `inner` while escaping line breaks and control characters (preserving `\t`).
struct EscapingWriter<'a, W: std::io::Write + ?Sized> {
    inner: &'a mut W,
    io_err: Option<std::io::Error>,
}

impl<'a, W: std::io::Write + ?Sized> EscapingWriter<'a, W> {
    fn new(inner: &'a mut W) -> Self {
        Self {
            inner,
            io_err: None,
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> std::fmt::Result {
        if let Err(err) = self.inner.write_all(bytes) {
            self.io_err = Some(err);
            return Err(std::fmt::Error);
        }
        Ok(())
    }

    fn finish(self) -> std::io::Result<()> {
        match self.io_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

impl<W: std::io::Write + ?Sized> std::fmt::Write for EscapingWriter<'_, W> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let mut clean_start = 0;
        for (idx, ch) in s.char_indices() {
            if !needs_line_escape(ch) {
                continue;
            }
            if clean_start < idx {
                self.write_bytes(&s.as_bytes()[clean_start..idx])?;
            }
            match ch {
                '\n' => self.write_bytes(b"\\n")?,
                '\r' => self.write_bytes(b"\\r")?,
                other => {
                    let mut buf = [0u8; 10];
                    let mut cur = std::io::Cursor::new(&mut buf[..]);
                    let _ = write!(cur, "\\u{:04x}", other as u32);
                    let len = cur.position() as usize;
                    self.write_bytes(&buf[..len])?;
                }
            }
            clean_start = idx + ch.len_utf8();
        }
        if clean_start < s.len() {
            self.write_bytes(&s.as_bytes()[clean_start..])?;
        }
        Ok(())
    }
}

fn write_escaped_args<W: std::io::Write + ?Sized>(
    out: &mut W,
    args: std::fmt::Arguments<'_>,
) -> std::io::Result<()> {
    let mut writer = EscapingWriter::new(out);
    let _ = writer.write_fmt(args);
    writer.finish()
}

fn build_logger(rust_log: Option<&str>) -> (env_logger::Logger, String) {
    let filter = effective_log_filter(rust_log);
    let mut builder = env_logger::Builder::new();
    builder.parse_filters(&filter);
    builder.format(|buf, record| {
        let level_style = buf.default_level_style(record.level());
        write!(
            buf,
            "{} {level_style}{:<5}{level_style:#} {} > ",
            buf.timestamp_millis(),
            record.level(),
            record.target()
        )?;
        write_escaped_args(buf, *record.args())?;
        writeln!(buf)
    });
    (builder.build(), filter)
}

/// Initializes the global `log` logger and returns the effective filter string
/// so startup config logs can report what is actually active.
pub(crate) fn init() -> String {
    let raw = std::env::var("RUST_LOG").ok();
    let (logger, filter) = build_logger(raw.as_deref());
    log::set_max_level(logger.filter());
    log::set_boxed_logger(Box::new(logger)).expect("logger already initialized");
    filter
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::{Level, Record};

    fn matches(logger: &env_logger::Logger, target: &str, level: Level) -> bool {
        let record = Record::builder().target(target).level(level).build();
        logger.matches(&record)
    }

    #[test]
    fn default_and_blank_rust_log_use_info_with_noisy_modules_at_warn() {
        for raw in [None, Some(""), Some("   ")] {
            let (logger, filter) = build_logger(raw);
            assert_eq!(
                filter,
                "info,hyper_util=warn,reqwest=warn,h2=warn,rustls=warn"
            );
            assert!(matches(&logger, "xmedia_bot::handlers", Level::Info));
            assert!(!matches(&logger, "xmedia_bot::handlers", Level::Debug));
            for noisy in NOISY_MODULES {
                assert!(matches(&logger, noisy, Level::Warn), "{noisy} warn");
                assert!(!matches(&logger, noisy, Level::Info), "{noisy} info");
            }
        }
    }

    #[test]
    fn global_debug_keeps_noisy_modules_capped_unless_explicitly_overridden() {
        let (logger, filter) = build_logger(Some("debug"));
        assert_eq!(
            filter,
            "hyper_util=warn,reqwest=warn,h2=warn,rustls=warn,debug"
        );
        assert!(matches(&logger, "xmedia_bot::handlers", Level::Debug));
        assert!(matches(&logger, "x_media::site::twitter", Level::Debug));
        assert!(!matches(&logger, "hyper_util::client", Level::Debug));
        assert!(!matches(&logger, "reqwest::connect", Level::Info));
        assert!(matches(&logger, "reqwest::connect", Level::Warn));

        let (override_logger, override_filter) = build_logger(Some("debug,reqwest=debug"));
        assert_eq!(
            override_filter,
            "hyper_util=warn,h2=warn,rustls=warn,debug,reqwest=debug"
        );
        assert!(matches(&override_logger, "reqwest::connect", Level::Debug));
        assert!(!matches(
            &override_logger,
            "hyper_util::client",
            Level::Debug
        ));
    }

    #[test]
    fn quieter_or_module_only_filters_do_not_raise_noisy_modules() {
        let (err_logger, err_filter) = build_logger(Some("error"));
        assert_eq!(err_filter, "error");
        assert!(matches(&err_logger, "xmedia_bot", Level::Error));
        assert!(!matches(&err_logger, "xmedia_bot", Level::Warn));
        assert!(!matches(&err_logger, "hyper_util", Level::Warn));

        let (off_logger, off_filter) = build_logger(Some("off"));
        assert_eq!(off_filter, "off");
        assert!(!matches(&off_logger, "xmedia_bot", Level::Error));

        let (mod_logger, mod_filter) = build_logger(Some("xmedia_bot=debug"));
        assert_eq!(mod_filter, "xmedia_bot=debug");
        assert!(matches(&mod_logger, "xmedia_bot::send", Level::Debug));
        assert!(!matches(&mod_logger, "hyper_util", Level::Warn));
    }

    #[test]
    fn escaping_writer_neutralizes_line_breaks_ansi_and_unicode_separators() {
        let mut out = Vec::new();
        write_escaped_args(
            &mut out,
            format_args!("hello\t世界\nforged\r\x1b[31mred\x1b[0m\u{2028}sep\u{2029}end"),
        )
        .unwrap();
        let rendered = String::from_utf8(out).unwrap();
        assert_eq!(
            rendered,
            "hello\t世界\\nforged\\r\\u001b[31mred\\u001b[0m\\u2028sep\\u2029end"
        );
    }
}
