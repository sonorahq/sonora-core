//! The listening history: every play made here and the ones a provider reports with their times,
//! kept in `state.sqlite` under the account they belong to. A cover is kept without the sign-in it
//! may carry. A listener signed in to a Sonora account has one history across all of those.

mod account;
mod loves;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use logic::history::LOCAL_LIMIT;
use music::cover::signed::{Covers, blank};
use music::{ArtistRef, ItemId, Plays, Track, TrackId};
use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params, params_from_iter};
use storage::Database;
use wire::SAME_PLAY_MS;

use account::{Change, following, hear, note, release, unhear, withhold};

pub use account::{ELSEWHERE, Outgoing};
pub use loves::{Favorite, Untold};

/// Every column of `plays`, in the order a [`Row`] holds them.
const COLUMNS: &str = "scope, provider, track_id, played_at, name, playable, artists, \
                       artist_refs, album, album_id, cover, duration_ms, explicit";

const COLUMN_COUNT: usize = 13;
/// The provider of the listener's own files.
const LOCAL: &str = "local";
/// The cover the log last had for the song `?3` of the provider `?2`.
const KNOWN_COVER: &str = "(SELECT cover FROM plays
    WHERE provider = ?2 AND track_id = ?3 AND cover IS NOT NULL
    ORDER BY played_at DESC LIMIT 1)";

/// One `plays` row as stored, column by column, so a removed play goes back exactly as it was.
pub type Row = Vec<Value>;

/// A play with the provider it was made on.
pub struct Logged {
    pub provider: String,
    /// `added_at` is the second it was played at.
    pub track: Track,
}

/// Which plays an edit means: those of a song, in one second of the list or whenever they were.
struct Meant<'a> {
    /// The provider of the song, where the list names it.
    provider: Option<&'a str>,
    track_id: Option<String>,
    /// The name and artists of a song that has no id here.
    names: (&'a str, &'a str),
    /// The second, or nothing for all of them.
    at: Option<i64>,
}

/// The play log in `state.sqlite`. Every call blocks on it.
#[derive(Clone)]
pub struct Store {
    database: Database,
    covers: Arc<Covers>,
    /// Runs [`strip`] before anything else touches the log.
    stripped: Arc<Once>,
    /// Whether the Sonora account is told of plays and favorites. See [`Self::share`].
    shares: Arc<AtomicBool>,
}

