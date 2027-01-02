//! The history of a listener signed in to a Sonora account. The account belongs to the person and not
//! to any provider, so it holds the plays of every account they play from, and what they played on
//! other devices joins the log under a scope of its own. Every change made here is noted in
//! `account_changes` until the server has it.

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context as _, Result};
use music::cover::is_public;
use music::{ArtistRef, ItemId, Track, TrackId, picture};
use rusqlite::{Connection, OptionalExtension as _, Transaction, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};
use wire::{Artist, History, MOST_CHANGES, Play, PlayKey, SAME_PLAY_MS, Song, Sync, Synced};

use super::{KNOWN_COVER, LOCAL, Store, loves};

/// The scope of the plays made on other devices.
pub const ELSEWHERE: &str = "sonora";
/// The flag that holds how far the log has followed the account. It is there while the listener is
/// signed in.
const SINCE: &str = "account-since";
/// The flag that counts the sign-ins, so what one account answers never lands in the log of the next.
const VISIT: &str = "account-visit";

/// What the server has not been told yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    Played,
    Removed,
    Restored,
    Cleared,
}

impl Change {
    fn name(self) -> &'static str {
        match self {
            Self::Played => "played",
            Self::Removed => "removed",
            Self::Restored => "restored",
            Self::Cleared => "cleared",
        }
    }

    /// The change that takes this one back, which then need not be told any more.
    fn opposite(self) -> Option<Self> {
        match self {
            Self::Removed => Some(Self::Restored),
            Self::Restored => Some(Self::Removed),
            Self::Played | Self::Cleared => None,
        }
    }
}

/// What to ask the server next.
pub struct Outgoing {
    pub asked: Sync,
    /// The last note `asked` tells of.
    upto: i64,
    /// The sign-in it was read under. What is read under another one belongs to another account.
    pub visit: i64,
    /// Whether more notes wait behind it.
    pub more: bool,
    /// Whether `asked` tells of plays. The notes of plays stay where they are otherwise.
    plays: bool,
}

/// A play of the log, by its place in the table.
struct Held {
    row: i64,
    scope: String,
    track_id: String,
    played_at: i64,
}

