//! The devices of a service's own network, such as Spotify Connect, on the stage of the listener's Sonora
//! apps. Each account with such a network has the phone listed there, and what its other devices play shows
//! in place of the phone's player just as the player of another Sonora app does.
//!
//! The network hears of the phone while music of its account is here. An order for one of its devices goes to
//! the network, and what the network asks of the phone comes in through [`Handle::hear`].

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};

use logic::connect::jumped;
use music::connect::{Command as Ordered, Device as Listed, Event, Request, Roster};
use music::{Contributor, credentials};

use super::*;
use crate::connect::{Network, SPOTIFY};

/// The network whose reports say when a device was paused. Any other dates them to the moment they were read.
const DATED: &str = SPOTIFY;
/// How long ago a device may have been paused for the phone to show it without having heard it play.
const LATELY: Duration = Duration::from_secs(10 * 60);

/// The network of one account, as the phone knows it.
pub(super) struct Joined {
    network: Arc<Network>,
    kind: String,
    login: Login,
    /// Whether the phone is one of its devices right now.
    member: bool,
    /// Which of the network's connections heard of the player here.
    line: u64,
    roster: Roster,
    /// What the network was told of the player here last.
    told: Option<Arc<Snapshot>>,
    /// Whether the phone has yet to learn that nothing plays elsewhere since it joined. Until then a paused
    /// song here is not told, since that would take playback from another device.
    fresh: bool,
    /// The device that was last heard playing.
    played: Option<String>,
    /// The song on another device that is being read, and those that could not be.
    reading: Option<String>,
    unreadable: HashSet<String>,
}

/// One device of a network and the way to it.
pub(super) struct Way {
    slug: String,
    device: String,
    pub network: Arc<Network>,
}

/// Whether `id` is a device of a service's own network. The Sonora account counts its devices up from zero.
pub(super) fn is_native(id: i64) -> bool {
    id < 0
}

/// What the stage calls the `device` of the account `slug`, which is the same every time.
fn id_of(slug: &str, device: &str) -> i64 {
    let mut hash = DefaultHasher::new();
    (slug, device).hash(&mut hash);
    -((hash.finish() >> 1) as i64) - 1
}

impl Way {
    fn control(&self, command: Ordered) {
        let device = self.device.clone();
        self.network.send(Request::Control(device, command));
    }

    pub fn start(&self, start: Start) {
        self.control(Ordered::Start(start));
    }

    /// Has the device go on with `start`. The network moves the music by itself when it `has` it already.
    pub fn take_over(&self, start: Start, has: bool) {
        match has {
            true => self.network.send(Request::Transfer(self.device.clone())),
            false => self.start(start),
        }
    }

    pub fn enqueue(&self, rows: &[QueuedTrack]) {
        for row in rows {
            self.control(Ordered::Enqueue {
                id: row.id.clone(),
                added_by: None,
            });
        }
    }

    /// Passes on an order that leaves the queue as it is. `now` is what plays there.
    fn order(&self, now: Option<&Snapshot>, order: Order) {
        self.control(match order {
            Order::Resume => Ordered::Play,
            Order::Pause => Ordered::Pause,
            Order::Next => Ordered::Next,
            Order::Previous => Ordered::Previous,
            Order::Seek { position_ms } => Ordered::Seek(Duration::from_millis(position_ms)),
            Order::Shuffle { on } => Ordered::Shuffle(on.into()),
            Order::Repeat { repeat } => Ordered::Repeat(sonora::repeat_here(repeat)),
            Order::Volume { percent } => Ordered::Volume(f32::from(percent) / 100.),
            Order::Jump { place, uid, .. } => {
                if let Some(now) = now {
                    self.jump(now, place, uid.as_deref());
                }
                return;
            }
            _ => return,
        });
    }

    fn jump(&self, now: &Snapshot, place: usize, uid: Option<&str>) {
        let ahead = now.upcoming.get(place);
        let played = || {
            let mut rows = now.previous.iter().rev();
            rows.find(|row| Some(row.uid.as_str()) == uid)
        };
        let Some(row) = ahead.or_else(played) else {
            return;
        };
        if self.network.jumps() {
            return self.network.send(Request::Jump {
                device: self.device.clone(),
                track: row.clone(),
                forward: ahead.is_some(),
            });
        }
        if let Some(state) = jumped(now, row, ahead.is_some()) {
            self.start(Start {
                state: Arc::new(state.handed_over()),
                preserve_queue: true,
                restart: true,
            });
        }
    }
}

