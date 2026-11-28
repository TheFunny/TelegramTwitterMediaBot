mod interface;
mod model;
mod ticket;

pub(crate) use interface::cookie_configured;
pub use interface::{BilibiliSite, PATTERN, cache_key, fetch_from_url};
