//! Startup repair, run before any queue worker exists: a queued retry whose
//! local media (a ugoira MP4, a bsky remux, a downloaded temp file) did not
//! survive the restart can never succeed, because the registry that kept those
//! files alive (`send::KEEP_ALIVE`) is in memory. Those rows are re-fetched
//! from their post instead of dead-lettering the user's link.

use super::log_key;
use super::urls::{
    cached_media_from_payload, cached_snapshot_with_media, drop_keep_alive_bg,
    media_to_payload_with_key, partition_keep_alive_dirs,
};
use crate::ctx::AppContext;
use crate::link_cache::CachedPost;
use crate::send::{self, MediaItemPayload, Task};

// ── Startup repair: queued retries whose local media did not survive ───────

/// A post's fresh media plus the caption and cache snapshot that go with them:
/// what [`refetch`] hands [`apply_refresh`]. Plain data, so the rewrite below
/// can be tested without a network fetch (which cannot be faked here:
/// [`x_media::site::Fetched`] keeps a private field and is not constructible
/// outside its crate).
struct Refetched {
    caption: String,
    items: Vec<MediaItemPayload>,
    cache_data: Option<CachedPost>,
    keep_alive: Vec<std::sync::Arc<tempfile::TempDir>>,
}

/// Whether a queued task should have its post re-fetched, because it still
/// wants a local file (ugoira MP4, a bsky remux, a downloaded temp file) that is
/// gone. Those files live in the system temp dir and the registry that keeps
/// them alive for the retry (`send::KEEP_ALIVE`) is in memory, so a restart
/// takes all of them — a retry that needs one can only dead-letter.
///
/// A partially delivered album is left alone: its remaining batches cannot be
/// reconciled with a fresh media list without risking a second copy of what the
/// user already received.
fn needs_refetch(task: &Task) -> bool {
    if let Task::SendMediaSequence {
        batch_index,
        sent_message_ids,
        ..
    } = task
        && (*batch_index > 0 || !sent_message_ids.is_empty())
    {
        return false;
    }
    task.local_media_paths().iter().any(|path| !path.exists())
}

#[derive(Debug, PartialEq, Eq)]
enum RefreshError {
    NotSendTask,
    OutOfRange { total: usize },
}

/// Rebuilds the task from the fresh media, keeping its delivery envelope (chat,
/// reply, forward/edit settings, notify targets): the retry that was queued must
/// still deliver the same way, whoever asked for it.
///
/// When `delivery.selected_indices` is `Some`, slices `fresh.items` to those
/// 0-based indices (returning `Err(RefreshError::OutOfRange { total })` if none
/// remain in range), retains a full-page-list `cache_data.media` snapshot so
/// `cache_sent_task` merges `file_id`s by index, and adjusts
/// `delivery.page_truncation` to stay consistent with the refetched post.
fn apply_refresh(task: &Task, fresh: &Refetched) -> Result<Task, RefreshError> {
    let mut delivery = task.delivery().ok_or(RefreshError::NotSendTask)?;
    let source_url = task
        .source_url()
        .ok_or(RefreshError::NotSendTask)?
        .to_string();
    if fresh.items.is_empty() {
        return Err(RefreshError::OutOfRange { total: 0 });
    }

    let total = fresh.items.len();
    let (items, cache_data) = match delivery.selected_indices.take() {
        Some(indices) => {
            let mut kept_indices = Vec::with_capacity(indices.len());
            let mut sliced = Vec::with_capacity(indices.len());
            for idx in indices {
                if let Some(item) = fresh.items.get(idx) {
                    kept_indices.push(idx);
                    sliced.push(item.clone());
                }
            }
            if sliced.is_empty() {
                return Err(RefreshError::OutOfRange { total });
            }
            delivery.selected_indices = Some(kept_indices);
            delivery.page_truncation = delivery
                .page_truncation
                .and_then(|_| (sliced.len() < total).then_some((sliced.len(), total)));
            // Partial sends need `cache_data.media` populated with the full
            // post's page slots so `cache_sent_task` merges `file_id`s by index.
            let cache_data = fresh.cache_data.clone().map(|mut post| {
                if post.media.len() != total {
                    post.media = fresh.items.iter().map(cached_media_from_payload).collect();
                }
                post
            });
            (sliced, cache_data)
        }
        None => {
            // Full sends expect an empty-media snapshot (matching
            // `urls::cached_snapshot`) so `cache_sent_task` persists all items.
            let cache_data = fresh.cache_data.clone().map(|mut post| {
                post.media.clear();
                post
            });
            (fresh.items.clone(), cache_data)
        }
    };

    Ok(Task::from_items(
        delivery,
        source_url,
        fresh.caption.clone(),
        items,
        cache_data,
    ))
}

