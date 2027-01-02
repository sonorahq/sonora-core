//! What is downloaded, listed in `state.sqlite`: every track by its id, and every album,
//! every playlist and the favorites with their rows, so their pages open with no network. The audio
//! itself lives in the vault.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use logic::downloads::{Whole, downloadable};
use music::{Album, AlbumDetail, ItemId, Playlist, PlaylistDetail, Track};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use storage::Database;

/// What is known of a set besides its tracks.
#[derive(Clone, Serialize, Deserialize)]
pub enum Head {
    Album(Album),
    Playlist(Playlist),
    Favorites,
}

/// What was downloaded as a whole, kept with its tracks so its page opens with no network.
#[derive(Clone, Serialize, Deserialize)]
pub struct Set {
    pub head: Head,
    pub tracks: Vec<Track>,
}

impl Set {
    /// The ids of the tracks in the set that can be downloaded, which are the only ones its
    /// progress counts. The others are kept so the page still lists them.
    pub fn ids(&self) -> impl Iterator<Item = &str> + Clone {
        self.tracks
            .iter()
            .filter(|track| downloadable(track))
            .filter_map(|track| track.provider_id())
    }
}

/// A downloaded track, or one on its way.
pub struct Entry {
    /// Whether the listener asked for this track on its own rather than as part of a set, which
    /// keeps it when the set goes.
    pub single: bool,
    pub done: bool,
}

/// What was downloaded from one provider, as read back from disk.
pub struct Restored {
    pub tracks: Vec<(String, bool, bool)>,
    pub sets: Vec<(Whole, Set)>,
}

/// The list of downloads in `state.sqlite`. Every call blocks on it.
#[derive(Clone)]
pub struct Store {
    database: Database,
}

impl Store {
    pub fn new(database: Database) -> Self {
        Self { database }
    }

    fn open(&self) -> Result<Connection> {
        self.database
            .open()
            .context("cannot open the downloads list")
    }

    /// Everything listed for `provider`, oldest first. A set that no longer reads is left out.
    pub fn restore(&self, provider: &str) -> Result<Restored> {
        let connection = self.open()?;
        let mut statement = connection.prepare(
            "SELECT track_id, single, done FROM downloads WHERE provider = ? ORDER BY added_at",
        )?;
        let tracks = statement
            .query_map(params![provider], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            })?
            .filter_map(Result::ok)
            .collect();
        let mut statement = connection.prepare(
            "SELECT kind, set_id, value FROM downloaded_sets WHERE provider = ? ORDER BY added_at",
        )?;
        let sets = statement
            .query_map(params![provider], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .filter_map(|row| {
                let (kind, id, value) = row.ok()?;
                let whole = whole(&kind, &id)?;
                let set = serde_json::from_str::<Set>(&value)
                    .inspect_err(|error| {
                        log::warn!(
                            "downloads: cannot restore {provider} download set {id}: {error}"
                        );
                    })
                    .ok()?;
                Some((whole, set))
            })
            .collect();
        Ok(Restored { tracks, sets })
    }

