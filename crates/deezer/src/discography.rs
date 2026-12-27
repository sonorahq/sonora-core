//! Every song of an artist's releases, for the page that lists them all.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use anyhow::{Context as _, Result, bail};
use futures::stream::{self, StreamExt as _, TryStreamExt as _};
use music::{Track, escape};
use serde_json::{Value, json};

use crate::client::{DISCOGRAPHY, DeezerClient, TOP_SONGS};
use crate::wire;

/// The kinds Deezer files releases under. Each has a list of its own with room for five hundred.
const KINDS: [&str; 3] = ["ALBUM", "EP", "SINGLES"];
/// How many releases and songs one request reads. The gateway answers about four hundred songs a
/// second and gives up after ten seconds.
const BATCH_RELEASES: usize = 100;
const BATCH_SONGS: u64 = 1000;
/// How many releases one GraphQL query names the songs of, and how many songs of each. More of
/// either goes past what Deezer lets one query cost.
const NAMED_RELEASES: usize = 40;
const NAMED_SONGS: usize = 50;
/// How many songs are read by their ids at once.
const SONGS_BY_ID: usize = 500;
/// How many requests run at the same time for the listed releases, and again for those left out.
const AT_ONCE: usize = 3;

/// Every song of the artist's releases, in the order of Deezer's top hundred and by song rank after
/// it. The gateway lists five hundred releases at most, albums before EPs and singles, so the lists
/// by kind name what it left out. Deezer names no more than five hundred of a kind anywhere, which
/// only composers such as Bach go past. A request that fails fails the whole read.
pub async fn every_song(client: &DeezerClient, artist_id: &str) -> Result<Vec<Track>> {
    let top_path = format!(
        "/artist/{}/top?limit={TOP_SONGS}",
        escape::component(artist_id)
    );
    let (top, listing, by_kind) = tokio::join!(
        client.public(&top_path),
        client.gw(
            "album.getDiscography",
            discography(artist_id, 0, DISCOGRAPHY as usize, 0)
        ),
        releases_by_kind(client, artist_id),
    );
    let top = wire::track_list(&top.context("cannot load the artist's top tracks")?);
    let listing = listing.context("cannot list the artist's releases")?;
    let releases = rows(&listing).context("cannot read the artist's releases")?;
    let held: HashSet<String> = releases.iter().filter_map(release_id).collect();
    let mut left_out = by_kind.context("cannot list the artist's releases by kind")?;
    left_out.retain(|id| !held.contains(id));

    let (listed, others) = tokio::try_join!(
        listed_songs(client, artist_id, releases),
        songs_of(client, &left_out),
    )?;
    let place: HashMap<_, _> = top
        .iter()
        .enumerate()
        .filter_map(|(at, track)| Some((track.id.clone()?, at)))
        .collect();
    let mut songs: Vec<(u64, Track)> = listed.into_iter().chain(others).collect();
    // A release names more about a song than the top hundred does, so its copy goes first.
    songs.extend(top.into_iter().map(|track| (0, track)));
    songs.sort_by_key(|(rank, track)| {
        let place = track.id.as_ref().and_then(|id| place.get(id));
        (place.copied().unwrap_or(usize::MAX), Reverse(*rank))
    });
    let songs = songs.into_iter().map(|(_, track)| track).collect();
    Ok(music::artist_songs(songs, artist_id))
}

/// The body of `album.getDiscography` for the releases an artist leads, with up to `songs` songs
/// in each.
fn discography(artist_id: &str, start: usize, releases: usize, songs: u64) -> Value {
    json!({
        "art_id": artist_id,
        "discography_mode": "all",
        "filter_role_id": [0],
        "nb": releases,
        "nb_songs": songs,
        "start": start,
    })
}

