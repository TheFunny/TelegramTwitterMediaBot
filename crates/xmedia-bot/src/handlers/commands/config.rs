//! Per-chat configuration commands: forwarding channel, edit-before-forward,
//! caption templates, caption formats, and `/settings`.

use super::{
    MAX_SETTINGS_CHARS, cap_text, chat_state_read_error, chat_state_save_error, reply_to_cmd,
    require_chat_admin, supported_sites_list,
};
use crate::ctx::AppContext;
use crate::i18n::{Locale, resolve_locale_from};
use crate::media_sender::ChannelValidation;
use crate::state::{ChatData, DEFAULT_TARGET_NAME, ForwardTarget, OriginalFileMode};
use teloxide::RequestError;
use teloxide::types::{ChatId, Message, Recipient};
use x_media::site::FORMAT_PLACEHOLDERS;

/// Maximum number of named forward targets per chat. Keeps the edit-before-
/// forward target selector row compact and readable.
const MAX_FORWARD_TARGETS: usize = 10;
/// Maximum UTF-8 byte length of a target alias (well under Telegram's 64-byte
/// callback payload cap after the `ch|` prefix).
const MAX_TARGET_NAME_BYTES: usize = 24;

/// Cap on template names echoed by `/settings`: a chat with hundreds of
/// templates must not produce a message Telegram rejects for length.
const MAX_SETTINGS_TEMPLATE_NAMES: usize = 30;
/// Telegram's callback data limit is 64 bytes. Reserve the `template|` prefix
/// so a name can always be carried by a prompt button.
const MAX_TEMPLATE_NAME_BYTES: usize =
    crate::send::MAX_CALLBACK_DATA_BYTES - crate::send::CALLBACK_TEMPLATE_PREFIX.len();
/// Keep the persisted map bounded well below the prompt keyboard's 60-button
/// cap so every stored template remains usable in a prompt.
const MAX_TEMPLATES: usize = 50;
/// Keep the persisted template body within a caption-sized value. Validation
/// applies to the escaped body after `html_escape::encode_text` (before the
/// `[]` placeholder is substituted at apply time).
const MAX_TEMPLATE_BODY_CHARS: usize = x_media::site::MAX_CAPTION_CHARS;

/// Sorted template names: the order `/settings`, `/remove_template` and the
/// prompt's buttons all show.
fn sorted_template_names(data: &ChatData) -> Vec<String> {
    let mut names: Vec<String> = data.template.keys().cloned().collect();
    names.sort();
    names
}

/// Human-readable localized label for [`OriginalFileMode`].
pub(crate) fn original_mode_label(locale: Locale, mode: OriginalFileMode) -> String {
    match mode {
        OriginalFileMode::Off => crate::tr!(locale, "original_file.mode_off"),
        OriginalFileMode::Attach => crate::tr!(locale, "original_file.mode_attach"),
        OriginalFileMode::Replace => crate::tr!(locale, "original_file.mode_replace"),
    }
}

/// Formats a chat's active routing rules for `/settings` and `/set_route`.
fn format_routing_lines(data: &ChatData, locale: Locale) -> Vec<String> {
    let mut routes = Vec::new();
    if let Some(default_name) = data.default_target_name() {
        routes.push(crate::tr!(
            locale,
            "route.entry_default",
            target = default_name
        ));
    }
    if let Some(nsfw) = &data.routing.nsfw_target {
        routes.push(crate::tr!(locale, "route.entry_nsfw", target = nsfw));
    }
    let mut site_rules: Vec<(&String, &String)> = data.routing.site_targets.iter().collect();
    site_rules.sort_by_key(|(a, _)| *a);
    for (site, target) in site_rules {
        routes.push(crate::tr!(
            locale,
            "route.entry_site",
            site = site,
            target = target
        ));
    }
    routes
}

/// `/settings`: what this chat is configured to do, readable by anyone in it
/// (unlike `/bot_dict`, which dumps the raw state and is admin-only).
fn settings_text(data: &ChatData, default_language: Locale, locale: Locale) -> String {
    let mut lines = Vec::new();
    match data.language {
        Some(lang) => lines.push(crate::tr!(
            locale,
            "settings.language_set",
            lang = lang.display_label()
        )),
        None => lines.push(crate::tr!(
            locale,
            "settings.language_auto",
            default = default_language.display_label()
        )),
    }
    let targets = data.resolved_targets();
    if targets.is_empty() {
        lines.push(crate::tr!(locale, "settings.forward_channel_unset"));
    } else if targets.len() == 1
        && targets[0].0 == DEFAULT_TARGET_NAME
        && targets[0].1.thread_id.is_none()
        && targets[0].1.title.is_none()
    {
        lines.push(crate::tr!(
            locale,
            "settings.forward_channel_set",
            id = targets[0].1.chat_id
        ));
    } else {
        let default_name = data.default_target_name();
        let target_lines: Vec<String> = targets
            .iter()
            .map(|(name, target)| {
                let is_default = default_name.as_deref() == Some(name.as_str());
                let suffix = if is_default {
                    crate::tr!(locale, "settings.default_badge")
                } else {
                    String::new()
                };
                format!("  {name}{suffix} => {}", target.display_label())
            })
            .collect();
        lines.push(format!(
            "{}\n{}",
            crate::tr!(locale, "settings.forward_targets_header"),
            target_lines.join("\n")
        ));
    }
    let route_lines = format_routing_lines(data, locale);
    if !route_lines.is_empty()
        && (targets.len() > 1
            || data.routing.nsfw_target.is_some()
            || !data.routing.site_targets.is_empty())
    {
        lines.push(format!(
            "{}\n  {}",
            crate::tr!(locale, "settings.routes_header"),
            route_lines.join("\n  ")
        ));
    }
    let state = if data.edit_before_forward {
        crate::tr!(locale, "settings.state_on")
    } else {
        crate::tr!(locale, "settings.state_off")
    };
    lines.push(crate::tr!(
        locale,
        "settings.edit_before_forward",
        state = state
    ));
    lines.push(crate::tr!(
        locale,
        "settings.original_file_mode",
        mode = original_mode_label(locale, data.original_file_mode)
    ));
    lines.push(match data.max_pages {
        Some(limit) => crate::tr!(locale, "settings.max_pages_set", limit = limit),
        None => crate::tr!(locale, "settings.max_pages_unlimited"),
    });
    let mut formats: Vec<String> = data
        .message_format
        .iter()
        .map(|(site, format)| format!("{site} => {format}"))
        .collect();
    formats.sort();
    lines.push(if formats.is_empty() {
        crate::tr!(locale, "settings.formats_default")
    } else {
        format!(
            "{}\n  {}",
            crate::tr!(locale, "settings.formats_header"),
            formats.join("\n  ")
        )
    });
    let names = sorted_template_names(data);
    lines.push(match names.len() {
        0 => crate::tr!(locale, "settings.templates_none"),
        n => {
            let shown = names
                .iter()
                .take(MAX_SETTINGS_TEMPLATE_NAMES)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let mut line = crate::tr!(locale, "settings.templates_list", count = n, names = shown);
            if n > MAX_SETTINGS_TEMPLATE_NAMES {
                line.push_str(&crate::tr!(
                    locale,
                    "settings.templates_more",
                    count = n - MAX_SETTINGS_TEMPLATE_NAMES
                ));
            }
            line
        }
    });
    cap_text(lines.join("\n"), MAX_SETTINGS_CHARS)
}