impl Store {
    /// `covers` signs the covers the log keeps blank. The app tells it when an account signs out.
    pub fn new(database: Database, covers: Arc<Covers>) -> Self {
        Self {
            database,
            covers,
            stripped: Arc::default(),
            shares: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Whether the Sonora account is told of the plays and favorites of this device, for every clone
    /// of this store. A play made while it is not stays on this device for good. Plays and favorites
    /// that waited to be sent before go out once it is told again. Removals are always sent, and the
    /// plays of other devices always come in.
    pub fn share(&self, on: bool) {
        self.shares.store(on, Ordering::SeqCst);
    }

    fn shares(&self) -> bool {
        self.shares.load(Ordering::SeqCst)
    }

    fn open(&self) -> Result<Connection> {
        let mut connection = self
            .database
            .open()
            .context("cannot open listening history")?;
        self.stripped.call_once(|| {
            if let Err(error) = strip(&mut connection) {
                log::warn!("history: cannot take the sign-ins out of old covers: {error:#}");
            }
        });
        Ok(connection)
    }

    /// Writes down a play made here, `played_at` in milliseconds, and trims the log.
    pub fn save(&self, scope: &str, provider: &str, track: &Track, played_at: i64) -> Result<()> {
        let connection = self.open()?;
        if self.insert(&connection, scope, provider, track, played_at)?
            && let Some(id) = &track.id
        {
            let id = id.to_string();
            // a play that began on another device and goes on here
            let taken_over = connection
                .execute(
                    "DELETE FROM plays
                     WHERE scope = ? AND provider = ? AND track_id = ? AND played_at = ?",
                    params![ELSEWHERE, provider, id, played_at],
                )
                .context("cannot take over a play")?;
            // the account knows that one already
            if taken_over == 0 && !self.shares() {
                withhold(&connection, provider, &id, played_at)?;
            }
            note(&connection, Change::Played, provider, &id, played_at)?;
        }
        self.prune(scope)
    }

    /// Writes down how long a play made here was heard so far and whether that makes it a listen.
    pub fn heard(
        &self,
        provider: &str,
        id: &TrackId,
        played_at: i64,
        heard: Duration,
        counted: bool,
    ) -> Result<()> {
        let connection = self.open()?;
        let id = id.to_string();
        let heard = heard.as_millis().min(i64::MAX as u128) as i64;
        hear(&connection, provider, &id, played_at, Some(heard), counted)?;
        // the play was still going on when sharing was switched on
        if self.shares() {
            release(&connection, provider, &id, played_at)?;
        }
        note(&connection, Change::Played, provider, &id, played_at)
    }

    /// Whether the log follows a Sonora account.
    pub fn follows(&self) -> Result<bool> {
        following(&self.open()?)
    }

    /// The newest play of `provider` in the log whose cover cannot be signed, as after the account
    /// signed in anew. Asking the provider for that song and handing it to [`Self::learn`] signs
    /// the covers of its server again.
    pub fn unsigned(&self, scope: &str, provider: &str) -> Result<Option<TrackId>> {
        let newest: Option<(String, String)> = self
            .open()?
            .query_row(
                "SELECT track_id, cover FROM plays
                 WHERE scope = ? AND provider = ? AND cover IS NOT NULL
                 ORDER BY played_at DESC
                 LIMIT 1",
                params![scope, provider],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .context("cannot read the newest cover")?;
        Ok(newest
            .filter(|(_, cover)| self.covers.signed(provider, cover).is_none())
            .map(|(id, _)| TrackId::from(id)))
    }

    /// Takes what signs the covers of `provider` from a track it just answered with.
    pub fn learn(&self, provider: &str, track: &Track) {
        if let Some(cover) = track.cover.as_deref() {
            self.covers.bare(provider, cover);
        }
    }

    /// Writes the plays a provider reported with their times into the log, so they outlive the
    /// provider's own history, and returns the ones it did not hold yet. A play the log holds
    /// within [`SAME_PLAY_MS`], such as the provider's copy of one made here, a play removed from
    /// the history and one from before it was cleared stay out.
    fn keep(&self, scope: &str, provider: &str, plays: &[Track]) -> Result<Vec<Track>> {
        let mut connection = self.open()?;
        // It reads before it writes, so it takes the write lock up front rather than find its
        // snapshot stale once a removal or a clear lands in between.
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("cannot start keeping plays")?;
        let cleared: i64 = transaction
            .query_row(
                "SELECT MAX(cleared_at) FROM play_horizons WHERE scope IN (?, ?)",
                params![scope, ELSEWHERE],
                |row| row.get::<_, Option<i64>>(0),
            )
            .context("cannot read when the history was cleared")?
            .unwrap_or(i64::MIN);
        let mut kept = Vec::new();
        for track in plays {
            let (Some(track_id), Some(at)) =
                (track.id.as_ref().map(TrackId::to_string), track.added_at)
            else {
                continue;
            };
            let played_at = at.saturating_mul(1_000);
            if played_at <= cleared || known(&transaction, scope, provider, &track_id, played_at)? {
                continue;
            }
            if self.insert(&transaction, scope, provider, track, played_at)? {
                // a provider remembers what was really listened to
                hear(&transaction, provider, &track_id, played_at, None, true)?;
                if !self.shares() {
                    withhold(&transaction, provider, &track_id, played_at)?;
                }
                note(&transaction, Change::Played, provider, &track_id, played_at)?;
                kept.push(track.clone());
            }
        }
        transaction.commit().context("cannot keep plays")?;
        if !kept.is_empty() {
            self.prune(scope)?;
        }
        Ok(kept)
    }

    /// Writes one play into the log, unless it holds that play already, and says whether it did. A
    /// play without a cover of its own takes the one the log has for that song.
    fn insert(
        &self,
        connection: &Connection,
        scope: &str,
        provider: &str,
        track: &Track,
        played_at: i64,
    ) -> Result<bool> {
        let Some(track_id) = track.id.as_ref().map(TrackId::to_string) else {
            return Ok(false);
        };
        let artist_refs = serde_json::to_string(&track.artist_refs)
            .context("cannot encode listening history artists")?;
        let cover = track
            .cover
            .as_deref()
            .map(|cover| self.covers.bare(provider, cover));
        let added = connection
            .prepare_cached(&format!(
                "INSERT OR IGNORE INTO plays (
                    scope, provider, track_id, played_at, name, playable, artists,
                    artist_refs, album, album_id, cover, duration_ms, explicit
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                    COALESCE(?11, {KNOWN_COVER}), ?12, ?13)"
            ))
            .and_then(|mut statement| {
                statement.execute(params![
                    scope,
                    provider,
                    track_id,
                    played_at,
                    track.name,
                    track.playable,
                    track.artists,
                    artist_refs,
                    track.album,
                    track.album_id.as_ref().map(ItemId::as_str),
                    cover,
                    track.duration.as_millis().min(i64::MAX as u128) as i64,
                    track.explicit,
                ])
            })
            .context("cannot save listening history")?;
        Ok(added > 0)
    }

    /// Trims the account's log, and its removed plays, to the newest [`LOCAL_LIMIT`].
    fn prune(&self, scope: &str) -> Result<()> {
        let connection = self.open()?;
        connection
            .execute(
                "DELETE FROM plays
                 WHERE scope = ?1
                   AND rowid NOT IN (
                       SELECT rowid FROM plays
                       WHERE scope = ?1
                       ORDER BY played_at DESC
                       LIMIT ?2
                   )",
                params![scope, LOCAL_LIMIT as i64],
            )
            .context("cannot trim listening history")?;
        connection
            .execute(
                "DELETE FROM forgotten_plays
                 WHERE scope = ?1
                   AND rowid NOT IN (
                       SELECT rowid FROM forgotten_plays
                       WHERE scope = ?1
                       ORDER BY played_at DESC
                       LIMIT ?2
                   )",
                params![scope, LOCAL_LIMIT as i64],
            )
            .context("cannot trim removed plays")?;
        unhear(&connection)
    }

    /// Runs one edit and says how it went.
    pub fn apply(&self, edit: Edit) -> Applied {
        match edit {
            Edit::Remove { scope, track } => {
                let rows = self.take(&scope, &track);
                Applied::Removed { scope, track, rows }
            }
            Edit::Restore(rows) => Applied::Restored(self.put(&rows)),
            Edit::Wipe(scope) => Applied::Wiped(self.wipe(&scope)),
        }
    }

    /// Deletes the plays of `track` in the second the list shows for it, and returns the rows
    /// it deleted. They are remembered as removed, so a provider still reporting them cannot
    /// bring them back. Following an account it deletes them wherever they were made, and finds one
    /// of another provider, which the list shows without an id, by its names.
    fn take(&self, scope: &str, track: &Track) -> Result<Vec<Row>> {
        if track.added_at.is_none() {
            return Ok(Vec::new());
        }
        self.drop_plays(
            scope,
            Meant {
                provider: None,
                track_id: track.id.as_ref().map(TrackId::to_string),
                names: (&track.name, &track.artists),
                at: track.added_at,
            },
        )
    }

    /// Deletes the plays of a song of `provider` made in the second `at`, or all of them without one,
    /// by the rules an [`Edit::Remove`] follows.
    pub fn remove(
        &self,
        scope: &str,
        provider: &str,
        track_id: &str,
        at: Option<i64>,
    ) -> Result<Vec<Row>> {
        self.drop_plays(
            scope,
            Meant {
                provider: Some(provider),
                track_id: Some(track_id.to_owned()),
                names: ("", ""),
                at,
            },
        )
    }

    fn drop_plays(&self, scope: &str, meant: Meant) -> Result<Vec<Row>> {
        const MEANT: &str =
            "(scope = ?1 OR ?2) AND (track_id = ?3 OR (?3 IS NULL AND name = ?4 AND artists = ?5))
             AND played_at >= ?6 AND played_at < ?7 AND (?8 IS NULL OR provider = ?8)";
        let from = meant.at.map_or(i64::MIN, |at| at.saturating_mul(1_000));
        let until = meant.at.map_or(i64::MAX, |_| from.saturating_add(1_000));
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start removing a play")?;
        let anywhere = following(&transaction)?;
        let window = params![
            scope,
            anywhere,
            meant.track_id,
            meant.names.0,
            meant.names.1,
            from,
            until,
            meant.provider
        ];
        let rows = {
            let mut query = transaction
                .prepare(&format!("SELECT {COLUMNS} FROM plays WHERE {MEANT}"))
                .context("cannot prepare a play read")?;
            query
                .query_map(window, |row| {
                    (0..COLUMN_COUNT)
                        .map(|column| row.get::<_, Value>(column))
                        .collect::<rusqlite::Result<Row>>()
                })
                .context("cannot read a play")?
                .collect::<rusqlite::Result<Vec<_>>>()
                .context("cannot decode a play")?
        };
        for row in &rows {
            note_row(&transaction, Change::Removed, row)?;
        }
        transaction
            .execute(
                &format!(
                    "INSERT OR IGNORE INTO forgotten_plays (scope, provider, track_id, played_at)
                     SELECT scope, provider, track_id, played_at FROM plays WHERE {MEANT}"
                ),
                window,
            )
            .context("cannot remember a removed play")?;
        transaction
            .execute(&format!("DELETE FROM plays WHERE {MEANT}"), window)
            .context("cannot remove a play")?;
        transaction.commit().context("cannot remove a play")?;
        Ok(rows)
    }

    /// Writes back rows that [`Self::take`] returned. A row already there is kept as it is.
    fn put(&self, rows: &[Row]) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start restoring plays")?;
        let insert = format!(
            "INSERT OR IGNORE INTO plays ({COLUMNS}) VALUES ({})",
            ["?"; COLUMN_COUNT].join(", ")
        );
        for row in rows {
            transaction
                .execute(&insert, params_from_iter(row))
                .context("cannot restore a play")?;
            transaction
                .execute(
                    "DELETE FROM forgotten_plays
                     WHERE scope = ? AND provider = ? AND track_id = ? AND played_at = ?",
                    params_from_iter(&row[..4]),
                )
                .context("cannot restore a play")?;
            // a play removed before the server ever heard of it has to be told as well
            note_row(&transaction, Change::Restored, row)?;
            note_row(&transaction, Change::Played, row)?;
        }
        transaction.commit().context("cannot restore plays")?;
        Ok(())
    }

    /// Deletes every play of the scope and notes when, so a provider still reporting older plays
    /// cannot bring them back. A log that follows an account has one history, so all of it goes.
    fn wipe(&self, scope: &str) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot start clearing listening history")?;
        let until = now();
        if following(&transaction)? {
            account::wipe(&transaction, until)?;
            note(&transaction, Change::Cleared, "", "", until)?;
        }
        transaction
            .execute("DELETE FROM plays WHERE scope = ?", params![scope])
            .context("cannot clear listening history")?;
        transaction
            .execute(
                "DELETE FROM forgotten_plays WHERE scope = ?",
                params![scope],
            )
            .context("cannot clear removed plays")?;
        transaction
            .execute(
                "INSERT INTO play_horizons (scope, cleared_at) VALUES (?1, ?2)
                 ON CONFLICT (scope) DO UPDATE SET cleared_at = excluded.cleared_at",
                params![scope, until],
            )
            .context("cannot note when the history was cleared")?;
        unhear(&transaction)?;
        transaction
            .commit()
            .context("cannot clear listening history")
    }

