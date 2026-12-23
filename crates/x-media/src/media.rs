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
                .filter(|smaller| !smaller.is_empty() && *smaller != primary)
                .or_else(|| {
                    thumbnail_url
                        .as_deref()
                        .filter(|smaller| !smaller.is_empty() && *smaller != primary)
                }),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smaller_url_falls_back_to_thumbnail_when_fallback_matches_primary_or_is_empty() {
        let same_as_primary = Media::Illustration {
            source: MediaSource::Remote("https://i.pximg.net/large.jpg".into()),
            fallback_url: Some("https://i.pximg.net/large.jpg".into()),
            thumbnail_url: Some("https://i.pximg.net/medium.jpg".into()),
        };
        assert_eq!(
            same_as_primary.smaller_url(),
            Some("https://i.pximg.net/medium.jpg")
        );

        let empty_fallback = Media::Illustration {
            source: MediaSource::Remote("https://i.pximg.net/large.jpg".into()),
            fallback_url: Some(String::new()),
            thumbnail_url: Some("https://i.pximg.net/medium.jpg".into()),
        };
        assert_eq!(
            empty_fallback.smaller_url(),
            Some("https://i.pximg.net/medium.jpg")
        );

        let distinct_fallback = Media::Illustration {
            source: MediaSource::Remote("https://i.pximg.net/orig.jpg".into()),
            fallback_url: Some("https://i.pximg.net/large.jpg".into()),
            thumbnail_url: Some("https://i.pximg.net/medium.jpg".into()),
        };
        assert_eq!(
            distinct_fallback.smaller_url(),
            Some("https://i.pximg.net/large.jpg")
        );

        let both_match_primary = Media::Illustration {
            source: MediaSource::Remote("https://i.pximg.net/large.jpg".into()),
            fallback_url: Some("https://i.pximg.net/large.jpg".into()),
            thumbnail_url: Some("https://i.pximg.net/large.jpg".into()),
        };
        assert_eq!(both_match_primary.smaller_url(), None);
    }

    #[test]
    fn video_animated_and_media_source_accessors() {
        let video = Media::Video {
            source: MediaSource::Remote("https://video.twimg.com/hd.mp4".into()),
            thumbnail_url: Some(String::new()),
            fallback_url: Some("https://video.twimg.com/sd.mp4".into()),
        };
        assert_eq!(video.thumbnail_url(), None);
        assert_eq!(video.smaller_url(), Some("https://video.twimg.com/sd.mp4"));

        let same_video = Media::Video {
            source: MediaSource::Remote("https://video.twimg.com/hd.mp4".into()),
            thumbnail_url: Some("https://pbs.twimg.com/poster.jpg".into()),
            fallback_url: Some("https://video.twimg.com/hd.mp4".into()),
        };
        assert_eq!(
            same_video.thumbnail_url(),
            Some("https://pbs.twimg.com/poster.jpg")
        );
        assert_eq!(same_video.smaller_url(), None);

        let anim = Media::Animated {
            source: MediaSource::Remote("https://video.twimg.com/gif.mp4".into()),
            thumbnail_url: Some("https://pbs.twimg.com/poster.jpg".into()),
        };
        assert_eq!(anim.smaller_url(), None);

        let dir = Arc::new(tempfile::tempdir().unwrap());
        let path = dir.path().join("clip.mp4");
        let src = MediaSource::local(path.clone(), Arc::clone(&dir));
        assert_eq!(src.as_str(), path.to_string_lossy());
        assert_eq!(src.remote_url(), None);
        assert_eq!(src.local_path(), Some(path.as_path()));
        assert!(src.keep_alive().is_some_and(|d| Arc::ptr_eq(&d, &dir)));
    }
}