impl Store {
    /// Makes the log follow an account from now on. Everything in it goes to the account, whichever
    /// provider it was played from, except for the plays made while [`Self::share`] was off.
    /// Everything the account holds comes in.
    pub fn join(&self) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = begin(&mut connection)?;
        measure(&transaction)?;
        transaction
            .execute(
                "INSERT INTO flags (key, value) VALUES (?, 0)
                 ON CONFLICT (key) DO UPDATE SET value = 0",
                [SINCE],
            )
            .context("cannot follow the account")?;
        transaction
            .execute(
                "INSERT INTO flags (key, value) VALUES (?, 1)
                 ON CONFLICT (key) DO UPDATE SET value = value + 1",
                [VISIT],
            )
            .context("cannot count the sign-in")?;
        transaction
            .execute("DELETE FROM account_changes", [])
            .and_then(|_| {
                transaction.execute(
                    "INSERT OR IGNORE INTO account_changes (kind, provider, track_id, played_at)
                     SELECT ?, provider, track_id, played_at FROM plays
                     WHERE (provider, track_id, played_at) NOT IN
                               (SELECT provider, track_id, played_at FROM unshared_plays)
                     ORDER BY played_at",
                    [Change::Played.name()],
                )
            })
            .context("cannot note the plays for the account")?;
        loves::forget(&transaction)?;
        transaction.commit().context("cannot follow the account")
    }

    /// Stops following the account and takes the plays of other devices out of the log. The ones made
    /// here stay.
    pub fn leave(&self) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = begin(&mut connection)?;
        transaction
            .execute("DELETE FROM flags WHERE key = ?", [SINCE])
            .and_then(|_| transaction.execute("DELETE FROM account_changes", []))
            .context("cannot stop following the account")?;
        loves::forget(&transaction)?;
        for table in ["plays", "forgotten_plays", "play_horizons"] {
            transaction
                .execute(&format!("DELETE FROM {table} WHERE scope = ?"), [ELSEWHERE])
                .context("cannot drop the plays of other devices")?;
        }
        unhear(&transaction)?;
        transaction
            .commit()
            .context("cannot stop following the account")
    }

    /// What to tell and ask the server next, or `None` when nobody is signed in.
    pub fn outgoing(&self) -> Result<Option<Outgoing>> {
        let mut connection = self.open()?;
        let transaction = connection
            .transaction()
            .context("cannot read what to tell the account")?;
        let Some(since) = since(&transaction)? else {
            return Ok(None);
        };
        let visit = flag(&transaction, VISIT)?.unwrap_or_default();
        let shares = self.shares();
        let notes: Vec<(i64, String, String, String, i64)> = transaction
            .prepare_cached(
                "SELECT id, kind, provider, track_id, played_at FROM account_changes
                 WHERE ?1 OR kind != ?2
                 ORDER BY id LIMIT ?3",
            )
            .and_then(|mut query| {
                let asked = params![shares, Change::Played.name(), MOST_CHANGES as i64];
                query
                    .query_map(asked, |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                        ))
                    })?
                    .collect()
            })
            .context("cannot read what to tell the account")?;

        let mut history = History::default();
        let mut upto = 0;
        let more = notes.len() == MOST_CHANGES;
        for (id, kind, provider, track_id, at) in notes {
            upto = id;
            if kind == Change::Played.name() {
                history
                    .plays
                    .extend(play(&transaction, &provider, &track_id, at)?);
                continue;
            }
            if kind == Change::Cleared.name() {
                history.cleared = history.cleared.max(Some(at));
                continue;
            }
            let key = PlayKey {
                track: told(&provider, &track_id),
                provider,
                at,
            };
            match kind == Change::Removed.name() {
                true => history.removed.push(key),
                false => history.restored.push(key),
            }
        }
        Ok(Some(Outgoing {
            asked: Sync {
                since: since as u64,
                history,
            },
            upto,
            visit,
            more,
            plays: shares,
        }))
    }

    /// Takes in the answer to `sent` and forgets what the server now knows. Returns whether the log
    /// changed. A play edited here while the answer was under way stays as it was edited.
    pub fn take_in(&self, sent: &Outgoing, answer: &Synced) -> Result<bool> {
        let mut connection = self.open()?;
        let transaction = begin(&mut connection)?;
        let visit = flag(&transaction, VISIT)?.unwrap_or_default();
        if since(&transaction)?.is_none() || visit != sent.visit {
            // signed out while the answer was under way, and maybe in to another account
            return Ok(false);
        }
        transaction
            .execute(
                "DELETE FROM account_changes WHERE id <= ?1 AND (?2 OR kind != ?3)",
                params![sent.upto, sent.plays, Change::Played.name()],
            )
            .context("cannot forget what the account was told")?;
        let edited = edited(&transaction, sent.plays)?;

        let History {
            cleared,
            removed,
            plays,
            ..
        } = &answer.history;
        let mut changed = false;
        if let Some(until) = cleared {
            changed |= wipe(&transaction, *until)?;
        }
        for key in removed.iter().filter(|key| !edited.contains(key)) {
            changed |= forget(&transaction, key)?;
        }
        for play in plays {
            let key = play.key();
            if !edited.contains(&key) {
                changed |= self.learn_play(&transaction, play, &key)?;
            }
        }
        transaction
            .execute(
                "UPDATE flags SET value = ? WHERE key = ?",
                params![answer.seq as i64, SINCE],
            )
            .context("cannot keep how far the account was read")?;
        transaction
            .commit()
            .context("cannot keep what the account holds")?;
        if changed {
            self.prune(ELSEWHERE)?;
        }
        Ok(changed)
    }

    /// Writes a play of another device into the log, unless the log has it. Returns whether it was
    /// new. One without a cover, which the server never holds for a song of the listener's own server,
    /// takes the cover the log has for that song. No device tells of a file or a station by its address,
    /// so a play that names one stays out. The names are cut to a length that can be drawn.
    fn learn_play(&self, transaction: &Transaction, play: &Play, key: &PlayKey) -> Result<bool> {
        if TrackId::from(play.song.track.as_str()).provider().is_none() {
            return Ok(false);
        }
        hear(
            transaction,
            &key.provider,
            &key.track,
            key.at,
            play.heard_ms.map(|heard| heard as i64),
            play.counted,
        )?;
        // a play made here that was removed and then put back elsewhere is still one made here
        let back = recall(transaction, key)?;
        // the same play as this device told of itself, or as the provider told both
        let known = held(transaction, key)?
            .into_iter()
            .any(|held| held.played_at == key.at || (back.is_none() && held.scope != ELSEWHERE));
        if known {
            return Ok(false);
        }
        let (scope, track_id) =
            back.unwrap_or_else(|| (ELSEWHERE.to_owned(), play.song.track.clone()));
        let song = &play.song;
        let artists: Vec<ArtistRef> = song
            .artists
            .iter()
            .map(|artist| ArtistRef {
                name: artist.name.clone(),
                id: artist.id.as_deref().map(ItemId::read),
                channel: artist.channel,
            })
            .collect();
        let names: Vec<&str> = song
            .artists
            .iter()
            .map(|artist| artist.name.as_str())
            .collect();
        let shown = Track {
            name: song.name.clone(),
            artists: names.join(", ").into(),
            artist_refs: artists.into(),
            album: song.album.as_str().into(),
            ..Track::default()
        }
        .fitted();
        transaction
            .prepare_cached(&format!(
                "INSERT OR IGNORE INTO plays (
                    scope, provider, track_id, played_at, name, playable, artists,
                    artist_refs, album, album_id, cover, duration_ms, explicit
                ) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, ?9,
                    COALESCE(?10, {KNOWN_COVER}), ?11, ?12)"
            ))
            .and_then(|mut query| {
                query.execute(params![
                    scope,
                    song.provider,
                    track_id,
                    play.at,
                    shown.name,
                    &*shown.artists,
                    serde_json::to_string(&shown.artist_refs[..]).unwrap_or_default(),
                    &*shown.album,
                    song.album_id,
                    song.cover.as_deref().filter(|cover| picture::is_web(cover)),
                    music::length(Duration::from_millis(song.duration_ms)).as_millis() as i64,
                    song.explicit,
                ])
            })
            .map(|added| added > 0)
            .context("cannot keep a play of another device")
    }
}

