//! The listener's other Sonora apps next to the player of this phone. All of them share one playback: the
//! device that starts to play takes it, and the others pause and show that one.
//!
//! The [`Stage`] stands between the player and the app. It lets the phone's own word through while playback
//! is here or nowhere, and tells what the other device plays or paused otherwise. What the listener taps goes
//! to whichever of them is on it. A tap shows at once what it will lead to, and the word of the other device
//! follows.
//!
//! The devices of a service's own network, such as Spotify Connect, stand on the same stage. What is theirs
//! alone is in [`networks`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use account::connect::{self as sonora, About, Access, Companion, Handover, Login, There};
use account::place::{Answer, Arrival, Place, Refused};
use account::{Device, Elsewhere, GAP, Now, Order, SessionAsk, Song, Spot, Told};
use logic::connect::{
    HOLD, Held, Shift, Shifting, current_id, jumped, seeked, skipped_back, skipped_forward, started,
};
use logic::queue::{QueueKind, QueuePlacement, gap_target};
use logic::station::Station;
use music::TrackId;
use music::connect::{Collection, QueuedTrack, Shuffle, Snapshot, Start};
use rooms::seat::Seat;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::time::timeout;

use super::handed::{self, Handed};
use super::listening::{Ask, Seating, denied};
use super::{
    Command, Handle, Listener, Origin, Playback, PlayerNotice, Problem, Queue, Queued, QueuedAs,
    RESTART_AFTER, SessionNotice, Shown, Status, Together, connected, millis, repeated,
};
use crate::connect::{PlaybackDevice, PlaybackDeviceKind};
use crate::session::Accounts;
use crate::settings::source_title;

mod networks;

use networks::Joined;

/// How long playback may take to arrive at another device, and how long an errand is worth carrying out.
pub(crate) const PATIENCE: Duration = Duration::from_secs(20);
/// How long a song that was asked for may take to play there, before what the device tells counts again.
const ASKED_HOLD: Duration = Duration::from_secs(10);
/// How long the other devices may take to pause once they were told that this phone plays.
const QUIET_BY: Duration = Duration::from_secs(10);
/// How long the device on the stage may take to connect again after this phone did. A server that was
/// restarted knows neither the devices nor what they play until each of them is back.
const RETURN: Duration = Duration::from_secs(20);
/// How long a device that is back may take to tell what it plays.
const WORD: Duration = Duration::from_secs(3);
/// How many songs go to another device at once.
const MOST_SONGS: usize = 500;

/// One line of the device list, which is this phone or another Sonora app of the listener.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct DeviceRow {
    /// Nothing for this phone, which the app names itself.
    pub id: Option<i64>,
    /// What the listener knows it by. Empty for this phone.
    pub name: String,
    pub kind: PlaybackDeviceKind,
    /// Whether playback is there, playing or paused.
    pub current: bool,
    /// Whether playback is on its way there.
    pub pending: bool,
    /// Whether playback can move there or already is there.
    pub reachable: bool,
    pub note: Option<DeviceNote>,
}

/// What the device list says below the name of a device.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum DeviceNote {
    /// The music plays there right now.
    Playing,
    /// It is not signed in to the service of this name, which the music is from.
    SignedOut { service: String },
    /// It is signed in to another account with that service.
    OtherAccount { service: String },
    /// What plays here only plays here, such as a station.
    Fixed,
}

/// The device that has playback in place of this phone, as the player shows it.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct AwayDevice {
    pub id: i64,
    pub name: String,
    pub kind: PlaybackDeviceKind,
    /// In percent, where the device lets others change it.
    pub volume: Option<u8>,
    /// The source its lyrics are from, as [`Lyrics::source`](crate::Lyrics::source) names it, once it shows some.
    pub lyrics: Option<String>,
    /// Whether it lets others switch the similar tracks behind its queue. An older app does not, and then
    /// [`Playback::autoplay`] is the setting of this phone.
    pub switches_autoplay: bool,
    /// Whether the songs of its queue can be moved and removed. A device of a service's own network only takes
    /// songs at the end.
    pub edits_queue: bool,
}

/// Something the account is to do for the player, and when it was asked for.
pub(crate) type Sent = (SystemTime, Errand);

#[derive(Debug, PartialEq)]
pub(crate) enum Errand {
    /// Has the device with this id do something.
    Order(i64, Order),
    /// Has every other device pause, since this phone has playback now.
    Take,
}

/// What the player here has to say to the listener's other devices.
pub(crate) struct Outbox {
    /// What plays or waits here, while this phone has playback.
    pub now: watch::Sender<Told>,
    pub about: watch::Sender<About>,
    /// The device list, which the app reads again once it changed.
    pub rows: watch::Sender<Vec<DeviceRow>>,
    /// How loud a device of a service's own network wants the phone, in percent.
    pub loudness: watch::Sender<u8>,
    errands: UnboundedSender<Sent>,
}

impl Outbox {
    pub fn new() -> (Arc<Self>, UnboundedReceiver<Sent>) {
        let (errands, sent) = unbounded_channel();
        let outbox = Self {
            now: watch::Sender::new((Now::Over, Instant::now())),
            about: watch::Sender::new(About {
                idle: true,
                ..About::default()
            }),
            rows: watch::Sender::default(),
            loudness: watch::Sender::default(),
            errands,
        };
        (Arc::new(outbox), sent)
    }

    fn send(&self, errand: Errand) {
        self.errands.send((SystemTime::now(), errand)).ok();
    }
}

/// What was asked of the player of another device, shown until that device tells of it.
struct Foreseen {
    /// The device that was asked.
    device: i64,
    shift: Shift,
    at: Instant,
    /// The account and its service when other music was started than what played there.
    from: Option<(Login, String)>,
}

/// The device on the stage, kept there until it is back on a new connection.
struct Returning {
    id: i64,
    until: Instant,
    /// Whether the account does not list it.
    missing: bool,
    /// What the account told in place of what plays there, which counts once the device stays away.
    word: Option<Option<Elsewhere>>,
}

/// Playback on its way to another device.
struct Moving {
    to: i64,
    playing: bool,
    /// The device it comes from, or nothing for this phone.
    from: Option<i64>,
    until: Instant,
}

/// The music that can move to another device.
struct Music {
    /// The device that has it, or nothing for this phone.
    source: Option<i64>,
    /// The account it is from. `None` for an app that does not say.
    login: Option<Login>,
    /// The slug of the account here that plays it, or of the one it is from there.
    provider: String,
    state: Arc<Snapshot>,
    began: Option<i64>,
}

/// The other device on the stage.
struct Away {
    companion: Companion,
    there: There,
    /// The account here that the music is from.
    slug: String,
}

/// Who tells of a device: the Sonora account, or the network of the account with this slug.
type Source = Option<String>;

/// What a device plays or paused, with its volume in percent.
type Word = (There, Option<u8>);

#[derive(Default)]
struct State {
    /// The other apps that are connected, and behind them the devices of the services' own networks.
    companions: Vec<Companion>,
    /// Those networks, by the slug of their account.
    networks: BTreeMap<String, Joined>,
    /// Whether the phone is to be there for other devices, and whether the app is in front.
    awake: bool,
    front: bool,
    /// Whether the account told of them since the connection was opened.
    knows_devices: bool,
    /// What the last of them to play told last, by who told it.
    words: BTreeMap<Source, Word>,
    foreseen: Option<Foreseen>,
    /// Whether it plays as the listener asked, and where in the song that was.
    playing: Option<Held<(bool, Duration)>>,
    volume: Option<Held<u8>>,
    shuffle: Option<Held<Shuffle>>,
    repeat: Option<Held<music::connect::Repeat>>,
    autoplay: Option<Held<bool>>,
    /// Whether Sonora Remote is off, so the player here is no concern of the other devices.
    apart: bool,
    /// Whether playback is here. The other devices pause for it, and are told of the player here.
    held: bool,
    /// When the others were told so.
    took: Option<Instant>,
    /// Whether another device took playback while they were being told.
    contested: bool,
    /// Whether the player here has yet to fall silent, since another device has playback.
    leaving: bool,
    /// Until when the player here may load what it was given from elsewhere.
    starting: Option<Instant>,
    moving: Option<Moving>,
    /// What was last taken over from a device that is gone, so it is not taken twice.
    adopted: Option<(i64, String, Duration)>,
    /// Whether the next word of the others is the first one of a connection.
    fresh: bool,
    returning: Option<Returning>,
    /// The devices that were last heard playing and their songs, by who told of them.
    playing_there: BTreeMap<Source, (i64, String)>,
    /// What the player here told last.
    own: Option<Told>,
    /// The number of the last tap that another device took.
    tap: u64,
    /// The occurrences in the queue the app was told of last, which its places count.
    listed: Vec<String>,
    /// Whether the app was last told of another device.
    shows_away: bool,
    /// Whether what another device was started with goes on by itself in its collection.
    completes: bool,
    /// Songs and playlists that were asked for already, by account.
    looked_up: HashSet<(String, String)>,
    /// What playlists are called, by account and id.
    names: HashMap<(String, String), String>,
    /// The Sonora Session another device is in for the listener.
    place: Place,
    /// The place the phone's own player has in one, once the server let it in.
    seat: Option<Seat>,
    /// Whether that player was told to take the place in `place` over and has yet to get it.
    taking: bool,
    /// The last request of another device about a session that the player could not carry out.
    refused: Option<Refused>,
    /// How the player itself stands with a session, and what the app was told of that last.
    own_session: Together,
    session: Together,
}