/// Builds [`Refetched`] from a freshly fetched post and the chat's caption
/// format, matching the fresh-fetch pipeline in `handlers/urls.rs`.
fn refetched_from_fetched(fetched: &x_media::site::Fetched, format: &str) -> Option<Refetched> {
    if fetched.media.is_empty() {
        return None;
    }
    let caption = fetched.caption_with(format);
    let key = log_key(&fetched.source_url);
    let items: Vec<MediaItemPayload> = fetched
        .media
        .iter()
        .filter_map(|media| media_to_payload_with_key(media, fetched.sensitive, Some(&key)))
        .collect();
    if items.is_empty() {
        return None;
    }
    let cache_data = Some(cached_snapshot_with_media(fetched, &items));
    Some(Refetched {
        caption,
        items,
        cache_data,
        keep_alive: fetched.keep_alive_dirs(),
    })
}

/// Fetches the post again and maps it into [`Refetched`]: the same mapping the
/// fresh-fetch path uses (per-site caption format from the chat, render fields
/// for the link-cache snapshot), so a repaired task looks like a first send.
/// Shares `IN_FLIGHT_FETCHES` so multiple queued tasks for the same post only
/// trigger one upstream fetch/encode.
async fn refetch(ctx: &AppContext<'_>, chat_id: i64, url: &str) -> Option<Refetched> {
    let key = x_media::site::cache_key(url);
    let outcome = ctx.singleflight.fetch(url, key.as_deref()).await;
    let fetched = match outcome.as_ref() {
        Ok(Some(fetched)) => fetched,
        Ok(None) => return None,
        Err(e) => {
            let err_text = e.to_string();
            let site = key
                .as_deref()
                .and_then(|k| k.split(':').next())
                .unwrap_or("unknown");
            ctx.telemetry.record_fetch_error(site, &err_text);
            log::debug!(
                "startup repair: refetch error for [key={}] chat={chat_id}: {}",
                log_key(url),
                super::log_escape(&err_text)
            );
            return None;
        }
    };
    let chat_data = ctx.chat_store.get(chat_id).await;
    let format = chat_data.format_for(fetched.site_id);
    refetched_from_fetched(fetched, &format)
}