/// Notes a change for the server while the listener is signed in, and does nothing otherwise or for a
/// play the account is never told of.
pub(super) fn note(
    connection: &Connection,
    change: Change,
    provider: &str,
    track_id: &str,
    played_at: i64,
) -> Result<()> {
    if since(connection)?.is_none() || withheld(connection, provider, track_id, played_at)? {
        return Ok(());
    }
    let run = |sql: &str, change: Change| {
        connection.prepare_cached(sql).and_then(|mut query| {
            query.execute(params![change.name(), provider, track_id, played_at])
        })
    };
    if let Some(opposite) = change.opposite() {
        run(
            "DELETE FROM account_changes
             WHERE kind = ? AND provider = ? AND track_id = ? AND played_at = ?",
            opposite,
        )
        .context("cannot note a change for the account")?;
    }
    // a new number, so an answer under way does not take it for something the server knows
    run(
        "INSERT OR REPLACE INTO account_changes (kind, provider, track_id, played_at)
         VALUES (?, ?, ?, ?)",
        change,
    )
    .context("cannot note a change for the account")?;
    Ok(())
}

/// Keeps a play from the account for good, also from one signed in to later. Does nothing while nobody
/// is signed in.
pub(super) fn withhold(
    connection: &Connection,
    provider: &str,
    track_id: &str,
    played_at: i64,
) -> Result<()> {
    if since(connection)?.is_none() {
        return Ok(());
    }
    connection
        .prepare_cached(
            "INSERT OR IGNORE INTO unshared_plays (provider, track_id, played_at) VALUES (?, ?, ?)",
        )
        .and_then(|mut query| query.execute(params![provider, track_id, played_at]))
        .context("cannot keep a play from the account")?;
    Ok(())
}

