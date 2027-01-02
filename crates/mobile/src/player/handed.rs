//! The player as the listener's devices pass it on: what they are told of the one here, and how one that
//! was handed over goes on here.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use account::connect as sonora;
use account::{MOST_NEXT, Now, Order as Asked, Song, Spot};
use anyhow::Context as _;
use logic::connect::{RemoteWindow, collection_of, load, resolve_queue, untold};
use logic::queue::Reach as Window;
use logic::station::Station;
use music::Track;
use music::connect::{
    Collection, QueuedTrack, RECENT_QUEUE_LIMIT, Snapshot, Start as Play, UPCOMING_QUEUE_LIMIT,
};
use tokio::time::timeout;

use super::*;
use crate::session::Signed;

/// How many upcoming songs another device is given that cannot read the rest from a collection.
const LOOSE_LIMIT: usize = 500;
/// How long an account may take to open before the songs of a queue are not read from it.
const OPEN_PATIENCE: Duration = Duration::from_secs(20);
/// How many songs of a restored queue are asked for their covers, since a song may have none on its server
/// and would be asked for at every launch.
const DRESSED: usize = 100;

/// What the app calls the list of the saved songs.
const SAVED: &str = "songs";

/// The player here as other devices go on with it. It leaves out what only plays here and the songs of any
/// other account than the current one's, since a queue that moves has one account.
#[derive(Clone)]
pub(super) struct Line {
    pub slug: String,
    pub state: Arc<Snapshot>,
    /// When the play under way began, as the history knows it.
    pub began: Option<i64>,
}

/// The line the Sonora account was told of last and what it was told with.
pub(super) struct Word {
    line: Line,
    revision: u64,
    status: Status,
    volume: Option<u8>,
    lyrics: Option<String>,
}

/// The player of another device, to go on here.
#[derive(Clone)]
pub(crate) struct Handed {
    /// The account here that plays it.
    pub slug: String,
    pub state: Arc<Snapshot>,
    /// The songs of it that are known, by the provider's id.
    pub songs: HashMap<String, Track>,
    /// When the play began there, as the history knows it.
    pub began: Option<i64>,
    /// Whether the phone has playback from here on. The song of a device that is gone only waits here, paused.
    pub takes: bool,
}

/// What a queue that was handed over lacked.
pub(crate) struct Filled {
    state: Arc<Snapshot>,
    /// The collection it plays from, or the queue itself without one, and where in it the current song is.
    tracks: Vec<Track>,
    index: usize,
    window: RemoteWindow,
    /// What the collection it plays from is called.
    name: Option<String>,
}

/// The rows of `order` as other devices are told of them, those of the account that `owned` tells by their uid.
/// Every list of songs and every place in an order counts these rows alone.
pub(super) fn rows(order: &Order<Origin>, owned: impl Fn(&str) -> bool) -> Option<Snapshot> {
    let told = |(track, row): &(&Track, QueuedTrack)| track.playable && owned(&row.uid);
    let own = owned(order.current_uid()?);
    let source = order.context_origin().and_then(Provenance::source);
    let station = order.station().map(|station| radio_of(station.source()));
    let context = match own {
        true => station
            .flatten()
            .or_else(|| source.as_ref().and_then(collection_of)),
        false => None,
    };
    let limit = match context {
        Some(_) => UPCOMING_QUEUE_LIMIT,
        None => LOOSE_LIMIT,
    };
    let past = order.past().filter(|track| track.provider_id().is_some());
    let mut previous: Vec<_> = past
        .zip(order.connect_previous())
        .filter(told)
        .map(|(_, row)| row)
        .collect();
    previous.drain(..previous.len().saturating_sub(RECENT_QUEUE_LIMIT));
    Some(Snapshot {
        track: Some(order.connect_current()?),
        previous,
        upcoming: ahead(order, &owned)
            .map(|(_, row)| row)
            .take(limit)
            .collect(),
        index: match context {
            Some(Collection::Album(_) | Collection::Playlist(_)) => order.place(),
            _ => None,
        },
        context,
        duration: order.current()?.duration,
        shuffle: Some(order.shuffle_mode()),
        repeat: Some(order.repeat()),
        autoplay: Some(order.autoplay()),
        ..Snapshot::default()
    })
}