impl State {
    /// What the device to show told last. One of a service's own network goes before a Sonora app when both
    /// play.
    fn told(&self) -> Option<&Word> {
        self.words.values().reduce(
            |best, word| match sonora::leads(&word.0.state, &best.0.state) {
                true => word,
                false => best,
            },
        )
    }

    /// Replaces what `source` told.
    fn hear(&mut self, source: Source, word: Option<Word>) {
        match word {
            Some(word) => self.words.insert(source, word),
            None => self.words.remove(&source),
        };
    }

    /// What the last of the other devices plays or paused, with what was asked of it drawn over its word.
    fn there(&self) -> Option<There> {
        let mut there = self.told()?.0.clone();
        let device = there.device.id.clone();
        if let Some(foreseen) = self
            .foreseen
            .as_ref()
            .filter(|asked| asked.holds() && asked.device == there.id)
        {
            there.state = foreseen.shift.over(&there.state);
            if let Some((login, provider)) = &foreseen.from {
                there.login = Some(login.clone());
                there.provider = provider.clone();
            }
        }
        if let Some(held) = self.playing.as_ref().filter(|held| held.holds(&device)) {
            let (playing, position) = held.value;
            if there.state.playing != playing {
                let state = Arc::make_mut(&mut there.state);
                (state.playing, state.position) = (playing, position);
                state.stamp = SystemTime::now().checked_sub(held.asked.elapsed());
            }
        }
        if let Some(held) = self.shuffle.as_ref().filter(|held| held.holds(&device)) {
            Arc::make_mut(&mut there.state).shuffle = Some(held.value);
        }
        if let Some(held) = self.repeat.as_ref().filter(|held| held.holds(&device)) {
            Arc::make_mut(&mut there.state).repeat = Some(held.value);
        }
        if let Some(held) = self.autoplay.as_ref().filter(|held| held.holds(&device)) {
            Arc::make_mut(&mut there.state).autoplay = Some(held.value);
        }
        Some(there)
    }

    fn companion(&self, id: i64) -> Option<&Companion> {
        self.companions.iter().find(|companion| companion.id == id)
    }

    /// Whether the device that had the music of `there` is gone or has none any more.
    fn is_left(&self, there: &There) -> bool {
        let companion = self.companion(there.id);
        !there.state.playing && !companion.is_some_and(Companion::holds_music)
    }

    /// The other device with playback, when it is connected.
    fn playing_elsewhere(&self) -> Option<(&Companion, There)> {
        let there = self.there().filter(|_| !self.held)?;
        let companion = self.companion(there.id)?;
        (!self.is_left(&there)).then_some((companion, there))
    }

    /// Drops what was foreseen of the device once its last word shows it.
    fn settle(&mut self) {
        let Some((there, volume)) = self.told().cloned() else {
            return;
        };
        let state = &there.state;
        self.foreseen
            .take_if(|asked| asked.device == there.id && asked.shift.landed(state));
        self.playing.take_if(|held| held.value.0 == state.playing);
        self.volume.take_if(|held| Some(held.value) == volume);
        let shuffles = state.shuffle.map(Shuffle::shuffles);
        self.shuffle
            .take_if(|held| Some(held.value.shuffles()) == shuffles);
        self.repeat.take_if(|held| Some(held.value) == state.repeat);
        self.autoplay
            .take_if(|held| Some(held.value) == state.autoplay);
    }

    /// Forgets what was foreseen of a device and did not come. Answers whether there was anything, and whether
    /// it was a song that never played.
    fn run_out(&mut self) -> (bool, bool) {
        let over = |asked: Instant| asked.elapsed() >= HOLD;
        let held = [
            self.playing.take_if(|held| over(held.asked)).is_some(),
            self.volume.take_if(|held| over(held.asked)).is_some(),
            self.shuffle.take_if(|held| over(held.asked)).is_some(),
            self.repeat.take_if(|held| over(held.asked)).is_some(),
            self.autoplay.take_if(|held| over(held.asked)).is_some(),
        ];
        let arrived = self.foreseen.take_if(|asked| asked.shift.rests()).is_some();
        let foreseen = self.foreseen.take_if(|asked| !asked.holds());
        let ignored = foreseen.as_ref().is_some_and(|asked| asked.shift.new_track);
        (
            held.contains(&true) || arrived || foreseen.is_some(),
            ignored,
        )
    }

    fn forget_foreseen(&mut self) {
        (self.foreseen, self.playing) = (None, None);
        (self.volume, self.shuffle) = (None, None);
        (self.repeat, self.autoplay) = (None, None);
    }
}

impl Foreseen {
    fn holds(&self) -> bool {
        self.at.elapsed() < ASKED_HOLD
    }
}

pub(crate) struct Stage {
    /// Itself, for what it reads in the background.
    itself: Weak<Self>,
    runtime: tokio::runtime::Handle,
    /// The app.
    listener: Arc<dyn Listener>,
    /// What the phone's own player told last.
    shown: Arc<Mutex<Shown>>,
    /// The way in to the phone's own player.
    commands: UnboundedSender<Command>,
    taps: Arc<AtomicU64>,
    accounts: Arc<Accounts>,
    outbox: Arc<Outbox>,
    state: Mutex<State>,
    /// Held while the app is told something, so what is told last is also what is true last. It is
    /// taken before `state`, and `state` before `shown`.
    telling: Mutex<()>,
}

