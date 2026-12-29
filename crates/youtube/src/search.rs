//! Track search, the order of a whole search and the rows YouTube Music suggests for a query. All
//! of them go out signed out, as every search of this provider does, because YouTube files each
//! signed-in search in the account's search history and the app searches while the query is still
//! being typed.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use music::{Found, Mixed};
use serde_json::{Value, json};
use ytmusic::nav::Nav as _;
use ytmusic::{Client, Track, YtMusic, parse};

use crate::{subscriptions, wire};

/// How long the results wait on an optional search before going out without it.
const OPTIONAL_TIMEOUT: Duration = Duration::from_secs(5);
/// The words that label a music video in the brackets of its title.
const VIDEO_WORDS: &[&str] = &[
    "4k",
    "audio",
    "hd",
    "hq",
    "lyric",
    "lyrics",
    "music",
    "mv",
    "official",
    "video",
    "visualiser",
    "visualizer",
];
/// The words that open a list of guests in the brackets of a title.
const GUEST_WORDS: &[&str] = &["feat", "feat.", "featuring", "ft", "ft.", "with"];
/// How long no search is sent after Google refused one. A refusal lasts about ten minutes, and
/// asking on keeps the network refused for longer.
const PAUSE: Duration = Duration::from_secs(10 * 60);

/// When Google last refused a search from this network. It refuses the searches alone, so the
/// suggestions and every page still load meanwhile.
#[derive(Default)]
pub struct Refusal(Mutex<Option<Instant>>);

impl Refusal {
    pub fn note(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    /// Whether a search sent now would most likely be refused again.
    pub fn stands(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|at| at.elapsed() < PAUSE)
    }
}

/// What YouTube Music suggests while a query is typed, sorted by kind.
#[derive(Default)]
pub struct Suggested {
    pub tracks: Vec<Track>,
    pub albums: Vec<ytmusic::Album>,
    pub playlists: Vec<ytmusic::Playlist>,
    pub artists: Vec<music::SavedArtist>,
    mixed: Mixed,
}

impl Suggested {
    /// Reads the rows of a suggestions answer, which come in one ranking across every kind.
    fn read(response: &Value) -> Self {
        let mut suggested = Self::default();
        let rows = parse::find_renderers(response, "musicResponsiveListItemRenderer");
        for (at, row) in rows.into_iter().enumerate() {
            if let Some(album) = parse::list_item_album(row) {
                suggested.albums.push(album);
                suggested.mixed.albums.push(at);
            } else if let Some(playlist) = parse::list_item_playlist(row) {
                suggested.playlists.push(playlist);
                suggested.mixed.playlists.push(at);
            } else if let Some(artist) = subscriptions::saved_artist(row) {
                suggested.artists.push(artist);
                suggested.mixed.artists.push(at);
            } else if let Some(track) =
                parse::list_item_track(row).filter(|track| track.video_id.is_some())
            {
                suggested.tracks.push(credited(track));
                suggested.mixed.tracks.push(at);
            }
        }
        suggested
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
            && self.albums.is_empty()
            && self.playlists.is_empty()
            && self.artists.is_empty()
    }

    /// The rows as the answer to a search, in YouTube's order.
    pub fn found(self) -> Found {
        Found {
            tracks: Ok(self.tracks.into_iter().map(wire::track).collect()),
            albums: Ok(self.albums.into_iter().map(wire::album).collect()),
            playlists: Ok(self
                .playlists
                .into_iter()
                .map(|playlist| wire::playlist(playlist, false, false))
                .collect()),
            artists: Ok(self.artists),
            mixed: Some(self.mixed),
        }
    }
}

/// Drops the kind and the play count from the artists of a suggested row. The parser takes every
/// text of a subtitle without links for a name.
fn credited(mut track: Track) -> Track {
    if track.artists.iter().all(|artist| artist.id.is_none()) {
        track.artists.retain(|artist| {
            !matches!(artist.name.as_str(), "Song" | "Video")
                && !artist.name.ends_with(" plays")
                && !artist.name.ends_with(" views")
        });
    }
    track
}

/// The songs, albums, playlists and artists YouTube Music suggests for `query`, a handful at most
/// and none for a query it does not know.
pub async fn suggestions(api: &YtMusic, query: &str) -> Result<Suggested> {
    let response = api
        .execute_with(
            "music/get_search_suggestions",
            Client::Music,
            json!({ "input": query }),
            false,
        )
        .await
        .context("cannot read the search suggestions")?;
    Ok(Suggested::read(&response))
}

