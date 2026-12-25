//! The media-download stack: the two HTTP clients (site metadata vs. media,
//! which need different timeouts), the CDN allowlist that keeps a download
//! out of the host's own network, and the two streaming entry points — a capped
//! body in memory ([`download_media_limited`]) and a large one written as it
//! arrives ([`download_media_to_file`]).
//!
//! Site-specific headers and CDN host suffixes come from each adapter's
//! `Site::media_headers` and `Site::media_host_suffixes`; no code here knows
//! about a particular site.

use super::{FetchError, SITES};
use std::sync::LazyLock;
use std::time::Duration;

/// How long a download may make no progress: the response head, and then each
/// individual chunk, must arrive within this window. Not a total timeout — see
/// [`DOWNLOAD_TOTAL_TIMEOUT`].
const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Absolute ceiling for one media download, on top of the idle window: a
/// server that drips a byte every 29 s keeps [`next_chunk`] satisfied
/// indefinitely, and a transfer that trickles forever holds whatever the
/// caller pinned to it — a fetch permit for an in-flight post, a prep slot
/// for the bot's upload fallback. Generous on purpose: the legitimate cases
/// are big — an ugoira frame zip runs to hundreds of MB and an HLS remux
/// pulls a whole video — so this is the budget for downloads *inside a
/// fetch*, while the slot-holding fallback passes its own shorter one (see
/// [`download_media_limited`]'s `total`). Checked between chunks, so a
/// transfer that completes just over the budget is kept rather than thrown
/// away.
pub(crate) const DOWNLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(600);

/// Caps eager `Vec::with_capacity` from an untrusted `Content-Length` header
/// so a server advertising a huge body cannot force a massive upfront
/// allocation before sending bytes, while still avoiding repeated doubling
/// reallocations on typical responses.
const MAX_PREALLOC_BYTES: usize = 4 * 1024 * 1024;

/// Write buffer size for streaming downloads to disk ([`download_media_to_file`]):
/// coalesces small TLS/HTTP chunks (typically 8–16 KiB) so `tokio::fs::File`
/// does not dispatch a `spawn_blocking` write on every chunk.
const FILE_WRITE_BUFFER_BYTES: usize = 256 * 1024;

fn prealloc_capacity(content_length: Option<u64>, max_bytes: u64) -> usize {
    content_length
        .map(|len| len.min(max_bytes).min(MAX_PREALLOC_BYTES as u64) as usize)
        .unwrap_or(0)
}

/// The error a download reports when it spends its whole budget without
/// finishing. Retryable: the transfer may simply have been unlucky, and a retry
/// of the post restarts the download.
fn download_too_slow(total: Duration) -> FetchError {
    FetchError::Transient(format!("download exceeded {}s", total.as_secs()))
}

fn is_local_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            // "This host on this network" (RFC 1122: 0.0.0.0/8, covers 0.0.0.0)
            a == 0
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                // Shared address space (CGNAT, RFC 6598: 100.64.0.0/10)
                || (a == 100 && (b & 0b1100_0000) == 64)
                // IETF Protocol Assignments (RFC 6890: 192.0.0.0/24)
                || (a == 192 && b == 0 && c == 0)
                // 6to4 Relay Anycast (deprecated, RFC 7526: 192.88.99.0/24)
                || (a == 192 && b == 88 && c == 99)
                // Benchmarking (RFC 2544: 198.18.0.0/15)
                || (a == 198 && (b & 0xfe) == 18)
                // Reserved for future use (RFC 1112: 240.0.0.0/4, covers broadcast)
                || a >= 240
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_local_ip(std::net::IpAddr::V4(v4));
            }
            let s = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                // Deprecated IPv4-compatible addresses (RFC 4291: ::/96)
                || s[..6] == [0, 0, 0, 0, 0, 0]
                // IPv4-translated addresses (RFC 2765: ::ffff:0:0:0/96)
                || s[..6] == [0, 0, 0, 0, 0xffff, 0]
                // Discard-only prefix (RFC 6666: 100::/64)
                || s[..4] == [0x0100, 0, 0, 0]
                // NAT64 well-known prefix (RFC 6052: 64:ff9b::/96)
                || s[..6] == [0x0064, 0xff9b, 0, 0, 0, 0]
                // NAT64 local-use prefix (RFC 8215: 64:ff9b:1::/48)
                || s[..3] == [0x0064, 0xff9b, 0x0001]
                // Teredo (RFC 4380: 2001::/32)
                || (s[0] == 0x2001 && s[1] == 0x0000)
                // Benchmarking (RFC 5180: 2001:2::/48)
                || (s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0x0000)
                // ORCHID / ORCHIDv2 (RFC 4843 / RFC 7343: 2001:10::/28 & 2001:20::/28)
                || (s[0] == 0x2001 && matches!(s[1] & 0xfff0, 0x0010 | 0x0020))
                // Documentation (RFC 3849: 2001:db8::/32)
                || (s[0] == 0x2001 && s[1] == 0x0db8)
                // 6to4 (RFC 3056: 2002::/16)
                || s[0] == 0x2002
                // Deprecated site-local (RFC 3879: fec0::/10)
                || (s[0] & 0xffc0) == 0xfec0
        }
    }
}

fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

