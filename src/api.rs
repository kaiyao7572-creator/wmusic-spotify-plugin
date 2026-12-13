//! The Spotify client: login, token refresh, lists and track pages.
//!
//! All state is in the host's key/value store (one `client_id`, one `session`),
//! so every export call can start from scratch. No client secret is ever read
//! or written; PKCE replaces it.

use crate::host::{http_date_to_unix, Host, HttpRequest, HttpResponse, Method};
use crate::parse;
use crate::pkce;
use crate::url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const CLIENT_ID_KEY: &str = "client_id";
pub const SESSION_KEY: &str = "session";

const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const API: &str = "https://api.spotify.com/v1";
/// The playlist-tracks page is trimmed to what the host's entries need.
const TRACK_FIELDS: &str =
    "items(track(name,duration_ms,album(name),artists(name),is_local,type)),next,total";
/// A guard against a `next` loop, not a real limit (40 x 50 = 2000 playlists).
const MAX_PLAYLIST_PAGES: usize = 40;

pub const NEEDS_CLIENT_ID: &str = "needs_client_id: create a free app at developer.spotify.com, add redirect URI http://127.0.0.1:43821/callback, then paste its Client ID";

pub const SETUP_TITLE: &str = "Connect your Spotify developer app";
pub const SETUP_HELP: &str = concat!(
    "1. Create a free app at the Spotify developer dashboard and choose \"Web API\".\n",
    "2. In the app's settings, add the redirect URI shown below exactly.\n",
    "3. Copy the app's Client ID (32 letters and numbers) and paste it here.\n",
    "Your Client ID stays on this computer. No password or secret is needed.",
);
pub const DASHBOARD_URL: &str = "https://developer.spotify.com/dashboard";

pub type ApiError = String;
pub type Result<T> = std::result::Result<T, ApiError>;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// Unix seconds from the token response's `Date` header, when present.
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub user: Option<String>,
}

impl Session {
    /// Whether `now` is at or past expiry (minus `skew` seconds).
    pub fn expired(&self, now: i64, skew: i64) -> bool {
        self.expires_at
            .is_some_and(|at| now.saturating_add(skew) >= at)
    }

    fn from_token(value: &Value, server_date: Option<i64>) -> Result<Self> {
        let access_token = value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or("Spotify token reply had no access_token")?
            .to_string();
        let refresh_token = value
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string);
        let expires_at = server_date
            .zip(value.get("expires_in").and_then(Value::as_u64))
            .map(|(date, seconds)| date.saturating_add(seconds as i64));
        Ok(Self {
            access_token,
            refresh_token,
            expires_at,
            user: None,
        })
    }
}

struct TokenReply {
    json: Value,
    date: Option<i64>,
}

pub struct Client<H: Host> {
    host: H,
}

impl<H: Host> Client<H> {
    pub fn new(host: H) -> Self {
        Self { host }
    }

    // ---- storage -----------------------------------------------------------

    fn get(&mut self, key: &str) -> Result<Option<String>> {
        self.host.storage_get(key)
    }

