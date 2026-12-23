//! Chat-action keep-alive wrapper for the per-URL media pipeline.
//!
//! Telegram drops a typing/uploading indicator after ~5s, while a fetch
//! (ugoira encode, HLS remux) plus a download-and-reupload fallback routinely
//! takes longer. Fast link-cache hits finish within [`ACTION_INITIAL_DELAY`]
//! and emit no indicator at all.

use crate::media_sender::MediaSender;
use crate::send::MediaItemPayload;
use std::future::Future;
use std::time::Duration;
use teloxide::RequestError;
use teloxide::types::{ChatAction, ChatId};

/// Grace period before emitting the first `send_chat_action`: fast link-cache
/// hits finish within this window and skip the redundant API call + rate-limit
/// token; slower fetches/uploads also benefit because `hint` may already have
/// flipped from `Typing` to `UploadPhoto`/`UploadVideo`.
const ACTION_INITIAL_DELAY: Duration = Duration::from_millis(350);

/// How often the chat-action indicator is refreshed while a pipeline runs.
/// Telegram's indicator lasts ~5s; refreshing slightly inside that keeps it
/// on-screen continuously.
const ACTION_REFRESH: Duration = Duration::from_secs(4);

/// What the chat action should say. Unknown before the fetch, so the pipeline
/// starts with `Typing` and switches as soon as the media types are known.
#[derive(Clone, Copy)]
pub(super) enum ActionHint {
    Typing,
    Photo,
    Video,
}

impl ActionHint {
    /// Photos make Telegram label the send "sending photo"; video/animation
    /// only payloads get "sending video". A mixed post takes the photo label
    /// (the group's first item is always a photo, see `photos_first`).
    pub(super) fn for_items(items: &[MediaItemPayload]) -> Self {
        if items
            .iter()
            .any(|item| matches!(item, MediaItemPayload::Photo { .. }))
        {
            Self::Photo
        } else {
            Self::Video
        }
    }

    fn action(self) -> ChatAction {
        match self {
            Self::Typing => ChatAction::Typing,
            Self::Photo => ChatAction::UploadPhoto,
            Self::Video => ChatAction::UploadVideo,
        }
    }
}