/// The ids of the artist's official releases, up to five hundred of each kind.
async fn releases_by_kind(client: &DeezerClient, artist_id: &str) -> Result<Vec<String>> {
    let jwt = &client.jwt().await?;
    let lists = KINDS.map(|kind| async move {
        let query = format!(
            "query Releases($artist: String!) {{ artist(artistId: $artist) {{ \
             rawAlbums(types: [{kind}], roles: [MAIN], mode: OFFICIAL) {{ albumId }} }} }}"
        );
        let answer = client
            .pipe_answer(jwt, &query, json!({ "artist": artist_id }))
            .await?;
        let Some(releases) = answer["data"]["artist"]["rawAlbums"].as_array() else {
            bail!("deezer's pipe listed no releases: {}", answer["errors"]);
        };
        Ok(releases
            .iter()
            .filter_map(|release| wire::id(&release["albumId"]))
            .collect::<Vec<_>>())
    });
    Ok(futures::future::try_join_all(lists).await?.concat())
}

/// The ranked songs of the `releases` the gateway listed, read by their places in that list.
async fn listed_songs(
    client: &DeezerClient,
    artist_id: &str,
    releases: &[Value],
) -> Result<Vec<(u64, Track)>> {
    let lengths: Vec<u64> = releases.iter().map(length).collect();
    let lists: Vec<_> = stream::iter(batches(&lengths))
        .map(|batch| batch_songs(client, artist_id, releases, batch))
        .buffered(AT_ONCE)
        .try_collect()
        .await?;
    Ok(lists.into_iter().flatten().collect())
}

/// The ranked songs of one run of the listed `releases`. A release that comes back without all of
/// its songs is read once more by itself.
async fn batch_songs(
    client: &DeezerClient,
    artist_id: &str,
    releases: &[Value],
    batch: Range<usize>,
) -> Result<Vec<(u64, Track)>> {
    let body = discography(artist_id, batch.start, batch.len(), BATCH_SONGS);
    let answer = client
        .gw("album.getDiscography", body)
        .await
        .context("cannot load the songs of the artist's releases")?;
    let answered: HashMap<String, &Value> = rows(&answer)?
        .iter()
        .filter_map(|release| Some((release_id(release)?, &release["SONGS"])))
        .collect();
    let mut found = Vec::new();
    for release in &releases[batch] {
        let Some(id) = release_id(release) else {
            continue;
        };
        let held = answered.get(&id).and_then(|songs| rows(songs).ok());
        let songs = match held {
            Some(songs) if songs.len() as u64 >= length(release) => {
                songs.iter().filter_map(ranked).collect()
            }
            _ => release_songs(client, &id).await?,
        };
        let (ranks, mut songs): (Vec<_>, Vec<_>) = songs.into_iter().unzip();
        if let Some(album) = wire::album(release) {
            album.date_tracks(&mut songs);
        }
        found.extend(ranks.into_iter().zip(songs));
    }
    Ok(found)
}

/// The ranked songs of releases known by their ids alone. GraphQL names the songs of many releases
/// at once and the gateway then answers for hundreds of songs together.
async fn songs_of(client: &DeezerClient, releases: &[String]) -> Result<Vec<(u64, Track)>> {
    if releases.is_empty() {
        return Ok(Vec::new());
    }
    let jwt = &client.jwt().await?;
    let named: Vec<_> = stream::iter(chunks(releases, NAMED_RELEASES))
        .map(|releases| named_songs(client, jwt, releases))
        .buffered(AT_ONCE)
        .try_collect()
        .await?;
    let (songs, unnamed): (Vec<_>, Vec<_>) = named.into_iter().unzip();
    let mut found: Vec<_> = stream::iter(chunks(&songs.concat(), SONGS_BY_ID))
        .map(|ids| songs_by_id(client, ids))
        .buffered(AT_ONCE)
        .try_collect()
        .await?;
    let long: Vec<_> = stream::iter(unnamed.concat())
        .map(|id| async move { release_songs(client, &id).await })
        .buffered(AT_ONCE)
        .try_collect()
        .await?;
    found.extend(long);
    Ok(found.into_iter().flatten().collect())
}

