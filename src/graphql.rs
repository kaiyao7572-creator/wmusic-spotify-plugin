//! The web player's own GraphQL, used by quick sign-in only.
//!
//! `api.spotify.com/v1` answers a web-player token with 429 `QUOTA_EXCEEDED`
//! (signed in or not, since December 2025), so quick mode reads the library
//! the way the web player itself does: one POST per persisted query to
//! `api-partner.spotify.com/pathfinder/v2/query`. The host-facing JSON stays
//! exactly the `/v1` shape: the parsers here feed the same [`Entry`] type.
//!
//! The query hashes are in `webtoken.rs` with the rest of the rotating values.

use crate::host::{http_date_to_unix, Host, HttpRequest, Method};
use crate::parse::{Entry, Playlist};
use crate::webtoken;
use serde_json::{json, Value};

/// Why a query did not produce data. The caller treats `Auth` as "mint a new
/// token once", `Changed` as "the web API changed, fall back", and `Later` as
/// "try again".
#[derive(Debug)]
pub enum Error {
    Auth(String),
    Changed(String),
    Later(String),
}

pub struct Reply {
    pub json: Value,
    /// The response's `Date` header in Unix seconds: the only clock a sandbox
    /// can read, used to refresh the token before it expires.
    pub date: Option<i64>,
}

/// One persisted query. `variables` is the query's own variable object.
pub fn query<H: Host>(
    host: &mut H,
    token: &str,
    name: &str,
    hash: &str,
    variables: Value,
) -> Result<Reply, Error> {
    let body = json!({
        "variables": variables,
        "operationName": name,
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } },
    })
    .to_string();
    let response = host
        .http(HttpRequest {
            method: Method::Post,
            url: webtoken::QUERY.to_string(),
            headers: vec![
                ("Authorization".to_string(), format!("Bearer {token}")),
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Accept".to_string(), "application/json".to_string()),
                ("App-Platform".to_string(), "WebPlayer".to_string()),
                ("Origin".to_string(), "https://open.spotify.com".to_string()),
                (
                    "Referer".to_string(),
                    "https://open.spotify.com/".to_string(),
                ),
                ("User-Agent".to_string(), webtoken::USER_AGENT.to_string()),
            ],
            body: Some(body),
        })
        .map_err(Error::Later)?;

    let date = response.header("date").and_then(http_date_to_unix);
    if response.status == 401 {
        return Err(Error::Auth(
            "Spotify rejected the web-player token".to_string(),
        ));
    }
    if response.status == 429 || response.status >= 500 {
        return Err(Error::Later(format!(
            "Spotify is rate-limiting the import (HTTP {})",
            response.status
        )));
    }
    if !(200..=299).contains(&response.status) {
        return Err(Error::Changed(format!(
            "the web API answered HTTP {}",
            response.status
        )));
    }
    let json: Value = serde_json::from_str(&response.body)
        .map_err(|_| Error::Changed("the web API answered with something that is not JSON".into()))?;
    if let Some(errors) = json
        .get("errors")
        .and_then(Value::as_array)
        .filter(|errors| !errors.is_empty())
    {
        let text = errors
            .iter()
            .filter_map(|error| error.get("message").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("; ");
        let lower = text.to_ascii_lowercase();
        if lower.contains("persistedquery")
            || lower.contains("query hash")
            || lower.contains("invalid query")
        {
            return Err(Error::Changed(format!(
                "the web player's {name} query changed: {text}"
            )));
        }
        if lower.contains("not authorized") || lower.contains("unauthorized") {
            return Err(Error::Auth(text));
        }
        return Err(Error::Later(text));
    }
    Ok(Reply { json, date })
}

/// `data.me.library.tracks.totalCount`: how many liked songs the account has.
pub fn liked_total(reply: &Value) -> u64 {
    reply
        .pointer("/data/me/library/tracks/totalCount")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// `data.me.library.tracks.items`: one liked-songs page. Each item wraps the
/// track under `track`, and the track's own fields under `track.data`.
pub fn liked_entries(reply: &Value) -> Vec<Entry> {
    reply
        .pointer("/data/me/library/tracks/items")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(entry_of_item).collect())
        .unwrap_or_default()
}