const REPAIR_CONCURRENCY: usize = 4;
const PER_TASK_REPAIR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
const REPAIR_OVERALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Polls up to `concurrency` futures concurrently while preserving borrowed
/// references (such as `&AppContext<'_>`) without requiring `'static`.
pub(crate) async fn run_bounded<T, F>(concurrency: usize, futs: Vec<F>) -> Vec<T>
where
    F: std::future::Future<Output = T>,
{
    let mut results = Vec::with_capacity(futs.len());
    let mut iter = futs.into_iter().map(Box::pin);
    let mut active: Vec<std::pin::Pin<Box<F>>> = iter.by_ref().take(concurrency.max(1)).collect();
    std::future::poll_fn(|cx| {
        let mut idx = 0;
        while idx < active.len() {
            match active[idx].as_mut().poll(cx) {
                std::task::Poll::Ready(res) => {
                    results.push(res);
                    if let Some(next) = iter.next() {
                        active[idx] = next;
                        continue;
                    }
                    active.swap_remove(idx);
                }
                std::task::Poll::Pending => idx += 1,
            }
        }
        if active.is_empty() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    results
}

async fn dead_letter_unrepairable(
    ctx: &AppContext<'_>,
    id: &str,
    task: &Task,
    url: &str,
    out_of_range_total: Option<usize>,
) -> Result<bool, rusqlite::Error> {
    let (notify_chat_id, notify_message_id) = task.notify_target();
    if let Err(e) = ctx.task_queue.delete_row(id).await {
        log::error!("startup repair: queue row {id} delete failed: {e}");
        return Err(e);
    }
    let locale = crate::i18n::resolve_background_locale(ctx, notify_chat_id, task.locale()).await;
    let message = match out_of_range_total {
        Some(total) if total > 0 => crate::tr!(locale, "pages.out_of_range", total = total),
        _ => crate::tr!(locale, "send.repair_lost_media", key = log_key(url)),
    };
    send::notify_failure(ctx.sender, notify_chat_id, notify_message_id, &message).await;
    Ok(false)
}

async fn repair_one_with<F, Fut>(
    ctx: &AppContext<'_>,
    id: String,
    task: Task,
    refetch_fn: F,
) -> Result<bool, rusqlite::Error>
where
    F: FnOnce(i64, String) -> Fut,
    Fut: std::future::Future<Output = Option<Refetched>>,
{
    let (Some(url), Some(chat_id)) = (task.source_url().map(str::to_string), task.chat_id()) else {
        return Ok(false);
    };
    let refetched =
        match tokio::time::timeout(PER_TASK_REPAIR_TIMEOUT, refetch_fn(chat_id, url.clone())).await
        {
            Ok(res) => res,
            Err(_) => {
                log::warn!(
                    "startup repair: refetch timed out after {}s for [key={}] chat={chat_id}",
                    PER_TASK_REPAIR_TIMEOUT.as_secs(),
                    log_key(&url)
                );
                None
            }
        };
    match refetched {
        Some(fresh) => {
            let updated = match apply_refresh(&task, &fresh) {
                Ok(updated) => updated,
                Err(RefreshError::NotSendTask) => {
                    drop_keep_alive_bg(fresh.keep_alive);
                    return Ok(false);
                }
                Err(RefreshError::OutOfRange { total }) => {
                    drop_keep_alive_bg(fresh.keep_alive);
                    log::warn!(
                        "startup repair: [key={}] for chat={chat_id} selected pages are out of range of refetched post ({total} item(s))",
                        log_key(&url)
                    );
                    return dead_letter_unrepairable(ctx, &id, &task, &url, Some(total)).await;
                }
            };
            let local_paths = updated.local_media_paths();
            let (referenced, unused) = partition_keep_alive_dirs(fresh.keep_alive, &local_paths);
            drop_keep_alive_bg(unused);
            let had_keep_alive = !referenced.is_empty();
            if had_keep_alive {
                // Register before awaiting `replace_payload` so overall-timeout
                // cancellation cannot delete temp dirs already committed to DB.
                ctx.keep_alive.extend(referenced);
            }
            let updated_json = serde_json::to_value(&updated).expect("task serializes");
            match ctx.task_queue.replace_payload(&id, &updated_json).await {
                Ok(true) => {
                    log::info!(
                        "startup repair: re-fetched [key={}] for chat={chat_id}",
                        log_key(&url)
                    );
                    Ok(true)
                }
                Ok(false) => {
                    if had_keep_alive {
                        ctx.keep_alive.release(&updated).await;
                    }
                    log::warn!("startup repair: queue row {id} disappeared before rewrite");
                    Ok(false)
                }
                Err(e) => {
                    if had_keep_alive {
                        ctx.keep_alive.release(&updated).await;
                    }
                    log::error!("startup repair: queue row {id} rewrite failed: {e}");
                    Err(e)
                }
            }
        }
        None => {
            log::warn!(
                "startup repair: [key={}] for chat={chat_id} needed a re-fetch and none was possible",
                log_key(&url)
            );
            dead_letter_unrepairable(ctx, &id, &task, &url, None).await
        }
    }
}

async fn repair_one(ctx: &AppContext<'_>, id: String, task: Task) -> Result<bool, rusqlite::Error> {
    repair_one_with(ctx, id, task, |chat_id, url| async move {
        refetch(ctx, chat_id, &url).await
    })
    .await
}

/// Re-fetches every queued task whose local media did not survive the restart,
/// up to [`REPAIR_CONCURRENCY`] in parallel under [`REPAIR_OVERALL_TIMEOUT`].
/// This runs before queue workers start so repaired payloads are ready before
/// any task is leased.
pub(crate) async fn repair_lost_local_media(
    ctx: &AppContext<'_>,
) -> Result<usize, rusqlite::Error> {
    let rows = ctx.task_queue.runnable_rows().await?;
    // `needs_refetch` checks `Path::exists()` on disk; filter all rows off the
    // async worker thread in one blocking batch.
    let repairable = tokio::task::spawn_blocking(move || {
        let mut out = Vec::new();
        for (id, payload) in rows {
            let Ok(task) = serde_json::from_str::<Task>(&payload) else {
                continue;
            };
            if needs_refetch(&task) {
                out.push((id, task));
            }
        }
        out
    })
    .await
    .unwrap_or_default();
    if repairable.is_empty() {
        return Ok(0);
    }
    let total_jobs = repairable.len();
    let jobs: Vec<_> = repairable
        .into_iter()
        .map(|(id, task)| repair_one(ctx, id, task))
        .collect();
    let Ok(outcomes) = tokio::time::timeout(
        REPAIR_OVERALL_TIMEOUT,
        run_bounded(REPAIR_CONCURRENCY, jobs),
    )
    .await
    else {
        log::warn!(
            "startup repair exceeded overall {}s timeout across {total_jobs} task(s); starting queue workers",
            REPAIR_OVERALL_TIMEOUT.as_secs()
        );
        return Ok(0);
    };
    let mut repaired = 0;
    let mut failed = 0;
    for outcome in outcomes {
        match outcome {
            Ok(true) => repaired += 1,
            Ok(false) => {}
            Err(e) => {
                failed += 1;
                log::warn!("startup repair: per-row DB error (continuing): {e}");
            }
        }
    }
    if failed > 0 {
        log::warn!(
            "startup repair finished with {repaired} repaired and {failed} per-row DB error(s)"
        );
    }
    Ok(repaired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_support::{TestStores, photo_item};
    use crate::media_sender::test_support::{MockSender, Outcome};
    use crate::send::{MediaRef, SendMeta};

    fn queued_task(media: &str, batch_index: usize, sent: Vec<i64>) -> Task {
        Task::SendMediaSequence {
            meta: SendMeta {
                chat_id: 1,
                reply_to_message_id: 2,
                caption: "cap".into(),
                source_url: "https://x.com/u/status/1".into(),
                edit_before_forward: true,
                forward_channel_id: Some(2),
                notify_chat_id: Some(1),
                notify_message_id: Some(2),
                cache_data: None,
                locale: None,
                ..SendMeta::default()
            },
            media_batches: vec![vec![photo_item(media, false, false)]],
            batch_index,
            sent_message_ids: sent,
            sent_items: vec![],
        }
    }

    #[test]
    fn only_tasks_missing_a_local_file_need_a_refetch() {
        // A URL send needs nothing.
        assert!(!needs_refetch(&queued_task("https://cdn/1.jpg", 0, vec![])));
        // A local path that is still there (a survived temp file) needs nothing.
        let dir = tempfile::tempdir().unwrap();
        let alive = dir.path().join("ugoira.mp4");
        std::fs::write(&alive, b"x").unwrap();
        assert!(!needs_refetch(&queued_task(
            alive.to_str().unwrap(),
            0,
            vec![]
        )));
        // A local path the restart took away does.
        assert!(needs_refetch(&queued_task(
            "/nonexistent-ugoira.mp4",
            0,
            vec![]
        )));
        // A partially delivered album is left to its own retry path.
        assert!(!needs_refetch(&queued_task(
            "/nonexistent-ugoira.mp4",
            1,
            vec![7]
        )));
        assert!(!needs_refetch(&queued_task(
            "/nonexistent-ugoira.mp4",
            0,
            vec![7]
        )));
        // A channel copy holds no media.
        assert!(!needs_refetch(&Task::ForwardMessages {
            from_chat_id: 1,
            to_chat_id: 2,
            thread_id: None,
            disable_notification: false,
            message_ids: vec![3],
            forward_offset: 0,
            originals_after: None,
            source_url: None,
            notify_chat_id: None,
            notify_message_id: None,
            locale: None,
        }));
    }

    #[test]
    fn apply_refresh_keeps_the_delivery_envelope() {
        let task = queued_task("/nonexistent-ugoira.mp4", 0, vec![]);
        let fresh = Refetched {
            caption: "fresh caption".into(),
            items: vec![photo_item("https://cdn/fresh.jpg", true, false)],
            cache_data: None,
            keep_alive: Vec::new(),
        };
        match apply_refresh(&task, &fresh).expect("a repairable task") {
            Task::SendMediaSequence {
                meta,
                media_batches,
                batch_index,
                sent_message_ids,
                ..
            } => {
                // Same delivery: chat, reply, forward/edit settings, notify.
                assert_eq!((meta.chat_id, meta.reply_to_message_id), (1, 2));
                assert!(meta.edit_before_forward);
                assert_eq!(meta.forward_channel_id, Some(2));
                assert_eq!(
                    (meta.notify_chat_id, meta.notify_message_id),
                    (Some(1), Some(2))
                );
                assert_eq!(meta.source_url, "https://x.com/u/status/1");
                // Fresh media, and nothing of it counted as sent yet.
                assert_eq!(meta.caption, "fresh caption");
                assert!(
                    matches!(
                        media_batches[0][0].media_ref(),
                        MediaRef::Source(media) if media == "https://cdn/fresh.jpg"
                    ),
                    "fresh media must replace the lost local file"
                );
                assert!(matches!(
                    media_batches[0][0],
                    MediaItemPayload::Photo {
                        has_spoiler: true,
                        ..
                    }
                ));
                assert_eq!((batch_index, sent_message_ids.len()), (0, 0));
            }
            other => panic!("expected a media sequence, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_queue_scan_error_is_reported_to_the_startup_caller() {
        let stores = TestStores::new();
        let sender = MockSender::empty();
        let ctx = stores.ctx(&sender);
        let raw = rusqlite::Connection::open(stores.db_path()).unwrap();
        raw.execute_batch("DROP TABLE tasks").unwrap();

        assert!(repair_lost_local_media(&ctx).await.is_err());
    }

    async fn enqueue_lost_task(
        stores: &TestStores,
        media: &str,
        source_url: &str,
        locale: Option<crate::i18n::Locale>,
    ) {
        let mut task = queued_task(media, 0, vec![]);
        if let Task::SendMediaSequence { meta, .. } = &mut task {
            meta.source_url = source_url.into();
            meta.locale = locale;
        }
        stores
            .task_queue()
            .enqueue(serde_json::to_value(&task).unwrap(), crate::db::now_f64())
            .await
            .unwrap();
    }

    /// The whole repair against a real post: a queued row whose media is a local
    /// file the restart took away is re-fetched from its `source_url` and
    /// rewritten in place, so the retry can still deliver it.
    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to public.api.bsky.app"]
    async fn live_repair_refetches_a_lost_local_media_row() {
        let stores = TestStores::new();
        // An empty script: the repair must not need to tell the user anything.
        let sender = MockSender::empty();
        let ctx = stores.ctx(&sender);
        enqueue_lost_task(
            &stores,
            "/nonexistent-ugoira.mp4",
            "https://bsky.app/profile/fu-futa.bsky.social/post/3laoveufjv224",
            None,
        )
        .await;

        assert_eq!(repair_lost_local_media(&ctx).await, Ok(1));

        let updated: Task = serde_json::from_value(stores.queued_payload().await).unwrap();
        match updated {
            Task::SendMediaSequence {
                meta,
                media_batches,
                batch_index,
                sent_message_ids,
                ..
            } => {
                let media: Vec<&str> = media_batches
                    .iter()
                    .flatten()
                    .map(|item| match item.media_ref() {
                        MediaRef::Source(media) | MediaRef::FileId(media) => media.as_str(),
                    })
                    .collect();
                assert!(!media.is_empty(), "the fresh fetch yielded no media");
                assert!(
                    media.iter().all(|m| m.starts_with("http")),
                    "the retry must be uploadable from URLs again: {media:?}"
                );
                assert_eq!((batch_index, sent_message_ids.len()), (0, 0));
                assert!(!meta.caption.is_empty());
            }
            other => panic!("expected a repaired media sequence, got {other:?}"),
        }
        // The post was re-read, not re-delivered: nothing was sent.
        assert!(sender.calls().is_empty(), "{:?}", sender.calls());
    }

    #[tokio::test]
    async fn unrepairable_task_is_deleted_and_notified_in_captured_locale() {
        for (locale, expected_substr) in [
            (None, "Please send the link again"),
            (Some(crate::i18n::Locale::ZhCn), "请重新发送链接"),
        ] {
            let stores = TestStores::new();
            let sender = MockSender::ok(vec![Outcome::MessageOk]);
            let ctx = stores.ctx(&sender);
            enqueue_lost_task(
                &stores,
                "/nonexistent-ugoira.mp4",
                "https://example.invalid/post/1",
                locale,
            )
            .await;

            assert_eq!(repair_lost_local_media(&ctx).await, Ok(0));
            assert_eq!(sender.messages().len(), 1);
            assert!(
                sender.messages()[0].contains(expected_substr),
                "locale={locale:?}: got {:?}",
                sender.messages()
            );
            assert!(
                stores
                    .task_queue()
                    .runnable_rows()
                    .await
                    .unwrap()
                    .is_empty(),
                "unrepairable row must be removed from queue after notifying user"
            );
        }
    }

    #[tokio::test]
    async fn bounded_repair_processes_multiple_unrepairable_tasks_concurrently() {
        let stores = TestStores::new();
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let ctx = stores.ctx(&sender);
        for i in 1..=6 {
            enqueue_lost_task(
                &stores,
                &format!("/nonexistent-{i}.mp4"),
                &format!("https://example.invalid/post/{i}"),
                None,
            )
            .await;
        }

        assert_eq!(repair_lost_local_media(&ctx).await, Ok(0));
        assert_eq!(sender.messages().len(), 6);
        assert!(
            stores
                .task_queue()
                .runnable_rows()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_bounded_runs_concurrently_up_to_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let futs: Vec<_> = (0..6usize)
            .map(|i| {
                let active = &active;
                let peak = &peak;
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    i
                }
            })
            .collect();

        let started = tokio::time::Instant::now();
        let mut results = run_bounded(3, futs).await;
        results.sort_unstable();
        assert_eq!(results, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(peak.load(Ordering::SeqCst), 3);
        // 6 items of 50ms at concurrency 3 finish in ~100ms, not 300ms serial.
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(100));
    }

    #[tokio::test(start_paused = true)]
    async fn repair_covers_send_animation_malformed_rows_rewrite_missing_and_timeout() {
        // 1. SendAnimation needs_refetch & apply_refresh.
        let anim_task = Task::SendAnimation {
            meta: SendMeta {
                chat_id: 1,
                reply_to_message_id: 2,
                caption: "old".into(),
                source_url: "https://x.com/u/status/1".into(),
                edit_before_forward: false,
                forward_channel_id: Some(9),
                notify_chat_id: Some(1),
                notify_message_id: Some(2),
                cache_data: None,
                locale: None,
                ..SendMeta::default()
            },
            animation: MediaItemPayload::Animation {
                media: MediaRef::Source("/missing-anim.mp4".into()),
                has_spoiler: false,
            },
        };
        assert!(needs_refetch(&anim_task));
        let fresh_anim = Refetched {
            caption: "new anim".into(),
            items: vec![MediaItemPayload::Animation {
                media: MediaRef::Source("https://cdn/fresh.mp4".into()),
                has_spoiler: true,
            }],
            cache_data: None,
            keep_alive: vec![],
        };
        assert!(matches!(
            apply_refresh(&anim_task, &fresh_anim),
            Ok(Task::SendAnimation {
                meta,
                animation: MediaItemPayload::Animation {
                    media: MediaRef::Source(url),
                    has_spoiler: true,
                },
            }) if meta.caption == "new anim" && url == "https://cdn/fresh.mp4"
        ));

        // 2. Malformed JSON row in queue is skipped cleanly.
        let stores = TestStores::new();
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let ctx = stores.ctx(&sender);
        ctx.db
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO tasks (id, payload, run_after, attempts, status, locked_until, created_at) \
                     VALUES ('bad_json', '{not-valid', 0, 0, 'pending', 0, 0)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(repair_lost_local_media(&ctx).await, Ok(0));

        // 3. repair_one_with: successful rewrite stores payload and registers keep_alive.
        enqueue_lost_task(&stores, "/missing.mp4", "https://x.com/u/status/1", None).await;
        let rows = stores.task_queue().runnable_rows().await.unwrap();
        let (row_id, row_payload) = rows.into_iter().find(|(id, _)| id != "bad_json").unwrap();
        let task: Task = serde_json::from_str(&row_payload).unwrap();
        let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
        let dir_path = dir.path().to_path_buf();
        let local_file = dir.path().join("ok.mp4");
        std::fs::write(&local_file, b"mp4").unwrap();
        let local_str = local_file.to_str().unwrap().to_string();
        let repaired = repair_one_with(&ctx, row_id.clone(), task.clone(), |_, _| async move {
            Some(Refetched {
                caption: "repaired".into(),
                items: vec![MediaItemPayload::Video {
                    media: MediaRef::Source(local_str),
                    has_spoiler: false,
                    thumbnail: None,
                    fallback_url: None,
                }],
                cache_data: None,
                keep_alive: vec![dir],
            })
        })
        .await
        .unwrap();
        assert!(repaired);
        assert_eq!(ctx.keep_alive.count_path(&dir_path), 1);

        // 4. Missing row on rewrite returns Ok(false).
        let vanished = repair_one_with(&ctx, "no_such_row".into(), task.clone(), |_, _| async {
            Some(Refetched {
                caption: "repaired".into(),
                items: vec![photo_item("https://cdn/ok.jpg", false, false)],
                cache_data: None,
                keep_alive: vec![],
            })
        })
        .await
        .unwrap();
        assert!(!vanished);

        // 5. Timeout deletes the row and notifies the chat.
        let timed_out = repair_one_with(&ctx, row_id, task.clone(), |_, _| async {
            tokio::time::sleep(PER_TASK_REPAIR_TIMEOUT + std::time::Duration::from_secs(1)).await;
            None
        })
        .await
        .unwrap();
        assert!(!timed_out);
        assert_eq!(sender.messages().len(), 1);

        // 6. DB error during replace_payload propagates Err and releases keep_alive.
        enqueue_lost_task(&stores, "/missing2.mp4", "https://x.com/u/status/2", None).await;
        let err_id = stores
            .task_queue()
            .runnable_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, _)| id != "bad_json")
            .unwrap()
            .0;
        ctx.db
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER block_repair_update BEFORE UPDATE ON tasks \
                     BEGIN SELECT RAISE(ABORT, 'disk error'); END;",
                )
            })
            .await
            .unwrap();
        let err_dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
        let err_dir_path = err_dir.path().to_path_buf();
        let err_local = err_dir.path().join("err.mp4");
        std::fs::write(&err_local, b"mp4").unwrap();
        let err_local_str = err_local.to_str().unwrap().to_string();
        let res = repair_one_with(&ctx, err_id, task, |_, _| async move {
            Some(Refetched {
                caption: "repaired".into(),
                items: vec![MediaItemPayload::Video {
                    media: MediaRef::Source(err_local_str),
                    has_spoiler: false,
                    thumbnail: None,
                    fallback_url: None,
                }],
                cache_data: None,
                keep_alive: vec![err_dir],
            })
        })
        .await;
        assert!(res.is_err());
        assert_eq!(ctx.keep_alive.count_path(&err_dir_path), 0);
    }

    #[tokio::test]
    async fn repair_preserves_partial_page_selection_cache_snapshot_and_tempdir_scoping() {
        use std::sync::Arc;
        use x_media::media::{Media, MediaSource};

        let dir_selected = Arc::new(tempfile::tempdir().unwrap());
        let selected_path = dir_selected.path().join("page0.mp4");
        std::fs::write(&selected_path, b"mp4-0").unwrap();
        let selected_dir_path = dir_selected.path().to_path_buf();

        let dir_excluded = Arc::new(tempfile::tempdir().unwrap());
        let excluded_path = dir_excluded.path().join("page1.mp4");
        std::fs::write(&excluded_path, b"mp4-1").unwrap();
        let excluded_dir_path = dir_excluded.path().to_path_buf();

        let fetched = x_media::site::Fetched::from_meta(
            "misskey",
            "https://misskey.io/notes/partial1".into(),
            "repaired cap".into(),
            x_media::site::PostMeta::default(),
            vec![
                Media::Video {
                    source: MediaSource::local(selected_path.clone(), Arc::clone(&dir_selected)),
                    thumbnail_url: None,
                    fallback_url: None,
                },
                Media::Video {
                    source: MediaSource::local(excluded_path, Arc::clone(&dir_excluded)),
                    thumbnail_url: None,
                    fallback_url: None,
                },
                Media::Illustration {
                    source: MediaSource::remote("https://cdn.example/page2.jpg"),
                    thumbnail_url: None,
                    fallback_url: None,
                },
                Media::Illustration {
                    source: MediaSource::remote("https://cdn.example/page3.jpg"),
                    thumbnail_url: None,
                    fallback_url: None,
                },
            ],
            false,
        );

        let mut partial_task = queued_task("/missing-page0.mp4", 0, vec![]);
        if let Task::SendMediaSequence { meta, .. } = &mut partial_task {
            meta.source_url = "https://misskey.io/notes/partial1".into();
            meta.selected_indices = Some(vec![0, 2]);
            meta.page_truncation = Some((2, 4));
        }

        let stores = TestStores::new();
        let sender = MockSender::empty();
        let ctx = stores.ctx(&sender);
        stores
            .task_queue()
            .enqueue(
                serde_json::to_value(&partial_task).unwrap(),
                crate::db::now_f64(),
            )
            .await
            .unwrap();
        let row_id = stores
            .task_queue()
            .runnable_rows()
            .await
            .unwrap()
            .remove(0)
            .0;

        let fresh = refetched_from_fetched(&fetched, "").expect("refetched");
        let repaired = repair_one_with(
            &ctx,
            row_id,
            partial_task,
            |_, _| async move { Some(fresh) },
        )
        .await
        .unwrap();
        assert!(repaired);

        // Only the selected page 0 TempDir is retained; page 1's excluded dir is not.
        assert_eq!(ctx.keep_alive.count_path(&selected_dir_path), 1);
        assert_eq!(ctx.keep_alive.count_path(&excluded_dir_path), 0);

        let updated: Task = serde_json::from_value(stores.queued_payload().await).unwrap();
        match updated {
            Task::SendMediaSequence {
                meta,
                media_batches,
                ..
            } => {
                // Only pages 0 (local video) and 2 (remote photo) survived, ordered
                // photos-first -> [page2 (idx 2), page0 (idx 0)].
                let flat: Vec<&MediaItemPayload> = media_batches.iter().flatten().collect();
                assert_eq!(flat.len(), 2);
                assert_eq!(meta.selected_indices, Some(vec![2, 0]));
                assert_eq!(meta.page_truncation, Some((2, 4)));
                assert!(matches!(
                    flat[0].media_ref(),
                    MediaRef::Source(u) if u == "https://cdn.example/page2.jpg"
                ));
                assert!(matches!(
                    flat[1].media_ref(),
                    MediaRef::Source(p) if p == selected_path.to_str().unwrap()
                ));

                // `cache_data.media` holds all 4 page slots so delivery merges
                // file_ids back into LinkCache by original index.
                let cache = meta
                    .cache_data
                    .expect("partial repair must keep cache_data");
                assert_eq!(cache.media.len(), 4);
                assert_eq!(cache.media[0].url, "");
                assert_eq!(cache.media[1].url, "");
                assert_eq!(cache.media[2].url, "https://cdn.example/page2.jpg");
                assert_eq!(cache.media[3].url, "https://cdn.example/page3.jpg");
            }
            other => panic!("expected SendMediaSequence, got {other:?}"),
        }

        // If the refetched post shrank so `shown == total`, stale truncation is cleared.
        let mut trunc_task = queued_task("/missing.mp4", 0, vec![]);
        if let Task::SendMediaSequence { meta, .. } = &mut trunc_task {
            meta.selected_indices = Some(vec![0, 1]);
            meta.page_truncation = Some((2, 5));
        }
        let shrank_fresh = Refetched {
            caption: "shrank".into(),
            items: vec![
                photo_item("https://cdn.example/0.jpg", false, false),
                photo_item("https://cdn.example/1.jpg", false, false),
            ],
            cache_data: None,
            keep_alive: vec![],
        };
        match apply_refresh(&trunc_task, &shrank_fresh).unwrap() {
            Task::SendMediaSequence { meta, .. } => {
                assert_eq!(meta.selected_indices, Some(vec![0, 1]));
                assert_eq!(
                    meta.page_truncation, None,
                    "truncation notice must clear when all remaining pages are sent"
                );
            }
            other => panic!("expected SendMediaSequence, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn repair_dead_letters_cleanly_when_selected_indices_are_out_of_range() {
        let stores = TestStores::new();
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let ctx = stores.ctx(&sender);

        let mut oob_task = queued_task("/missing-page5.mp4", 0, vec![]);
        if let Task::SendMediaSequence { meta, .. } = &mut oob_task {
            meta.source_url = "https://x.com/u/status/999".into();
            meta.selected_indices = Some(vec![4, 5]);
        }
        stores
            .task_queue()
            .enqueue(
                serde_json::to_value(&oob_task).unwrap(),
                crate::db::now_f64(),
            )
            .await
            .unwrap();
        let row_id = stores
            .task_queue()
            .runnable_rows()
            .await
            .unwrap()
            .remove(0)
            .0;

        let dir = std::sync::Arc::new(tempfile::tempdir().unwrap());
        let dir_path = dir.path().to_path_buf();
        let repaired = repair_one_with(&ctx, row_id, oob_task, |_, _| async move {
            Some(Refetched {
                caption: "shorter post".into(),
                items: vec![
                    photo_item("https://cdn.example/0.jpg", false, false),
                    photo_item("https://cdn.example/1.jpg", false, false),
                ],
                cache_data: None,
                keep_alive: vec![dir],
            })
        })
        .await
        .unwrap();

        assert!(!repaired);
        assert_eq!(
            ctx.keep_alive.count_path(&dir_path),
            0,
            "temp dirs must not leak when selected pages are out of range"
        );
        assert!(
            stores
                .task_queue()
                .runnable_rows()
                .await
                .unwrap()
                .is_empty(),
            "out-of-range row must be deleted from the queue"
        );
        assert_eq!(sender.messages().len(), 1);
        assert!(
            sender.messages()[0].contains("2 page"),
            "user must be notified about out-of-range pages: {:?}",
            sender.messages()
        );
    }

    #[tokio::test]
    async fn per_row_db_error_does_not_abort_remaining_repair_rows() {
        let stores = TestStores::new();
        let sender = MockSender::ok(vec![Outcome::MessageOk]);
        let ctx = stores.ctx(&sender);

        enqueue_lost_task(
            &stores,
            "/nonexistent-1.mp4",
            "https://example.invalid/post/1",
            None,
        )
        .await;
        enqueue_lost_task(
            &stores,
            "/nonexistent-2.mp4",
            "https://example.invalid/post/2",
            None,
        )
        .await;

        let rows = stores.task_queue().runnable_rows().await.unwrap();
        assert_eq!(rows.len(), 2);
        let blocked_id = rows[0].0.clone();
        let surviving_id = rows[1].0.clone();

        // Fail DELETE only for the first row; the second row must still finish
        // and `repair_lost_local_media` must return Ok so queue workers start.
        ctx.db
            .with_conn({
                let blocked_id = blocked_id.clone();
                move |conn| {
                    let sql = format!(
                        "CREATE TRIGGER block_one_delete BEFORE DELETE ON tasks \
                         WHEN OLD.id = '{blocked_id}' \
                         BEGIN SELECT RAISE(ABORT, 'simulated row error'); END;"
                    );
                    conn.execute_batch(&sql)
                }
            })
            .await
            .unwrap();

        assert_eq!(repair_lost_local_media(&ctx).await, Ok(0));
        assert_eq!(sender.messages().len(), 1);
        let remaining: Vec<String> = stores
            .task_queue()
            .runnable_rows()
            .await
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(remaining, vec![blocked_id]);
        assert!(!remaining.contains(&surviving_id));
    }
}