/// The songs after the current one that other devices are told of, each with its index in `order`.
fn ahead<'a>(
    order: &'a Order<Origin>,
    owned: &'a impl Fn(&str) -> bool,
) -> impl Iterator<Item = (usize, QueuedTrack)> + 'a {
    let provided = |(_, track): &(usize, &Track)| track.provider_id().is_some();
    let songs = order.upcoming().enumerate().filter(provided);
    songs
        .zip(order.connect_upcoming())
        .filter(|((_, track), row)| track.playable && owned(&row.uid))
        .map(|((index, _), row)| (index, row))
}

/// The radio of `source` as a collection another device can go on with.
fn radio_of(source: &logic::origin::Origin) -> Option<Collection> {
    let id = source.id.to_string();
    match source.whence {
        logic::origin::Whence::Radio => Some(Collection::Radio(id)),
        logic::origin::Whence::CollectionRadio(seed) => Some(Collection::CollectionRadio(seed, id)),
        _ => None,
    }
}

impl Deck {
    /// Tells the Sonora account what plays or waits here once anything about it changed, and leaves it for the
    /// app to hand over.
    pub(super) fn tell_account(&mut self) {
        let Some(line) = self.line() else {
            if self.word.take().is_some() {
                self.note_line(None);
                (self.teller)(Now::Over);
            }
            return;
        };
        let volume = match self.remote() {
            // the device that plays has a volume of its own
            Some(_) => None,
            None => self.told_volume(),
        };
        let lyrics = self.told_lyrics();
        let known = self.word.as_ref().is_some_and(|word| {
            word.status == self.status
                && word.volume == volume
                // a pause told again would count as later than one on another device since
                && (word.lyrics == lyrics || !line.state.playing)
                && (&word.line.slug, word.line.began) == (&line.slug, line.began)
                && line.state.change(&word.line.state).is_none()
        });
        if known {
            return;
        }
        self.note_line(Some(line.clone()));
        let now = self.account_word(&line, volume, lyrics.clone());
        self.word = Some(Word {
            line,
            revision: self.order.revision(),
            status: self.status,
            volume,
            lyrics,
        });
        (self.teller)(now);
    }

    /// Publishes local Spotify playback state to Spotify Connect, or clears it when idle or on
    /// another service.
    pub(super) fn tell_connect(&mut self) {
        if self.remote().is_some() {
            return;
        }
        let Some(line) = self.line() else {
            self.accounts.publish_connect(None);
            return;
        };
        if !connect::turns_to_devices(&line.slug) {
            self.accounts.publish_connect(None);
            return;
        }
        let volume = self.told_volume().map_or(1., |v| f32::from(v) / 100.);
        let state = Arc::new(Snapshot {
            volume,
            ..(*line.state).clone()
        });
        self.accounts.publish_connect(Some(state));
    }

