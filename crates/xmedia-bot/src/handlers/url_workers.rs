//! The URL job channel and its worker pool: a bounded queue (backpressure
//! instead of unbounded spawns) drained by [`URL_WORKERS`] supervised workers.
//!
//! teloxide's per-chat workers are sequential, so a batch forward needs its own
//! concurrency: this is where a link handed over by `handlers::mod` actually
//! reaches the pipeline.

use super::page_select::PageSelection;
use super::urls::url_media_job;
use crate::ctx::CONTEXT;
use crate::link_cache::CachedPost;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// One queued URL job: only the fields the worker pipeline actually uses,
/// avoiding cloning a full `teloxide::types::Message` per link and carrying the
/// already-resolved cache key and cache hit from `handle_message`.
pub(crate) struct UrlJob {
    pub chat_id: i64,
    pub reply_to_message_id: i64,
    pub url: String,
    pub cache_key: String,
    pub cached: Option<CachedPost>,
    pub pages: Option<PageSelection>,
    pub user_lang: Option<String>,
}

/// Why a URL job could not be placed on the worker queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnqueueError {
    NotStarted,
    Full,
    Stopped,
}

/// Worker count draining URL jobs; keeps the 8-permit concurrency cap while
/// bounding how many jobs can be queued at all.
pub(super) const URL_WORKERS: usize = 8;
/// Bounded queue capacity for pending URL jobs.
const URL_QUEUE_CAPACITY: usize = 256;

/// Supervised bounded worker pool draining URL jobs, injected via
/// [`crate::ctx::AppContext`].
pub struct UrlWorkerPool {
    tx: parking_lot::Mutex<Option<tokio::sync::mpsc::Sender<UrlJob>>>,
    stop: Arc<AtomicBool>,
    handles: parking_lot::Mutex<Option<Vec<tokio::task::JoinHandle<()>>>>,
}

impl Default for UrlWorkerPool {
    fn default() -> Self {
        Self::new()
    }
}

impl UrlWorkerPool {
    pub fn new() -> Self {
        UrlWorkerPool {
            tx: parking_lot::Mutex::new(None),
            stop: Arc::new(AtomicBool::new(false)),
            handles: parking_lot::Mutex::new(None),
        }
    }

    /// Starts the URL job workers using the production [`CONTEXT`].
    pub async fn start(&self) {
        self.start_with(|job| url_media_job(&CONTEXT, job)).await;
    }

