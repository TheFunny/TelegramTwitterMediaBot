mod api;
mod extract;
mod interface;
mod model;
mod ticket;

pub(crate) use api::cookie_configured;
pub use interface::{BilibiliSite, PATTERN, cache_key, fetch_from_url};
