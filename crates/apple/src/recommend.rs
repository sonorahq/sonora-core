//! What an artist or an album page fills in behind its own rows, from the views the web player
//! reads its own rails off: every album of an artist with its appears-on view, and the other
//! versions and related albums of an album with more from the same artist and its neighbours beside
//! them. A view that comes back empty leaves its rail off the page rather than failing it.

use std::cmp::Reverse;
use std::collections::HashSet;

use anyhow::{Context as _, Result};
use jiff::civil::Date;
use music::{
    Album, AlbumCatalogue, ArtistCatalogue, ItemId, MusicApi as _, ReleaseDate, SUGGESTIONS,
    SavedArtist, Track, editions, escape,
};

use crate::client::{ALBUM_ARTISTS, AppleClient, Missing};
use crate::wire;

/// How many similar artists lend their releases to a thin rail, and how many releases each
/// lends.
const SIMILAR_ARTISTS: usize = 6;
const SIMILAR_RELEASES: usize = 2;

/// The most albums one request may ask for, which is all Apple allows, and how many such pages
/// a discography may take.
const ALBUM_PAGE: usize = 100;
const ALBUM_PAGES: usize = 10;

/// The page size for Apple's ranked artist songs.
const SONG_PAGE: usize = 100;

/// What the views of an album's own page say.
#[derive(Default)]
struct Neighbours {
    /// The album itself, when the catalog has it.
    page: Option<Album>,
    /// The other editions Apple groups with the album. It knows more than the names tell, such as
    /// an anthology or a live set under a name of its own, but leaves out remixes of a single.
    versions: Vec<Album>,
    related: Vec<Album>,
}

/// What an album page takes from its artist. Any list may hold the page's own album.
#[derive(Default)]
struct Releases {
    /// The releases Apple puts on the artist page, one edition of each album, often a deluxe one.
    shown: Vec<Album>,
    /// The artist's releases in every edition, the most popular first.
    listing: Vec<Album>,
    similar: Vec<SavedArtist>,
}

/// Every album of one artist, newest first, and its appears-on view, once a library id has been
/// turned into the catalog's. Uploaded albums from the user's library are merged into the
/// discography. The artist page itself holds only the first ten releases of each view and one
/// edition of each album. A discography that cannot be read leaves those on the page.
pub(crate) async fn artist_catalogue(
    client: &AppleClient,
    artist_id: &str,
) -> Result<ArtistCatalogue> {
    let catalog_id = match AppleClient::is_mine(artist_id) {
        true => {
            let Ok(catalog_id) = client.catalog_artist(artist_id).await else {
                return Ok(ArtistCatalogue::default());
            };
            catalog_id
        }
        false => client.catalog_artist(artist_id).await?,
    };
    let path = client.catalog(&format!("/artists/{}", escape::component(&catalog_id)));
    let releases = format!("{path}/albums");
    let (answered, albums, uploaded) = tokio::join!(
        client.get(&path, &[("views", "appears-on-albums"), ALBUM_ARTISTS]),
        album_pages(client, &releases, None),
        client.uploaded_albums(),
    );
    let body = answered?;
    let answered: wire::Answer = wire::answer(&body);
    let found = answered
        .data
        .first()
        .context("apple music has no such artist")?;
    let artist_name = found
        .attributes
        .as_ref()
        .and_then(|attributes| attributes.name.as_str())
        .unwrap_or_default();
    let albums = match albums {
        Ok((albums, _)) => albums,
        Err(error) => {
            log::warn!("apple: cannot read the discography of {catalog_id}: {error:#}");
            Vec::new()
        }
    };
    let uploaded =
        uploaded
            .into_iter()
            .filter(|album| {
                album.artist_refs.iter().any(|artist| {
                    artist.id.as_ref().map(ItemId::as_str) == Some(catalog_id.as_str())
                }) || album.artists.eq_ignore_ascii_case(artist_name)
            })
            .collect();
    let albums = wire::merge_albums(albums, uploaded);
    Ok(ArtistCatalogue {
        albums,
        appears_on: wire::view(found, "appears-on-albums")
            .iter()
            .filter_map(wire::album)
            .take(SUGGESTIONS)
            .collect(),
        ..Default::default()
    })
}