    /// Lists tracks to download, each with whether it was asked for on its own. One already listed
    /// keeps its place and stays asked for on its own.
    pub fn enlist(&self, provider: &str, rows: &[(String, bool)]) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection.transaction()?;
        let now = now();
        for (id, single) in rows {
            transaction.execute(
                "INSERT INTO downloads (provider, track_id, single, done, added_at)
                 VALUES (?1, ?2, ?3, 0, ?4)
                 ON CONFLICT (provider, track_id)
                 DO UPDATE SET single = single OR excluded.single",
                params![provider, id, single, now],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    /// Marks a track as downloaded.
    pub fn done(&self, provider: &str, id: &str) -> Result<()> {
        self.open()?.execute(
            "UPDATE downloads SET done = 1 WHERE provider = ? AND track_id = ?",
            params![provider, id],
        )?;
        Ok(())
    }

    /// Takes tracks off the list.
    pub fn forget(&self, provider: &str, ids: &[String]) -> Result<()> {
        let connection = self.open()?;
        for id in ids {
            connection.execute(
                "DELETE FROM downloads WHERE provider = ? AND track_id = ?",
                params![provider, id],
            )?;
        }
        Ok(())
    }

    /// Empties the list of every provider.
    pub fn forget_everything(&self) -> Result<()> {
        self.open()?
            .execute_batch("DELETE FROM downloads; DELETE FROM downloaded_sets;")?;
        Ok(())
    }

    /// Keeps a set with its rows, in place of an earlier copy.
    pub fn keep_set(&self, provider: &str, whole: &Whole, set: &Set) -> Result<()> {
        let (kind, id) = filed(whole);
        let value = serde_json::to_string(set)?;
        self.open()?.execute(
            "INSERT OR REPLACE INTO downloaded_sets (provider, kind, set_id, value, added_at)
             VALUES (?, ?, ?, ?, ?)",
            params![provider, kind, id, value, now()],
        )?;
        Ok(())
    }

    /// Forgets a set. Its tracks stay listed until [`Store::forget`] drops them.
    pub fn forget_set(&self, provider: &str, whole: &Whole) -> Result<()> {
        let (kind, id) = filed(whole);
        self.open()?.execute(
            "DELETE FROM downloaded_sets WHERE provider = ? AND kind = ? AND set_id = ?",
            params![provider, kind, id],
        )?;
        Ok(())
    }
}

/// The kind and the id a set is stored under.
fn filed(whole: &Whole) -> (&'static str, &str) {
    match whole {
        Whole::Album(id) => ("album", id.as_str()),
        Whole::Playlist(id) => ("playlist", id.as_str()),
        Whole::Favorites => ("favorites", ""),
    }
}

/// Reads back what [`filed`] gave, or `None` for a kind this version does not know.
fn whole(kind: &str, id: &str) -> Option<Whole> {
    match kind {
        "album" => Some(Whole::Album(ItemId::provider(id))),
        "playlist" => Some(Whole::Playlist(ItemId::provider(id))),
        "favorites" => Some(Whole::Favorites),
        _ => None,
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64)
}

/// Whether a fresh listing holds what the kept set already stores. A playlist's revision is never
/// stored, so it is left out of the comparison.
pub fn same(kept: &Set, fresh: &Set) -> bool {
    let head = match (&kept.head, &fresh.head) {
        (Head::Album(kept), Head::Album(fresh)) => kept == fresh,
        (Head::Playlist(kept), Head::Playlist(fresh)) => {
            let kept = Playlist {
                revision: fresh.revision.clone(),
                ..kept.clone()
            };
            kept == *fresh
        }
        (Head::Favorites, Head::Favorites) => true,
        _ => false,
    };
    head && kept.tracks == fresh.tracks
}

pub fn album_set(detail: AlbumDetail) -> (Whole, Set) {
    let whole = Whole::Album(detail.album.id.clone());
    let set = Set {
        head: Head::Album(detail.album),
        tracks: detail.tracks,
    };
    (whole, set)
}

pub fn playlist_set(detail: PlaylistDetail) -> (Whole, Set) {
    let whole = Whole::Playlist(detail.playlist.id.clone());
    let set = Set {
        head: Head::Playlist(detail.playlist),
        tracks: detail.tracks,
    };
    (whole, set)
}

pub fn favorites_set(tracks: Vec<Track>) -> (Whole, Set) {
    let set = Set {
        head: Head::Favorites,
        tracks,
    };
    (Whole::Favorites, set)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_favorites_come_back_beside_a_playlist() {
        let folder = tempfile::tempdir().unwrap();
        let store = Store::new(Database::at(folder.path().join("state.sqlite")));
        let (favorites, set) = favorites_set(vec![Track::default()]);
        let playlist = Whole::Playlist(ItemId::provider("one"));
        store.keep_set("tidal", &favorites, &set).unwrap();
        store.keep_set("tidal", &playlist, &set).unwrap();

        let kept = || -> Vec<Whole> {
            let sets = store.restore("tidal").unwrap().sets;
            sets.into_iter().map(|(whole, _)| whole).collect()
        };
        assert!(kept().contains(&favorites) && kept().contains(&playlist));

        store.forget_set("tidal", &favorites).unwrap();
        assert_eq!(kept(), [playlist]);
    }
}