impl Stage {
    pub(super) fn new(
        runtime: tokio::runtime::Handle,
        (listener, outbox): (Arc<dyn Listener>, Arc<Outbox>),
        shown: Arc<Mutex<Shown>>,
        commands: UnboundedSender<Command>,
        taps: Arc<AtomicU64>,
        accounts: Arc<Accounts>,
    ) -> Arc<Self> {
        let stage = Arc::new_cyclic(|itself| Self {
            itself: itself.clone(),
            runtime,
            listener,
            shown,
            commands,
            taps,
            accounts,
            outbox,
            state: Mutex::default(),
            telling: Mutex::default(),
        });
        stage.introduce(&stage.state());
        stage
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn telling(&self) -> MutexGuard<'_, ()> {
        self.telling.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn own(&self) -> MutexGuard<'_, Shown> {
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The player of this phone as the app shows it, with the number of the last tap that is over.
    fn own_view(&self, state: &State) -> (Playback, Queue) {
        let shown = self.own();
        let mut playback = shown.playback.clone();
        playback.count(shown.since.map_or(Duration::ZERO, |since| since.elapsed()));
        playback.tap = playback.tap.max(state.tap);
        (playback, shown.queue.clone())
    }

    fn own_wants_play(&self) -> bool {
        self.own().playback.wants_play()
    }

    /// Follows the accounts of the phone, which decide what the other devices may play here.
    pub(super) async fn follow_accounts(&self) {
        let mut changes = self.accounts.changes();
        self.join_networks();
        while changes.changed().await.is_ok() {
            self.join_networks();
            self.show();
        }
    }

    /// Tells the other devices of the accounts here and whether this phone has the music it told of last.
    fn introduce(&self, state: &State) {
        let logins = self.accounts.logins().into_iter();
        let about = About {
            logins: logins.map(|(_, login)| login).collect(),
            listed: state.listed_as(),
            idle: !state.held || state.apart,
            seat: state.seat.clone().map(Seat::told),
            refused: state.refused.clone(),
            sessions: true,
        };
        self.outbox.about.send_if_modified(|told| {
            let changed = *told != about;
            *told = about;
            changed
        });
    }

    /// Takes in what plays or waits on this phone, which the account hears of while it has playback or takes no part
    /// in Sonora Remote.
    pub(super) fn plays(&self, now: Now) {
        let mut state = self.state();
        state.own = Some((now, Instant::now()));
        self.pass_on(&state);
        self.look_after_networks(&mut state);
        drop(state);
        self.accounts.jams.announce();
    }

    fn pass_on(&self, state: &State) {
        let Some((now, since)) = &state.own else {
            return;
        };
        let now = match now {
            now if state.apart => now.clone().for_friends(),
            now if state.held => now.clone(),
            _ => return,
        };
        self.outbox.now.send_replace((now, *since));
    }

    /// Takes playback from every other device.
    fn claim(&self, state: &mut State) {
        self.silence(state);
        state.held = true;
        (state.took, state.contested) = (None, false);
        (state.leaving, state.moving) = (false, None);
        state.forget_foreseen();
        let there = state.words.get(&None).map(|(there, _)| there);
        let song = there.and_then(|there| current_id(&there.state));
        let arrival = Arrival {
            song: song.map(|id| TrackId::Provider(id.to_owned())),
            handed: false,
        };
        self.take_place(state, arrival);
        self.introduce(state);
        if !state.apart {
            self.outbox.send(Errand::Take);
        }
        self.list(state);
    }

    /// Has the player here go on in the session another device was in, since the music is here now.
    fn take_place(&self, state: &mut State, arrival: Arrival) {
        if state.taking || state.seat.is_some() {
            return;
        }
        let Some(seat) = state.place.take() else {
            return;
        };
        state.taking = true;
        // it stays on show until the player tells of the place itself
        state.place.pass(seat.clone());
        let ask = Ask::TakeOver(Box::new(seat), arrival);
        self.commands.send(Command::Session(ask)).ok();
    }

    /// Brings the session on show in line with what the other devices tell of theirs. Answers what the
    /// listener is to hear of a request that failed.
    fn mind_place(&self, state: &mut State) -> Option<SessionNotice> {
        let leader = state.leading_app();
        let answer = state.place.follow(&state.companions, leader);
        let overtaken = state.seat.as_ref().is_some_and(|seat| {
            Place::is_overtaken(&seat.ticket, &state.companions, leader, state.held)
        });
        if overtaken {
            self.commands.send(Command::Session(Ask::StepDown)).ok();
        }
        Some(match answer? {
            Answer::Refused(refused) => {
                let provider = refused.provider.as_deref();
                denied(refused.reason, |slug| self.service(slug), provider)
            }
            Answer::Silent => SessionNotice::Failed,
        })
    }

    fn service(&self, slug: &str) -> String {
        let provider = self.accounts.provider(slug);
        provider.map_or_else(|_| slug.to_owned(), |provider| provider.name().to_owned())
    }

    /// Takes in what the player here tells of its place in a session.
    pub(super) fn seated(&self, news: Seating) {
        let mut state = self.state();
        match news {
            Seating::Here(seat) => {
                if let Some(seat) = &seat {
                    state.place.settle(&seat.ticket);
                    state.taking = false;
                }
                state.seat = seat.map(|seat| *seat);
            }
            Seating::Over(ticket) => {
                (state.seat, state.taking) = (None, false);
                state.place.leave(ticket);
            }
            Seating::Passed(seat) => {
                (state.seat, state.taking) = (None, false);
                state.place.pass(*seat);
            }
            Seating::Refused(refused) => state.refused = Some(refused),
        }
        self.introduce(&state);
        let notice = self.mind_place(&mut state);
        drop(state);
        self.show_session();
        if let Some(notice) = notice {
            self.listener.session_notice(notice);
        }
    }

    /// Tells the app of the session the listener is in, on this phone or on another device.
    fn show_session(&self) {
        let _telling = self.telling();
        self.present_session();
    }

    /// Does the work of [`Self::show_session`] for whoever holds `telling`.
    fn present_session(&self) {
        let mut state = self.state();
        let session = match (&state.own_session, state.place.seat()) {
            (Together::Apart, Some(seat)) => {
                let mut seat = seat.clone();
                seat.reconnecting |= state.place.is_away();
                Together::of(&seat, |slug| self.service(slug))
            }
            (Together::Apart, None) if state.place.is_asking() => Together::Joining,
            (own, _) => own.clone(),
        };
        if state.session == session {
            return;
        }
        state.session = session.clone();
        drop(state);
        self.listener.session(session);
    }

    /// Has the device that is in the session, or the one with the music, do what the listener `ask`s here.
    /// Answers false when that is up to the player of this phone.
    fn asks(&self, ask: &Ask) -> bool {
        let mut state = self.state();
        if state.seat.is_some() || state.own_session != Together::Apart {
            return false;
        }
        let ask = match ask {
            Ask::Start if state.place.seat().is_some() => return true,
            Ask::Start => SessionAsk::Start,
            Ask::Join(code) => {
                let code: String = code.chars().filter(char::is_ascii_digit).collect();
                let same = state
                    .place
                    .seat()
                    .is_some_and(|seat| seat.room.code == code);
                if code.len() != rooms::room::CODE_LENGTH || same {
                    return true;
                }
                SessionAsk::Join { code }
            }
            Ask::Leave => SessionAsk::Leave,
            Ask::Remove(member) => SessionAsk::Kick {
                member: member.clone(),
            },
            Ask::For(..) | Ask::TakeOver(..) | Ask::StepDown => return false,
        };
        let leaves = ask == SessionAsk::Leave;
        if leaves && state.place.is_asking() {
            state.place.give_up();
            drop(state);
            self.show_session();
            return true;
        }
        let hosting = state.place.seat().map(|seat| seat.room.hosting());
        let leader = state.leading_app();
        match state.place.target(&state.companions, leader) {
            Some(id) => {
                let order = state.place.ask(ask);
                self.outbox.send(Errand::Order(id, order));
            }
            None if leaves && hosting.is_some() => state.place.forget_seat(),
            None => return false,
        }
        drop(state);
        self.show_session();
        if let Some(hosting) = hosting.filter(|_| leaves) {
            self.listener.session_notice(match hosting {
                true => SessionNotice::Ended,
                false => SessionNotice::Left,
            });
        }
        true
    }

    /// Gives playback up, since another device has it or nothing is left to play here.
    fn release(&self, state: &mut State) {
        state.held = false;
        (state.took, state.contested, state.starting) = (None, false, None);
        self.introduce(state);
        self.outbox.now.send_if_modified(|(now, since)| {
            let told = *now != Now::Over;
            (*now, *since) = (Now::Over, Instant::now());
            told
        });
        self.publish(state);
    }

    /// Lets another device have playback, which silences the player here.
    fn let_go(&self, state: &mut State) {
        self.release(state);
        // no other song follows here, and until the account knows that it hides a pause of the other device
        self.outbox.now.send_if_modified(|(now, since)| {
            *since = since.checked_sub(GAP).unwrap_or(*since);
            *now == Now::Over
        });
        state.leaving = self.own_wants_play();
        // the session is not to hear of the pause, nor to start the music here again
        if state.leaving || state.seat.is_some() {
            self.commands.send(Command::Aside).ok();
        }
    }

    /// Takes in that the others were told that playback is here.
    pub fn took(&self) {
        let mut state = self.state();
        if state.held {
            state.took = Some(Instant::now());
        }
    }

    /// Whether playback is here, so the others are still to be told of it.
    pub fn holds(&self) -> bool {
        let state = self.state();
        state.held && !state.apart
    }

    /// Whether the device `id` is among the connected ones as far as this phone knows.
    pub fn lists(&self, id: i64) -> bool {
        self.state().companion(id).is_some()
    }

    /// Tells the listener that the other devices did not hear that playback is here now, in case one of them
    /// still plays.
    pub fn unheard(&self) {
        let state = self.state();
        let there = state.words.get(&None).map(|(there, _)| there);
        let there = there.filter(|there| state.held && there.state.playing);
        let Some(device) = there.map(|there| there.device.name.clone()) else {
            return;
        };
        drop(state);
        self.listener.problem(Problem::DeviceLost { device });
    }

    /// Takes in that another device has playback now. It says so of one that took it just before this phone
    /// did as well, so that is settled by which of them plays on.
    pub fn taken(&self) {
        let mut state = self.state();
        if !state.held || state.apart {
            if state.seat.is_some() {
                self.commands.send(Command::Aside).ok();
            }
            return;
        }
        if state.took.is_none() {
            state.contested = true;
            return;
        }
        self.let_go(&mut state);
        drop(state);
        self.show();
    }

    /// Takes in that the connection is a new one.
    pub fn opened(&self) {
        let mut state = self.state();
        (state.fresh, state.knows_devices) = (true, false);
        state.returning = state.leading_app().map(|id| Returning {
            id,
            until: Instant::now() + RETURN,
            missing: false,
            word: None,
        });
        state.looked_up.clear();
        if state.held && !state.apart && state.took.is_none() {
            // nobody heard of it over the last one
            self.outbox.send(Errand::Take);
        }
    }

    /// Takes in what the last of the other devices plays or paused.
    pub fn found(&self, found: Option<Elsewhere>) {
        let mut state = self.state();
        if let Some(returning) = &mut state.returning {
            // a device that is back first may only have paused long ago
            let set_out = |found: &Elsewhere| found.playing || found.id == returning.id;
            if !found.as_ref().is_some_and(set_out) {
                returning.word = Some(found);
                return;
            }
            state.returning = None;
        }
        let fresh = std::mem::take(&mut state.fresh);
        let there = found.as_ref().map(There::new);
        if let (Some(found), Some(there)) = (&found, &there) {
            self.arrived(&mut state, found.id, found.playing);
            let play = found.playing.then(|| (found.id, found.song.track.clone()));
            self.make_way(&mut state, None, play, fresh);
            self.meet(there);
        }
        let word = there.zip(Some(found.and_then(|found| found.volume)));
        state.hear(None, word);
        state.settle();
        self.adopt(&mut state);
        self.look_up(&mut state);
        drop(state);
        self.show();
    }

    /// Takes in that music that was sent to a device plays there, which pauses the one it came from. An older
    /// app does not have the others pause by itself.
    fn arrived(&self, state: &mut State, id: i64, playing: bool) {
        let came = state
            .moving
            .take_if(|moving| moving.to == id && (playing || !moving.playing));
        let Some(came) = came else { return };
        let mut companions = state.companions.iter_mut();
        let companion = companions.find(|companion| companion.id == id);
        let about = companion.map(|companion| companion.about.as_mut());
        let old = matches!(about, Some(None));
        if let Some(Some(about)) = about {
            // its own word that it has music can come after the music
            about.idle = false;
        }
        match came.from {
            None if state.held => self.let_go(state),
            // the network of a service only has its own devices pause
            Some(from) if old || state.are_apart(from, id) => {
                self.order(state.way(from).as_ref(), from, None, Order::Pause);
            }
            _ => {}
        }
    }

    /// Lets go of playback for a device that set out to `play` a song, as `source` tells, while this phone was silent. While it plays, only
    /// one that did so later without a word does that, as when neither had a connection.
    fn make_way(
        &self,
        state: &mut State,
        source: Source,
        play: Option<(i64, String)>,
        fresh: bool,
    ) {
        let before = state.playing_there.remove(&source);
        let set_out = play.is_some() && play != before;
        state.playing_there.extend(play.map(|play| (source, play)));
        if !state.held || !set_out {
            return;
        }
        let gives_way = match self.own_wants_play() {
            true => fresh && state.took.is_some_and(|took| took.elapsed() >= QUIET_BY),
            false => state.starting.is_none(),
        };
        if gives_way {
            self.let_go(state);
        }
    }

    /// Keeps the songs another device told of, unless the phone knows more of them already.
    fn meet(&self, there: &There) {
        let slug = self
            .accounts
            .slot_for(there.login.as_ref(), &there.provider);
        let Some(slug) = slug else { return };
        let songs = there.tracks.iter();
        let news = songs.filter(|(id, _)| self.track(&slug, id).is_none());
        let news = news.map(|(_, track)| track.clone()).collect();
        self.accounts.remember(&slug, news);
    }

    fn track(&self, slug: &str, id: &str) -> Option<music::Track> {
        let known = self.accounts.pooled(slug, &[id.to_owned()]);
        known.into_iter().next()
    }

    /// Takes in which other devices are connected.
    pub fn connected(&self, devices: Vec<Device>) {
        let mut state = self.state();
        let gone = |moving: &mut Moving| {
            !networks::is_native(moving.to) && devices.iter().all(|device| device.id != moving.to)
        };
        let lost = state.moving.take_if(gone);
        let lost = lost.and_then(|moving| state.companion(moving.to));
        let lost = lost.map(|companion| companion.device.name.clone());
        let mut companions: Vec<_> = devices.iter().map(Companion::new).collect();
        if let Some(mut returning) = state.returning.take() {
            let known = |companion: &Companion| companion.id == returning.id;
            returning.missing = !companions.iter().any(known);
            if returning.missing {
                companions.extend(state.companions.drain(..).find(known));
            } else {
                returning.until = returning.until.min(Instant::now() + WORD);
            }
            state.returning = Some(returning);
        }
        state.companions = companions;
        self.gather(&mut state);
        state.knows_devices = true;
        self.adopt(&mut state);
        self.look_up(&mut state);
        let notice = self.mind_place(&mut state);
        drop(state);
        self.show();
        if let Some(device) = lost {
            self.listener.problem(Problem::DeviceLost { device });
        }
        if let Some(notice) = notice {
            self.listener.session_notice(notice);
        }
    }

    /// Takes in whether Sonora Remote is on. Without it the phone plays by itself, and the other devices neither hear
    /// of that nor pause for it, while friends still see what plays. A phone that plays as it comes back takes playback with the next connection.
    pub fn take_part(&self, on: bool) {
        let mut state = self.state();
        if state.apart != on {
            return;
        }
        state.apart = !on;
        if on {
            state.held = self.own_wants_play();
            self.introduce(&state);
            self.pass_on(&state);
            self.publish(&mut state);
            return;
        }
        (state.took, state.contested) = (None, false);
        self.introduce(&state);
        self.outbox.now.send_replace((Now::Over, Instant::now()));
        self.pass_on(&state);
        drop(state);
        self.forget();
    }

    /// Forgets every other device, since nobody is signed in any more or Sonora Remote is off.
    pub fn forget(&self) {
        let mut state = self.state();
        state.companions.clear();
        self.gather(&mut state);
        state.place = Place::default();
        state.hear(None, None);
        state.playing_there.remove(&None);
        state.returning = None;
        let moving = |id: i64| !networks::is_native(id);
        state.moving.take_if(|own| moving(own.to));
        state.foreseen.take_if(|asked| moving(asked.device));
        drop(state);
        self.show();
    }

    /// Keeps what a device that is gone or was opened anew left paused, so the listener goes on with it here.
    /// Every connected app does so, and the one where play is pressed takes it.
    fn adopt(&self, state: &mut State) {
        let Some((there, _)) = state.words.get(&None) else {
            return;
        };
        let left = state.knows_devices && state.is_left(there);
        if !left || state.held || state.moving.is_some() || self.own_wants_play() {
            return;
        }
        let slug = self
            .accounts
            .slot_for(there.login.as_ref(), &there.provider);
        let Some(slug) = slug.filter(|_| there.state.track.is_some()) else {
            return;
        };
        let key = (there.id, there.title.clone(), there.state.position);
        if state.adopted.as_ref() == Some(&key) {
            return;
        }
        let handed = Handed {
            songs: self.known(&slug, &there.state),
            state: there.state.clone(),
            began: there.began,
            takes: false,
            slug,
        };
        state.adopted = Some(key);
        self.commands.send(Command::Receive(Box::new(handed))).ok();
    }

    /// The songs of `state` that the phone knows, by their id.
    fn known(&self, slug: &str, state: &Snapshot) -> HashMap<String, music::Track> {
        let ids: Vec<_> = state.tracks().map(|row| row.id.clone()).collect();
        let known = self.accounts.pooled(slug, &ids).into_iter();
        known
            .filter_map(|track| Some((track.provider_id()?.to_owned(), track)))
            .collect()
    }

    /// The device on the stage in place of the phone. It has playback, and its music is from an account here.
    fn away(&self, state: &State) -> Option<Away> {
        let (companion, there) = state.playing_elsewhere()?;
        there.state.track.as_ref()?;
        let slug = self
            .accounts
            .slot_for(there.login.as_ref(), &there.provider)?;
        Some(Away {
            companion: companion.clone(),
            there,
            slug,
        })
    }

    /// The device that plays music of an account that is not signed in here, so the phone neither shows nor
    /// controls it.
    fn outside(&self, state: &State) -> Option<There> {
        let (_, there) = state.playing_elsewhere()?;
        (there.state.playing && self.away(state).is_none()).then_some(there)
    }

    /// Whether the app shows another device.
    pub fn is_away(&self) -> bool {
        self.away(&self.state()).is_some()
    }

    /// The song another device plays or paused and the account here it is from.
    pub fn song(&self) -> Option<(String, TrackId)> {
        let away = self.away(&self.state())?;
        let id = current_id(&away.there.state)?.to_owned();
        Some((away.slug, TrackId::Provider(id)))
    }

    /// What a move takes along. `None` while there is no music, or when it only plays where it is.
    fn music(&self, state: &State) -> Option<Music> {
        let elsewhere = match self.away(state) {
            Some(away) => Some((away.there, away.slug)),
            None => self.outside(state).map(|there| {
                let provider = there.provider.clone();
                (there, provider)
            }),
        };
        if let Some((there, provider)) = elsewhere {
            return there.state.track.is_some().then_some(Music {
                source: Some(there.id),
                login: there.login,
                provider,
                state: there.state,
                began: there.began,
            });
        }
        let line = self.own().line.clone()?;
        Some(Music {
            source: None,
            login: self.accounts.login(&line.slug),
            provider: line.slug,
            state: line.state,
            began: line.began,
        })
    }

    /// Whether music of `login` plays here, or of the service `provider` when an older app does not say whose
    /// it is.
    fn access(&self, login: Option<&Login>, provider: &str) -> Access {
        match login {
            Some(login) => {
                let logins = self.accounts.logins();
                sonora::access(logins.iter().map(|(_, own)| own), login)
            }
            None => match self.accounts.slot_for(None, provider) {
                Some(_) => Access::Granted,
                None => Access::SignedOut,
            },
        }
    }

    fn note(&self, access: Access, login: Option<&Login>) -> Option<DeviceNote> {
        let service = self.accounts.service_name(&login?.provider)?.to_owned();
        match access {
            Access::Granted => None,
            Access::SignedOut => Some(DeviceNote::SignedOut { service }),
            Access::OtherAccount => Some(DeviceNote::OtherAccount { service }),
        }
    }

    /// The device list: this phone and the listener's other apps. Empty while there is nothing besides this
    /// phone to choose.
    fn rows(&self, state: &State) -> Vec<DeviceRow> {
        let away = self.away(state).map(|away| away.there);
        let current = away.or_else(|| self.outside(state));
        let music = self.music(state);
        let login = music.as_ref().and_then(|music| music.login.as_ref());
        // a device of a service's own network plays nothing of another one
        let fits = |companion: &&Companion| {
            !networks::is_native(companion.id)
                || match login {
                    Some(login) => companion.access(login) == Access::Granted,
                    None => music.is_none(),
                }
        };
        let listed: Vec<_> = state.companions.iter().filter(fits).collect();
        if listed.is_empty() {
            return Vec::new();
        }
        let access_here = match (&current, &music) {
            (None, _) => Access::Granted,
            (Some(_), Some(music)) => self.access(login, &music.provider),
            (Some(_), None) => Access::SignedOut,
        };
        let here = DeviceRow {
            id: None,
            name: String::new(),
            kind: PlaybackDeviceKind::Phone,
            current: current.is_none(),
            pending: false,
            reachable: access_here == Access::Granted,
            note: match current.is_some() && music.is_none() {
                true => Some(DeviceNote::Fixed),
                false => self.note(access_here, login),
            },
        };
        let own = self.own();
        let fixed = current.is_none() && own.playback.track.is_some() && own.line.is_none();
        drop(own);
        let row = |companion: &&Companion| {
            let there = current.as_ref().filter(|there| there.id == companion.id);
            let access = match (there, login) {
                // it is there already, and showing it here takes the same account here
                (Some(_), _) => access_here,
                (None, Some(login)) => companion.access(login),
                (None, None) => Access::Granted,
            };
            let note = match there {
                Some(there) if there.state.playing => Some(DeviceNote::Playing),
                None if fixed => Some(DeviceNote::Fixed),
                _ => self.note(access, login),
            };
            DeviceRow {
                id: Some(companion.id),
                name: companion.device.name.clone(),
                kind: PlaybackDevice::from(&companion.device).kind,
                current: there.is_some(),
                pending: (state.moving.as_ref()).is_some_and(|moving| moving.to == companion.id),
                reachable: music.is_some() && access == Access::Granted,
                note,
            }
        };
        std::iter::once(here)
            .chain(listed.iter().map(row))
            .collect()
    }

    /// Has the app read the device list again when anything in it changed.
    fn list(&self, state: &State) {
        let rows = self.rows(state);
        self.outbox.rows.send_if_modified(|told| {
            let changed = *told != rows;
            *told = rows;
            changed
        });
    }

    pub fn devices(&self) -> Vec<DeviceRow> {
        self.rows(&self.state())
    }

    /// Has the device `id` go on with the music, whether that is here or on another device. Playback counts as
    /// on its way until it is heard of there.
    fn send_to(&self, id: i64) {
        let mut state = self.state();
        let Some(music) = self.music(&state) else {
            return;
        };
        let login = music.login.clone();
        let granted = state.companion(id).is_some_and(|companion| {
            let access = login.as_ref().map(|login| companion.access(login));
            access.is_none_or(|access| access == Access::Granted)
        });
        if music.source == Some(id) || !granted {
            return;
        }
        let start = Start {
            state: Arc::new(music.state.handed_over()),
            preserve_queue: true,
            restart: true,
        };
        if let Some(way) = state.way(id) {
            let has = state.has_music(&way, music.source, &music.provider);
            way.take_over(start, has);
        } else {
            let there = state.told().map(|(there, _)| &there.tracks);
            let there = there.filter(|_| music.source.is_some());
            let song = |id: &str| {
                let track = self.track(&music.provider, id);
                let track = track.or_else(|| there?.get(id).cloned())?;
                Some(account::song(&music.provider, &track))
            };
            let order = sonora::hand_over(&start, login, music.began, song);
            self.outbox.send(Errand::Order(id, order));
        }
        state.moving = Some(Moving {
            to: id,
            playing: music.state.playing,
            from: music.source,
            until: Instant::now() + PATIENCE,
        });
        drop(state);
        self.show();
    }

    /// Takes the music of another device over with its whole queue, for the player here to go on with. Nothing
    /// when playback is here already or this phone cannot play it.
    fn bring_here(&self) -> Option<Handed> {
        let mut state = self.state();
        let music = self.music(&state)?;
        music.source?;
        if self.passes_jam(&state, music.source) {
            return None;
        }
        let slug = self
            .accounts
            .slot_for(music.login.as_ref(), &music.provider)?;
        let mut position = (*music.state).clone();
        position.position = position.live_position();
        position.stamp = Some(SystemTime::now());
        let handed = Handed {
            songs: self.known(&slug, &position),
            state: Arc::new(position),
            began: music.began,
            takes: true,
            slug,
        };
        self.expect(&mut state);
        // the listener wants it here, so even a paused song may take playback from the network now
        if let Some(joined) = state.networks.get_mut(&handed.slug) {
            joined.allow_claim();
        }
        Some(handed)
    }

    /// Takes playback for music that another device had, which the player here has yet to load.
    fn expect(&self, state: &mut State) {
        let arrival = Arrival {
            song: None,
            handed: true,
        };
        self.take_place(state, arrival);
        self.claim(state);
        state.starting = Some(Instant::now() + PATIENCE);
    }

    /// Sets the volume of the device on the stage, in percent.
    pub fn set_volume(&self, percent: u8) {
        let mut state = self.state();
        let Some(away) = self.away(&state) else {
            return;
        };
        state.volume = Some(Held::new(&away.there.device.id, percent));
        let way = state.way(away.there.id);
        self.order(way.as_ref(), away.there.id, None, Order::Volume { percent });
        drop(state);
        self.show();
    }

    /// Takes in that an order did not reach the device `id`, which is not connected any more. What it had
    /// goes on here.
    pub fn lost(&self, id: i64) {
        let mut state = self.state();
        let name = state.companion(id).map(|own| own.device.name.clone());
        let moving = state.moving.take_if(|moving| moving.to == id).is_some();
        let asked = state.place.unreached().is_some();
        let shown = self.away(&state).is_some_and(|away| away.there.id == id);
        state.companions.retain(|companion| companion.id != id);
        state.returning.take_if(|returning| returning.id == id);
        if shown {
            state.forget_foreseen();
            if let Some((there, _)) = state.words.get_mut(&None) {
                logic::connect::hold_playing(&mut there.state, false);
            }
        }
        self.adopt(&mut state);
        drop(state);
        self.show();
        if let Some(device) = name.filter(|_| moving || shown || asked) {
            self.listener.problem(Problem::DeviceLost { device });
        }
    }

    /// Takes the account at its word once the device on the stage did not come back.
    fn give_up_waiting(&self) {
        let mut state = self.state();
        let late = state
            .returning
            .take_if(|returning| returning.until <= Instant::now());
        let Some(Returning {
            id, missing, word, ..
        }) = late
        else {
            return;
        };
        if missing {
            state.companions.retain(|companion| companion.id != id);
        }
        drop(state);
        match word {
            Some(word) => self.found(word),
            None => self.show(),
        }
    }

    /// Has the clock of the app go on, which hears nothing of the time that passes on another device, and
    /// takes back what a device ignored.
    pub fn tick(&self) {
        self.give_up_waiting();
        self.wait_for_place();
        let telling = self.telling();
        let mut state = self.state();
        let name = |state: &State, id: i64| {
            state
                .companion(id)
                .map(|companion| companion.device.name.clone())
        };
        let mut lost = None;
        if let Some(moving) = state
            .moving
            .take_if(|moving| moving.until <= Instant::now())
        {
            lost = name(&state, moving.to);
        }
        let late = state.starting.take_if(|until| *until <= Instant::now());
        // what was sent here never loaded
        let empty = late.is_some() && self.own().playback.track.is_none();
        if empty {
            self.release(&mut state);
        }
        let shown = self.away(&state).map(|away| away.there.id);
        let (over, ignored) = state.run_out();
        if ignored && let Some(id) = shown {
            lost = name(&state, id);
        }
        // both set out to play at once, and the other one was the later
        let quiet_by = state.took.is_some_and(|took| took.elapsed() >= QUIET_BY);
        let settled = quiet_by && std::mem::take(&mut state.contested);
        let gives_way = settled && !state.playing_there.is_empty();
        if gives_way {
            self.let_go(&mut state);
        }
        if over || empty || gives_way || lost.is_some() {
            drop((state, telling));
            self.show();
            if let Some(device) = lost {
                self.listener.problem(Problem::DeviceLost { device });
            }
            return;
        }
        let loads = state.foreseen.as_ref();
        let loads = loads.is_some_and(|asked| asked.shift.new_track);
        let away = self.away(&state).filter(|_| !loads);
        drop(state);
        if let Some(there) = away
            .map(|away| away.there)
            .filter(|there| there.state.playing)
        {
            let state = &there.state;
            self.listener
                .progress(millis(state.live_position()), millis(state.duration));
        }
    }

    /// Drops what the other devices did not tell in time about a session.
    fn wait_for_place(&self) {
        let mut state = self.state();
        if !state.place.waits() || !state.knows_devices {
            return;
        }
        let notice = self.mind_place(&mut state);
        drop(state);
        self.show_session();
        if let Some(notice) = notice {
            self.listener.session_notice(notice);
        }
    }

    /// The player and the queue of the device on the stage as the app shows them.
    fn view(&self, state: &mut State) -> Option<(Playback, Queue)> {
        let Away {
            companion,
            there,
            slug,
        } = self.away(state)?;
        let now = &there.state;
        let own = self.own();
        let mut playback = Playback {
            autoplay: now.autoplay.unwrap_or(own.playback.autoplay),
            tap: self.taps.load(Ordering::Relaxed),
            ..Playback::default()
        };
        drop(own);
        let row = now.track.as_ref()?;
        let current = self.track(&slug, &row.id);
        let current = current.or_else(|| there.tracks.get(&row.id).cloned());
        let source = now.context.as_ref().map(|context| {
            let name = match context {
                Collection::Playlist(id) => state.names.get(&(slug.clone(), id.clone())).cloned(),
                _ => None,
            };
            handed::called(context, now, current.as_ref(), name)
        });
        let copier = self.accounts.copier(&slug);
        let track = current.map(|track| copier.track(&track));
        let duration = match now.duration.is_zero() {
            true => track.as_ref().map_or(0, |track| track.duration_ms),
            false => millis(now.duration),
        };
        let loads = state
            .foreseen
            .as_ref()
            .is_some_and(|asked| asked.holds() && asked.shift.new_track);
        let old = companion.about.is_none();
        let repeat = repeated(now.repeat.unwrap_or(music::connect::Repeat::Off));
        playback.status = match (now.playing, loads) {
            (true, true) => Status::Loading,
            (true, false) => Status::Playing,
            (false, _) => Status::Paused,
        };
        playback.origin = source.clone().filter(|_| !row.queued);
        playback.duration_ms = duration;
        playback.position_ms = match duration {
            0 => millis(now.live_position()),
            duration => millis(now.live_position()).min(duration),
        };
        playback.shuffle = now.shuffle.is_some_and(Shuffle::shuffles);
        playback.repeat = repeat;
        playback.has_next = !now.upcoming.is_empty() || repeat == super::Repeat::All;
        // an older app does not say what it played before
        playback.has_previous = !now.previous.is_empty() || old;
        playback.track = track.clone();
        let volume = state.told().and_then(|(_, volume)| *volume);
        let held = state.volume.as_ref();
        let held = held.filter(|held| held.holds(&there.device.id));
        // what it told is of the song it told of, which may not be the one a tap already shows
        let told = state.told().map(|(there, _)| there);
        let told = told.filter(|told| told.state.track.as_ref().is_some_and(|of| of.id == row.id));
        let lyrics = told.and_then(|told| told.lyrics.as_deref());
        playback.away = Some(AwayDevice {
            id: companion.id,
            name: companion.device.name.clone(),
            kind: PlaybackDevice::from(&companion.device).kind,
            volume: held.map(|held| held.value).or(volume),
            lyrics: lyrics.map(|source| source_title(source).to_owned()),
            switches_autoplay: now.autoplay.is_some(),
            edits_queue: !networks::is_native(companion.id),
        });
        let listed = |rows: &[QueuedTrack]| -> Vec<Queued> {
            let songs = rows.iter().enumerate();
            songs
                .filter_map(|(place, row)| {
                    let track = self.track(&slug, &row.id)?;
                    Some(Queued {
                        uid: occurrence(place, row),
                        track: copier.track(&track),
                        reason: match QueueKind::of(row) {
                            QueueKind::Queued => QueuedAs::Asked,
                            QueueKind::Suggested => QueuedAs::Similar,
                            _ => QueuedAs::Context,
                        },
                        added_by: (row.added_by.as_ref())
                            .and_then(|person| self.accounts.jams.name_of(person)),
                    })
                })
                .collect()
        };
        let queue = Queue {
            past: listed(&now.previous),
            current: track,
            upcoming: listed(&now.upcoming),
            source,
        };
        state.listed = queue.upcoming.iter().map(|song| song.uid.clone()).collect();
        Some((playback, queue))
    }

    /// Reads the songs on the stage that no device told of and what their playlist is called, and shows them
    /// once they are there.
    fn look_up(&self, state: &mut State) {
        let Some(Away { there, slug, .. }) = self.away(state) else {
            return;
        };
        let mut ids: Vec<String> = Vec::new();
        for row in there.state.tracks() {
            // no device tells the covers of a listener's own server
            let known = self.track(&slug, &row.id);
            if known.is_none_or(|track| track.cover.is_none())
                && state.looked_up.insert((slug.clone(), row.id.clone()))
            {
                ids.push(row.id.clone());
            }
        }
        let playlist = match &there.state.context {
            Some(Collection::Playlist(id)) => Some(id.clone()),
            _ => None,
        };
        let playlist = playlist.filter(|id| {
            !state.names.contains_key(&(slug.clone(), id.clone()))
                && state.looked_up.insert((slug.clone(), format!("list {id}")))
        });
        let Some(stage) = self.itself.upgrade() else {
            return;
        };
        if ids.is_empty() && playlist.is_none() {
            return;
        }
        self.runtime.spawn(async move {
            let read = crate::guard::caught(async {
                let signed = timeout(PATIENCE, stage.accounts.arrived(&slug)).await??;
                if !ids.is_empty() {
                    let songs = signed.api.tracks_by_id(&ids).await?;
                    stage
                        .accounts
                        .remember(&slug, songs.into_values().collect());
                    stage.show();
                }
                if let Some(id) = playlist {
                    let name = signed.api.playlist(&id).await?.playlist.name;
                    stage.state().names.insert((slug, id), name);
                    stage.show();
                }
                Ok(())
            });
            if let Err(error) = read.await {
                log::warn!("connect: cannot read what another device plays: {error:#}");
            }
        });
    }

    /// Tells the app what is on the stage and which devices there are.
    fn show(&self) {
        let _telling = self.telling();
        self.present(self.state());
    }

    /// Does the work of [`Self::show`] for whoever holds `telling`.
    fn present(&self, mut state: MutexGuard<'_, State>) {
        let view = self.view(&mut state);
        state.shows_away = view.is_some();
        let (playback, queue) = view.unwrap_or_else(|| self.own_view(&state));
        self.list(&state);
        drop(state);
        self.listener.playback(playback);
        self.listener.queue(queue);
        self.present_session();
    }

    /// The player on the stage and its queue.
    pub fn now(&self) -> (Playback, Queue) {
        let mut state = self.state();
        self.view(&mut state)
            .unwrap_or_else(|| self.own_view(&state))
    }

    /// Sends `command` to the device on the stage and shows what it leads to. Answers false for one that the
    /// phone's own player carries out.
    pub fn takes(&self, command: &Command) -> bool {
        if let Command::Session(ask) = command {
            return self.asks(ask);
        }
        let mut state = self.state();
        self.call_off(&mut state, command);
        let Some(away) = self.away(&state) else {
            return false;
        };
        if !self.pass(&mut state, &away, command) {
            return false;
        }
        state.tap = self.taps.fetch_add(1, Ordering::Relaxed) + 1;
        self.look_up(&mut state);
        drop(state);
        self.show();
        true
    }

    /// Has music that is on its way to a device wait there when the listener pauses it.
    fn call_off(&self, state: &mut State, command: &Command) {
        let playing = match self.away(state) {
            Some(away) => away.there.state.playing,
            None => self.own_wants_play(),
        };
        let pauses = match command {
            Command::Pause => true,
            Command::Toggle => playing,
            _ => false,
        };
        if let Some(moving) = state.moving.as_mut().filter(|_| pauses) {
            moving.playing = false;
            let to = moving.to;
            self.order(state.way(to).as_ref(), to, None, Order::Pause);
        }
    }

    fn pass(&self, state: &mut State, away: &Away, command: &Command) -> bool {
        let now = &away.there.state;
        let way = state.way(away.there.id);
        let send = |order| self.order(way.as_ref(), away.there.id, Some(now), order);
        let at = |uid: &str, rows: &[QueuedTrack]| {
            let mut rows = rows.iter().enumerate();
            rows.position(|(place, row)| occurrence(place, row) == uid)
        };
        let named = |row: &QueuedTrack| (!row.uid.is_empty()).then(|| row.uid.clone());
        match command {
            Command::Toggle => {
                return self.pass(
                    state,
                    away,
                    match now.playing {
                        true => &Command::Pause,
                        false => &Command::Resume,
                    },
                );
            }
            Command::Pause | Command::Resume => {
                let playing = matches!(command, Command::Resume);
                let position = now.live_position();
                state.playing = Some(Held::new(&away.there.device.id, (playing, position)));
                send(match playing {
                    true => Order::Resume,
                    false => Order::Pause,
                });
            }
            Command::Next => {
                send(Order::Next);
                state.foresee(Shifting::Skip, skipped_forward(now));
            }
            Command::Previous => {
                let foreseen = state.foreseen.as_ref().filter(|asked| asked.holds());
                let travels = foreseen.is_some_and(|asked| asked.shift.travels());
                // The clock there may be on the other side of the limit, so the device is told which of the
                // two it is. Before it is on the song that is shown here its clock cannot be ahead.
                match skipped_back(now) {
                    Some(_) if now.live_position() > RESTART_AFTER => {
                        return self.pass(state, away, &Command::Seek(Duration::ZERO));
                    }
                    Some(back) if travels => {
                        send(Order::Previous);
                        state.foresee(Shifting::Skip, Some(back));
                    }
                    Some(_) => return self.pass(state, away, &Command::StepBack),
                    None => {
                        send(Order::Previous);
                        state.foresee(Shifting::Seek, Some(seeked(now, Duration::ZERO)));
                    }
                }
            }
            Command::StepBack => {
                let last = now.previous.last();
                match last.filter(|row| !row.uid.is_empty()) {
                    Some(row) => {
                        let order = sonora::jump(now, |other| other.uid == row.uid);
                        order.into_iter().for_each(send);
                        state.foresee(Shifting::Play, jumped(now, row, false));
                    }
                    None => {
                        send(Order::Previous);
                        state.foresee(Shifting::Skip, skipped_back(now));
                    }
                }
            }
            Command::Seek(to) => {
                send(Order::Seek {
                    position_ms: millis(*to),
                });
                state.foresee(Shifting::Seek, Some(seeked(now, *to)));
            }
            Command::Shuffle(on) => {
                state.shuffle = Some(Held::new(&away.there.device.id, (*on).into()));
                send(Order::Shuffle { on: *on });
            }
            Command::Repeat(repeat) => {
                let repeat = connected(*repeat);
                state.repeat = Some(Held::new(&away.there.device.id, repeat));
                send(Order::Repeat {
                    repeat: sonora::repeat_there(repeat),
                });
            }
            Command::Autoplay(on) if now.autoplay.is_some() => {
                state.autoplay = Some(Held::new(&away.there.device.id, *on));
                send(Order::Autoplay { on: *on });
            }
            Command::Jump(uid) => {
                let ahead = at(uid, &now.upcoming);
                let row = match ahead {
                    Some(place) => &now.upcoming[place],
                    None => match at(uid, &now.previous) {
                        Some(place) => &now.previous[place],
                        None => return true,
                    },
                };
                send(Order::Jump {
                    // a song played before has no place, so it is only found by its uid
                    place: ahead.unwrap_or(usize::MAX),
                    track: row.id.clone(),
                    uid: named(row),
                });
                state.foresee(Shifting::Play, jumped(now, row, ahead.is_some()));
            }
            Command::Remove(uid) => {
                let mut upcoming = now.upcoming.clone();
                let Some(place) = at(uid, &upcoming) else {
                    return true;
                };
                let row = upcoming.remove(place);
                let order = Order::Remove {
                    place,
                    track: row.id.clone(),
                    uid: named(&row),
                };
                self.edit_there(state, away, order, upcoming);
            }
            Command::Move(from, gap) => {
                // songs that are not known yet are not in the list the app counts in
                let place = |listed: usize| at(state.listed.get(listed)?, &now.upcoming);
                let Some(from) = place(*from) else {
                    return true;
                };
                let last = state.listed.len().checked_sub(1).and_then(place);
                let gap = place(*gap).or_else(|| Some(last? + 1));
                let gap = gap.unwrap_or(now.upcoming.len());
                let mut upcoming = now.upcoming.clone();
                let row = upcoming.remove(from);
                let order = Order::Move {
                    from,
                    gap,
                    track: row.id.clone(),
                    uid: named(&row),
                };
                upcoming.insert(gap_target(from, gap, now.upcoming.len()), row);
                self.edit_there(state, away, order, upcoming);
            }
            Command::ClearUpcoming => {
                // similar songs stay, as they do in the queue there
                let rows = now.upcoming.iter().filter(|row| row.suggested);
                self.edit_there(state, away, Order::Clear, rows.cloned().collect());
            }
            Command::Place {
                slug,
                tracks,
                placement,
                ..
            } => self.queue_there(state, away, slug, tracks, *placement),
            Command::Complete { slug, rest, .. } => {
                if !std::mem::take(&mut state.completes) {
                    self.queue_there(state, away, slug, rest, QueuePlacement::Last);
                }
            }
            Command::Play {
                slug,
                tracks,
                index,
                origin,
            } => {
                let start = (tracks.as_slice(), *index, origin.clone(), None);
                return self.start_there(state, away, slug, start, None);
            }
            Command::PlayAny {
                slug,
                tracks,
                origin,
                shuffled,
                opener,
            } => {
                let shuffles = *shuffled || now.shuffle.is_some_and(Shuffle::shuffles);
                let opener = opener
                    .or_else(|| logic::queue::opener(tracks, shuffles, |track| track.playable));
                let start = (
                    tracks.as_slice(),
                    opener.unwrap_or_default(),
                    origin.clone(),
                    None,
                );
                return self.start_there(state, away, slug, start, shuffled.then_some(true));
            }
            Command::Radio(tuned) => {
                let origin = Some(tuned.origin.clone());
                let start = (tuned.opener.as_slice(), 0, origin, tuned.station.clone());
                return self.start_there(state, away, &tuned.slug, start, None);
            }
            _ => return false,
        }
        true
    }

    /// Has the device in `away` start new music, and shows it there. Answers false when it only plays here,
    /// which has this phone take playback for it.
    fn start_there(
        &self,
        state: &mut State,
        away: &Away,
        slug: &str,
        (tracks, index, origin, station): Plan<'_>,
        shuffled: Option<bool>,
    ) -> bool {
        let login = self.accounts.login(slug);
        let login = login.filter(|login| away.companion.access(login) == Access::Granted);
        let first = tracks.get(index);
        let moves = first.is_some_and(|track| track.playable && track.provider_id().is_some());
        let Some(login) = login.filter(|_| moves) else {
            if first.is_some_and(|track| track.playable) {
                self.expect(state);
            }
            return false;
        };
        let now = &away.there.state;
        let shuffle = match shuffled {
            Some(on) if on != now.shuffle.is_some_and(Shuffle::shuffles) => on.into(),
            _ => now.shuffle.unwrap_or_default(),
        };
        let name = origin.as_ref().map(|origin| origin.name.clone());
        let Some(rows) = laid_out(shuffle, tracks, index, origin, station) else {
            return false;
        };
        if let (Some(Collection::Playlist(id)), Some(name)) = (&rows.context, name) {
            state.names.insert((slug.to_owned(), id.clone()), name);
        }
        let asked = Snapshot {
            playing: true,
            repeat: now.repeat,
            volume: 1.,
            stamp: Some(SystemTime::now()),
            ..rows
        };
        state.completes = asked.context.is_some() && away.companion.about.is_some();
        let known: HashMap<&str, &music::Track> = tracks
            .iter()
            .filter_map(|track| Some((track.provider_id()?, track)))
            .collect();
        self.accounts.remember(
            slug,
            asked
                .tracks()
                .filter_map(|row| known.get(row.id.as_str()).map(|track| (*track).clone()))
                .collect(),
        );
        let start = Start {
            state: Arc::new(asked.handed_over()),
            preserve_queue: true,
            restart: true,
        };
        match state.way(away.there.id) {
            Some(way) => way.start(start),
            None => {
                let song = |id: &str| Some(account::song(slug, known.get(id)?));
                let order = sonora::hand_over(&start, Some(login.clone()), None, song);
                self.outbox.send(Errand::Order(away.there.id, order));
            }
        }
        state.foresee(Shifting::Play, started(now, &asked));
        if let Some(foreseen) = &mut state.foreseen {
            foreseen.from = Some((login, slug.to_owned()));
        }
        true
    }

    /// Queues `tracks` on the device in `away`, whose queue only takes songs of the account it plays from.
    fn queue_there(
        &self,
        state: &mut State,
        away: &Away,
        slug: &str,
        tracks: &[music::Track],
        placement: QueuePlacement,
    ) {
        let songs = tracks
            .iter()
            .filter(|track| track.playable && track.provider_id().is_some());
        let tracks: Vec<_> = songs.take(MOST_SONGS).cloned().collect();
        if slug != away.slug || tracks.is_empty() {
            return self.listener.problem(Problem::Unavailable);
        }
        let songs = tracks
            .iter()
            .map(|track| account::song(slug, track))
            .collect();
        let mut upcoming = away.there.state.upcoming.clone();
        let by_hand = upcoming.iter().take_while(|row| row.queued).count();
        let similar = upcoming.iter().rev().take_while(|row| row.suggested);
        let whole = upcoming.len() - similar.count();
        let (spot, gap, place) = match placement {
            QueuePlacement::Next => (Spot::Next, None, 0),
            QueuePlacement::End => (Spot::End, None, by_hand),
            QueuePlacement::Last => (Spot::Last, None, whole),
            QueuePlacement::Gap(gap) => (Spot::End, Some(gap), gap.min(upcoming.len())),
        };
        let way = state.way(away.there.id);
        // the network of a service takes songs at the end alone
        let place = match &way {
            Some(way) if way.network.jumps() => by_hand,
            Some(_) => upcoming.len(),
            None => place,
        };
        let rows = tracks.iter().filter_map(music::Track::provider_id);
        let rows: Vec<_> = rows
            .map(|id| QueuedTrack::new(id.to_owned(), spot != Spot::Last))
            .collect();
        self.accounts.remember(slug, tracks);
        match way {
            Some(way) => way.enqueue(&rows),
            None => self.outbox.send(Errand::Order(
                away.there.id,
                Order::Queue { songs, spot, gap },
            )),
        }
        upcoming.splice(place..place, rows);
        state.edit(&away.there.state, upcoming);
    }

    /// Goes on as if so much time had passed since something was asked of another device.
    #[cfg(test)]
    pub fn wait(&self, time: Duration) {
        let mut state = self.state();
        let back = |at: &mut Instant| *at = at.checked_sub(time).unwrap_or(*at);
        state
            .foreseen
            .iter_mut()
            .for_each(|asked| back(&mut asked.at));
        (state.moving.iter_mut()).for_each(|moving| back(&mut moving.until));
        state.starting.iter_mut().for_each(back);
        (state.returning.iter_mut()).for_each(|returning| back(&mut returning.until));
        state.took.iter_mut().for_each(back);
        state
            .playing
            .iter_mut()
            .for_each(|held| back(&mut held.asked));
        state
            .autoplay
            .iter_mut()
            .for_each(|held| back(&mut held.asked));
        drop(state);
        self.tick();
    }
}

impl State {
    /// Shows `asked` in place of what the device on the stage tells, until it tells of that. An edit leaves a
    /// song that was asked for before it on its way.
    fn foresee(&mut self, kind: Shifting, asked: Option<Snapshot>) {
        let (Some((told, _)), Some(state)) = (self.told(), asked) else {
            return;
        };
        let (device, reported) = (told.id, told.state.clone());
        let before = self.foreseen.take().filter(Foreseen::holds);
        let pending = before.as_ref().filter(|asked| asked.shift.travels());
        let kind = match (kind, pending) {
            (Shifting::Edit, Some(asked)) => asked.shift.kind,
            _ => kind,
        };
        match (kind, &mut self.playing) {
            (Shifting::Play, held) => *held = None,
            (Shifting::Seek | Shifting::Skip, Some(held)) => held.value.1 = state.position,
            _ => {}
        }
        self.foreseen = Some(Foreseen {
            device,
            shift: Shift::new(
                kind,
                Arc::new(state),
                reported,
                before.as_ref().map(|asked| &asked.shift),
            ),
            at: Instant::now(),
            from: before.and_then(|asked| asked.from),
        });
    }