/// Reads the artist's releases for the feed, without the artist page's rails. Appearances are
/// read only when `appearances` asks for them. A library artist with no catalog page has none.
pub(crate) async fn artist_releases(
    client: &AppleClient,
    artist_id: &str,
    since: Date,
    appearances: bool,
) -> Result<(ArtistCatalogue, bool)> {
    let artist_id = match AppleClient::is_mine(artist_id) {
        true => match client.catalog_copy("artists", artist_id).await? {
            Some(catalog_id) => catalog_id,
            None => return Ok((ArtistCatalogue::default(), false)),
        },
        false => artist_id.to_owned(),
    };
    let path = client.catalog(&format!("/artists/{}", escape::component(&artist_id)));
    let releases = format!("{path}/albums");
    let guest = format!("{path}/view/appears-on-albums");
    let ((albums, older_albums), (appears_on, older_appearances)) =
        tokio::try_join!(album_pages(client, &releases, Some(since)), async {
            match appearances {
                true => album_pages(client, &guest, Some(since)).await,
                false => Ok((Vec::new(), false)),
            }
        },)?;
    Ok((
        ArtistCatalogue {
            albums,
            appears_on,
            ..Default::default()
        },
        older_albums || older_appearances,
    ))
}

/// Reads Apple's ranked songs beyond the artist overview, resolving library artist ids first.
/// A later page failure leaves the songs already read available for playback.
pub(crate) async fn artist_tracks(client: &AppleClient, artist_id: &str) -> Result<Vec<Track>> {
    let artist_id = client.catalog_artist(artist_id).await?;
    let path = client.catalog(&format!(
        "/artists/{}/view/top-songs",
        escape::component(&artist_id)
    ));
    let limit = SONG_PAGE.to_string();
    let mut tracks = Vec::new();
    let mut seen = HashSet::new();
    for page in 0.. {
        let offset = (page * SONG_PAGE).to_string();
        let answered = client
            .get(
                &path,
                &[
                    ("limit", &limit),
                    ("offset", &offset),
                    ("include[songs]", "artists,albums"),
                ],
            )
            .await;
        let body = match answered {
            Ok(body) => body,
            Err(error) if page == 0 => {
                return Err(error).context("cannot read the artist's top songs");
            }
            Err(error) => {
                log::warn!("apple: cannot read more top songs of {artist_id}: {error:#}");
                break;
            }
        };
        let outline = wire::outline(&body);
        let mut songs =
            outline.read(&|row: &wire::Resource<'_>| wire::song(row, client.root_genre()));
        songs.retain(|track| track.id.as_ref().is_some_and(|id| seen.insert(id.clone())));
        let exhausted = songs.is_empty() || !outline.next.is_present();
        tracks.extend(songs);
        if exhausted {
            break;
        }
    }
    Ok(music::artist_songs(tracks, &artist_id))
}

/// Apple's ranked songs of an artist and behind them the ones only the track lists of their releases
/// name, newest release first. An artist who is in the library alone has the songs of their page.
pub(crate) async fn all_artist_tracks(client: &AppleClient, artist_id: &str) -> Result<Vec<Track>> {
    let artist_id = match client.catalog_artist(artist_id).await {
        Ok(id) => id,
        Err(_) if AppleClient::is_mine(artist_id) => {
            return Ok(client.artist(artist_id).await?.top_tracks);
        }
        Err(error) => return Err(error),
    };
    let (ranked, listed) = tokio::join!(
        artist_tracks(client, &artist_id),
        release_tracks(client, &artist_id),
    );
    let mut tracks = ranked?;
    tracks.extend(listed?);
    Ok(music::artist_songs(tracks, &artist_id))
}

/// The songs of every release of a catalog artist, which Apple sends along with the releases.
async fn release_tracks(client: &AppleClient, artist_id: &str) -> Result<Vec<Track>> {
    let path = client.catalog(&format!("/artists/{}/albums", escape::component(artist_id)));
    let limit = ALBUM_PAGE.to_string();
    let mut releases = Vec::new();
    for page in 0..ALBUM_PAGES {
        let offset = (page * ALBUM_PAGE).to_string();
        let query = [
            ("limit", limit.as_str()),
            ("offset", &offset),
            ("include", "tracks"),
            ("include[songs]", "artists,albums"),
        ];
        let body = match client.get(&path, &query).await {
            Err(error) if error.is::<Missing>() => break,
            answered => answered.context("cannot read the songs of the artist's albums")?,
        };
        let outline = wire::outline(&body);
        releases.extend(outline.read(&|row: &wire::Resource<'_>| {
            let songs = row.relationships.tracks.rows().iter();
            let songs = songs.filter(|song| song.kind.as_str() == Some("songs"));
            let songs = songs.filter_map(|song| wire::song(song, client.root_genre()));
            Some((wire::album(row)?.release_date, songs.collect::<Vec<_>>()))
        }));
        if !outline.next.is_present() || outline.data.is_empty() {
            break;
        }
    }
    releases.sort_by_key(|(date, _)| Reverse(*date));
    Ok(releases.into_iter().flat_map(|(_, songs)| songs).collect())
}

