//! The Spotify client: two ways in, one set of exports.
//!
//! * **Quick** (default): the host's `web_login` window yields the `sp_dc`
//!   cookie, [`webtoken`] mints a web-player token from it, and [`graphql`]
//!   reads the library the way the web player does. Unofficial, no developer
//!   app, and it can stop working when Spotify changes something.
//! * **Official** (kept for listeners who saved a Client ID before 1.3):
//!   Authorization Code + PKCE with their own developer app, reading
//!   `api.spotify.com/v1`. New listeners never see this card; quick sign-in is
//!   the whole normal experience.
//!
//! All state is in the host's key/value store, so every export call can start
//! from scratch. No client secret is ever read or written.

use crate::graphql;
use crate::host::{http_date_to_unix, Host, HttpRequest, HttpResponse, Method};
use crate::parse;
use crate::pkce;
use crate::url;
use crate::webtoken;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const CLIENT_ID_KEY: &str = "client_id";
pub const SESSION_KEY: &str = "session";
/// The quick-mode token (separate from the PKCE `session`, so switching ways
/// never clobbers the other one).
pub const WEB_SESSION_KEY: &str = "web_session";
/// The `sp_dc` cookie, used to mint a new web token without another window.
pub const SP_DC_KEY: &str = "sp_dc";
/// `1` when the last quick attempt failed because Spotify changed something.
/// A hint only: setup ignores it, and every new sign-in clears it first.
pub const QUICK_BROKEN_KEY: &str = "quick_broken";

const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const API: &str = "https://api.spotify.com/v1";
/// The playlist-tracks page is trimmed to what the host's entries need.
const TRACK_FIELDS: &str =
    "items(track(name,duration_ms,album(name),artists(name),is_local,type)),next,total";
/// A guard against a `next` loop, not a real limit (40 x 50 = 2000 playlists).
const MAX_PLAYLIST_PAGES: usize = 40;
/// How many pages with no song in them one host call walks over.
const MAX_SONGLESS_PAGES: usize = 5;

pub const NEEDS_CLIENT_ID: &str = "needs_client_id: create a free app at developer.spotify.com, add redirect URI http://127.0.0.1:43821/callback, then paste its Client ID";

pub const SETUP_TITLE: &str = "Connect your Spotify developer app";
pub const SETUP_HELP: &str = concat!(
    "1. Create a free app at the Spotify developer dashboard and choose \"Web API\".\n",
    "2. In the app's settings, add the redirect URI shown below exactly.\n",
    "3. Copy the app's Client ID (32 letters and numbers) and paste it here.\n",
    "Your Client ID stays on this computer. No password or secret is needed.",
);
pub const DASHBOARD_URL: &str = "https://developer.spotify.com/dashboard";

pub const QUICK_TITLE: &str = "Sign in with Spotify";
pub const QUICK_HELP: &str = concat!(
    "1. Press Log in and sign in with your normal Spotify account in the small window.\n",
    "2. Close the window when Spotify says you are signed in; your playlists appear next.\n",
    "This uses Spotify's web-player sign-in, which is not an official Spotify integration and may stop working at any time. If it does, try again later: a plugin update will fix it.",
);
/// One line the host shows as-is when Spotify refuses the web sign-in for a
/// reason that is not the listener's. It deliberately says nothing about
/// developer apps: there is nothing for a normal listener to set up.
pub const QUICK_DOWN: &str = "Spotify sign-in isn't working right now (Spotify changed something). Try again later; a plugin update will fix it.";
/// Spotify answered, and not with this playlist (deleted, or not shared).
const LIST_REFUSED: &str = "Spotify did not give this playlist.";
/// Only shown on the card for a listener who already saved a Client ID: the
/// last quick attempt's reason, on top of that card.
pub const BROKEN_PREFIX: &str = "Quick sign-in isn't working right now (Spotify changed something). You can still connect with your own free developer app:";

pub type ApiError = String;
pub type Result<T> = std::result::Result<T, ApiError>;

/// One page of a list in quick mode.
struct TracksPage {
    entries: Vec<parse::Entry>,
    /// Where the next page starts, when there is one.
    next: Option<u64>,
}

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

/// A quick-mode token. It has no refresh token: `sp_dc` in storage is what
/// mints the next one, and `expires_at` comes from the token reply.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSession {
    pub access_token: String,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub user: Option<String>,
}

