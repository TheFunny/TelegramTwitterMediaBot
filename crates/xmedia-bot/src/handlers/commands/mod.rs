//! Bot command parsing, `setMyCommands` registration, shared permission gates
//! and the top-level `/`-command dispatcher.
//!
//! Per-domain command handlers live in [`config`] (forwarding, templates,
//! caption formats, `/settings`), [`admin`] (`/status`, `/bot_dict`,
//! `/clear_cache`, `/recheck_pixiv`) and [`inspect`] (`/test`, `/debug`).

mod admin;
mod config;
mod inspect;

use super::inline_cache_tokens::INLINE_CACHE_PREFIX;
use super::reply;
use super::urls::{PostSend, url_media_with_cache};
use crate::ctx::AppContext;
use crate::i18n::{Locale, TelegramCommandScope, resolve_locale};
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{BotCommand, InlineKeyboardButton, InlineKeyboardMarkup, Message, MessageId};
use teloxide::utils::command::{BotCommands, ParseError};

#[derive(BotCommands, Clone)]
#[command(
    rename_rule = "snake_case",
    description = "Turn X/Pixiv/Bluesky/Misskey/Bilibili/Booru links into media messages"
)]
pub(crate) enum Command {
    #[command(description = "Get started", parse_with = parse_single_arg)]
    Start(String),
    #[command(description = "Show command help")]
    Help,
    #[command(
        description = "Set chat language (auto to detect)",
        parse_with = parse_single_arg
    )]
    Language(String),
    #[command(
        description = "Set or add a forward target (@channel, ID, or topic link)",
        parse_with = parse_arg_remainder
    )]
    SetForwardChannel(String),
    #[command(
        description = "Remove a forward target (optional name or 'all')",
        parse_with = parse_arg_remainder
    )]
    RemoveForwardChannel(String),
    #[command(
        description = "Configure auto-routing rules (default/nsfw/site)",
        parse_with = parse_arg_remainder
    )]
    SetRoute(String),
    #[command(
        description = "Set original image file forwarding mode (off/attach/replace)",
        parse_with = parse_single_arg
    )]
    OriginalFile(String),
    #[command(
        description = "Set max pages per post (1-100 or off)",
        parse_with = parse_single_arg
    )]
    MaxPages(String),
    #[command(description = "Toggle edit-before-forward")]
    EditBeforeForward,
    #[command(
        description = "Reply with [] to save as template",
        parse_with = parse_single_arg
    )]
    SetTemplate(String),
    #[command(description = "Remove a saved template", parse_with = parse_single_arg)]
    RemoveTemplate(String),
    #[command(description = "Show this chat's settings")]
    Settings,
    #[command(description = "Show chat state (debug; admin only)")]
    BotDict,
    #[command(description = "Show bot runtime status (admin only)")]
    Status,
    #[command(description = "Re-validate and re-enable Pixiv (admin only)")]
    RecheckPixiv,
    #[command(
        description = "Set site caption format (- to reset)",
        parse_with = parse_arg_remainder
    )]
    SetFormat(String),
    #[command(
        description = "Clear link cache (admin; optional URL, else all)",
        parse_with = parse_arg_remainder
    )]
    ClearCache(String),
    #[command(
        description = "Send a link's media (no forwarding)",
        parse_with = parse_arg_remainder
    )]
    Test(String),
    #[command(
        description = "Parse a link and report it (debug; nothing sent)",
        parse_with = parse_arg_remainder
    )]
    Debug(String),
}

/// Single-token parser equivalent to teloxide's built-in `"split"` for one
/// `String` field. Avoids `teloxide-macros` 0.10's generated
/// `<String as FromStr>::from_str(...).map_err(...)` call, which trips Rust
/// 1.100's `unreachable_code` lint on `Infallible` (upstream teloxide#1485).
fn parse_single_arg(s: String) -> Result<(String,), ParseError> {
    let trimmed = s.trim();
    let mut parts = trimmed.split(' ');
    let first = parts.next().unwrap_or_default().to_owned();
    if let Some(excess) = parts.next()
        && !trimmed.is_empty()
    {
        return Err(ParseError::TooManyArguments {
            expected: 1,
            found: 2 + parts.count(),
            message: format!("Excess argument: {excess}"),
        });
    }
    Ok((first,))
}