    fn edit(&mut self, now: &Snapshot, upcoming: Vec<QueuedTrack>) {
        self.foresee(
            Shifting::Edit,
            Some(Snapshot {
                upcoming,
                ..now.clone()
            }),
        );
    }
}

/// Music to start: its songs, the one to open with, where they are from and what follows them.
type Plan<'a> = (
    &'a [music::Track],
    usize,
    Option<Origin>,
    Option<Station<Origin>>,
);

/// The player of a device that starts `tracks` at `index`, in the order they play in from then on.
fn laid_out(
    shuffle: Shuffle,
    tracks: &[music::Track],
    index: usize,
    origin: Option<Origin>,
    station: Option<Station<Origin>>,
) -> Option<Snapshot> {
    let mut order = logic::queue::Order::new(shuffle);
    order.start(tracks.to_vec(), index, origin);
    if let Some(station) = station {
        order.follow(station);
    }
    handed::rows(&order, |_| true)
}

/// What the app calls the `row` at `place` of a list. An older app gives its songs no uid.
fn occurrence(place: usize, row: &QueuedTrack) -> String {
    match row.uid.is_empty() {
        true => format!("{place} {}", row.id),
        false => row.uid.clone(),
    }
}

/// What the phone's own player says reaches the app while no other device is on the stage. Once it sets out to
/// play it has playback.
impl Listener for Stage {
    fn playback(&self, mut playback: Playback) {
        let _telling = self.telling();
        let mut state = self.state();
        let plays = playback.wants_play();
        state.leaving &= plays;
        if playback.track.is_some() {
            state.starting = None;
        }
        let claims = plays && !state.held && !state.leaving;
        let over = playback.track.is_none() && playback.status == Status::Idle;
        let over = over && state.held && state.starting.is_none();
        if claims {
            self.claim(&mut state);
            self.pass_on(&state);
            self.publish(&mut state);
        } else if over {
            // with nothing left to play here the app shows what was paused before it
            self.release(&mut state);
        }
        if over || state.shows_away || self.away(&state).is_some() {
            return self.present(state);
        }
        self.list(&state);
        playback.tap = playback.tap.max(state.tap);
        drop(state);
        self.listener.playback(playback);
    }