    /// Replaces upcoming tracks from a Spotify Connect queue update without restarting the song
    /// that plays now. The songs of it that are not pooled here yet are read from the account first.
    pub(super) fn set_connect_queue(&mut self, upcoming: Vec<QueuedTrack>, fetched: bool) {
        let Some(slug) = self.playing_slug() else {
            return;
        };
        let ids: Vec<String> = upcoming.iter().map(|row| row.id.clone()).collect();
        let known: HashMap<String, Track> = self
            .accounts
            .pooled(&slug, &ids)
            .into_iter()
            .filter_map(|track| Some((track.provider_id()?.to_owned(), track)))
            .collect();
        let mut seen: HashSet<&String> = HashSet::new();
        let missing: Vec<String> = ids
            .iter()
            .filter(|id| !known.contains_key(*id) && seen.insert(*id))
            .cloned()
            .collect();
        if !fetched && !missing.is_empty() {
            let (accounts, commands) = (self.accounts.clone(), self.commands.clone());
            tokio::spawn(async move {
                let fetched_tracks = caught(async {
                    let signed = timeout(OPEN_PATIENCE, accounts.arrived(&slug)).await??;
                    signed.api.tracks_by_id(&missing).await
                })
                .await;
                match fetched_tracks {
                    Ok(found) => {
                        accounts.remember(&slug, found.values().cloned().collect());
                    }
                    Err(error) => {
                        log::warn!("connect: cannot read upcoming queue tracks: {error:#}");
                    }
                }
                commands
                    .send(Command::SetConnectQueue {
                        upcoming,
                        fetched: true,
                    })
                    .ok();
            });
            return;
        }
        let mut skipped = 0usize;
        let next: Vec<(Track, QueuedTrack)> = upcoming
            .into_iter()
            .filter_map(|row| {
                let Some(mut track) = known.get(&row.id).cloned() else {
                    skipped += 1;
                    return None;
                };
                if let Some(who) = &row.added_by {
                    track.meta.edit(|meta| {
                        meta.added_by = Some(Arc::new(music::Contributor::unnamed(who)));
                    });
                }
                Some((track, row))
            })
            .collect();
        if skipped > 0 {
            log::warn!("connect: skipped {skipped} unpooled upcoming queue tracks");
        }
        let past: Vec<(Track, QueuedTrack)> = self
            .order
            .past()
            .cloned()
            .zip(self.order.connect_previous())
            .collect();
        let current = self.order.connect_current();
        self.order
            .replace_remote(past, current, next, Window::Handed);
        self.edited();
    }

    fn note_line(&self, line: Option<Line>) {
        let mut shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        shown.line = line;
    }

    fn told_volume(&self) -> Option<u8> {
        let shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        shown.volume
    }

    /// The source of the lyrics on show, unless they are of another song.
    fn told_lyrics(&self) -> Option<String> {
        let slug = self.playing_slug()?;
        let track = self.order.current()?.provider_id()?;
        let shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        let (of, id, source) = shown.lyrics.as_ref()?;
        (*of == slug && id == track).then(|| source.clone())
    }

    /// What plays or waits here, or nothing when no provider has it.
    fn line(&self) -> Option<Line> {
        let slug = self.playing_slug()?;
        self.order.current()?.provider_id()?;
        if self.status == Status::Idle {
            return None;
        }
        let same_queue =
            |word: &&Word| word.revision == self.order.revision() && word.line.slug == slug;
        let state = match self.word.as_ref().filter(same_queue) {
            Some(word) => (*word.line.state).clone(),
            None => rows(&self.order, |uid| self.owner(uid) == slug)?,
        };
        Some(Line {
            began: self.made.as_ref().map(|made| made.at),
            state: Arc::new(Snapshot {
                playing: matches!(self.status, Status::Playing | Status::Loading),
                position: self.now(),
                volume: 1.,
                shuffle: Some(self.order.shuffle_mode()),
                repeat: Some(self.order.repeat()),
                autoplay: Some(self.order.autoplay()),
                stamp: Some(SystemTime::now()),
                ..state
            }),
            slug,
        })
    }

    fn account_word(&self, line: &Line, volume: Option<u8>, lyrics: Option<String>) -> Now {
        let state = &line.state;
        let songs = self.order.upcoming().zip(self.order.upcoming_uids());
        let next = songs.filter(|(track, uid)| {
            track.playable && track.provider_id().is_some() && self.owner(uid) == line.slug
        });
        let login = self.accounts.login(&line.slug);
        let current = self.order.current();
        let playing = Box::new(account::Playing {
            song: current.map(|track| account::song(&line.slug, track)),
            position_ms: millis(state.position),
            next: next
                .take(MOST_NEXT)
                .map(|(track, _)| account::song(&line.slug, track))
                .collect(),
            began: line.began,
            paused: !state.playing,
            shuffle: self.order.shuffle(),
            repeat: sonora::repeat_there(self.order.repeat()),
            volume,
            details: login.and_then(|login| sonora::details(Some(login), lyrics, state)),
        });
        match state.playing {
            true => Now::Playing(playing),
            false => Now::Paused(playing),
        }
    }