/// `/test`, `/debug`, `/set_format` and `/clear_cache` argument parser: the
/// whole remainder after the command name, trimmed. The built-in `split` parser
/// takes exactly one space-separated token and rejects the rest, so a URL
/// followed by a trailing space (or pasted text) would silently fall through to
/// the URL flow instead.
fn parse_arg_remainder(s: String) -> Result<(String,), ParseError> {
    Ok((s.trim().to_string(),))
}

pub(super) const MAX_SETTINGS_CHARS: usize = 4000;

pub(super) fn chat_state_read_error(locale: Locale) -> String {
    crate::tr!(locale, "common.chat_state_read_error")
}

pub(super) fn chat_state_save_error(locale: Locale) -> String {
    crate::tr!(locale, "common.chat_state_save_error")
}

/// Builds the localized `/` command list shared by Telegram's `setMyCommands`
/// and the `/help` output.
pub(crate) fn localized_bot_commands(locale: Locale) -> Vec<BotCommand> {
    vec![
        BotCommand::new("start", crate::tr!(locale, "commands.start")),
        BotCommand::new("help", crate::tr!(locale, "commands.help")),
        BotCommand::new("language", crate::tr!(locale, "commands.language")),
        BotCommand::new(
            "set_forward_channel",
            crate::tr!(locale, "commands.set_forward_channel"),
        ),
        BotCommand::new(
            "remove_forward_channel",
            crate::tr!(locale, "commands.remove_forward_channel"),
        ),
        BotCommand::new("set_route", crate::tr!(locale, "commands.set_route")),
        BotCommand::new(
            "original_file",
            crate::tr!(locale, "commands.original_file"),
        ),
        BotCommand::new("max_pages", crate::tr!(locale, "commands.max_pages")),
        BotCommand::new(
            "edit_before_forward",
            crate::tr!(locale, "commands.edit_before_forward"),
        ),
        BotCommand::new("set_template", crate::tr!(locale, "commands.set_template")),
        BotCommand::new(
            "remove_template",
            crate::tr!(locale, "commands.remove_template"),
        ),
        BotCommand::new("settings", crate::tr!(locale, "commands.settings")),
        BotCommand::new("bot_dict", crate::tr!(locale, "commands.bot_dict")),
        BotCommand::new("status", crate::tr!(locale, "commands.status")),
        BotCommand::new(
            "recheck_pixiv",
            crate::tr!(locale, "commands.recheck_pixiv"),
        ),
        BotCommand::new("set_format", crate::tr!(locale, "commands.set_format")),
        BotCommand::new("clear_cache", crate::tr!(locale, "commands.clear_cache")),
        BotCommand::new("test", crate::tr!(locale, "commands.test")),
        BotCommand::new("debug", crate::tr!(locale, "commands.debug")),
    ]
}

fn help_text(locale: Locale) -> String {
    let mut lines = vec![crate::tr!(locale, "help.header"), String::new()];
    for cmd in localized_bot_commands(locale) {
        lines.push(format!("/{} — {}", cmd.command, cmd.description));
    }
    lines.push(String::new());
    lines.push(crate::tr!(locale, "help.footer"));
    lines.join("\n")
}

/// Registered site ids joined for user-facing error hints, derived from the
/// `x_media` site registry so adding a site never requires updating command
/// prose.
pub(super) fn supported_sites_list(locale: Locale) -> String {
    let ids = x_media::site::site_ids();
    match ids.as_slice() {
        [] => String::new(),
        [only] => (*only).to_string(),
        [head @ .., last] => crate::tr!(
            locale,
            "common.or_conjunction",
            head = head.join(", "),
            last = last
        ),
    }
}