    /// The plays of the scope, newest first, each with the second it was played at in `added_at`. A
    /// log that follows an account answers with the plays of every scope. Only `provider`, the one
    /// signed in, can play its own, so a play of any other comes without an id and as unplayable.
    pub fn load(&self, scope: &str, provider: Option<&str>) -> Result<Vec<Track>> {
        let everywhere = self.follows()?;
        let foreign = |logged: &Logged| {
            let local = logged.track.id.as_ref().is_some_and(TrackId::is_local);
            everywhere && !local && Some(logged.provider.as_str()) != provider
        };
        let plays = self.plays(scope)?.into_iter();
        Ok(plays
            .map(|logged| match foreign(&logged) {
                true => Track {
                    id: None,
                    playable: false,
                    artist_refs: nameless(&logged.track.artist_refs),
                    album_id: None,
                    ..logged.track
                },
                false => logged.track,
            })
            .collect())
    }

    /// The plays [`Self::load`] answers with, each as its own provider knows it.
    pub fn plays(&self, scope: &str) -> Result<Vec<Logged>> {
        let connection = self.open()?;
        let everywhere = following(&connection)?;
        let mut query = connection
            .prepare(
                "SELECT track_id, played_at, name, playable, artists, artist_refs, album,
                        album_id, cover, duration_ms, explicit, provider
                 FROM plays
                 WHERE ?2 OR scope = ?1
                 ORDER BY played_at DESC, rowid DESC
                 LIMIT ?3",
            )
            .context("cannot prepare listening history read")?;
        let rows = query
            .query_map(params![scope, everywhere, LOCAL_LIMIT as i64], |row| {
                let refs = row.get_ref(5)?.as_str()?;
                let artist_refs: Arc<[ArtistRef]> = serde_json::from_str(refs).unwrap_or_default();
                let played_at: i64 = row.get(1)?;
                let duration: i64 = row.get(9)?;
                let cover: Option<String> = row.get(8)?;
                let provider: String = row.get(11)?;
                let track = Track {
                    id: Some(TrackId::from(row.get::<_, String>(0)?)),
                    name: row.get(2)?,
                    playable: row.get(3)?,
                    artists: row.get(4)?,
                    artist_refs,
                    album: row.get(6)?,
                    album_id: row.get::<_, Option<String>>(7)?.map(|id| ItemId::read(&id)),
                    cover: cover
                        .and_then(|cover| self.covers.signed(&provider, &cover))
                        .map(Arc::from),
                    duration: Duration::from_millis(duration.max(0) as u64),
                    added_at: Some(played_at / 1_000),
                    explicit: row.get(10)?,
                    ..Default::default()
                };
                Ok(Logged { provider, track })
            })
            .context("cannot read listening history")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("cannot decode listening history")
    }