    /// Goes on with the player of another device. The song of one that is gone takes the place of nothing that
    /// plays here.
    pub(super) fn receive(&mut self, handed: Handed) {
        if !handed.takes && (self.wants_play || self.listening.is_in()) {
            return;
        }
        let handed = self.completed(handed);
        let Handed {
            slug,
            state,
            songs,
            began,
            takes,
        } = &handed;
        let Some(row) = &state.track else { return };
        let Some(track) = songs.get(&row.id).cloned() else {
            return self.look_up(handed);
        };
        if !track.playable {
            return self.listener.problem(Problem::Unavailable);
        }
        let at = state.live_position();
        let playing = *takes && state.playing;
        let same_song = self.playing_slug().as_ref() == Some(slug) && self.current_id() == track.id;
        let same_play = same_song && self.made.as_ref().map(|made| made.at) == *began;
        if !(same_song && self.holds_more(state)) {
            self.lay_out(slug, state, songs);
        }
        if let Some(repeat) = state.repeat {
            self.set_repeat(repeat);
        }
        match (same_play && !self.unloaded, playing) {
            (true, true) => {
                self.seek(at);
                self.resume();
            }
            (true, false) => {
                self.pause();
                self.seek(at);
            }
            (false, true) => self.load_at(&track, at, Start::Chosen),
            (false, false) => {
                self.hold(&track);
                self.stand(at);
            }
        }
        if !same_play {
            self.noted = None;
            self.goes_on = track.id.clone().zip(*began);
        }
        self.fill_up(&handed);
    }

    /// `handed` with the songs around the ones it tells of, when this is the queue the phone has as well.
    fn completed(&self, mut handed: Handed) -> Handed {
        let owned = |track: &Track, row: &QueuedTrack| {
            track.playable && self.owner(&row.uid) == handed.slug
        };
        let (before, behind) = untold(&self.order, &handed.state, MOST_NEXT, owned);
        let songs = before.iter().chain(&behind);
        let songs = songs.map(|(track, row)| (row.id.clone(), track.clone()));
        handed.songs.extend(songs);
        let state = Arc::make_mut(&mut handed.state);
        let rows = |songs: Vec<(Track, QueuedTrack)>| songs.into_iter().map(|(_, row)| row);
        state.previous.splice(..0, rows(before));
        state.upcoming.extend(rows(behind));
        handed
    }

    /// Whether the queue here goes on with every song of `state`, which was told in part, and holds the ones
    /// after them as well.
    fn holds_more(&self, state: &Snapshot) -> bool {
        let Some(slug) = self.playing_slug() else {
            return false;
        };
        let owned = |uid: &str| self.owner(uid) == slug;
        let own = ahead(&self.order, &owned).map(|(_, row)| row.id);
        let told = state.upcoming.iter().map(|row| row.id.clone());
        state.upcoming.len() >= MOST_NEXT
            && state.shuffle == Some(self.order.shuffle_mode())
            && own.take(state.upcoming.len()).eq(told)
    }

    /// Replaces the queue with the one of `state`, in its order, as far as its songs are known.
    fn lay_out(&mut self, slug: &str, state: &Snapshot, songs: &HashMap<String, Track>) {
        let known = |rows: &[QueuedTrack]| -> Vec<(Track, QueuedTrack)> {
            let song = |row: &QueuedTrack| {
                let mut track = songs.get(&row.id)?.clone();
                if let Some(who) = &row.added_by {
                    track.meta.edit(|meta| {
                        meta.added_by = Some(Arc::new(music::Contributor::unnamed(who)));
                    });
                }
                Some((track, row.clone()))
            };
            rows.iter().filter_map(song).collect()
        };
        let (past, next) = (known(&state.previous), known(&state.upcoming));
        let current = state.track.as_ref().and_then(|row| {
            let mut track = songs.get(&row.id)?.clone();
            if let Some(who) = &row.added_by {
                track.meta.edit(|meta| {
                    meta.added_by = Some(Arc::new(music::Contributor::unnamed(who)));
                });
            }
            Some(track)
        });
        let current = current.as_ref();
        let index = past.len();
        let tracks = (past.iter().map(|(track, _)| track))
            .chain(current)
            .chain(next.iter().map(|(track, _)| track))
            .cloned()
            .collect();
        let context = state.context.as_ref();
        let origin = context.map(|context| called(context, state, current, None));
        if let Some(shuffle) = state.shuffle {
            self.order.set_shuffle_mode(shuffle);
        }
        self.queue_up(slug.to_owned(), tracks, index, origin);
        self.order
            .replace_remote(past, state.track.clone(), next, Window::Handed);
        self.tune_to(context);
    }