    fn progress(&self, position_ms: u64, duration_ms: u64) {
        if !self.is_away() {
            self.listener.progress(position_ms, duration_ms);
        }
    }

    fn queue(&self, queue: Queue) {
        if !self.is_away() {
            self.listener.queue(queue);
        }
    }

    fn problem(&self, problem: Problem) {
        self.listener.problem(problem);
    }

    fn notice(&self, notice: PlayerNotice) {
        self.listener.notice(notice);
    }

    fn session(&self, together: Together) {
        let _telling = self.telling();
        self.state().own_session = together;
        self.present_session();
    }

    fn session_notice(&self, notice: SessionNotice) {
        self.listener.session_notice(notice);
    }

    fn session_follows(&self, slug: String) {
        self.listener.session_follows(slug);
    }
}

impl Handle {
    pub fn stage(&self) -> &Arc<Stage> {
        &self.stage
    }

    /// Moves playback to the device `id`, or here without one. Answers what the player shows now.
    pub fn choose(&self, id: Option<i64>) -> Playback {
        match id {
            Some(id) => self.stage.send_to(id),
            None => {
                if let Some(handed) = self.stage.bring_here() {
                    return self.tap(Command::Receive(Box::new(handed)));
                }
            }
        }
        self.playback()
    }

    /// Takes in how loud the phone plays, in percent, for the other devices to show.
    pub fn sounds_at(&self, percent: u8) {
        let before = self.shown().volume.replace(percent);
        if before != Some(percent) {
            // any command has the player tell the account what changed
            self.send_own(Command::Quiet);
        }
    }

