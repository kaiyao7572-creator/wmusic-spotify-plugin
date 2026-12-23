//! The unofficial web-player sign-in: everything that can rotate, in one place.
//!
//! Measured live against `open.spotify.com` on 2026-12-14 (UTC):
//!
//! * `GET /api/token?reason=init&productType=web_player` mints a web-player
//!   token for the `sp_dc` cookie. The old `/get_access_token` is gone (the CDN
//!   answers 403 `URL Blocked`).
//! * The endpoint wants the web player's TOTP: `totp` (six digits, 30 s steps,
//!   HMAC-SHA1), `totpServer` (the same code for `/api/server-time`, which
//!   returns epoch seconds) and `totpVer`. The live bundle listed versions
//!   61, 60 and 59 and sends 61; a stale version answers
//!   `{"totpVerExpired": "..."}` instead of a token.
//! * The secret is stored obfuscated: each character code is XORed with
//!   `(index % 33) + 9`, the decimal codes are joined, and the UTF-8 bytes of
//!   that digit string are the HMAC key ([`totp_key`]).
//! * `api.spotify.com/v1` answers a web-player token with 429
//!   `QUOTA_EXCEEDED`, signed in or not (Spotify closed that door in December
//!   2025), so quick mode reads the library through the web player's own
//!   GraphQL and the persisted-query hashes below.
//!
//! [`WEB_API`] is the one structure to edit when Spotify rotates any of it.
//! A refusal is reported as [`Mint::Broken`]; the client stores `quick_broken`
//! as a hint and returns one plain "try again later" line, and the next
//! sign-in retries the flow. A rotation is an inconvenience, never a lock.
//! Nothing here is a user secret: the TOTP key is public in every web player
//! bundle.

use crate::host::{Host, HttpRequest, Method};
use serde_json::Value;

/// The sign-in page the host's window opens. `continue` brings the window
/// back to the web player, which is where `sp_dc` is set on `.spotify.com`.
pub const LOGIN_URL: &str =
    "https://accounts.spotify.com/en/login?continue=https%3A%2F%2Fopen.spotify.com%2F";
/// The one cookie the quick path needs, set by a normal Spotify login.
pub const COOKIE: &str = "sp_dc";
/// The cookie's site; the host door only returns cookies for this domain.
pub const COOKIE_DOMAIN: &str = "spotify.com";

const SERVER_TIME: &str = "https://open.spotify.com/api/server-time";
const TOKEN: &str = "https://open.spotify.com/api/token";
/// The web player's GraphQL endpoint (its own name: Pathfinder).
pub const QUERY: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
/// Sent on every web request: the endpoints refuse requests without a browser
/// user agent.
pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Every value read from the live web player that can change under us.
pub struct WebApi {
    /// `totpVer` and the secret that signs the code.
    pub totp_version: u32,
    pub totp_secret: &'static str,
    /// Persisted-query hashes, as `web-player.<hash>.js` carried them.
    pub library: &'static str,
    pub liked: &'static str,
    pub playlist: &'static str,
}

/// Read from `web-player.630c22ed.js` and the live `/api/token` on
/// 2026-12-14. If Spotify rotates these, quick sign-in fails closed and the
/// official Client-ID card takes over; update this block and the host door
/// list (if a domain changed) to restore it.
pub const WEB_API: WebApi = WebApi {
    totp_version: 61,
    totp_secret: ",7/*F(\"rLJ2oxaKL^f+E1xvP@N",
    library: "83c39c86ce0bd2f045ba068154ef1bf7a75483951fa1c7f1bf28a77b9540f38c",
    liked: "087278b20b743578a6262c2b0b4bcd20d879c503cc359a2285baf083ef944240",
    playlist: "9d10e82a075b6d371a5a8161fc8b1b802ca55971d52bb79d127a0251a432c57e",
};

/// What one attempt at minting a web token produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mint {
    /// A token and, when the reply carried it, its deadline (Unix seconds).
    Token {
        access: String,
        expires_at: Option<i64>,
        user: Option<String>,
    },
    /// The cookie is no sign-in any more (too old, or signed out elsewhere).
    SignedOut,
    /// Spotify refused in a way that means the flow changed: fall back.
    Broken(String),
    /// Rate limit, server error or no clock: try again later.
    Later(String),
}

