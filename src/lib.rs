//! Spotify import for wmusic: an unbundled, sandboxed Extism plugin.
//!
//! Read-only import of your own playlists and liked songs, two ways in:
//!
//! * **Quick sign-in** (default, unofficial): the user signs in with their
//!   normal Spotify account in the host's window, the `sp_dc` cookie is
//!   exchanged for a web-player token, and the library is read through the web
//!   player's GraphQL. See `webtoken.rs`; a refusal falls back to the official
//!   path below.
//! * **Official**: Authorization Code + PKCE with the user's own developer app
//!   and `api.spotify.com/v1`, no client secret.
//!
//! The host gives this module exactly: HTTPS to the declared domains, a small
//! key/value store, OS randomness, a loopback OAuth door, the `web_login`
//! cookie window and a log line.
//!
//! Everything below `wasm` is pure and runs under `cargo test` on the host
//! platform with a fake transport; only `wasm` talks to the doors. The module
//! cannot read files, open sockets or start processes.

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

pub mod api;
pub mod graphql;
pub mod host;
pub mod parse;
pub mod pkce;
pub mod url;
pub mod webtoken;

#[cfg(target_arch = "wasm32")]
mod wasm;
