use std::time::Duration;

use music::{
    Album, AlbumDetail, Artist, ArtistProfile, ArtistRef, ItemId, Playlist, PlaylistDetail,
    ReleaseType, Track, TrackId, UserProfile,
};

/// How Google's image server is asked for the middle strip of a banner, 2560 by 423 of its 2560 by
/// 1440 pixels. The two corners are given in parts of 65535.
const BANNER_STRIP: &str = "w2560-fcrop64=1,00005a57ffffa5a8";
/// The longer edge of a large cover, wide enough for the fullscreen player on a 2x display.
const COVER_LARGE: u32 = 1200;
/// Where YouTube keeps the stills of its videos.
const STILLS: &str = "https://i.ytimg.com/vi/";

/// A song as YouTube Music lists it. Only an album listing knows the song's place, so the track
/// and disc numbers stay unknown here and [`album_detail`] sets them. A date the row carries is
/// dropped, since albums and charts are playlists too and only [`listed_track`] knows better.
pub fn track(source: ytmusic::Track) -> Track {
    let artists = source
        .artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let artist_refs = source
        .artists
        .into_iter()
        .map(|artist| ArtistRef {
            name: artist.name,
            id: artist.id.map(ItemId::provider),
            channel: artist.channel,
        })
        .collect();
    Track {
        id: source.video_id.map(TrackId::Provider),
        name: source.title,
        playable: source.available,
        artists: artists.into(),
        artist_refs,
        album: source
            .album
            .as_ref()
            .map(|album| album.name.as_str())
            .unwrap_or_default()
            .into(),
        // YouTube Music names a song's own artists only
        album_artist: Default::default(),
        album_id: source
            .album
            .and_then(|album| album.id)
            .map(ItemId::provider),
        cover: cover(&source.thumbnails).map(Into::into),
        duration: music::length(source.duration.unwrap_or(Duration::ZERO)),
        added_at: None,
        popularity: 0,
        explicit: source.explicit,
        ..Track::default()
    }
}

/// A song of a playlist or of Liked Music, with the day it was added there.
pub fn listed_track(source: ytmusic::Track) -> Track {
    let added_at = source.added_at;
    Track {
        added_at,
        ..track(source)
    }
}

pub fn album(source: ytmusic::Album) -> Album {
    let artists = source
        .artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Album {
        explicit: source.explicit,
        id: ItemId::provider(source.browse_id),
        name: source.title,
        artists,
        artist_refs: source
            .artists
            .into_iter()
            .map(|artist| ArtistRef {
                name: artist.name,
                id: artist.id.map(ItemId::provider),
                channel: artist.channel,
            })
            .collect(),
        cover: cover(&source.thumbnails),
        cover_large: cover_large(&source.thumbnails),
        release_type: release_type(source.kind),
        year: source.year.unwrap_or(0),
        track_count: source.track_count.unwrap_or(0),
        release_date: music::ReleaseDate::from_parts(source.year.unwrap_or_default(), 0, 0),
        label: String::new(),
        copyrights: Vec::new(),
        added_at: None,
        rating: None,
    }
}

/// The album a shelf card stands for.
pub fn album_card(card: &serde_json::Value) -> Option<Album> {
    ytmusic::parse::two_row_album(card).map(album)
}

pub fn album_detail(source: ytmusic::AlbumDetail) -> AlbumDetail {
    let album = album(source.album);
    let release_date = music::ReleaseDate::from_parts(album.year, 0, 0);
    let tracks = source
        .tracks
        .into_iter()
        .enumerate()
        .map(|(index, item)| Track {
            release_date,
            track_number: index as u32 + 1,
            disc_number: 1,
            ..track(item)
        })
        .collect();
    AlbumDetail {
        album,
        tracks,
        release_at: None,
    }
}

pub fn playlist(source: ytmusic::Playlist, owned: bool, public: bool) -> Playlist {
    Playlist {
        revision: None,
        id: ItemId::provider(source.id),
        name: source.title,
        owner: source.author.unwrap_or_default(),
        owner_id: source.author_id.unwrap_or_default(),
        owned: owned || source.owned,
        collaborative: false,
        blend: false,
        public: source.public.unwrap_or(public),
        cover: cover(&source.thumbnails),
        cover_origin: music::CoverOrigin::Unknown,
        track_count: source.track_count.unwrap_or(0),
        modified_at: None,
        read_only: false,
        smart: false,
    }
}

pub fn playlist_detail(source: ytmusic::PlaylistDetail) -> PlaylistDetail {
    let owned = source.playlist.owned;
    let public = source.public;
    let tracks = source.tracks.into_iter().map(listed_track).collect();
    PlaylistDetail {
        playlist: playlist(source.playlist, owned, public),
        tracks,
        continuation: source.continuation,
    }
}