/// Exchange `sp_dc` for a web-player token.
///
/// `Err` is a host-door failure (network, capability). A refusal by Spotify is
/// always reported in [`Mint`], so the caller can tell "changed" from "try
/// again" and only the first disables quick mode.
pub fn mint<H: Host>(host: &mut H, sp_dc: &str) -> Result<Mint, String> {
    if sp_dc.is_empty() || !sp_dc.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Ok(Mint::Broken("the stored sign-in cookie is unusable".into()));
    }
    let Some(now) = server_time(host)? else {
        return Ok(Mint::Later(
            "Spotify's clock could not be read, so the sign-in code cannot be made".into(),
        ));
    };
    let code = totp(&totp_key(WEB_API.totp_secret), now.saturating_mul(1000));
    let url = format!(
        "{TOKEN}?reason=init&productType=web_player&totp={code}&totpServer={code}&totpVer={}",
        WEB_API.totp_version
    );
    let response = host.http(HttpRequest {
        method: Method::Get,
        url,
        headers: vec![
            ("Cookie".to_string(), format!("{COOKIE}={sp_dc}")),
            ("Accept".to_string(), "application/json".to_string()),
            ("Referer".to_string(), "https://open.spotify.com/".to_string()),
            ("Origin".to_string(), "https://open.spotify.com".to_string()),
            ("User-Agent".to_string(), USER_AGENT.to_string()),
        ],
        body: None,
    })?;

    let json: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    if json.get("totpVerExpired").is_some() {
        return Ok(Mint::Broken(format!(
            "the web player moved past token version {}",
            WEB_API.totp_version
        )));
    }
    // A cookie that Spotify does not know (seen live on 2026-12-22).
    if response.status == 401 {
        return Ok(Mint::SignedOut);
    }
    if !(200..=299).contains(&response.status) {
        let detail = format!("HTTP {}", response.status);
        return Ok(if response.status == 429 || response.status >= 500 {
            Mint::Later(format!("Spotify is rate-limiting the sign-in ({detail})"))
        } else {
            Mint::Broken(format!("the token endpoint refused the sign-in ({detail})"))
        });
    }
    let access = json
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if access.is_empty() {
        return Ok(Mint::Broken("the token reply carried no token".into()));
    }
    if json.get("isAnonymous").and_then(Value::as_bool) == Some(true) {
        return Ok(Mint::SignedOut);
    }
    let expires_at = json
        .get("accessTokenExpirationTimestampMs")
        .and_then(Value::as_i64)
        .map(|millis| millis / 1000);
    let user = json
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string);
    Ok(Mint::Token {
        access,
        expires_at,
        user,
    })
}

/// Spotify's clock, in Unix seconds. The sandbox has no clock of its own, so
/// this is also how the TOTP knows which 30-second step it is in.
fn server_time<H: Host>(host: &mut H) -> Result<Option<i64>, String> {
    let response = host.http(HttpRequest {
        method: Method::Get,
        url: SERVER_TIME.to_string(),
        headers: vec![
            ("Accept".to_string(), "application/json".to_string()),
            ("Referer".to_string(), "https://open.spotify.com/".to_string()),
            ("User-Agent".to_string(), USER_AGENT.to_string()),
        ],
        body: None,
    })?;
    if !(200..=299).contains(&response.status) {
        return Ok(None);
    }
    let Ok(value) = serde_json::from_str::<Value>(&response.body) else {
        return Ok(None);
    };
    let Some(raw) = value.get("serverTime").and_then(Value::as_i64) else {
        return Ok(None);
    };
    if raw <= 0 {
        return Ok(None);
    }
    // Seconds today; tolerated as milliseconds if the unit ever changes.
    Ok(Some(if raw > 100_000_000_000 {
        raw / 1000
    } else {
        raw
    }))
}

/// The web player's obfuscated secret as the HMAC key it really is: each
/// character code XOR `(index % 33) + 9`, decimal, joined, UTF-8.
pub fn totp_key(secret: &str) -> Vec<u8> {
    let mut digits = String::with_capacity(secret.len() * 2);
    for (index, character) in secret.chars().enumerate() {
        let mixed = (character as u32) ^ (((index as u32) % 33) + 9);
        digits.push_str(&mixed.to_string());
    }
    digits.into_bytes()
}

/// Six digits for the 30-second step containing `unix_ms` (RFC 6238, SHA-1).
pub fn totp(key: &[u8], unix_ms: i64) -> String {
    let counter = u64::try_from(unix_ms).unwrap_or(0) / 1000 / 30;
    let mac = hmac_sha1(key, &counter.to_be_bytes());
    let offset = usize::from(mac[19] & 0x0f);
    let code = (u32::from(mac[offset] & 0x7f) << 24
        | u32::from(mac[offset + 1]) << 16
        | u32::from(mac[offset + 2]) << 8
        | u32::from(mac[offset + 3]))
        % 1_000_000;
    format!("{code:06}")
}