/// Takes back [`withhold`].
pub(super) fn release(
    connection: &Connection,
    provider: &str,
    track_id: &str,
    played_at: i64,
) -> Result<()> {
    connection
        .prepare_cached(
            "DELETE FROM unshared_plays WHERE provider = ? AND track_id = ? AND played_at = ?",
        )
        .and_then(|mut query| query.execute(params![provider, track_id, played_at]))
        .context("cannot share a play with the account")?;
    Ok(())
}

fn withheld(
    connection: &Connection,
    provider: &str,
    track_id: &str,
    played_at: i64,
) -> Result<bool> {
    connection
        .prepare_cached(
            "SELECT 1 FROM unshared_plays WHERE provider = ? AND track_id = ? AND played_at = ?",
        )
        .and_then(|mut query| query.exists(params![provider, track_id, played_at]))
        .context("cannot read whether a play is kept from the account")
}

/// Whether the log follows an account.
pub(super) fn following(connection: &Connection) -> Result<bool> {
    Ok(since(connection)?.is_some())
}

fn since(connection: &Connection) -> Result<Option<i64>> {
    flag(connection, SINCE)
}

fn flag(connection: &Connection, key: &str) -> Result<Option<i64>> {
    connection
        .prepare_cached("SELECT value FROM flags WHERE key = ?")
        .and_then(|mut query| query.query_row([key], |row| row.get(0)).optional())
        .context("cannot read whether an account is followed")
}

pub(super) fn begin(connection: &mut Connection) -> Result<Transaction<'_>> {
    connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .context("cannot start a change to the listening history")
}

/// Writes down how long a play was heard. What is known of it only grows, since a play is measured
/// while it goes on and may be told of twice.
pub(super) fn hear(
    connection: &Connection,
    provider: &str,
    track_id: &str,
    played_at: i64,
    heard_ms: Option<i64>,
    counted: bool,
) -> Result<()> {
    connection
        .prepare_cached(
            "INSERT INTO heard_plays (provider, track_id, played_at, heard_ms, counted)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT DO UPDATE SET
                 heard_ms = NULLIF(MAX(COALESCE(heard_ms, -1), COALESCE(excluded.heard_ms, -1)), -1),
                 counted = counted OR excluded.counted",
        )
        .and_then(|mut query| {
            query.execute(params![provider, track_id, played_at, heard_ms, counted])
        })
        .context("cannot keep how long a play was heard")?;
    Ok(())
}

/// Forgets how long the plays were heard that are neither in the log nor among the removed ones, which
/// can be put back, and whether those were kept from the account.
pub(super) fn unhear(connection: &Connection) -> Result<()> {
    for table in ["heard_plays", "unshared_plays"] {
        connection
            .execute(
                &format!(
                    "DELETE FROM {table}
                     WHERE (provider, track_id, played_at) NOT IN
                               (SELECT provider, track_id, played_at FROM plays)
                       AND (provider, track_id, played_at) NOT IN
                               (SELECT provider, track_id, played_at FROM forgotten_plays)"
                ),
                [],
            )
            .context("cannot forget what is known of a play")?;
    }
    Ok(())
}