pub fn playlist_page(source: ytmusic::PlaylistPage) -> (Vec<Track>, Option<String>) {
    let tracks = source.tracks.into_iter().map(listed_track).collect();
    (tracks, source.continuation)
}

pub fn artist(source: ytmusic::Artist) -> Artist {
    let top_tracks = source.top_tracks.into_iter().map(track).collect();
    let albums = source
        .albums
        .into_iter()
        .chain(source.singles)
        .map(album)
        .collect();
    Artist {
        name: source.name,
        upcoming_release: None,
        cover_large: cover_large(&source.thumbnails),
        // YouTube's header picture is also the artist's portrait, so the page washes the portrait
        // out behind the hero instead of showing the same picture twice.
        banner: None,
        biography: source.description,
        monthly_listeners: None,
        followers: None,
        top_tracks,
        albums: music::newest_first(albums),
    }
}

pub fn artist_profile(source: &ytmusic::Artist) -> ArtistProfile {
    ArtistProfile {
        name: source.name.clone(),
        cover_large: cover_large(&source.thumbnails),
        biography: source.description.clone(),
    }
}

/// The account, whose page and playlists go by its channel. An account that never made a channel
/// has no page.
pub fn profile(source: ytmusic::Profile) -> UserProfile {
    UserProfile {
        avatar: source
            .thumbnails
            .last()
            .map(|thumbnail| thumbnail.url.clone()),
        id: source.email.unwrap_or_else(|| source.name.clone()),
        page: source.channel,
        display_name: source.name,
    }
}

fn release_type(kind: ytmusic::AlbumKind) -> ReleaseType {
    match kind {
        ytmusic::AlbumKind::Album => ReleaseType::Album,
        ytmusic::AlbumKind::Single => ReleaseType::Single,
        ytmusic::AlbumKind::Ep => ReleaseType::Ep,
        ytmusic::AlbumKind::Compilation => ReleaseType::Compilation,
    }
}

pub fn cover(thumbnails: &[ytmusic::Thumbnail]) -> Option<String> {
    thumbnails.last().map(|thumb| thumb.url.clone())
}

/// The cover of a video read on its own. The player endpoint crops its stills closer than the lists
/// do, so the whole HD still stands in for its crop, and the cover is framed the same everywhere.
pub fn video_cover(thumbnails: &[ytmusic::Thumbnail]) -> Option<String> {
    let listed = cover(thumbnails)?;
    match listed.split_once("/hq720.jpg?") {
        Some((video, _)) => Some(format!("{video}/hq720.jpg")),
        None => Some(listed),
    }
}

/// The largest thumbnail, asked of Google's image server at `COVER_LARGE` on its longer edge
/// when the api offers less. YouTube Music hands out 544 pixels at most, though the server
/// scales the same picture to any size.
pub fn cover_large(thumbnails: &[ytmusic::Thumbnail]) -> Option<String> {
    thumbnails
        .last()
        .map(|thumb| resized(&thumb.url, COVER_LARGE))
}

/// The banner of a person's channel at `url`, cut to the strip youtube.com shows on a computer.
/// The whole picture is made for a television and is mostly black around that strip.
pub fn channel_banner(url: &str) -> String {
    match url.split_once('=') {
        Some((base, options)) if !base.contains('?') && !options.contains("crop") => {
            format!("{base}={BANNER_STRIP}")
        }
        _ => url.to_owned(),
    }
}