/// The page's own album with its other versions and related albums. A library album is first looked
/// up in the catalog, since Apple leaves views out on the way from the library, and one that is
/// not in the catalog has nothing.
async fn neighbours(client: &AppleClient, album_id: &str) -> Result<Neighbours> {
    let mut id = album_id.to_owned();
    if AppleClient::is_mine(album_id) {
        let path = format!("/me/library/albums/{}/catalog", escape::component(album_id));
        let body = match client.get(&path, &[]).await {
            Err(error) if error.is::<Missing>() => return Ok(Neighbours::default()),
            answered => answered.context("cannot find the album in the catalog")?,
        };
        let answered: wire::Answer = wire::answer(&body);
        let Some(copy) = answered.data.first().and_then(|found| found.id.as_str()) else {
            return Ok(Neighbours::default());
        };
        id = copy.to_owned();
    }
    let body = client
        .get(
            &client.catalog(&format!("/albums/{}", escape::component(&id))),
            &[("views", "other-versions,related-albums"), ALBUM_ARTISTS],
        )
        .await
        .context("cannot read the related albums")?;
    let answered: wire::Answer = wire::answer(&body);
    let found = answered
        .data
        .first()
        .context("apple music has no such album")?;
    let albums = |view| {
        wire::view(found, view)
            .iter()
            .filter_map(wire::album)
            .collect()
    };
    Ok(Neighbours {
        page: wire::album(found),
        versions: albums("other-versions"),
        related: albums("related-albums"),
    })
}

/// The artist's own releases, with the artists Apple lists as similar beside them. The listing
/// takes a request of its own, made only when `every_edition` asks for it, and stays empty when
/// that request fails.
async fn more_from_artist(
    client: &AppleClient,
    artist_id: &str,
    every_edition: bool,
) -> Result<Releases> {
    let catalog_id = match client.catalog_artist(artist_id).await {
        Ok(id) => id,
        Err(_) if AppleClient::is_mine(artist_id) => {
            return library_more_from_artist(client, artist_id).await;
        }
        Err(error) => return Err(error),
    };
    let path = client.catalog(&format!("/artists/{}", escape::component(&catalog_id)));
    let views = [
        ("views", "full-albums,singles,similar-artists"),
        ALBUM_ARTISTS,
    ];
    let (answered, listing) = tokio::join!(client.get(&path, &views), async {
        match every_edition {
            true => popular_releases(client, &path).await,
            false => Ok(Vec::new()),
        }
    });
    let body = answered.context("cannot read more from this artist")?;
    let answered: wire::Answer = wire::answer(&body);
    let found = answered
        .data
        .first()
        .context("apple music has no such artist")?;
    let shown = wire::view(found, "full-albums")
        .iter()
        .chain(wire::view(found, "singles").iter())
        .filter_map(wire::album)
        .collect();
    let similar = wire::view(found, "similar-artists")
        .iter()
        .filter_map(wire::similar_artist)
        .collect();
    let listing = listing.unwrap_or_else(|error| {
        log::warn!("apple: cannot read every edition by {catalog_id}: {error:#}");
        Vec::new()
    });
    Ok(Releases {
        shown,
        listing,
        similar,
    })
}

/// The first page of every edition of an artist's releases, which Apple sorts by popularity.
/// `artist` is the catalog path of the artist.
async fn popular_releases(client: &AppleClient, artist: &str) -> Result<Vec<Album>> {
    let limit = ALBUM_PAGE.to_string();
    let body = match client
        .get(
            &format!("{artist}/albums"),
            &[("limit", &limit), ALBUM_ARTISTS],
        )
        .await
    {
        Err(error) if error.is::<Missing>() => return Ok(Vec::new()),
        answered => answered?,
    };
    Ok(wire::outline(&body).read(&wire::album))
}

/// The library-only releases of an artist that has no catalog equivalent.
async fn library_more_from_artist(client: &AppleClient, artist_id: &str) -> Result<Releases> {
    let body = match client
        .get(
            &format!(
                "/me/library/artists/{}/albums",
                escape::component(artist_id)
            ),
            &[("include", "catalog,artists"), ALBUM_ARTISTS],
        )
        .await
    {
        Ok(body) => body,
        Err(error) if error.is::<Missing>() => return Ok(Releases::default()),
        Err(error) => {
            return Err(error).context("cannot read library albums from this artist");
        }
    };
    let listing = wire::outline(&body).read(&wire::library_album);
    Ok(Releases {
        shown: listing.clone(),
        listing,
        similar: Vec::new(),
    })
}