    /// Starts the URL job workers with a custom job handler (testable without
    /// touching process-wide statics). Resets the stop flag so a stopped pool
    /// can be cleanly started again, and breaks out of the supervisor loop
    /// whenever a worker exits normally (channel closed or stop requested) so
    /// a closed channel never busy-spins.
    pub(crate) async fn start_with<F, Fut>(&self, handler: F)
    where
        F: Fn(UrlJob) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.start_inner(URL_QUEUE_CAPACITY, handler).await;
    }

    #[cfg(test)]
    pub(crate) async fn start_with_capacity<F, Fut>(&self, capacity: usize, handler: F)
    where
        F: Fn(UrlJob) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.start_inner(capacity, handler).await;
    }

    async fn start_inner<F, Fut>(&self, capacity: usize, handler: F)
    where
        F: Fn(UrlJob) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        if self.tx.lock().is_some() {
            return;
        }
        self.stop.store(false, Ordering::Release);
        let (tx, rx) = tokio::sync::mpsc::channel::<UrlJob>(capacity);
        *self.tx.lock() = Some(tx);
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        let handler = Arc::new(handler);
        let mut handles = Vec::with_capacity(URL_WORKERS);
        for _ in 0..URL_WORKERS {
            let rx = Arc::clone(&rx);
            let stop = Arc::clone(&self.stop);
            let handler = Arc::clone(&handler);
            handles.push(tokio::spawn(async move {
                // Supervised like the queue workers: a panic inside a worker
                // restarts it so the pool does not silently shrink, while a
                // clean return (channel closed or stop flag set) exits once.
                loop {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let rx = Arc::clone(&rx);
                    let stop_inner = Arc::clone(&stop);
                    let handler = Arc::clone(&handler);
                    match tokio::spawn(async move {
                        while !stop_inner.load(Ordering::Acquire) {
                            let job = rx.lock().await.recv().await;
                            match job {
                                Some(job) => handler(job).await,
                                None => break,
                            }
                        }
                    })
                    .await
                    {
                        Ok(()) => break,
                        Err(e) if e.is_cancelled() => break,
                        Err(e) => {
                            log::error!("url worker panicked, restarting: {e}");
                        }
                    }
                }
            }));
        }
        *self.handles.lock() = Some(handles);
    }

    /// Enqueues a URL job onto the bounded channel without blocking the
    /// dispatcher task. Returns [`EnqueueError::Full`] immediately when the
    /// queue is at capacity so callers can reply with backpressure instead of
    /// stalling other chats.
    pub(crate) fn enqueue(&self, job: UrlJob) -> Result<(), EnqueueError> {
        let Some(tx) = self.tx.lock().clone() else {
            return Err(EnqueueError::NotStarted);
        };
        tx.try_send(job).map_err(|err| match err {
            tokio::sync::mpsc::error::TrySendError::Full(_) => EnqueueError::Full,
            tokio::sync::mpsc::error::TrySendError::Closed(_) => EnqueueError::Stopped,
        })
    }

    /// `(running, queued_jobs)` for `/status` and `/health`.
    pub fn status(&self) -> (bool, usize) {
        let running = !self.stop.load(Ordering::Acquire);
        let jobs = self.tx.lock();
        let (has_channel, queued) = match jobs.as_ref() {
            Some(tx) => (true, tx.max_capacity().saturating_sub(tx.capacity())),
            None => (false, 0),
        };
        (running && has_channel, queued)
    }

    /// Stops the URL workers: sets the stop flag, drops the job channel (so
    /// workers blocked in `recv()` wake with `None` and exit) and awaits the
    /// worker tasks. Each worker finishes its in-flight job first.
    pub async fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        // Dropping the sender makes every worker's recv() return None.
        *self.tx.lock() = None;
        // Take the handles first so the lock guard drops before the awaits.
        let handles = self.handles.lock().take();
        if let Some(handles) = handles {
            for handle in handles {
                if let Err(e) = handle.await {
                    log::error!("url worker panicked at shutdown: {e}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn sample_job(url: &str) -> UrlJob {
        UrlJob {
            chat_id: 1,
            reply_to_message_id: 2,
            url: url.to_string(),
            cache_key: format!("twitter:{url}"),
            cached: None,
            pages: None,
            user_lang: None,
        }
    }

    #[tokio::test]
    async fn pool_enqueues_recovers_from_panic_and_restarts_cleanly() {
        let pool = UrlWorkerPool::new();
        assert_eq!(pool.status(), (false, 0));
        assert_eq!(
            pool.enqueue(sample_job("before-start")),
            Err(EnqueueError::NotStarted)
        );

        let done = Arc::new(AtomicUsize::new(0));
        let notify = Arc::new(tokio::sync::Notify::new());
        {
            let done = Arc::clone(&done);
            let notify = Arc::clone(&notify);
            pool.start_with(move |job| {
                let done = Arc::clone(&done);
                let notify = Arc::clone(&notify);
                async move {
                    if job.url == "panic" {
                        panic!("simulated worker panic");
                    }
                    if done.fetch_add(1, Ordering::SeqCst) + 1 >= 2 {
                        notify.notify_one();
                    }
                }
            })
            .await;
        }
        assert!(pool.status().0);

        pool.enqueue(sample_job("panic")).unwrap();
        pool.enqueue(sample_job("ok-1")).unwrap();
        pool.enqueue(sample_job("ok-2")).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), notify.notified())
            .await
            .expect("workers must recover from panic and finish remaining jobs");
        assert_eq!(done.load(Ordering::SeqCst), 2);

        pool.stop().await;
        assert_eq!(pool.status(), (false, 0));

        // Restarting after stop must reset the stop flag and process new jobs.
        let restarted_notify = Arc::new(tokio::sync::Notify::new());
        {
            let restarted_notify = Arc::clone(&restarted_notify);
            pool.start_with(move |_job| {
                let restarted_notify = Arc::clone(&restarted_notify);
                async move {
                    restarted_notify.notify_one();
                }
            })
            .await;
        }
        assert!(pool.status().0);
        pool.enqueue(sample_job("after-restart")).unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            restarted_notify.notified(),
        )
        .await
        .expect("restarted pool must accept and process jobs");
        pool.stop().await;
    }

    #[tokio::test]
    async fn pool_start_and_stop_are_idempotent_and_drain_inflight_jobs() {
        let pool = UrlWorkerPool::new();
        // Stopping before starting is a safe no-op.
        pool.stop().await;
        assert_eq!(pool.status(), (false, 0));

        let entered = Arc::new(AtomicUsize::new(0));
        let all_busy = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let finished = Arc::new(AtomicUsize::new(0));
        {
            let entered = Arc::clone(&entered);
            let all_busy = Arc::clone(&all_busy);
            let release = Arc::clone(&release);
            let finished = Arc::clone(&finished);
            pool.start_with(move |_job| {
                let entered = Arc::clone(&entered);
                let all_busy = Arc::clone(&all_busy);
                let release = Arc::clone(&release);
                let finished = Arc::clone(&finished);
                async move {
                    if entered.fetch_add(1, Ordering::SeqCst) + 1 == URL_WORKERS {
                        all_busy.notify_one();
                    }
                    release.notified().await;
                    finished.fetch_add(1, Ordering::SeqCst);
                }
            })
            .await;
        }

        // Calling start_with a second time while running is a no-op (keeps original handler).
        pool.start_with(|_| async { panic!("duplicate start_with must be ignored") })
            .await;

        // Fill all URL_WORKERS slots concurrently, then enqueue 2 extra jobs to
        // verify `status().1` reports pending queued items.
        for i in 0..URL_WORKERS {
            pool.enqueue(sample_job(&format!("busy-{i}"))).unwrap();
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), all_busy.notified())
            .await
            .expect("all workers must run concurrently");
        pool.enqueue(sample_job("queued-1")).unwrap();
        pool.enqueue(sample_job("queued-2")).unwrap();
        assert_eq!(pool.status(), (true, 2));

        // Calling stop() must wait for in-flight jobs to finish before returning.
        let stop_done = Arc::new(AtomicBool::new(false));
        let pool = Arc::new(pool);
        let stopper = {
            let pool = Arc::clone(&pool);
            let stop_done = Arc::clone(&stop_done);
            tokio::spawn(async move {
                pool.stop().await;
                stop_done.store(true, Ordering::SeqCst);
            })
        };
        tokio::task::yield_now().await;
        assert!(
            !stop_done.load(Ordering::SeqCst),
            "stop() must wait for in-flight workers"
        );
        release.notify_waiters();
        tokio::time::timeout(std::time::Duration::from_secs(5), stopper)
            .await
            .expect("stop() must complete once workers finish")
            .unwrap();
        assert_eq!(finished.load(Ordering::SeqCst), URL_WORKERS);

        // Idempotent second stop.
        pool.stop().await;
        assert_eq!(pool.status(), (false, 0));
    }

    #[tokio::test]
    async fn enqueue_returns_full_without_blocking_when_queue_is_at_capacity() {
        let pool = UrlWorkerPool::new();
        let (entered_tx, mut entered_rx) = tokio::sync::mpsc::unbounded_channel();
        let (release_tx, release_rx) = tokio::sync::watch::channel(false);
        pool.start_with_capacity(2, move |_job| {
            let entered_tx = entered_tx.clone();
            let mut release_rx = release_rx.clone();
            async move {
                let _ = entered_tx.send(());
                let _ = release_rx.wait_for(|&done| done).await;
            }
        })
        .await;

        // Occupy every worker one at a time so each dequeues its job before
        // we fill the bounded 2-slot buffer.
        for i in 0..URL_WORKERS {
            pool.enqueue(sample_job(&format!("busy-{i}"))).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx.recv())
                .await
                .expect("worker must dequeue job")
                .unwrap();
        }

        assert_eq!(pool.enqueue(sample_job("queued-1")), Ok(()));
        assert_eq!(pool.enqueue(sample_job("queued-2")), Ok(()));
        assert_eq!(pool.status(), (true, 2));
        // Next enqueue must fail immediately with Full instead of blocking.
        assert_eq!(
            pool.enqueue(sample_job("overflow")),
            Err(EnqueueError::Full)
        );

        let _ = release_tx.send(true);
        pool.stop().await;
        assert_eq!(
            pool.enqueue(sample_job("after-stop")),
            Err(EnqueueError::NotStarted)
        );
    }
}