/// Songs first, then music videos, since YouTube Music indexes both and a video may be the only
/// upload of a track. A failed or slow video search leaves the songs standing.
pub async fn tracks(api: &YtMusic, query: &str) -> Result<Vec<Track>> {
    let (songs, videos) = tokio::join!(
        api.search_songs_with(query, false),
        tokio::time::timeout(OPTIONAL_TIMEOUT, videos(api, query)),
    );
    let mut tracks = songs?;
    for video in videos.ok().and_then(Result::ok).unwrap_or_default() {
        if !tracks.iter().any(|track| track.video_id == video.video_id) {
            tracks.push(video);
        }
    }
    Ok(tracks)
}

async fn videos(api: &YtMusic, query: &str) -> Result<Vec<Track>> {
    let response = api
        .execute_with(
            "search",
            Client::Music,
            json!({ "query": query, "params": ytmusic::search::VIDEOS }),
            false,
        )
        .await?;
    Ok(parse::find_renderers(&response, "musicShelfRenderer")
        .into_iter()
        .flat_map(|shelf| shelf.items(&["contents"]))
        .filter_map(parse::list_item_track)
        .filter(|track| track.video_id.is_some())
        .collect())
}

/// The ids of what YouTube Music finds for `query` across every kind, best first, starting with
/// its top result. `None` when the search fails or is slow, since the results stand without it.
pub async fn order(api: &YtMusic, query: &str) -> Option<Vec<String>> {
    let request = api.execute_with("search", Client::Music, json!({ "query": query }), false);
    match tokio::time::timeout(OPTIONAL_TIMEOUT, request).await {
        Ok(Ok(response)) => Some(ordered(&response)).filter(|order| !order.is_empty()),
        Ok(Err(error)) => {
            log::warn!("youtube: cannot read the order of a search: {error:#}");
            None
        }
        Err(_) => {
            log::warn!("youtube: the order of a search took too long");
            None
        }
    }
}

/// The ids an unfiltered search `response` lists. The card of the top result stands above the rows.
fn ordered(response: &Value) -> Vec<String> {
    let top = parse::find_renderer(response, "musicCardShelfRenderer")
        .and_then(|card| card.at(&["title", "runs", "0"]))
        .and_then(target);
    let rows = parse::find_renderers(response, "musicResponsiveListItemRenderer")
        .into_iter()
        .filter_map(|row| {
            row.str_at(&["playlistItemData", "videoId"])
                .or_else(|| target(row))
        });
    top.into_iter().chain(rows).map(str::to_owned).collect()
}

/// The id of what a click on `node` plays or opens. The page of a playlist is named by the
/// playlist's own id behind a `VL`, which a video id can start with too.
fn target(node: &Value) -> Option<&str> {
    let page = || {
        let id = node.str_at(&["navigationEndpoint", "browseEndpoint", "browseId"])?;
        Some(id.strip_prefix("VL").unwrap_or(id))
    };
    node.str_at(&["navigationEndpoint", "watchEndpoint", "videoId"])
        .or_else(page)
}

/// Where each row of `found` stands in `order`. The rows `order` leaves out follow it, the best of
/// every kind before the second best of any. A music video never stands ahead of its own song.
pub fn placed(found: &Found, order: &[String]) -> Mixed {
    let mut places: HashMap<&str, usize> = HashMap::new();
    for (at, id) in order.iter().enumerate() {
        places.entry(id).or_insert(at);
    }
    // every other place stays free for a video that gives its own to a song
    let place = |id: Option<&str>, at: usize| {
        2 * id
            .and_then(|id| places.get(id).copied())
            .unwrap_or(order.len() + at)
    };
    let tracks = found.tracks.as_deref().unwrap_or_default();
    let albums = found.albums.as_deref().unwrap_or_default();
    let playlists = found.playlists.as_deref().unwrap_or_default();
    let artists = found.artists.as_deref().unwrap_or_default();
    let mut mixed = Mixed {
        tracks: (0..)
            .zip(tracks)
            .map(|(at, track)| place(track.provider_id(), at))
            .collect(),
        albums: (0..)
            .zip(albums)
            .map(|(at, album)| place(Some(album.id.as_str()), at))
            .collect(),
        playlists: (0..)
            .zip(playlists)
            .map(|(at, list)| place(Some(list.id.as_str()), at))
            .collect(),
        artists: (0..)
            .zip(artists)
            .map(|(at, artist)| place(Some(artist.id.as_str()), at))
            .collect(),
    };
    songs_first(tracks, &mut mixed.tracks);
    mixed
}