    fn client_id(&mut self) -> Result<Option<String>> {
        Ok(self
            .get(CLIENT_ID_KEY)?
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty()))
    }

    fn load_session(&mut self) -> Result<Option<Session>> {
        let Some(raw) = self.get(SESSION_KEY)? else {
            return Ok(None);
        };
        let session: Session = serde_json::from_str(&raw)
            .map_err(|error| format!("stored Spotify session is unreadable: {error}"))?;
        if session.access_token.is_empty() {
            return Ok(None);
        }
        Ok(Some(session))
    }

    fn save_session(&mut self, session: &Session) -> Result<()> {
        let raw = serde_json::to_string(session)
            .map_err(|error| format!("could not encode the Spotify session: {error}"))?;
        self.host.storage_put(SESSION_KEY, &raw)
    }

    fn clear_session(&mut self) {
        let _ = self.host.storage_remove(SESSION_KEY);
    }

    fn session(&mut self) -> Result<Session> {
        self.load_session()?
            .ok_or_else(|| "login_required: sign in to Spotify first".to_string())
    }

    // ---- exports -----------------------------------------------------------

    /// No network: the host's UI can call this on every page.
    pub fn logged_in(&mut self) -> Result<Value> {
        let session = self.load_session()?;
        Ok(json!({
            "logged_in": session.is_some(),
            "user": session.and_then(|session| session.user),
        }))
    }

    /// No network: the host's setup card asks this before login.
    pub fn setup(&mut self) -> Result<Value> {
        let ready = matches!(self.client_id()?, Some(id) if pkce::valid_client_id(&id));
        Ok(json!({
            "ready": ready,
            "title": SETUP_TITLE,
            "help": SETUP_HELP,
            "link": { "label": "Open Spotify developer dashboard", "url": DASHBOARD_URL },
            "copy": [{ "label": "Redirect URI", "value": url::REDIRECT_URI }],
            "fields": [{
                "key": "client_id",
                "label": "Client ID",
                "placeholder": "32 letters and numbers",
                "pattern": "^[0-9a-fA-F]{32}$",
            }],
        }))
    }

    /// The setup card's Save: every key is one of `setup`'s fields.
    pub fn configure(&mut self, values: &Value) -> Result<Value> {
        if !values.is_object() {
            return Err("invalid_configure: expected a JSON object".into());
        }
        let client_id = values
            .get("client_id")
            .and_then(Value::as_str)
            .ok_or("missing_client_id: the setup form sent no Client ID")?;
        self.set_client_id(client_id)
    }

    pub fn set_client_id(&mut self, client_id: &str) -> Result<Value> {
        let client_id = client_id.trim();
        if !pkce::valid_client_id(client_id) {
            return Err("invalid_client_id: expected 32 hex characters".into());
        }
        let client_id = client_id.to_ascii_lowercase();
        if self.client_id()?.as_deref() != Some(client_id.as_str()) {
            // Tokens belong to the old app; a new app must sign in again.
            self.clear_session();
        }
        self.host.storage_put(CLIENT_ID_KEY, &client_id)?;
        Ok(json!({ "ok": true }))
    }

    pub fn logout(&mut self) -> Result<Value> {
        self.clear_session();
        Ok(json!({ "ok": true }))
    }

    pub fn login(&mut self) -> Result<Value> {
        let client_id = self
            .client_id()?
            .ok_or_else(|| NEEDS_CLIENT_ID.to_string())?;
        let verifier = self.host.random_hex(32)?;
        if !pkce::valid_verifier(&verifier) {
            return Err("host random_bytes returned an unusable PKCE verifier".into());
        }
        let state = self.host.random_hex(16)?;
        if state.is_empty() {
            return Err("host random_bytes returned an empty state".into());
        }
        let challenge = pkce::challenge(&verifier);
        let authorize = url::authorize_url(&client_id, &challenge, &state);
        let query = self.host.oauth_loopback(&authorize)?;
        if query.get("state").map(String::as_str) != Some(state.as_str()) {
            return Err("login failed: state mismatch, try again".into());
        }
        if let Some(error) = query.get("error").filter(|error| !error.is_empty()) {
            let description = query
                .get("error_description")
                .map(|text| format!(": {text}"))
                .unwrap_or_default();
            return Err(format!("login failed: {error}{description}"));
        }
        let code = query
            .get("code")
            .filter(|code| !code.is_empty())
            .ok_or("login failed: Spotify returned no code")?;
        let body = url::form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", url::REDIRECT_URI),
            ("client_id", &client_id),
            ("code_verifier", &verifier),
        ]);
        let response = self.post_token(body)?;
        let reply = self.token_reply(response)?;
        let mut session = Session::from_token(&reply.json, reply.date)?;
        let user = self.me(&session.access_token)?;
        session.user = Some(user.clone());
        self.save_session(&session)?;
        Ok(json!({ "ok": true, "user": user }))
    }

    pub fn lists(&mut self) -> Result<Value> {
        let mut session = self.session()?;
        let liked = self.authorized(&format!("{API}/me/tracks?limit=1"), &mut session)?;
        let total = parse::liked_total(&liked);
        let mut lists = vec![json!({
            "id": "liked",
            "name": "Liked Songs",
            "count": total,
            "kind": "liked",
        })];
        let mut next = Some(format!("{API}/me/playlists?limit=50"));
        for _ in 0..MAX_PLAYLIST_PAGES {
            let Some(url) = next else { break };
            let page = self.authorized(&url, &mut session)?;
            for playlist in parse::playlists(&page) {
                lists.push(json!({
                    "id": playlist.id,
                    "name": playlist.name,
                    "count": playlist.count,
                    "kind": "playlist",
                }));
            }
            next = parse::next_url(&page);
        }
        Ok(json!({ "lists": lists }))
    }

    pub fn tracks(&mut self, list_id: &str, cursor: Option<&str>) -> Result<Value> {
        if list_id.is_empty() {
            return Err("missing list id".into());
        }
        let mut session = self.session()?;
        let url = match cursor {
            Some(cursor) if !cursor.is_empty() => {
                if !parse::valid_next(cursor) {
                    return Err("invalid_cursor: expected an https://api.spotify.com/ URL".into());
                }
                cursor.to_string()
            }
            _ if list_id == "liked" => format!("{API}/me/tracks?limit=50"),
            _ => {
                if !parse::valid_playlist_id(list_id) {
                    return Err("invalid_playlist_id".into());
                }
                format!("{API}/playlists/{list_id}/tracks?limit=100&fields={TRACK_FIELDS}")
            }
        };
        let page = self.authorized(&url, &mut session)?;
        let entries = parse::page_entries(&page)
            .iter()
            .map(parse::Entry::to_json)
            .collect::<Vec<_>>();
        Ok(json!({
            "entries": entries,
            "next": parse::next_url(&page),
        }))
    }

    // ---- HTTP --------------------------------------------------------------

    fn post_token(&mut self, body: String) -> Result<HttpResponse> {
        self.host.http(HttpRequest {
            method: Method::Post,
            url: TOKEN_URL.to_string(),
            headers: vec![
                (
                    "Content-Type".to_string(),
                    "application/x-www-form-urlencoded".to_string(),
                ),
                ("Accept".to_string(), "application/json".to_string()),
            ],
            body: Some(body),
        })
    }

    fn token_reply(&mut self, response: HttpResponse) -> Result<TokenReply> {
        let date = response.header("date").and_then(http_date_to_unix);
        if !(200..=299).contains(&response.status) {
            return Err(format!(
                "Spotify token request failed (HTTP {}): {}",
                response.status,
                snippet(&response.body)
            ));
        }
        let json: Value = serde_json::from_str(&response.body)
            .map_err(|error| format!("Spotify token reply was not JSON: {error}"))?;
        if let Some(error) = json.get("error").and_then(Value::as_str) {
            let description = json
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let detail = if description.is_empty() {
                String::new()
            } else {
                format!(": {description}")
            };
            return Err(format!("Spotify token error: {error}{detail}"));
        }
        Ok(TokenReply { json, date })
    }

    fn api_http(&mut self, url: &str, access_token: &str) -> Result<HttpResponse> {
        self.host.http(HttpRequest {
            method: Method::Get,
            url: url.to_string(),
            headers: vec![
                (
                    "Authorization".to_string(),
                    format!("Bearer {access_token}"),
                ),
                ("Accept".to_string(), "application/json".to_string()),
            ],
            body: None,
        })
    }

    /// A GET with one refresh-and-retry on 401. A 429 is always `rate_limited`.
    fn authorized(&mut self, url: &str, session: &mut Session) -> Result<Value> {
        let response = self.api_http(url, &session.access_token)?;
        if response.status == 401 {
            *session = self.refresh(session)?;
            let retried = self.api_http(url, &session.access_token)?;
            if retried.status == 401 {
                self.clear_session();
                return Err("login_required: Spotify rejected the refreshed token".into());
            }
            return self.finish(retried, session);
        }
        self.finish(response, session)
    }

    fn finish(&mut self, response: HttpResponse, session: &mut Session) -> Result<Value> {
        let server_now = response.header("date").and_then(http_date_to_unix);
        let value = self.handle(response)?;
        // The sandbox has no clock, so the only moment expiry can be judged is
        // on a response's Date header. Refresh now, before the next call, so
        // the next request does not pay a 401 round-trip.
        if let Some(now) = server_now {
            if session.refresh_token.is_some() && session.expired(now, 60) {
                if let Ok(fresh) = self.refresh(session) {
                    *session = fresh;
                }
            }
        }
        Ok(value)
    }

    fn handle(&mut self, response: HttpResponse) -> Result<Value> {
        if response.status == 429 {
            let retry_after = response.header("retry-after").unwrap_or("unknown");
            self.host.log(&format!(
                "spotify-import: Spotify rate limit hit (Retry-After: {retry_after})"
            ));
            return Err("rate_limited".into());
        }
        if !(200..=299).contains(&response.status) {
            return Err(format!(
                "Spotify API HTTP {}: {}",
                response.status,
                snippet(&response.body)
            ));
        }
        serde_json::from_str(&response.body)
            .map_err(|error| format!("Spotify API reply was not JSON: {error}"))
    }

    fn refresh(&mut self, session: &Session) -> Result<Session> {
        let Some(refresh_token) = session.refresh_token.clone() else {
            self.clear_session();
            return Err("login_required: Spotify session expired, sign in again".into());
        };
        let client_id = self
            .client_id()?
            .ok_or_else(|| NEEDS_CLIENT_ID.to_string())?;
        let body = url::form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &refresh_token),
            ("client_id", &client_id),
        ]);
        let response = self.post_token(body)?;
        if response.status == 400 || response.status == 401 {
            // invalid_grant / revoked app: no retry can help.
            self.clear_session();
            return Err("login_required: Spotify session expired, sign in again".into());
        }
        let reply = self.token_reply(response)?;
        let mut fresh = Session::from_token(&reply.json, reply.date)?;
        if fresh.refresh_token.is_none() {
            fresh.refresh_token = Some(refresh_token);
        }
        fresh.user = session.user.clone();
        self.save_session(&fresh)?;
        Ok(fresh)
    }

    fn get_json(&mut self, url: &str, access_token: &str) -> Result<Value> {
        let response = self.api_http(url, access_token)?;
        self.handle(response)
    }

    fn me(&mut self, access_token: &str) -> Result<String> {
        let me = self.get_json(&format!("{API}/me"), access_token)?;
        Ok(parse::display_name(&me).unwrap_or_else(|| "Spotify user".to_string()))
    }
}