    /// Has a radio that came from another device go on once its songs run low.
    fn tune_to(&mut self, context: Option<&Collection>) {
        let source = match context {
            Some(Collection::Radio(id)) => {
                logic::origin::Origin::radio(&TrackId::Provider(id.clone()))
            }
            Some(Collection::CollectionRadio(seed, id)) => {
                logic::origin::Origin::collection_radio(*seed, ItemId::provider(id))
            }
            _ => return,
        };
        if let Some(origin) = self.order.context_origin().cloned() {
            self.order.follow(Station::opening(origin, source));
        }
    }

    /// Reads the song a queue was handed over with, which the other device did not tell of, and goes on with
    /// it unless the queue here changed by then.
    fn look_up(&mut self, handed: Handed) {
        self.reading += 1;
        let number = self.reading;
        let (accounts, commands) = (self.accounts.clone(), self.commands.clone());
        tokio::spawn(async move {
            let mut songs = handed.songs.clone();
            let ids: Vec<_> = handed
                .state
                .track
                .iter()
                .map(|row| row.id.clone())
                .collect();
            let read = caught(async {
                let signed = timeout(OPEN_PATIENCE, accounts.arrived(&handed.slug)).await??;
                Ok(resolve_queue(&*signed.api, &mut songs, ids).await)
            });
            let found = match read.await {
                Ok(found) => found.iter().all(Option::is_some),
                Err(error) => {
                    log::warn!("connect: cannot read what was handed over: {error:#}");
                    false
                }
            };
            let handed = found.then(|| Box::new(Handed { songs, ..handed }));
            commands.send(Command::Found(number, handed)).ok();
        });
    }

    /// Goes on with a queue once its song was read.
    pub(super) fn found(&mut self, number: u64, handed: Option<Box<Handed>>) {
        if number != self.reading {
            return;
        }
        match handed {
            Some(handed) => self.receive(*handed),
            None => self.listener.problem(Problem::Unavailable),
        }
    }

    /// Reads what the queue of `handed` lacks here: the covers, the songs that were not told and the rest of
    /// the collection it plays from.
    fn fill_up(&mut self, handed: &Handed) {
        self.reading += 1;
        let (state, mut songs) = (handed.state.clone(), handed.songs.clone());
        let whole =
            state.context.is_none() && state.tracks().all(|row| songs.contains_key(&row.id));
        let bare = bare(songs.values());
        if whole && bare.is_empty() {
            return;
        }
        let (number, slug) = (self.reading, handed.slug.clone());
        let (accounts, commands) = (self.accounts.clone(), self.commands.clone());
        tokio::spawn(async move {
            // the covers go first, since the queue that is read next is made of the same songs
            if !bare.is_empty()
                && let Some(dressed) = dress(&accounts, &slug, &bare).await
            {
                songs.extend(dressed.clone());
                commands.send(Command::Dressed(slug.clone(), dressed)).ok();
            }
            if whole {
                return;
            }
            let filled = caught(async {
                let signed = timeout(OPEN_PATIENCE, accounts.arrived(&slug)).await??;
                read(&signed, state, songs).await
            });
            match filled.await {
                Ok(filled) => {
                    let filled = Command::Filled(number, Box::new(filled));
                    commands.send(filled).ok();
                }
                Err(error) => {
                    log::warn!("connect: cannot read the queue that was handed over: {error:#}");
                }
            }
        });
    }

