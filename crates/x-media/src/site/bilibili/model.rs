//! Serde DTOs for the Bilibili dynamic detail (`/x/polymer/web-dynamic/v1/detail`)
//! and web ticket (`/bapis/bilibili.api.ticket.v1.Ticket/GenWebTicket`) endpoints,
//! mirroring live responses. Every field is optional so an API shape change degrades
//! to "no media" instead of a parse failure.

use serde::Deserialize;

#[derive(Deserialize, Debug)]
pub(crate) struct Detail {
    /// Business code: `0` = OK, `-352`/`-412` = risk control, `500`/`4101147`
    /// = gone.
    pub(crate) code: i64,
    #[serde(default)]
    pub(crate) message: Option<String>,
    #[serde(default)]
    pub(crate) data: Option<Data>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Data {
    #[serde(default)]
    pub(crate) item: Option<Box<Item>>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Item {
    /// The dynamic id, same numeric id as in the URL.
    #[serde(default)]
    pub(crate) id_str: String,
    #[serde(default)]
    pub(crate) modules: Option<Modules>,
    /// The quoted dynamic when this item is a forward. A forward shell often
    /// carries no media of its own — the original holds it.
    #[serde(default)]
    pub(crate) orig: Option<Box<Item>>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Modules {
    #[serde(default)]
    pub(crate) module_author: Option<Author>,
    #[serde(default)]
    pub(crate) module_dynamic: Option<Dynamic>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Author {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) mid: Option<i64>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Dynamic {
    #[serde(default)]
    pub(crate) desc: Option<Desc>,
    #[serde(default)]
    pub(crate) major: Option<Major>,
    /// A single topic (`{"id":…,"name":…}`), the dynamic's only tag source.
    #[serde(default)]
    pub(crate) topic: Option<Topic>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Desc {
    #[serde(default)]
    pub(crate) text: String,
}

/// `major` is a tagged union: `type` (`MAJOR_TYPE_DRAW` / `_OPUS` /
/// `_ARCHIVE` / `_ARTICLE` / `_PGC` / `_LIVE_RCMD` / `_LIVE` / …) plus one
/// payload object per type. Only the payloads this adapter reads are modeled;
/// an unknown major simply yields no media.
#[derive(Deserialize, Debug)]
pub(crate) struct Major {
    #[serde(default)]
    pub(crate) draw: Option<Draw>,
    #[serde(default)]
    pub(crate) opus: Option<Opus>,
    #[serde(default)]
    pub(crate) archive: Option<Archive>,
    #[serde(default)]
    pub(crate) article: Option<Article>,
    #[serde(default)]
    pub(crate) pgc: Option<Pgc>,
    #[serde(default)]
    pub(crate) live_rcmd: Option<LiveRcmd>,
    #[serde(default)]
    pub(crate) live: Option<Live>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Draw {
    #[serde(default)]
    pub(crate) items: Vec<Pic>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Pic {
    /// `major.draw` image URL.
    #[serde(default)]
    pub(crate) src: Option<String>,
    /// `major.opus.pics` image URL — the opus shape names the field
    /// differently while carrying the same image.
    #[serde(default)]
    pub(crate) url: Option<String>,
    /// Live Photo motion stream (MP4 / animated resource), when present.
    #[serde(default)]
    pub(crate) live_url: Option<String>,
}

impl Pic {
    /// The image URL, whichever key this serialization put it under.
    pub(crate) fn url(&self) -> Option<&str> {
        self.src.as_deref().or(self.url.as_deref())
    }
}

/// `major.opus`: the serialization of an image/text post the web client asks
/// for (`features=itemOpusStyle`). It carries the parts the legacy shape drops
/// entirely — the document title and body of an opus post, whose
/// `module_dynamic.desc` comes back `null`.
#[derive(Deserialize, Debug)]
pub(crate) struct Opus {
    /// Document headline; often absent.
    #[serde(default)]
    pub(crate) title: Option<String>,
    /// Document body (untruncated: a 307-char sample came back whole).
    #[serde(default)]
    pub(crate) summary: Option<Desc>,
    #[serde(default)]
    pub(crate) pics: Vec<Pic>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Archive {
    /// The attached video's cover — the only image an AV dynamic has (the
    /// video itself is deliberately not resolved, see the module docs).
    #[serde(default)]
    pub(crate) cover: Option<String>,
    /// The video's title. An AV dynamic has no body of its own (`desc` comes
    /// back `null`), so this card title is the post's content.
    #[serde(default)]
    pub(crate) title: Option<String>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Article {
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) desc: Option<String>,
    #[serde(default)]
    pub(crate) covers: Vec<String>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Pgc {
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) cover: Option<String>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Live {
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) cover: Option<String>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct LiveRcmd {
    /// Double-serialized JSON payload containing `live_play_info` / `title` / `cover`.
    #[serde(default)]
    pub(crate) content: Option<String>,
}

impl LiveRcmd {
    /// Parses the inner JSON string; malformed or empty payloads degrade to `None`.
    pub(crate) fn parse(&self) -> Option<LiveRcmdContent> {
        let raw = self.content.as_deref()?.trim();
        if raw.is_empty() {
            return None;
        }
        serde_json::from_str(raw).ok()
    }
}

#[derive(Deserialize, Debug)]
pub(crate) struct LiveRcmdContent {
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) cover: Option<String>,
    #[serde(default)]
    pub(crate) live_play_info: Option<LivePlayInfo>,
}

impl LiveRcmdContent {
    pub(crate) fn title(&self) -> Option<&str> {
        self.live_play_info
            .as_ref()
            .and_then(|info| info.title.as_deref())
            .filter(|s| !s.trim().is_empty())
            .or(self.title.as_deref().filter(|s| !s.trim().is_empty()))
    }

    pub(crate) fn cover(&self) -> Option<&str> {
        self.live_play_info
            .as_ref()
            .and_then(|info| info.cover.as_deref())
            .filter(|s| !s.trim().is_empty())
            .or(self.cover.as_deref().filter(|s| !s.trim().is_empty()))
    }
}

#[derive(Deserialize, Debug)]
pub(crate) struct LivePlayInfo {
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) cover: Option<String>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct Topic {
    #[serde(default)]
    pub(crate) name: String,
}

/// Response of the anonymous fingerprint endpoint (`/x/frontend/finger/spi`),
/// the source of the adapter's device cookies.
#[derive(Deserialize, Debug)]
pub(crate) struct Fingerprint {
    #[serde(default)]
    pub(crate) data: Option<FingerprintData>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct FingerprintData {
    /// Sent as the `buvid3` cookie.
    #[serde(default, rename = "b_3")]
    pub(crate) buvid3: String,
    /// Sent as the `buvid4` cookie.
    #[serde(default, rename = "b_4")]
    pub(crate) buvid4: String,
}

/// Response of `/bapis/bilibili.api.ticket.v1.Ticket/GenWebTicket`.
#[derive(Deserialize, Debug)]
pub(crate) struct WebTicket {
    #[serde(default)]
    pub(crate) code: i64,
    #[serde(default)]
    pub(crate) data: Option<WebTicketData>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct WebTicketData {
    #[serde(default)]
    pub(crate) ticket: String,
    #[serde(default)]
    pub(crate) created_at: u64,
    #[serde(default)]
    pub(crate) ttl: u64,
}