/// A few releases by one similar artist, skipping the page's own album.
async fn releases_by(client: &AppleClient, album_id: &str, artist_id: &str) -> Result<Vec<Album>> {
    let body = client
        .get(
            &client.catalog(&format!("/artists/{}", escape::component(artist_id))),
            &[("views", "full-albums,singles"), ALBUM_ARTISTS],
        )
        .await
        .with_context(|| format!("cannot read releases by similar artist {artist_id}"))?;
    let answered: wire::Answer = wire::answer(&body);
    let found = answered
        .data
        .first()
        .with_context(|| format!("apple music has no such artist {artist_id}"))?;
    Ok(wire::view(found, "full-albums")
        .iter()
        .chain(wire::view(found, "singles").iter())
        .filter_map(wire::album)
        .filter(|album| album.id.as_str() != album_id)
        .take(SIMILAR_RELEASES)
        .collect())
}

/// A few releases each from the first similar artists: the cross-artist half of the rail
/// when the related view comes back thin. One artist failing only shortens the rail.
async fn similar_releases(client: &AppleClient, album_id: &str, similar: &[String]) -> Vec<Album> {
    let reads = similar
        .iter()
        .take(SIMILAR_ARTISTS)
        .map(|artist_id| releases_by(client, album_id, artist_id));
    let mut releases = Vec::new();
    for read in futures::future::join_all(reads).await {
        match read {
            Ok(read) => releases.extend(read),
            Err(error) => log::warn!("apple: {error:#}"),
        }
    }
    releases
}

/// The other versions of one album and a rail of what to play next: the artist's own releases,
/// then the related albums, topped up from similar artists while the rail is thin. Either half
/// failing only empties its own half and the page keeps the other.
pub(crate) async fn album_catalogue(
    client: &AppleClient,
    album_id: &str,
    artist_id: Option<&str>,
) -> Result<AlbumCatalogue> {
    // A library album spends the request for the listing on finding its catalog copy instead, and
    // goes by Apple's own list of versions.
    let every_edition = !AppleClient::is_mine(album_id);
    let more = async {
        match artist_id {
            Some(artist_id) => more_from_artist(client, artist_id, every_edition).await,
            None => Ok(Releases::default()),
        }
    };
    let (neighbours, more) = tokio::join!(neighbours(client, album_id), more);
    // Nothing read at all is an error rather than an empty rail, so the catalog does not keep
    // the empty answer for the rest of the session.
    let (neighbours, more) = match (neighbours, more) {
        (Err(error), Err(_)) => return Err(error.context("cannot read any recommendations")),
        (Err(error), _) if artist_id.is_none() => return Err(error),
        pair => pair,
    };
    let neighbours = neighbours.unwrap_or_else(|error| {
        log::warn!("apple: cannot read the related albums: {error:#}");
        Neighbours::default()
    });
    let more = more.unwrap_or_else(|error| {
        log::warn!("apple: cannot read more from this artist: {error:#}");
        Releases::default()
    });
    let similar = more.similar.clone();
    let own = match &neighbours.page {
        Some(page) => page.id.clone(),
        None => ItemId::provider(album_id),
    };
    let mut catalogue = arrange(&own, neighbours, more);
    if catalogue.also_like.len() < SUGGESTIONS && !similar.is_empty() {
        let similar_ids: Vec<String> = similar.iter().map(|artist| artist.id.to_string()).collect();
        let releases = similar_releases(client, own.as_str(), &similar_ids).await;
        let versions = &catalogue.versions;
        let fresh = releases
            .into_iter()
            .filter(|album| !versions.iter().any(|version| version.id == album.id));
        catalogue.also_like.extend(fresh);
        catalogue.also_like = rail(catalogue.also_like);
    }
    Ok(catalogue)
}