    /// Takes in what a queue that was handed over lacked, unless the queue was changed since. Playback may
    /// have moved on in it.
    pub(super) fn filled(&mut self, number: u64, filled: Filled) {
        let Filled {
            state,
            tracks,
            index,
            window: (past, current, next),
            name,
        } = filled;
        let playing = self.order.current().and_then(Track::provider_id);
        let mut rows = state.track.iter().chain(&state.upcoming);
        let steps = rows.position(|row| Some(row.id.as_str()) == playing);
        let Some(steps) = steps.filter(|_| number == self.reading) else {
            return;
        };
        let context = state.context.as_ref();
        let origin = context.map(|context| called(context, &state, tracks.get(index), name));
        self.order.start(tracks, index, origin);
        self.order
            .replace_remote(past, current, next, Window::Handed);
        for _ in 0..steps {
            self.order.advance();
        }
        self.tune_to(context);
        self.check_line();
    }

    /// What another device of the listener asks of the player here, in its own terms. An edit of the queue is
    /// made at once, without the notice that a listener who made it here gets.
    pub(super) fn asked(&mut self, order: Asked) -> Option<Command> {
        Some(match order {
            Asked::Resume => Command::Resume,
            Asked::Pause => Command::Pause,
            Asked::Next => Command::Next,
            Asked::Previous => Command::Previous,
            Asked::Seek { position_ms } => Command::Seek(Duration::from_millis(position_ms)),
            Asked::Shuffle { on } => Command::Shuffle(on),
            Asked::Repeat { repeat } => Command::Repeat(repeated(sonora::repeat_here(repeat))),
            Asked::Autoplay { on } => Command::Autoplay(on),
            Asked::Jump { place, track, uid } => {
                Command::Jump(self.occurrence(place, &track, uid)?)
            }
            Asked::Remove { place, track, uid } => {
                let uid = self.occurrence(place, &track, uid)?;
                let at = self.order.position(&uid)?;
                if matches!(at, QueuePosition::Upcoming(_)) {
                    self.order.remove(at);
                    self.edited();
                }
                return None;
            }
            Asked::Move {
                from,
                gap,
                track,
                uid,
            } => {
                let uid = self.occurrence(from, &track, uid)?;
                let QueuePosition::Upcoming(from) = self.order.position(&uid)? else {
                    return None;
                };
                Command::Move(from, self.gap(gap))
            }
            Asked::Clear => {
                self.order.clear_upcoming();
                self.edited();
                return None;
            }
            Asked::Queue { songs, spot, gap } => {
                let slug = self.accounts.slot_for(None, &songs.first()?.provider)?;
                Command::Place {
                    tracks: self.dressed(&slug, &songs),
                    slug,
                    origin: None,
                    placement: match (gap, spot) {
                        (Some(gap), _) => QueuePlacement::Gap(self.gap(gap)),
                        (None, Spot::Next) => QueuePlacement::Next,
                        (None, Spot::End) => QueuePlacement::End,
                        (None, Spot::Last) => QueuePlacement::Last,
                    },
                }
            }
            // a start comes with the account it is for, the app sets the volume of the phone, and a
            // session is asked for in terms of its own
            Asked::Start { .. } | Asked::Volume { .. } | Asked::Session { .. } | Asked::Unknown => {
                return None;
            }
        })
    }

    /// The tracks of `songs` the account `slug` plays. Their covers follow where no device was told them.
    fn dressed(&self, slug: &str, songs: &[Song]) -> Vec<Track> {
        let tracks = playable(&self.accounts, slug, songs);
        self.ask_covers(slug, bare(&tracks));
        tracks
    }

    /// Reads the covers the queue of the last launch lacks around its current song. It may have come from
    /// another device and been written down before they were here.
    pub(super) fn dress_queue(&self, slug: &str) {
        let own = entries(&self.order).filter(|(uid, _)| self.owner(uid) == slug);
        let mut bare = bare(own.map(|(_, track)| track));
        bare.truncate(DRESSED);
        self.ask_covers(slug, bare);
    }