/// Everything on one liked or playlist page, with the podcasts, local files
/// and removed songs that never become an [`Entry`].
pub fn item_count(reply: &Value) -> usize {
    reply
        .pointer("/data/me/library/tracks/items")
        .or_else(|| reply.pointer("/data/playlistV2/content/items"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
}

/// `data.playlistV2.content.totalCount`.
pub fn playlist_total(reply: &Value) -> u64 {
    reply
        .pointer("/data/playlistV2/content/totalCount")
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// `data.playlistV2.content.items`: one playlist page. Each item wraps the
/// track under `itemV2` (null for a removed track).
pub fn playlist_entries(reply: &Value) -> Vec<Entry> {
    reply
        .pointer("/data/playlistV2/content/items")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(entry_of_item).collect())
        .unwrap_or_default()
}

/// `data.me.libraryV3`: the account's playlists, plus whether another page
/// follows. Liked Songs and folders are skipped here; the liked list is
/// synthesised from `fetchLibraryTracks`, as on the official path.
pub fn playlists(reply: &Value) -> (Vec<Playlist>, bool) {
    let page = reply.pointer("/data/me/libraryV3");
    let mut playlists = Vec::new();
    if let Some(items) = page
        .and_then(|page| page.get("items"))
        .and_then(Value::as_array)
    {
        for item in items {
            let Some(wrapper) = item.get("item") else {
                continue;
            };
            if wrapper.get("__typename").and_then(Value::as_str)
                != Some("PlaylistResponseWrapper")
            {
                continue;
            }
            let Some(data) = wrapper.get("data") else {
                continue;
            };
            if data.get("__typename").and_then(Value::as_str) != Some("Playlist") {
                continue;
            }
            let Some(id) = data
                .get("uri")
                .and_then(Value::as_str)
                .and_then(|uri| uri.strip_prefix("spotify:playlist:"))
            else {
                continue;
            };
            if !crate::parse::valid_playlist_id(id) {
                continue;
            }
            let Some(name) = data
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
            else {
                continue;
            };
            // The library query does not always select a track count; the host
            // documents 0 as "unknown", and the import does not need it.
            let count = data
                .pointer("/content/totalCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            playlists.push(Playlist {
                id: id.to_string(),
                name: name.to_string(),
                count,
            });
        }
    }
    let more = page
        .and_then(|page| {
            let total = page.get("totalCount")?.as_u64()?;
            let offset = page.pointer("/pagingInfo/offset")?.as_u64()?;
            let limit = page.pointer("/pagingInfo/limit")?.as_u64()?;
            Some(offset.saturating_add(limit) < total)
        })
        .unwrap_or(false);
    (playlists, more)
}

/// A wrapper item's track, when it is a catalog track (not an episode, a
/// removed item or a local file, none of which wmusic can match to a stream).
fn entry_of_item(item: &Value) -> Option<Entry> {
    let wrapper = item
        .get("track")
        .or_else(|| item.get("itemV2"))
        .filter(|wrapper| !wrapper.is_null())?;
    let data = wrapper.get("data")?;
    if data.get("__typename").and_then(Value::as_str) != Some("Track") {
        return None;
    }
    let title = data.get("name").and_then(Value::as_str)?.trim();
    if title.is_empty() {
        return None;
    }
    let artists = data
        .get("artists")
        .and_then(|artists| artists.get("items"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|artist| artist.get("profile")?.get("name")?.as_str())
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let album = data
        .get("albumOfTrack")
        .and_then(|album| album.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    // The playlist selection calls it `trackDuration`; the library one calls it
    // `duration`. Both carry `totalMilliseconds`.
    let duration_ms = data
        .get("duration")
        .or_else(|| data.get("trackDuration"))
        .and_then(|duration| duration.get("totalMilliseconds"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(Entry {
        title: title.to_string(),
        artists,
        album,
        duration_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(text: &str) -> Value {
        serde_json::from_str(text).expect("fixture is JSON")
    }

    const LIBRARY: &str = include_str!("../tests/fixtures/graphql_library.json");
    const LIKED: &str = include_str!("../tests/fixtures/graphql_liked.json");
    const PLAYLIST: &str = include_str!("../tests/fixtures/graphql_playlist.json");

    #[test]
    fn library_playlists_skip_folders_and_pseudo_lists() {
        let (playlists, more) = playlists(&page(LIBRARY));
        assert_eq!(playlists.len(), 2);
        assert_eq!(playlists[0].id, "5v5ETK9WFXAnGkJ1Xtq3ZD");
        assert_eq!(playlists[0].name, "Late night");
        assert_eq!(playlists[1].name, "Focus");
        assert!(more, "0 + 50 is below the library's 120 items");
    }

    #[test]
    fn library_page_reports_the_end() {
        let mut value = page(LIBRARY);
        value["data"]["me"]["libraryV3"]["totalCount"] = json!(2);
        let (playlists, more) = playlists(&value);
        assert_eq!(playlists.len(), 2);
        assert!(!more);
    }

    #[test]
    fn liked_entries_read_the_wrapped_track() {
        let reply = page(LIKED);
        assert_eq!(liked_total(&reply), 128);
        let entries = liked_entries(&reply);
        assert_eq!(entries.len(), 2, "episodes are skipped: {entries:#?}");
        assert_eq!(entries[0].title, "One More Time");
        assert_eq!(entries[0].artists, ["Daft Punk"]);
        assert_eq!(entries[0].album, "Discovery");
        assert_eq!(entries[0].duration_ms, 320_357);
        assert_eq!(entries[1].artists, ["A", "B"]);
    }

    #[test]
    fn playlist_entries_read_item_v2_and_skip_null_episodes() {
        let reply = page(PLAYLIST);
        assert_eq!(playlist_total(&reply), 50);
        let entries = playlist_entries(&reply);
        assert_eq!(entries.len(), 1, "removed and episode rows are skipped");
        assert_eq!(entries[0].title, "VOGUE (feat. Tame Impala & FKA Twigs)");
        assert_eq!(entries[0].artists, ["Don Toliver"]);
        assert_eq!(entries[0].album, "NITROUS");
        assert_eq!(entries[0].duration_ms, 187_906);
    }

    #[test]
    fn empty_and_malformed_pages_are_empty_not_a_panic() {
        assert!(liked_entries(&json!({})).is_empty());
        assert!(playlist_entries(&json!({"data": null})).is_empty());
        assert_eq!(liked_total(&json!({"data":{"me":null}})), 0);
        assert_eq!(playlist_total(&json!({})), 0);
        assert_eq!(playlists(&json!({})).0.len(), 0);
        // A track with no title is dropped; a non-track wrapper is skipped.
        assert!(entry_of_item(&json!({"itemV2":{"data":{"__typename":"Track","name":"  "}}})).is_none());
        assert!(entry_of_item(&json!({"itemV2":{"data":{"__typename":"Episode","name":"Ep"}}})).is_none());
        assert!(entry_of_item(&json!({"itemV2": null})).is_none());
    }
}
