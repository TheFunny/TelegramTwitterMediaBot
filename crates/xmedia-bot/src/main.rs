use dotenvy::dotenv;
use std::time::Duration;
use teloxide::dptree::endpoint;
use teloxide::prelude::*;
use teloxide::stop::StopToken;
use teloxide::types::{ChatId, InputFile, MessageId};
use teloxide::update_listeners::{self, UpdateListener, webhooks};
use tokio::sync::watch;
use x_media::site;

mod config;
mod ctx;
mod db;
mod handlers;
mod i18n;
mod link_cache;
mod logging;
mod media_sender;
mod photo;
mod queue;
mod rate_limit;
mod send;
mod state;
mod telemetry;

rust_i18n::i18n!("locales", fallback = "en");

use ctx::CONTEXT;
use handlers::{CONFIG, TASK_QUEUE};
use std::sync::atomic::{AtomicU8, Ordering};

const QUEUE_STATE_REPAIRING: u8 = 0;
const QUEUE_STATE_READY: u8 = 1;
const QUEUE_STATE_STOPPED: u8 = 2;
const QUEUE_STATE_FAILED: u8 = 3;
static QUEUE_STATE: AtomicU8 = AtomicU8::new(QUEUE_STATE_REPAIRING);

pub(crate) fn queue_state_label() -> &'static str {
    match QUEUE_STATE.load(Ordering::Relaxed) {
        QUEUE_STATE_REPAIRING => "repairing",
        QUEUE_STATE_READY => "ready",
        QUEUE_STATE_FAILED => "failed",
        _ => "stopped",
    }
}

/// Docker `stop` / `compose down` delivers SIGTERM, which teloxide's ctrlc
/// handler (SIGINT only) never sees — without this the process would die
/// before the graceful shutdown below (admin notice, queue drain). Stopping
/// the token unwinds the dispatcher exactly like Ctrl+C does.
#[cfg(unix)]
fn spawn_sigterm_handler(stop_token: StopToken) {
    tokio::spawn(async move {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler");
        sigterm.recv().await;
        log::info!("SIGTERM received, stopping the dispatcher");
        stop_token.stop();
    });
}

#[cfg(not(unix))]
fn spawn_sigterm_handler(_stop_token: StopToken) {}

/// A leftover temp file must be at least this old before the startup sweep
/// touches it. Orphans come from a *previous* run; anything younger could
/// belong to a second instance sharing the temp directory (a misconfiguration,
/// but one that must not cost it its in-flight download).
const ORPHAN_TEMP_AGE: Duration = Duration::from_secs(3600);

/// Removes this project's own leftover temp entries (`x_media::TEMP_FILE_PREFIX`)
/// from `dir` once they are older than `older_than`. Returns how many were
/// removed. Entries that are not ours, or are too young, or cannot be dated,
/// are left alone: the OS temp directory is shared, and the marker prefix plus
/// the age gate are the only two things that make deleting here safe.
fn sweep_temp_dir(dir: &std::path::Path, older_than: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let Some(cutoff) = std::time::SystemTime::now().checked_sub(older_than) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name
            .to_string_lossy()
            .starts_with(x_media::TEMP_FILE_PREFIX)
        {
            continue;
        }
        let old_enough = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| modified < cutoff);
        if !old_enough {
            continue;
        }
        let path = entry.path();
        let result = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match result {
            Ok(()) => removed += 1,
            // Not worth a warning per entry: a file another process removed
            // first (or one we may not delete) is not a problem here.
            Err(e) => log::debug!("could not remove orphaned temp entry {path:?}: {e}"),
        }
    }
    removed
}

fn init_logging() -> String {
    logging::init()
}

fn startup_banner() -> String {
    let cpus = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1);
    format_startup_banner(
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION"),
        env!("BUILD_GIT_SHA"),
        env!("BUILD_TARGET"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        env!("BUILD_PROFILE"),
        env!("BUILD_RUSTC"),
        std::process::id(),
        cpus,
    )
}