    /// Puts the `songs` the account `slug` was asked for into the queue. Another account may have a song of
    /// its own under the same id, and that one stays.
    pub(super) fn dress(&mut self, slug: &str, songs: &HashMap<String, Track>) {
        let queued = entries(&self.order).filter(|(uid, _)| self.owner(uid) != slug);
        // songs that are not in line right now come back from here
        let collection = self.order.collection();
        let collection = collection.filter(|_| self.slug.as_deref() != Some(slug));
        let foreign: HashSet<_> = (queued.map(|(_, track)| track).chain(collection))
            .filter_map(|track| track.id.clone())
            .collect();
        self.order.refresh(|id| {
            let own = !foreign.contains(id);
            own.then(|| songs.get(id.provider()?)).flatten()
        });
    }

    /// Reads the songs `bare` and puts them into the queue once they are here.
    fn ask_covers(&self, slug: &str, bare: Vec<String>) {
        if bare.is_empty() {
            return;
        }
        let (accounts, commands) = (self.accounts.clone(), self.commands.clone());
        let slug = slug.to_owned();
        tokio::spawn(async move {
            if let Some(dressed) = dress(&accounts, &slug, &bare).await {
                commands.send(Command::Dressed(slug, dressed)).ok();
            }
        });
    }

    /// The occurrence in the queue here that another device means, by its `uid`, by its `place` among the
    /// songs it was told of, or by the song alone when the queue has moved on since.
    fn occurrence(&self, place: usize, track: &str, uid: Option<String>) -> Option<String> {
        if let Some(uid) = uid {
            return self.order.position(&uid).map(|_| uid);
        }
        let slug = self.playing_slug()?;
        let owned = |uid: &str| self.owner(uid) == slug;
        let told: Vec<_> = ahead(&self.order, &owned).map(|(_, row)| row).collect();
        let there = told.get(place).filter(|row| row.id == track);
        let row = there.or_else(|| told.iter().find(|row| row.id == track))?;
        Some(row.uid.clone())
    }

    /// The gap in the queue here that another device counts as `gap`, which knows nothing of the songs that
    /// only play here or are from another account.
    fn gap(&self, gap: usize) -> usize {
        let slug = self.playing_slug().unwrap_or_default();
        let owned = |uid: &str| self.owner(uid) == slug;
        let told: Vec<_> = ahead(&self.order, &owned).map(|(at, _)| at).collect();
        match told.get(gap) {
            Some(at) => *at,
            None => told.last().map_or(0, |last| last + 1),
        }
    }
}

/// The songs of a queue with their uids, from the current one on and the played ones last.
fn entries(order: &Order<Origin>) -> impl Iterator<Item = (&str, &Track)> {
    let current = order.current_uid().zip(order.current());
    let coming = order.upcoming_uids().zip(order.upcoming());
    let past = order.past_uids().zip(order.past());
    current.into_iter().chain(coming).chain(past)
}

/// The ids of the songs of `tracks` without a cover. No device is told the covers of a listener's own server,
/// so those are asked for there, each one once.
fn bare<'a>(tracks: impl IntoIterator<Item = &'a Track>) -> Vec<String> {
    let mut seen = HashSet::new();
    tracks
        .into_iter()
        .filter(|track| track.cover.is_none())
        .filter_map(Track::provider_id)
        .filter(|id| seen.insert(*id))
        .map(str::to_owned)
        .collect()
}

/// Reads the songs `bare` as the account `slug` has them and keeps them for the next time. Nothing when it
/// cannot be asked.
async fn dress(accounts: &Accounts, slug: &str, bare: &[String]) -> Option<HashMap<String, Track>> {
    let read = caught(async {
        let signed = timeout(OPEN_PATIENCE, accounts.arrived(slug)).await??;
        signed.api.tracks_by_id(bare).await
    });
    match read.await {
        Ok(songs) => {
            accounts.remember(slug, songs.values().cloned().collect());
            Some(songs)
        }
        Err(error) => {
            log::warn!("connect: cannot read the covers of songs: {error:#}");
            None
        }
    }
}

