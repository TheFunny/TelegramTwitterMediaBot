//! Anonymous `bili_ticket` generation and renewal via Bilibili's
//! `GenWebTicket` endpoint.
//!
//! Bilibili's anti-bot checks pair `buvid3`/`buvid4` with a short-lived JWT
//! (`bili_ticket`) issued by `GenWebTicket` using a public HMAC-SHA256 signing
//! key (`"XgwSnGZ1p"`). Keeping this in pure Rust avoids adding crypto crates to
//! `Cargo.lock`, and failures degrade gracefully to `None` so an unavailable
//! ticket endpoint never breaks fetches.

use super::model;
use crate::site::FetchError;
use std::fmt::Write;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TICKET_URL: &str =
    "https://api.bilibili.com/bapis/bilibili.api.ticket.v1.Ticket/GenWebTicket";
const TICKET_KEY_ID: &str = "ec02";
const TICKET_HMAC_KEY: &[u8] = b"XgwSnGZ1p";
const DEFAULT_TTL_SECS: u64 = 259_200; // 3 days
const REFRESH_MARGIN_SECS: u64 = 3_600; // renew 1 hour before expiry
const MIN_VALID_SECS: u64 = 60;

struct CachedTicket {
    token: Arc<str>,
    refresh_at: Instant,
}

static TICKET: RwLock<Option<CachedTicket>> = RwLock::new(None);

/// Pure-Rust SHA-256 (FIPS 180-4 / RFC 6234).
fn sha256(data: &[u8]) -> [u8; 32] {
    #[rustfmt::skip]
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 9 + 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    let mut out = [0u8; 32];
    for (dst, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        *dst = word.to_be_bytes();
    }
    out
}

/// Pure-Rust HMAC-SHA256 (RFC 2104).
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(64 + data.len());
    for &b in &k_block {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(data);
    let inner_hash = sha256(&inner);

    let mut outer = [0u8; 64 + 32];
    for (i, &b) in k_block.iter().enumerate() {
        outer[i] = b ^ 0x5c;
    }
    outer[64..].copy_from_slice(&inner_hash);
    sha256(&outer)
}

fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    let digest = hmac_sha256(key, data);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub(super) fn sign_web_ticket(ts: u64) -> String {
    hmac_sha256_hex(TICKET_HMAC_KEY, format!("ts{ts}").as_bytes())
}

fn ticket_valid_for(created_at: u64, ttl: u64, now_unix: u64) -> Duration {
    let effective_ttl = if ttl > 0 { ttl } else { DEFAULT_TTL_SECS };
    let remaining = if created_at > 0 {
        let exp = created_at.saturating_add(effective_ttl);
        if exp > now_unix {
            exp - now_unix
        } else {
            effective_ttl
        }
    } else {
        effective_ttl
    };
    let valid_secs = if remaining > REFRESH_MARGIN_SECS {
        remaining - REFRESH_MARGIN_SECS
    } else {
        (remaining / 2).max(MIN_VALID_SECS)
    };
    Duration::from_secs(valid_secs)
}

fn parse_web_ticket(resp: &model::WebTicket, now_unix: u64) -> Option<(String, Duration)> {
    if resp.code != 0 {
        return None;
    }
    let data = resp.data.as_ref()?;
    let token = data.ticket.trim();
    if token.is_empty() {
        return None;
    }
    Some((
        token.to_string(),
        ticket_valid_for(data.created_at, data.ttl, now_unix),
    ))
}

pub(super) async fn fetch_web_ticket(
    user_agent: &str,
    referer: &str,
    origin: &str,
) -> Result<Option<(String, Duration)>, FetchError> {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let hexsign = sign_web_ticket(now_unix);
    let ts_str = now_unix.to_string();
    let response = crate::site::CLIENT
        .post(TICKET_URL)
        .header("User-Agent", user_agent)
        .header("Referer", referer)
        .header("Origin", origin)
        .query(&[
            ("key_id", TICKET_KEY_ID),
            ("hexsign", hexsign.as_str()),
            ("context[ts]", ts_str.as_str()),
            ("csrf", ""),
        ])
        .send()
        .await?;
    if !response.status().is_success() {
        return Err(crate::site::status_error("bilibili", &response));
    }
    let ticket: model::WebTicket = crate::site::response_json(response, "bilibili").await?;
    Ok(parse_web_ticket(&ticket, now_unix))
}

fn read_cached_ticket(cache: &RwLock<Option<CachedTicket>>, now: Instant) -> Option<Arc<str>> {
    let guard = cache.read().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .filter(|ticket| now < ticket.refresh_at)
        .map(|ticket| Arc::clone(&ticket.token))
}

fn store_cached_ticket(
    cache: &RwLock<Option<CachedTicket>>,
    token: String,
    refresh_at: Instant,
) -> Option<Arc<str>> {
    let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
    let replace = match guard.as_ref() {
        None => true,
        Some(existing) => existing.refresh_at < refresh_at,
    };
    if replace {
        *guard = Some(CachedTicket {
            token: Arc::from(token),
            refresh_at,
        });
    }
    guard.as_ref().map(|t| Arc::clone(&t.token))
}