#[allow(clippy::too_many_arguments)]
fn format_startup_banner(
    pkg_name: &str,
    version: &str,
    git_sha: &str,
    target: &str,
    os: &str,
    arch: &str,
    profile: &str,
    rustc: &str,
    pid: u32,
    cpus: usize,
) -> String {
    let git_suffix = if git_sha.is_empty() {
        String::new()
    } else {
        format!(" ({git_sha})")
    };
    format!(
        "starting {pkg_name} v{version}{git_suffix} target={target} os={os} arch={arch} profile={profile} rustc={rustc} pid={pid} cpus={cpus}"
    )
}

fn log_effective_config(log_filter: &str) {
    // The effective tunables, so an operator can see what the process actually
    // resolved (a mistyped DATA_DIR or a forgotten TTL override is otherwise
    // invisible until it bites). The proxy URL is never printed — it may embed
    // credentials — and admin ids are chat identifiers, so they stay at debug.
    let quote_chars = match CONFIG.caption_quote_text_chars {
        0 => "off".to_string(),
        n => format!("{n} chars"),
    };
    let sites = site::site_status_labels()
        .into_iter()
        .map(|(id, label)| format!("{id}({label})"))
        .collect::<Vec<_>>()
        .join(", ");
    log::info!(
        "config: log=[{log_filter}], {} admin(s), state {}, edit-message TTL {}s, link cache TTL {}s, caption quote {quote_chars}, default lang {}, proxy={}, ffmpeg={}, sites=[{sites}]",
        CONFIG.admin_ids.len(),
        crate::handlers::db_path().display(),
        CONFIG.edit_message_ttl.as_secs(),
        CONFIG.link_cache_ttl.as_secs(),
        CONFIG.default_language.code(),
        if std::env::var("TELOXIDE_PROXY").is_ok_and(|s| !s.trim().is_empty()) {
            "yes"
        } else {
            "no"
        },
        if site::ffmpeg_available() {
            "yes"
        } else {
            "no"
        }
    );
    log::debug!("config: admin ids {:?}", CONFIG.admin_ids);
    if !CONFIG.allowed_users.is_empty() || !CONFIG.allowed_chats.is_empty() {
        log::info!(
            "allowlist: {} user(s), {} chat(s)",
            CONFIG.allowed_users.len(),
            CONFIG.allowed_chats.len()
        );
    } else if CONFIG.allowlist_enforced {
        log::warn!("allowlist: enforced with 0 valid user(s) and 0 valid chat(s) (admins only)");
    }
}

/// Site login validation before startup repair so invalid credentials disable
/// failing sites before any queued task is re-fetched.
async fn validate_sites(ctx: &crate::ctx::AppContext<'_>) {
    let failures = site::validate_all().await;
    if failures.is_empty() {
        log::info!("site logins validated");
        return;
    }
    for (site_id, message) in &failures {
        let notice = format!("{site_id} login failed: {message}");
        log::error!("{notice}");
        ctx.notify_admins(&notice).await;
    }
}

/// Non-blocking queue bootstrap: repairs lost local media concurrently with
/// bounded timeouts before starting queue workers, so webhook port binding is
/// never delayed.
fn spawn_queue_bootstrap(mut stop: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let repair_result = tokio::select! {
            biased;
            _ = stop.changed() => return,
            res = handlers::repair_lost_local_media(&CONTEXT) => res,
        };
        match repair_result {
            Ok(repaired) if repaired > 0 => {
                log::info!("startup repair: re-fetched {repaired} queued task(s)");
            }
            Ok(_) => {}
            Err(e) => {
                QUEUE_STATE.store(QUEUE_STATE_FAILED, Ordering::Relaxed);
                let notice = format!("startup repair failed: {e}; refusing to start queue workers");
                log::error!("{notice}");
                CONTEXT.notify_admins(&notice).await;
                return;
            }
        }
        if *stop.borrow() {
            return;
        }
        TASK_QUEUE
            .start(
                |payload| send::handle_task(&CONTEXT, payload),
                |payload, message| send::dead_letter_notify(&CONTEXT, payload, message),
            )
            .await;
        QUEUE_STATE.store(QUEUE_STATE_READY, Ordering::Relaxed);
        log::info!("task queue worker started");
    })
}