    /// The covers of the last `count` albums played, newest first and each once, whichever account
    /// they were played on. A cover whose server's sign-in is gone is left out.
    pub fn covers(&self, count: usize) -> Result<Vec<String>> {
        let connection = self.open()?;
        let mut query = connection
            .prepare(
                "SELECT provider, album, cover FROM plays
                 WHERE cover IS NOT NULL AND cover != ''
                 ORDER BY played_at DESC, rowid DESC",
            )
            .context("cannot prepare the covers of the history")?;
        let mut rows = query.query([]).context("cannot read the covers")?;
        let mut seen = HashSet::new();
        let mut covers = Vec::with_capacity(count);
        while covers.len() < count {
            let Some(row) = rows.next().context("cannot read the covers")? else {
                break;
            };
            let (provider, album, cover): (String, String, String) =
                (row.get(0)?, row.get(1)?, row.get(2)?);
            let key = match album.is_empty() {
                true => cover.clone(),
                false => album.to_lowercase(),
            };
            if seen.contains(&key) {
                continue;
            }
            if let Some(cover) = self.covers.signed(&provider, &cover) {
                seen.insert(key);
                covers.push(cover);
            }
        }
        Ok(covers)
    }

    /// How often a song of `provider` was played and in which second last, on every device for a log
    /// that follows an account.
    pub fn plays_of(
        &self,
        scope: &str,
        provider: &str,
        track_id: &str,
    ) -> Result<(u32, Option<i64>)> {
        let connection = self.open()?;
        let everywhere = following(&connection)?;
        connection
            .query_row(
                "SELECT COUNT(*), MAX(played_at) / 1000 FROM plays
                 WHERE (scope = ?1 OR ?2) AND provider = ?3 AND track_id = ?4",
                params![scope, everywhere, provider, track_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .context("cannot count the plays of a song")
    }

    /// Hands everything kept under the scope `from` to `to`, as when an account turns out to have a
    /// profile of its own.
    pub fn claim(&self, from: &str, to: &str) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .context("cannot start handing plays over")?;
        let mut moved = 0;
        for table in ["plays", "forgotten_plays", "play_horizons"] {
            moved += transaction
                .execute(
                    &format!("UPDATE OR IGNORE {table} SET scope = ?2 WHERE scope = ?1"),
                    params![from, to],
                )
                .context("cannot hand plays over")?;
            // what stays behind is there under the new scope already
            transaction
                .execute(
                    &format!("DELETE FROM {table} WHERE scope = ?"),
                    params![from],
                )
                .context("cannot drop plays that were handed over")?;
        }
        transaction.commit().context("cannot hand plays over")?;
        match moved {
            0 => Ok(()),
            _ => self.prune(to),
        }
    }
}

/// A write to the play log. Edits run in batches, one batch at a time and in the order they
/// were made, so an undo never lands before the removal it reverses.
pub enum Edit {
    /// Deletes one play and keeps its rows so it can be put back.
    Remove {
        scope: String,
        track: Box<Track>,
    },
    Restore(Vec<Row>),
    Wipe(String),
}

/// How an [`Edit`] went.
pub enum Applied {
    Removed {
        scope: String,
        track: Box<Track>,
        rows: Result<Vec<Row>>,
    },
    Restored(Result<()>),
    Wiped(Result<()>),
}

/// Keeps the plays of a provider that dates them in the log, which the list reads, and takes
/// them out of `plays`. Returns the plays the log did not hold yet. A log that cannot be written
/// leaves `plays` whole, to be shown as the provider's.
pub fn remember(
    store: &Store,
    scope: &str,
    provider: Option<&str>,
    plays: &mut Plays,
) -> Vec<Track> {
    let Some(provider) = provider.filter(|_| plays.dated) else {
        return Vec::new();
    };
    match store.keep(scope, provider, &plays.tracks) {
        Ok(kept) => {
            plays.tracks.clear();
            kept
        }
        Err(error) => {
            log::warn!("history: cannot keep the provider's plays: {error:#}");
            Vec::new()
        }
    }
}

/// Blanks the sign-ins in the covers an earlier version stored whole. Nothing is learned from
/// them, since the account may have signed out or moved to another server since.
fn strip(connection: &mut Connection) -> Result<()> {
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("cannot start cleaning covers")?;
    let covers: Vec<String> = transaction
        .prepare("SELECT DISTINCT cover FROM plays WHERE cover IS NOT NULL")
        .and_then(|mut query| query.query_map([], |row| row.get(0))?.collect())
        .context("cannot read stored covers")?;
    for cover in covers {
        let bare = blank(&cover);
        if bare != cover {
            transaction
                .execute(
                    "UPDATE plays SET cover = ? WHERE cover = ?",
                    params![bare, cover],
                )
                .context("cannot clean a cover")?;
        }
    }
    transaction.commit().context("cannot clean covers")
}

/// Credits without the pages they lead to, which are another provider's.
fn nameless(artists: &[ArtistRef]) -> Arc<[ArtistRef]> {
    artists
        .iter()
        .map(|artist| ArtistRef {
            name: artist.name.clone(),
            ..ArtistRef::default()
        })
        .collect()
}

/// Notes a change of a whole row for the account.
fn note_row(connection: &Connection, change: Change, row: &Row) -> Result<()> {
    match &row[..] {
        [
            _,
            Value::Text(provider),
            Value::Text(track_id),
            Value::Integer(played_at),
            ..,
        ] => note(connection, change, provider, track_id, *played_at),
        _ => Ok(()),
    }
}

/// Whether the log holds a play of the track within [`SAME_PLAY_MS`] of `played_at`, or held
/// one there that was removed. A play made on another device counts, since the provider tells of it
/// here as well.
fn known(
    connection: &Connection,
    scope: &str,
    provider: &str,
    track_id: &str,
    played_at: i64,
) -> Result<bool> {
    let near = params![
        scope,
        provider,
        track_id,
        played_at.saturating_sub(SAME_PLAY_MS),
        played_at.saturating_add(SAME_PLAY_MS),
        ELSEWHERE,
    ];
    connection
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM plays
                 WHERE scope IN (?1, ?6) AND provider = ?2 AND track_id = ?3
                   AND played_at BETWEEN ?4 AND ?5
             ) OR EXISTS (
                 SELECT 1 FROM forgotten_plays
                 WHERE scope IN (?1, ?6) AND provider = ?2 AND track_id = ?3
                   AND played_at BETWEEN ?4 AND ?5
             )",
        )
        .and_then(|mut statement| statement.query_row(near, |row| row.get(0)))
        .context("cannot look for a play in the history")
}

