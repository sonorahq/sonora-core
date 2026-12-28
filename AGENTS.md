# sonora-core

The part of Sonora every app shares: the providers, the sound path, lyrics, scrobbling, what is
kept on disk and the rules of listening. No UI toolkit anywhere.

[Sonora](https://github.com/sonorahq/sonora) for desktop wraps these crates in GPUI entities, and
Sonora for iOS and Android link `crates/mobile`, one object over the rest that UniFFI turns into Swift
and Kotlin. The desktop pins one revision of this repository and the phones a commit with its builds.

## Crate layout

```
crates/
  logic/      the rules of listening: play order, stations, library shelves, search ranking, home,
              releases, lyrics lookup, downloads, playback clocks, playback on other devices, song
              pages and comments
  archive/    what is kept on disk: catalog pages, library snapshots, lyrics sheets, history,
              downloads, radio stations, equalizer profiles, mosaics, listens waiting to be sent
  rooms/      Sonora Sessions: the protocol, the link to the server and finding shared songs here
  music/      provider traits and models, kept tracks and the helpers every provider shares
  sound/      the real-time sound path: decoders, progressive download, equalizer, analysers,
              paced output queue, output devices (no models)
  engine/     the one playback engine every provider plays through, Spotify included
  spotify/ youtube/ apple/ tidal/ deezer/ soundcloud/ subsonic/ jellyfin/ plex/ local/
              one crate per provider
  soloist/    Spotify's headless player: its download, pairing and the engine that drives it
  scrobble/   scrobbling to Last.fm, Libre.fm, ListenBrainz, Maloja and teal.fm
  lyrics/     LRC and TTML parsing, romanisation and the ranking of what every source found
  lyric-sources/
              the standalone lyrics sources: LRCLIB, NetEase, Kugou, lrc.red, Unison and Genius
  artwork/    public cover lookup and upload for a track whose own art cannot be shared
  storage/    the state.sqlite and cache.sqlite paths, schema and connection setup
  agent/      the version and user agents Sonora introduces itself to services with
  widevine/   the Widevine CDM host, pssh and CENC fMP4 parsing, for any DRM'd provider
  mobile/     what the phone apps link: the accounts, the player task, downloads and the library behind one
              object, with the shapes Swift and Kotlin see
  uniffi-bindgen/
              writes the bindings of `mobile` from its built library
  probe/      ignored live tests against real accounts, and the lyrics probing examples
```

Dependency direction is strict. Do not create a back edge:

```
mobile → archive, rooms, providers, lyric-sources, scrobble, storage
archive → logic, scrobble, storage
rooms → logic → lyrics → music → sound
providers → engine → music, sound
providers → lyrics
lyric-sources → lyrics
artwork, scrobble → music
spotify → soloist → music
spotify → spotiffi
local → storage
music → widevine
anything → agent
```

- A provider never depends on another provider. What two of them share goes into `music`, into
  `lyrics` when it reads or ranks lyrics, or into `sound` when it touches the sound path.
- `engine` is the one playback engine and `sound::stream` the one progressive download. A
  provider implements `engine::Fetch` and `stream::Body` rather than writing its own. The engine
  applies loudness normalisation, so a provider only reports a track's level through
  `Fetch::loudness`. Soloist is the one exception, because Spotify's own player decodes and
  normalises in its own process.
- Generic code compiles in the crate that names its types, so a provider hands the engine a
  `sound::decode::Decoded` over a `decode::Media`, never a decoder type of its own, and anything
  that touches every sample lives in `sound` behind a non-generic function.
- `music::drm` is the only way an app reaches protected playback. The CDM is never shipped in any
  artefact or package.

## Rules

- **No UI toolkit, no app state.** Nothing here depends on `gpui`, Swift or a view. A rule takes what
  it needs as arguments and returns what to do. The app redraws, saves its settings, shows toasts
  and holds the tasks. Text for a listener is a Fluent key of the desktop app, never a sentence.
- **`mobile` wraps and translates.** It does for the phones what `state` does for the desktop. A rule the
  desktop follows too belongs in `logic`, what both keep on disk in `archive`. Whatever only one of
  the phones has sits behind `cfg(target_os)` or a UniFFI trait the app implements. The desktop never
  depends on it, so it never compiles it.
- **Work that blocks says so.** `archive` blocks on sqlite and files, so its docs name it and an app
  calls it off its main thread. Code that spawns takes a `tokio::runtime::Handle`.
- **Several apps read the same files.** A change to a table, a cache key or a serialized type has to
  read what the last release wrote.
- **Never call the Spotify Web API.** No `reqwest` to `api.spotify.com`, no client secret, no
  `rspotify`. Spotify data comes from spclient through `spotiffi`, and auth uses Spotify's own
  client id in `crates/spotify/src/auth.rs`.
- **Never read `CARGO_PKG_VERSION`.** Services are told the version of the app through
  `agent::version`, which the app sets with `agent::introduce`.
- **Meaning lives in types.** A song, file or station is a `TrackId`, an album, artist, playlist or
  genre an `ItemId`, and anything else gets an enum or a struct of its own. Code asks the type:
  `id.is_local()`, `Shelf::of(&id)`, `match`. Text exists only at a boundary and is read back once
  there by the type's own reader. Outside a provider crate, `starts_with`, `strip_prefix` or
  `split_once` on an id is a bug.
- **Optional capabilities are features.** `MusicApi` holds what every provider does. Whatever only
  some providers do is a trait of its own in `music::features`, registered in `Features` at sign-in
  with an explicit type, `.with::<dyn SmartPlaylists>(…)`, since an inferred concrete type lands
  under another key and `get` answers `None`. A provider that cannot do something leaves the
  feature out rather than stubbing it with `bail!`. A feature's trait has no `MusicApi` supertrait,
  so a provider can implement it on a struct of its own.
- **A provider reads its service's own formats.** Spotify URIs, YouTube browse ids and Apple's `l.`
  library ids stay inside their crate, and two facts go into two fields rather than into one string
  to split later.
- **Add only useful tests.** A test earns its place when it pins down a rule, a parser, a tricky edge
  case or a bug that could come back. Tests are `#[cfg(test)] mod tests` at the bottom of the file
  they cover.

## Building and checks

```sh
cargo fmt
cargo test --workspace
cargo clippy --workspace --all-targets
```

`crates/widevine` compiles C++ and `crates/sound` needs the ALSA headers on Linux. Clippy is clean,
`--all-targets` included, and stays that way.

`[patch.crates-io]` does not reach the workspaces that use these crates. When it changes here, copy
it into the desktop's `Cargo.toml` together with the new revision. The same goes for the
`[profile.dev.package.…]` entries of the sound path. The phone apps build `mobile` in this workspace, so
they follow by themselves. `vendor/rustls-platform-verifier` is there for Android alone and stays here.

`scripts/mobile android|ios|ios-sim OUT` builds `mobile` and writes the library, its bindings and the
licences of its crates. The phone apps link a published build of it and compile nothing. When one needs
what is on main, run `gh workflow run mobile.yml`. It builds all three and publishes them as the package
`ghcr.io/sonorahq/sonora-core` under the full commit, and `scripts/core --pin <commit>` in the app moves
it there. This repository has no tags and no releases. To try a change out before
that, build the app with `SONORA_CORE` set to this checkout.

## Code style

- Every type and every function whose behaviour is not obvious from its name carries a `///`
  comment saying what it is for and what a caller has to know. One or two plain sentences.
- Module order: `use` block, `const`s, types, impls, private free helpers at the bottom.
- Two-arm boolean choices use `match flag { true => …, false => … }`. Use let-else and return early.
- `anyhow::Result` at boundaries with lowercase `.context("cannot …")`. Logs are prefixed by
  subsystem (`"playback: …"`).
- Dependencies go in the root `[workspace.dependencies]`.

## Commits and pull requests

Conventional Commits: `type(scope): description`, imperative, lowercase, no trailing period. The
scope is the crate. History up to December 2026 comes from sonorahq/sonora, where a number such as
`sonora-2498` in a message names the issue or pull request there.

A pull request is a `## Summary` heading and a list of lowercase, imperative bullets that describe
behaviour rather than files.