async fn await_webhook_server(
    server_handle: tokio::task::JoinHandle<std::io::Result<()>>,
) -> Result<(), String> {
    match tokio::time::timeout(Duration::from_secs(10), server_handle).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(e))) => Err(format!("webhook server error: {e}")),
        Ok(Err(e)) => Err(format!("webhook server task failed: {e}")),
        Err(_) => {
            log::warn!("webhook server did not finish shutdown within 10s");
            Ok(())
        }
    }
}

async fn run_dispatcher(bot: &Bot) -> Result<(), String> {
    let handler = dptree::entry()
        .branch(Update::filter_message().branch(endpoint(handlers::message_handler)))
        .branch(Update::filter_inline_query().branch(endpoint(handlers::inline_query_handler)))
        .branch(Update::filter_callback_query().branch(endpoint(handlers::callback_query_handler)));

    let mut dispatcher = Dispatcher::builder(bot.clone(), handler)
        .enable_ctrlc_handler()
        .build();

    if CONFIG.webhook_enabled {
        let url = CONFIG.webhook_url.clone().expect("WEBHOOK_URL is not set");
        // `webhooks::axum_to_router` calls set_webhook itself (with the full
        // options, secret token included) — no explicit registration here.
        let listen = CONFIG.webhook_listen.expect("WEBHOOK_LISTEN is not set");
        let port = CONFIG.webhook_port.expect("WEBHOOK_PORT is not set");
        // No secret, no webhook: without one the axum listener accepts any
        // POST, and a forged update can impersonate anyone — admins included.
        let secret = CONFIG
            .webhook_secret_token
            .clone()
            .expect("WEBHOOK_SECRET_TOKEN is not set (required in webhook mode)");
        let addr: std::net::SocketAddr = (listen, port).into();
        log::info!("running in webhook mode on {addr}");

        // Bind the listening socket before calling `setWebhook` so a port
        // conflict or permission failure aborts startup with a non-zero exit
        // code instead of pointing Telegram at an unlistening address.
        let tcp_listener = tokio::net::TcpListener::bind(addr)
            .await
            .map_err(|e| format!("failed to bind webhook listener on {addr}: {e}"))?;

        let mut options = webhooks::Options::new(addr, url).secret_token(secret);
        if let Some(cert) = &CONFIG.webhook_cert {
            options = options.certificate(InputFile::file(cert));
        }

        // `webhooks::axum_to_router` calls set_webhook itself (with the full
        // options, secret token included) and returns an axum Router we extend
        // with `/health` before serving.
        let (mut listener, stop_flag, router) = webhooks::axum_to_router(bot.clone(), options)
            .await
            .map_err(|e| format!("failed to create webhook listener: {e}"))?;
        let app = router.route("/health", axum::routing::get(health_handler));
        let stop_token = listener.stop_token();
        let server_stop = stop_token.clone();
        let server_handle = tokio::spawn(async move {
            let res = axum::serve(tcp_listener, app)
                .with_graceful_shutdown(stop_flag)
                .await;
            if res.is_err() {
                server_stop.stop();
            }
            res
        });
        spawn_sigterm_handler(stop_token);

        dispatcher
            .dispatch_with_listener(
                listener,
                LoggingErrorHandler::with_custom_text("Error from update listener"),
            )
            .await;

        await_webhook_server(server_handle).await
    } else {
        log::info!("running in polling mode");
        // Keep teloxide's default 17 s client strictly for `getUpdates`
        // long-polling (10 s poll + 7 s buffer, see teloxide#223), separate
        // from `send::BOT`'s longer timeout used by handlers and queue workers.
        let polling_bot = Bot::from_env();
        let mut listener = update_listeners::polling_default(polling_bot).await;
        let stop_token = listener.stop_token();
        spawn_sigterm_handler(stop_token);

        dispatcher
            .dispatch_with_listener(
                listener,
                LoggingErrorHandler::with_custom_text("Error from update listener"),
            )
            .await;
        Ok(())
    }
}