/// Now, in milliseconds since the epoch, the way the log dates plays.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIGNED: &str = "https://a.example/rest/getCoverArt?u=ada&t=tok&s=salt&id=1";
    const SCOPE: &str = "subsonic:ada";

    fn song() -> Track {
        Track {
            id: Some(TrackId::Provider("song".into())),
            name: "Song".into(),
            cover: Some(SIGNED.into()),
            ..Default::default()
        }
    }

    fn stored(store: &Store) -> String {
        store
            .open()
            .unwrap()
            .query_row("SELECT cover FROM plays", [], |row| row.get(0))
            .unwrap()
    }

    fn shown(store: &Store) -> Option<Arc<str>> {
        store.load(SCOPE, Some("subsonic")).unwrap().remove(0).cover
    }

    #[test]
    fn a_cover_is_stored_without_its_sign_in_and_shown_with_it() {
        let folder = tempfile::tempdir().unwrap();
        let database = Database::at(folder.path().join("state.sqlite"));
        let covers = Arc::new(Covers::in_memory());
        let store = Store::new(database, covers.clone());

        store.save(SCOPE, "subsonic", &song(), 1_000).unwrap();
        assert_eq!(stored(&store), blank(SIGNED));
        assert_eq!(shown(&store).as_deref(), Some(SIGNED));
        assert_eq!(store.unsigned(SCOPE, "subsonic").unwrap(), None);

        covers.forget("subsonic");
        covers.open("subsonic");
        assert_eq!(shown(&store), None);
        let lost = store.unsigned(SCOPE, "subsonic").unwrap();
        assert_eq!(lost, song().id);
        store.learn("subsonic", &song());
        assert_eq!(shown(&store).as_deref(), Some(SIGNED));
    }

    #[test]
    fn a_play_without_a_cover_takes_the_one_the_log_knows() {
        let folder = tempfile::tempdir().unwrap();
        let database = Database::at(folder.path().join("state.sqlite"));
        let store = Store::new(database, Arc::new(Covers::in_memory()));
        let bare = Track {
            cover: None,
            ..song()
        };
        let covers = || {
            let connection = store.open().unwrap();
            let mut query = connection
                .prepare("SELECT cover FROM plays ORDER BY played_at")
                .unwrap();
            let rows = query.query_map([], |row| row.get(0)).unwrap();
            rows.collect::<rusqlite::Result<Vec<Option<String>>>>()
                .unwrap()
        };
        for (track, at) in [(&bare, 1), (&song(), 2), (&bare, 3)] {
            store
                .save(SCOPE, "subsonic", track, at * 10_000_000)
                .unwrap();
        }
        let known = Some(blank(SIGNED));
        assert_eq!(covers(), [None, known.clone(), known]);
    }

    #[test]
    fn covers_stored_whole_lose_their_sign_in_on_the_next_launch() {
        let folder = tempfile::tempdir().unwrap();
        let database = Database::at(folder.path().join("state.sqlite"));
        let before = Store::new(database.clone(), Arc::new(Covers::in_memory()));
        before.save(SCOPE, "subsonic", &song(), 1_000).unwrap();
        before
            .open()
            .unwrap()
            .execute("UPDATE plays SET cover = ?", params![SIGNED])
            .unwrap();

        let store = Store::new(database, Arc::new(Covers::in_memory()));
        assert_eq!(stored(&store), blank(SIGNED));
        assert_eq!(shown(&store), None);
    }

    #[test]
    fn covers_come_once_per_album_from_every_account() {
        let folder = tempfile::tempdir().unwrap();
        let database = Database::at(folder.path().join("state.sqlite"));
        let store = Store::new(database, Arc::new(Covers::in_memory()));
        let played = |id: &str, album: &str, cover: Option<&str>| Track {
            id: Some(TrackId::Provider(id.into())),
            album: album.into(),
            cover: cover.map(Into::into),
            ..Default::default()
        };
        let plays = [
            ("tidal", played("a", "Syro", Some("https://a.example/1"))),
            (
                "spotify",
                played("b", "Blonde", Some("https://b.example/2")),
            ),
            ("spotify", played("c", "syro", Some("https://b.example/3"))),
            ("spotify", played("d", "Untitled", None)),
            ("tidal", played("e", "Damn", Some("https://a.example/4"))),
        ];
        for (at, (provider, track)) in plays.iter().enumerate() {
            let at = (at as i64 + 1) * 1_000_000;
            store.save(provider, provider, track, at).unwrap();
        }

        let all = [
            "https://a.example/4",
            "https://b.example/3",
            "https://b.example/2",
        ];
        assert_eq!(store.covers(9).unwrap(), all);
        assert_eq!(store.covers(2).unwrap(), all[..2]);
    }

    mod following_an_account {
        use wire::{History, PlayKey, Synced};

        use super::*;

        const HOUR: i64 = 60 * 60 * 1_000;

        /// A log of its own, as each device has one.
        fn device() -> (tempfile::TempDir, Store) {
            let folder = tempfile::tempdir().unwrap();
            let database = Database::at(folder.path().join("state.sqlite"));
            let store = Store::new(database, Arc::new(Covers::in_memory()));
            (folder, store)
        }

        fn track(id: &str) -> Track {
            Track {
                id: Some(TrackId::from(id)),
                name: format!("Song {id}"),
                playable: true,
                artists: "Ada, Bob".into(),
                duration: Duration::from_secs(200),
                ..Default::default()
            }
        }

        /// Hands what waits in the log to a server that takes it and answers with `history`.
        fn exchange(store: &Store, history: History) -> (History, bool) {
            let sent = store.outgoing().unwrap().unwrap();
            let answer = Synced {
                seq: 7,
                more: false,
                history,
            };
            let changed = store.take_in(&sent, &answer).unwrap();
            assert_eq!(store.outgoing().unwrap().unwrap().asked.since, 7);
            (sent.asked.history, changed)
        }

        fn names(store: &Store, provider: Option<&str>) -> Vec<(String, bool)> {
            store
                .load("spotify:ada", provider)
                .unwrap()
                .into_iter()
                .map(|track| (track.name.to_string(), track.id.is_some()))
                .collect()
        }

        #[test]
        fn the_plays_of_every_provider_go_to_the_account_and_name_none_of_its_accounts() {
            let (_folder, store) = device();
            store
                .save("spotify:ada", "spotify", &track("1"), HOUR)
                .unwrap();
            store
                .save("tidal:77", "tidal", &track("2"), HOUR + 30_000)
                .unwrap();
            let mut file = track("local:/home/ada/Song.flac");
            file.name = "File".into();
            store.save("spotify:ada", "local", &file, 2 * HOUR).unwrap();
            assert!(store.outgoing().unwrap().is_none());

            store.join().unwrap();
            let (told, changed) = exchange(&store, History::default());
            assert!(!changed);
            // the first was left after half a minute, and the last may still be playing
            let heard: Vec<_> = told
                .plays
                .iter()
                .map(|play| (play.song.provider.as_str(), play.heard_ms, play.counted))
                .collect();
            assert_eq!(
                heard,
                [
                    ("spotify", Some(30_000), false),
                    ("tidal", Some(200_000), true),
                    ("local", None, false),
                ]
            );
            let whole = serde_json::to_string(&told).unwrap();
            assert!(!whole.contains("tidal:77") && !whole.contains("/home/ada"));
            assert!(store.outgoing().unwrap().unwrap().asked.history.is_empty());
        }

        #[test]
        fn a_play_of_another_device_shows_up_and_only_its_own_provider_plays_it() {
            let (_phone_folder, phone) = device();
            phone.join().unwrap();
            phone.save("tidal:ada", "tidal", &track("5"), HOUR).unwrap();
            let id = TrackId::from("5");
            phone
                .heard("tidal", &id, HOUR, Duration::from_secs(150), true)
                .unwrap();
            let (told, _) = exchange(&phone, History::default());
            assert_eq!(
                (told.plays[0].heard_ms, told.plays[0].counted),
                (Some(150_000), true)
            );

            let (_folder, desk) = device();
            desk.join().unwrap();
            assert!(exchange(&desk, told.clone()).1);
            assert_eq!(names(&desk, Some("tidal")), [("Song 5".into(), true)]);
            assert_eq!(names(&desk, Some("spotify")), [("Song 5".into(), false)]);
            assert_eq!(names(&desk, None), [("Song 5".into(), false)]);
            // told again, it is not new
            assert!(!exchange(&desk, told).1);

            // the provider tells the desk of the same play, a little later
            let mut again = track("5");
            again.added_at = Some(HOUR / 1_000 + 60);
            assert!(
                desk.keep("tidal:ada", "tidal", &[again])
                    .unwrap()
                    .is_empty()
            );

            desk.leave().unwrap();
            assert!(names(&desk, Some("tidal")).is_empty());
            assert!(desk.outgoing().unwrap().is_none());
        }

        #[test]
        fn a_play_of_another_device_names_nothing_on_this_one() {
            use wire::{Play, Song};

            let (_folder, store) = device();
            store.join().unwrap();
            let play = |id: &str, cover: &str, at: i64| Play {
                at,
                song: Song {
                    provider: "local".into(),
                    track: id.into(),
                    name: id.into(),
                    cover: Some(cover.into()),
                    duration_ms: u64::MAX,
                    ..Song::default()
                },
                ..Play::default()
            };
            let told = History {
                plays: vec![
                    play("local:/home/ada/Song.flac", "https://a.example/1", HOUR),
                    play("station:http://192.168.0.1/", "https://a.example/1", HOUR),
                    play("1", "file:///dev/zero", HOUR),
                    play("2", "https://a.example/1", 2 * HOUR),
                ],
                ..History::default()
            };
            assert!(exchange(&store, told).1);
            let shown = store.load("spotify:ada", Some("local")).unwrap();
            let shown: Vec<_> = shown
                .iter()
                .map(|track| (&*track.name, track.cover.as_deref(), track.duration))
                .collect();
            let long = music::LONGEST_TRACK;
            assert_eq!(
                shown,
                [("2", Some("https://a.example/1"), long), ("1", None, long)]
            );
        }

        #[test]
        fn a_play_of_another_device_has_names_that_can_be_drawn() {
            use wire::{Artist, Play, Song};

            let (_folder, store) = device();
            store.join().unwrap();
            let long = "a\u{301}".repeat(100_000);
            let told = Play {
                at: HOUR,
                song: Song {
                    provider: "tidal".into(),
                    track: "1".into(),
                    name: long.clone(),
                    album: long.clone(),
                    artists: vec![Artist {
                        name: long,
                        ..Artist::default()
                    }],
                    ..Song::default()
                },
                ..Play::default()
            };
            let told = History {
                plays: vec![told],
                ..History::default()
            };
            assert!(exchange(&store, told).1);
            let shown = store.load("spotify:ada", Some("tidal")).unwrap();
            let [play] = &shown[..] else {
                panic!("the play is missing");
            };
            for name in [&*play.name, &*play.artists, &*play.album] {
                assert!(name.len() <= 1024 && name.starts_with('a'));
            }
        }

        #[test]
        fn an_answer_of_the_last_account_stays_out_of_the_next_ones_log() {
            let (_phone_folder, phone) = device();
            phone.join().unwrap();
            phone.save("tidal:ada", "tidal", &track("5"), HOUR).unwrap();
            let (history, _) = exchange(&phone, History::default());
            let answer = Synced {
                seq: 9,
                more: false,
                history,
            };

            let (_folder, desk) = device();
            desk.join().unwrap();
            let sent = desk.outgoing().unwrap().unwrap();
            desk.leave().unwrap();
            assert!(!desk.take_in(&sent, &answer).unwrap());
            desk.join().unwrap();
            assert!(!desk.take_in(&sent, &answer).unwrap());
            assert!(names(&desk, None).is_empty());
            let next = desk.outgoing().unwrap().unwrap();
            assert_eq!(next.asked.since, 0);
            assert_ne!(next.visit, sent.visit);
            assert!(desk.take_in(&next, &answer).unwrap());
        }

        #[test]
        fn how_long_a_play_was_heard_goes_with_it() {
            let (_folder, store) = device();
            let heard = || -> i64 {
                let connection = store.open().unwrap();
                connection
                    .query_row("SELECT COUNT(*) FROM heard_plays", [], |row| row.get(0))
                    .unwrap()
            };
            let listen = |id: &str, at: i64| {
                store.save("tidal:ada", "tidal", &track(id), at).unwrap();
                let long = Duration::from_secs(150);
                store
                    .heard("tidal", &TrackId::from(id), at, long, true)
                    .unwrap();
            };
            store.join().unwrap();
            listen("1", HOUR);
            let (told, _) = exchange(&store, History::default());
            let mut other = told.plays[0].clone();
            other.song.track = "2".into();
            other.at = 2 * HOUR;
            let there = History {
                plays: vec![other],
                ..History::default()
            };
            assert!(exchange(&store, there).1);
            assert_eq!(heard(), 2);
            store.leave().unwrap();
            assert_eq!(heard(), 1);

            // a removed play may be put back, and then tells as much as before
            store.remove("tidal:ada", "tidal", "1", None).unwrap();
            listen("3", 3 * HOUR);
            listen("4", 4 * HOUR);
            assert_eq!(heard(), 3);
            store.wipe("tidal:ada").unwrap();
            assert_eq!(heard(), 0);
        }

        #[test]
        fn removals_travel_and_an_edit_made_meanwhile_wins() {
            let (_folder, store) = device();
            store
                .save("spotify:ada", "spotify", &track("1"), HOUR)
                .unwrap();
            store
                .save("tidal:ada", "tidal", &track("2"), 2 * HOUR)
                .unwrap();
            store.join().unwrap();
            exchange(&store, History::default());

            // one of another provider has no id in the list and goes all the same
            let shown = store.load("spotify:ada", Some("spotify")).unwrap();
            let rows = store.take("spotify:ada", &shown[0]).unwrap();
            assert_eq!(rows.len(), 1);
            let sent = store.outgoing().unwrap().unwrap();
            assert_eq!(sent.asked.history.removed.len(), 1);

            // put back while the server answers that it is gone
            store.put(&rows).unwrap();
            let key = PlayKey {
                provider: "tidal".into(),
                track: "2".into(),
                at: 2 * HOUR,
            };
            let gone = Synced {
                seq: 9,
                more: false,
                history: History {
                    removed: vec![key.clone()],
                    ..History::default()
                },
            };
            assert!(!store.take_in(&sent, &gone).unwrap());
            assert_eq!(names(&store, None).len(), 2);
            let (told, _) = exchange(&store, History::default());
            assert_eq!((told.restored, told.plays.len()), (vec![key.clone()], 1));

            // removed on another device and put back there, it is still one made here
            let gone = History {
                removed: vec![key.clone()],
                ..History::default()
            };
            assert!(exchange(&store, gone).1);
            let back = History {
                plays: told.plays,
                ..History::default()
            };
            assert!(exchange(&store, back).1);
            let connection = store.open().unwrap();
            let scope: String = connection
                .query_row("SELECT scope FROM plays WHERE track_id = '2'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(scope, "tidal:ada");

            // removed on another device, and cleared there
            let removal = History {
                removed: vec![key],
                ..History::default()
            };
            assert!(exchange(&store, removal).1);
            assert_eq!(names(&store, None).len(), 1);
            let clear = History {
                cleared: Some(3 * HOUR),
                ..History::default()
            };
            assert!(exchange(&store, clear).1);
            let mut old = track("9");
            old.added_at = Some(HOUR / 1_000);
            assert!(
                store
                    .keep("spotify:ada", "spotify", &[old])
                    .unwrap()
                    .is_empty()
            );
            assert!(names(&store, None).is_empty());
        }

        #[test]
        fn a_play_of_a_file_on_repeat_that_is_put_back_elsewhere_comes_back() {
            let (_folder, store) = device();
            let file = track("local:/home/ada/Song.flac");
            store.join().unwrap();
            for at in [HOUR, HOUR + 200_000] {
                store.save("local:ada", "local", &file, at).unwrap();
            }
            let (told, _) = exchange(&store, History::default());
            assert_eq!(told.plays.len(), 2);

            let gone = History {
                removed: vec![told.plays[1].key()],
                ..History::default()
            };
            assert!(exchange(&store, gone).1);
            assert_eq!(names(&store, None).len(), 1);
            let back = || History {
                plays: told.plays.clone(),
                ..History::default()
            };
            assert!(exchange(&store, back()).1);
            assert!(!exchange(&store, back()).1);
            let connection = store.open().unwrap();
            let here: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM plays
                     WHERE scope = 'local:ada' AND track_id = 'local:/home/ada/Song.flac'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(here, 2);
        }

        #[test]
        fn plays_made_while_sharing_is_off_never_reach_the_account() {
            let (_folder, store) = device();
            let play = |id: &str, at: i64| {
                store.save("tidal:ada", "tidal", &track(id), at).unwrap();
            };
            let hear = |id: &str, at: i64| {
                let long = Duration::from_secs(150);
                store
                    .heard("tidal", &TrackId::from(id), at, long, true)
                    .unwrap();
            };
            let told = |history: &History| -> Vec<String> {
                let plays = history.plays.iter();
                plays.map(|play| play.song.track.clone()).collect()
            };
            store.join().unwrap();
            play("waiting", HOUR);
            store.share(false);
            play("off", 2 * HOUR);
            hear("off", 2 * HOUR);
            play("removed", 3 * HOUR);
            store.remove("tidal:ada", "tidal", "removed", None).unwrap();

            // what other devices played comes in all the same
            let (_phone_folder, phone) = device();
            phone.join().unwrap();
            phone
                .save("tidal:ada", "tidal", &track("elsewhere"), 4 * HOUR)
                .unwrap();
            let (there, _) = exchange(&phone, History::default());
            let (sent, changed) = exchange(&store, there);
            assert!(sent.is_empty() && changed);

            // a play the account knows was heard for longer and is then removed on another device
            let (_folder, known) = device();
            known.join().unwrap();
            known
                .save("tidal:ada", "tidal", &track("known"), HOUR)
                .unwrap();
            let (sent, _) = exchange(&known, History::default());
            let long = Duration::from_secs(150);
            known
                .heard("tidal", &TrackId::from("known"), HOUR, long, true)
                .unwrap();
            known.share(false);
            let removal = History {
                removed: vec![sent.plays[0].key()],
                ..History::default()
            };
            assert!(exchange(&known, removal).1 && names(&known, None).is_empty());

            play("going on", 5 * HOUR);
            store.share(true);
            hear("going on", 5 * HOUR);
            play("on", 6 * HOUR);
            let (sent, _) = exchange(&store, History::default());
            assert_eq!(told(&sent), ["waiting", "going on", "on"]);

            // another sign-in hands over the log without them, nor what was played signed out
            store.leave().unwrap();
            store.share(false);
            play("signed out", 7 * HOUR);
            store.share(true);
            store.join().unwrap();
            let (sent, _) = exchange(&store, History::default());
            assert_eq!(told(&sent), ["waiting", "going on", "on"]);
            let rows = store.remove("tidal:ada", "tidal", "off", None).unwrap();
            store.put(&rows).unwrap();
            assert!(store.outgoing().unwrap().unwrap().asked.history.is_empty());
        }

        #[test]
        fn clearing_here_clears_what_every_provider_played() {
            let (_folder, store) = device();
            store
                .save("spotify:ada", "spotify", &track("1"), HOUR)
                .unwrap();
            store
                .save("tidal:ada", "tidal", &track("2"), 2 * HOUR)
                .unwrap();
            store.join().unwrap();
            store.wipe("spotify:ada").unwrap();
            assert!(names(&store, None).is_empty());
            let (told, _) = exchange(&store, History::default());
            assert!(told.cleared.is_some() && told.plays.is_empty());
        }
    }
}