/// Runs one parsed command using only the injected [`AppContext`].
pub(crate) async fn execute_command(
    ctx: &AppContext<'_>,
    message: &Message,
    command: Command,
) -> Result<(), RequestError> {
    let user_lang = message
        .from
        .as_ref()
        .and_then(|user| user.language_code.as_deref());
    let locale = resolve_locale(ctx, message.chat.id.0, user_lang).await;
    match command {
        Command::Start(arg) => handle_start(ctx, message, arg, user_lang, locale).await,
        Command::Help => {
            ctx.sender
                .send_message(message.chat.id, help_text(locale), None, None)
                .await?;
            Ok(())
        }
        Command::Language(arg) => {
            config::handle_language(ctx, message, arg, user_lang, locale).await
        }
        Command::SetForwardChannel(channel) => {
            config::handle_set_forward_channel(ctx, message, channel, locale).await
        }
        Command::RemoveForwardChannel(name) => {
            config::handle_remove_forward_channel(ctx, message, name, locale).await
        }
        Command::SetRoute(arg) => config::handle_set_route(ctx, message, arg, locale).await,
        Command::OriginalFile(arg) => config::handle_original_file(ctx, message, arg, locale).await,
        Command::MaxPages(arg) => config::handle_max_pages(ctx, message, arg, locale).await,
        Command::EditBeforeForward => {
            config::handle_edit_before_forward(ctx, message, locale).await
        }
        Command::SetTemplate(name) => config::handle_set_template(ctx, message, name, locale).await,
        Command::RemoveTemplate(name) => {
            config::handle_remove_template(ctx, message, name, locale).await
        }
        Command::Settings => config::handle_settings(ctx, message, locale).await,
        Command::SetFormat(arg) => config::handle_set_format(ctx, message, arg, locale).await,
        Command::BotDict => admin::handle_bot_dict(ctx, message, locale).await,
        Command::Status => admin::handle_status(ctx, message, locale).await,
        Command::RecheckPixiv => admin::handle_recheck_pixiv(ctx, message, locale).await,
        Command::ClearCache(arg) => admin::handle_clear_cache(ctx, message, arg, locale).await,
        Command::Test(arg) => inspect::handle_test(ctx, message, arg, locale).await,
        Command::Debug(arg) => inspect::handle_debug(ctx, message, arg, locale).await,
    }
}

async fn handle_start(
    ctx: &AppContext<'_>,
    message: &Message,
    arg: String,
    user_lang: Option<&str>,
    locale: Locale,
) -> Result<(), RequestError> {
    let payload = arg.trim();
    if payload.starts_with(INLINE_CACHE_PREFIX) && message.chat.is_private() {
        let Some(user_id) = message.from.as_ref().map(|u| u.id.0) else {
            return reply_to_cmd(
                ctx,
                message,
                crate::tr!(locale, "inline.cache_token_expired"),
            )
            .await;
        };
        let Some(pending) = ctx.inline_cache_tokens.consume(user_id, payload) else {
            return reply_to_cmd(
                ctx,
                message,
                crate::tr!(locale, "inline.cache_token_expired"),
            )
            .await;
        };
        let cached = ctx
            .link_cache
            .get(&pending.cache_key, ctx.config.link_cache_ttl)
            .await;
        if cached.is_none()
            && !crate::handlers::check_user_fetch_limit(
                ctx,
                message.chat.id.0,
                message.id,
                Some(user_id as i64),
                locale,
            )
            .await
        {
            return Ok(());
        }
        log::info!(
            "inline-cache start: sending [key={}] chat={} user={user_id}",
            pending.cache_key,
            message.chat.id.0
        );
        url_media_with_cache(
            ctx,
            message.chat.id.0,
            message.id.0 as i64,
            &pending.url,
            Some(pending.cache_key.clone()),
            cached,
            pending.pages.as_ref(),
            PostSend::Suppressed,
            user_lang,
        )
        .await;
        // Offer a one-tap button back to inline mode only when the link is now
        // cached with at least one valid Telegram file_id on the requested
        // pages (a degraded URL-only entry would loop the user back to PM).
        let ready = ctx
            .link_cache
            .get(&pending.cache_key, ctx.config.link_cache_ttl)
            .await
            .is_some_and(|entry| match &pending.pages {
                Some(sel) => sel
                    .resolve(entry.media.len())
                    .into_iter()
                    .any(|idx| entry.media.get(idx).is_some_and(|m| m.has_file_id())),
                None => entry.media.iter().any(|m| m.has_file_id()),
            });
        if ready {
            let switch_query = match &pending.pages {
                Some(sel) => format!("{} {}", pending.url, sel.display()),
                None => pending.url,
            };
            let markup =
                InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::switch_inline_query(
                    crate::tr!(locale, "inline.cache_ready_button"),
                    switch_query,
                )]]);
            let _ = ctx
                .sender
                .send_message(
                    message.chat.id,
                    crate::tr!(locale, "inline.cache_ready"),
                    None,
                    Some(markup),
                )
                .await;
        }
        return Ok(());
    }
    ctx.sender
        .send_message(
            message.chat.id,
            crate::tr!(locale, "start.welcome"),
            None,
            None,
        )
        .await?;
    Ok(())
}