impl State {
    /// The way to the device `id`, or nothing for a Sonora app.
    pub(super) fn way(&self, id: i64) -> Option<Way> {
        if !is_native(id) {
            return None;
        }
        self.networks.iter().find_map(|(slug, joined)| {
            let device = joined
                .devices()
                .find(|device| id_of(slug, &device.id) == id)?;
            Some(Way {
                slug: slug.clone(),
                device: device.id.clone(),
                network: joined.network.clone(),
            })
        })
    }

    /// Whether the network behind `way` has the music of `source`, which is the phone without one.
    pub(super) fn has_music(&self, way: &Way, source: Option<i64>, provider: &str) -> bool {
        match source {
            None => {
                let joined = self.networks.get(&way.slug);
                provider == way.slug && joined.is_some_and(|joined| joined.told.is_some())
            }
            Some(source) => (self.way(source)).is_some_and(|source| source.slug == way.slug),
        }
    }

    /// Whether no network has both of the devices `a` and `b`.
    pub(super) fn are_apart(&self, a: i64, b: i64) -> bool {
        let slug = |id| self.way(id).map(|way| way.slug);
        slug(a) != slug(b)
    }

    /// The Sonora app that has the music.
    pub(super) fn leading_app(&self) -> Option<i64> {
        let (leader, _) = self.playing_elsewhere()?;
        (!is_native(leader.id)).then_some(leader.id)
    }

    /// What the networks call the phone, so that no other Sonora app lists it twice.
    pub(super) fn listed_as(&self) -> Vec<String> {
        let joined = self.networks.values().filter(|joined| joined.member);
        joined
            .filter_map(|joined| Some(sonora::listing(&joined.kind, &joined.network.device()?)))
            .collect()
    }
}

impl Joined {
    fn new(slug: &str, login: Login, network: Arc<Network>) -> Self {
        Self {
            network,
            kind: credentials::kind(slug).to_owned(),
            login,
            member: false,
            line: 0,
            roster: Roster::default(),
            told: None,
            fresh: true,
            played: None,
            reading: None,
            unreadable: HashSet::new(),
        }
    }

    fn devices(&self) -> impl Iterator<Item = &Listed> {
        let holder = self.roster.elsewhere.as_ref().map(|there| &there.device);
        let missing = holder.filter(|holder| {
            let mut listed = self.roster.devices.iter();
            listed.all(|device| device.id != holder.id)
        });
        self.roster.devices.iter().chain(missing)
    }

    /// Whether what another device holds is worth showing. A song paused long ago is not.
    fn is_current(&self, there: &music::connect::Elsewhere) -> bool {
        let heard = self.played.as_ref() == Some(&there.device.id);
        let age = there.state.stamp.and_then(|stamp| stamp.elapsed().ok());
        let lately = self.kind == DATED && age.is_some_and(|age| age < LATELY);
        there.state.playing || heard || lately
    }

    /// Tells the network what the phone plays or paused, or that it has nothing of this account.
    fn publish(&mut self, now: Option<Arc<Snapshot>>) {
        let same = match (&self.told, &now) {
            (Some(told), Some(now)) => now.change(told).is_none(),
            (None, None) => true,
            _ => false,
        };
        if same || !self.member {
            return;
        }
        match &now {
            Some(now) if now.playing => self.fresh = false,
            Some(_) if self.fresh => return,
            _ => {}
        }
        self.told.clone_from(&now);
        self.network.send(Request::Publish(now));
    }

    /// Lets the network hear of a paused song here even while another device has playback.
    pub(super) fn allow_claim(&mut self) {
        self.fresh = false;
    }

    /// Starts over, as after a connection that was closed or is a new one.
    fn reset(&mut self) {
        (self.fresh, self.told) = (true, None);
        (self.roster, self.reading) = (Roster::default(), None);
    }
}

impl Stage {
    /// Sends `order` to the device `id`, over the network of its service when it has a `way` there.
    pub(super) fn order(&self, way: Option<&Way>, id: i64, now: Option<&Snapshot>, order: Order) {
        match way {
            Some(way) => way.order(now, order),
            // a device of a network that is gone by now
            None if is_native(id) => {}
            None => self.outbox.send(Errand::Order(id, order)),
        }
    }