/// Runs `pipeline` while keeping the chat's action indicator alive.
pub(super) async fn run_with_chat_action<F: Future<Output = ()>>(
    sender: &dyn MediaSender,
    chat_id: i64,
    hint: &parking_lot::Mutex<ActionHint>,
    pipeline: F,
) {
    let warn = |e: RequestError| {
        // Cosmetic indicator: a failure degrades the experience, it does not
        // break the send (a group where the bot cannot send actions).
        log::warn!(
            "send_chat_action failed chat={chat_id}: {}",
            super::log_escape(&e.to_string())
        );
    };
    let mut action = None;
    let timer = tokio::time::sleep(ACTION_INITIAL_DELAY);
    tokio::pin!(timer);
    tokio::pin!(pipeline);
    loop {
        tokio::select! {
            // `biased` fixes the order below: a finished pipeline returns
            // immediately without arming or emitting a stray action, then any
            // in-flight action finishes before the next tick fires.
            biased;
            () = &mut pipeline => return,
            // `select!` evaluates every branch's future expression eagerly, so
            // the `None` case is an inert block: the guard is what keeps it
            // from being polled (and from unwrapping a `None`).
            result = async { action.as_mut().unwrap().await }, if action.is_some() => {
                action = None;
                if let Err(e) = result {
                    warn(e);
                }
            }
            () = &mut timer => {
                timer
                    .as_mut()
                    .reset(tokio::time::Instant::now() + ACTION_REFRESH);
                // One action in flight at a time: re-arming while the previous
                // send is still unanswered would drop it mid-request.
                // The guard is released before the await: a parking_lot guard
                // held across it makes the future !Send.
                if action.is_none() {
                    action = Some(sender.send_chat_action(ChatId(chat_id), hint.lock().action()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::test_support::photo_item;
    use crate::media_sender::test_support::MockSender;
    use crate::send::MediaRef;

    #[test]
    fn action_hint_follows_the_media_kind() {
        use MediaItemPayload::{Animation, Video};

        let photo = || photo_item("https://p/1.jpg", false, false);
        let video = || Video {
            media: MediaRef::Source("https://v/1.mp4".into()),
            has_spoiler: false,
            thumbnail: None,
            fallback_url: None,
        };

        assert!(matches!(ActionHint::Typing.action(), ChatAction::Typing));
        assert!(matches!(
            ActionHint::for_items(&[photo()]).action(),
            ChatAction::UploadPhoto
        ));
        assert!(matches!(
            ActionHint::for_items(&[
                video(),
                Animation {
                    media: MediaRef::Source("https://v/2.mp4".into()),
                    has_spoiler: false,
                }
            ])
            .action(),
            ChatAction::UploadVideo
        ));
        assert!(matches!(
            ActionHint::for_items(&[video(), photo()]).action(),
            ChatAction::UploadPhoto
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_pipeline_keeps_the_chat_action_alive() {
        let sender = MockSender::empty();
        let hint = parking_lot::Mutex::new(ActionHint::Typing);
        let pipeline = async { tokio::time::sleep(ACTION_REFRESH * 3).await };

        run_with_chat_action(&sender, 1, &hint, pipeline).await;

        let actions = sender
            .calls()
            .iter()
            .filter(|call| **call == "send_chat_action")
            .count();
        assert_eq!(actions, 3, "expected the initial action plus two refreshes");
    }

    #[tokio::test(start_paused = true)]
    async fn fast_pipeline_skips_chat_action_and_slow_pipeline_sends_after_delay() {
        let fast_sender = MockSender::empty();
        let hint = parking_lot::Mutex::new(ActionHint::Typing);
        run_with_chat_action(&fast_sender, 1, &hint, async {
            tokio::time::sleep(ACTION_INITIAL_DELAY - Duration::from_millis(1)).await;
        })
        .await;
        assert!(
            fast_sender.calls().is_empty(),
            "a fast pipeline must not spend a send_chat_action request"
        );

        let slow_sender = MockSender::empty();
        run_with_chat_action(&slow_sender, 1, &hint, async {
            tokio::time::sleep(ACTION_INITIAL_DELAY + Duration::from_millis(50)).await;
        })
        .await;
        assert_eq!(
            slow_sender.calls(),
            vec!["send_chat_action"],
            "a pipeline lasting past ACTION_INITIAL_DELAY must emit the initial indicator"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn chat_action_tracks_hint_transitions_tolerates_errors_and_avoids_overlap() {
        // 1. Mid-pipeline hint flip Typing -> Photo -> Video updates emitted actions.
        let sender = MockSender::empty();
        let hint = parking_lot::Mutex::new(ActionHint::Typing);
        run_with_chat_action(&sender, 1, &hint, async {
            tokio::time::sleep(ACTION_INITIAL_DELAY + Duration::from_millis(50)).await;
            *hint.lock() = ActionHint::Photo;
            tokio::time::sleep(ACTION_REFRESH).await;
            *hint.lock() = ActionHint::Video;
            tokio::time::sleep(ACTION_REFRESH).await;
        })
        .await;
        assert_eq!(
            sender.chat_actions(),
            vec![
                ChatAction::Typing,
                ChatAction::UploadPhoto,
                ChatAction::UploadVideo,
            ]
        );

        // 2. Failing send_chat_action does not abort the pipeline or stop future ticks.
        let failing_sender = MockSender::empty().with_chat_action_fail();
        let hint = parking_lot::Mutex::new(ActionHint::Typing);
        let mut completed = false;
        run_with_chat_action(&failing_sender, 1, &hint, async {
            tokio::time::sleep(ACTION_INITIAL_DELAY + ACTION_REFRESH + Duration::from_millis(50))
                .await;
            completed = true;
        })
        .await;
        assert!(completed);
        assert_eq!(failing_sender.chat_actions().len(), 2);

        // 3. A slow in-flight send_chat_action (longer than ACTION_REFRESH) is not
        //    overlapped when the refresh timer fires before it returns.
        let slow_action_sender =
            MockSender::empty().with_chat_action_delay(ACTION_REFRESH + Duration::from_secs(2));
        let hint = parking_lot::Mutex::new(ActionHint::Typing);
        run_with_chat_action(&slow_action_sender, 1, &hint, async {
            tokio::time::sleep(ACTION_INITIAL_DELAY + ACTION_REFRESH + Duration::from_secs(1))
                .await;
        })
        .await;
        assert_eq!(
            slow_action_sender.chat_actions().len(),
            1,
            "must not start a second send_chat_action while the first is still in flight"
        );
    }
}