/// Hands the place of each music video to the song it was made for, when the song stood lower,
/// and puts the video right behind it. Only a song has an album.
fn songs_first(tracks: &[music::Track], places: &mut [usize]) {
    let names: Vec<String> = tracks.iter().map(|track| recording(&track.name)).collect();
    let mut videos: Vec<usize> = (0..tracks.len())
        .filter(|&at| tracks[at].album_id.is_none())
        .collect();
    videos.sort_by_key(|&at| places[at]);
    for video in videos {
        let song = (0..tracks.len())
            .filter(|&at| tracks[at].album_id.is_some() && names[at] == names[video])
            .filter(|&at| share_an_artist(&tracks[at], &tracks[video]))
            .min_by_key(|&at| places[at])
            .filter(|&song| places[song] > places[video]);
        if let Some(song) = song {
            places[song] = places[video];
            places[video] += 1;
        }
    }
}

fn share_an_artist(left: &music::Track, right: &music::Track) -> bool {
    left.artist_refs.iter().any(|artist| {
        let name = artist.name.to_lowercase();
        right
            .artist_refs
            .iter()
            .any(|other| other.name.to_lowercase() == name)
    })
}

/// A title in lower case without the brackets that name guests or label a video, so a video and
/// its song share it. A note such as "Live" stays, since that is another recording.
fn recording(title: &str) -> String {
    let lower = title.to_lowercase();
    let mut kept = String::with_capacity(lower.len());
    let mut rest = lower.as_str();
    while let Some((before, after)) = rest.split_once(['(', '[']) {
        let Some((note, tail)) = after.split_once([')', ']']) else {
            break;
        };
        kept.push_str(before);
        let guests = note
            .split_whitespace()
            .next()
            .is_some_and(|word| GUEST_WORDS.contains(&word));
        let label = note
            .split_whitespace()
            .all(|word| VIDEO_WORDS.contains(&word));
        if !guests && !label {
            kept.push_str(note);
            kept.push(' ');
        }
        rest = tail;
    }
    kept.push_str(rest);
    kept.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use music::{Album, ArtistRef, ItemId, SavedArtist, TrackId};

    use super::*;

    fn track(id: &str, name: &str, artist: &str, album: Option<&str>) -> music::Track {
        music::Track {
            id: Some(TrackId::Provider(id.to_owned())),
            name: name.to_owned(),
            artist_refs: vec![ArtistRef {
                name: artist.to_owned(),
                id: None,
                channel: false,
            }]
            .into(),
            album_id: album.map(ItemId::provider),
            ..music::Track::default()
        }
    }

    fn found(tracks: Vec<music::Track>) -> Found {
        Found {
            tracks: Ok(tracks),
            albums: Ok(Vec::new()),
            playlists: Ok(Vec::new()),
            artists: Ok(Vec::new()),
            mixed: None,
        }
    }

    fn order(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    /// The ids of the tracks by place.
    fn ranked(found: &Found, order: &[String]) -> Vec<String> {
        let mixed = placed(found, order);
        let tracks = found.tracks.as_ref().unwrap();
        let mut rows: Vec<_> = mixed.tracks.iter().zip(tracks).collect();
        rows.sort_by_key(|(place, _)| **place);
        rows.into_iter()
            .filter_map(|(_, track)| track.provider_id().map(str::to_owned))
            .collect()
    }

    #[test]
    fn the_top_result_stands_above_the_rows() {
        let row = |row: Value| json!({ "musicResponsiveListItemRenderer": row });
        let opens = |id: &str| json!({ "browseEndpoint": { "browseId": id } });
        let response = json!({ "contents": [
            { "musicCardShelfRenderer": {
                "title": { "runs": [{ "text": "Muse", "navigationEndpoint": opens("UCmuse") }] },
                "contents": [row(json!({ "playlistItemData": { "videoId": "uprising" } }))]
            } },
            { "itemSectionRenderer": { "contents": [
                row(json!({ "navigationEndpoint": opens("VLPLhits") })),
                row(json!({ "navigationEndpoint": opens("MPREwow") })),
                row(json!({ "playlistItemData": { "videoId": "VLstarlight" } }))
            ] } }
        ] });
        assert_eq!(
            ordered(&response),
            ["UCmuse", "uprising", "PLhits", "MPREwow", "VLstarlight"]
        );
    }

    #[test]
    fn an_artist_on_top_stands_above_songs_of_the_same_name() {
        let found = Found {
            albums: Ok(vec![Album {
                id: ItemId::provider("album"),
                ..Album::default()
            }]),
            artists: Ok(vec![SavedArtist {
                id: ItemId::provider("band"),
                name: "Muse".to_owned(),
                cover: None,
                added_at: None,
            }]),
            ..found(vec![
                track("namesake", "Muse", "John Legend", Some("a")),
                track("uprising", "Uprising", "Muse", Some("b")),
            ])
        };
        let mixed = placed(&found, &order(&["band", "uprising", "album"]));
        assert!(mixed.artists[0] < mixed.tracks[1]);
        assert!(mixed.tracks[1] < mixed.albums[0]);
        assert!(mixed.albums[0] < mixed.tracks[0]);
    }

    #[test]
    fn a_video_gives_its_place_to_its_song() {
        let found = found(vec![
            track("cover", "The Reason", "Someone", Some("a")),
            track("song", "The Reason", "Hoobastank", Some("b")),
            track(
                "video",
                "The Reason (Official Music Video)",
                "Hoobastank",
                None,
            ),
        ]);
        assert_eq!(
            ranked(&found, &order(&["video", "cover", "song"])),
            ["song", "video", "cover"]
        );
    }

    #[test]
    fn a_live_video_keeps_its_place_ahead_of_the_studio_song() {
        let found = found(vec![
            track("song", "Uprising", "Muse", Some("a")),
            track("live", "Uprising (Live)", "Muse", None),
        ]);
        assert_eq!(ranked(&found, &order(&["live", "song"])), ["live", "song"]);
    }

    #[test]
    fn guests_and_video_labels_do_not_tell_titles_apart() {
        assert_eq!(
            recording("Get Lucky (Official Audio) [feat. Pharrell Williams]"),
            recording("Get Lucky")
        );
        assert_ne!(recording("Thriller (2003 Edit)"), recording("Thriller"));
    }

    /// A suggested row with a title that leads to `target` and the texts of its subtitle.
    fn row(title: &str, target: Value, subtitle: Value) -> Value {
        let column = |runs: Value| json!({ "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": runs } } });
        json!({
            "musicResponsiveListItemRenderer": {
                "navigationEndpoint": target,
                "flexColumns": [
                    column(json!([{ "text": title, "navigationEndpoint": target }])),
                    column(subtitle),
                ],
            }
        })
    }

    fn page(id: &str, kind: &str) -> Value {
        json!({
            "browseEndpoint": {
                "browseId": id,
                "browseEndpointContextSupportedConfigs": {
                    "browseEndpointContextMusicConfig": { "pageType": kind }
                }
            }
        })
    }

    #[test]
    fn suggested_rows_are_sorted_by_kind_and_keep_their_places() {
        let watch = |id: &str| json!({ "watchEndpoint": { "videoId": id } });
        let dot = json!({ "text": " • " });
        let response = json!({ "contents": [
            { "searchSuggestionRenderer": { "suggestion": { "runs": [{ "text": "queen" }] } } },
            row("Queen", page("UCqueen", "MUSIC_PAGE_TYPE_ARTIST"), json!([{ "text": "9M" }])),
            row(
                "Bohemian Rhapsody",
                watch("song"),
                json!([
                    { "text": "Song" },
                    dot,
                    { "text": "Queen", "navigationEndpoint": page("UCqueen", "MUSIC_PAGE_TYPE_ARTIST") },
                    dot,
                    { "text": "2.7B plays" },
                ]),
            ),
            row(
                "Jazz",
                page("MPREb_jazz", "MUSIC_PAGE_TYPE_ALBUM"),
                json!([{ "text": "Album" }, dot, { "text": "Queen" }, dot, { "text": "1978" }]),
            ),
            row(
                "Live Aid",
                watch("video"),
                json!([{ "text": "Video" }, dot, { "text": "59M views" }]),
            ),
        ] });

        let suggested = Suggested::read(&response);

        assert_eq!(suggested.mixed.artists, [0]);
        assert_eq!(suggested.mixed.tracks, [1, 3]);
        assert_eq!(suggested.mixed.albums, [2]);
        assert_eq!(suggested.tracks[0].artists[0].name, "Queen");
        assert!(suggested.tracks[1].artists.is_empty());
        assert_eq!(suggested.albums[0].year, Some(1978));
    }
}
