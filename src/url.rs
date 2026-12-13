//! Percent-encoding, form bodies and the Spotify authorize URL.
//!
//! Only RFC 3986 unreserved bytes stay literal, so a space becomes `%20` (not
//! `+`), which is what the authorize endpoint expects.

/// Must match the manifest's `oauth_loopback.port`.
pub const REDIRECT_URI: &str = "http://127.0.0.1:43821/callback";

/// Read-only. Never add write scopes here.
pub const SCOPES: &str = "playlist-read-private playlist-read-collaborative user-library-read";

const AUTHORIZE: &str = "https://accounts.spotify.com/authorize";

pub fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `application/x-www-form-urlencoded` body.
pub fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Authorization Code + PKCE request. `challenge` is the S256 base64url of the
/// verifier, sent alongside the method.
pub fn authorize_url(client_id: &str, challenge: &str, state: &str) -> String {
    format!(
        "{AUTHORIZE}?response_type=code&client_id={}&scope={}&redirect_uri={}&state={}\
         &code_challenge_method=S256&code_challenge={}",
        encode(client_id),
        encode(SCOPES),
        encode(REDIRECT_URI),
        encode(state),
        encode(challenge),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_keeps_unreserved_and_escapes_the_rest() {
        assert_eq!(encode("aZ09-_.~"), "aZ09-_.~");
        assert_eq!(encode("a b"), "a%20b");
        assert_eq!(
            encode("http://127.0.0.1:43821/callback"),
            "http%3A%2F%2F127.0.0.1%3A43821%2Fcallback"
        );
        assert_eq!(encode("é"), "%C3%A9");
        assert_eq!(encode("&="), "%26%3D");
    }

    #[test]
    fn form_joins_encoded_pairs() {
        assert_eq!(
            form(&[("grant_type", "authorization_code"), ("code", "a b&c")]),
            "grant_type=authorization_code&code=a%20b%26c"
        );
    }

    #[test]
    fn authorize_url_carries_every_parameter() {
        let url = authorize_url("0123456789abcdef0123456789abcdef", "CHAL", "STATE");
        assert!(url.starts_with("https://accounts.spotify.com/authorize?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("client_id=0123456789abcdef0123456789abcdef"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("code_challenge=CHAL"));
        assert!(url.contains("state=STATE"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A43821%2Fcallback"));
        assert!(url.contains(
            "scope=playlist-read-private%20playlist-read-collaborative%20user-library-read"
        ));
    }

    #[test]
    fn scopes_are_read_only() {
        assert_eq!(
            SCOPES,
            "playlist-read-private playlist-read-collaborative user-library-read"
        );
        assert!(!SCOPES.contains("modify"));
        assert!(!SCOPES.contains("write"));
    }
}