fn extract_proxy_host(proxy_url: &str) -> Option<String> {
    url::Url::parse(proxy_url)
        .ok()
        .and_then(|u| u.host_str().map(normalize_host))
        .filter(|h| !h.is_empty())
}

/// DNS resolver that rejects any host resolving to a local or non-global IP
/// address, closing DNS-rebinding and redirect-to-internal-DNS SSRF gaps.
///
/// Operator-configured proxy hosts (from `TELOXIDE_PROXY` or standard proxy
/// env vars) may legitimately live on loopback or private Docker networks, so
/// their exact hostnames are exempted here while redirects to local targets
/// remain blocked by [`redirect_url_allowed`].
struct PublicDnsResolver {
    allowed_proxy_hosts: Vec<String>,
}

impl PublicDnsResolver {
    fn new(allowed_proxy_hosts: Vec<String>) -> Self {
        let mut hosts: Vec<String> = allowed_proxy_hosts
            .into_iter()
            .map(|h| normalize_host(&h))
            .filter(|h| !h.is_empty())
            .collect();
        hosts.sort();
        hosts.dedup();
        Self {
            allowed_proxy_hosts: hosts,
        }
    }

    fn is_allowed_proxy_host(&self, host: &str) -> bool {
        let normalized = normalize_host(host);
        self.allowed_proxy_hosts.binary_search(&normalized).is_ok()
    }

    fn validate_resolved(
        &self,
        host: &str,
        addrs: Vec<std::net::SocketAddr>,
    ) -> Result<Vec<std::net::SocketAddr>, FetchError> {
        if addrs.is_empty() {
            return Err(FetchError::Transient(format!(
                "DNS resolution returned no addresses for {host}"
            )));
        }
        if !self.is_allowed_proxy_host(host)
            && let Some(local) = addrs.iter().find(|addr| is_local_ip(addr.ip()))
        {
            log::warn!(
                "refusing connection to local/non-global IP {} resolved for host {host}",
                local.ip()
            );
            return Err(FetchError::Blocked);
        }
        Ok(addrs)
    }

    fn resolve_host(&self, host: String) -> reqwest::dns::Resolving {
        let allow_proxy = self.is_allowed_proxy_host(&host);
        Box::pin(async move {
            if !allow_proxy && is_local_name(&host) {
                log::warn!("refusing DNS resolution for local hostname {host}");
                return Err(
                    Box::new(FetchError::Blocked) as Box<dyn std::error::Error + Send + Sync>
                );
            }
            let lookup_host = host.clone();
            let resolved = tokio::task::spawn_blocking(move || {
                use std::net::ToSocketAddrs;
                (lookup_host.as_str(), 0u16)
                    .to_socket_addrs()
                    .map(|iter| iter.collect::<Vec<_>>())
            })
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;

            let checked = if allow_proxy {
                resolved
            } else {
                PublicDnsResolver::new(Vec::new())
                    .validate_resolved(&host, resolved)
                    .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?
            };
            let addrs: reqwest::dns::Addrs = Box::new(checked.into_iter());
            Ok(addrs)
        })
    }
}

impl reqwest::dns::Resolve for PublicDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        self.resolve_host(name.as_str().to_string())
    }
}

fn redirect_url_allowed(url: &url::Url, restrict_to_media_cdns: bool) -> bool {
    if restrict_to_media_cdns {
        media_url_allowed(url)
    } else {
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        match url.host() {
            Some(url::Host::Domain(name)) => !is_local_name(name),
            Some(url::Host::Ipv4(ip)) => !is_local_ip(std::net::IpAddr::V4(ip)),
            Some(url::Host::Ipv6(ip)) => !is_local_ip(std::net::IpAddr::V6(ip)),
            None => false,
        }
    }
}

/// Builds a client with the shared configuration (browser User-Agent, the
/// Bot API's proxy, per-runtime pools under test). `total_timeout` and
/// `restrict_to_media_cdns` differ between the metadata and media clients below.
fn build_client(total_timeout: Option<Duration>, restrict_to_media_cdns: bool) -> reqwest::Client {
    let mut builder = reqwest::Client::builder()
        .user_agent("Mozilla/5.0")
        .connect_timeout(Duration::from_secs(10))
        .tcp_nodelay(true)
        .http2_adaptive_window(true);
    // Redirects stay allowed for expected targets, while media downloads are
    // further locked to allowlisted CDN hosts so a third-party response cannot
    // introduce an arbitrary host.
    builder = builder.redirect(reqwest::redirect::Policy::custom(move |attempt| {
        if !redirect_url_allowed(attempt.url(), restrict_to_media_cdns) {
            let scheme = attempt.url().scheme();
            let host = attempt.url().host_str().unwrap_or("<none>");
            if restrict_to_media_cdns {
                log::warn!(
                    "refusing a media redirect outside the CDN allowlist (scheme={scheme}, host={host})"
                );
            } else {
                log::warn!("refusing an unsafe site redirect (scheme={scheme}, host={host})");
            }
            return attempt.error(FetchError::Blocked);
        }
        if attempt.previous().len() >= 10 {
            return attempt.stop();
        }
        attempt.follow()
    }));
    if let Some(total) = total_timeout {
        // reqwest has no total timeout by default; a stalled connection
        // would otherwise pin a fetch/handler forever.
        builder = builder.timeout(total);
    }
    // Route site fetches through the same proxy the Bot API uses, so a
    // network that needs TELOXIDE_PROXY (e.g. behind the GFW) does not
    // leave site fetches dead while the bot itself works.
    let mut allowed_proxy_hosts = Vec::new();
    let mut explicit_proxy = false;
    if let Some(proxy) = std::env::var("TELOXIDE_PROXY")
        .ok()
        .filter(|s| !s.is_empty())
    {
        match reqwest::Proxy::all(&proxy) {
            Ok(p) => {
                explicit_proxy = true;
                if let Some(host) = extract_proxy_host(&proxy) {
                    allowed_proxy_hosts.push(host);
                }
                builder = builder.proxy(p);
            }
            Err(_) => {
                log::warn!(
                    "invalid TELOXIDE_PROXY for x-media HTTP client; falling back to direct connection"
                );
            }
        }
    }
    if !explicit_proxy {
        for var in [
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
            "ALL_PROXY",
            "all_proxy",
        ] {
            if let Ok(val) = std::env::var(var)
                && let Some(host) = extract_proxy_host(val.trim())
            {
                allowed_proxy_hosts.push(host);
            }
        }
    }
    builder = builder.dns_resolver(std::sync::Arc::new(PublicDnsResolver::new(
        allowed_proxy_hosts,
    )));
    // Each `#[tokio::test]` runs on its own runtime; the connection pool is
    // bound to the runtime that created it, so cross-runtime reuse of idle
    // connections fails with DispatchGone. In test builds every request uses
    // a fresh connection. Production runs on one runtime and keeps pooling.
    #[cfg(test)]
    let builder = builder.pool_max_idle_per_host(0);
    builder.build().expect("failed to build HTTP client")
}