/// The copy of a cover to draw as a square of `edge` pixels, or `None` to draw `url` itself. The
/// still of a video grows to its HD copy, which some videos lack, so a caller falls back to `url`.
/// A picture on Google's image server only shrinks. Without `-c` that server fits the picture
/// inside the square rather than cropping it, so the side leaves room for a wide one.
pub fn thumbnail_at(url: &str, edge: u32) -> Option<String> {
    if let Some(still) = url.strip_prefix(STILLS) {
        return hd_still(still, edge);
    }
    let (base, options) = url.rsplit_once('=')?;
    let host = base.strip_prefix("https://")?.split('/').next()?;
    if !(host.ends_with(".googleusercontent.com") || host.ends_with(".ggpht.com"))
        || base.contains('?')
        || options.contains(['/', '?', '&'])
    {
        return None;
    }
    let size = |prefix: char| {
        options
            .split('-')
            .find_map(|option| option.strip_prefix(prefix)?.parse::<u32>().ok())
    };
    let current = match (size('w'), size('h'), size('s')) {
        (Some(width), Some(height), None) if width == height => width,
        (None, None, Some(longer)) => longer,
        _ => return None,
    };
    let side = match options.split('-').any(|option| option == "c") {
        true => music::cover::thumbnail_side(edge, current)?,
        false => music::cover::fitted_thumbnail_side(edge, current)?,
    };
    let options = options
        .split('-')
        .map(|option| {
            let sized = ['w', 'h', 's'].into_iter().find(|prefix| {
                option
                    .strip_prefix(*prefix)
                    .is_some_and(|value| value.parse::<u32>().is_ok())
            });
            match sized {
                Some(prefix) => format!("{prefix}{side}"),
                None => option.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join("-");
    Some(format!("{base}={options}"))
}

/// The 1280 by 720 copy of a video still, when the one listed is too low to fill `edge`. YouTube
/// Music signs its own crops, so the full picture is the only other size its address can name.
fn hd_still(still: &str, edge: u32) -> Option<String> {
    let (video, file) = still.split_once('/')?;
    // the tallest crop YouTube Music lists of each file
    let height = match file.split_once('?') {
        Some(("hq720.jpg", _)) => 479,
        Some(("hqdefault.jpg" | "sddefault.jpg", _)) => 270,
        _ => return None,
    };
    (edge > height).then(|| format!("{STILLS}{video}/hq720.jpg"))
}

/// Rewrites the `=w<width>-h<height>` options of a googleusercontent url so its longer edge is
/// at least `edge`, keeping the aspect and every other option. Any other url, or one already
/// that large, comes back unchanged.
fn resized(url: &str, edge: u32) -> String {
    let Some((base, options)) = url.rsplit_once('=') else {
        return url.to_owned();
    };
    if !base.contains(".googleusercontent.com/") {
        return url.to_owned();
    }
    let size = |prefix: char| {
        options
            .split('-')
            .find_map(|option| option.strip_prefix(prefix)?.parse::<u32>().ok())
    };
    let (Some(width), Some(height)) = (size('w'), size('h')) else {
        return url.to_owned();
    };
    let longer = width.max(height);
    if longer == 0 || longer >= edge {
        return url.to_owned();
    }
    let scale = |side: u32| u64::from(side) * u64::from(edge) / u64::from(longer);
    let numeric = |option: &str, prefix: char| {
        option
            .strip_prefix(prefix)
            .is_some_and(|value| value.parse::<u32>().is_ok())
    };
    let options = options
        .split('-')
        .map(|option| {
            if numeric(option, 'w') {
                format!("w{}", scale(width))
            } else if numeric(option, 'h') {
                format!("h{}", scale(height))
            } else {
                option.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("-");
    format!("{base}={options}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A square size the server fits a picture into leaves room for a wide one, as a longest
    /// side does, while one it crops to asks for the edge alone.
    #[test]
    fn a_square_size_without_a_crop_leaves_room_for_a_wide_picture() {
        let at = |options: &str| {
            thumbnail_at(
                &format!("https://lh3.googleusercontent.com/cover={options}"),
                64,
            )
        };
        let shrunk =
            |options: &str| Some(format!("https://lh3.googleusercontent.com/cover={options}"));
        assert_eq!(at("w544-h544-l90-rj"), shrunk("w128-h128-l90-rj"));
        assert_eq!(at("w544-h544-c-l90-rj"), shrunk("w64-h64-c-l90-rj"));
        assert_eq!(at("s544"), shrunk("s128"));
        assert_eq!(at("s544-c"), shrunk("s64-c"));
        assert_eq!(at("w544-h306-l90-rj"), None);
    }

    /// A still grows only once it is drawn larger than its crop, and the full picture stays.
    #[test]
    fn a_video_still_drawn_large_becomes_the_hd_one() {
        let still = |file: &str| format!("https://i.ytimg.com/vi/3Xf1Wt7Z-RY/{file}");
        let at = |file: &str, edge| thumbnail_at(&still(file), edge);
        let hd = Some(still("hq720.jpg"));
        assert_eq!(at("hqdefault.jpg?sqp=-oay&rs=AMzJ", 1200), hd);
        assert_eq!(at("hqdefault.jpg?sqp=-oay&rs=AMzJ", 96), None);
        assert_eq!(at("hq720.jpg?sqp=-oay&rs=AMzJ", 1200), hd);
        assert_eq!(at("hq720.jpg?sqp=-oay&rs=AMzJ", 400), None);
        assert_eq!(at("hq720.jpg", 1200), None);
    }

    /// Album tracks come from a playlist too, so its rows are dated by the day YouTube made it.
    #[test]
    fn only_playlist_rows_keep_the_day_they_were_added() {
        let row = ytmusic::Track {
            added_at: Some(1_760_051_523),
            ..ytmusic::Track::default()
        };
        assert_eq!(listed_track(row.clone()).added_at, Some(1_760_051_523));
        assert_eq!(track(row).added_at, None);
    }
}