/// Graceful stop (Ctrl+C / SIGTERM): stop the queue first so no new persistent
/// task is leased while the URL workers drain. The two drains share the bounded
/// shutdown budget; URL work may legitimately outlive it, but the queue must
/// not be left running until process exit.
async fn graceful_shutdown(
    ctx: &crate::ctx::AppContext<'_>,
    stop_tx: watch::Sender<bool>,
    queue_bootstrap: tokio::task::JoinHandle<()>,
) {
    log::info!("stopping bot");
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
    let shutdown = async {
        QUEUE_STATE.store(QUEUE_STATE_STOPPED, Ordering::Relaxed);
        let _ = stop_tx.send(true);
        let _ = queue_bootstrap.await;
        TASK_QUEUE.stop().await;
        ctx.url_workers.stop().await;
        ctx.notify_admins("Shutting down...").await;
    };
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, shutdown)
        .await
        .is_err()
    {
        log::warn!("graceful shutdown timed out after {SHUTDOWN_TIMEOUT:?}; exiting");
    } else {
        log::info!("bot stopped");
    }
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    dotenv().ok();
    let log_filter = init_logging();
    log::info!("{}", startup_banner());

    // Temp media (downloaded files, ugoira/remux dirs) is cleaned up by
    // `TempDir`/`NamedTempFile` on drop — which a killed process never runs.
    // Without this sweep every hard restart left its downloads behind (up to
    // hundreds of MB each) and nothing could tell them apart from a live
    // process's files or from anything else in the OS temp dir. See
    // [`sweep_temp_dir`] for why the age gate makes that safe.
    let orphans = sweep_temp_dir(&std::env::temp_dir(), ORPHAN_TEMP_AGE);
    if orphans > 0 {
        log::info!("swept {orphans} orphaned temp file(s) from a previous run");
    }

    // Force the shared long-timeout send Bot to initialize now so a missing
    // token or invalid proxy fails at startup, not on the first queued task.
    // Reuse it across handlers (`/test`, callbacks, sweep), URL workers and
    // queue workers; polling creates its own 17 s client in `run_dispatcher`.
    let bot = send::BOT.clone();
    let ctx = crate::ctx::AppContext::from_statics(&bot);

    log_effective_config(&log_filter);

    // Run independent startup I/O concurrently (command menu & descriptions,
    // bot username lookup, and site login checks) before launching URL workers
    // and startup repair.
    let (register_res, me_res, ()) = tokio::join!(
        handlers::register_commands(&bot),
        bot.get_me(),
        validate_sites(&ctx),
    );
    if let Err(e) = register_res {
        log::warn!("failed to register commands: {e}");
    }
    match me_res {
        Ok(me) => {
            media_sender::set_bot_id(me.user.id);
            handlers::set_bot_username(me.username().to_string());
        }
        Err(e) => log::warn!("failed to fetch bot identity: {e}"),
    }

    ctx.url_workers.start().await;
    log::info!("url workers started");

    log::info!(
        "edit-expiry sweep: every {}s, ttl {}",
        SWEEP_INTERVAL.as_secs(),
        CONFIG.edit_message_ttl.as_secs()
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    {
        let bot = bot.clone();
        let sweep_stop = stop_rx.clone();
        tokio::spawn(async move {
            periodic_sweep(crate::ctx::AppContext::from_statics(&bot), sweep_stop).await;
        });
    }
    let queue_bootstrap = spawn_queue_bootstrap(stop_rx);

    let dispatch_result = run_dispatcher(&bot).await;
    graceful_shutdown(&ctx, stop_tx, queue_bootstrap).await;
    match dispatch_result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            log::error!("fatal dispatcher error: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

/// How often [`periodic_sweep`] runs.
const SWEEP_INTERVAL: Duration = Duration::from_secs(300);

/// Maximum concurrent `edit_message_text` calls during one sweep tick so a
/// large burst of expired prompts does not stall the sweep loop serially.
const SWEEP_EDIT_CONCURRENCY: usize = 8;

async fn edit_expired_prompt(
    ctx: &crate::ctx::AppContext<'_>,
    chat_id: i64,
    prompt_message_id: i64,
    prompt_locale: Option<i18n::Locale>,
) {
    // Rewritten in place, not announced: the sweep is a background timer, and a
    // fresh message would wake the chat up to a full TTL later about a prompt
    // the user already walked away from. The edit drops the buttons too. If the
    // prompt was already deleted this fails with a 400 "message to edit not
    // found" — log and ignore.
    let locale = i18n::resolve_background_locale(ctx, Some(chat_id), prompt_locale).await;
    if let Err(e) = ctx
        .sender
        .edit_message_text(
            ChatId(chat_id),
            MessageId(prompt_message_id as i32),
            send::edit_prompt_expired_text(locale),
            None,
        )
        .await
    {
        let err_text = e.to_string();
        let level = if err_text
            .to_ascii_lowercase()
            .contains("message to edit not found")
        {
            log::Level::Debug
        } else {
            log::Level::Warn
        };
        log::log!(
            level,
            "edit-expiry sweep: failed to edit prompt chat={chat_id} prompt={prompt_message_id}: {}",
            crate::handlers::log_escape(&err_text)
        );
    }
}

/// The background sweep: rewrites the expired edit prompts in place, prunes the
/// link cache, the idle rate-limit buckets and the idle inline-query entries,
/// and reports the queue only when it is not empty.
///
/// Takes the shared [`crate::ctx::AppContext`] — the collaborators as one
/// bundle, production assembling it from the statics and tests from tempdir
/// stores — so a test can drive a tick with a paused clock: a sleeping task
/// nothing drives is how the queue's own sweep kept a missing worker wake-up.
async fn periodic_sweep(ctx: crate::ctx::AppContext<'_>, mut stop: watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tokio::time::sleep(SWEEP_INTERVAL) => {}
        }
        let removed = ctx
            .chat_store
            .prune_expired(ctx.config.edit_message_ttl)
            .await;
        let pruned = ctx.link_cache.prune(ctx.config.link_cache_ttl).await;
        if pruned > 0 {
            log::info!("link cache: pruned {pruned} expired entr(ies)");
        }
        let idle_limiters = ctx.rate_limiters.prune_idle();
        if idle_limiters > 0 {
            log::debug!("rate limiter: dropped {idle_limiters} idle bucket(s)");
        }
        // Entries past Telegram's own inline cache window: a repeat is sent to
        // the bot again anyway, so keeping them would suppress a fetch the user
        // is waiting for (and the map grew one entry per user, forever).
        let idle_inline = ctx.inline_debounce.prune_idle();
        if idle_inline > 0 {
            log::debug!("inline queries: dropped {idle_inline} idle entry(ies)");
        }
        let expired_tokens = ctx.inline_cache_tokens.prune_expired();
        if expired_tokens > 0 {
            log::debug!("inline cache tokens: pruned {expired_tokens} expired token(s)");
        }
        let pruned_done = ctx.task_queue.prune_done().await;
        if pruned_done > 0 {
            log::debug!("queue: pruned {pruned_done} completed tombstone(s)");
        }
        if let Some((busy, log_frames, checkpointed)) = ctx.db.wal_checkpoint().await
            && (log_frames > 0 || checkpointed > 0)
        {
            log::debug!(
                "sqlite wal checkpoint: busy={busy}, log={log_frames}, checkpointed={checkpointed}"
            );
        }
        // Only speaks up when the queue is not empty: a healthy bot has nothing
        // to report, and a periodic "0 pending" line is noise that hides the
        // lines that matter.
        if let Some((pending, oldest_run_after)) = ctx.task_queue.pending_backlog().await {
            let overdue = crate::db::now_f64() - oldest_run_after;
            if overdue >= 0.0 {
                log::info!("queue: {pending} pending task(s), oldest {overdue:.0}s overdue");
            } else {
                log::info!(
                    "queue: {pending} pending task(s), oldest retry in {:.0}s",
                    -overdue
                );
            }
        }
        if !removed.is_empty() {
            let edits: Vec<_> = removed
                .into_iter()
                .map(|(chat_id, prompt_message_id, prompt_locale)| {
                    edit_expired_prompt(&ctx, chat_id, prompt_message_id, prompt_locale)
                })
                .collect();
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                _ = handlers::run_bounded(SWEEP_EDIT_CONCURRENCY, edits) => {}
            }
        }
    }
}