    /// Takes in which source the lyrics on show are from, for the other devices to show the same.
    pub fn shows_lyrics(&self, slug: String, track: String, source: Option<String>) {
        let lyrics = source.map(|source| (slug, track, source));
        let before = std::mem::replace(&mut self.shown().lyrics, lyrics.clone());
        if before != lyrics {
            // any command has the player tell the account what changed
            self.send_own(Command::Quiet);
        }
    }

    /// Does what another device of the listener asks of the phone's own player.
    pub fn obey(&self, order: Order) {
        let command = match order {
            Order::Start {
                songs,
                index,
                position_ms,
                shuffled,
                began,
                state,
            } => {
                let at = Duration::from_millis(position_ms);
                let handed = state.and_then(|state| Handover::read(&state, at));
                let command = match handed {
                    Some(handed) => self.handed_over(handed, &songs, began),
                    None => self.songs_sent(&songs, (index, at), shuffled, began),
                };
                let Some(command) = command else {
                    return log::warn!("connect: no account here plays what another device sent");
                };
                self.stage.expect(&mut self.stage.state());
                command
            }
            // the app sets the volume of the phone
            Order::Volume { .. } => return,
            Order::Unknown => {
                return log::warn!("connect: a newer app asked for something unknown");
            }
            Order::Session { ask, id } => match Ask::of(ask, id) {
                Some(ask) => Command::Session(ask),
                None => return,
            },
            order => Command::Asked(order),
        };
        self.send_own(command);
    }