    /// Has the Sonora app in `away` change its queue to `upcoming` with `order`. The network of a service has
    /// no such order.
    pub(super) fn edit_there(
        &self,
        state: &mut State,
        away: &Away,
        order: Order,
        upcoming: Vec<QueuedTrack>,
    ) {
        if is_native(away.there.id) {
            return;
        }
        self.outbox.send(Errand::Order(away.there.id, order));
        state.edit(&away.there.state, upcoming);
    }

    /// Takes up the networks of the accounts that are signed in and drops those of the others.
    pub(in crate::player) fn join_networks(&self) {
        let _inside = self.runtime.enter();
        let mut state = self.state();
        let mut before = std::mem::take(&mut state.networks);
        for (slug, login) in self.accounts.logins() {
            let Some(network) = self.accounts.devices(&slug) else {
                continue;
            };
            let known = before.remove(&slug);
            let known = known.filter(|joined| Arc::ptr_eq(&joined.network, &network));
            let mut joined = known.unwrap_or_else(|| Joined::new(&slug, login.clone(), network));
            joined.login = login;
            state.networks.insert(slug, joined);
        }
        for slug in before.into_keys() {
            if slug == SPOTIFY {
                self.accounts.jams.joined(false);
            }
            state.hear(Some(slug.clone()), None);
            state.playing_there.remove(&Some(slug));
        }
        self.gather(&mut state);
        self.look_after_networks(&mut state);
        drop(state);
        self.accounts.jams.announce();
    }

    /// Takes in whether the phone is to be there for other devices at all, and whether the app is in front.
    pub fn wake(&self, awake: bool, front: bool) {
        let mut state = self.state();
        if (state.awake, state.front) == (awake, front) {
            return;
        }
        (state.awake, state.front) = (awake, front);
        self.look_after_networks(&mut state);
        drop(state);
        self.accounts.jams.announce();
        self.show();
    }

    /// Takes in that the listener changed whether and how the networks list the phone.
    pub fn listing_changed(&self) {
        self.look_after_networks(&mut self.state());
        self.accounts.jams.announce();
        self.show();
    }

    /// Joins the networks that are wanted right now and leaves the others, since each keeps a connection open.
    /// In the background only the one with the music that plays is wanted.
    pub(super) fn look_after_networks(&self, state: &mut State) {
        let _inside = self.runtime.enter();
        let own = self.own();
        let line = own.line.as_ref().map(|line| line.slug.clone());
        let plays = state.held && own.playback.wants_play();
        drop(own);
        let (awake, front) = (state.awake, state.front);
        let settings = &self.accounts.settings;
        let mut changed = Vec::new();
        for (slug, joined) in &mut state.networks {
            let used = front || !plays || line.as_ref() == Some(slug);
            let wanted = awake && used && settings.joins(&joined.kind);
            let member = joined.network.join(wanted, settings.naming(&joined.kind));
            let line = joined.network.line();
            if (member, line) != (joined.member, joined.line) {
                (joined.member, joined.line) = (member, line);
                joined.reset();
                changed.push(slug.clone());
            }
        }
        if !changed.is_empty() {
            for slug in changed {
                if slug == SPOTIFY {
                    self.join_jams(state);
                }
                state.hear(Some(slug), None);
            }
            self.gather(state);
        }
        self.publish(state);
        self.introduce(state);
    }

    /// Takes in that Jams came or went with the network of Spotify. The app hears of it once the stage is not
    /// locked any more.
    fn join_jams(&self, state: &State) {
        let joined = state.networks.get(SPOTIFY);
        let joined = joined.filter(|joined| joined.member);
        let asked = self.accounts.jams.joined(joined.is_some());
        if let Some((joined, link)) = joined.zip(asked) {
            joined.network.send(Request::Peek(link));
        }
    }

    /// Has Spotify move the music of `source` here when it belongs to a Jam, which then goes on with the phone.
    pub(super) fn passes_jam(&self, state: &State, source: Option<i64>) -> bool {
        let way = source.and_then(|source| state.way(source));
        let Some(way) = way.filter(|way| way.slug == SPOTIFY && self.accounts.jams.is_on()) else {
            return false;
        };
        if let Some(phone) = way.network.device() {
            way.network.send(Request::Transfer(phone));
        }
        true
    }

    /// Tells every network what it is to know of the player here.
    pub(super) fn publish(&self, state: &mut State) {
        let own = self.own();
        let here = state.held && state.starting.is_none();
        let line = own.line.clone().filter(|_| here);
        let volume = own.volume.map_or(1., |percent| f32::from(percent) / 100.);
        drop(own);
        for (slug, joined) in &mut state.networks {
            let line = line.as_ref().filter(|line| line.slug == *slug);
            joined.publish(line.map(|line| {
                Arc::new(Snapshot {
                    volume,
                    ..(*line.state).clone()
                })
            }));
        }
    }