/// Works out how long the plays from before anyone measured were heard: until the next one began. A
/// play counts by the rule scrobbling follows, once half of it or four minutes were heard. The
/// newest play may still be going on, so it is left alone.
fn measure(connection: &Connection) -> Result<()> {
    connection
        .execute(
            "INSERT OR IGNORE INTO heard_plays (provider, track_id, played_at, heard_ms, counted)
             SELECT provider, track_id, played_at, heard, heard * 2 >= MIN(duration_ms, 480000)
             FROM (
                 SELECT provider, track_id, played_at, duration_ms, MAX(MIN(
                     duration_ms, LEAD(played_at) OVER (ORDER BY played_at) - played_at
                 ), 0) AS heard
                 FROM plays
             ) WHERE heard IS NOT NULL",
            [],
        )
        .context("cannot work out how long old plays were heard")?;
    Ok(())
}

/// A play of the log as the server is told of it, or `None` when it is gone by now.
fn play(connection: &Connection, provider: &str, track_id: &str, at: i64) -> Result<Option<Play>> {
    connection
        .prepare_cached(
            "SELECT p.name, p.artists, p.artist_refs, p.album, p.album_id, p.cover, p.duration_ms,
                    p.explicit, h.heard_ms, COALESCE(h.counted, 0)
             FROM plays p LEFT JOIN heard_plays h USING (provider, track_id, played_at)
             WHERE p.provider = ? AND p.track_id = ? AND p.played_at = ? LIMIT 1",
        )
        .and_then(|mut query| {
            query
                .query_row(params![provider, track_id, at], |row| {
                    let refs: Vec<ArtistRef> =
                        serde_json::from_str(row.get_ref(2)?.as_str()?).unwrap_or_default();
                    let artists = match refs.is_empty() {
                        true => vec![Artist {
                            name: row.get(1)?,
                            ..Artist::default()
                        }],
                        false => refs
                            .into_iter()
                            .map(|artist| Artist {
                                id: artist.id.map(|id| id.as_str().to_owned()),
                                name: artist.name,
                                channel: artist.channel,
                            })
                            .collect(),
                    };
                    let cover: Option<String> = row.get(5)?;
                    Ok(Play {
                        at,
                        song: Song {
                            provider: provider.to_owned(),
                            track: told(provider, track_id),
                            name: row.get(0)?,
                            artists,
                            album: row.get(3)?,
                            album_id: row.get(4)?,
                            cover: cover.filter(|cover| is_public(cover)),
                            duration_ms: row.get::<_, i64>(6)?.max(0) as u64,
                            explicit: row.get(7)?,
                            isrc: None,
                        },
                        heard_ms: row
                            .get::<_, Option<i64>>(8)?
                            .map(|heard| heard.max(0) as u64),
                        counted: row.get(9)?,
                    })
                })
                .optional()
        })
        .context("cannot read a play for the account")
}

/// What the server knows a song by. A file goes by a fingerprint of its path, which names the
/// listener's folders.
fn told(provider: &str, track_id: &str) -> String {
    match provider == LOCAL && TrackId::from(track_id).is_local() {
        true => Sha256::digest(track_id)
            .iter()
            .take(16)
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        false => track_id.to_owned(),
    }
}

/// The plays edited here that the server has not been told of yet. Without `plays`, the ones held back
/// as new are left out, so a removal made elsewhere still reaches them.
fn edited(connection: &Connection, plays: bool) -> Result<HashSet<PlayKey>> {
    connection
        .prepare_cached(
            "SELECT provider, track_id, played_at FROM account_changes WHERE ?1 OR kind != ?2",
        )
        .and_then(|mut query| {
            query
                .query_map(params![plays, Change::Played.name()], |row| {
                    let provider: String = row.get(0)?;
                    let track: String = row.get(1)?;
                    Ok(PlayKey {
                        track: told(&provider, &track),
                        provider,
                        at: row.get(2)?,
                    })
                })?
                .collect()
        })
        .context("cannot read what the account was not told")
}

