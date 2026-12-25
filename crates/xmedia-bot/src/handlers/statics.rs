//! Process-wide singletons shared by the handler modules: the one SQLite
//! pool (and the three stores built on it), configuration, and in-memory
//! runtime services assembled into [`crate::ctx::AppContext`].

use super::inline_cache_tokens::InlineCacheTokens;
use super::inline_debounce::InlineDebounce;
use super::singleflight::SingleFlight;
use super::url_workers::UrlWorkerPool;
use crate::config::Config;
use crate::db::{self};
use crate::link_cache::LinkCache;
use crate::queue::PersistentTaskQueue;
use crate::rate_limit::RateLimiters;
use crate::send::KeepAliveRegistry;
use crate::state::ChatStore;
use crate::telemetry::Telemetry;
use std::sync::{Arc, LazyLock};

/// One shared SQLite pool for the three stores (chat state, task queue, link
/// cache): a single pool bounds concurrent DB work on `data/task_queue.db`
/// instead of three independent pools competing for the same file. The schema
/// for all three tables is initialized once, here.
pub static DB: LazyLock<Arc<db::DbPool>> = LazyLock::new(|| {
    let path = db_path();
    if let Some(dir) = path.parent()
        && !dir.as_os_str().is_empty()
    {
        std::fs::create_dir_all(dir).expect("failed to create data directory");
    }
    db::open_store(&path.to_string_lossy()).expect("failed to open database")
});

fn db_path_from_dir(data_dir: Option<&str>) -> std::path::PathBuf {
    let dir = data_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("data");
    std::path::Path::new(dir).join("task_queue.db")
}

/// DB file location: `$DATA_DIR/task_queue.db` (default `data`, relative to
/// the working directory — keeps the docker-compose `./data` mount and local
/// runs unchanged). Blank or whitespace-only `DATA_DIR` falls back to `data`.
/// Pure path calculation with no filesystem side effects; the parent directory
/// is created once when [`DB`] opens.
pub(crate) fn db_path() -> std::path::PathBuf {
    let dir = std::env::var("DATA_DIR").ok();
    db_path_from_dir(dir.as_deref())
}

pub static CHAT_STORE: LazyLock<ChatStore> = LazyLock::new(|| ChatStore::new(Arc::clone(&DB)));
pub static TASK_QUEUE: LazyLock<PersistentTaskQueue> =
    LazyLock::new(|| PersistentTaskQueue::new(Arc::clone(&DB)));
pub static LINK_CACHE: LazyLock<LinkCache> = LazyLock::new(|| LinkCache::new(Arc::clone(&DB)));
pub static CONFIG: LazyLock<Config> = LazyLock::new(Config::load);
pub static TELEMETRY: LazyLock<Telemetry> = LazyLock::new(Telemetry::new);
pub static RATE_LIMITERS: LazyLock<RateLimiters> = LazyLock::new(RateLimiters::new);
pub static INLINE_DEBOUNCE: LazyLock<InlineDebounce> = LazyLock::new(InlineDebounce::new);
pub static INLINE_CACHE_TOKENS: LazyLock<InlineCacheTokens> = LazyLock::new(InlineCacheTokens::new);
pub static SINGLEFLIGHT: LazyLock<SingleFlight> = LazyLock::new(SingleFlight::new);
pub static KEEP_ALIVE: LazyLock<KeepAliveRegistry> = LazyLock::new(KeepAliveRegistry::new);
pub static URL_WORKERS: LazyLock<UrlWorkerPool> = LazyLock::new(UrlWorkerPool::new);

#[cfg(test)]
mod tests {
    use super::db_path_from_dir;
    use std::path::PathBuf;

    #[test]
    fn blank_or_whitespace_data_dir_falls_back_to_default_data_directory() {
        assert_eq!(db_path_from_dir(None), PathBuf::from("data/task_queue.db"));
        assert_eq!(
            db_path_from_dir(Some("")),
            PathBuf::from("data/task_queue.db")
        );
        assert_eq!(
            db_path_from_dir(Some("   \t\r\n ")),
            PathBuf::from("data/task_queue.db")
        );
        assert_eq!(
            db_path_from_dir(Some(" /var/lib/xmedia ")),
            PathBuf::from("/var/lib/xmedia/task_queue.db")
        );
    }
}
