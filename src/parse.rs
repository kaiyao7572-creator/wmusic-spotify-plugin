//! Pure JSON parsers. No network, disk or clock: they turn Spotify's shapes
//! into the small JSON the host's library ability expects.

use serde_json::{json, Value};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub title: String,
    pub artists: Vec<String>,
    pub album: String,
    pub duration_ms: u64,
}

impl Entry {
    pub fn to_json(&self) -> Value {
        json!({
            "title": self.title,
            "artists": self.artists,
            "album": self.album,
            "duration_ms": self.duration_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub count: u64,
}

/// A playlist/track object from a page. `None` for nulls, podcast episodes and
/// local files, which wmusic cannot match to a stream.
pub fn track_entry(track: &Value) -> Option<Entry> {
    if track.is_null() {
        return None;
    }
    if track
        .get("is_local")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    if let Some(kind) = track.get("type").and_then(Value::as_str) {
        if kind != "track" {
            return None;
        }
    }
    let title = track.get("name").and_then(Value::as_str)?.trim();
    if title.is_empty() {
        return None;
    }
    let artists = track
        .get("artists")
        .and_then(Value::as_array)
        .map(|artists| {
            artists
                .iter()
                .filter_map(|artist| artist.get("name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let album = track
        .get("album")
        .and_then(|album| album.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let duration_ms = track
        .get("duration_ms")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(Entry {
        title: title.to_string(),
        artists,
        album,
        duration_ms,
    })
}

/// Every usable `items[].track` of a playlist or liked-songs page.
pub fn page_entries(page: &Value) -> Vec<Entry> {
    page.get("items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("track").and_then(track_entry))
                .collect()
        })
        .unwrap_or_default()
}

/// A `next` URL is only followed when it is an HTTPS Spotify API URL. Anything
/// else ends the paging (and is dropped, never called).
pub fn valid_next(url: &str) -> bool {
    url.strip_prefix("https://api.spotify.com/")
        .is_some_and(|rest| !rest.is_empty())
        && !url
            .chars()
            .any(|c| c.is_whitespace() || c == '\\' || c == '"')
}

pub fn next_url(page: &Value) -> Option<String> {
    let url = page.get("next")?.as_str()?;
    valid_next(url).then(|| url.to_string())
}

pub fn liked_total(page: &Value) -> u64 {
    page.get("total").and_then(Value::as_u64).unwrap_or(0)
}

/// Playlist ids are base62. Rejecting anything else keeps the id out of a URL
/// path it could escape.
pub fn valid_playlist_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// `/v1/me`: display name, or the account id when the name is unset.
pub fn display_name(me: &Value) -> Option<String> {
    ["display_name", "id"].iter().find_map(|key| {
        me.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

/// Playlist objects of a `/me/playlists` page, skipping unusable ones.
pub fn playlists(page: &Value) -> Vec<Playlist> {
    page.get("items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let id = item.get("id")?.as_str()?.trim();
                    if !valid_playlist_id(id) {
                        return None;
                    }
                    let name = item.get("name")?.as_str()?.trim();
                    if name.is_empty() {
                        return None;
                    }
                    let count = item
                        .get("tracks")
                        .and_then(|tracks| tracks.get("total"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    Some(Playlist {
                        id: id.to_string(),
                        name: name.to_string(),
                        count,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAYLIST_TRACKS: &str = include_str!("../tests/fixtures/playlist_tracks_page.json");
    const TRACKS_LAST: &str = include_str!("../tests/fixtures/playlist_tracks_last.json");
    const TRACKS_BAD_NEXT: &str = include_str!("../tests/fixtures/playlist_tracks_bad_next.json");
    const PLAYLISTS_1: &str = include_str!("../tests/fixtures/playlists_page1.json");
    const PLAYLISTS_2: &str = include_str!("../tests/fixtures/playlists_page2.json");
    const LIKED_1: &str = include_str!("../tests/fixtures/liked_page1.json");
    const ME: &str = include_str!("../tests/fixtures/me.json");
    const ME_NO_NAME: &str = include_str!("../tests/fixtures/me_no_name.json");

    fn value(text: &str) -> Value {
        serde_json::from_str(text).expect("fixture is JSON")
    }

    #[test]
    fn entries_skip_null_episodes_and_local_files() {
        let page = value(PLAYLIST_TRACKS);
        let entries = page_entries(&page);
        assert_eq!(entries.len(), 3, "kept: {entries:#?}");
        assert_eq!(entries[0].title, "One More Time");
        assert_eq!(entries[0].artists, ["Daft Punk"]);
        assert_eq!(entries[0].album, "Discovery");
        assert_eq!(entries[0].duration_ms, 320_357);
        assert_eq!(entries[1].title, "Two Artists");
        assert_eq!(entries[1].artists, ["A", "B"]);
        assert_eq!(
            entries[1].album, "",
            "null album is empty, not the string null"
        );
        assert_eq!(entries[2].title, "No Type");
        assert!(entries.iter().all(|e| e.title != "Local File"));
        assert!(entries.iter().all(|e| e.title != "Podcast Ep"));
    }

    #[test]
    fn entry_json_has_the_host_shape() {
        let entry = page_entries(&value(PLAYLIST_TRACKS))
            .into_iter()
            .next()
            .unwrap()
            .to_json();
        assert_eq!(
            entry,
            json!({"title":"One More Time","artists":["Daft Punk"],"album":"Discovery","duration_ms":320357})
        );
    }

    #[test]
    fn next_is_validated_and_returned() {
        let first = value(PLAYLIST_TRACKS);
        let next = next_url(&first).expect("fixture has a next");
        assert!(next.starts_with("https://api.spotify.com/v1/playlists/"));
        assert_eq!(next_url(&value(TRACKS_LAST)), None);
        assert_eq!(
            next_url(&value(TRACKS_BAD_NEXT)),
            None,
            "a non-Spotify next is dropped, never called"
        );
    }

    #[test]
    fn next_url_validation_is_strict() {
        assert!(valid_next("https://api.spotify.com/v1/me/tracks?offset=50"));
        assert!(!valid_next("http://api.spotify.com/v1/me/tracks"));
        assert!(!valid_next("https://api.spotify.com"));
        assert!(!valid_next("https://api.spotify.com/"));
        assert!(!valid_next("https://api.spotify.com.evil.example/v1/me"));
        assert!(!valid_next("https://api.spotify.com@evil.example/v1/me"));
        assert!(!valid_next(
            "https://evil.example/?u=https://api.spotify.com/v1"
        ));
        assert!(!valid_next("https://api.spotify.com/v1/me tracks"));
        assert!(!valid_next(""));
    }

    #[test]
    fn playlists_skip_unusable_rows_and_keep_counts() {
        let first = playlists(&value(PLAYLISTS_1));
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].name, "Today's Top Hits");
        assert_eq!(first[0].count, 50);
        assert_eq!(first[1].name, "Late night");
        let second = playlists(&value(PLAYLISTS_2));
        assert_eq!(second[0].count, 88);
    }

    #[test]
    fn playlist_counts_default_to_zero() {
        let page = json!({"items":[{"id":"abc123","name":"Empty"}]});
        assert_eq!(playlists(&page)[0].count, 0);
    }

    #[test]
    fn liked_total_reads_total() {
        assert_eq!(liked_total(&value(LIKED_1)), 128);
        assert_eq!(liked_total(&json!({})), 0);
    }

    #[test]
    fn display_name_falls_back_to_id() {
        assert_eq!(display_name(&value(ME)).as_deref(), Some("Kai"));
        assert_eq!(display_name(&value(ME_NO_NAME)).as_deref(), Some("kai"));
        assert_eq!(display_name(&json!({})), None);
    }

    #[test]
    fn playlist_ids_are_base62() {
        assert!(valid_playlist_id("37i9dQZF1DXcBWIGoYBM5M"));
        assert!(!valid_playlist_id("../me/playlists"));
        assert!(!valid_playlist_id("with space"));
        assert!(!valid_playlist_id(""));
    }
}