/// The plays of the log that `key` may mean, the nearest in time first. A provider that tells every
/// device what the account played dates a play a little differently on each.
fn held(connection: &Connection, key: &PlayKey) -> Result<Vec<Held>> {
    // the path behind a file's fingerprint is only found by trying them
    let files = key.provider == LOCAL;
    let query = match files {
        true => {
            "SELECT rowid, scope, track_id, played_at FROM plays
             WHERE provider = ?1 AND ?2 IS NOT NULL AND played_at BETWEEN ?3 - ?4 AND ?3 + ?4
             ORDER BY ABS(played_at - ?3)"
        }
        false => {
            "SELECT rowid, scope, track_id, played_at FROM plays
             WHERE provider = ?1 AND track_id = ?2 AND played_at BETWEEN ?3 - ?4 AND ?3 + ?4
             ORDER BY ABS(played_at - ?3)"
        }
    };
    let mut found: Vec<Held> = connection
        .prepare_cached(query)
        .and_then(|mut query| {
            query
                .query_map(
                    params![key.provider, key.track, key.at, SAME_PLAY_MS],
                    |row| {
                        Ok(Held {
                            row: row.get(0)?,
                            scope: row.get(1)?,
                            track_id: row.get(2)?,
                            played_at: row.get(3)?,
                        })
                    },
                )?
                .collect()
        })
        .context("cannot look for a play")?;
    found.retain(|held| !files || told(LOCAL, &held.track_id) == key.track);
    Ok(found)
}

/// Takes back the removal of exactly the play `key` names. Returns the scope it was in and the id this
/// device knows its song by, which for a file is its path.
fn recall(transaction: &Transaction, key: &PlayKey) -> Result<Option<(String, String)>> {
    let gone: Vec<(i64, String, String)> = transaction
        .prepare_cached(
            "SELECT rowid, scope, track_id FROM forgotten_plays WHERE provider = ? AND played_at = ?",
        )
        .and_then(|mut query| {
            query
                .query_map(params![key.provider, key.at], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect()
        })
        .context("cannot look for a removal")?;
    let mut back = None;
    for (row, scope, track_id) in gone {
        if told(&key.provider, &track_id) == key.track {
            transaction
                .execute("DELETE FROM forgotten_plays WHERE rowid = ?", [row])
                .context("cannot take a removal back")?;
            back = Some((scope, track_id));
        }
    }
    Ok(back)
}

/// Removes a play that was removed on another device. Returns whether the log had it.
fn forget(transaction: &Transaction, key: &PlayKey) -> Result<bool> {
    let found = held(transaction, key)?;
    let Some(nearest) = found.first().map(|held| held.played_at) else {
        return Ok(false);
    };
    for held in found.iter().filter(|held| held.played_at == nearest) {
        transaction
            .prepare_cached(
                "INSERT OR IGNORE INTO forgotten_plays (scope, provider, track_id, played_at)
                 VALUES (?, ?, ?, ?)",
            )
            .and_then(|mut query| {
                query.execute(params![
                    held.scope,
                    key.provider,
                    held.track_id,
                    held.played_at
                ])
            })
            .and_then(|_| transaction.execute("DELETE FROM plays WHERE rowid = ?", [held.row]))
            .context("cannot remove a play")?;
    }
    Ok(true)
}

/// Clears the plays of every scope up to `until`, and notes it so no provider brings them back.
/// Returns whether there were any.
pub(super) fn wipe(connection: &Connection, until: i64) -> Result<bool> {
    let gone = connection
        .execute("DELETE FROM plays WHERE played_at <= ?", [until])
        .context("cannot clear listening history")?;
    connection
        .execute("DELETE FROM forgotten_plays WHERE played_at <= ?", [until])
        .and_then(|_| {
            connection.execute(
                "INSERT INTO play_horizons (scope, cleared_at) VALUES (?1, ?2)
                 ON CONFLICT (scope) DO UPDATE SET cleared_at = MAX(cleared_at, excluded.cleared_at)",
                params![ELSEWHERE, until],
            )
        })
        .context("cannot note when the history was cleared")?;
    Ok(gone > 0)
}