/// Shared HTTP client (browser User-Agent) for the site fetches — metadata
/// requests, where 30s is generous.
pub(crate) static CLIENT: LazyLock<reqwest::Client> =
    LazyLock::new(|| build_client(Some(Duration::from_secs(30)), false));

/// Client for media *downloads*, with no reqwest-level total timeout: a 10 MiB
/// fallback download, or an ugoira frame zip that may be hundreds of MB,
/// legitimately takes minutes on a slow link — a 30s total cap made those posts
/// impossible to deliver at all (the size cap said 512 MiB, the clock said 30s).
/// What a stalled connection cannot do is hang a worker: the head and every
/// chunk are bounded by [`DOWNLOAD_IDLE_TIMEOUT`] (see [`next_chunk`]), and a
/// transfer that keeps trickling but never finishes is bounded by the
/// caller's total budget (see [`download_media_limited`]).
static MEDIA_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| build_client(None, true));

/// The error a download reports when it stops making progress.
fn download_stalled() -> FetchError {
    FetchError::Transient(format!(
        "download stalled for {}s",
        DOWNLOAD_IDLE_TIMEOUT.as_secs()
    ))
}

/// Sends a media-download request: the response head must arrive within the
/// idle window, and a non-2xx status is classified by
/// [`super::status_error`] with `"media"` as the name — the same table the
/// site adapters use, so a dead URL and a bad moment read the same everywhere.
/// A transport error never reaches that table — it fails in `send()` and
/// stays [`FetchError::Http`].
async fn send_download(request: reqwest::RequestBuilder) -> Result<reqwest::Response, FetchError> {
    let response = match tokio::time::timeout(DOWNLOAD_IDLE_TIMEOUT, request.send()).await {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => return Err(download_stalled()),
    };
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(super::status_error("media", &response))
    }
}

/// One body chunk, or `None` at the end. A body that stops delivering is a
/// transient download error rather than a hang.
async fn next_chunk(response: &mut reqwest::Response) -> Result<Option<bytes::Bytes>, FetchError> {
    match tokio::time::timeout(DOWNLOAD_IDLE_TIMEOUT, response.chunk()).await {
        Ok(Ok(chunk)) => Ok(chunk),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(download_stalled()),
    }
}