impl WebSession {
    pub fn expired(&self, now: i64, skew: i64) -> bool {
        self.expires_at
            .is_some_and(|at| now.saturating_add(skew) >= at)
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

    // ---- quick-mode state ------------------------------------------------

    fn quick_broken(&mut self) -> Result<bool> {
        Ok(self.get(QUICK_BROKEN_KEY)?.as_deref() == Some("1"))
    }

    /// Remember that Spotify refused the web sign-in in a way this plugin
    /// cannot fix. Never a silent failure: the log line says why, and the hint
    /// keeps a stale stored session from being reused. It never stops the
    /// listener from trying quick sign-in again.
    fn set_quick_broken(&mut self, why: &str) {
        self.host
            .log(&format!("spotify-import: quick sign-in disabled: {why}"));
        let _ = self.host.storage_put(QUICK_BROKEN_KEY, "1");
    }

    fn clear_quick_broken(&mut self) {
        let _ = self.host.storage_remove(QUICK_BROKEN_KEY);
    }

    fn load_web_session(&mut self) -> Result<Option<WebSession>> {
        let Some(raw) = self.get(WEB_SESSION_KEY)? else {
            return Ok(None);
        };
        let session: WebSession = serde_json::from_str(&raw)
            .map_err(|error| format!("stored Spotify web session is unreadable: {error}"))?;
        Ok((!session.access_token.is_empty()).then_some(session))
    }

    fn save_web_session(&mut self, session: &WebSession) -> Result<()> {
        let raw = serde_json::to_string(session)
            .map_err(|error| format!("could not encode the Spotify web session: {error}"))?;
        self.host.storage_put(WEB_SESSION_KEY, &raw)
    }

    fn clear_web_session(&mut self) {
        let _ = self.host.storage_remove(WEB_SESSION_KEY);
    }

    fn sp_dc(&mut self) -> Result<Option<String>> {
        Ok(self.get(SP_DC_KEY)?.filter(|value| !value.is_empty()))
    }

    /// The quick session to use. The hint keeps a stored session from being
    /// reused after Spotify changed something (a new sign-in may still work),
    /// but it never stops `login` from trying again.
    fn quick(&mut self) -> Result<Option<WebSession>> {
        if self.quick_broken()? {
            return Ok(None);
        }
        self.load_web_session()
    }

    // ---- exports -----------------------------------------------------------

    /// No network: the host's UI can call this on every page.
    pub fn logged_in(&mut self) -> Result<Value> {
        if !self.quick_broken()? {
            if let Some(session) = self.load_web_session()? {
                return Ok(json!({ "logged_in": true, "user": session.user }));
            }
        }
        let session = self.load_session()?;
        Ok(json!({
            "logged_in": session.is_some(),
            "user": session.and_then(|session| session.user),
        }))
    }

    /// No network: the host's setup card asks this before login. With no saved
    /// Client ID there is nothing to set up, so this always answers `ready`
    /// with no fields or links, whatever the last quick attempt recorded. The
    /// Client-ID card exists only for listeners who saved one in an older
    /// version, and keeps its old shape for them.
    pub fn setup(&mut self) -> Result<Value> {
        // Quick sign-in always comes first (1.3.1): a Client ID saved in an
        // older version only shows its card once quick sign-in has broken.
        if self.client_id()?.is_some() && self.quick_broken()? {
            let help = format!("{BROKEN_PREFIX}\n{SETUP_HELP}");
            return self.client_setup(&help);
        }
        Ok(json!({
            "ready": true,
            "title": QUICK_TITLE,
            "help": QUICK_HELP,
            "link": Value::Null,
            "copy": [],
            "fields": [],
        }))
    }

    /// The official path's card: one Client ID field, the redirect URI to copy
    /// and the dashboard link.
    fn client_setup(&mut self, help: &str) -> Result<Value> {
        let ready = matches!(self.client_id()?, Some(id) if pkce::valid_client_id(&id));
        Ok(json!({
            "ready": ready,
            "title": SETUP_TITLE,
            "help": help,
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
        self.clear_web_session();
        self.clear_session();
        // Quick mode's cookie is a session too: signing out must end it.
        let _ = self.host.storage_remove(SP_DC_KEY);
        // Signing out is also a fresh start: the next import may try the
        // quick window again, which is how a later success clears the flag.
        self.clear_quick_broken();
        Ok(json!({ "ok": true }))
    }

    pub fn login(&mut self) -> Result<Value> {
        // A saved Client ID means this listener set up the official path in an
        // older version; keep that route for them. Everyone else always tries
        // quick sign-in again: `quick_broken` is a hint, never a lock.
        // Quick sign-in first, always (1.3.1: a Client ID saved in an older
        // version used to skip it, and that path left listeners signed out).
        // The saved Client ID is only the fallback when quick mode is down.
        self.clear_quick_broken();
        match self.login_quick() {
            Err(error) if error == QUICK_DOWN && self.client_id()?.is_some() => {
                self.host
                    .log("spotify-import: quick sign-in is down, trying the saved Client ID");
                self.login_official()
            }
            other => other,
        }
    }

    /// Sign in the way the web player does: one window, one cookie, one token.
    /// A refusal that means Spotify changed the flow stores `quick_broken` as
    /// a hint and returns [`QUICK_DOWN`], one plain line with no setup card to
    /// send the listener to; pressing Log in again retries quick mode.
    fn login_quick(&mut self) -> Result<Value> {
        let cookies = self
            .host
            .web_login()
            .map_err(|error| friendly_web_login(&error))?;
        let sp_dc = cookies
            .get(webtoken::COOKIE)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or("login failed: the sign-in window returned no Spotify session cookie")?;
        self.host.storage_put(SP_DC_KEY, &sp_dc)?;

        let session = match webtoken::mint(&mut self.host, &sp_dc)? {
            webtoken::Mint::Token {
                access,
                expires_at,
                user,
            } => WebSession {
                access_token: access,
                expires_at,
                user,
            },
            // A cookie from a minute ago that is no sign-in: the flow changed.
            webtoken::Mint::SignedOut => {
                self.set_quick_broken("Spotify did not accept a new sign-in");
                return Err(QUICK_DOWN.to_string());
            }
            webtoken::Mint::Broken(why) => {
                self.set_quick_broken(&why);
                return Err(QUICK_DOWN.to_string());
            }
            webtoken::Mint::Later(why) => return Err(format!("login failed: {why}")),
        };

        // Prove the token actually reads this account before saying "signed
        // in": a rotated query hash or a closed door is caught here, with the
        // fallback card already in place.
        match graphql::query(
            &mut self.host,
            &session.access_token,
            "fetchLibraryTracks",
            webtoken::WEB_API.liked,
            json!({ "offset": 0, "limit": 1 }),
        ) {
            Ok(_) => {}
            Err(graphql::Error::Auth(why)) | Err(graphql::Error::Changed(why)) => {
                self.set_quick_broken(&why);
                return Err(QUICK_DOWN.to_string());
            }
            Err(graphql::Error::Later(why)) => self
                .host
                .log(&format!("spotify-import: library probe skipped: {why}")),
        }

        self.save_web_session(&session)?;
        self.clear_quick_broken();
        let user = session
            .user
            .clone()
            .unwrap_or_else(|| "Spotify user".to_string());
        Ok(json!({ "ok": true, "user": user }))
    }

    /// The official path, reachable only for a listener who saved a Client ID
    /// in an older version (or through the `set_client_id` export).
    fn login_official(&mut self) -> Result<Value> {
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
        let Some(session) = self.quick()? else {
            return self.lists_official();
        };
        let lists = self.lists_quick(session);
        if lists.as_ref().is_err_and(|error| error == QUICK_DOWN) {
            self.set_quick_broken("the library query was refused");
        }
        lists
    }

    fn lists_official(&mut self) -> Result<Value> {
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
        let Some(session) = self.quick()? else {
            return self.tracks_official(list_id, cursor);
        };
        // One refused playlist says nothing about the sign-in: the host skips
        // it and asks for the next one.
        self.tracks_quick(session, list_id, cursor).map_err(|error| {
            if error == QUICK_DOWN { LIST_REFUSED.to_string() } else { error }
        })
    }

    fn tracks_official(&mut self, list_id: &str, cursor: Option<&str>) -> Result<Value> {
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

    // ---- quick mode: the same shapes, read through the web player --------

    /// Liked Songs first, then every playlist. Counts come from the liked
    /// page's total; the library query does not select a per-playlist count,
    /// so those are 0 ("unknown" in the host's words) rather than a guess.
    fn lists_quick(&mut self, mut session: WebSession) -> Result<Value> {
        let liked = self.web_query(
            &mut session,
            "fetchLibraryTracks",
            webtoken::WEB_API.liked,
            json!({ "offset": 0, "limit": 1 }),
        )?;
        let total = graphql::liked_total(&liked.json);
        let mut lists = vec![json!({
            "id": "liked",
            "name": "Liked Songs",
            "count": total,
            "kind": "liked",
        })];
        let mut offset = 0u64;
        for _ in 0..MAX_PLAYLIST_PAGES {
            let page = self.web_query(
                &mut session,
                "libraryV3",
                webtoken::WEB_API.library,
                json!({
                    "offset": offset,
                    "limit": 50,
                    "filters": [],
                    "order": Value::Null,
                    "textFilter": Value::Null,
                    "features": [],
                    // Playlists inside folders too, not only the top level.
                    "flatten": true,
                    "includeFoldersWhenFlattening": true,
                }),
            )?;
            let (playlists, more) = graphql::playlists(&page.json);
            for playlist in playlists {
                lists.push(json!({
                    "id": playlist.id,
                    "name": playlist.name,
                    "count": playlist.count,
                    "kind": "playlist",
                }));
            }
            if !more {
                break;
            }
            offset += 50;
        }
        Ok(json!({ "lists": lists }))
    }

    fn tracks_quick(
        &mut self,
        mut session: WebSession,
        list_id: &str,
        cursor: Option<&str>,
    ) -> Result<Value> {
        if list_id.is_empty() {
            return Err("missing list id".into());
        }
        let offset = match cursor {
            Some(cursor) if !cursor.is_empty() => parse_offset(cursor)?,
            _ => 0,
        };
        let mut page = self.tracks_page(&mut session, list_id, offset)?;
        // A page can hold only podcasts and removed songs. The host reads an
        // empty page as the end, so go on to the next one with songs.
        for _ in 0..MAX_SONGLESS_PAGES {
            let (true, Some(next)) = (page.entries.is_empty(), page.next) else {
                break;
            };
            page = self.tracks_page(&mut session, list_id, next)?;
        }
        let entries: Vec<Value> = page.entries.iter().map(parse::Entry::to_json).collect();
        let next = page.next.map(|offset| offset.to_string());
        Ok(json!({ "entries": entries, "next": next }))
    }

    /// The songs of one list from `offset` on, one query's worth.
    fn tracks_page(
        &mut self,
        session: &mut WebSession,
        list_id: &str,
        offset: u64,
    ) -> Result<TracksPage> {
        let (entries, items, total, limit) = if list_id == "liked" {
            let reply = self.web_query(
                session,
                "fetchLibraryTracks",
                webtoken::WEB_API.liked,
                json!({ "offset": offset, "limit": 50 }),
            )?;
            (
                graphql::liked_entries(&reply.json),
                graphql::item_count(&reply.json),
                graphql::liked_total(&reply.json),
                50,
            )
        } else {
            if !parse::valid_playlist_id(list_id) {
                return Err("invalid_playlist_id".into());
            }
            let reply = self.web_query(
                session,
                "fetchPlaylist",
                webtoken::WEB_API.playlist,
                json!({
                    "uri": format!("spotify:playlist:{list_id}"),
                    "offset": offset,
                    "limit": 100,
                    "enableWatchFeedEntrypoint": false,
                }),
            )?;
            (
                graphql::playlist_entries(&reply.json),
                graphql::item_count(&reply.json),
                graphql::playlist_total(&reply.json),
                100,
            )
        };
        // A page with no items at all ends the walk, so a wrong total cannot
        // spin the host for hundreds of pages.
        let end = offset.saturating_add(limit);
        Ok(TracksPage { entries, next: (items > 0 && end < total).then_some(end) })
    }

    /// One quick-mode query with the two refresh rules the brief asks for: a
    /// 401 mints a new token from `sp_dc` once and retries; a response whose
    /// `Date` says the token is about to expire refreshes it before the next
    /// call. Anything else is reported with enough detail to say whether the
    /// flow changed or Spotify is just busy.
    fn web_query(
        &mut self,
        session: &mut WebSession,
        name: &str,
        hash: &str,
        variables: Value,
    ) -> Result<graphql::Reply> {
        let reply = match graphql::query(
            &mut self.host,
            &session.access_token,
            name,
            hash,
            variables.clone(),
        ) {
            Ok(reply) => reply,
            Err(graphql::Error::Auth(_)) => {
                let fresh = self.remint(session)?;
                *session = fresh;
                match graphql::query(&mut self.host, &session.access_token, name, hash, variables) {
                    Ok(reply) => reply,
                    Err(graphql::Error::Auth(why)) => {
                        self.clear_web_session();
                        return Err(format!("login_required: {why}"));
                    }
                    Err(other) => return Err(self.web_error(other)),
                }
            }
            Err(other) => return Err(self.web_error(other)),
        };
        if let Some(now) = reply.date {
            if session.expires_at.is_some() && session.expired(now, 60) {
                if let Ok(fresh) = self.remint(session) {
                    *session = fresh;
                }
            }
        }
        Ok(reply)
    }

    /// A new web token from the stored `sp_dc`, no window needed.
    fn remint(&mut self, session: &WebSession) -> Result<WebSession> {
        let sp_dc = self
            .sp_dc()?
            .ok_or_else(|| "login_required: sign in to Spotify again".to_string())?;
        match webtoken::mint(&mut self.host, &sp_dc)? {
            webtoken::Mint::Token {
                access,
                expires_at,
                user,
            } => {
                let fresh = WebSession {
                    access_token: access,
                    expires_at,
                    user: user.or_else(|| session.user.clone()),
                };
                self.save_web_session(&fresh)?;
                Ok(fresh)
            }
            webtoken::Mint::SignedOut => {
                self.clear_web_session();
                let _ = self.host.storage_remove(SP_DC_KEY);
                Err("login_required: sign in to Spotify again".to_string())
            }
            webtoken::Mint::Broken(why) => {
                self.set_quick_broken(&why);
                Err(QUICK_DOWN.to_string())
            }
            webtoken::Mint::Later(why) => Err(format!(
                "login_required: could not refresh the Spotify token: {why}"
            )),
        }
    }

    fn web_error(&mut self, error: graphql::Error) -> String {
        match error {
            graphql::Error::Auth(why) => format!("login_required: {why}"),
            graphql::Error::Changed(why) => {
                self.host.log(&format!("spotify-import: query refused: {why}"));
                QUICK_DOWN.to_string()
            }
            graphql::Error::Later(why) => why,
        }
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

/// A cursor from `library_tracks` is the page offset this plugin handed out,
/// so only digits are accepted.
fn parse_offset(cursor: &str) -> Result<u64> {
    if cursor.len() > 9 || !cursor.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("invalid_cursor: expected a page offset".into());
    }
    cursor
        .parse::<u64>()
        .map_err(|_| "invalid_cursor: expected a page offset".into())
}

/// The host door's message ("web_login: cancelled: ...") as something worth
/// reading in a toast.
fn friendly_web_login(error: &str) -> String {
    let lower = error.to_ascii_lowercase();
    if lower.contains("cancelled") {
        "login cancelled: the sign-in window was closed".to_string()
    } else if lower.contains("timeout") {
        "login timed out: the sign-in window was open too long, try again".to_string()
    } else if lower.contains("unavailable") {
        "login unavailable: Ebb could not open the sign-in window".to_string()
    } else {
        error.to_string()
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
        cookies: BTreeMap<String, String>,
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

        fn web_login(&mut self) -> Result<BTreeMap<String, String>> {
            if self.cookies.is_empty() {
                return Err("web_login: unavailable: no sign-in window".into());
            }
            Ok(self.cookies.clone())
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
        // Most tests exercise the official path; quick mode has its own.
        official(host);
    }

    fn official(host: &mut FakeHost) {
        host.storage
            .insert(QUICK_BROKEN_KEY.to_string(), "1".to_string());
    }

    fn web_session(access: &str, expires_at: Option<i64>) -> String {
        serde_json::to_string(&WebSession {
            access_token: access.to_string(),
            expires_at,
            user: Some("Kai".to_string()),
        })
        .unwrap()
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
            client.login_official().unwrap(),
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
    fn login_without_a_saved_client_id_retries_quick_sign_in() {
        let mut host = FakeHost::default();
        official(&mut host);
        let mut client = Client::new(host);
        let error = client.login().unwrap_err();
        assert!(
            error.contains("could not open the sign-in window"),
            "{error}"
        );
        assert!(!error.contains("Client ID"), "{error}");
        assert!(!error.contains("developer"), "{error}");
        assert!(
            !client.host.storage.contains_key(QUICK_BROKEN_KEY),
            "a user-started login clears the hint"
        );
        assert!(client.host.requests.is_empty());
    }

    #[test]
    fn login_official_needs_a_saved_client_id() {
        let mut host = FakeHost::default();
        official(&mut host);
        let mut client = Client::new(host);
        assert_eq!(client.login_official().unwrap_err(), NEEDS_CLIENT_ID);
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
        let error = client.login_official().unwrap_err();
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
        let error = client.login_official().unwrap_err();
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
        let error = client.login_official().unwrap_err();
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
    fn a_broken_hint_never_shows_a_client_id_card_to_a_new_listener() {
        let mut host = FakeHost::default();
        official(&mut host);
        let mut client = Client::new(host);
        let setup = client.setup().unwrap();

        assert_eq!(setup["ready"], json!(true));
        assert_eq!(setup["title"], QUICK_TITLE);
        assert_eq!(setup["help"], QUICK_HELP);
        assert_eq!(setup["link"], Value::Null);
        assert_eq!(setup["copy"], json!([]));
        assert_eq!(setup["fields"], json!([]));
        assert!(
            !setup["help"].as_str().unwrap().contains("developer"),
            "nothing points a new listener at a developer app"
        );

        // A saved ID is the only reason the old card comes back.
        client.set_client_id(CLIENT).unwrap();
        let setup = client.setup().unwrap();
        assert_eq!(setup["ready"], json!(true));
        assert_eq!(setup["title"], SETUP_TITLE);
        let help = setup["help"].as_str().unwrap();
        assert!(help.starts_with(BROKEN_PREFIX), "{help}");
        assert!(help.contains("\n1. Create a free app"), "{help}");
        assert!(help.contains("\n2. ") && help.contains("\n3. "), "{help}");
        assert!(help.contains("Web API"), "{help}");
        assert!(help.contains("redirect URI"), "{help}");
        assert!(help.contains("Client ID"), "{help}");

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

        // Without the hint, quick sign-in comes first: no card at all.
        client.clear_quick_broken();
        assert_eq!(client.setup().unwrap()["title"], QUICK_TITLE);
        assert_eq!(client.setup().unwrap()["ready"], json!(true));

        assert!(
            client.host.requests.is_empty(),
            "the setup card never touches the network"
        );
    }

    #[test]
    fn configure_stores_the_client_id_and_setup_becomes_ready() {
        let mut host = FakeHost::default();
        official(&mut host);
        let mut client = Client::new(host);
        let reply = client
            .configure(&json!({ "client_id": "0123456789ABCDEF0123456789ABCDEF" }))
            .unwrap();
        assert_eq!(reply, json!({ "ok": true }));
        let setup = client.setup().unwrap();
        assert_eq!(setup["ready"], json!(true));
        assert_eq!(setup["title"], SETUP_TITLE, "a saved ID keeps the old card");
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
    fn configure_refuses_a_bad_client_id_and_stays_on_quick_sign_in() {
        let mut host = FakeHost::default();
        official(&mut host);
        let mut client = Client::new(host);
        for bad in [
            json!({ "client_id": "too-short" }),
            json!({ "client_id": 7 }),
            json!({}),
        ] {
            let error = client.configure(&bad).unwrap_err();
            assert!(error.contains("client_id"), "{error}");
        }
        assert!(!client.host.storage.contains_key(CLIENT_ID_KEY));
        assert_eq!(
            client.setup().unwrap()["title"],
            QUICK_TITLE,
            "a refused ID must not conjure the old card"
        );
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

    // ---- quick mode -------------------------------------------------------

    const TOKEN_REPLY: &str = r#"{"accessToken":"BQWEB","accessTokenExpirationTimestampMs":1797208949526,"isAnonymous":false}"#;

    fn quick_host(replies: Vec<HttpResponse>) -> FakeHost {
        let mut host = FakeHost {
            replies: replies.into(),
            ..Default::default()
        };
        host.cookies.insert("sp_dc".into(), "COOKIE".into());
        host
    }

    #[test]
    fn quick_setup_needs_no_card_and_never_touches_the_network() {
        let mut client = Client::new(FakeHost::default());
        let setup = client.setup().unwrap();
        assert_eq!(setup["ready"], json!(true));
        assert_eq!(setup["title"], QUICK_TITLE);
        assert_eq!(setup["link"], Value::Null);
        assert_eq!(setup["fields"], json!([]));
        assert_eq!(setup["copy"], json!([]));
        let help = setup["help"].as_str().unwrap();
        assert!(help.starts_with("1. Press Log in"), "{help}");
        assert!(
            help.contains("not an official Spotify integration"),
            "{help}"
        );
        assert!(!help.contains("developer"), "{help}");
        assert!(help.is_ascii(), "the default font is ASCII only: {help}");
        assert!(client.host.requests.is_empty());
    }

    #[test]
    fn quick_login_stores_the_cookie_token_and_proves_the_account() {
        let mut client = Client::new(quick_host(vec![
            reply(200, r#"{"serverTime":1797206734}"#),
            dated(200, TOKEN_REPLY, DATE),
            reply(
                200,
                r#"{"data":{"me":{"library":{"tracks":{"items":[],"totalCount":0}}}}}"#,
            ),
        ]));

        assert_eq!(
            client.login().unwrap(),
            json!({ "ok": true, "user": "Spotify user" })
        );
        assert_eq!(client.host.storage[SP_DC_KEY], "COOKIE");
        let stored: WebSession =
            serde_json::from_str(&client.host.storage[WEB_SESSION_KEY]).unwrap();
        assert_eq!(stored.access_token, "BQWEB");
        assert_eq!(stored.expires_at, Some(1_797_208_949));
        assert!(!client.host.storage.contains_key(QUICK_BROKEN_KEY));
        assert_eq!(
            client.logged_in().unwrap(),
            json!({ "logged_in": true, "user": null }),
            "the token reply carries no display name"
        );

        let token_request = &client.host.requests[1];
        assert!(token_request
            .url
            .starts_with("https://open.spotify.com/api/token"));
        assert_eq!(token_request.headers[0].1, "sp_dc=COOKIE");
        let probe = &client.host.requests[2];
        assert_eq!(probe.url, webtoken::QUERY);
        assert_eq!(probe.headers[0].1, "Bearer BQWEB");
        assert!(probe
            .body
            .as_deref()
            .unwrap()
            .contains("fetchLibraryTracks"));
    }

    #[test]
    fn a_refused_quick_login_returns_one_plain_line_and_keeps_the_card_away() {
        let mut client = Client::new(quick_host(vec![
            reply(200, r#"{"serverTime":1797206734}"#),
            reply(400, r#"{"totpVerExpired":"error"}"#),
        ]));
        assert_eq!(client.login().unwrap_err(), QUICK_DOWN);
        assert!(!QUICK_DOWN.contains("Client ID"), "{QUICK_DOWN}");
        assert!(!QUICK_DOWN.contains("developer"), "{QUICK_DOWN}");
        assert_eq!(client.host.storage[QUICK_BROKEN_KEY], "1");
        assert!(
            client.host.logs.iter().any(|line| line.contains("version")),
            "logs: {:?}",
            client.host.logs
        );

        let setup = client.setup().unwrap();
        assert_eq!(setup["ready"], json!(true));
        assert_eq!(setup["title"], QUICK_TITLE);
        assert_eq!(setup["fields"], json!([]));
        assert_eq!(setup["link"], Value::Null);
        assert!(!setup["help"].as_str().unwrap().contains("developer"));
    }

    #[test]
    fn login_retries_quick_after_a_broken_attempt_and_clears_the_hint() {
        let mut client = Client::new(quick_host(vec![
            reply(200, r#"{"serverTime":1797206734}"#),
            reply(400, r#"{"totpVerExpired":"error"}"#),
        ]));
        assert_eq!(client.login().unwrap_err(), QUICK_DOWN);
        assert_eq!(client.host.storage[QUICK_BROKEN_KEY], "1");

        // The next Log in is user-started: it clears the hint, opens the
        // normal window again and succeeds.
        client.host.replies = vec![
            reply(200, r#"{"serverTime":1797206734}"#),
            dated(200, TOKEN_REPLY, DATE),
            reply(
                200,
                r#"{"data":{"me":{"library":{"tracks":{"items":[],"totalCount":0}}}}}"#,
            ),
        ]
        .into();
        assert_eq!(
            client.login().unwrap(),
            json!({ "ok": true, "user": "Spotify user" })
        );
        assert!(!client.host.storage.contains_key(QUICK_BROKEN_KEY));
        assert!(client.host.storage.contains_key(WEB_SESSION_KEY));
        assert_eq!(client.setup().unwrap()["title"], QUICK_TITLE);
    }

    #[test]
    fn a_saved_client_id_never_skips_quick_sign_in() {
        // 1.3.1: a listener who saved a Client ID in an older version still
        // gets the normal sign-in window first, and no setup card.
        let mut host = FakeHost::default();
        host.storage.insert(CLIENT_ID_KEY.to_string(), CLIENT.to_string());
        let mut client = Client::new(host);
        assert_eq!(client.setup().unwrap()["title"], QUICK_TITLE);
        let error = client.login().unwrap_err();
        assert!(error.contains("could not open the sign-in window"), "{error}");
        assert!(client.host.loopback_urls.is_empty(), "the developer path was not used");
    }

    #[test]
    fn a_saved_client_id_is_the_fallback_when_quick_sign_in_is_down() {
        let mut host = FakeHost {
            replies: [
                reply(200, r#"{"serverTime":1797206734}"#),
                reply(400, r#"{"totpVerExpired":"error"}"#),
            ]
            .into(),
            ..Default::default()
        };
        host.cookies.insert("sp_dc".into(), "COOKIE".into());
        host.storage.insert(CLIENT_ID_KEY.to_string(), CLIENT.to_string());
        let mut client = Client::new(host);
        client.host.random = ["ab".repeat(32), "cd".repeat(16)].into();
        let error = client.login().unwrap_err();
        assert!(error.contains("state mismatch"), "{error}");
        assert_eq!(client.host.loopback_urls.len(), 1, "fell back to the saved Client ID");
    }

    #[test]
    fn quick_sign_in_succeeds_even_with_a_saved_client_id() {
        let mut host = FakeHost {
            replies: [
                reply(200, r#"{"serverTime":1797206734}"#),
                reply(200, r#"{"accessToken":"BQ-token","accessTokenExpirationTimestampMs":1900000000000,"isAnonymous":false}"#),
                reply(200, r#"{"data":{"me":{"library":{"tracks":{"totalCount":239}}}}}"#),
            ]
            .into(),
            ..Default::default()
        };
        host.cookies.insert("sp_dc".into(), "COOKIE".into());
        host.storage.insert(CLIENT_ID_KEY.to_string(), CLIENT.to_string());
        let mut client = Client::new(host);
        let ok = client.login().unwrap();
        assert_eq!(ok["user"], json!("Spotify user"));
        assert!(client.host.loopback_urls.is_empty());
        assert_eq!(client.logged_in().unwrap()["logged_in"], json!(true));
    }

    #[test]
    fn a_broken_re_mint_returns_the_plain_line_instead_of_a_card() {
        let mut host = FakeHost {
            replies: [
                reply(401, ""),
                reply(200, r#"{"serverTime":1797206734}"#),
                reply(400, r#"{"totpVerExpired":"error"}"#),
            ]
            .into(),
            ..Default::default()
        };
        host.storage.insert(
            WEB_SESSION_KEY.into(),
            web_session("OLD", Some(1_900_000_000)),
        );
        host.storage.insert(SP_DC_KEY.into(), "COOKIE".into());
        let mut client = Client::new(host);

        assert_eq!(client.lists().unwrap_err(), QUICK_DOWN);
        assert_eq!(client.host.storage[QUICK_BROKEN_KEY], "1");
        assert_eq!(client.setup().unwrap()["title"], QUICK_TITLE);
    }

    #[test]
    fn a_cancelled_window_is_the_users_choice_not_a_broken_flow() {
        let mut client = Client::new(FakeHost::default());
        let error = client.login().unwrap_err();
        assert!(
            error.contains("could not open the sign-in window"),
            "{error}"
        );
        assert!(!client.host.storage.contains_key(QUICK_BROKEN_KEY));
        assert!(client.host.requests.is_empty());
        assert!(friendly_web_login("web_login: cancelled: closed").contains("cancelled"));
        assert!(friendly_web_login("web_login: timeout: 300 s").contains("timed out"));
    }

    #[test]
    fn a_401_mints_a_new_web_token_from_the_cookie_once() {
        let mut host = FakeHost {
            replies: [
                reply(401, ""),
                reply(200, r#"{"serverTime":1797206734}"#),
                dated(200, TOKEN_REPLY, DATE),
                reply(
                    200,
                    include_str!("../tests/fixtures/graphql_liked.json"),
                ),
                reply(
                    200,
                    r#"{"data":{"me":{"libraryV3":{"items":[{"item":{"__typename":"PlaylistResponseWrapper","data":{"__typename":"Playlist","uri":"spotify:playlist:5v5ETK9WFXAnGkJ1Xtq3ZD","name":"Late night"}}}],"totalCount":1,"pagingInfo":{"offset":0,"limit":50}}}}}"#,
                ),
            ]
            .into(),
            ..Default::default()
        };
        host.storage.insert(
            WEB_SESSION_KEY.into(),
            web_session("OLD", Some(1_900_000_000)),
        );
        host.storage.insert(SP_DC_KEY.into(), "COOKIE".into());
        let mut client = Client::new(host);

        let lists = client.lists().unwrap()["lists"].clone();
        assert_eq!(lists[0]["id"], "liked");
        assert_eq!(lists[0]["count"], 128);
        assert_eq!(lists[1]["name"], "Late night");

        assert!(client.host.requests[2]
            .url
            .starts_with(TOKEN_REPLY_URL_HINT));
        assert_eq!(
            client.host.requests[3].headers[0].1, "Bearer BQWEB",
            "the retried query carries the refreshed token"
        );
        let stored: WebSession =
            serde_json::from_str(&client.host.storage[WEB_SESSION_KEY]).unwrap();
        assert_eq!(stored.access_token, "BQWEB");
        assert_eq!(
            stored.user.as_deref(),
            Some("Kai"),
            "the name survives a refresh"
        );
    }

    const TOKEN_REPLY_URL_HINT: &str = "https://open.spotify.com/api/token";

    #[test]
    fn quick_lists_are_liked_first_with_paged_playlists() {
        let mut host = FakeHost {
            replies: [
                reply(200, include_str!("../tests/fixtures/graphql_liked.json")),
                reply(200, include_str!("../tests/fixtures/graphql_library.json")),
                reply(
                    200,
                    r#"{"data":{"me":{"libraryV3":{"items":[],"totalCount":60,"pagingInfo":{"offset":50,"limit":50}}}}}"#,
                ),
            ]
            .into(),
            ..Default::default()
        };
        host.storage.insert(
            WEB_SESSION_KEY.into(),
            web_session("BQWEB", Some(1_900_000_000)),
        );
        host.storage.insert(SP_DC_KEY.into(), "COOKIE".into());
        let mut client = Client::new(host);

        let lists = client.lists().unwrap()["lists"].clone();
        assert!(
            client.host.requests[1].body.as_deref().unwrap().contains("\"flatten\":true"),
            "playlists inside folders are listed too"
        );
        assert_eq!(lists[0]["id"], "liked");
        assert_eq!(lists[0]["count"], 128);
        assert_eq!(lists[1]["id"], "5v5ETK9WFXAnGkJ1Xtq3ZD");
        assert_eq!(lists[1]["name"], "Late night");
        assert_eq!(lists[1]["kind"], "playlist");
        assert_eq!(lists[1]["count"], 0, "the library query has no track count");
        assert_eq!(lists[2]["name"], "Focus", "the name is trimmed");
        assert_eq!(lists.as_array().unwrap().len(), 3, "liked + two playlists");

        let body = client.host.requests[2].body.as_deref().unwrap();
        assert!(body.contains("libraryV3"));
        assert!(
            body.contains("\"offset\":50"),
            "the second library page follows the first: {body}"
        );
    }

    #[test]
    fn quick_pages_carry_an_offset_cursor_and_stop_at_the_end() {
        let mut host = FakeHost {
            replies: [
                reply(200, include_str!("../tests/fixtures/graphql_liked.json")),
                reply(
                    200,
                    r#"{"data":{"me":{"library":{"tracks":{"items":[],"totalCount":128}}}}}"#,
                ),
                reply(200, include_str!("../tests/fixtures/graphql_playlist.json")),
            ]
            .into(),
            ..Default::default()
        };
        host.storage.insert(
            WEB_SESSION_KEY.into(),
            web_session("BQWEB", Some(1_900_000_000)),
        );
        host.storage.insert(SP_DC_KEY.into(), "COOKIE".into());
        let mut client = Client::new(host);

        let page = client.tracks("liked", None).unwrap();
        assert_eq!(page["entries"].as_array().unwrap().len(), 2);
        assert_eq!(page["next"], json!("50"));
        let body = client.host.requests[0].body.as_deref().unwrap();
        assert!(body.contains("fetchLibraryTracks"));
        assert!(body.contains("\"offset\":0"));

        let last = client.tracks("liked", Some("50")).unwrap();
        assert_eq!(last["entries"], json!([]));
        assert_eq!(last["next"], Value::Null, "an empty page ends the walk");
        let body = client.host.requests[1].body.as_deref().unwrap();
        assert!(body.contains("\"offset\":50"));

        let playlist = client.tracks("5v5ETK9WFXAnGkJ1Xtq3ZD", None).unwrap();
        assert_eq!(playlist["entries"].as_array().unwrap().len(), 1);
        assert_eq!(playlist["next"], Value::Null, "0 + 100 is not below 50");
        let body = client.host.requests[2].body.as_deref().unwrap();
        assert!(body.contains("spotify:playlist:5v5ETK9WFXAnGkJ1Xtq3ZD"));
        assert!(body.contains("enableWatchFeedEntrypoint"));

        let error = client.tracks("liked", Some("../50")).unwrap_err();
        assert!(error.contains("invalid_cursor"), "{error}");
        let error = client.tracks("../me", None).unwrap_err();
        assert_eq!(error, "invalid_playlist_id");
    }

    /// A client that signed in some time ago, with these replies to come.
    fn signed_in(replies: Vec<HttpResponse>) -> Client<FakeHost> {
        let mut host = quick_host(replies);
        host.storage.insert(
            WEB_SESSION_KEY.into(),
            web_session("BQWEB", Some(1_900_000_000)),
        );
        host.storage.insert(SP_DC_KEY.into(), "COOKIE".into());
        Client::new(host)
    }

    #[test]
    fn a_page_of_podcasts_does_not_end_a_playlist() {
        let podcasts = r#"{"data":{"playlistV2":{"content":{"totalCount":150,"items":[{"itemV2":{"data":{"__typename":"Episode"}}}]}}}}"#;
        let mut client = signed_in(vec![
            reply(200, podcasts),
            reply(200, include_str!("../tests/fixtures/graphql_playlist.json")),
        ]);
        let page = client.tracks("5v5ETK9WFXAnGkJ1Xtq3ZD", None).unwrap();
        assert_eq!(page["entries"].as_array().unwrap().len(), 1);
        assert!(client.host.requests[1].body.as_deref().unwrap().contains("\"offset\":100"));
    }

    #[test]
    fn one_refused_playlist_leaves_the_sign_in_alone() {
        let mut client = signed_in(vec![
            reply(404, "{}"),
            reply(200, include_str!("../tests/fixtures/graphql_playlist.json")),
        ]);
        let error = client.tracks("5v5ETK9WFXAnGkJ1Xtq3ZD", None).unwrap_err();
        assert_eq!(error, LIST_REFUSED);
        assert!(client.tracks("5v5ETK9WFXAnGkJ1Xtq3ZD", None).is_ok(), "the next one still works");
    }

    #[test]
    fn a_cookie_that_is_too_old_asks_for_a_new_sign_in() {
        let mut client = signed_in(vec![
            reply(401, "{}"),
            reply(200, r#"{"serverTime":1797206734}"#),
            reply(200, r#"{"accessToken":"BQ","isAnonymous":true}"#),
        ]);
        let error = client.lists().unwrap_err();
        assert!(error.starts_with("login_required"), "{error}");
        assert_eq!(client.logged_in().unwrap()["logged_in"], json!(false));
        assert!(!client.host.storage.contains_key(SP_DC_KEY));
        assert!(!client.host.storage.contains_key(QUICK_BROKEN_KEY));
    }

    #[test]
    fn logout_clears_the_quick_cookie_session_and_flag() {
        let mut host = FakeHost::default();
        host.storage
            .insert(WEB_SESSION_KEY.into(), web_session("BQWEB", None));
        host.storage.insert(SP_DC_KEY.into(), "COOKIE".into());
        host.storage.insert(QUICK_BROKEN_KEY.into(), "1".into());
        host.storage
            .insert(SESSION_KEY.into(), session("A", "R", None));
        let mut client = Client::new(host);

        assert_eq!(client.logout().unwrap(), json!({ "ok": true }));
        assert!(!client.host.storage.contains_key(WEB_SESSION_KEY));
        assert!(!client.host.storage.contains_key(SP_DC_KEY));
        assert!(!client.host.storage.contains_key(QUICK_BROKEN_KEY));
        assert!(!client.host.storage.contains_key(SESSION_KEY));
        assert_eq!(
            client.logged_in().unwrap(),
            json!({ "logged_in": false, "user": null })
        );
    }

    #[test]
    fn a_broken_quick_flag_makes_lists_wait_for_a_sign_in() {
        let mut host = FakeHost::default();
        official(&mut host);
        host.storage
            .insert(WEB_SESSION_KEY.into(), web_session("BQWEB", None));
        let mut client = Client::new(host);
        let error = client.lists().unwrap_err();
        assert!(error.contains("login_required"), "{error}");
        assert!(
            client.host.requests.is_empty(),
            "a stale web session is never used once quick mode is off"
        );
    }

    #[test]
    fn cursors_are_plain_page_offsets() {
        assert_eq!(parse_offset("0"), Ok(0));
        assert_eq!(parse_offset("150"), Ok(150));
        assert!(parse_offset("").is_err());
        assert!(parse_offset("-1").is_err());
        assert!(parse_offset("1e3").is_err());
        assert!(parse_offset("1234567890").is_err());
    }
}
