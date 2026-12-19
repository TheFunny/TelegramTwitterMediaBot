use std::path::{Path, PathBuf};
use std::sync::Arc;
use tempfile::TempDir;

/// Where a [`Media`] item's bytes live: either a remote HTTP(S) URL or a local
/// temp file produced by an adapter (e.g. Pixiv ugoira MP4, Bluesky HLS remux,
/// Misskey WebM transcode) carrying the [`TempDir`] handle that keeps it alive.
#[derive(Debug, Clone)]
pub enum MediaSource {
    Remote(String),
    Local {
        path: PathBuf,
        keep_alive: Arc<TempDir>,
    },
}

impl MediaSource {
    pub fn remote(url: impl Into<String>) -> Self {
        Self::Remote(url.into())
    }

    pub fn local(path: PathBuf, keep_alive: Arc<TempDir>) -> Self {
        Self::Local { path, keep_alive }
    }

    pub fn remote_url(&self) -> Option<&str> {
        match self {
            Self::Remote(url) => Some(url),
            Self::Local { .. } => None,
        }
    }

    pub fn local_path(&self) -> Option<&Path> {
        match self {
            Self::Local { path, .. } => Some(path),
            Self::Remote(_) => None,
        }
    }

    pub fn keep_alive(&self) -> Option<Arc<TempDir>> {
        match self {
            Self::Local { keep_alive, .. } => Some(Arc::clone(keep_alive)),
            Self::Remote(_) => None,
        }
    }

    /// String form of the source (remote URL or UTF-8 local path) for logging,
    /// `/debug`, and serialization.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Remote(url) => url,
            Self::Local { path, .. } => path.to_str().unwrap_or_default(),
        }
    }
}

impl Media {
    pub fn source(&self) -> &MediaSource {
        match self {
            Media::Illustration { source, .. }
            | Media::Video { source, .. }
            | Media::Animated { source, .. } => source,
        }
    }

    pub fn url(&self) -> &str {
        self.source().as_str()
    }

    pub fn remote_url(&self) -> Option<&str> {
        self.source().remote_url()
    }

    pub fn thumbnail_url(&self) -> Option<&str> {
        match self {
            Media::Illustration { thumbnail_url, .. }
            | Media::Video { thumbnail_url, .. }
            | Media::Animated { thumbnail_url, .. } => {
                thumbnail_url.as_deref().filter(|t| !t.is_empty())
            }
        }
    }

    /// A smaller variant of this media's file (used as the fallback when the
    /// primary URL or upload exceeds Telegram's size limits). None when no
    /// smaller variant exists (videos without a lower-bitrate variant, animated
    /// gifs).
    pub fn smaller_url(&self) -> Option<&str> {
        let primary = self.url();
        match self {
            Media::Illustration {
                fallback_url,
                thumbnail_url,
                ..
            } => fallback_url
                .as_deref()
                .or(thumbnail_url.as_deref())
                .filter(|smaller| !smaller.is_empty() && *smaller != primary),
            Media::Video { fallback_url, .. } => fallback_url
                .as_deref()
                .filter(|smaller| !smaller.is_empty() && *smaller != primary),
            Media::Animated { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Media {
    Illustration {
        source: MediaSource,
        thumbnail_url: Option<String>,
        fallback_url: Option<String>,
    },
    Video {
        source: MediaSource,
        thumbnail_url: Option<String>,
        fallback_url: Option<String>,
    },
    Animated {
        source: MediaSource,
        thumbnail_url: Option<String>,
    },
}