/// Sorts what was read for the page of album `id` into its other versions and the rail under
/// them. Apple's own list of versions wins and the names add what it leaves out.
fn arrange(id: &ItemId, neighbours: Neighbours, more: Releases) -> AlbumCatalogue {
    let mut seen = HashSet::new();
    let every: Vec<Album> = neighbours
        .page
        .iter()
        .chain(&neighbours.versions)
        .chain(&more.listing)
        .chain(&more.shown)
        .filter(|album| seen.insert(album.id.clone()))
        .cloned()
        .collect();
    let name = every
        .iter()
        .find(|album| album.id == *id)
        .map_or("", |album| album.name.as_str());
    let named = editions::versions(&every, id);
    let mut versions = editions::merged(name, neighbours.versions, named);
    versions.retain(|album| album.id != *id);
    let mut taken: HashSet<ItemId> = versions.iter().map(|album| album.id.clone()).collect();
    taken.insert(id.clone());

    // The artist page may show a deluxe edition, so each release gives way to its plainest one.
    let repeats = editions::repeats(&every);
    let plainest = |album: Album| match repeats.contains(&album.id) {
        true => editions::versions(&every, &album.id)
            .into_iter()
            .next()
            .unwrap_or(album),
        false => album,
    };
    let also_like = more
        .shown
        .into_iter()
        .map(plainest)
        .chain(neighbours.related)
        .filter(|album| !taken.contains(&album.id))
        .collect();
    AlbumCatalogue {
        versions,
        also_like: rail(also_like),
        similar: more.similar.into_iter().take(SUGGESTIONS).collect(),
    }
}

/// The first of `albums` that fit a rail, each album once.
fn rail(mut albums: Vec<Album>) -> Vec<Album> {
    let mut seen = HashSet::new();
    albums.retain(|album| seen.insert(album.id.clone()));
    let mut albums = editions::distinct(albums);
    albums.truncate(SUGGESTIONS);
    albums
}

/// A feed read asks for descending dates so it can stop after the page crossing the cutoff.
/// The artist page retains its normal discography limit.
async fn album_pages(
    client: &AppleClient,
    path: &str,
    since: Option<Date>,
) -> Result<(Vec<Album>, bool)> {
    let page_size = if since.is_some() { 25 } else { ALBUM_PAGE };
    let limit = page_size.to_string();
    let mut albums = Vec::new();
    for page in 0.. {
        if since.is_none() && page == ALBUM_PAGES {
            break;
        }
        let offset = (page * page_size).to_string();
        let mut query = vec![
            ("limit", limit.as_str()),
            ("offset", &offset),
            ALBUM_ARTISTS,
        ];
        if since.is_some() {
            query.push(("sort", "-releaseDate"));
        }
        let answered = client.get(path, &query).await;
        let body = match answered {
            Err(error) if error.is::<Missing>() => break,
            answered => answered.with_context(|| format!("cannot read apple albums at {path}"))?,
        };
        let outline = wire::outline(&body);
        let mut page = outline.read(&wire::album);
        let has_next = outline.next.is_present() && !outline.data.is_empty();
        if let Some(since) = since
            && has_next
            && page.iter().any(|album| {
                album
                    .release_date
                    .and_then(ReleaseDate::full_day)
                    .is_some_and(|day| day < since)
            })
        {
            page.retain(|album| {
                album
                    .release_date
                    .and_then(ReleaseDate::full_day)
                    .is_some_and(|day| day >= since)
            });
            albums.extend(page);
            return Ok((albums, true));
        }
        albums.extend(page);
        if !has_next {
            break;
        }
    }
    Ok((albums, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(id: &str, name: &str, tracks: u32) -> Album {
        Album {
            id: ItemId::provider(id),
            name: name.into(),
            year: 2024,
            track_count: tracks,
            ..Album::default()
        }
    }

    fn ids(albums: &[Album]) -> Vec<&str> {
        albums.iter().map(|album| album.id.as_str()).collect()
    }

    /// Apple files an anthology under the album although its name does not say so, and its artist
    /// page shows the deluxe edition of the others.
    #[test]
    fn versions_join_apples_list_with_the_names_and_leave_the_rail() {
        let page = album("page", "Poets", 16);
        let anthology = album("anthology", "Poets: The Anthology", 31);
        let live = album("live", "Poets (Live)", 9);
        let folklore = album("folklore", "Folklore", 16);
        let deluxe = album("deluxe", "Folklore (Deluxe Version)", 17);
        let catalogue = arrange(
            &page.id,
            Neighbours {
                page: Some(page.clone()),
                versions: vec![anthology.clone()],
                related: vec![live.clone(), folklore.clone()],
            },
            Releases {
                shown: vec![
                    anthology,
                    deluxe.clone(),
                    page.clone(),
                    album("lover", "Lover", 18),
                ],
                listing: vec![deluxe, live, folklore],
                similar: Vec::new(),
            },
        );
        assert_eq!(ids(&catalogue.versions), ["anthology", "live"]);
        assert_eq!(ids(&catalogue.also_like), ["folklore", "lover"]);
    }
}