    /// Pauses the device on the stage when it is one of a service's own network, since the music is here now.
    /// The Sonora apps hear of that through the account.
    pub(super) fn silence(&self, state: &State) {
        let there = state.told().map(|(there, _)| there);
        let there = there.filter(|there| there.state.playing);
        if let Some(way) = there.and_then(|there| state.way(there.id)) {
            way.control(Ordered::Pause);
        }
    }

    /// Lists the devices of the networks behind the Sonora apps. One that is a Sonora app itself is listed
    /// already.
    pub(super) fn gather(&self, state: &mut State) {
        state
            .companions
            .retain(|companion| !is_native(companion.id));
        let mut devices = Vec::new();
        for (slug, joined) in &state.networks {
            let holder = joined.roster.elsewhere.as_ref();
            let holder = holder.map(|there| there.device.id.as_str());
            for device in joined.devices() {
                let twin =
                    |app: &Companion| app.is_listed(&joined.kind, std::slice::from_ref(device));
                if state.companions.iter().any(twin) {
                    continue;
                }
                devices.push(Companion {
                    id: id_of(slug, &device.id),
                    device: device.clone(),
                    about: Some(About {
                        logins: vec![joined.login.clone()],
                        idle: holder != Some(device.id.as_str()),
                        ..About::default()
                    }),
                });
            }
        }
        state.companions.extend(devices);
    }

    /// Takes in which devices the network of the account `slug` has and what one of them plays.
    pub(super) fn reported(&self, slug: &str, roster: Roster) {
        let mut state = self.state();
        let Some(joined) = state.networks.get(slug) else {
            return;
        };
        if !joined.network.is_member() || joined.network.line() != joined.line {
            self.look_after_networks(&mut state);
        }
        let joined = state.networks.get_mut(slug);
        let Some(joined) = joined.filter(|joined| joined.member) else {
            drop(state);
            self.accounts.jams.announce();
            return self.show();
        };
        joined.fresh &= roster.elsewhere.is_some();
        joined.roster = roster;
        self.read_there(&mut state, slug);
        self.take_in(&mut state, slug);
        drop(state);
        self.accounts.jams.announce();
        self.show();
    }

    /// Shows what another device of the account `slug` holds, unless its song is still being read.
    fn take_in(&self, state: &mut State, slug: &str) {
        self.gather(state);
        let source = Some(slug.to_owned());
        let Some(joined) = state.networks.get_mut(slug) else {
            return;
        };
        let there = joined.roster.elsewhere.clone();
        let there = there.filter(|there| there.state.track.is_some() && joined.is_current(there));
        if there.is_some() && joined.reading.is_some() {
            return;
        }
        if let Some(there) = there.as_ref().filter(|there| there.state.playing) {
            joined.played = Some(there.device.id.clone());
        }
        let (kind, login) = (joined.kind.clone(), joined.login.clone());
        // what a Sonora app plays is told by that app
        let there = there
            .map(|there| (id_of(slug, &there.device.id), there))
            .filter(|(id, _)| state.companion(*id).is_some());
        let play = there.as_ref().and_then(|(id, there)| {
            let song = current_id(&there.state)?.to_owned();
            there.state.playing.then_some((*id, song))
        });
        if let Some((id, there)) = &there {
            self.arrived(state, *id, there.state.playing);
        }
        self.make_way(state, source.clone(), play, false);
        let word = there.map(|(id, mut there)| {
            // some speakers keep telling the length of the song they played before
            let song = current_id(&there.state).and_then(|song| self.track(slug, song));
            if let Some(song) = song.filter(|song| !song.duration.is_zero()) {
                Arc::make_mut(&mut there.state).duration = song.duration;
            }
            let volume = sonora::percent(there.device.volume);
            let there = There {
                id,
                device: there.device,
                provider: kind,
                login: Some(login),
                lyrics: None,
                state: there.state,
                began: None,
                title: String::new(),
                tracks: HashMap::new(),
            };
            (there, Some(volume))
        });
        state.hear(source, word);
        state.settle();
        self.look_up(state);
        self.publish(state);
    }

