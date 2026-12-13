# Spotify import for wmusic

An **unbundled, sandboxed plugin** for [wmusic](../../Documents/wmusic) that brings
your Spotify playlists and liked songs into wmusic in one click. It is a separate
project, not part of wmusic, and it is not built or shipped by the wmusic maintainers.

**Written by Buffy, an AI coding agent, for Kai (December 2026).**

## Not affiliated with Spotify

This project is **not affiliated with, endorsed by, sponsored by or approved by
Spotify AB**. "Spotify" is a trademark of Spotify AB and is used here only to say
what the plugin talks to.

**You need your own Spotify developer app.** Every user creates a free app at
[developer.spotify.com](https://developer.spotify.com/dashboard) and pastes its
**Client ID** into wmusic. There is no client secret anywhere in this project and
none is needed. Do not share your Client ID or tokens with anyone.

**You are responsible for complying with the [Spotify Developer
Terms](https://developer.spotify.com/terms)** and any other terms that apply to
your account and your use. This plugin only reads metadata for your own account;
it does not download, decrypt or redistribute Spotify audio, and wmusic cannot play
Spotify streams. Imported entries are names/artists/albums/durations that wmusic
matches in its own providers. If you are not the account holder, do not use it.

No code from Spotube (AGPL) or any other third-party client is used here; the
implementation follows Spotify's public Web API documentation.

## What it does

* Authorization Code with **PKCE (S256)**, no client secret.
* Read-only scopes: `playlist-read-private playlist-read-collaborative
  user-library-read`.
* Lists your playlists and your liked songs (count included), then pages through
  each list's tracks on demand.
* Tokens stay in wmusic's per-plugin key/value storage. **Log out** deletes them.

It cannot change your library, follow/unfollow, play audio, or read anything you
did not grant.

## Set up in 2 minutes

1. Install `dist/spotify-import.wmplug` in wmusic and choose **Import from
   Spotify import…**. wmusic shows this plugin's setup card.
2. Press **Open Spotify developer dashboard**, create a free app, tick **Web
   API**, and add the redirect URI the card shows. The card has a **Copy**
   button for it, so paste rather than type:

   ```
   http://127.0.0.1:43821/callback
   ```

3. Copy the app's **Client ID** (32 letters and numbers), paste it into the
   card's **Client ID** field and press **Save**. Then press **Log in** and
   approve the three read-only scopes. Your browser opens Spotify's consent
   page; the plugin catches the loopback redirect and stores the tokens.

The card comes from this plugin's `library_setup` export: it reports whether a
Client ID is already stored (`ready`), the numbered steps and dashboard link,
the redirect URI to copy, and the one field to fill (checked against
`^[0-9a-fA-F]{32}$`). **Save** calls `library_configure`, which stores the ID on
this computer in wmusic's per-plugin storage. No password or client secret is
ever asked for or stored.

Requirements: a wmusic build with the `library` ability, the `oauth_loopback`
and `random_bytes` host doors, and the generic plugin setup step
(`library_setup` / `library_configure`, from wmusic's plugin-catalog work). On
an older build the card is not shown and sign-in stops at the
`needs_client_id` message.

### Manual install

Copy `plugin.json` and `plugin.wasm` next to each other into:

```
<wmusic data dir>/plugins/spotify-import/
```

On macOS the data dir is `~/Library/Application Support/dev.wmusic.wmusic`.
Uninstalling is deleting that folder (approvals in `plugins/approvals.json` can be
removed too).

## Build

The wasm target is `wasm32-unknown-unknown`:

```sh
PATH=/opt/homebrew/opt/rustup/bin:$PATH ./build.sh
```

`build.sh` builds the wasm, checks the package against the host's documented
limits (entry count, sizes, safe names, manifest, required exports), and writes
`dist/spotify-import.wmplug`. The plugin does not install itself into your real
wmusic data directory.

Native tests (no network, no Spotify account):

```sh
cargo test
```

They cover PKCE (RFC 7636 Appendix B vector), the authorize URL and form encoding,
token expiry from the `Date` header, refresh-once-on-401, 429 handling, pagination
and the `next`-URL validation, and the track parser (null tracks, podcast episodes,
local files) against trimmed API fixtures.

## Layout

| Path | What |
|---|---|
| `src/lib.rs` | crate root; pure modules, wasm exports only on wasm32 |
| `src/api.rs` | Spotify client: login, refresh, lists, tracks, storage |
| `src/host.rs` | the host doors as a trait (fake host in tests) + HTTP-date parser |
| `src/pkce.rs` | verifier check, S256 challenge, base64url |
| `src/parse.rs` | pure JSON parsers for `/me`, playlists and track pages |
| `src/url.rs` | percent-encoding, form bodies, authorize URL |
| `src/wasm.rs` | `#[plugin_fn]` exports and the real Extism host |
| `tools/check_package.py` | mirror of the host's `.wmplug`/manifest rules |

## License

MIT, copyright Kai. See `LICENSE`.
