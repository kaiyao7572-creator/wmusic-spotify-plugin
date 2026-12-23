//! The ignored live health check for the quick path.
//!
//! ```sh
//! cargo test --test live_web -- --ignored --nocapture
//! ```
//!
//! No account and no cookie: Spotify's embed page hands out an anonymous
//! web-player token, the same token shape quick sign-in mints from `sp_dc`.
//! The page is then read through the real quick-mode code (`graphql::query`
//! with the pinned hash), so a changed endpoint, hash or reply shape fails
//! here before it fails for a listener. It also prints what `/v1` does with
//! the same token: since December 2025 that door answers 429, which is why
//! quick mode uses the web player's GraphQL instead.

use serde_json::json;
use spotify_import::graphql;
use spotify_import::host::{HttpRequest, HttpResponse, Host, Method};
use spotify_import::webtoken;
use std::collections::BTreeMap;
use std::time::Duration;

/// Today's Top Hits: Spotify's own editorial playlist, public since forever.
const PLAYLIST: &str = "37i9dQZF1DXcBWIGoYBM5M";

#[derive(Default)]
struct LiveHost {
    storage: BTreeMap<String, String>,
}

impl Host for LiveHost {
    fn http(&mut self, request: HttpRequest) -> Result<HttpResponse, String> {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(20))
            .build();
        let mut call = match request.method {
            Method::Get => agent.get(&request.url),
            Method::Post => agent.post(&request.url),
        };
        for (name, value) in &request.headers {
            call = call.set(name, value);
        }
        let sent = match request.body {
            Some(body) => call.send_string(&body),
            None => call.call(),
        };
        let response = match sent {
            Ok(response) => response,
            // A 4xx/5xx is an answer, not a transport failure.
            Err(ureq::Error::Status(_, response)) => response,
            Err(error) => return Err(error.to_string()),
        };
        let status = response.status();
        let headers: Vec<(String, String)> = response
            .headers_names()
            .into_iter()
            .filter_map(|name| {
                response
                    .header(&name)
                    .map(|value| (name.clone(), value.to_string()))
            })
            .collect();
        let body = response.into_string().map_err(|error| error.to_string())?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }

    fn storage_get(&mut self, key: &str) -> Result<Option<String>, String> {
        Ok(self.storage.get(key).cloned())
    }

    fn storage_put(&mut self, key: &str, value: &str) -> Result<(), String> {
        self.storage.insert(key.to_string(), value.to_string());
        Ok(())
    }

    fn storage_remove(&mut self, key: &str) -> Result<(), String> {
        self.storage.remove(key);
        Ok(())
    }

    fn random_hex(&mut self, _len: usize) -> Result<String, String> {
        Err("the live check needs no randomness".into())
    }

    fn oauth_loopback(&mut self, _url: &str) -> Result<BTreeMap<String, String>, String> {
        Err("the live check needs no browser".into())
    }

    fn web_login(&mut self) -> Result<BTreeMap<String, String>, String> {
        Err("the live check never opens a window".into())
    }

    fn log(&mut self, message: &str) {
        eprintln!("{message}");
    }
}