/// Reads a successful API response body with a hard byte cap.
pub(crate) async fn send_json_response(
    mut response: reqwest::Response,
    site: &'static str,
) -> Result<bytes::Bytes, FetchError> {
    if let Some(len) = response.content_length()
        && len > crate::site::MAX_SITE_JSON_BYTES as u64
    {
        return Err(FetchError::Site {
            site,
            error: "site response exceeds JSON size cap".into(),
        });
    }
    let mut body = Vec::with_capacity(prealloc_capacity(
        response.content_length(),
        crate::site::MAX_SITE_JSON_BYTES as u64,
    ));
    while let Some(chunk) = next_chunk(&mut response).await? {
        if body.len().saturating_add(chunk.len()) > crate::site::MAX_SITE_JSON_BYTES {
            return Err(FetchError::Site {
                site,
                error: "site response exceeds JSON size cap".into(),
            });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(bytes::Bytes::from(body))
}

/// `localhost` (and anything under it) plus the mDNS `.local` suffix.
fn is_local_name(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name == "localhost" || name.ends_with(".localhost") || name.ends_with(".local")
}

fn host_matches_suffix(name: &str, suffix: &str) -> bool {
    name == suffix
        || name
            .strip_suffix(suffix)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Media is fetched only from the CDN families declared by the registered site
/// adapters ([`super::Site::media_host_suffixes`]). IP literals are rejected as
/// well: a public IP is not a member of that allowlist, and accepting one would
/// turn the bot into a generic proxy.
fn media_host_allowed(name: &str) -> bool {
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    SITES.iter().any(|site| {
        site.media_host_suffixes()
            .iter()
            .any(|suffix| host_matches_suffix(&name, suffix))
    })
}

fn media_url_allowed(url: &url::Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    matches!(url.host(), Some(url::Host::Domain(name)) if !is_local_name(name) && media_host_allowed(name))
}

/// Prepares a media download: refuses a URL outside the CDN allowlist
/// ([`FetchError::Blocked`], permanent — the same URL would be refused again),
/// then applies every site's media-header rule (pixiv's `Referer` for pximg.net
/// hotlink protection; sites contribute via `media_headers(url)`, so the
/// central download code carries no other per-site logic). One choke point so
/// every download path gets both.
fn media_request(url: &str) -> Result<reqwest::RequestBuilder, FetchError> {
    let parsed = url::Url::parse(url).map_err(|e| {
        log::warn!("media url is not a url: {e}");
        FetchError::Blocked
    })?;
    if !media_url_allowed(&parsed) {
        log::warn!(
            "refusing media URL outside the CDN allowlist (scheme={}, host={})",
            parsed.scheme(),
            parsed.host_str().unwrap_or("<none>")
        );
        return Err(FetchError::Blocked);
    }
    let mut request = MEDIA_CLIENT.get(parsed);
    for site in SITES.iter() {
        if let Some(headers) = site.media_headers(url) {
            for (name, value) in headers {
                request = request.header(name, value);
            }
        }
    }
    Ok(request)
}

/// Maps a media-download error during local transcoding/preparation:
/// preserves retryable network / rate-limit / transient / IO failures so the
/// outer fetch loop retries them (keeping `Retry-After` on 429), while folding
/// permanent download errors into [`FetchError::MediaPrep`].
pub(crate) fn map_media_download_error(context: &str, err: FetchError) -> FetchError {
    match err {
        e @ (FetchError::Http(_) | FetchError::RateLimited { .. }) => e,
        FetchError::Transient(msg) => FetchError::Transient(format!("{context}: {msg}")),
        FetchError::Io(io) => FetchError::Transient(format!("{context}: {io}")),
        other => FetchError::MediaPrep(format!("{context}: {other}")),
    }
}

async fn start_media_download(url: &str, max_bytes: u64) -> Result<reqwest::Response, FetchError> {
    let response = send_download(media_request(url)?).await?;
    if let Some(len) = response.content_length()
        && len > max_bytes
    {
        return Err(FetchError::TooLarge);
    }
    Ok(response)
}

enum ChunkSink<'a> {
    Memory(&'a mut Vec<u8>),
    File {
        writer: tokio::io::BufWriter<&'a mut tokio::fs::File>,
        head: [u8; 16],
        head_len: usize,
    },
}

impl ChunkSink<'_> {
    async fn push(&mut self, chunk: &[u8]) -> Result<(), FetchError> {
        use tokio::io::AsyncWriteExt;
        match self {
            Self::Memory(buf) => {
                buf.extend_from_slice(chunk);
                Ok(())
            }
            Self::File {
                writer,
                head,
                head_len,
            } => {
                if *head_len < head.len() {
                    let take = (head.len() - *head_len).min(chunk.len());
                    head[*head_len..*head_len + take].copy_from_slice(&chunk[..take]);
                    *head_len += take;
                }
                writer.write_all(chunk).await.map_err(FetchError::Io)
            }
        }
    }
}

async fn stream_response_chunks(
    mut response: reqwest::Response,
    max_bytes: u64,
    total_timeout: Duration,
    sink: &mut ChunkSink<'_>,
) -> Result<u64, FetchError> {
    let mut total: u64 = 0;
    let started = std::time::Instant::now();
    while let Some(chunk) = next_chunk(&mut response).await? {
        if started.elapsed() > total_timeout {
            return Err(download_too_slow(total_timeout));
        }
        total = total.saturating_add(chunk.len() as u64);
        if total > max_bytes {
            return Err(FetchError::TooLarge);
        }
        sink.push(&chunk).await?;
    }
    Ok(total)
}

/// Downloads a media file with a hard size cap: the body is streamed and the
/// download aborts with [`FetchError::TooLarge`] the moment the cap is
/// crossed (or when a declared Content-Length already exceeds it). Keeps the
/// bot from buffering arbitrarily large bodies into memory — the size check
/// the bot's upload fallback needs is the one here, not a probe of its own.
///
/// This is the bot's download path for the upload fallback: when Telegram
/// cannot fetch a media URL itself (hotlink protection), the bot downloads
/// the file and uploads it via multipart. Site-appropriate headers come from
/// each site's `media_headers` (pixiv image hosts need `Referer`).
///
/// `total` is this caller's whole-transfer budget. The bot's upload fallback
/// holds a prep slot (and its memory reservation) while this runs, so it
/// passes a shorter one of its own; bsky's in-fetch segments take the
/// generous [`super::DOWNLOAD_TOTAL_TIMEOUT`].
pub async fn download_media_limited(
    url: &str,
    max_bytes: u64,
    total: Duration,
) -> Result<bytes::Bytes, FetchError> {
    let response = start_media_download(url, max_bytes).await?;
    let mut buf = Vec::with_capacity(prealloc_capacity(response.content_length(), max_bytes));
    let mut sink = ChunkSink::Memory(&mut buf);
    stream_response_chunks(response, max_bytes, total, &mut sink).await?;
    Ok(bytes::Bytes::from(buf))
}

/// Result of streaming a media download directly to a file: total bytes
/// written plus up to the first 16 bytes of the body so callers can sniff the
/// format/extension without reading the file back or buffering it in RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamedDownload {
    pub bytes_written: u64,
    pub head: [u8; 16],
    pub head_len: usize,
}

impl StreamedDownload {
    pub fn head_bytes(&self) -> &[u8] {
        &self.head[..self.head_len]
    }
}

/// Streams a download to `out` under a caller-chosen `total_timeout`, aborting
/// with [`FetchError::TooLarge`] the moment the body crosses `max_bytes` (or
/// when a declared Content-Length already exceeds it). Unlike
/// [`download_media_limited`] the body is never buffered in memory — used for
/// large files (pixiv ugoira frame zips, fallback videos/animations) that would
/// otherwise spike RAM. Writes are coalesced through a 256 KiB `BufWriter` so
/// small TLS chunks do not trigger a `spawn_blocking` write each.
pub async fn download_media_to_file_with_timeout(
    url: &str,
    max_bytes: u64,
    total_timeout: Duration,
    out: &mut tokio::fs::File,
) -> Result<StreamedDownload, FetchError> {
    use tokio::io::{AsyncWriteExt, BufWriter};
    let response = start_media_download(url, max_bytes).await?;
    let mut sink = ChunkSink::File {
        writer: BufWriter::with_capacity(FILE_WRITE_BUFFER_BYTES, out),
        head: [0u8; 16],
        head_len: 0,
    };
    let total = stream_response_chunks(response, max_bytes, total_timeout, &mut sink).await?;
    let ChunkSink::File {
        mut writer,
        head,
        head_len,
    } = sink
    else {
        unreachable!("file sink stays a file sink");
    };
    writer.flush().await.map_err(FetchError::Io)?;
    Ok(StreamedDownload {
        bytes_written: total,
        head,
        head_len,
    })
}

/// Streams a download to `out` with the default in-fetch total timeout
/// ([`DOWNLOAD_TOTAL_TIMEOUT`]). Returns the number of bytes written.
pub async fn download_media_to_file(
    url: &str,
    max_bytes: u64,
    out: &mut tokio::fs::File,
) -> Result<u64, FetchError> {
    Ok(
        download_media_to_file_with_timeout(url, max_bytes, DOWNLOAD_TOTAL_TIMEOUT, out)
            .await?
            .bytes_written,
    )
}

/// Streams `url` directly into a newly created temp file carrying
/// [`crate::TEMP_FILE_PREFIX`] and `suffix`, returning the temp file handle
/// once the transfer completes within `max_bytes`.
pub(crate) async fn download_to_temp_file(
    url: &str,
    suffix: &str,
    max_bytes: u64,
) -> Result<tempfile::NamedTempFile, FetchError> {
    let file = tempfile::Builder::new()
        .prefix(crate::TEMP_FILE_PREFIX)
        .suffix(suffix)
        .tempfile()
        .map_err(FetchError::Io)?;
    let mut out = tokio::fs::File::from_std(file.as_file().try_clone().map_err(FetchError::Io)?);
    download_media_to_file(url, max_bytes, &mut out).await?;
    drop(out);
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::site::{Fetched, pixiv};

    #[test]
    fn media_urls_outside_the_allowlist_are_refused() {
        for url in [
            "http://127.0.0.1:9/x",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]:9/x",
            "https://1.1.1.1/x",
            "https://[2606:4700::1111]/x",
            "https://localhost/",
            "https://prompt.localhost/x",
            "https://printer.local/x",
            "https://example.com/a",
            "https://evilpximg.net/a",
            "https://evil.pximg.net.attacker.example/a",
            "https://evil.bilivideo.com.attacker.example/a",
            "file:///etc/passwd",
            "gopher://example.com/1",
        ] {
            let parsed = url::Url::parse(url).unwrap();
            assert!(!media_url_allowed(&parsed), "{url}");
        }
        for url in [
            "https://i.pximg.net/img-original/img/1.jpg",
            "https://cdn.bsky.app/img/feed_thumbnail/plain/x",
            "https://pbs.twimg.com/media/1.jpg",
            "https://media.misskeyusercontent.jp/io/1.jpg",
            "https://i0.hdslb.com/bfs/1.jpg",
            "https://upos-sz-mirrorcos.bilivideo.com/upgcxcode/1.mp4",
            "https://upos-sz-mirrorali.bilivideo.cn/upgcxcode/1.mp4",
            "https://cdn.donmai.us/original/ab/cd/1.png",
            "https://img3.gelbooru.com/images/ab/cd/1.png",
            "https://video-cdn3.gelbooru.com/images/ab/cd/1.mp4",
            "https://files.yande.re/image/ab/1.png",
            "https://assets.yande.re/data/preview/ab/1.jpg",
            "https://konachan.com/image/ab/1.png",
            "https://konachan.net/sample/ab/1.jpg",
        ] {
            let parsed = url::Url::parse(url).unwrap();
            assert!(media_url_allowed(&parsed), "{url}");
        }
    }

    #[tokio::test]
    async fn a_download_from_a_refused_host_is_blocked() {
        // Refused on the URL alone: nothing has to be listening (or leaking) at
        // the metadata endpoint for this to hold, and the class is permanent so
        // the send path does not retry it.
        for url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:9/secret",
            "http://8.8.8.8/x",
        ] {
            let err = download_media_limited(url, u64::MAX, DOWNLOAD_TOTAL_TIMEOUT)
                .await
                .unwrap_err();
            assert!(matches!(err, FetchError::Blocked), "{url}: got {err:?}");
        }
        // A malformed URL is refused the same way instead of becoming a
        // retryable transport error.
        assert!(matches!(
            download_media_limited("not a url", u64::MAX, DOWNLOAD_TOTAL_TIMEOUT)
                .await
                .unwrap_err(),
            FetchError::Blocked
        ));
    }

    #[tokio::test]
    #[ignore = "live network: requires PIXIV_REFRESH_TOKEN and i.pximg.net"]
    async fn live_download_media_pixiv_original_with_referer() {
        // Proves the Referer header is attached for i.pximg.net: a header-less
        // GET to a pixiv original URL is rejected with 403. `#[ignore]` as
        // well as the token gate: this hit the CDN on every `cargo test
        // --workspace` in a token-exported shell (and flaked on a CDN body
        // timeout there), and the `live_` name puts it inside the CI live
        // job's `--ignored live` filter. Empty-string check too: an unset CI
        // secret arrives as "" (GitHub Actions), which would otherwise run
        // the test tokenless and fail — the `SKIP` prefix is what the live
        // job greps to tell a skip from a pass.
        if std::env::var("PIXIV_REFRESH_TOKEN")
            .ok()
            .filter(|s| !s.is_empty())
            .is_none()
        {
            eprintln!("SKIP (no PIXIV_REFRESH_TOKEN): not running the pixiv download test");
            return;
        }
        let illustration = pixiv::fetch(126839080).await.unwrap();
        let fetched: Fetched = illustration.into();
        let url = match fetched.media.first() {
            Some(media @ crate::media::Media::Illustration { .. }) => media.url().to_string(),
            other => panic!("expected illustration media, got {other:?}"),
        };
        assert!(url.contains("i.pximg.net"));
        let bytes = download_media_limited(&url, u64::MAX, DOWNLOAD_TOTAL_TIMEOUT)
            .await
            .unwrap();
        assert!(!bytes.is_empty());
    }

    #[test]
    fn redirect_policy_only_applies_cdn_allowlist_to_media_client() {
        for api_url in [
            "https://x.com/i/api/graphql/TweetDetail",
            "https://api.bilibili.com/x/polymer/web-dynamic/v1/detail",
            "https://app-api.pixiv.net/v1/illust/detail",
        ] {
            let parsed = url::Url::parse(api_url).unwrap();
            assert!(
                redirect_url_allowed(&parsed, false),
                "{api_url} should be allowed for site client"
            );
            assert!(
                !redirect_url_allowed(&parsed, true),
                "{api_url} should be blocked for media client"
            );
        }
        for unsafe_url in [
            "http://localhost/secret",
            "http://sub.localhost/secret",
            "http://service.local/secret",
            "http://127.0.0.1/secret",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://192.168.1.1/admin",
            "http://100.64.0.1/cgnat",
            "http://[::1]/secret",
            "http://[fe80::1]/secret",
            "http://[fc00::1]/secret",
            "http://[::ffff:127.0.0.1]/secret",
            "file:///etc/passwd",
        ] {
            let parsed = url::Url::parse(unsafe_url).unwrap();
            assert!(!redirect_url_allowed(&parsed, false), "{unsafe_url}");
            assert!(!redirect_url_allowed(&parsed, true), "{unsafe_url}");
        }
    }

    #[test]
    fn prealloc_capacity_respects_bounds_and_untrusted_content_length() {
        assert_eq!(prealloc_capacity(None, 1024), 0);
        assert_eq!(prealloc_capacity(Some(512), 1024), 512);
        assert_eq!(prealloc_capacity(Some(4096), 1024), 1024);
        assert_eq!(
            prealloc_capacity(Some(50 * 1024 * 1024), u64::MAX),
            MAX_PREALLOC_BYTES
        );
    }

    #[test]
    fn media_request_attaches_site_headers_only_for_matching_cdns() {
        let pximg = media_request("https://i.pximg.net/img-original/img/1.jpg")
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(
            pximg.headers().get("referer").and_then(|v| v.to_str().ok()),
            Some("https://www.pixiv.net/")
        );

        let twimg = media_request("https://pbs.twimg.com/media/1.jpg")
            .unwrap()
            .build()
            .unwrap();
        assert!(twimg.headers().get("referer").is_none());
    }

    #[test]
    fn map_media_download_error_preserves_retryable_and_folds_permanent() {
        assert!(matches!(
            map_media_download_error(
                "ctx",
                FetchError::RateLimited {
                    site: "media",
                    retry_after_secs: 15,
                }
            ),
            FetchError::RateLimited {
                site: "media",
                retry_after_secs: 15,
            }
        ));
        assert!(matches!(
            map_media_download_error("ctx", FetchError::Transient("stalled".into())),
            FetchError::Transient(msg) if msg == "ctx: stalled"
        ));
        assert!(matches!(
            map_media_download_error("ctx", FetchError::Io(std::io::Error::other("disk full"))),
            FetchError::Transient(msg) if msg.contains("ctx:") && msg.contains("disk full")
        ));
        for perm in [
            FetchError::Blocked,
            FetchError::TooLarge,
            FetchError::NotFound,
        ] {
            assert!(
                matches!(map_media_download_error("ctx", perm), FetchError::MediaPrep(msg) if msg.starts_with("ctx: "))
            );
        }
    }

    #[tokio::test]
    async fn chunk_sink_file_captures_first_16_bytes_across_chunks() {
        use tokio::io::AsyncWriteExt;
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let mut file = tokio::fs::File::from_std(tmp.as_file().try_clone().unwrap());
        let mut sink = ChunkSink::File {
            writer: tokio::io::BufWriter::new(&mut file),
            head: [0u8; 16],
            head_len: 0,
        };
        sink.push(b"012345").await.unwrap();
        sink.push(b"6789ABCDEF").await.unwrap();
        sink.push(b"GHIJ").await.unwrap();
        let ChunkSink::File {
            mut writer,
            head,
            head_len,
        } = sink
        else {
            unreachable!();
        };
        writer.flush().await.unwrap();
        let streamed = StreamedDownload {
            bytes_written: 20,
            head,
            head_len,
        };
        assert_eq!(streamed.head_bytes(), b"0123456789ABCDEF");
        assert_eq!(std::fs::read(tmp.path()).unwrap(), b"0123456789ABCDEFGHIJ");
    }

    /// Spawns a single-request raw HTTP responder on loopback for offline
    /// response-streaming and redirect tests.
    fn spawn_raw_http_once(raw_response: Vec<u8>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req = [0u8; 1024];
                let _ = stream.read(&mut req);
                let _ = stream.write_all(&raw_response);
                let _ = stream.flush();
            }
        });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn send_json_response_enforces_size_cap_and_reads_valid_body() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Valid body passes through intact.
        let url = spawn_raw_http_once(
            b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{\"ok\": 1}"
                .to_vec(),
        );
        let resp = client.get(&url).send().await.unwrap();
        let bytes = send_json_response(resp, "test").await.unwrap();
        assert_eq!(&bytes[..], b"{\"ok\": 1}");

        // 2. Declared Content-Length above MAX_SITE_JSON_BYTES fails immediately.
        let over_cl = crate::site::MAX_SITE_JSON_BYTES + 1;
        let url = spawn_raw_http_once(
            format!("HTTP/1.1 200 OK\r\nContent-Length: {over_cl}\r\nConnection: close\r\n\r\n")
                .into_bytes(),
        );
        let resp = client.get(&url).send().await.unwrap();
        assert!(matches!(
            send_json_response(resp, "test").await,
            Err(FetchError::Site { site: "test", .. })
        ));

        // 3. Undeclared length exceeding cap aborts while streaming.
        let mut streamed = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        streamed.resize(streamed.len() + crate::site::MAX_SITE_JSON_BYTES + 64, b'a');
        let url = spawn_raw_http_once(streamed);
        let resp = client.get(&url).send().await.unwrap();
        assert!(matches!(
            send_json_response(resp, "test").await,
            Err(FetchError::Site { site: "test", .. })
        ));
    }

    #[tokio::test]
    async fn stream_response_chunks_enforces_size_and_total_timeout() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // 1. Exceeding max_bytes aborts with TooLarge.
        let url = spawn_raw_http_once(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n0123456789abcdef".to_vec(),
        );
        let resp = client.get(&url).send().await.unwrap();
        let mut buf = Vec::new();
        let mut sink = ChunkSink::Memory(&mut buf);
        assert!(matches!(
            stream_response_chunks(resp, 8, Duration::from_secs(5), &mut sink).await,
            Err(FetchError::TooLarge)
        ));

        // 2. Zero total_timeout trips download_too_slow once a chunk arrives.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req = [0u8; 512];
                let _ = stream.read(&mut req);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
                let _ = stream.flush();
                std::thread::sleep(Duration::from_millis(15));
                let _ = stream.write_all(b"late-chunk");
                let _ = stream.flush();
            }
        });
        let resp = client.get(format!("http://{addr}/")).send().await.unwrap();
        let mut buf = Vec::new();
        let mut sink = ChunkSink::Memory(&mut buf);
        let err = stream_response_chunks(resp, 1024, Duration::from_millis(1), &mut sink)
            .await
            .unwrap_err();
        assert!(matches!(err, FetchError::Transient(msg) if msg.contains("exceeded")));
    }

    #[tokio::test]
    async fn blocked_redirect_unwraps_into_permanent_fetch_error_blocked() {
        let url = spawn_raw_http_once(
            b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        );
        let client = build_client(Some(Duration::from_secs(5)), false);
        let reqwest_err = client.get(&url).send().await.unwrap_err();
        let fetch_err = FetchError::from(reqwest_err);
        assert!(
            matches!(fetch_err, FetchError::Blocked),
            "expected FetchError::Blocked, got {fetch_err:?}"
        );
    }

    #[tokio::test]
    async fn status_error_parses_retry_after_header() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        let url_secs = spawn_raw_http_once(
            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After:  25 \r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        );
        let resp = client.get(&url_secs).send().await.unwrap();
        assert!(matches!(
            crate::site::status_error("x", &resp),
            FetchError::RateLimited {
                site: "x",
                retry_after_secs: 25
            }
        ));

        // HTTP-date Retry-After is ignored and falls back to plain Transient.
        let url_date = spawn_raw_http_once(
            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: Wed, 21 Oct 2026 07:28:00 GMT\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec(),
        );
        let resp = client.get(&url_date).send().await.unwrap();
        assert!(matches!(
            crate::site::status_error("x", &resp),
            FetchError::Transient(_)
        ));
    }

    #[test]
    fn is_local_ip_covers_all_non_global_ipv4_and_ipv6_ranges() {
        let local_ips = [
            // IPv4: 0.0.0.0/8, loopback, private, link-local, CGNAT
            "0.0.0.0",
            "0.0.0.1",
            "0.255.255.255",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.0.1",
            // IPv4: IETF protocol, documentation, 6to4 relay, benchmarking, multicast, reserved
            "192.0.0.1",
            "192.0.0.254",
            "192.0.2.1",
            "192.88.99.1",
            "198.18.0.1",
            "198.19.255.254",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            // IPv6: unspecified, loopback, IPv4-compatible ::/96, IPv4-mapped, IPv4-translated
            "::",
            "::1",
            "::127.0.0.1",
            "::8.8.8.8",
            "::ffff:127.0.0.1",
            "::ffff:0.0.0.1",
            "::ffff:198.18.0.1",
            "::ffff:240.0.0.1",
            "::ffff:0:127.0.0.1",
            // IPv6: discard, NAT64 well-known & local-use, Teredo, benchmarking, ORCHID, doc, 6to4
            "100::1",
            "64:ff9b::1.1.1.1",
            "64:ff9b::127.0.0.1",
            "64:ff9b:1::1",
            "2001::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "2001:db8::1",
            "2002:7f00:1::1",
            // IPv6: ULA, link-local, site-local, multicast
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "feff::1",
            "ff02::1",
        ];
        for raw in local_ips {
            let ip: std::net::IpAddr = raw.parse().unwrap();
            assert!(
                is_local_ip(ip),
                "expected {raw} to be rejected as local/non-global"
            );
        }

        let public_ips = [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.0",
            "192.0.1.1",
            "198.17.255.255",
            "198.20.0.0",
            "223.255.255.255",
            "::ffff:8.8.8.8",
            "2001:4860:4860::8888",
            "2606:4700::1111",
            "2a00:1450:4001::1",
        ];
        for raw in public_ips {
            let ip: std::net::IpAddr = raw.parse().unwrap();
            assert!(!is_local_ip(ip), "expected {raw} to be allowed as global");
        }
    }

    #[tokio::test]
    async fn public_dns_resolver_rejects_local_names_and_resolved_local_ips() {
        use std::net::{IpAddr, SocketAddr};

        let resolver = PublicDnsResolver::new(Vec::new());

        // Local hostnames are rejected immediately without touching the network.
        for host in ["localhost", "sub.localhost", "printer.local"] {
            let err = resolver
                .resolve_host(host.to_string())
                .await
                .err()
                .expect("local hostname must be rejected");
            assert!(
                matches!(err.downcast_ref::<FetchError>(), Some(FetchError::Blocked)),
                "{host}: got {err:?}"
            );
        }

        // Any resolved local/non-global IP (including mixed public + local sets) is blocked.
        let public_addr = SocketAddr::new(IpAddr::from([93, 184, 216, 34]), 443);
        let local_addr = SocketAddr::new(IpAddr::from([169, 254, 169, 254]), 80);
        let nat64_addr = SocketAddr::new("64:ff9b::127.0.0.1".parse().unwrap(), 443);

        assert!(matches!(
            resolver.validate_resolved("rebind.example", vec![local_addr]),
            Err(FetchError::Blocked)
        ));
        assert!(matches!(
            resolver.validate_resolved("rebind.example", vec![public_addr, local_addr]),
            Err(FetchError::Blocked)
        ));
        assert!(matches!(
            resolver.validate_resolved("nat64.example", vec![nat64_addr]),
            Err(FetchError::Blocked)
        ));
        assert!(matches!(
            resolver.validate_resolved("empty.example", vec![]),
            Err(FetchError::Transient(_))
        ));
        assert_eq!(
            resolver
                .validate_resolved("public.example", vec![public_addr])
                .unwrap(),
            vec![public_addr]
        );

        // An operator-configured proxy host is exempted while other hosts remain blocked.
        let proxy_resolver = PublicDnsResolver::new(vec!["proxy.internal.".to_string()]);
        assert_eq!(
            proxy_resolver
                .validate_resolved("proxy.internal", vec![local_addr])
                .unwrap(),
            vec![local_addr]
        );
        assert!(matches!(
            proxy_resolver.validate_resolved("evil.example", vec![local_addr]),
            Err(FetchError::Blocked)
        ));
    }

    #[tokio::test]
    async fn client_dns_block_unwraps_into_permanent_fetch_error_blocked() {
        let client = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(std::sync::Arc::new(PublicDnsResolver::new(Vec::new())))
            .build()
            .unwrap();
        let reqwest_err = client.get("http://localhost/").send().await.unwrap_err();
        let fetch_err = FetchError::from(reqwest_err);
        assert!(
            matches!(fetch_err, FetchError::Blocked),
            "expected FetchError::Blocked from DNS rejection, got {fetch_err:?}"
        );
    }
}