    /// The whole player another device handed over, for the account here that plays it.
    fn handed_over(
        &self,
        Handover { login, start }: Handover,
        songs: &[Song],
        began: Option<i64>,
    ) -> Option<Command> {
        let provider = songs.first().map_or("", |song| song.provider.as_str());
        let slug = self.accounts.slot_for(login.as_ref(), provider)?;
        let songs = handed::playable(&self.accounts, &slug, songs).into_iter();
        Some(Command::Receive(Box::new(Handed {
            songs: songs
                .filter_map(|track| Some((track.provider_id()?.to_owned(), track)))
                .collect(),
            state: start.state,
            began,
            takes: true,
            slug,
        })))
    }

    /// The songs an app sent that tells of nothing else.
    fn songs_sent(
        &self,
        songs: &[Song],
        (index, at): (usize, Duration),
        shuffled: bool,
        began: Option<i64>,
    ) -> Option<Command> {
        let chosen = songs.get(index)?;
        let slug = self.accounts.slot_for(None, &chosen.provider)?;
        if shuffled {
            return Some(Command::PlayAny {
                tracks: handed::playable(&self.accounts, &slug, songs),
                slug,
                origin: None,
                shuffled,
                opener: None,
            });
        }
        let rows = |songs: &[Song]| -> Vec<(QueuedTrack, music::Track)> {
            let tracks = handed::playable(&self.accounts, &slug, songs).into_iter();
            let row = |id: &str| QueuedTrack::new(id.to_owned(), false);
            tracks
                .filter_map(|track| Some((row(track.provider_id()?), track)))
                .collect()
        };
        let parts = [&songs[..index], &songs[index..=index], &songs[index + 1..]].map(rows);
        let known = parts.iter().flatten();
        let known = known.map(|(row, track)| (row.id.clone(), track.clone()));
        let known: HashMap<_, _> = known.collect();
        let [previous, track, upcoming] =
            parts.map(|part| part.into_iter().map(|(row, _)| row).collect::<Vec<_>>());
        Some(Command::Receive(Box::new(Handed {
            state: Arc::new(Snapshot {
                track: Some(track.into_iter().next()?),
                previous,
                upcoming,
                playing: true,
                position: at,
                duration: Duration::from_millis(chosen.duration_ms),
                stamp: Some(SystemTime::now()),
                ..Snapshot::default()
            }),
            songs: known,
            began,
            takes: true,
            slug,
        })))
    }
}