/// A short, single-line copy of an error body for the host's UI. Never a token:
/// Spotify's error bodies carry none.
fn snippet(body: &str) -> String {
    let text: String = body.chars().filter(|c| !c.is_control()).take(240).collect();
    if text.trim().is_empty() {
        "(empty body)".to_string()
    } else {
        text.trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::{Host, HttpRequest, HttpResponse};
    use std::collections::{BTreeMap, VecDeque};

    #[derive(Default)]
    struct FakeHost {
        replies: VecDeque<HttpResponse>,
        storage: BTreeMap<String, String>,
        random: VecDeque<String>,
        query: BTreeMap<String, String>,
        requests: Vec<HttpRequest>,
        loopback_urls: Vec<String>,
        logs: Vec<String>,
    }

    impl Host for FakeHost {
        fn http(&mut self, request: HttpRequest) -> Result<HttpResponse> {
            self.requests.push(request);
            self.replies
                .pop_front()
                .ok_or_else(|| "fake host ran out of replies".to_string())
        }

        fn storage_get(&mut self, key: &str) -> Result<Option<String>> {
            Ok(self.storage.get(key).cloned())
        }

        fn storage_put(&mut self, key: &str, value: &str) -> Result<()> {
            self.storage.insert(key.to_string(), value.to_string());
            Ok(())
        }

        fn storage_remove(&mut self, key: &str) -> Result<()> {
            self.storage.remove(key);
            Ok(())
        }

        fn random_hex(&mut self, _len: usize) -> Result<String> {
            self.random
                .pop_front()
                .ok_or_else(|| "fake host ran out of randomness".to_string())
        }

        fn oauth_loopback(&mut self, url: &str) -> Result<BTreeMap<String, String>> {
            self.loopback_urls.push(url.to_string());
            Ok(self.query.clone())
        }

        fn log(&mut self, message: &str) {
            self.logs.push(message.to_string());
        }
    }

    const CLIENT: &str = "0123456789abcdef0123456789abcdef";
    const DATE: &str = "Sun, 06 Nov 1994 08:49:37 GMT";
    const DATE_UNIX: i64 = 784_111_777;

    fn reply(status: u16, body: &str) -> HttpResponse {
        HttpResponse {
            status,
            headers: Vec::new(),
            body: body.to_string(),
        }
    }

    fn dated(status: u16, body: &str, date: &str) -> HttpResponse {
        HttpResponse {
            status,
            headers: vec![("Date".to_string(), date.to_string())],
            body: body.to_string(),
        }
    }

    fn token_body(access: &str, refresh: Option<&str>) -> HttpResponse {
        let mut value = json!({ "access_token": access, "expires_in": 3600 });
        if let Some(refresh) = refresh {
            value["refresh_token"] = json!(refresh);
        }
        dated(200, &value.to_string(), DATE)
    }

    fn session(access: &str, refresh: &str, expires_at: Option<i64>) -> String {
        serde_json::to_string(&Session {
            access_token: access.to_string(),
            refresh_token: Some(refresh.to_string()),
            expires_at,
            user: Some("Kai".to_string()),
        })
        .unwrap()
    }

    fn with_client(host: &mut FakeHost) {
        host.storage
            .insert(CLIENT_ID_KEY.to_string(), CLIENT.to_string());
    }

    fn empty_playlists() -> HttpResponse {
        reply(200, r#"{"items":[],"next":null,"total":0}"#)
    }

    #[test]
    fn login_runs_pkce_and_stores_the_session() {
        let state = "cd".repeat(16);
        let mut host = FakeHost {
            random: ["ab".repeat(32), state.clone()].into(),
            replies: [
                token_body("ACCESS", Some("REFRESH")),
                reply(200, include_str!("../tests/fixtures/me.json")),
            ]
            .into(),
            ..Default::default()
        };
        host.query.insert("code".into(), "CODE".into());
        host.query.insert("state".into(), state.clone());
        with_client(&mut host);
        let mut client = Client::new(host);

        assert_eq!(
            client.login().unwrap(),
            json!({ "ok": true, "user": "Kai" })
        );

        let authorize = &client.host.loopback_urls[0];
        assert!(authorize.contains(&format!("state={state}")));
        assert!(authorize.contains(&format!(
            "code_challenge={}",
            pkce::challenge(&"ab".repeat(32))
        )));
        assert!(authorize.contains("code_challenge_method=S256"));

        let token_request = &client.host.requests[0];
        assert_eq!(token_request.url, TOKEN_URL);
        let body = token_request.body.as_deref().unwrap();
        assert!(body.contains("grant_type=authorization_code"));
        assert!(body.contains("code=CODE"));
        assert!(body.contains(&format!("code_verifier={}", "ab".repeat(32))));
        assert!(body.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A43821%2Fcallback"));
        assert_eq!(
            client.host.requests[1].headers[0].1, "Bearer ACCESS",
            "the profile call uses the new access token"
        );

        let stored: Session =
            serde_json::from_str(&client.host.storage[SESSION_KEY]).expect("session JSON");
        assert_eq!(stored.access_token, "ACCESS");
        assert_eq!(stored.refresh_token.as_deref(), Some("REFRESH"));
        assert_eq!(stored.expires_at, Some(DATE_UNIX + 3600));
        assert_eq!(stored.user.as_deref(), Some("Kai"));
    }

    #[test]
    fn login_without_client_id_gives_the_setup_message() {
        let mut client = Client::new(FakeHost::default());
        assert_eq!(client.login().unwrap_err(), NEEDS_CLIENT_ID);
        assert!(client.host.requests.is_empty());
    }

    #[test]
    fn login_checks_state_before_using_the_code() {
        let mut host = FakeHost {
            random: ["ab".repeat(32), "cd".repeat(16)].into(),
            ..Default::default()
        };
        host.query.insert("code".into(), "CODE".into());
        host.query.insert("state".into(), "not-the-state".into());
        with_client(&mut host);
        let mut client = Client::new(host);
        let error = client.login().unwrap_err();
        assert!(error.contains("state mismatch"), "{error}");
        assert!(client.host.requests.is_empty(), "no code was exchanged");
        assert!(!client.host.storage.contains_key(SESSION_KEY));
    }

    #[test]
    fn login_reports_a_denied_consent() {
        let state = "cd".repeat(16);
        let mut host = FakeHost {
            random: ["ab".repeat(32), state.clone()].into(),
            ..Default::default()
        };
        host.query.insert("error".into(), "access_denied".into());
        host.query.insert("state".into(), state);
        with_client(&mut host);
        let mut client = Client::new(host);
        let error = client.login().unwrap_err();
        assert!(error.contains("access_denied"), "{error}");
        assert!(client.host.requests.is_empty());
    }

    #[test]
    fn login_surfaces_a_token_error() {
        let state = "cd".repeat(16);
        let mut host = FakeHost {
            random: ["ab".repeat(32), state.clone()].into(),
            replies: [reply(
                400,
                r#"{"error":"invalid_grant","error_description":"bad code"}"#,
            )]
            .into(),
            ..Default::default()
        };
        host.query.insert("code".into(), "CODE".into());
        host.query.insert("state".into(), state);
        with_client(&mut host);
        let mut client = Client::new(host);
        let error = client.login().unwrap_err();
        assert!(error.contains("invalid_grant"), "{error}");
        assert!(error.contains("bad code"), "{error}");
        assert!(!client.host.storage.contains_key(SESSION_KEY));
    }

    #[test]
    fn logged_in_is_answered_from_storage_without_network() {
        let mut client = Client::new(FakeHost::default());
        assert_eq!(
            client.logged_in().unwrap(),
            json!({ "logged_in": false, "user": null })
        );

        client
            .host
            .storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        assert_eq!(
            client.logged_in().unwrap(),
            json!({ "logged_in": true, "user": "Kai" })
        );
        assert!(client.host.requests.is_empty());
    }

    #[test]
    fn logout_clears_tokens_but_keeps_the_client_id() {
        let mut host = FakeHost::default();
        with_client(&mut host);
        host.storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        let mut client = Client::new(host);
        assert_eq!(client.logout().unwrap(), json!({ "ok": true }));
        assert!(!client.host.storage.contains_key(SESSION_KEY));
        assert!(client.host.storage.contains_key(CLIENT_ID_KEY));
    }

    #[test]
    fn lists_put_liked_first_and_follow_pages() {
        let mut host = FakeHost {
            replies: [
                reply(200, include_str!("../tests/fixtures/liked_page1.json")),
                reply(200, include_str!("../tests/fixtures/playlists_page1.json")),
                reply(200, include_str!("../tests/fixtures/playlists_page2.json")),
            ]
            .into(),
            ..Default::default()
        };
        host.storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        let mut client = Client::new(host);

        let lists = client.lists().unwrap()["lists"].clone();
        assert_eq!(lists[0]["id"], "liked");
        assert_eq!(lists[0]["name"], "Liked Songs");
        assert_eq!(lists[0]["count"], 128);
        assert_eq!(lists[0]["kind"], "liked");
        assert_eq!(lists.as_array().unwrap().len(), 4);
        assert_eq!(lists[1]["name"], "Today's Top Hits");
        assert_eq!(lists[1]["count"], 50);
        assert_eq!(lists[2]["name"], "Late night");
        assert_eq!(lists[3]["name"], "Focus");

        assert_eq!(
            client.host.requests[1].url,
            "https://api.spotify.com/v1/me/playlists?limit=50"
        );
        assert_eq!(
            client.host.requests[2].url,
            "https://api.spotify.com/v1/me/playlists?offset=50&limit=50",
            "the page's next URL is followed"
        );
    }

    #[test]
    fn tracks_for_liked_use_the_saved_tracks_endpoint() {
        let mut host = FakeHost {
            replies: [reply(
                200,
                include_str!("../tests/fixtures/playlist_tracks_last.json"),
            )]
            .into(),
            ..Default::default()
        };
        host.storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        let mut client = Client::new(host);
        let page = client.tracks("liked", None).unwrap();
        assert_eq!(page["entries"], json!([]));
        assert_eq!(page["next"], Value::Null);
        assert_eq!(
            client.host.requests[0].url,
            "https://api.spotify.com/v1/me/tracks?limit=50"
        );
    }

    #[test]
    fn tracks_skip_null_episodes_and_local_files() {
        let mut host = FakeHost {
            replies: [reply(
                200,
                include_str!("../tests/fixtures/playlist_tracks_page.json"),
            )]
            .into(),
            ..Default::default()
        };
        host.storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        let mut client = Client::new(host);
        let page = client.tracks("5v5ETK9WFXAnGkJ1Xtq3ZD", None).unwrap();
        let entries = page["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0]["title"], "One More Time");
        assert_eq!(entries[0]["artists"], json!(["Daft Punk"]));
        assert_eq!(entries[1]["artists"], json!(["A", "B"]));
        assert!(page["next"]
            .as_str()
            .unwrap()
            .starts_with("https://api.spotify.com/"));

        let url = &client.host.requests[0].url;
        assert!(url.starts_with(
            "https://api.spotify.com/v1/playlists/5v5ETK9WFXAnGkJ1Xtq3ZD/tracks?limit=100&fields="
        ));
        assert!(url.contains("is_local"));
    }

    #[test]
    fn tracks_follow_a_cursor_and_reject_a_foreign_one() {
        let cursor = "https://api.spotify.com/v1/playlists/abc/tracks?offset=100";
        let mut host = FakeHost {
            replies: [reply(
                200,
                include_str!("../tests/fixtures/playlist_tracks_last.json"),
            )]
            .into(),
            ..Default::default()
        };
        host.storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        let mut client = Client::new(host);
        client.tracks("abc", Some(cursor)).unwrap();
        assert_eq!(client.host.requests[0].url, cursor);

        let error = client
            .tracks("abc", Some("https://evil.example/next"))
            .unwrap_err();
        assert!(error.contains("invalid_cursor"), "{error}");
        assert_eq!(client.host.requests.len(), 1, "no request for a bad cursor");
    }

    #[test]
    fn tracks_reject_a_bad_playlist_id() {
        let mut host = FakeHost::default();
        host.storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        let mut client = Client::new(host);
        let error = client.tracks("../me", None).unwrap_err();
        assert_eq!(error, "invalid_playlist_id");
        assert!(client.host.requests.is_empty());
    }

    #[test]
    fn a_401_refreshes_once_and_retries_with_the_new_token() {
        let mut host = FakeHost {
            replies: [
                reply(401, ""),
                dated(200, r#"{"access_token":"NEW","expires_in":3600}"#, DATE),
                reply(200, include_str!("../tests/fixtures/liked_page1.json")),
                empty_playlists(),
            ]
            .into(),
            ..Default::default()
        };
        with_client(&mut host);
        host.storage
            .insert(SESSION_KEY.into(), session("OLD", "R", None));
        let mut client = Client::new(host);

        let lists = client.lists().unwrap()["lists"].clone();
        assert_eq!(lists[0]["count"], 128);

        assert_eq!(client.host.requests[1].url, TOKEN_URL);
        let refresh_body = client.host.requests[1].body.as_deref().unwrap();
        assert!(refresh_body.contains("grant_type=refresh_token"));
        assert!(refresh_body.contains("refresh_token=R"));
        assert!(refresh_body.contains(&format!("client_id={CLIENT}")));

        assert_eq!(
            client.host.requests[2].headers[0].1, "Bearer NEW",
            "the retried call carries the refreshed token"
        );

        let stored: Session = serde_json::from_str(&client.host.storage[SESSION_KEY]).unwrap();
        assert_eq!(stored.access_token, "NEW");
        assert_eq!(stored.refresh_token.as_deref(), Some("R"));
        assert_eq!(stored.user.as_deref(), Some("Kai"));
    }

    #[test]
    fn a_rejected_refresh_clears_the_session() {
        let mut host = FakeHost {
            replies: [reply(401, ""), reply(400, r#"{"error":"invalid_grant"}"#)].into(),
            ..Default::default()
        };
        with_client(&mut host);
        host.storage
            .insert(SESSION_KEY.into(), session("OLD", "R", None));
        let mut client = Client::new(host);
        let error = client.lists().unwrap_err();
        assert!(error.contains("login_required"), "{error}");
        assert!(!client.host.storage.contains_key(SESSION_KEY));
    }

    #[test]
    fn a_second_401_after_refresh_gives_up_and_signs_out() {
        let mut host = FakeHost {
            replies: [
                reply(401, ""),
                dated(200, r#"{"access_token":"NEW","expires_in":3600}"#, DATE),
                reply(401, ""),
            ]
            .into(),
            ..Default::default()
        };
        with_client(&mut host);
        host.storage
            .insert(SESSION_KEY.into(), session("OLD", "R", None));
        let mut client = Client::new(host);
        let error = client.lists().unwrap_err();
        assert!(error.contains("login_required"), "{error}");
        assert!(!client.host.storage.contains_key(SESSION_KEY));
    }

    #[test]
    fn rate_limits_read_retry_after_and_log_it() {
        let mut host = FakeHost {
            replies: [HttpResponse {
                status: 429,
                headers: vec![("Retry-After".to_string(), "5".to_string())],
                body: String::new(),
            }]
            .into(),
            ..Default::default()
        };
        host.storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        let mut client = Client::new(host);
        assert_eq!(client.lists().unwrap_err(), "rate_limited");
        assert!(
            client
                .host
                .logs
                .iter()
                .any(|line| line.contains("Retry-After: 5")),
            "logs: {:?}",
            client.host.logs
        );
    }

    #[test]
    fn expiry_from_a_responses_date_triggers_a_proactive_refresh() {
        let mut host = FakeHost {
            replies: [
                dated(
                    200,
                    include_str!("../tests/fixtures/liked_page1.json"),
                    "Thu, 01 Jan 1970 00:01:00 GMT",
                ),
                dated(200, r#"{"access_token":"NEW","expires_in":3600}"#, DATE),
                empty_playlists(),
            ]
            .into(),
            ..Default::default()
        };
        with_client(&mut host);
        host.storage
            .insert(SESSION_KEY.into(), session("OLD", "R", Some(0)));
        let mut client = Client::new(host);
        client.lists().unwrap();

        assert_eq!(
            client.host.requests[1].url, TOKEN_URL,
            "the expired token is refreshed before the next page"
        );
        let stored: Session = serde_json::from_str(&client.host.storage[SESSION_KEY]).unwrap();
        assert_eq!(stored.access_token, "NEW");
    }

    #[test]
    fn setup_card_is_complete_and_not_ready_before_a_client_id() {
        let mut client = Client::new(FakeHost::default());
        let setup = client.setup().unwrap();

        assert_eq!(setup["ready"], json!(false));
        assert_eq!(setup["title"], SETUP_TITLE);
        let help = setup["help"].as_str().unwrap();
        assert!(help.starts_with("1. "), "{help}");
        assert!(help.contains("\n2. ") && help.contains("\n3. "), "{help}");
        assert!(help.contains("Web API"), "{help}");
        assert!(help.contains("redirect URI"), "{help}");
        assert!(help.contains("Client ID"), "{help}");
        assert!(
            help.contains("Your Client ID stays on this computer. No password or secret is needed."),
            "{help}"
        );

        assert_eq!(setup["link"]["label"], "Open Spotify developer dashboard");
        assert_eq!(setup["link"]["url"], DASHBOARD_URL);
        assert_eq!(
            setup["copy"],
            json!([{ "label": "Redirect URI", "value": url::REDIRECT_URI }])
        );
        assert_eq!(
            setup["fields"],
            json!([{
                "key": "client_id",
                "label": "Client ID",
                "placeholder": "32 letters and numbers",
                "pattern": "^[0-9a-fA-F]{32}$",
            }])
        );

        assert!(
            NEEDS_CLIENT_ID.starts_with("needs_"),
            "the host reopens setup for errors starting with needs_"
        );
        assert!(
            client.host.requests.is_empty(),
            "the setup card never touches the network"
        );
    }

    #[test]
    fn configure_stores_the_client_id_and_setup_becomes_ready() {
        let mut client = Client::new(FakeHost::default());
        let reply = client
            .configure(&json!({ "client_id": "0123456789ABCDEF0123456789ABCDEF" }))
            .unwrap();
        assert_eq!(reply, json!({ "ok": true }));
        assert_eq!(client.setup().unwrap()["ready"], json!(true));
        assert_eq!(client.host.storage[CLIENT_ID_KEY], CLIENT);

        // Saving the same ID again stays ready and keeps any session.
        client
            .host
            .storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        client.configure(&json!({ "client_id": CLIENT })).unwrap();
        assert_eq!(client.setup().unwrap()["ready"], json!(true));
        assert!(client.host.storage.contains_key(SESSION_KEY));
    }

    #[test]
    fn configure_refuses_a_bad_client_id_and_stays_unready() {
        let mut client = Client::new(FakeHost::default());
        for bad in [
            json!({ "client_id": "too-short" }),
            json!({ "client_id": 7 }),
            json!({}),
        ] {
            let error = client.configure(&bad).unwrap_err();
            assert!(error.contains("client_id"), "{error}");
        }
        assert_eq!(client.setup().unwrap()["ready"], json!(false));
        assert!(!client.host.storage.contains_key(CLIENT_ID_KEY));
    }

    #[test]
    fn set_client_id_validates_and_drops_stale_tokens() {
        let mut host = FakeHost::default();
        host.storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        let mut client = Client::new(host);

        let error = client.set_client_id("too-short").unwrap_err();
        assert!(error.starts_with("invalid_client_id"), "{error}");
        assert!(!client.host.storage.contains_key(CLIENT_ID_KEY));

        client
            .set_client_id("0123456789ABCDEF0123456789ABCDEF")
            .unwrap();
        assert_eq!(client.host.storage[CLIENT_ID_KEY], CLIENT);
        assert!(
            !client.host.storage.contains_key(SESSION_KEY),
            "a first client id starts a clean session"
        );

        client
            .host
            .storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        client.set_client_id(CLIENT).unwrap();
        assert!(
            client.host.storage.contains_key(SESSION_KEY),
            "the same client id keeps tokens"
        );

        client
            .set_client_id("fedcba9876543210fedcba9876543210")
            .unwrap();
        assert!(
            !client.host.storage.contains_key(SESSION_KEY),
            "a different app invalidates the old tokens"
        );
    }

    #[test]
    fn expiry_decision_uses_the_stored_deadline() {
        let mut session = Session::default();
        assert!(
            !session.expired(1_000_000, 60),
            "no deadline is not expired"
        );
        session.expires_at = Some(1_000_000);
        assert!(!session.expired(999_000, 60));
        assert!(session.expired(999_950, 60), "skew counts as expired");
        assert!(session.expired(1_000_000, 0));
        assert!(session.expired(2_000_000, 0));
    }

    #[test]
    fn token_expiry_needs_both_a_date_and_expires_in() {
        let with =
            Session::from_token(&json!({"access_token":"A","expires_in":3600}), Some(100)).unwrap();
        assert_eq!(with.expires_at, Some(3700));
        let without =
            Session::from_token(&json!({"access_token":"A","expires_in":3600}), None).unwrap();
        assert_eq!(without.expires_at, None);
    }

    #[test]
    fn errors_are_short_and_single_line() {
        let body = format!("line one\nline two {}", "x".repeat(1000));
        let text = snippet(&body);
        assert!(!text.contains('\n'));
        assert!(text.chars().count() <= 240);
        assert_eq!(snippet("  \n "), "(empty body)");
    }
}