    /// Reads the song another device plays when the phone does not know it, since the network only tells its
    /// id. What played there before stays on show until then.
    fn read_there(&self, state: &mut State, slug: &str) {
        let Some(joined) = state.networks.get_mut(slug) else {
            return;
        };
        let there = joined.roster.elsewhere.as_ref();
        let song = there.and_then(|there| current_id(&there.state));
        let unknown =
            |id: &&str| self.track(slug, id).is_none() && !joined.unreadable.contains(*id);
        let song = song.filter(unknown).map(str::to_owned);
        if joined.reading == song {
            return;
        }
        joined.reading.clone_from(&song);
        let (Some(stage), Some(id)) = (self.itself.upgrade(), song) else {
            return;
        };
        let slug = slug.to_owned();
        self.runtime.spawn(async move {
            let read = crate::guard::caught(async {
                let signed = timeout(PATIENCE, stage.accounts.arrived(&slug)).await??;
                signed.api.tracks_by_id(std::slice::from_ref(&id)).await
            });
            match read.await {
                Ok(songs) => {
                    let songs = songs.into_values().collect();
                    stage.accounts.remember(&slug, songs);
                }
                Err(error) => log::warn!("connect: cannot read what a device plays: {error:#}"),
            }
            let known = stage.track(&slug, &id).is_some();
            let mut state = stage.state();
            let Some(joined) = state.networks.get_mut(&slug) else {
                return;
            };
            if !known {
                joined.unreadable.insert(id.clone());
            }
            if joined.reading.as_ref() != Some(&id) {
                return;
            }
            joined.reading = None;
            stage.take_in(&mut state, &slug);
            drop(state);
            stage.show();
        });
    }

    /// Takes in that the `device` of the account `slug` did not take the music.
    fn refused(&self, slug: &str, device: &str) {
        let mut state = self.state();
        let id = id_of(slug, device);
        let name = state.companion(id).map(|known| known.device.name.clone());
        let moving = state.moving.take_if(|moving| moving.to == id);
        drop(state);
        self.show();
        if let Some(device) = name.filter(|_| moving.is_some()) {
            self.listener.problem(Problem::DeviceLost { device });
        }
    }

    /// Whether what the network of the account `slug` asks is about the player here.
    fn is_about(&self, slug: &str) -> bool {
        let state = self.state();
        let own = self.own();
        state.starting.is_some() || own.line.as_ref().is_some_and(|line| line.slug == slug)
    }

    /// Takes in that another device of the account `slug` has playback now.
    fn released(&self, slug: &str) {
        if !self.is_about(slug) {
            return;
        }
        let mut state = self.state();
        if !state.held {
            return;
        }
        self.let_go(&mut state);
        drop(state);
        self.show();
    }

    /// Takes playback for music of the account `slug` that its network sent here and stopped elsewhere.
    fn receives(&self, slug: &str) {
        let mut state = self.state();
        state.hear(Some(slug.to_owned()), None);
        self.expect(&mut state);
    }
}

impl Handle {
    /// Takes in what the network of the account `slug` tells.
    pub fn hear(&self, slug: &str, event: Event) {
        match event {
            Event::Roster(roster) => self.stage.reported(slug, roster),
            Event::Command(command) => self.carry_out(slug, command),
            Event::TransferFailed(device) => self.stage.refused(slug, &device),
            event => {
                let people = matches!(event, Event::Jam(_));
                self.accounts.jams.hear(event);
                if people {
                    self.send_own(Command::Credited);
                }
            }
        }
    }

    /// Does what another device of the account `slug` asks of the player here.
    fn carry_out(&self, slug: &str, command: Ordered) {
        match command {
            Ordered::Start(start) => return self.start_here(slug, start),
            Ordered::Released => return self.stage.released(slug),
            Ordered::Volume(level) => {
                let percent = sonora::percent(level);
                self.stage.outbox.loudness.send_replace(percent);
                return;
            }
            _ if !self.stage.is_about(slug) => return,
            _ => {}
        }
        self.send_own(match command {
            Ordered::Play => Command::Resume,
            Ordered::Pause => Command::Pause,
            Ordered::Next => Command::Next,
            Ordered::Previous => Command::Previous,
            Ordered::SelectQueue(uid) => Command::Jump(uid),
            Ordered::Seek(at) => Command::Seek(at),
            Ordered::Shuffle(mode) => Command::Shuffle(mode.shuffles()),
            Ordered::Repeat(repeat) => Command::Repeat(repeated(repeat)),
            Ordered::Autoplay(on) => Command::Autoplay(on),
            Ordered::Enqueue { id, added_by } => return self.queue_here(slug, id, added_by),
            Ordered::SetQueue { upcoming } => Command::Rearrange {
                slug: slug.to_owned(),
                upcoming,
                read: None,
            },
            Ordered::Start(_) | Ordered::Released | Ordered::Volume(_) => return,
        });
    }