/// The ids of the songs on `releases`, and the releases with more songs than GraphQL was asked for or
/// that it does not know.
async fn named_songs(
    client: &DeezerClient,
    jwt: &str,
    releases: Vec<String>,
) -> Result<(Vec<String>, Vec<String>)> {
    let fields: String = releases
        .iter()
        .enumerate()
        .map(|(at, id)| {
            format!(
                "a{at}: album(albumId: {}) {{ tracks(first: {NAMED_SONGS}) \
                 {{ pageInfo {{ hasNextPage }} edges {{ node {{ id }} }} }} }} ",
                json!(id)
            )
        })
        .collect();
    let answer = client
        .pipe_answer(jwt, &format!("query {{ {fields}}}"), json!({}))
        .await?;
    if !answer["data"].is_object() {
        bail!("deezer's pipe named no songs: {}", answer["errors"]);
    }
    let (mut songs, mut unnamed) = (Vec::new(), Vec::new());
    for (at, id) in releases.into_iter().enumerate() {
        let tracks = &answer["data"][format!("a{at}")]["tracks"];
        let named: Option<Vec<String>> = tracks["edges"]
            .as_array()
            .filter(|_| tracks["pageInfo"]["hasNextPage"] == false)
            .and_then(|edges| {
                edges
                    .iter()
                    .map(|edge| wire::id(&edge["node"]["id"]))
                    .collect()
            });
        match named {
            Some(named) => songs.extend(named),
            None => unnamed.push(id),
        }
    }
    Ok((songs, unnamed))
}

async fn songs_by_id(client: &DeezerClient, ids: Vec<String>) -> Result<Vec<(u64, Track)>> {
    let answer = client
        .gw("song.getListData", json!({ "sng_ids": ids }))
        .await
        .context("cannot load songs by their ids")?;
    Ok(rows(&answer)?.iter().filter_map(ranked).collect())
}

/// The ranked songs of one release, however many it has.
async fn release_songs(client: &DeezerClient, release_id: &str) -> Result<Vec<(u64, Track)>> {
    let answer = client
        .gw(
            "song.getListByAlbum",
            json!({ "alb_id": release_id, "nb": -1 }),
        )
        .await
        .with_context(|| format!("cannot load the songs of album {release_id}"))?;
    Ok(rows(&answer)?.iter().filter_map(ranked).collect())
}

fn chunks(ids: &[String], size: usize) -> Vec<Vec<String>> {
    ids.chunks(size).map(<[String]>::to_vec).collect()
}

/// What a listing of the gateway holds. An answer without a list is a failed read here, never an
/// empty one.
fn rows(listing: &Value) -> Result<&[Value]> {
    let rows = listing["data"]
        .as_array()
        .context("deezer answered without a list")?;
    Ok(rows)
}

fn release_id(release: &Value) -> Option<String> {
    wire::id(&release["ALB_ID"])
}

/// How many songs a listed release has.
fn length(release: &Value) -> u64 {
    wire::number(&release["SONGS"], &["total"]).unwrap_or(0)
}

/// A gateway song and its rank. `None` for a song the listener's country has no rights to and no
/// other copy of.
fn ranked(song: &Value) -> Option<(u64, Track)> {
    let empty = |key: &str| match &song[key] {
        Value::Object(fields) => fields.is_empty(),
        Value::Array(fields) => fields.is_empty(),
        _ => false,
    };
    let replaced = song["FALLBACK"].is_object() && !empty("FALLBACK");
    if empty("RIGHTS") && !replaced {
        return None;
    }
    let rank = wire::number(song, &["RANK_SNG"]).unwrap_or(0);
    Some((rank, wire::track(song)?))
}

/// Splits releases of these lengths into runs that one request can answer for. A release longer
/// than a request holds has a run of its own.
fn batches(lengths: &[u64]) -> Vec<Range<usize>> {
    let mut batches: Vec<Range<usize>> = Vec::new();
    let mut songs = 0;
    for (at, &length) in lengths.iter().enumerate() {
        songs += length;
        match batches.last_mut() {
            Some(batch) if songs <= BATCH_SONGS && batch.len() < BATCH_RELEASES => {
                batch.end = at + 1;
            }
            _ => {
                batches.push(at..at + 1);
                songs = length;
            }
        }
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn releases_are_split_by_their_songs_and_their_number() {
        assert_eq!(batches(&[]), []);
        assert_eq!(
            batches(&[400, 600, 1, 1200, 3, 4]),
            [0..2, 2..3, 3..4, 4..6]
        );
        assert_eq!(batches(&[1; 150]), [0..100, 100..150]);
    }
}