pub(super) fn is_bot_admin(ctx: &AppContext<'_>, message: &Message) -> bool {
    message
        .from
        .as_ref()
        .is_some_and(|user| ctx.config.admin_ids.contains(&(user.id.0 as i64)))
}

/// Gate for commands that mutate a chat's settings: always allowed in private
/// chats or for bot admins; groups/supergroups require group admin status.
pub(super) async fn require_chat_admin(
    ctx: &AppContext<'_>,
    message: &Message,
    locale: Locale,
) -> Result<bool, RequestError> {
    if message.chat.is_private() || is_bot_admin(ctx, message) {
        return Ok(true);
    }
    if message.chat.is_group() || message.chat.is_supergroup() {
        let Some(sender) = message.from.as_ref() else {
            reply(
                ctx.sender,
                message.chat.id.0,
                message.id,
                crate::tr!(locale, "common.group_admin_only"),
            )
            .await?;
            return Ok(false);
        };
        match ctx.sender.is_chat_admin(message.chat.id, sender.id).await {
            Ok(true) => return Ok(true),
            Ok(false) => {
                reply(
                    ctx.sender,
                    message.chat.id.0,
                    message.id,
                    crate::tr!(locale, "common.group_admin_only"),
                )
                .await?;
                return Ok(false);
            }
            Err(e) => {
                log::warn!("failed to verify group admin in {}: {e}", message.chat.id);
                reply(
                    ctx.sender,
                    message.chat.id.0,
                    message.id,
                    crate::tr!(locale, "common.group_admin_verify_failed"),
                )
                .await?;
                return Ok(false);
            }
        }
    }
    reply(
        ctx.sender,
        message.chat.id.0,
        message.id,
        crate::tr!(locale, "common.group_admin_only"),
    )
    .await?;
    Ok(false)
}

/// The gate the admin-only commands share: `Some(sender_id)` for an admin,
/// `None` after the refusal has been sent (the command then returns).
pub(super) async fn require_admin(
    ctx: &AppContext<'_>,
    message: &Message,
    locale: Locale,
) -> Result<Option<i64>, RequestError> {
    if is_bot_admin(ctx, message) {
        let sender_id = message
            .from
            .as_ref()
            .map(|user| user.id.0 as i64)
            .unwrap_or(-1);
        return Ok(Some(sender_id));
    }
    reply(
        ctx.sender,
        message.chat.id.0,
        message.id,
        crate::tr!(locale, "common.admin_only"),
    )
    .await?;
    Ok(None)
}

/// Truncates `text` to at most `max` UTF-16 code units (matching Telegram's
/// message length measurement), appending `…` when truncated.
pub(super) fn cap_text(text: String, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text;
    }
    if max == 0 {
        return String::new();
    }
    let budget = max - 1;
    let mut used = 0;
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        let units = ch.len_utf16();
        if used + units > budget {
            break;
        }
        used += units;
        end = idx + ch.len_utf8();
    }
    format!("{}…", &text[..end])
}

/// Convenience helper for replying to a command message.
pub(super) async fn reply_to_cmd(
    ctx: &AppContext<'_>,
    message: &Message,
    text: impl Into<String>,
) -> Result<(), RequestError> {
    reply(ctx.sender, message.chat.id.0, MessageId(message.id.0), text).await
}