pub(super) async fn handle_language(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    user_lang: Option<&str>,
    locale: Locale,
) -> Result<(), RequestError> {
    let chat_id = message.chat.id.0;
    let arg = arg.trim();
    if arg.is_empty() {
        let data = ctx.chat_store.get(chat_id).await;
        let text = match data.language {
            Some(lang) => crate::tr!(
                locale,
                "language.current_set",
                lang = lang.display_label(),
                available = Locale::available_codes()
            ),
            None => crate::tr!(
                locale,
                "language.current_auto",
                default = ctx.config.default_language.display_label(),
                available = Locale::available_codes()
            ),
        };
        return reply_to_cmd(ctx, message, text).await;
    }
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    if arg.eq_ignore_ascii_case("auto") || arg == "-" {
        let effective = resolve_locale_from(None, user_lang, ctx.config.default_language);
        let text = match ctx
            .chat_store
            .update(chat_id, |data| {
                data.language = None;
            })
            .await
        {
            Ok((_, true)) => crate::tr!(effective, "language.reset_auto"),
            Ok((_, false)) => chat_state_save_error(locale),
            Err(()) => chat_state_read_error(locale),
        };
        return reply_to_cmd(ctx, message, text).await;
    }
    let Some(target) = Locale::parse_code(arg) else {
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(
                locale,
                "language.unknown",
                input = arg,
                available = Locale::available_codes()
            ),
        )
        .await;
    };
    let text = match ctx
        .chat_store
        .update(chat_id, |data| {
            data.language = Some(target);
        })
        .await
    {
        Ok((_, true)) => crate::tr!(target, "language.updated", lang = target.display_label()),
        Ok((_, false)) => chat_state_save_error(locale),
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

/// The first `{…}` token in a caption format that is not a known placeholder
/// (`None` when all of them are). The renderer replaces exact keys only, so an
/// unknown token would be published verbatim in every caption of that site —
/// caught here instead.
fn unknown_placeholder(format: &str) -> Option<&str> {
    let mut rest = format;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let close = after.find('}')?;
        let token = &after[..close];
        if !FORMAT_PLACEHOLDERS.contains(&token) {
            return Some(token);
        }
        rest = &after[close + 1..];
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedTargetSpec {
    recipient: Recipient,
    /// Normalized topic id (`None` for channels or General topic `1`).
    thread_id: Option<i32>,
    /// True when the user explicitly specified a topic id (even `1`), requiring
    /// a forum supergroup during validation.
    require_forum: bool,
}

fn parse_positive_topic_id(raw: &str) -> Option<i32> {
    raw.parse::<i32>().ok().filter(|&id| id > 0)
}

/// Normalizes a Telegram Forum Topic id: Telegram rejects `message_thread_id=1`
/// for the General topic in some Bot API methods, so `1` maps to `None`.
fn normalize_thread_id(raw: Option<i32>) -> Option<i32> {
    raw.filter(|&id| id > 1)
}

/// Parses a single target token (`@channel`, `@group/42`, `-100123`,
/// `-100123/42`, `https://t.me/c/123456/42[/msg]`, `https://t.me/name[/42[/msg]]`).
fn parse_target_token(raw: &str, extra_topic: Option<i32>) -> Option<ParsedTargetSpec> {
    let token = raw.trim();
    if token.is_empty() {
        return None;
    }
    // Strip optional scheme + t.me / telegram.me prefix.
    let tme_path = token
        .strip_prefix("https://t.me/")
        .or_else(|| token.strip_prefix("http://t.me/"))
        .or_else(|| token.strip_prefix("t.me/"))
        .or_else(|| token.strip_prefix("https://telegram.me/"))
        .or_else(|| token.strip_prefix("http://telegram.me/"))
        .or_else(|| token.strip_prefix("telegram.me/"));

    if let Some(path) = tme_path {
        let path = path.split(['?', '#']).next().unwrap_or("");
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty() {
            return None;
        }
        if segments[0] == "c" {
            let internal_id = segments.get(1)?;
            if !internal_id.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let chat_id: i64 = format!("-100{internal_id}").parse().ok()?;
            let url_topic = match segments.get(2) {
                Some(seg) => Some(parse_positive_topic_id(seg)?),
                None => None,
            };
            let raw_topic = url_topic.or(extra_topic);
            return Some(ParsedTargetSpec {
                recipient: Recipient::Id(ChatId(chat_id)),
                thread_id: normalize_thread_id(raw_topic),
                require_forum: raw_topic.is_some(),
            });
        }
        let username = segments[0];
        if username.starts_with('+') || username == "joinchat" {
            return None;
        }
        let url_topic = match segments.get(1) {
            Some(seg) => Some(parse_positive_topic_id(seg)?),
            None => None,
        };
        let raw_topic = url_topic.or(extra_topic);
        return Some(ParsedTargetSpec {
            recipient: Recipient::ChannelUsername(format!("@{username}")),
            thread_id: normalize_thread_id(raw_topic),
            require_forum: raw_topic.is_some(),
        });
    }

    // Handle `<id_or_@username>/<topic_id>` shorthand.
    let (base, slash_topic) = match token.split_once('/') {
        Some((base, topic_str)) => (base, Some(parse_positive_topic_id(topic_str)?)),
        None => (token, None),
    };
    let raw_topic = slash_topic.or(extra_topic);
    if let Ok(id) = base.parse::<i64>() {
        return Some(ParsedTargetSpec {
            recipient: Recipient::Id(ChatId(id)),
            thread_id: normalize_thread_id(raw_topic),
            require_forum: raw_topic.is_some(),
        });
    }
    if base.starts_with('@') && base.len() > 1 {
        return Some(ParsedTargetSpec {
            recipient: Recipient::ChannelUsername(base.to_string()),
            thread_id: normalize_thread_id(raw_topic),
            require_forum: raw_topic.is_some(),
        });
    }
    None
}

fn looks_like_target_token(token: &str) -> bool {
    parse_target_token(token, None).is_some()
}

fn valid_target_alias(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TARGET_NAME_BYTES
        && !name.eq_ignore_ascii_case("all")
        && name != "-"
        && !name.contains('|')
        && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Parses `/set_forward_channel` arguments into `(alias, ParsedTargetSpec)`.
///
/// Supported shapes:
/// - `<target>` → `("default", target)`
/// - `<target> <topic_id>` → `("default", target + topic_id)`
/// - `<name> <target> [topic_id]` → `(name, target [+ topic_id])`
fn parse_set_forward_args(arg: &str) -> Result<(String, ParsedTargetSpec), SetForwardChannelError> {
    let parts: Vec<&str> = arg.split_whitespace().collect();
    match parts.as_slice() {
        [] => Err(SetForwardChannelError::EmptyParameter),
        [target] => {
            let spec = parse_target_token(target, None)
                .ok_or(SetForwardChannelError::InvalidTargetSpec)?;
            Ok((DEFAULT_TARGET_NAME.to_string(), spec))
        }
        [first, second] => {
            if looks_like_target_token(first)
                && let Some(topic_id) = parse_positive_topic_id(second)
            {
                let spec = parse_target_token(first, Some(topic_id))
                    .ok_or(SetForwardChannelError::InvalidTargetSpec)?;
                return Ok((DEFAULT_TARGET_NAME.to_string(), spec));
            }
            let alias = *first;
            if !valid_target_alias(alias) {
                return Err(SetForwardChannelError::InvalidAlias);
            }
            let spec = parse_target_token(second, None)
                .ok_or(SetForwardChannelError::InvalidTargetSpec)?;
            Ok((alias.to_string(), spec))
        }
        [alias, target, topic] => {
            if !valid_target_alias(alias) {
                return Err(SetForwardChannelError::InvalidAlias);
            }
            let topic_id =
                parse_positive_topic_id(topic).ok_or(SetForwardChannelError::InvalidTargetSpec)?;
            let spec = parse_target_token(target, Some(topic_id))
                .ok_or(SetForwardChannelError::InvalidTargetSpec)?;
            Ok(((*alias).to_string(), spec))
        }
        _ => Err(SetForwardChannelError::EmptyParameter),
    }
}

#[derive(Debug)]
enum SetForwardChannelError {
    EmptyParameter,
    InvalidAlias,
    InvalidTargetSpec,
    NotChannel,
    NotForum,
    NotAdmin,
    NotBotAdmin(RequestError),
    NotBotCanPost,
}

async fn validate_forward_channel(
    ctx: &AppContext<'_>,
    message: &Message,
    spec: &ParsedTargetSpec,
) -> Result<ForwardTarget, SetForwardChannelError> {
    let Some(sender) = message.from.as_ref() else {
        return Err(SetForwardChannelError::NotAdmin);
    };
    match ctx
        .sender
        .validate_forward_channel(spec.recipient.clone(), spec.require_forum, sender.id)
        .await
    {
        Ok(ChannelValidation::Valid { channel_id, title }) => Ok(ForwardTarget {
            chat_id: channel_id,
            thread_id: spec.thread_id,
            title,
        }),
        Ok(ChannelValidation::NotChannel) => Err(SetForwardChannelError::NotChannel),
        Ok(ChannelValidation::NotForum) => Err(SetForwardChannelError::NotForum),
        Ok(ChannelValidation::SenderNotAdmin) => Err(SetForwardChannelError::NotAdmin),
        Ok(ChannelValidation::BotCannotPost) => Err(SetForwardChannelError::NotBotCanPost),
        Err(e) => Err(SetForwardChannelError::NotBotAdmin(e)),
    }
}

pub(super) async fn handle_set_forward_channel(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let (alias, spec) = match parse_set_forward_args(&arg) {
        Ok(parsed) => parsed,
        Err(SetForwardChannelError::EmptyParameter) => {
            return reply_to_cmd(ctx, message, crate::tr!(locale, "forward_channel.usage")).await;
        }
        Err(SetForwardChannelError::InvalidAlias) => {
            return reply_to_cmd(
                ctx,
                message,
                crate::tr!(
                    locale,
                    "forward_channel.invalid_alias",
                    max = MAX_TARGET_NAME_BYTES
                ),
            )
            .await;
        }
        Err(SetForwardChannelError::InvalidTargetSpec) => {
            return reply_to_cmd(
                ctx,
                message,
                crate::tr!(locale, "forward_channel.invalid_target"),
            )
            .await;
        }
        Err(_) => unreachable!(),
    };

    let result = match validate_forward_channel(ctx, message, &spec).await {
        Ok(target) => {
            let user_id = message.from.as_ref().map(|u| u.id.0 as i64).unwrap_or(-1);
            let label = target.display_label();
            let chat_id = target.chat_id;
            let thread_id = target.thread_id;
            let is_single_default = alias == DEFAULT_TARGET_NAME && thread_id.is_none();
            match ctx
                .chat_store
                .update(message.chat.id.0, |data| {
                    data.normalize_legacy_forward();
                    if data.forward_targets.len() >= MAX_FORWARD_TARGETS
                        && !data.forward_targets.contains_key(&alias)
                    {
                        return Err(());
                    }
                    let count_before = data.forward_targets.len();
                    data.upsert_target(alias.clone(), target);
                    Ok(count_before)
                })
                .await
            {
                Ok((Ok(count_before), true)) => {
                    log::info!(
                        "forward target set chat={} user={user_id} alias={} target={chat_id} thread={thread_id:?}",
                        message.chat.id.0,
                        super::super::log_escape(&alias),
                    );
                    if is_single_default && count_before == 0 {
                        crate::tr!(locale, "forward_channel.set_ok")
                    } else {
                        crate::tr!(
                            locale,
                            "forward_channel.target_saved",
                            name = alias,
                            label = label
                        )
                    }
                }
                Ok((Ok(_), false)) => chat_state_save_error(locale),
                Ok((Err(()), _)) => crate::tr!(
                    locale,
                    "forward_channel.max_targets",
                    max = MAX_FORWARD_TARGETS
                ),
                Err(()) => chat_state_read_error(locale),
            }
        }
        Err(SetForwardChannelError::NotChannel) => {
            crate::tr!(locale, "forward_channel.not_channel")
        }
        Err(SetForwardChannelError::NotForum) => {
            crate::tr!(locale, "forward_channel.not_forum")
        }
        Err(SetForwardChannelError::NotAdmin) => crate::tr!(locale, "forward_channel.not_admin"),
        Err(SetForwardChannelError::NotBotAdmin(e)) => {
            crate::tr!(locale, "forward_channel.not_bot_admin", error = e)
        }
        Err(SetForwardChannelError::NotBotCanPost) => {
            crate::tr!(locale, "forward_channel.not_bot_can_post")
        }
        Err(_) => unreachable!(),
    };
    reply_to_cmd(ctx, message, result).await
}

pub(super) async fn handle_remove_forward_channel(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let chat_id = message.chat.id.0;
    let name = arg.trim().to_string();
    let (text, mut expired_prompts) = match ctx
        .chat_store
        .update_with_edits(chat_id, |data, edits| {
            let targets = data.resolved_targets();
            if targets.is_empty() {
                return (
                    crate::tr!(locale, "forward_channel.none_to_remove"),
                    Vec::new(),
                );
            }
            if name.eq_ignore_ascii_case("all") {
                data.clear_all_targets();
                let expired: Vec<(i64, Option<Locale>)> = edits
                    .drain()
                    .map(|(prompt_id, edit)| (prompt_id, edit.locale))
                    .collect();
                return (crate::tr!(locale, "forward_channel.removed_all"), expired);
            }
            if name.is_empty() {
                if targets.len() == 1 {
                    data.clear_all_targets();
                    let expired: Vec<(i64, Option<Locale>)> = edits
                        .drain()
                        .map(|(prompt_id, edit)| (prompt_id, edit.locale))
                        .collect();
                    return (crate::tr!(locale, "forward_channel.removed"), expired);
                }
                let names: Vec<&str> = targets.iter().map(|(n, _)| n.as_str()).collect();
                return (
                    crate::tr!(
                        locale,
                        "forward_channel.remove_specify",
                        names = names.join(", ")
                    ),
                    Vec::new(),
                );
            }
            let prev_default = data.default_target_name();
            if data.remove_target(&name) {
                let expired: Vec<(i64, Option<Locale>)> = if !data.has_forward_targets() {
                    edits
                        .drain()
                        .map(|(prompt_id, edit)| (prompt_id, edit.locale))
                        .collect()
                } else {
                    // Fail closed: remove live edit prompts bound to the deleted
                    // target instead of silently re-pointing them (e.g. NSFW → SFW).
                    let mut removed = Vec::new();
                    edits.retain(|&prompt_id, edit| {
                        let affected = edit.target_name.as_deref() == Some(name.as_str())
                            || (edit.target_name.is_none()
                                && prev_default.as_deref() == Some(name.as_str()));
                        if affected {
                            removed.push((prompt_id, edit.locale));
                            false
                        } else {
                            true
                        }
                    });
                    removed
                };
                (
                    crate::tr!(locale, "forward_channel.target_removed", name = name),
                    expired,
                )
            } else {
                let names: Vec<&str> = targets.iter().map(|(n, _)| n.as_str()).collect();
                (
                    crate::tr!(
                        locale,
                        "forward_channel.target_not_found",
                        name = name,
                        names = names.join(", ")
                    ),
                    Vec::new(),
                )
            }
        })
        .await
    {
        Ok(((text, expired), true)) => (text, expired),
        Ok((_, false)) => (chat_state_save_error(locale), Vec::new()),
        Err(()) => (chat_state_read_error(locale), Vec::new()),
    };
    expired_prompts.sort_unstable_by_key(|(prompt_id, _)| *prompt_id);
    for (prompt_id, prompt_locale) in expired_prompts {
        let card_locale = prompt_locale.unwrap_or(locale);
        if let Err(e) = ctx
            .sender
            .edit_message_text(
                ChatId(chat_id),
                teloxide::types::MessageId(prompt_id as i32),
                crate::send::edit_prompt_expired_text(card_locale),
                None,
            )
            .await
        {
            log::debug!(
                "failed to expire edit prompt {prompt_id} after target removal chat={chat_id}: {}",
                super::super::log_escape(&e.to_string())
            );
        }
    }
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_set_route(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    locale: Locale,
) -> Result<(), RequestError> {
    let chat_id = message.chat.id.0;
    let trimmed = arg.trim();
    if trimmed.is_empty() {
        let data = ctx.chat_store.get(chat_id).await;
        if !data.has_forward_targets() {
            return reply_to_cmd(ctx, message, crate::tr!(locale, "route.no_targets")).await;
        }
        let routes = format_routing_lines(&data, locale);
        let text = format!(
            "{}\n  {}\n\n{}",
            crate::tr!(locale, "route.current_header"),
            routes.join("\n  "),
            crate::tr!(locale, "route.usage")
        );
        return reply_to_cmd(ctx, message, text).await;
    }
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let [rule_raw, target_raw] = parts.as_slice() else {
        return reply_to_cmd(ctx, message, crate::tr!(locale, "route.usage")).await;
    };
    let rule_lower = rule_raw.to_ascii_lowercase();
    enum RouteRule {
        Default,
        Nsfw,
        Site(String),
    }
    let rule = if rule_lower == "default" {
        RouteRule::Default
    } else if rule_lower == "nsfw" {
        RouteRule::Nsfw
    } else {
        let site = rule_lower.strip_prefix("site:").unwrap_or(&rule_lower);
        if !x_media::site::site_ids().contains(&site) {
            return reply_to_cmd(
                ctx,
                message,
                crate::tr!(
                    locale,
                    "route.unknown_rule",
                    sites = supported_sites_list(locale)
                ),
            )
            .await;
        }
        RouteRule::Site(site.to_string())
    };

    let target_name = *target_raw;
    let is_clear = target_name == "-";
    let text = match ctx
        .chat_store
        .update(chat_id, |data| {
            data.normalize_legacy_forward();
            if !data.has_forward_targets() {
                return crate::tr!(locale, "route.no_targets");
            }
            if !is_clear && !data.forward_targets.contains_key(target_name) {
                let names: Vec<String> = data
                    .resolved_targets()
                    .into_iter()
                    .map(|(n, _)| n)
                    .collect();
                return crate::tr!(
                    locale,
                    "forward_channel.target_not_found",
                    name = target_name,
                    names = names.join(", ")
                );
            }
            match rule {
                RouteRule::Default => {
                    if is_clear {
                        return crate::tr!(locale, "route.default_cannot_clear");
                    }
                    data.routing.default_target = Some(target_name.to_string());
                    data.normalize_legacy_forward();
                    crate::tr!(locale, "route.default_set", target = target_name)
                }
                RouteRule::Nsfw => {
                    if is_clear {
                        data.routing.nsfw_target = None;
                        crate::tr!(locale, "route.nsfw_cleared")
                    } else {
                        data.routing.nsfw_target = Some(target_name.to_string());
                        crate::tr!(locale, "route.nsfw_set", target = target_name)
                    }
                }
                RouteRule::Site(site) => {
                    if is_clear {
                        data.routing.site_targets.remove(&site);
                        crate::tr!(locale, "route.site_cleared", site = site)
                    } else {
                        data.routing
                            .site_targets
                            .insert(site.clone(), target_name.to_string());
                        crate::tr!(locale, "route.site_set", site = site, target = target_name)
                    }
                }
            }
        })
        .await
    {
        Ok((text, true)) => text,
        Ok((_, false)) => chat_state_save_error(locale),
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_original_file(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    locale: Locale,
) -> Result<(), RequestError> {
    let chat_id = message.chat.id.0;
    let arg = arg.trim();
    if arg.is_empty() {
        let mode = ctx.chat_store.get(chat_id).await.original_file_mode;
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(
                locale,
                "original_file.current",
                mode = original_mode_label(locale, mode)
            ),
        )
        .await;
    }
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let Some(mode) = OriginalFileMode::parse_code(arg) else {
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(locale, "original_file.unknown", input = arg),
        )
        .await;
    };
    let text = match ctx
        .chat_store
        .update(chat_id, |data| {
            data.original_file_mode = mode;
        })
        .await
    {
        Ok((_, true)) => crate::tr!(
            locale,
            "original_file.updated",
            mode = original_mode_label(locale, mode)
        ),
        Ok((_, false)) => chat_state_save_error(locale),
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_edit_before_forward(
    ctx: &AppContext<'_>,
    message: &Message,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let text = match ctx
        .chat_store
        .update_with_edits(message.chat.id.0, |data, edits| {
            if !data.has_forward_targets() {
                crate::tr!(locale, "edit_before_forward.need_channel")
            } else if data.edit_before_forward {
                data.edit_before_forward = false;
                edits.clear();
                crate::tr!(locale, "edit_before_forward.disabled")
            } else {
                data.edit_before_forward = true;
                crate::tr!(locale, "edit_before_forward.enabled")
            }
        })
        .await
    {
        Ok((text, true)) => text,
        Ok((_, false)) => chat_state_save_error(locale),
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_set_template(
    ctx: &AppContext<'_>,
    message: &Message,
    name: String,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let chat_id = message.chat.id.0;
    let name = name.trim().to_string();
    let text = match message.reply_to_message() {
        None => crate::tr!(locale, "template.need_reply"),
        Some(reply) => {
            let reply_text = reply.text().unwrap_or_default();
            if !reply_text.contains("[]") {
                crate::tr!(locale, "template.need_placeholder")
            } else if name.is_empty() {
                crate::tr!(locale, "template.need_name")
            } else if name.len() > MAX_TEMPLATE_NAME_BYTES {
                crate::tr!(
                    locale,
                    "template.name_too_long",
                    max = MAX_TEMPLATE_NAME_BYTES
                )
            } else {
                let template = html_escape::encode_text(reply_text);
                if template.encode_utf16().count() > MAX_TEMPLATE_BODY_CHARS {
                    crate::tr!(
                        locale,
                        "template.body_too_long",
                        max = MAX_TEMPLATE_BODY_CHARS
                    )
                } else {
                    match ctx
                        .chat_store
                        .update(chat_id, |data| {
                            if data.template.len() >= MAX_TEMPLATES
                                && !data.template.contains_key(&name)
                            {
                                return Err(());
                            }
                            data.template.insert(name.clone(), template.into_owned());
                            Ok(())
                        })
                        .await
                    {
                        Ok((Ok(()), true)) => crate::tr!(locale, "template.saved", name = name),
                        Ok((Ok(()), false)) => chat_state_save_error(locale),
                        Ok((Err(()), _)) => {
                            crate::tr!(locale, "template.max_reached", max = MAX_TEMPLATES)
                        }
                        Err(()) => chat_state_read_error(locale),
                    }
                }
            }
        }
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_remove_template(
    ctx: &AppContext<'_>,
    message: &Message,
    name: String,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let chat_id = message.chat.id.0;
    let name = name.trim().to_string();
    if name.is_empty() {
        return reply_to_cmd(ctx, message, crate::tr!(locale, "template.remove_usage")).await;
    }
    let text = match ctx
        .chat_store
        .update(chat_id, |data| data.template.remove(&name).is_some())
        .await
    {
        Ok((true, true)) => crate::tr!(locale, "template.removed", name = name),
        Ok((true, false)) => chat_state_save_error(locale),
        Ok((false, _)) => {
            let names = sorted_template_names(&ctx.chat_store.get(chat_id).await);
            if names.is_empty() {
                crate::tr!(locale, "template.not_found_none", name = name)
            } else {
                crate::tr!(
                    locale,
                    "template.not_found_saved",
                    name = name,
                    names = names.join(", ")
                )
            }
        }
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_settings(
    ctx: &AppContext<'_>,
    message: &Message,
    locale: Locale,
) -> Result<(), RequestError> {
    let data = ctx.chat_store.get(message.chat.id.0).await;
    reply_to_cmd(
        ctx,
        message,
        settings_text(&data, ctx.config.default_language, locale),
    )
    .await
}

pub(super) async fn handle_max_pages(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    locale: Locale,
) -> Result<(), RequestError> {
    use crate::handlers::page_select::{MAX_MAX_PAGES, MIN_MAX_PAGES};

    let input = arg.trim();
    if input.is_empty() {
        let data = ctx.chat_store.get(message.chat.id.0).await;
        let text = match data.max_pages {
            Some(limit) => crate::tr!(locale, "max_pages.current_set", limit = limit),
            None => crate::tr!(locale, "max_pages.current_unlimited"),
        };
        return reply_to_cmd(ctx, message, text).await;
    }
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let lower = input.to_ascii_lowercase();
    let new_limit = if matches!(lower.as_str(), "off" | "none" | "unlimited" | "0" | "-") {
        None
    } else if let Ok(n) = input.parse::<u16>()
        && (MIN_MAX_PAGES..=MAX_MAX_PAGES).contains(&n)
    {
        Some(n)
    } else {
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(
                locale,
                "max_pages.invalid",
                input = input,
                min = MIN_MAX_PAGES,
                max = MAX_MAX_PAGES
            ),
        )
        .await;
    };
    let text = match ctx
        .chat_store
        .update(message.chat.id.0, |data| {
            data.max_pages = new_limit;
        })
        .await
    {
        Ok((_, true)) => match new_limit {
            Some(limit) => crate::tr!(locale, "max_pages.updated", limit = limit),
            None => crate::tr!(locale, "max_pages.disabled"),
        },
        Ok((_, false)) => chat_state_save_error(locale),
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

pub(super) async fn handle_set_format(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    locale: Locale,
) -> Result<(), RequestError> {
    if !require_chat_admin(ctx, message, locale).await? {
        return Ok(());
    }
    let chat_id = message.chat.id.0;
    let (site, format) = match arg.split_once(char::is_whitespace) {
        Some((site, format)) if !format.trim().is_empty() => {
            (site.trim(), format.trim().to_string())
        }
        _ => {
            return reply_to_cmd(ctx, message, crate::tr!(locale, "format.usage")).await;
        }
    };
    if !x_media::site::site_ids().contains(&site) {
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(
                locale,
                "format.unknown_site",
                sites = supported_sites_list(locale)
            ),
        )
        .await;
    }
    // `-` resets to the site's built-in caption: without it a chat that set a
    // format once could never get back to the default.
    if format == "-" {
        let text = match ctx
            .chat_store
            .update(chat_id, |data| {
                data.message_format.remove(site);
            })
            .await
        {
            Ok((_, true)) => {
                if chat_id > 0 {
                    ctx.inline_debounce.cancel(chat_id as u64);
                }
                crate::tr!(locale, "format.reset_ok")
            }
            Ok((_, false)) => chat_state_save_error(locale),
            Err(()) => chat_state_read_error(locale),
        };
        return reply_to_cmd(ctx, message, text).await;
    }
    if let Some(token) = unknown_placeholder(&format) {
        let available = FORMAT_PLACEHOLDERS
            .iter()
            .map(|name| format!("{{{name}}}"))
            .collect::<Vec<_>>()
            .join(" ");
        return reply_to_cmd(
            ctx,
            message,
            crate::tr!(
                locale,
                "format.unknown_placeholder",
                token = token,
                available = available
            ),
        )
        .await;
    }
    let text = match ctx
        .chat_store
        .update(chat_id, |data| {
            data.message_format.insert(site.to_string(), format);
        })
        .await
    {
        Ok((_, true)) => {
            if chat_id > 0 {
                ctx.inline_debounce.cancel(chat_id as u64);
            }
            crate::tr!(locale, "format.set_ok")
        }
        Ok((_, false)) => chat_state_save_error(locale),
        Err(()) => chat_state_read_error(locale),
    };
    reply_to_cmd(ctx, message, text).await
}

#[cfg(test)]
mod tests {
    use super::super::{Command, execute_command};
    use super::{
        MAX_SETTINGS_CHARS, MAX_TEMPLATE_BODY_CHARS, MAX_TEMPLATES, settings_text,
        unknown_placeholder,
    };
    use crate::ctx::test_support::{
        MessageBuilder, TestStores, api_error, group_message, message_from, seed_prompt,
    };
    use crate::i18n::Locale;
    use crate::media_sender::ChannelValidation;
    use crate::media_sender::test_support::{MockSender, Outcome};
    use crate::state::ChatData;

    #[test]
    fn settings_text_reports_defaults_and_configured_state() {
        let empty = settings_text(&ChatData::default(), Locale::En, Locale::En);
        assert!(empty.contains("Language: auto"), "{empty}");
        assert!(empty.contains("Forward channel: not set"), "{empty}");
        assert!(empty.contains("/set_forward_channel"), "{empty}");
        assert!(empty.contains("Edit before forward: off"), "{empty}");
        assert!(empty.contains("built-in for every site"), "{empty}");
        assert!(empty.contains("Templates: none"), "{empty}");

        let configured = ChatData {
            forward_channel_id: Some(-100123),
            edit_before_forward: true,
            language: Some(Locale::ZhCn),
            template: [("b", "[]"), ("a", "[]")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            message_format: [("twitter", "{author}: {content}")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..ChatData::default()
        };
        let text = settings_text(&configured, Locale::En, Locale::En);
        assert!(text.contains("Language: 简体中文 (zh-CN)"), "{text}");
        assert!(text.contains("Forward channel: -100123"), "{text}");
        assert!(text.contains("Edit before forward: on"), "{text}");
        assert!(text.contains("twitter => {author}: {content}"), "{text}");
        assert!(text.contains("Templates (2): a, b"), "{text}");
    }

    #[test]
    fn settings_text_is_capped_before_telegram_limit() {
        let data = ChatData {
            message_format: [("twitter", "x".repeat(4000))]
                .into_iter()
                .map(|(site, format)| (site.to_string(), format))
                .collect(),
            template: (0..MAX_TEMPLATES)
                .map(|i| (format!("t{i}"), "[]".to_string()))
                .collect(),
            ..ChatData::default()
        };
        let text = settings_text(&data, Locale::En, Locale::En);
        assert!(
            text.chars().count() <= MAX_SETTINGS_CHARS,
            "{}",
            text.chars().count()
        );
        assert!(text.ends_with('…'), "{text}");
    }

    #[tokio::test]
    async fn template_limits_reject_unusable_names_bodies_and_overflow() {
        let sender = MockSender::ok(vec![Outcome::MessageOk; 4]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let message = |reply: &str| {
            MessageBuilder::private(1, "/set_template x")
                .user(5)
                .reply_to(1, reply)
                .build()
        };
        let short = message("before [] after");

        execute_command(&ctx, &short, Command::SetTemplate("漢".repeat(22)))
            .await
            .unwrap();
        assert!(sender.messages()[0].contains("name is too long"));
        assert!(stores.chat_store().get(1).await.template.is_empty());

        let long_body = message(&format!("{} []", "<".repeat(MAX_TEMPLATE_BODY_CHARS)));
        execute_command(&ctx, &long_body, Command::SetTemplate("long".into()))
            .await
            .unwrap();
        assert!(sender.messages()[1].contains("Template is too long"));
        assert!(stores.chat_store().get(1).await.template.is_empty());

        execute_command(&ctx, &short, Command::SetTemplate("ok".into()))
            .await
            .unwrap();
        stores
            .chat_store()
            .update(1, |data| {
                for i in 0..MAX_TEMPLATES - 1 {
                    data.template.insert(format!("t{i}"), "[]".into());
                }
            })
            .await
            .unwrap();
        execute_command(&ctx, &short, Command::SetTemplate("overflow".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("maximum"));
        assert_eq!(
            stores.chat_store().get(1).await.template.len(),
            MAX_TEMPLATES
        );
    }

    #[test]
    fn unknown_placeholder_finds_typos_only() {
        assert_eq!(unknown_placeholder("{author} — {title}"), None);
        assert_eq!(
            unknown_placeholder("{url}{author}{author_url}{title}{content}{tags}"),
            None
        );
        assert_eq!(unknown_placeholder("{author} {titel}"), Some("titel"));
        assert_eq!(unknown_placeholder("plain {unclosed"), None);
    }

    #[tokio::test]
    async fn remove_forward_channel_disables_edit_before_forward_and_clears_prompts() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        let message = message_from(5, "/remove_forward_channel");

        execute_command(&ctx, &message, Command::RemoveForwardChannel(String::new()))
            .await
            .unwrap();

        let (data, edits) = stores.chat_store().debug_snapshot(1).await;
        assert_eq!(data.forward_channel_id, None);
        assert!(!data.edit_before_forward);
        assert!(edits.is_empty());
        assert_eq!(sender.messages(), vec!["Forward channel removed."]);
    }

    #[tokio::test]
    async fn group_config_commands_require_admin() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let mut stores = TestStores::new();
        stores.config_mut().admin_ids = vec![5];
        stores
            .chat_store()
            .update(-100, |data| {
                data.forward_channel_id = Some(-100999);
                data.template.insert("tpl".into(), "<b>[]</b>".into());
            })
            .await
            .unwrap();
        let ctx = stores.ctx(&sender);
        let anon = group_message(-100, None, "/set_format");

        for cmd in [
            Command::SetFormat("twitter {url}".into()),
            Command::EditBeforeForward,
            Command::RemoveForwardChannel(String::new()),
            Command::SetTemplate("x".into()),
            Command::RemoveTemplate("tpl".into()),
        ] {
            execute_command(&ctx, &anon, cmd).await.unwrap();
        }
        assert_eq!(
            sender.messages(),
            vec!["Only group administrators can change chat settings."; 5]
        );
        let stored = stores.chat_store().get(-100).await;
        assert_eq!(stored.forward_channel_id, Some(-100999));
        assert!(stored.format_for("twitter").is_empty());
        assert!(stored.template.contains_key("tpl"));

        let admin = group_message(-100, Some(5), "/set_format twitter {url}");
        execute_command(&ctx, &admin, Command::SetFormat("twitter {url}".into()))
            .await
            .unwrap();
        assert_eq!(
            stores.chat_store().get(-100).await.format_for("twitter"),
            "{url}"
        );
    }

    #[tokio::test]
    async fn language_command_switches_persists_resets_and_auto_detects() {
        let sender = MockSender::ok(vec![Outcome::MessageOk; 8]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);

        // Auto-detect from Telegram user language_code ("zh-hans").
        let zh_user = MessageBuilder::private(1, "/language")
            .user_lang(5, "zh-hans")
            .build();
        execute_command(&ctx, &zh_user, Command::Language(String::new()))
            .await
            .unwrap();
        assert!(
            sender.messages()[0].contains("自动检测"),
            "{:?}",
            sender.messages()[0]
        );

        // Explicitly switch to English; confirmation comes back in English immediately.
        execute_command(&ctx, &zh_user, Command::Language("en".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.language, Some(Locale::En));
        assert!(
            sender.messages()[1].contains("Language set to English (en)"),
            "{:?}",
            sender.messages()[1]
        );

        // Subsequent commands respect chat override even though user language_code is zh-hans.
        execute_command(&ctx, &zh_user, Command::Start(String::new()))
            .await
            .unwrap();
        assert!(
            sender.messages()[2].contains("Send me a post link"),
            "{:?}",
            sender.messages()[2]
        );

        // Unknown language code is rejected without modifying chat state.
        execute_command(&ctx, &zh_user, Command::Language("xx".into()))
            .await
            .unwrap();
        assert!(sender.messages()[3].contains("Unknown language"));
        assert_eq!(stores.chat_store().get(1).await.language, Some(Locale::En));

        // Reset back to auto: replies in the now-auto-detected zh-CN.
        execute_command(&ctx, &zh_user, Command::Language("auto".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.language, None);
        assert!(
            sender.messages()[4].contains("已恢复为自动检测语言"),
            "{:?}",
            sender.messages()[4]
        );

        // In a group, anonymous/non-admin users cannot change language.
        let anon_group = group_message(-100, None, "/language zh-CN");
        execute_command(&ctx, &anon_group, Command::Language("zh-CN".into()))
            .await
            .unwrap();
        assert_eq!(
            sender.messages()[5],
            "Only group administrators can change chat settings."
        );
        assert_eq!(stores.chat_store().get(-100).await.language, None);
    }

    #[tokio::test]
    async fn group_admin_check_uses_sender_lookup_and_handles_member_admin_and_error() {
        let sender = MockSender::scripted(
            vec![
                Outcome::ChatAdmin(false),
                Outcome::MessageOk,
                Outcome::ChatAdminErr,
                Outcome::MessageOk,
                Outcome::ChatAdmin(true),
                Outcome::MessageOk,
            ],
            || api_error("chat not found"),
        );
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let member = group_message(-100, Some(99), "/set_format twitter {url}");

        execute_command(&ctx, &member, Command::SetFormat("twitter {url}".into()))
            .await
            .unwrap();
        assert_eq!(
            sender.messages()[0],
            "Only group administrators can change chat settings."
        );
        assert!(
            stores
                .chat_store()
                .get(-100)
                .await
                .format_for("twitter")
                .is_empty()
        );

        execute_command(&ctx, &member, Command::SetFormat("twitter {url}".into()))
            .await
            .unwrap();
        assert!(
            sender.messages()[1].contains("Could not verify your group administrator status"),
            "{:?}",
            sender.messages()[1]
        );
        assert!(
            stores
                .chat_store()
                .get(-100)
                .await
                .format_for("twitter")
                .is_empty()
        );

        execute_command(&ctx, &member, Command::SetFormat("twitter {url}".into()))
            .await
            .unwrap();
        assert_eq!(
            stores.chat_store().get(-100).await.format_for("twitter"),
            "{url}"
        );
    }

    #[tokio::test]
    async fn set_forward_channel_handles_every_validation_outcome() {
        let sender = MockSender::scripted(
            vec![
                Outcome::MessageOk,
                Outcome::ChannelCheck(ChannelValidation::NotChannel),
                Outcome::MessageOk,
                Outcome::ChannelCheck(ChannelValidation::SenderNotAdmin),
                Outcome::MessageOk,
                Outcome::ChannelCheck(ChannelValidation::BotCannotPost),
                Outcome::MessageOk,
                Outcome::ChannelCheckErr,
                Outcome::MessageOk,
                Outcome::ChannelCheck(ChannelValidation::Valid {
                    channel_id: -100777,
                    title: None,
                }),
                Outcome::MessageOk,
            ],
            || api_error("chat not found"),
        );
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let msg = message_from(5, "/set_forward_channel @chan");

        for arg in ["", "@not_a_chan", "@not_admin", "@no_post", "@err", "@ok"] {
            execute_command(&ctx, &msg, Command::SetForwardChannel(arg.into()))
                .await
                .unwrap();
        }
        let replies = sender.messages();
        assert!(replies[0].contains("Usage:"), "{replies:?}");
        assert!(replies[1].contains("channel"), "{replies:?}");
        assert!(replies[2].contains("administrator"), "{replies:?}");
        assert!(replies[3].contains("post"), "{replies:?}");
        assert!(replies[4].contains("chat not found"), "{replies:?}");
        assert_eq!(replies[5], "Forward channel set.");
        assert_eq!(
            stores.chat_store().get(1).await.forward_channel_id,
            Some(-100777)
        );
    }

    #[tokio::test]
    async fn edit_before_forward_templates_format_and_language_cover_remaining_branches() {
        let sender = MockSender::ok(vec![
            Outcome::MessageOk,
            Outcome::MessageOk,
            Outcome::ChannelCheck(ChannelValidation::Valid {
                channel_id: -100555,
                title: None,
            }),
            Outcome::MessageOk,
        ]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let msg = message_from(5, "/cmd");

        // 1. /remove_forward_channel when unset & /edit_before_forward without channel.
        execute_command(&ctx, &msg, Command::RemoveForwardChannel(String::new()))
            .await
            .unwrap();
        execute_command(&ctx, &msg, Command::EditBeforeForward)
            .await
            .unwrap();
        assert!(sender.messages()[0].contains("No forward channel"));
        assert!(sender.messages()[1].contains("/set_forward_channel"));

        // 2. Numeric channel ID (-100555) parses as Recipient::Id, then toggle edit_before_forward on/off.
        execute_command(&ctx, &msg, Command::SetForwardChannel("-100555".into()))
            .await
            .unwrap();
        assert_eq!(
            stores.chat_store().get(1).await.forward_channel_id,
            Some(-100555)
        );
        execute_command(&ctx, &msg, Command::EditBeforeForward)
            .await
            .unwrap();
        assert!(stores.chat_store().get(1).await.edit_before_forward);
        seed_prompt(&ctx, "", crate::db::unix_now()).await;
        execute_command(&ctx, &msg, Command::EditBeforeForward)
            .await
            .unwrap();
        let (data, edits) = stores.chat_store().debug_snapshot(1).await;
        assert!(!data.edit_before_forward);
        assert!(edits.is_empty(), "disabling edit mode clears live prompts");

        // 3. /set_template missing reply, missing [], empty name, and overwrite at MAX_TEMPLATES.
        execute_command(&ctx, &msg, Command::SetTemplate("a".into()))
            .await
            .unwrap();
        assert!(
            sender
                .messages()
                .last()
                .unwrap()
                .contains("Reply to a message")
        );
        let no_placeholder = MessageBuilder::private(1, "/set_template a")
            .user(5)
            .reply_to(1, "no brackets")
            .build();
        execute_command(&ctx, &no_placeholder, Command::SetTemplate("a".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("[]"));
        let with_placeholder = MessageBuilder::private(1, "/set_template")
            .user(5)
            .reply_to(1, "pre [] post")
            .build();
        execute_command(&ctx, &with_placeholder, Command::SetTemplate(String::new()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("name"));

        stores
            .chat_store()
            .update(1, |d| {
                d.template.clear();
                for i in 0..MAX_TEMPLATES {
                    d.template.insert(format!("t{i}"), "old []".into());
                }
            })
            .await
            .unwrap();
        execute_command(&ctx, &with_placeholder, Command::SetTemplate("t0".into()))
            .await
            .unwrap();
        assert_eq!(
            stores.chat_store().get(1).await.template["t0"],
            "pre [] post"
        );

        // 4. /remove_template usage, not-found (saved vs none), and successful removal.
        execute_command(&ctx, &msg, Command::RemoveTemplate(String::new()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("Usage:"));
        execute_command(&ctx, &msg, Command::RemoveTemplate("missing".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("t0"));
        stores
            .chat_store()
            .update(1, |d| {
                d.template.clear();
                d.template.insert("only".into(), "[]".into());
            })
            .await
            .unwrap();
        execute_command(&ctx, &msg, Command::RemoveTemplate("only".into()))
            .await
            .unwrap();
        assert!(stores.chat_store().get(1).await.template.is_empty());
        execute_command(&ctx, &msg, Command::RemoveTemplate("only".into()))
            .await
            .unwrap();
        assert!(
            sender
                .messages()
                .last()
                .unwrap()
                .contains("None are saved yet")
        );

        // 5. /set_format error replies: usage, unknown site, unknown placeholder.
        execute_command(&ctx, &msg, Command::SetFormat("twitter".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("Usage:"));
        execute_command(&ctx, &msg, Command::SetFormat("nope {url}".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("Unknown site"));
        execute_command(&ctx, &msg, Command::SetFormat("twitter {bogus}".into()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("bogus"));

        // 6. /language current-set display and `-` reset alias.
        execute_command(&ctx, &msg, Command::Language("zh-CN".into()))
            .await
            .unwrap();
        execute_command(&ctx, &msg, Command::Language(String::new()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("zh-CN"));
        execute_command(&ctx, &msg, Command::Language("-".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.language, None);
    }

    #[test]
    fn parse_target_specs_handles_channels_ids_and_forum_topic_links() {
        use super::{ParsedTargetSpec, parse_set_forward_args, parse_target_token};
        use teloxide::types::{ChatId, Recipient};

        assert_eq!(
            parse_target_token("https://t.me/c/123456789/42/999", None),
            Some(ParsedTargetSpec {
                recipient: Recipient::Id(ChatId(-100123456789)),
                thread_id: Some(42),
                require_forum: true,
            })
        );
        // General topic (1) requires forum validation but stores thread_id=None.
        assert_eq!(
            parse_target_token("https://t.me/c/123456789/1", None),
            Some(ParsedTargetSpec {
                recipient: Recipient::Id(ChatId(-100123456789)),
                thread_id: None,
                require_forum: true,
            })
        );
        assert_eq!(
            parse_target_token("https://t.me/my_forum/77", None),
            Some(ParsedTargetSpec {
                recipient: Recipient::ChannelUsername("@my_forum".into()),
                thread_id: Some(77),
                require_forum: true,
            })
        );
        assert_eq!(
            parse_target_token("-100999/15", None),
            Some(ParsedTargetSpec {
                recipient: Recipient::Id(ChatId(-100999)),
                thread_id: Some(15),
                require_forum: true,
            })
        );

        let (alias, spec) = parse_set_forward_args("art -100999 15").unwrap();
        assert_eq!(alias, "art");
        assert_eq!(spec.thread_id, Some(15));
        assert!(spec.require_forum);

        let (alias, spec) = parse_set_forward_args("-100999 15").unwrap();
        assert_eq!(alias, "default");
        assert_eq!(spec.thread_id, Some(15));
    }

    #[tokio::test]
    async fn multi_target_routing_and_original_file_commands_work_end_to_end() {
        let sender = MockSender::ok(vec![
            Outcome::ChannelCheck(ChannelValidation::Valid {
                channel_id: -1001,
                title: Some("Main".into()),
            }),
            Outcome::MessageOk,
            Outcome::ChannelCheck(ChannelValidation::Valid {
                channel_id: -1002,
                title: Some("NSFW".into()),
            }),
            Outcome::MessageOk,
            Outcome::ChannelCheck(ChannelValidation::Valid {
                channel_id: -1003,
                title: Some("Forum".into()),
            }),
            Outcome::MessageOk,
            Outcome::MessageOk,
            Outcome::MessageOk,
            Outcome::MessageOk,
            Outcome::MessageOk,
            Outcome::MessageOk,
            Outcome::MessageOk,
            Outcome::MessageOk,
            Outcome::MessageOk,
        ]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let msg = message_from(5, "/cmd");

        execute_command(&ctx, &msg, Command::SetForwardChannel("main @main".into()))
            .await
            .unwrap();
        execute_command(&ctx, &msg, Command::SetForwardChannel("r18 @r18".into()))
            .await
            .unwrap();
        execute_command(
            &ctx,
            &msg,
            Command::SetForwardChannel("art https://t.me/c/3/42".into()),
        )
        .await
        .unwrap();
        execute_command(&ctx, &msg, Command::SetRoute("nsfw r18".into()))
            .await
            .unwrap();
        execute_command(&ctx, &msg, Command::SetRoute("site:pixiv art".into()))
            .await
            .unwrap();
        execute_command(&ctx, &msg, Command::OriginalFile("attach".into()))
            .await
            .unwrap();

        let data = stores.chat_store().get(1).await;
        assert_eq!(data.forward_targets.len(), 3);
        assert_eq!(data.forward_targets["art"].thread_id, Some(42));
        assert_eq!(data.routing.nsfw_target.as_deref(), Some("r18"));
        assert_eq!(
            data.routing.site_targets.get("pixiv").map(String::as_str),
            Some("art")
        );
        assert_eq!(
            data.original_file_mode,
            crate::state::OriginalFileMode::Attach
        );

        // Removing without name when multiple targets exist prompts the user.
        execute_command(&ctx, &msg, Command::RemoveForwardChannel(String::new()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.forward_targets.len(), 3);

        // Removing one named target cleans up its routing rule.
        execute_command(&ctx, &msg, Command::RemoveForwardChannel("r18".into()))
            .await
            .unwrap();
        let data = stores.chat_store().get(1).await;
        assert_eq!(data.forward_targets.len(), 2);
        assert_eq!(data.routing.nsfw_target, None);
    }

    #[tokio::test]
    async fn max_pages_command_validates_updates_and_resets() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let msg = message_from(5, "/max_pages");

        execute_command(&ctx, &msg, Command::MaxPages(String::new()))
            .await
            .unwrap();
        assert!(sender.messages().last().unwrap().contains("unlimited"));

        execute_command(&ctx, &msg, Command::MaxPages("10".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.max_pages, Some(10));

        execute_command(&ctx, &msg, Command::MaxPages("999".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.max_pages, Some(10));
        assert!(sender.messages().last().unwrap().contains("Invalid"));

        execute_command(&ctx, &msg, Command::MaxPages("off".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.max_pages, None);
    }

    #[tokio::test]
    async fn removing_target_expires_affected_edit_cards_without_repointing_to_default() {
        use crate::state::{EditMessage, ForwardTarget};

        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let now = crate::db::unix_now();

        ctx.chat_store
            .update_with_edits(1, |data, edits| {
                data.upsert_target(
                    "sfw".into(),
                    ForwardTarget {
                        chat_id: -1001,
                        thread_id: None,
                        title: Some("SFW".into()),
                    },
                );
                data.upsert_target(
                    "nsfw".into(),
                    ForwardTarget {
                        chat_id: -1002,
                        thread_id: None,
                        title: Some("NSFW".into()),
                    },
                );
                data.routing.default_target = Some("sfw".into());
                data.routing.nsfw_target = Some("nsfw".into());
                data.edit_before_forward = true;

                // Prompt 100 targets `nsfw` (must be removed & expired in Telegram UI).
                edits.insert(
                    100,
                    EditMessage {
                        url: "https://x.com/u/status/100".into(),
                        chat_id: 1,
                        forward_message_ids: vec![10],
                        created_at: now,
                        target_name: Some("nsfw".into()),
                        route_reason: Some("nsfw".into()),
                        ..EditMessage::default()
                    },
                );
                // Prompt 200 targets `sfw` (unaffected; must remain live).
                edits.insert(
                    200,
                    EditMessage {
                        url: "https://x.com/u/status/200".into(),
                        chat_id: 1,
                        forward_message_ids: vec![20],
                        created_at: now,
                        target_name: Some("sfw".into()),
                        route_reason: Some("default".into()),
                        ..EditMessage::default()
                    },
                );
            })
            .await
            .unwrap();

        let msg = message_from(5, "/remove_forward_channel nsfw");
        execute_command(&ctx, &msg, Command::RemoveForwardChannel("nsfw".into()))
            .await
            .unwrap();

        let (data, edits) = stores.chat_store().debug_snapshot(1).await;
        assert!(data.get_target("nsfw").is_none());
        assert!(data.get_target("sfw").is_some());
        assert!(
            !edits.contains_key(&100),
            "nsfw edit card must be removed, never re-pointed to sfw"
        );
        assert_eq!(
            edits.get(&200).and_then(|e| e.target_name.as_deref()),
            Some("sfw"),
            "unaffected sfw edit card must remain live"
        );
        assert_eq!(
            sender.edited_texts(),
            vec![(1, 100, crate::send::edit_prompt_expired_text(Locale::En))],
            "removed target's Telegram card must be expired in place"
        );
        assert_eq!(
            sender.markups()[0],
            None,
            "expired card must clear its inline keyboard"
        );
    }
}
