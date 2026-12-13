//! Spotify import for wmusic: an unbundled, sandboxed Extism plugin.
//!
//! Read-only import of your own playlists and liked songs through Spotify's Web
//! API with your own developer app (Authorization Code + PKCE, no client
//! secret). The host gives this module exactly: HTTPS to `accounts.spotify.com`
//! and `api.spotify.com`, a small key/value store, OS randomness, a loopback
//! OAuth door and a log line.
//!
//! Everything below `wasm` is pure and runs under `cargo test` on the host
//! platform with a fake transport; only `wasm` talks to the doors. The module
//! cannot read files, open sockets or start processes.

#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

pub mod api;
pub mod host;
pub mod parse;
pub mod pkce;
pub mod url;

#[cfg(target_arch = "wasm32")]
mod wasm;