/// The songs of `songs` that the account `slug` plays, as the phone has them where it knows them already.
pub(super) fn playable(accounts: &Accounts, slug: &str, songs: &[Song]) -> Vec<Track> {
    let known = |song: &Song| {
        let known = accounts.pooled(slug, std::slice::from_ref(&song.track));
        known.into_iter().next()
    };
    songs
        .iter()
        .filter(|song| account::same_service(slug, &song.provider))
        .map(|song| known(song).unwrap_or_else(|| account::track(song)))
        .filter(|track| track.playable)
        .collect()
}

/// How the app names the `context` that `state` plays from, whose `current` song may tell. An album is named by
/// its song, and a playlist by `name` once that was read.
pub(super) fn called(
    context: &Collection,
    state: &Snapshot,
    current: Option<&Track>,
    name: Option<String>,
) -> Origin {
    let of_album = |id: &str| {
        let holds = |track: &&Track| {
            track
                .album_id
                .as_ref()
                .is_some_and(|own| own.as_str() == id)
        };
        let from_it = state.track.as_ref().is_some_and(|row| !row.queued);
        current.filter(|_| from_it).filter(holds)
    };
    let (kind, id, own) = match context {
        Collection::Album(id) => (
            OriginKind::Album,
            id,
            of_album(id).map(|track| track.album.to_string()),
        ),
        Collection::Playlist(id) => (OriginKind::Playlist, id, None),
        Collection::Saved => {
            return Origin {
                kind: OriginKind::Library,
                id: SAVED.to_owned(),
                name: String::new(),
            };
        }
        Collection::Radio(id) | Collection::CollectionRadio(_, id) => (OriginKind::Radio, id, None),
    };
    Origin {
        kind,
        id: id.clone(),
        name: name.or(own).unwrap_or_default(),
    }
}

/// Reads the queue of `state` whole, together with the collection it plays from. The songs in `known` need no
/// reading.
async fn read(
    signed: &Signed,
    state: Arc<Snapshot>,
    known: HashMap<String, Track>,
) -> anyhow::Result<Filled> {
    let asked = |restart| Play {
        state: state.clone(),
        preserve_queue: true,
        restart,
    };
    let (api, features) = (&signed.api, &signed.features);
    let whole = load(
        api.clone(),
        features.clone(),
        asked(true),
        known.clone(),
        None,
    );
    let whole = match whole.await {
        Ok((tracks, index, _, window, gaps)) => Some((tracks, index, window.filter(|_| !gaps))),
        Err(error) => {
            log::warn!("connect: cannot read the collection of a queue: {error:#}");
            None
        }
    };
    let (songs, window) = match whole {
        Some((tracks, index, Some(window))) => (Some((tracks, index)), window),
        // the first read looks for the current song alone when the collection lacks the others
        gappy => {
            let rest = load(
                api.clone(),
                features.clone(),
                asked(false),
                known.clone(),
                None,
            );
            let window = rest.await?.3.context("the queue has no songs")?;
            (gappy.map(|(tracks, index, _)| (tracks, index)), window)
        }
    };
    let (tracks, index) = match songs {
        Some(songs) => songs,
        None => {
            let (past, _, next) = &window;
            let row = state.track.as_ref().context("the queue has no song")?;
            let current = known.get(&row.id).context("the song is not known")?;
            let around = |rows: &[(Track, QueuedTrack)]| -> Vec<Track> {
                rows.iter().map(|(track, _)| track.clone()).collect()
            };
            let tracks = [around(past), vec![current.clone()], around(next)].concat();
            (tracks, past.len())
        }
    };
    let name = match &state.context {
        Some(Collection::Playlist(id)) => match api.playlist(id).await {
            Ok(found) => Some(found.playlist.name),
            Err(error) => {
                log::warn!("connect: cannot read what a playlist is called: {error:#}");
                None
            }
        },
        _ => None,
    };
    Ok(Filled {
        state,
        tracks,
        index,
        window,
        name,
    })
}