#[test]
#[ignore = "live Spotify network check; run with --ignored --nocapture"]
fn live_web_token_and_public_playlist() {
    let mut host = LiveHost::default();

    let page = host
        .http(HttpRequest {
            method: Method::Get,
            url: format!("https://open.spotify.com/embed/playlist/{PLAYLIST}"),
            headers: vec![
                ("User-Agent".into(), webtoken::USER_AGENT.into()),
                ("Accept".into(), "text/html".into()),
            ],
            body: None,
        })
        .expect("the embed page is reachable");
    println!("embed page: HTTP {}", page.status);
    assert_eq!(page.status, 200, "the embed page must answer");
    let token = anonymous_token(&page.body).expect("an anonymous accessToken on the embed page");
    println!(
        "anonymous web token: {} characters, prefix {:?}",
        token.len(),
        &token[..6.min(token.len())]
    );
    assert!(token.len() > 50, "a web token is a long BQ... string");

    let reply = graphql::query(
        &mut host,
        &token,
        "fetchPlaylist",
        webtoken::WEB_API.playlist,
        json!({
            "uri": format!("spotify:playlist:{PLAYLIST}"),
            "offset": 0,
            "limit": 5,
            "enableWatchFeedEntrypoint": false,
        }),
    )
    .expect("fetchPlaylist answers with the live hash");
    assert!(
        reply.date.is_some(),
        "the reply carries the Date header used for expiry"
    );
    let total = graphql::playlist_total(&reply.json);
    let entries = graphql::playlist_entries(&reply.json);
    println!("playlist total: {total} songs; first page:");
    for (index, entry) in entries.iter().enumerate() {
        println!(
            "  {}. {} - {} [{}] {} ms",
            index + 1,
            entry.artists.join(", "),
            entry.title,
            entry.album,
            entry.duration_ms
        );
    }
    assert!(!entries.is_empty(), "the first page must carry tracks");
    assert!(
        entries.iter().all(|entry| !entry.title.is_empty()),
        "every entry has a title"
    );
    assert!(
        entries.iter().all(|entry| !entry.artists.is_empty()),
        "every entry has at least one artist"
    );

    // Not an assertion: the evidence for why quick mode does not use /v1.
    let v1 = host
        .http(HttpRequest {
            method: Method::Get,
            url: format!(
                "https://api.spotify.com/v1/playlists/{PLAYLIST}/tracks?limit=1"
            ),
            headers: vec![
                ("Authorization".into(), format!("Bearer {token}")),
                ("Accept".into(), "application/json".into()),
                ("User-Agent".into(), webtoken::USER_AGENT.into()),
            ],
            body: None,
        })
        .expect("api.spotify.com answers");
    let first = v1.body.chars().take(120).collect::<String>();
    println!("api.spotify.com/v1 with the same token: HTTP {} {}", v1.status, first);
}

/// The anonymous token is in the page's `__NEXT_DATA__` JSON; a plain string
/// scan keeps this free of a JSON DOM for one field.
fn anonymous_token(html: &str) -> Option<String> {
    let marker = "\"accessToken\":\"";
    let start = html.find(marker)? + marker.len();
    let rest = &html[start..];
    let end = rest.find('"')?;
    let token = &rest[..end];
    (!token.is_empty()).then(|| token.to_string())
}

#[test]
fn the_anonymous_token_scanner_is_strict() {
    assert_eq!(
        anonymous_token(r#"{"session":{"accessToken":"BQAA","isAnonymous":true}}"#).as_deref(),
        Some("BQAA")
    );
    assert_eq!(anonymous_token("no token here"), None);
    assert_eq!(anonymous_token(r#""accessToken":"""#), None);
}

/// The signed-in path, live: `WM_SP_DC` (read from the environment only,
/// never printed) -> `webtoken::mint` -> `fetchLibraryTracks` + `libraryV3`.
/// Prints outcomes and counts only, never the cookie or the token.
///
/// ```sh
/// WM_SP_DC=... cargo test --test live_web live_signed_in -- --ignored --nocapture
/// ```
#[test]
#[ignore]
fn live_signed_in_mint_and_library() {
    let Ok(sp_dc) = std::env::var("WM_SP_DC") else {
        println!("WM_SP_DC not set: skipped");
        return;
    };
    let mut host = LiveHost::default();
    let token = match webtoken::mint(&mut host, sp_dc.trim()) {
        Ok(webtoken::Mint::Token { access, user, .. }) => {
            println!("mint: TOKEN ok ({} chars), user present: {}", access.len(), user.is_some());
            access
        }
        Ok(webtoken::Mint::SignedOut) => panic!("mint: the cookie is no sign-in any more"),
        Ok(webtoken::Mint::Broken(why)) => panic!("mint: BROKEN: {why}"),
        Ok(webtoken::Mint::Later(why)) => panic!("mint: LATER: {why}"),
        Err(e) => panic!("mint: host error: {e}"),
    };
    match graphql::query(&mut host, &token, "fetchLibraryTracks", webtoken::WEB_API.liked,
        json!({ "offset": 0, "limit": 1 })) {
        Ok(r) => println!("liked: ok, total = {:?}", graphql::liked_total(&r.json)),
        Err(e) => println!("liked: ERROR {e:?}"),
    }
    match graphql::query(&mut host, &token, "libraryV3", webtoken::WEB_API.library, json!({
        "offset": 0, "limit": 50, "filters": [], "order": null, "textFilter": null,
        "features": [], "flatten": true, "includeFoldersWhenFlattening": true,
    })) {
        Ok(r) => {
            let (lists, more) = graphql::playlists(&r.json);
            println!("library: ok, {} playlists on page 1, more: {more}", lists.len());
        }
        Err(e) => println!("library: ERROR {e:?}"),
    }
}