fn build_health_response(
    db_ok: bool,
    workers_running: bool,
    queue_state: &'static str,
) -> (axum::http::StatusCode, String) {
    let healthy = db_ok && workers_running && !matches!(queue_state, "stopped" | "failed");
    let status = if healthy {
        axum::http::StatusCode::OK
    } else {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    };
    let body = serde_json::json!({
        "status": if healthy { "ok" } else { "unhealthy" },
        "db": db_ok,
        "url_workers": workers_running,
        "queue": queue_state,
    })
    .to_string();
    (status, body)
}

async fn health_handler() -> (
    axum::http::StatusCode,
    [(axum::http::header::HeaderName, &'static str); 1],
    String,
) {
    let db_ok = handlers::DB.health_check().await;
    let (workers_running, _) = handlers::URL_WORKERS.status();
    let (status, body) = build_health_response(db_ok, workers_running, queue_state_label());
    (
        status,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_removes_only_our_old_temp_entries() {
        let dir = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(7200);
        let make = |name: &str, aged: bool| {
            let path = dir.path().join(name);
            std::fs::write(&path, b"x").unwrap();
            if aged {
                let file = std::fs::File::options().write(true).open(&path).unwrap();
                file.set_modified(old).unwrap();
            }
            path
        };
        let ours_old = make(&format!("{}photo-old.jpg", x_media::TEMP_FILE_PREFIX), true);
        let ours_fresh = make(
            &format!("{}photo-new.jpg", x_media::TEMP_FILE_PREFIX),
            false,
        );
        let theirs = make("someone-elses-file", true);

        assert_eq!(sweep_temp_dir(dir.path(), Duration::from_secs(3600)), 1);
        assert!(!ours_old.exists(), "an old leftover of ours is removed");
        assert!(ours_fresh.exists(), "a fresh file may belong to a live run");
        assert!(
            theirs.exists(),
            "files without our prefix are never touched"
        );

        // A caller with no age gate also reaches the directory branch (aging a
        // *directory* is not portable, so the gate is what the first half
        // above proves): the fresh dir and file go, the unrelated file stays.
        let leftover_dir = dir
            .path()
            .join(format!("{}ugoira", x_media::TEMP_FILE_PREFIX));
        std::fs::create_dir(&leftover_dir).unwrap();
        std::fs::write(leftover_dir.join("frame.png"), b"x").unwrap();
        assert_eq!(sweep_temp_dir(dir.path(), Duration::ZERO), 2);
        assert!(
            !leftover_dir.exists(),
            "leftover dirs go with their contents"
        );
        assert!(!ours_fresh.exists(), "no age gate: ours, however fresh");
        assert!(theirs.exists());
    }

    /// The sweep's tick: an expired prompt is rewritten in place (buttons
    /// dropped) while a live one is left alone. Driven through the loop's own
    /// timer on a paused clock — the loop is what a hand-called helper would
    /// leave untested, which is how the queue's sweep kept a missing wake-up.
    #[tokio::test(start_paused = true)]
    async fn the_sweep_expires_only_the_prompts_past_their_ttl() {
        use crate::ctx::test_support::{FORWARDED_ID, PROMPT_ID, TestStores, seed_prompt};
        use crate::media_sender::test_support::MockSender;
        use crate::state::EditMessage;

        // The interval is pinned here because no assertion on the edits can see
        // it: a shorter interval produces the same single edit (the record is
        // gone after the first tick), and the paused clock can jump past the
        // boundary while a tick's DB work is in flight.
        assert_eq!(SWEEP_INTERVAL, Duration::from_secs(300));

        let stores = TestStores::new();
        let sender = MockSender::empty();
        let ctx = stores.ctx(&sender);
        // Chat 1 holds an English prompt past its ttl; chat 2 a live one;
        // chat 3 a Chinese prompt past its ttl.
        let stale = crate::db::unix_now() - ctx.config.edit_message_ttl.as_secs() as i64 - 1;
        seed_prompt(&ctx, "", stale).await;
        stores
            .chat_store()
            .insert_edit_message(
                2,
                PROMPT_ID,
                EditMessage {
                    url: "https://x.com/u/status/1".into(),
                    chat_id: 2,
                    forward_message_ids: vec![FORWARDED_ID],
                    template: String::new(),
                    created_at: crate::db::unix_now(),
                    locale: None,
                    ..EditMessage::default()
                },
            )
            .await
            .unwrap();
        stores
            .chat_store()
            .insert_edit_message(
                3,
                PROMPT_ID,
                EditMessage {
                    url: "https://x.com/u/status/3".into(),
                    chat_id: 3,
                    forward_message_ids: vec![FORWARDED_ID],
                    template: String::new(),
                    created_at: stale,
                    locale: Some(i18n::Locale::ZhCn),
                    ..EditMessage::default()
                },
            )
            .await
            .unwrap();

        let (stop_tx, stop_rx) = watch::channel(false);
        let sweep = periodic_sweep(stores.ctx(&sender), stop_rx);
        tokio::pin!(sweep);

        // One second short of the interval: nothing has been touched. The
        // select is what polls the loop (a pinned future nobody awaits never
        // runs), and the paused clock makes this the loop's own timer.
        tokio::select! {
            _ = &mut sweep => unreachable!("the sweep only returns on stop"),
            _ = tokio::time::sleep(SWEEP_INTERVAL - Duration::from_secs(1)) => {}
        }
        assert!(
            sender.edited_texts().is_empty(),
            "the sweep ran before its interval"
        );

        // The second that crosses the interval: the tick fires.
        tokio::select! {
            _ = &mut sweep => unreachable!("the sweep only returns on stop"),
            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
        }

        let mut edited = sender.edited_texts();
        edited.sort_by_key(|(chat_id, prompt_id, _)| (*chat_id, *prompt_id));
        assert_eq!(
            edited,
            vec![
                (
                    1,
                    PROMPT_ID,
                    send::edit_prompt_expired_text(i18n::Locale::En)
                ),
                (
                    3,
                    PROMPT_ID,
                    send::edit_prompt_expired_text(i18n::Locale::ZhCn)
                ),
            ],
            "exactly the expired prompts, rewritten in place in their own locales"
        );
        assert!(
            ctx.chat_store
                .get_edit_message(1, PROMPT_ID)
                .await
                .is_none(),
            "the expired record is gone"
        );
        assert!(
            ctx.chat_store
                .get_edit_message(2, PROMPT_ID)
                .await
                .is_some(),
            "a live prompt keeps its record and its buttons"
        );

        stop_tx.send(true).unwrap();
        sweep.await;
    }

    #[tokio::test(start_paused = true)]
    async fn periodic_sweep_also_prunes_cache_limiters_debounce_and_done_tombstones() {
        use crate::ctx::test_support::{TestStores, cached_photo};
        use crate::media_sender::test_support::MockSender;

        let mut stores = TestStores::new();
        stores.config_mut().link_cache_ttl = Duration::from_secs(60);
        let sender = MockSender::empty();
        let ctx = stores.ctx(&sender);

        // Seed an expired link_cache row, a done task tombstone, an idle chat
        // rate-limit bucket, and an inline debounce state.
        ctx.db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO link_cache (url, payload, created_at) VALUES (?1, ?2, ?3)",
                    rusqlite::params![
                        "twitter:old",
                        serde_json::to_string(&cached_photo()).unwrap(),
                        crate::db::now_f64() - 3600.0
                    ],
                )?;
                conn.execute(
                    "INSERT INTO tasks (id, payload, run_after, attempts, status, locked_until, created_at) \
                     VALUES ('done_1', '{}', 0, 0, 'done', 0, 0)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let _ = ctx.rate_limiters.limiter_for(777);
        assert_eq!(ctx.rate_limiters.bucket_counts().0, 1);

        let (stop_tx, stop_rx) = watch::channel(false);
        let sweep = periodic_sweep(stores.ctx(&sender), stop_rx);
        tokio::pin!(sweep);
        tokio::select! {
            _ = &mut sweep => unreachable!(),
            _ = tokio::time::sleep(SWEEP_INTERVAL + Duration::from_secs(1)) => {}
        }
        stop_tx.send(true).unwrap();
        sweep.await;

        assert_eq!(ctx.db.status_snapshot().await.cache_entries, 0);
        assert_eq!(ctx.rate_limiters.bucket_counts(), (0, 0));
        let done_left: i64 = ctx
            .db
            .with_conn(|conn| {
                conn.query_row("SELECT COUNT(*) FROM tasks WHERE status='done'", [], |r| {
                    r.get(0)
                })
            })
            .await
            .unwrap();
        assert_eq!(done_left, 0);
    }

    #[test]
    fn health_response_reflects_subsystem_states() {
        let (ok_status, ok_body) = build_health_response(true, true, "ready");
        assert_eq!(ok_status, axum::http::StatusCode::OK);
        assert!(ok_body.contains(r#""status":"ok""#), "{ok_body}");
        assert!(ok_body.contains(r#""queue":"ready""#), "{ok_body}");

        // Startup repair must still report healthy so the orchestrator doesn't
        // kill the container while queued local files are re-fetched.
        let (repair_status, repair_body) = build_health_response(true, true, "repairing");
        assert_eq!(repair_status, axum::http::StatusCode::OK);
        assert!(
            repair_body.contains(r#""queue":"repairing""#),
            "{repair_body}"
        );

        let (db_fail, _) = build_health_response(false, true, "ready");
        assert_eq!(db_fail, axum::http::StatusCode::SERVICE_UNAVAILABLE);

        let (worker_fail, _) = build_health_response(true, false, "ready");
        assert_eq!(worker_fail, axum::http::StatusCode::SERVICE_UNAVAILABLE);

        let (stopped, stopped_body) = build_health_response(true, true, "stopped");
        assert_eq!(stopped, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            stopped_body.contains(r#""status":"unhealthy""#),
            "{stopped_body}"
        );

        let (failed, failed_body) = build_health_response(true, true, "failed");
        assert_eq!(failed, axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            failed_body.contains(r#""status":"unhealthy""#),
            "{failed_body}"
        );
        assert!(failed_body.contains(r#""queue":"failed""#), "{failed_body}");
    }

    #[tokio::test]
    async fn await_webhook_server_propagates_errors_and_panics() {
        assert!(
            await_webhook_server(tokio::spawn(async { Ok(()) }))
                .await
                .is_ok()
        );

        let err_handle = tokio::spawn(async {
            Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "in use"))
        });
        assert!(
            await_webhook_server(err_handle)
                .await
                .unwrap_err()
                .contains("webhook server error")
        );

        let panic_handle: tokio::task::JoinHandle<std::io::Result<()>> =
            tokio::spawn(async { panic!("boom") });
        assert!(
            await_webhook_server(panic_handle)
                .await
                .unwrap_err()
                .contains("webhook server task failed")
        );
    }

    #[test]
    fn startup_banner_includes_version_arch_and_optional_git_sha() {
        let with_sha = format_startup_banner(
            "xmedia-bot",
            "1.11.2",
            "d1e0b01",
            "aarch64-apple-darwin",
            "macos",
            "aarch64",
            "debug",
            "1.95.0",
            42,
            8,
        );
        assert_eq!(
            with_sha,
            "starting xmedia-bot v1.11.2 (d1e0b01) target=aarch64-apple-darwin os=macos arch=aarch64 profile=debug rustc=1.95.0 pid=42 cpus=8"
        );

        let without_sha = format_startup_banner(
            "xmedia-bot",
            "1.11.2",
            "",
            "x86_64-unknown-linux-gnu",
            "linux",
            "x86_64",
            "release",
            "1.95.0",
            1,
            4,
        );
        assert_eq!(
            without_sha,
            "starting xmedia-bot v1.11.2 target=x86_64-unknown-linux-gnu os=linux arch=x86_64 profile=release rustc=1.95.0 pid=1 cpus=4"
        );

        let live = startup_banner();
        assert!(live.contains(env!("CARGO_PKG_VERSION")), "{live}");
        assert!(
            live.contains(&format!("os={}", std::env::consts::OS)),
            "{live}"
        );
        assert!(
            live.contains(&format!("arch={}", std::env::consts::ARCH)),
            "{live}"
        );
        assert!(
            live.contains(&format!("target={}", env!("BUILD_TARGET"))),
            "{live}"
        );
    }
}