/// Registers the bot's command list with Telegram so clients show it in the
/// `/` menu (Bot API `setMyCommands`), plus its profile description texts, for
/// the unscoped default locale (`en`) and each localized Telegram language.
///
/// Runs all locales and each locale's three Bot API calls concurrently so
/// startup pays one round-trip instead of `3 * Locale::ALL.len()` serial calls.
pub async fn register_commands(bot: &Bot) -> Result<(), RequestError> {
    let mut set = tokio::task::JoinSet::new();
    for &locale in Locale::ALL {
        let scope = locale.telegram_command_scope();
        if scope == TelegramCommandScope::Skip {
            continue;
        }
        let bot = bot.clone();
        set.spawn(async move {
            let commands = localized_bot_commands(locale);
            let cmd_count = commands.len();
            let description = crate::tr!(locale, "bot.description");
            let short_description = crate::tr!(locale, "bot.short_description");
            match scope {
                TelegramCommandScope::Default => {
                    let (cmd_res, desc_res, short_res) = tokio::join!(
                        bot.set_my_commands(commands),
                        bot.set_my_description().description(description),
                        bot.set_my_short_description()
                            .short_description(short_description),
                    );
                    if let Err(e) = desc_res {
                        log::warn!("failed to set the bot description: {e}");
                    }
                    if let Err(e) = short_res {
                        log::warn!("failed to set the bot short description: {e}");
                    }
                    cmd_res?;
                    log::info!("registered {cmd_count} default commands");
                    Ok(())
                }
                TelegramCommandScope::Language(lang) => {
                    let (cmd_res, desc_res, short_res) = tokio::join!(
                        bot.set_my_commands(commands).language_code(lang),
                        bot.set_my_description()
                            .description(description)
                            .language_code(lang),
                        bot.set_my_short_description()
                            .short_description(short_description)
                            .language_code(lang),
                    );
                    match cmd_res {
                        Ok(_) => log::info!("registered {cmd_count} commands for language {lang}"),
                        Err(e) => {
                            log::warn!("failed to register commands for language {lang}: {e}");
                        }
                    }
                    if let Err(e) = desc_res {
                        log::warn!("failed to set bot description for language {lang}: {e}");
                    }
                    if let Err(e) = short_res {
                        log::warn!("failed to set bot short description for language {lang}: {e}");
                    }
                    Ok(())
                }
                TelegramCommandScope::Skip => unreachable!(),
            }
        });
    }
    let mut first_err = None;
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
            Err(e) => log::warn!("command registration task panicked: {e}"),
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, cap_text, execute_command, help_text, localized_bot_commands};
    use crate::ctx::test_support::{TestStores, message_from};
    use crate::i18n::Locale;
    use crate::media_sender::test_support::{MockSender, Outcome};
    use teloxide::utils::command::{BotCommands, ParseError};
    use x_media::site::FORMAT_PLACEHOLDERS;

    #[tokio::test]
    async fn the_executor_uses_the_context_it_is_given() {
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let stores = TestStores::new();
        let ctx = stores.ctx(&sender);
        let message = message_from(5, "/settings");

        execute_command(&ctx, &message, Command::Settings)
            .await
            .unwrap();
        assert!(
            sender.messages()[0].contains("Forward channel: not set"),
            "{:?}",
            sender.messages()
        );

        execute_command(
            &ctx,
            &message,
            Command::SetFormat("twitter {author}: {content}".into()),
        )
        .await
        .unwrap();
        assert_eq!(
            stores.chat_store().get(1).await.format_for("twitter"),
            "{author}: {content}"
        );
        execute_command(&ctx, &message, Command::SetFormat("twitter -".into()))
            .await
            .unwrap();
        assert_eq!(stores.chat_store().get(1).await.format_for("twitter"), "");
    }

    #[test]
    fn cap_text_truncates_by_utf16_units() {
        assert_eq!(cap_text("short".into(), 10), "short");
        assert_eq!(cap_text("exactly".into(), 7), "exactly");
        assert_eq!(cap_text("truncated".into(), 5), "trun…");
        assert_eq!(cap_text("aaaa漢bb".into(), 6), "aaaa漢…");
        // CJK strings should not be cut at 1/3 capacity as UTF-8 bytes did.
        assert_eq!(cap_text("中文测试内容".into(), 6), "中文测试内容");
        assert_eq!(cap_text("中文测试内容超长".into(), 6), "中文测试内…");
        // Non-BMP emoji uses 2 UTF-16 code units: "aaaa" (4) + "😀" (2) + "…" (1) = 7 > 6.
        assert_eq!(cap_text("aaaa😀bb".into(), 6), "aaaa…");
        assert_eq!(cap_text("😀".into(), 1), "…");
        assert_eq!(cap_text("abc".into(), 1), "…");
        assert_eq!(cap_text("abc".into(), 0), "");

        assert!(super::supported_sites_list(Locale::En).contains("twitter"));
        assert!(super::supported_sites_list(Locale::ZhCn).contains("bilibili"));
    }

    #[test]
    fn help_and_start_cover_what_the_command_list_cannot() {
        for &locale in Locale::ALL {
            let footer = crate::tr!(locale, "help.footer");
            let start = crate::tr!(locale, "start.welcome");
            for placeholder in FORMAT_PLACEHOLDERS {
                assert!(
                    footer.contains(&format!("{{{placeholder}}}")),
                    "{}: help does not document {{{placeholder}}}",
                    locale.code()
                );
            }
            assert!(footer.contains("[]"), "{}: missing []", locale.code());
            assert!(
                footer.contains("/language"),
                "{}: missing /language",
                locale.code()
            );
            assert!(start.contains("/help"), "{}: missing /help", locale.code());
            assert!(footer.chars().count() < 2000);
            assert!(start.chars().count() < 2000);
        }
        assert!(crate::tr!(Locale::En, "help.footer").contains("private chats only"));
        assert!(crate::tr!(Locale::En, "start.welcome").contains("inline mode"));
    }

    #[test]
    fn every_command_is_registered_and_parses() {
        let derived: Vec<String> = Command::bot_commands()
            .into_iter()
            .map(|command| command.command.trim_start_matches('/').to_string())
            .collect();
        for &locale in Locale::ALL {
            let registered: Vec<String> = localized_bot_commands(locale)
                .into_iter()
                .map(|command| command.command)
                .collect();
            assert_eq!(
                registered,
                derived,
                "localized command list for {} drifted from Command enum",
                locale.code()
            );
            for command in localized_bot_commands(locale) {
                assert!(
                    command.description.chars().count() <= 256,
                    "{} ({}): description too long",
                    command.command,
                    locale.code()
                );
            }
        }
    }

    #[test]
    fn every_documented_invocation_parses() {
        type Check = fn(&Command) -> bool;
        let cases: Vec<(&str, Check)> = vec![
            ("/start", |c| matches!(c, Command::Start(a) if a.is_empty())),
            (
                "/start cache_0123456789abcdef",
                |c| matches!(c, Command::Start(a) if a == "cache_0123456789abcdef"),
            ),
            ("/help", |c| matches!(c, Command::Help)),
            (
                "/language",
                |c| matches!(c, Command::Language(a) if a.is_empty()),
            ),
            (
                "/language zh-CN",
                |c| matches!(c, Command::Language(a) if a == "zh-CN"),
            ),
            (
                "/language auto",
                |c| matches!(c, Command::Language(a) if a == "auto"),
            ),
            ("/settings", |c| matches!(c, Command::Settings)),
            ("/edit_before_forward", |c| {
                matches!(c, Command::EditBeforeForward)
            }),
            (
                "/remove_forward_channel",
                |c| matches!(c, Command::RemoveForwardChannel(a) if a.is_empty()),
            ),
            (
                "/remove_forward_channel r18",
                |c| matches!(c, Command::RemoveForwardChannel(a) if a == "r18"),
            ),
            (
                "/set_route",
                |c| matches!(c, Command::SetRoute(a) if a.is_empty()),
            ),
            (
                "/set_route nsfw r18",
                |c| matches!(c, Command::SetRoute(a) if a == "nsfw r18"),
            ),
            (
                "/original_file",
                |c| matches!(c, Command::OriginalFile(a) if a.is_empty()),
            ),
            (
                "/original_file attach",
                |c| matches!(c, Command::OriginalFile(a) if a == "attach"),
            ),
            (
                "/max_pages",
                |c| matches!(c, Command::MaxPages(a) if a.is_empty()),
            ),
            (
                "/max_pages 10",
                |c| matches!(c, Command::MaxPages(a) if a == "10"),
            ),
            (
                "/max_pages off",
                |c| matches!(c, Command::MaxPages(a) if a == "off"),
            ),
            ("/bot_dict", |c| matches!(c, Command::BotDict)),
            ("/status", |c| matches!(c, Command::Status)),
            ("/recheck_pixiv", |c| matches!(c, Command::RecheckPixiv)),
            (
                "/set_forward_channel @a_channel",
                |c| matches!(c, Command::SetForwardChannel(a) if a == "@a_channel"),
            ),
            (
                "/set_forward_channel art https://t.me/c/123456/42",
                |c| matches!(c, Command::SetForwardChannel(a) if a == "art https://t.me/c/123456/42"),
            ),
            (
                "/set_template tpl",
                |c| matches!(c, Command::SetTemplate(a) if a == "tpl"),
            ),
            (
                "/remove_template tpl",
                |c| matches!(c, Command::RemoveTemplate(a) if a == "tpl"),
            ),
            (
                "/set_format twitter {author}: {title}",
                |c| matches!(c, Command::SetFormat(a) if a == "twitter {author}: {title}"),
            ),
            (
                "/set_format twitter -",
                |c| matches!(c, Command::SetFormat(a) if a == "twitter -"),
            ),
            (
                "/clear_cache",
                |c| matches!(c, Command::ClearCache(a) if a.is_empty()),
            ),
            (
                "/clear_cache https://x.com/u/status/1",
                |c| matches!(c, Command::ClearCache(a) if a == "https://x.com/u/status/1"),
            ),
            (
                "/test https://x.com/u/status/1",
                |c| matches!(c, Command::Test(a) if a == "https://x.com/u/status/1"),
            ),
            (
                "/debug https://x.com/u/status/1",
                |c| matches!(c, Command::Debug(a) if a == "https://x.com/u/status/1"),
            ),
        ];

        for (text, ok) in cases {
            match Command::parse(text, "") {
                Ok(parsed) => assert!(ok(&parsed), "{text} parsed as the wrong variant"),
                Err(e) => panic!("{text} did not parse: {e}"),
            }
        }
        assert!(matches!(
            Command::parse("/status@mybot", "mybot"),
            Ok(Command::Status)
        ));
        assert!(matches!(
            Command::parse("/recheck_pixiv@mybot", "mybot"),
            Ok(Command::RecheckPixiv)
        ));
    }

    #[test]
    fn parse_single_arg_matches_split_semantics() {
        assert!(matches!(
            Command::parse("/original_file", ""),
            Ok(Command::OriginalFile(arg)) if arg.is_empty()
        ));
        assert!(matches!(
            Command::parse("/set_template tpl", ""),
            Ok(Command::SetTemplate(arg)) if arg == "tpl"
        ));
        assert!(matches!(
            Command::parse("/language zh-CN ", ""),
            Ok(Command::Language(arg)) if arg == "zh-CN"
        ));
        assert!(matches!(
            Command::parse("/max_pages 10  ", ""),
            Ok(Command::MaxPages(arg)) if arg == "10"
        ));
        assert!(matches!(
            Command::parse("/language   ", ""),
            Ok(Command::Language(arg)) if arg.is_empty()
        ));
        assert!(matches!(
            Command::parse("/original_file attach extra", ""),
            Err(ParseError::TooManyArguments {
                expected: 1,
                found: 2,
                ..
            })
        ));
        assert!(matches!(
            Command::parse("/remove_template a b c", ""),
            Err(ParseError::TooManyArguments {
                expected: 1,
                found: 3,
                ..
            })
        ));
    }

    #[test]
    fn command_description_and_bot_username_parsing() {
        let desc = help_text(Locale::En);
        assert!(desc.contains("Misskey"), "{desc}");
        assert!(desc.contains("Bilibili"), "{desc}");
        assert!(desc.contains("/language"), "{desc}");
        let zh = help_text(Locale::ZhCn);
        assert!(zh.contains("参数说明"), "{zh}");
        let tw = help_text(Locale::ZhTw);
        assert!(tw.contains("參數說明"), "{tw}");
        let ja = help_text(Locale::Ja);
        assert!(ja.contains("引数の指定方法"), "{ja}");
        assert!(matches!(
            Command::parse("/help@test_bot", "test_bot"),
            Ok(Command::Help)
        ));
        assert!(Command::parse("/help@other_bot", "test_bot").is_err());
    }

    #[tokio::test]
    async fn start_cache_token_sends_suppressed_and_offers_return_button_or_reports_expiry() {
        use crate::ctx::test_support::{MessageBuilder, cached_photo};
        use teloxide::types::InlineKeyboardButtonKind;

        let sender = MockSender::ok(vec![Outcome::GroupOk, Outcome::MessageOk]);
        let stores = TestStores::new();
        // Configure a forward channel on chat 5 to prove `/start cache_<token>`
        // uses PostSend::Suppressed and never forwards or opens an edit prompt.
        stores
            .chat_store()
            .update(5, |data| {
                data.forward_channel_id = Some(-100123);
                data.edit_before_forward = true;
            })
            .await
            .unwrap();
        stores.link_cache().put("twitter:1", &cached_photo()).await;

        let ctx = stores.ctx(&sender);
        let param = ctx
            .inline_cache_tokens
            .issue(5, "https://x.com/u/status/1", "twitter:1", None);

        // Another user cannot consume user 5's token.
        let wrong_user_msg = MessageBuilder::private(99, &format!("/start {param}"))
            .user(99)
            .build();
        let wrong_sender = MockSender::ok(vec![Outcome::MessageOk]);
        execute_command(
            &stores.ctx(&wrong_sender),
            &wrong_user_msg,
            Command::Start(param.clone()),
        )
        .await
        .unwrap();
        assert!(
            wrong_sender.messages()[0].contains("expired"),
            "{:?}",
            wrong_sender.messages()
        );
        assert_eq!(ctx.inline_cache_tokens.len(), 1);

        // Owner consumes the token: sends media without forwarding + sends return button.
        let owner_msg = MessageBuilder::private(5, &format!("/start {param}"))
            .user(5)
            .build();
        execute_command(&ctx, &owner_msg, Command::Start(param.clone()))
            .await
            .unwrap();
        assert_eq!(ctx.inline_cache_tokens.len(), 0);
        assert!(sender.calls().contains(&"send_media_group"));
        assert!(
            !sender.calls().contains(&"copy_messages"),
            "cache start must suppress forwarding"
        );
        let return_markup = sender
            .markups()
            .into_iter()
            .flatten()
            .next()
            .expect("expected switch_inline_query return button");
        match &return_markup.inline_keyboard[0][0].kind {
            InlineKeyboardButtonKind::SwitchInlineQuery(q) => {
                assert_eq!(q, "https://x.com/u/status/1");
            }
            other => panic!("expected SwitchInlineQuery button, got {other:?}"),
        }

        // Replaying the same token reports expired.
        let replay_sender = MockSender::ok(vec![Outcome::MessageOk]);
        execute_command(
            &stores.ctx(&replay_sender),
            &owner_msg,
            Command::Start(param),
        )
        .await
        .unwrap();
        assert!(
            replay_sender.messages()[0].contains("expired"),
            "{:?}",
            replay_sender.messages()
        );
    }

    #[tokio::test]
    async fn start_cache_token_does_not_offer_return_button_for_degraded_entry() {
        use crate::ctx::test_support::{MessageBuilder, cached_photo};
        use crate::handlers::page_select::PageSelection;
        use crate::link_cache::{CachedMedia, CachedMediaKind};

        let sender = MockSender::ok(vec![Outcome::GroupOk, Outcome::MessageOk]);
        let stores = TestStores::new();
        let mut entry = cached_photo();
        entry.media = vec![
            CachedMedia::new(CachedMediaKind::Photo, "file-1", "https://p/1.jpg"),
            CachedMedia::new(CachedMediaKind::Photo, "", "https://p/2.jpg"),
        ];
        stores.link_cache().put("twitter:2", &entry).await;

        let ctx = stores.ctx(&sender);
        // Selecting page 2 (which has no file_id) must not claim it is ready.
        let param = ctx.inline_cache_tokens.issue(
            5,
            "https://x.com/u/status/2",
            "twitter:2",
            Some(PageSelection::parse("#p2").unwrap()),
        );
        let owner_msg = MessageBuilder::private(5, &format!("/start {param}"))
            .user(5)
            .build();
        execute_command(&ctx, &owner_msg, Command::Start(param))
            .await
            .unwrap();
        assert!(
            sender.markups().into_iter().flatten().next().is_none(),
            "degraded target page must not offer switch_inline_query return button"
        );
    }
}