/// SHA-1 (FIPS 180-4). Only the TOTP needs it; the crate's PKCE uses SHA-256
/// from `sha2`, and this keeps the web flow free of another dependency.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut digest = [0x6745_2301u32, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut message = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_be_bytes());

    for chunk in message.as_chunks::<64>().0 {
        let mut words = [0u32; 80];
        for (index, word) in words.iter_mut().take(16).enumerate() {
            let at = index * 4;
            *word = u32::from_be_bytes([chunk[at], chunk[at + 1], chunk[at + 2], chunk[at + 3]]);
        }
        for index in 16..80 {
            words[index] = (words[index - 3]
                ^ words[index - 8]
                ^ words[index - 14]
                ^ words[index - 16])
                .rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) =
            (digest[0], digest[1], digest[2], digest[3], digest[4]);
        for (index, word) in words.iter().enumerate() {
            let (f, k) = match index {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        digest[0] = digest[0].wrapping_add(a);
        digest[1] = digest[1].wrapping_add(b);
        digest[2] = digest[2].wrapping_add(c);
        digest[3] = digest[3].wrapping_add(d);
        digest[4] = digest[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (index, word) in digest.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// HMAC-SHA1 (RFC 2104).
pub fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..20].copy_from_slice(&sha1(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + message.len());
    inner.extend(block.iter().map(|byte| byte ^ 0x36));
    inner.extend_from_slice(message);
    let inner = sha1(&inner);
    let mut outer = Vec::with_capacity(84);
    outer.extend(block.iter().map(|byte| byte ^ 0x5c));
    outer.extend_from_slice(&inner);
    sha1(&outer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{Host, HttpResponse};
    use std::collections::{BTreeMap, VecDeque};

    #[derive(Default)]
    struct FakeHost {
        replies: VecDeque<HttpResponse>,
        requests: Vec<HttpRequest>,
        logs: Vec<String>,
    }

    impl Host for FakeHost {
        fn http(&mut self, request: HttpRequest) -> Result<HttpResponse, String> {
            self.requests.push(request);
            self.replies
                .pop_front()
                .ok_or_else(|| "fake host ran out of replies".to_string())
        }
        fn storage_get(&mut self, _key: &str) -> Result<Option<String>, String> {
            Ok(None)
        }
        fn storage_put(&mut self, _key: &str, _value: &str) -> Result<(), String> {
            Ok(())
        }
        fn storage_remove(&mut self, _key: &str) -> Result<(), String> {
            Ok(())
        }
        fn random_hex(&mut self, _len: usize) -> Result<String, String> {
            Ok("ab".repeat(32))
        }
        fn oauth_loopback(&mut self, _url: &str) -> Result<BTreeMap<String, String>, String> {
            Ok(BTreeMap::new())
        }
        fn web_login(&mut self) -> Result<BTreeMap<String, String>, String> {
            Ok(BTreeMap::new())
        }
        fn log(&mut self, message: &str) {
            self.logs.push(message.to_string());
        }
    }

    fn reply(status: u16, body: &str) -> HttpResponse {
        HttpResponse {
            status,
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn sha1_matches_the_standard_vectors() {
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        // Long enough to spill into several blocks and to need length padding.
        assert_eq!(
            hex(&sha1(&[b'a'; 1000])),
            "291e9a6c66994949b57ba5e650361e98fc36b1ba"
        );
    }

    #[test]
    fn hmac_matches_rfc2202() {
        assert_eq!(
            hex(&hmac_sha1(&[0x0b; 20], b"Hi There")),
            "b617318655057264e28bc0b6fb378c8ef146be00"
        );
        // A key longer than the block is hashed first.
        assert_eq!(
            hex(&hmac_sha1(&[0xaa; 80], b"Test Using Larger Than Block-Size Key - Hash Key First")),
            "aa4ae5e15272d00e95705637ce8a3b55ed402112"
        );
    }

    #[test]
    fn totp_matches_rfc6238_sha1() {
        let key = b"12345678901234567890";
        assert_eq!(totp(key, 59_000), "287082");
        assert_eq!(totp(key, 1_111_111_109_000), "081804");
    }

    #[test]
    fn the_live_secret_derives_the_web_players_key() {
        // Cross-checked with an independent HMAC-SHA1 implementation on the
        // live bundle's first secret (version 61).
        assert_eq!(
            hex(&totp_key(WEB_API.totp_secret)),
            "333736313336333837353338343539383933383833333132333130393131393932383437313132343438383934343130323130353131323937313038"
        );
        assert_eq!(totp(&totp_key(WEB_API.totp_secret), 1_797_206_734_000), "833266");
        assert_eq!(totp(&totp_key(WEB_API.totp_secret), 0), "204513");
    }

    #[test]
    fn mint_sends_the_cookie_and_the_totp_and_reads_the_token() {
        let mut host = FakeHost {
            replies: [
                reply(200, r#"{"serverTime":1797206734}"#),
                reply(
                    200,
                    r#"{"accessToken":"BQTOKEN","accessTokenExpirationTimestampMs":1797208949526,"isAnonymous":false,"clientId":"ab9ad0d9"}"#,
                ),
            ]
            .into(),
            ..Default::default()
        };
        assert_eq!(
            mint(&mut host, "COOKIEVALUE").unwrap(),
            Mint::Token {
                access: "BQTOKEN".into(),
                expires_at: Some(1_797_208_949),
                user: None,
            }
        );
        let request = &host.requests[1];
        assert!(request.url.starts_with(TOKEN));
        assert!(request.url.contains("reason=init"));
        assert!(request.url.contains("productType=web_player"));
        assert!(request.url.contains(&format!("totp={}", totp(&totp_key(WEB_API.totp_secret), 1_797_206_734_000))));
        assert!(request.url.contains(&format!("totpVer={}", WEB_API.totp_version)));
        assert!(request.url.contains(&format!(
            "totpServer={}",
            totp(&totp_key(WEB_API.totp_secret), 1_797_206_734_000)
        )));
        assert_eq!(request.headers[0].1, "sp_dc=COOKIEVALUE");
    }

    #[test]
    fn a_stale_version_or_a_4xx_is_broken_not_a_retry() {
        let mut host = FakeHost {
            replies: [
                reply(200, r#"{"serverTime":1797206734}"#),
                reply(400, r#"{"totpVerExpired":"error","totpValidUntil":"2025-10-18T09:00:00.000Z"}"#),
            ]
            .into(),
            ..Default::default()
        };
        assert!(matches!(
            mint(&mut host, "COOKIE").unwrap(),
            Mint::Broken(why) if why.contains("version")
        ));

        let mut host = FakeHost {
            replies: [
                reply(200, r#"{"serverTime":1797206734}"#),
                reply(403, ""),
            ]
            .into(),
            ..Default::default()
        };
        assert!(matches!(
            mint(&mut host, "COOKIE").unwrap(),
            Mint::Broken(why) if why.contains("HTTP 403")
        ));
    }

    #[test]
    fn rate_limits_and_missing_clocks_are_only_a_retry() {
        // No clock at all: later, not broken.
        let mut host = FakeHost {
            replies: [reply(503, "")].into(),
            ..Default::default()
        };
        assert!(matches!(mint(&mut host, "COOKIE").unwrap(), Mint::Later(_)));

        let mut host = FakeHost {
            replies: [
                reply(200, r#"{"serverTime":1797206734}"#),
                reply(429, ""),
            ]
            .into(),
            ..Default::default()
        };
        assert!(matches!(mint(&mut host, "COOKIE").unwrap(), Mint::Later(_)));
    }

    #[test]
    fn an_anonymous_token_means_the_cookie_was_ignored() {
        let mut host = FakeHost {
            replies: [
                reply(200, r#"{"serverTime":1797206734}"#),
                reply(
                    200,
                    r#"{"accessToken":"BQ","accessTokenExpirationTimestampMs":1797208949526,"isAnonymous":true}"#,
                ),
            ]
            .into(),
            ..Default::default()
        };
        assert_eq!(mint(&mut host, "COOKIE").unwrap(), Mint::SignedOut);
        let mut host = FakeHost {
            replies: [reply(200, r#"{"serverTime":1797206734}"#), reply(401, "{}")].into(),
            ..Default::default()
        };
        assert_eq!(mint(&mut host, "COOKIE").unwrap(), Mint::SignedOut);
    }

    #[test]
    fn an_empty_cookie_is_refused_without_any_request() {
        let mut host = FakeHost::default();
        assert!(matches!(
            mint(&mut host, "").unwrap(),
            Mint::Broken(why) if why.contains("cookie")
        ));
        assert!(host.requests.is_empty());
    }
}
