use serde::Deserialize;

/// Normalized GraphQL tweet payload fed into [`super::interface::Tweet::from_payload`].
#[derive(Debug)]
pub struct TweetPayload {
    pub id_str: String,
    pub text: String,
    pub author_name: String,
    pub author_screen_name: String,
    pub possibly_sensitive: bool,
    pub urls: Vec<EntityUrl>,
    pub media: Vec<MediaEntity>,
}

#[derive(Deserialize, Debug, Default)]
pub struct Entities {
    #[serde(default)]
    pub urls: Vec<EntityUrl>,
}

/// A URL entity: `url` is the t.co short link as it appears in the text,
/// `expanded_url` the real destination.
#[derive(Deserialize, Debug)]
pub struct EntityUrl {
    pub url: String,
    #[serde(default)]
    pub expanded_url: Option<String>,
}

#[derive(Deserialize, Debug)]
pub struct MediaEntity {
    #[serde(rename = "type")]
    pub media_type: String,
    pub media_url_https: String,
    #[serde(default)]
    pub video_info: Option<VideoInfo>,
}

#[derive(Deserialize, Debug)]
pub struct VideoInfo {
    #[serde(default)]
    pub variants: Vec<VideoVariant>,
}

#[derive(Deserialize, Debug)]
pub struct VideoVariant {
    #[serde(default)]
    pub bitrate: Option<u64>,
    pub content_type: String,
    pub url: String,
}