/// Returns a cached `bili_ticket` token, refreshing it automatically before
/// expiry. Never holds the lock across the network call; the read fast path
/// shares a lightweight `RwLock` read guard and clones an `Arc<str>`.
pub(super) async fn cached_web_ticket(
    user_agent: &str,
    referer: &str,
    origin: &str,
) -> Option<Arc<str>> {
    if let Some(token) = read_cached_ticket(&TICKET, Instant::now()) {
        return Some(token);
    }
    let (token, valid_for) = match fetch_web_ticket(user_agent, referer, origin).await {
        Ok(Some(res)) => res,
        Ok(None) => return None,
        Err(e) => {
            log::debug!("bilibili web ticket unavailable: {e}");
            return None;
        }
    };
    let refresh_at = Instant::now() + valid_for;
    store_cached_ticket(&TICKET, token, refresh_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::site::bilibili::interface::{ORIGIN, REFERER, USER_AGENT};

    #[test]
    fn hmac_sha256_matches_rfc4231_vectors() {
        // Test Case 1
        assert_eq!(
            hmac_sha256_hex(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // Test Case 2
        assert_eq!(
            hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test Case 6 (key > 64 bytes)
        assert_eq!(
            hmac_sha256_hex(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn sign_web_ticket_matches_expected_digest() {
        assert_eq!(
            sign_web_ticket(1723433820),
            "6c7c9cf83377b5e07ac179dfff8e9db5f718106b33139a01fb1815192677d013"
        );
    }

    #[test]
    fn ticket_valid_for_respects_margin_and_fallbacks() {
        // Standard 3-day TTL issued at `now`: renews 1 hour before expiry.
        assert_eq!(
            ticket_valid_for(1_000, 259_200, 1_000),
            Duration::from_secs(259_200 - 3_600)
        );
        // Nearly expired (1000s remaining): half remaining lifetime.
        assert_eq!(
            ticket_valid_for(1_000, 2_000, 2_000),
            Duration::from_secs(500)
        );
        // Very small remaining time clamps at MIN_VALID_SECS.
        assert_eq!(
            ticket_valid_for(1_000, 1_030, 2_000),
            Duration::from_secs(MIN_VALID_SECS)
        );
        // Zero TTL falls back to DEFAULT_TTL_SECS.
        assert_eq!(
            ticket_valid_for(1_000, 0, 1_000),
            Duration::from_secs(DEFAULT_TTL_SECS - REFRESH_MARGIN_SECS)
        );
        // Zero created_at uses effective_ttl directly.
        assert_eq!(
            ticket_valid_for(0, 10_000, 5_000),
            Duration::from_secs(10_000 - REFRESH_MARGIN_SECS)
        );
        // Skewed clock (created_at + ttl <= now) falls back to effective_ttl.
        assert_eq!(
            ticket_valid_for(1_000, 7_200, 9_000),
            Duration::from_secs(7_200 - REFRESH_MARGIN_SECS)
        );
    }

    #[test]
    fn parse_web_ticket_handles_valid_and_invalid_responses() {
        let valid: model::WebTicket = serde_json::from_value(serde_json::json!({
            "code": 0,
            "data": {
                "ticket": "  jwt.token.here  ",
                "created_at": 1_700_000_000_u64,
                "ttl": 259_200_u64
            }
        }))
        .unwrap();
        assert_eq!(
            parse_web_ticket(&valid, 1_700_000_000),
            Some((
                "jwt.token.here".to_string(),
                Duration::from_secs(259_200 - 3_600)
            ))
        );

        for bad in [
            serde_json::json!({ "code": -400, "data": { "ticket": "abc", "created_at": 1, "ttl": 100 } }),
            serde_json::json!({ "code": 0, "data": { "ticket": "   ", "created_at": 1, "ttl": 100 } }),
            serde_json::json!({ "code": 0 }),
        ] {
            let parsed: model::WebTicket = serde_json::from_value(bad).unwrap();
            assert_eq!(parse_web_ticket(&parsed, 1), None);
        }
    }

    #[test]
    fn ticket_cache_hits_before_refresh_and_keeps_fresher_entry() {
        let cache = RwLock::new(None);
        let now = Instant::now();
        assert!(read_cached_ticket(&cache, now).is_none());

        let first = store_cached_ticket(&cache, "tok-1".into(), now + Duration::from_secs(60))
            .expect("first token stored");
        assert_eq!(first.as_ref(), "tok-1");

        // Live hit shares the same Arc<str> allocation.
        let hit = read_cached_ticket(&cache, now + Duration::from_secs(59)).expect("cache hit");
        assert!(Arc::ptr_eq(&first, &hit));

        // At/past refresh_at is treated as expired.
        assert!(read_cached_ticket(&cache, now + Duration::from_secs(60)).is_none());

        // An older expiry must not overwrite a fresher cached ticket.
        let kept = store_cached_ticket(&cache, "tok-old".into(), now + Duration::from_secs(30))
            .expect("keeps fresher token");
        assert_eq!(kept.as_ref(), "tok-1");

        // A strictly fresher expiry replaces the old ticket.
        let newer = store_cached_ticket(&cache, "tok-2".into(), now + Duration::from_secs(120))
            .expect("replaces with fresher token");
        assert_eq!(newer.as_ref(), "tok-2");
    }

    #[tokio::test]
    #[ignore = "live network: requires outbound HTTPS to api.bilibili.com"]
    async fn live_web_ticket_yields_token() {
        let (token, valid_for) = fetch_web_ticket(USER_AGENT, REFERER, ORIGIN)
            .await
            .unwrap()
            .expect("GenWebTicket returned no token");
        assert!(!token.is_empty());
        assert!(valid_for >= Duration::from_secs(MIN_VALID_SECS));
    }
}