    /// Plays what another device of the account `slug` sent here.
    fn start_here(&self, slug: &str, start: Start) {
        if !start.restart {
            let upcoming = start.state.upcoming.clone();
            return self.carry_out(slug, Ordered::SetQueue { upcoming });
        }
        self.stage.receives(slug);
        if start.preserve_queue && start.state.track.is_some() {
            let handed = Handed {
                songs: self.stage.known(slug, &start.state),
                state: start.state,
                began: None,
                takes: true,
                slug: slug.to_owned(),
            };
            return self.send_own(Command::Receive(Box::new(handed)));
        }
        let (handle, slug, number) = (self.clone(), slug.to_owned(), self.claim());
        self.stage.runtime.spawn(async move {
            let state = start.state.clone();
            let read = crate::guard::caught(async {
                let signed = timeout(PATIENCE, handle.accounts.arrived(&slug)).await??;
                let known = handle.stage.known(&slug, &state);
                let (api, features) = (signed.api.clone(), signed.features.clone());
                let name = async {
                    let Some(Collection::Playlist(id)) = &state.context else {
                        return None;
                    };
                    Some(signed.api.playlist(id).await.ok()?.playlist.name)
                };
                let loaded = logic::connect::load(api, features, start, known, None);
                let (loaded, name) = tokio::join!(loaded, name);
                let (tracks, index, ..) = loaded?;
                Ok((tracks, index, name))
            });
            match read.await {
                Ok(read) if handle.holds(number) => handle.play_sent(slug, &state, read),
                Ok(_) => {}
                Err(error) => {
                    log::warn!("connect: cannot read what a device started here: {error:#}");
                    handle.stage.listener.problem(Problem::Unavailable);
                }
            }
        });
    }

    /// Plays the collection in `state`, whose songs were read with its name.
    fn play_sent(
        &self,
        slug: String,
        state: &Snapshot,
        (tracks, index, name): (Vec<music::Track>, usize, Option<String>),
    ) {
        let context = state.context.as_ref();
        let origin = context.map(|context| handed::called(context, state, tracks.get(index), name));
        let shuffled = state.shuffle.is_some_and(Shuffle::shuffles);
        if let Some(mode) = state.shuffle {
            self.send_own(Command::Shuffle(mode.shuffles()));
        }
        if let Some(repeat) = state.repeat {
            self.send_own(Command::Repeat(repeated(repeat)));
        }
        self.send_own(match state.track.is_none() && shuffled {
            // any song may open it when the other device names none
            true => Command::PlayAny {
                slug,
                tracks,
                origin,
                shuffled,
                opener: None,
            },
            false => Command::Play {
                slug,
                tracks,
                index,
                origin,
            },
        });
        let at = state.live_position();
        if !at.is_zero() {
            self.send_own(Command::Seek(at));
        }
        if !state.playing {
            self.send_own(Command::Pause);
        }
    }

    /// Queues the song `id` behind those that were queued by hand, with who did it.
    fn queue_here(&self, slug: &str, id: String, added_by: Option<String>) {
        let (handle, slug) = (self.clone(), slug.to_owned());
        self.stage.runtime.spawn(async move {
            let read = crate::guard::caught(async {
                if let Some(track) = handle.stage.track(&slug, &id) {
                    return Ok(track);
                }
                let signed = timeout(PATIENCE, handle.accounts.arrived(&slug)).await??;
                signed.api.track(&id).await
            });
            let mut track = match read.await {
                Ok(track) => track,
                Err(error) => {
                    return log::warn!("connect: cannot read a song that was queued: {error:#}");
                }
            };
            // the listener may have gone on to something else while the song was read
            if !handle.stage.is_about(&slug) {
                return;
            }
            if let Some(person) = added_by {
                let person = Arc::new(Contributor::unnamed(person));
                track.meta.edit(|meta| meta.added_by = Some(person));
            }
            handle.send_own(Command::Place {
                slug,
                tracks: vec![track],
                origin: None,
                placement: QueuePlacement::End,
            });
        });
    }
}
