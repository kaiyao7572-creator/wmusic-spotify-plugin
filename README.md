# Spotify import for wmusic

An **unbundled, sandboxed plugin** for [wmusic](../../Documents/wmusic) that brings
your Spotify playlists and liked songs into wmusic in one click. It is a separate
project, not part of wmusic, and it is not built or shipped by the wmusic maintainers.

**Written by Buffy, an AI coding agent, for Kai (December 2026).**

## Not affiliated with Spotify

This project is **not affiliated with, endorsed by, sponsored by or approved by
Spotify AB**. "Spotify" is a trademark of Spotify AB and is used here only to say
what the plugin talks to.

**You are responsible for complying with the [Spotify Developer
Terms](https://developer.spotify.com/terms), Spotify's other terms and any law
that applies to your account and your use.** Quick sign-in in particular uses
Spotify's web player in a way Spotify does not document or approve (see below).
This plugin only reads metadata for your own account; it does not download,
decrypt or redistribute Spotify audio, and wmusic cannot play Spotify streams.
Imported entries are names/artists/albums/durations that wmusic matches in its
own providers. If you are not the account holder, do not use it.

No code from Spotube (AGPL) or any other third-party client is used here; the
implementation was written from Spotify's public Web API documentation and from
observing the public web player.

## Two ways in

| Way | What you need | Status |
|---|---|---|
| **Quick sign-in** (default) | your normal Spotify account | unofficial; can break |
| **Official** | your own free Spotify developer app (Client ID) | supported by Spotify |

Both only read: playlists, their tracks, and your liked songs.

## Quick sign-in (unofficial)

This is the way in by default, and it needs no developer app:

1. Press **Import from Spotify import…** and then **Log in**.
2. A small wmusic window opens Spotify's normal sign-in page. Sign in there.
3. Close the window when Spotify says you are signed in. Your playlists appear.

What happens: wmusic's `web_login` door gives this plugin only the `sp_dc`
session cookie the login set, and nothing else. The plugin exchanges that cookie
for a web-player access token and reads the library through the same private
endpoints the Spotify web player uses. The cookie and token stay in wmusic's
per-plugin storage, are never sent anywhere except Spotify, and **Log out**
deletes both.

Be aware, plainly:

* **Not approved by Spotify.** This uses Spotify's web-player sign-in and its
  private token endpoint, not the official Web API authorization.
* **It may break at any time** when Spotify changes that sign-in.
* **It may be against Spotify's terms.** Use it at your own risk.

It is built to fail softly: if Spotify refuses the token or changes a query, the
plugin records that quick sign-in is broken and shows the official setup card
below instead of a dead end. A later successful quick sign-in clears that state.
Logging out also resets it.

## Official fallback: your own developer app

When quick sign-in is unavailable (or if you simply prefer the official path),
create a free app at [developer.spotify.com](https://developer.spotify.com/dashboard)
and paste its **Client ID** into wmusic. There is no client secret anywhere in
this project and none is needed. The official path is Authorization Code with
PKCE (S256), read-only scopes `playlist-read-private
playlist-read-collaborative user-library-read`, and `api.spotify.com/v1`.

It cannot change your library, follow/unfollow, play audio, or read anything you
did not grant. Do not share your Client ID or tokens with anyone.

## Set up in 2 minutes

1. Install `dist/spotify-import.wmplug` in wmusic and choose **Import from
   Spotify import…**.
2. With quick sign-in working, press **Log in**, sign in in the small window,
   and close it. That is the whole setup.
3. If the official card appears instead, press **Open Spotify developer
   dashboard**, create a free app, tick **Web API**, and add the redirect URI
   the card shows (it has a **Copy** button, so paste rather than type):

   ```
   http://127.0.0.1:43821/callback
   ```

   Copy the app's **Client ID** (32 letters and numbers), paste it into the
   card's **Client ID** field and press **Save**, then **Log in** and approve
   the three read-only scopes.

The card comes from this plugin's `library_setup` export. In quick mode it
reports `ready: true`, so wmusic goes straight to sign-in. After a broken quick
sign-in it is the Client-ID card, whose help text starts with "Quick sign-in
isn't working right now (Spotify changed something)…"; **Save** calls
`library_configure`, which stores the ID on this computer in wmusic's per-plugin
storage. No password or client secret is ever asked for or stored.

Requirements: a wmusic build with the `library` ability, the `web_login` door
and the generic setup step (`library_setup` / `library_configure` from wmusic's
plugin-catalog work). The official path also uses the `oauth_loopback` and
`random_bytes` doors. On a build without the `web_login` door the module cannot
load, because the door is a required import; on a build without the setup step,
sign-in stops at the `needs_client_id` message.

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
limits (entry count, sizes, safe names, manifest, required exports and doors,
the `web_login` declaration), and writes `dist/spotify-import.wmplug`. The
plugin does not install itself into your real wmusic data directory.

Native tests (no network, no Spotify account):

```sh
cargo test
```

They cover PKCE (RFC 7636 Appendix B vector), the authorize URL and form
encoding, token expiry from the `Date` header, refresh-once-on-401, 429
handling, pagination and `next`-URL validation, the track parser (null tracks,
podcast episodes, local files) against trimmed API fixtures, and for quick
sign-in: SHA-1/HMAC/TOTP vectors, the live secret's derivation, minting and the
fallback flag, the 401 re-mint, the library/playlist parsers, cursors, and
logout.

There is also one **ignored live check** against Spotify (anonymous token, one
public editorial playlist, no account):

```sh
cargo test --test live_web -- --ignored --nocapture
```

It prints the anonymous token's length, the playlist's total and its first
tracks, and what `api.spotify.com/v1` does with the same token (a 429
`QUOTA_EXCEEDED`, which is why quick mode uses the web player's GraphQL).

## Layout

| Path | What |
|---|---|
| `src/lib.rs` | crate root; pure modules, wasm exports only on wasm32 |
| `src/api.rs` | the client: quick/official sign-in, refresh, lists, tracks, storage |
| `src/webtoken.rs` | everything that rotates: web token endpoint, TOTP secret/version, GraphQL hashes |
| `src/graphql.rs` | the web player's GraphQL transport and parsers (quick mode) |
| `src/host.rs` | the host doors as a trait (fake host in tests) + HTTP-date parser |
| `src/pkce.rs` | verifier check, S256 challenge, base64url |
| `src/parse.rs` | pure JSON parsers for `/me`, playlists and track pages |
| `src/url.rs` | percent-encoding, form bodies, authorize URL |
| `src/wasm.rs` | `#[plugin_fn]` exports and the real Extism host |
| `tests/live_web.rs` | the ignored live check |
| `tools/check_package.py` | mirror of the host's `.wmplug`/manifest rules |

## License

MIT, copyright Kai. See `LICENSE`.
