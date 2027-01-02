//! The listener's Sonora account, which stands apart from the accounts they play from. It signs the
//! phone in with a mailed code, keeps the history here and the one the account holds the same and
//! tells the account what plays. How the server is spoken to is the desktop's own crate.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use account::{GAP, Member, News, Now, Order, Refusal};
use anyhow::{Context as _, Result};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{Notify, watch};
use tokio::time::{sleep, timeout};

use crate::history::History;
use crate::library::Libraries;
use crate::player::far::{DeviceRow, Errand, Outbox, PATIENCE, Sent};
use crate::player::{Command, Playback};
use crate::settings::{Settings, source_name};
use crate::{CoreError, Sonora};

/// How long a change waits for the ones that follow it, so a run of them goes out at once.
const SETTLE: Duration = Duration::from_millis(300);
/// How long a sync that failed waits for another try, unless something asks for one before.
const AGAIN: Duration = Duration::from_secs(60);
/// How long a change of the favorites waits for the ones that follow it.
const LOVES_SETTLE: Duration = Duration::from_secs(10);
/// How long favorites that could not be sent wait for another try, unless something changes before.
const LOVES_AGAIN: Duration = Duration::from_secs(10 * 60);
/// How long a word for the other devices waits for another try. The network may just be changing.
const SOON: Duration = Duration::from_secs(3);
/// How long one such try waits for its answer.
const TRY: Duration = Duration::from_secs(5);
/// How often the other devices are told of this one over one connection before that waits for the next.
const TRIES: u8 = 5;
/// How long an order waits for a device that the account does not know at the moment. All of them have to
/// connect again once the server was restarted.
const RETURN: Duration = Duration::from_secs(10);
/// How often the clock of the device on the stage goes on.
const BEAT: Duration = Duration::from_secs(1);
/// How long the phone stays connected once it is silent and nobody looks at it, so another device can have it
/// play on.
const LINGER: Duration = Duration::from_secs(10 * 60);
/// How long the app has to be out of sight before its connection rests, so a short look at another app opens no new one.
const SETTLED: Duration = Duration::from_secs(30);
/// How often it looks whether either is over. A timer stands still while the phone sleeps.
const LOOK: Duration = Duration::from_secs(20);

/// The Sonora account the phone is signed in to.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SonoraAccount {
    /// What the listener goes by there.
    pub name: String,
    pub email: String,
    /// The address of their page.
    pub page: String,
    pub sync: HistorySync,
    /// Whether Sonora Remote is on, which [`Sonora::set_sonora_remote`] switches.
    pub remote: bool,
}

/// How the history here stands next to the one the account holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum HistorySync {
    Syncing,
    Synced,
    /// The server could not be reached. The changes are kept and go out once it is.
    Waiting,
}

/// How a step of the sign-in went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SonoraEntry {
    Done,
    BadEmail,
    BadServer,
    /// The server takes no new accounts.
    Closed,
    /// The code is wrong or ran out.
    WrongCode,
    /// Too much was asked in a short time.
    Busy,
    Unreachable,
}

/// Hears of the Sonora account. Called from a background thread.
#[uniffi::export(with_foreign)]
pub trait SonoraAccountWatcher: Send + Sync {
    /// The phone was signed in or out, the sync stands differently or Sonora Remote was switched.
    fn changed(&self);
    /// The history holds other plays than before, as those of another device.
    fn history_changed(&self);
    /// The phone was signed out from elsewhere.
    fn dismissed(&self);
    /// Something in the list of [`Sonora::device_rows`] changed.
    fn elsewhere(&self);
    /// Another device has the phone play at `percent` of its volume.
    fn volume(&self, percent: u8);
}

/// What the account may ask of the player.
pub(crate) struct Hands {
    /// Whether the network is paid for by the byte.
    pub metered: Box<dyn Fn() -> bool + Send + Sync>,
    /// Shows the other devices and takes their orders.
    pub player: crate::player::Handle,
}

struct State {
    member: Option<Arc<Member>>,
    sync: HistorySync,
    /// When the app last left the front. The phone may have slept since.
    left: Option<SystemTime>,
    /// Whether the phone was in use when that was last looked at.
    used: bool,
    /// When it was used last.
    rested: Option<SystemTime>,
}

/// Keeps the history of the phone and the account in step for as long as somebody is signed in.
pub(crate) struct Following {
    history: Arc<History>,
    state: Mutex<State>,
    /// Asks for a sync at once.
    due: Notify,
    /// Has the account told of a like that was taken back. Set at the start as well, since the last
    /// run may have ended before it was.
    unliked: Notify,
    /// Has a connection that broke opened again at once.
    hurry: Notify,
    /// What the player has to say to the other devices.
    outbox: Arc<Outbox>,
    /// Whether the app is in front, which is when the listener wants to see what other devices do.
    front: watch::Sender<bool>,
    /// When another device was last asked for something, until its answer is not waited for any more.
    asked: watch::Sender<Option<Instant>>,
    /// Counts the connections that were opened.
    opened: watch::Sender<u64>,
    /// Counts the sign-ins and sign-outs.
    members: watch::Sender<u64>,
    /// Whether Sonora Remote is on. Every connection is opened with or without it.
    remote: watch::Sender<bool>,
    /// Whether the account is told of the plays and favorites of the phone.
    scrobbles: watch::Sender<bool>,
    /// What moves the player.
    hands: OnceLock<Hands>,
    watcher: Mutex<Option<Arc<dyn SonoraAccountWatcher>>>,
}

impl Following {
    /// Takes up the sign-in of the last launch, with Sonora Remote and scrobbling on or off. It reads
    /// a small file.
    pub fn open(history: Arc<History>, outbox: Arc<Outbox>, remote: bool, scrobbles: bool) -> Self {
        history.store().share(scrobbles);
        let following = Self::of(history, account::restore(), outbox);
        following.remote.send_replace(remote);
        following.scrobbles.send_replace(scrobbles);
        following
    }

    fn of(history: Arc<History>, member: Option<Member>, outbox: Arc<Outbox>) -> Self {
        let signed_in = member.is_some();
        // A backup brings the log to another phone and leaves every sign-in behind.
        history.write("match the account", move |store| {
            match (signed_in, store.follows()?) {
                (true, false) => store.join(),
                (false, true) => store.leave(),
                _ => Ok(()),
            }
        });
        let following = Self {
            history,
            state: Mutex::new(State {
                member: member.map(Arc::new),
                sync: HistorySync::Syncing,
                left: None,
                used: false,
                rested: None,
            }),
            due: Notify::new(),
            unliked: {
                let unliked = Notify::new();
                unliked.notify_one();
                unliked
            },
            hurry: Notify::new(),
            outbox,
            front: watch::Sender::new(false),
            asked: watch::Sender::new(None),
            opened: watch::Sender::default(),
            members: watch::Sender::default(),
            remote: watch::Sender::new(true),
            scrobbles: watch::Sender::new(true),
            hands: OnceLock::new(),
            watcher: Mutex::default(),
        };
        following.sync_now();
        following
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn member(&self) -> Option<Arc<Member>> {
        self.state().member.clone()
    }

    /// Whether `member` is still the one signed in.
    fn holds(&self, member: &Arc<Member>) -> bool {
        self.state()
            .member
            .as_ref()
            .is_some_and(|held| Arc::ptr_eq(held, member))
    }

    fn tell_app(&self, tell: impl FnOnce(&dyn SonoraAccountWatcher)) {
        let watcher = self
            .watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(watcher) = watcher {
            tell(&*watcher);
        }
    }

    fn stand(&self, sync: HistorySync) {
        if std::mem::replace(&mut self.state().sync, sync) != sync {
            self.tell_app(|watcher| watcher.changed());
        }
    }

    /// Asks the account at once for what other devices did.
    pub fn sync_now(&self) {
        self.due.notify_one();
    }

    /// Takes in that the phone has a network again or another one.
    pub fn reconnected(&self) {
        account::reconnect();
        self.hurry.notify_one();
        self.sync_now();
    }

    /// Takes in whether the app is in front.
    pub fn come_to_front(&self, front: bool) {
        let before = *self.front.borrow();
        if front && !before {
            // The system may have cut the connection of an app that was away. This goes first, so it
            // does not reach the connection that being in front opens.
            let left = self.state().left.take();
            match left.is_some_and(|left| left.elapsed().is_ok_and(|away| away < GAP)) {
                true => self.sync_now(),
                false => self.reconnected(),
            }
        }
        self.front.send_replace(front);
        if before && !front {
            self.state().left = Some(SystemTime::now());
        }
    }

    /// Switches Sonora Remote on or off. The history is kept in step either way.
    pub fn share_playback(&self, on: bool) {
        // before the connection opens, which has the others pause for a phone that plays
        if let Some(stage) = self.stage() {
            stage.take_part(on);
        }
        if self.remote.send_replace(on) != on {
            self.sync_now();
            self.tell_app(|watcher| watcher.changed());
        }
    }

    /// Switches whether the account is told of the plays and favorites of the phone. What plays right now
    /// still reaches friends and the other devices, and the plays of those still come in.
    pub fn scrobble(&self, on: bool) {
        self.history.store().share(on);
        if self.scrobbles.send_replace(on) != on {
            self.sync_now();
        }
    }

    /// Takes what moves the player. Called once.
    pub fn take_hands(&self, hands: Hands) {
        hands.player.stage().take_part(*self.remote.borrow());
        self.hands.set(hands).ok();
    }

    /// Whether to be there for what other devices do. That is so while the app is in front or plays, while one
    /// of them was just asked for something from the lock screen, and for [`LINGER`] after that.
    fn wants_word(&self) -> bool {
        let plays = matches!(self.outbox.now.borrow().0, Now::Playing(_));
        let used = plays || *self.front.borrow() || self.asked.borrow().is_some();
        let mut state = self.state();
        if std::mem::replace(&mut state.used, used) && !used {
            state.rested = Some(SystemTime::now());
        }
        let rested = state.rested.map(|since| since.elapsed());
        // a clock that was set back says nothing
        used || rested.is_some_and(|rested| rested.is_ok_and(|rested| rested < LINGER))
    }

    /// Whether the connection is to wake the phone as rarely as it can, since nobody has looked at the app for [`SETTLED`].
    fn rests(&self) -> bool {
        let left = self.state().left;
        !*self.front.borrow()
            && left.is_some_and(|left| left.elapsed().is_ok_and(|away| away >= SETTLED))
    }

    /// Keeps a connection to the account open for as long as that is wanted, over which it tells what other
    /// devices do and asks this one. It would only cost battery after that.
    pub async fn listen(&self) {
        let mut now = self.outbox.now.subscribe();
        let mut front = self.front.subscribe();
        let mut asked = self.asked.subscribe();
        let mut members = self.members.subscribe();
        let mut remote = self.remote.subscribe();
        let mut followed = false;
        loop {
            members.borrow_and_update();
            let shares = *remote.borrow_and_update();
            let wanted = self.wants_word();
            let rests = self.rests();
            let member = self.member();
            if let Some(stage) = self.stage() {
                match (&member, wanted) {
                    // what was on its way here as the phone was signed out or Sonora Remote switched off
                    (None, _) => stage.forget(),
                    _ if !shares => stage.forget(),
                    // in this order, since a device that is out of reach may well play on
                    (Some(_), false) if followed => {
                        stage.connected(Vec::new());
                        stage.found(None);
                    }
                    _ => {}
                }
            }
            let member = member.filter(|_| wanted);
            followed = member.is_some();
            let follow = async {
                let Some(member) = &member else {
                    return std::future::pending().await;
                };
                let hear = |news| {
                    if self.holds(member) {
                        self.hear(news);
                    }
                };
                account::follow(member, "phone", shares, rests, &self.hurry, hear).await;
                // the sync finds out by itself that the sign-in ended
                self.sync_now();
                std::future::pending::<()>().await
            };
            let changed = async {
                loop {
                    let told = tokio::select! {
                        told = members.changed() => return told.is_ok(),
                        told = remote.changed() => return told.is_ok(),
                        told = front.changed() => told,
                        told = now.changed() => told,
                        told = asked.changed() => told,
                        () = sleep(LOOK), if wanted => Ok(()),
                    };
                    if told.is_err() {
                        return false;
                    }
                    if self.wants_word() != wanted || self.rests() != rests {
                        return true;
                    }
                }
            };
            tokio::select! {
                // a phone that is looked at again calls for a new connection too, which is not to be one that rests
                biased;
                goes_on = changed => if !goes_on {
                    return;
                },
                () = follow => {}
            }
        }
    }

    fn stage(&self) -> Option<&crate::player::far::Stage> {
        Some(self.hands.get()?.player.stage())
    }

    /// Takes in what the account tells.
    fn hear(&self, news: News) {
        match news {
            News::Open => {
                if let Some(stage) = self.stage() {
                    stage.opened();
                }
                self.opened.send_modify(|count| *count += 1);
                self.sync_now();
                // the account may have forgotten what plays here
                self.outbox
                    .now
                    .send_if_modified(|(now, _)| *now != Now::Over);
            }
            News::History => self.sync_now(),
            News::Elsewhere(found) => {
                let Some(hands) = self.hands.get() else {
                    return;
                };
                hands.player.stage().found(found.map(|found| *found));
                if *self.front.borrow()
                    && let Some((slug, id)) = hands.player.stage().song()
                    && !(hands.metered)()
                {
                    // in case the listener goes on with it here
                    hands.player.send_own(Command::Warm { slug, id });
                }
            }
            News::Devices(devices) => {
                if let Some(stage) = self.stage() {
                    stage.connected(devices);
                }
            }
            News::Order(order) => {
                if let Order::Volume { percent } = *order {
                    self.tell_app(|watcher| watcher.volume(percent.min(100)));
                } else if let Some(hands) = self.hands.get() {
                    hands.player.obey(*order);
                }
            }
            // the phones show no friends
            News::Friends | News::Activity => {}
            News::Taken => {
                if let Some(stage) = self.stage() {
                    stage.taken();
                }
            }
        }
    }

    /// Takes what is meant for other devices to the account in its order, and has the clock of the one on
    /// the stage go on however slow the network is.
    pub async fn run_errands(&self, errands: &tokio::sync::Mutex<UnboundedReceiver<Sent>>) {
        let mut errands = errands.lock().await;
        let clock = async {
            loop {
                sleep(BEAT).await;
                self.beat();
            }
        };
        tokio::select! {
            () = self.send_errands(&mut errands) => {}
            () = clock => {}
        }
    }

    fn beat(&self) {
        self.asked
            .send_if_modified(|asked| asked.take_if(|at| at.elapsed() >= PATIENCE).is_some());
        if let Some(stage) = self.stage() {
            stage.tick();
        }
    }

    async fn send_errands(&self, errands: &mut UnboundedReceiver<Sent>) {
        let mut waiting = VecDeque::new();
        loop {
            if waiting.is_empty() {
                let Some(sent) = errands.recv().await else {
                    return;
                };
                waiting.push_back(sent);
            }
            while let Ok(sent) = errands.try_recv() {
                waiting.push_back(sent);
            }
            drop_overtaken(&mut waiting);
            if let (Some(sent), Some(member)) = (waiting.pop_front(), self.member()) {
                self.run_errand(&member, sent).await;
            }
        }
    }

    /// An order that fails for another reason than a device that is gone changes nothing, and what was
    /// foreseen of it runs out by itself. An errand is given up by then, since the listener would not
    /// expect it to be carried out any more.
    async fn run_errand(&self, member: &Member, (at, errand): Sent) {
        match errand {
            Errand::Take => {
                let wanted = || self.stage().is_none_or(|stage| stage.holds());
                let told = tokio::select! {
                    biased;
                    () = run_out(at) => {
                        if let Some(stage) = self.stage() {
                            stage.unheard();
                        }
                        false
                    }
                    told = take(member, wanted) => told,
                };
                if let Some(stage) = self.stage().filter(|_| told) {
                    stage.took();
                }
            }
            Errand::Order(to, order) => {
                if left(at).is_zero() {
                    return log::warn!("account: an order for another device waited too long");
                }
                // the answer comes over the connection, which may be closed in the background
                self.asked.send_replace(Some(Instant::now()));
                let sent = tokio::select! {
                    biased;
                    () = run_out(at) => {
                        account::reconnect();
                        return log::warn!("account: an order for another device took too long");
                    }
                    sent = deliver(member, to, order, || {
                        let waits = at.elapsed().is_ok_and(|waited| waited < RETURN);
                        waits && self.stage().is_some_and(|stage| stage.lists(to))
                    }) => sent,
                };
                let Err(error) = sent else { return };
                log::warn!("account: the other device cannot be reached: {error:#}");
                if let (Some(Refusal::Away), Some(stage)) = (Refusal::of(&error), self.stage()) {
                    stage.lost(to);
                }
            }
        }
    }

    /// Syncs whenever that is asked for and after every change made here.
    pub async fn keep_up(&self) {
        let settled = || async {
            self.history.edited().await;
            tokio::time::sleep(SETTLE).await;
        };
        loop {
            let failed = self.state().sync == HistorySync::Waiting;
            tokio::select! {
                () = self.due.notified() => {}
                () = settled() => {}
                () = tokio::time::sleep(AGAIN), if failed => {}
            }
            if let Some(member) = self.member() {
                self.sync(member).await;
            }
        }
    }

    /// Hands over what changed here and takes in what changed elsewhere. What fails stays noted in the
    /// log and goes out with the next one.
    async fn sync(&self, member: Arc<Member>) {
        let synced = account::sync(&member, self.history.store()).await;
        if !self.holds(&member) {
            return;
        }
        match synced {
            Ok(changed) => {
                self.stand(HistorySync::Synced);
                if changed {
                    self.tell_app(|watcher| watcher.history_changed());
                }
            }
            Err(error) if Refusal::of(&error) == Some(Refusal::SignedOut) => {
                self.part().await;
                self.tell_app(|watcher| watcher.dismissed());
            }
            Err(error) => {
                log::warn!("account: cannot sync the history: {error:#}");
                self.stand(HistorySync::Waiting);
            }
        }
    }

    /// Passes on what the player here has to say to the other devices for as long as the core runs.
    pub async fn pass_on(&self) {
        tokio::join!(
            account::pass_on(self.outbox.now.subscribe(), || self.member()),
            self.introduce(),
            self.tell_rows(),
        );
    }

    /// Tells the other devices about this one on every new connection and as that changes.
    async fn introduce(&self) {
        let mut about = self.outbox.about.subscribe();
        let mut opened = self.opened.subscribe();
        let mut tries = 0;
        loop {
            let told = tokio::select! {
                told = opened.changed() => told.map(|()| tries = TRIES),
                told = about.changed() => told.map(|()| tries = TRIES),
                () = sleep(SOON), if tries > 0 => Ok(()),
            };
            if told.is_err() {
                return;
            }
            // without a connection the account has nothing to keep it with
            let connects = *opened.borrow() > 0 && *self.remote.borrow();
            let Some(member) = self.member().filter(|_| connects) else {
                tries = 0;
                continue;
            };
            let news = about.borrow_and_update().clone();
            match timeout(TRY, account::introduce(&member, &news)).await {
                Ok(Ok(())) => tries = 0,
                failed => {
                    tries -= 1;
                    log::debug!("account: cannot tell of this device: {failed:?}");
                }
            }
        }
    }

    async fn tell_rows(&self) {
        let mut rows = self.outbox.rows.subscribe();
        let mut loudness = self.outbox.loudness.subscribe();
        loop {
            tokio::select! {
                told = rows.changed() => {
                    if told.is_err() {
                        return;
                    }
                    self.tell_app(|watcher| watcher.elsewhere());
                }
                told = loudness.changed() => {
                    if told.is_err() {
                        return;
                    }
                    let percent = *loudness.borrow_and_update();
                    self.tell_app(|watcher| watcher.volume(percent));
                }
            }
        }
    }

    /// Has the phone be there for the devices of the services' own networks as long as it is for the other
    /// Sonora apps.
    pub async fn attend(&self) {
        let mut now = self.outbox.now.subscribe();
        let mut front = self.front.subscribe();
        loop {
            let (awake, looked_at) = (self.wants_word(), *front.borrow_and_update());
            if let Some(stage) = self.stage() {
                stage.wake(awake, looked_at);
            }
            let told = tokio::select! {
                told = front.changed() => told,
                told = now.changed() => told,
                () = sleep(LOOK), if awake => Ok(()),
            };
            if told.is_err() {
                return;
            }
        }
    }

    /// Tells the account of the favorite songs of every service as they change, and of all of them after
    /// a sign-in and once scrobbling is switched on. What could not be sent goes out with a later change.
    pub async fn pass_on_favorites(&self, library: &Libraries) {
        let (mut changes, mut members) = (library.changes(), self.members.subscribe());
        let mut scrobbles = self.scrobbles.subscribe();
        let mut told: HashMap<String, Arc<Vec<music::Track>>> = HashMap::new();
        let mut failed = false;
        loop {
            let changed = tokio::select! {
                changed = changes.changed() => changed,
                changed = members.changed() => {
                    told.clear();
                    changed
                }
                changed = scrobbles.changed() => {
                    told.clear();
                    changed
                }
                () = self.unliked.notified() => Ok(()),
                () = tokio::time::sleep(LOVES_AGAIN), if failed => Ok(()),
            };
            if changed.is_err() {
                return;
            }
            // a like taken back at once is not worth telling of
            tokio::time::sleep(LOVES_SETTLE).await;
            changes.borrow_and_update();
            let Some(member) = self.member() else {
                continue;
            };
            let mut news = library.confirmed_favorites();
            news.retain(|(slug, songs)| {
                !(told.get(slug)).is_some_and(|told| Arc::ptr_eq(told, songs))
            });
            let favorites = (news.iter())
                .flat_map(|(_, songs)| songs.iter().filter_map(account::favorite))
                .collect();
            // also without news, since a like may have been taken back
            let sent = account::love(&member, self.history.store(), favorites).await;
            failed = sent.is_err();
            match sent {
                Ok(()) => told.extend(news),
                Err(error) => log::warn!("account: cannot send the favorites: {error:#}"),
            }
        }
    }

    /// Notes that the listener took back the like of `song`, for the account to hear with the next word
    /// of the favorites.
    pub fn unloved(&self, song: &music::Track, library: &Libraries) {
        let Some(song) = account::favorite(song) else {
            return;
        };
        let left: Vec<_> = (library.confirmed_favorites().iter())
            .flat_map(|(_, songs)| songs.iter().filter_map(account::favorite))
            .collect();
        if let Err(error) = self.history.store().unloved(&song, &left) {
            log::warn!("account: cannot note a like that was taken back: {error:#}");
        }
        self.unliked.notify_one();
    }

    /// Signs in with a mailed code. Everything the history here holds goes to the account, apart from
    /// what was played while scrobbling to it was off. That is on again before anyone hears of the sign-in.
    async fn enter(
        &self,
        settings: &Settings,
        server: &str,
        email: &str,
        code: &str,
        device: &str,
    ) -> Result<()> {
        let member = account::enter_as(server, email, code, device).await?;
        self.history.ask(|store| store.join()).await?;
        let kept = member.clone();
        tokio::task::spawn_blocking(move || account::keep(&kept))
            .await
            .context("the write stopped")??;
        settings.set_scrobbling_on(account::SCROBBLER, true);
        self.scrobble(true);
        {
            let mut state = self.state();
            state.member = Some(Arc::new(member));
            state.sync = HistorySync::Syncing;
        }
        self.members.send_modify(|count| *count += 1);
        self.sync_now();
        self.tell_app(|watcher| {
            watcher.changed();
            // The list shows the plays of every account on the phone from here on.
            watcher.history_changed();
        });
        Ok(())
    }

    /// Signs the phone out. What it played stays here and with the account.
    async fn leave(&self) {
        let Some(member) = self.part().await else {
            return;
        };
        if let Err(error) = account::leave(&member).await {
            log::warn!("account: cannot end the sign-in on the server: {error:#}");
        }
    }

    /// Forgets the sign-in here and takes the plays of other devices out of the history.
    async fn part(&self) -> Option<Arc<Member>> {
        let member = self.state().member.take()?;
        self.members.send_modify(|count| *count += 1);
        if let Some(stage) = self.stage() {
            stage.forget();
        }
        account::forget();
        if let Err(error) = self.history.ask(|store| store.leave()).await {
            log::warn!("account: cannot leave the account: {error:#}");
        }
        self.tell_app(|watcher| {
            watcher.changed();
            watcher.history_changed();
        });
        Some(member)
    }

    fn account(&self) -> Option<SonoraAccount> {
        let state = self.state();
        let member = state.member.as_ref()?;
        Some(SonoraAccount {
            name: member.name.clone(),
            email: member.email.clone(),
            page: member.page(),
            sync: state.sync,
            remote: *self.remote.borrow(),
        })
    }
}

/// Has the other devices pause. It tries again until they were told, for as long as that is `wanted`, and
/// answers whether they were.
async fn take(member: &Member, wanted: impl Fn() -> bool) -> bool {
    while wanted() {
        match timeout(TRY, account::take(member)).await {
            Ok(Ok(())) => return true,
            Ok(Err(error)) => {
                log::warn!("account: cannot pause the other devices: {error:#}");
                if Refusal::of(&error) == Some(Refusal::SignedOut) {
                    return false;
                }
                sleep(SOON).await;
            }
            Err(_) => {
                log::warn!("account: pausing the other devices took too long");
                account::reconnect();
            }
        }
    }
    false
}

/// Has the device `to` carry out `order`. It is asked again for as long as it is `expected` back, since an
/// order for a device that is not connected reaches nobody.
async fn deliver(
    member: &Member,
    to: i64,
    order: Order,
    expected: impl Fn() -> bool,
) -> anyhow::Result<()> {
    loop {
        let sent = account::order(member, to, order.clone()).await;
        let away = |error: &anyhow::Error| Refusal::of(error) == Some(Refusal::Away);
        if !sent.as_ref().is_err_and(away) || !expected() {
            return sent;
        }
        sleep(BEAT).await;
    }
}

/// How long an errand from `at` may still take. A clock that was set back says nothing.
fn left(at: SystemTime) -> Duration {
    PATIENCE.saturating_sub(at.elapsed().unwrap_or_default())
}

/// Comes back once an errand from `at` has taken too long. A timer stands still while the phone sleeps,
/// so it looks at the clock of the day every now and then.
async fn run_out(at: SystemTime) {
    loop {
        let left = left(at);
        if left.is_zero() {
            return;
        }
        sleep(left.min(BEAT)).await;
    }
}

/// Drops the orders from before the phone took playback. One that went out after that would have another
/// device play along. Of the volumes a slider passed only the last one of a device goes out.
fn drop_overtaken(waiting: &mut VecDeque<Sent>) {
    let taken = |(_, errand): &Sent| matches!(errand, Errand::Take);
    if let Some(last) = waiting.iter().rposition(taken) {
        waiting.drain(..last);
    }
    let mut set = HashSet::new();
    let mut keep: Vec<bool> = waiting
        .iter()
        .rev()
        .map(|(_, errand)| match errand {
            Errand::Order(to, Order::Volume { .. }) => set.insert(*to),
            _ => true,
        })
        .collect();
    waiting.retain(|_| keep.pop().unwrap_or(true));
}

/// What a failed step of the sign-in tells the listener.
fn entry(outcome: Result<()>) -> SonoraEntry {
    let Err(error) = outcome else {
        return SonoraEntry::Done;
    };
    log::warn!("account: cannot sign in: {error:#}");
    match Refusal::of(&error) {
        Some(Refusal::BadAddress) => SonoraEntry::BadEmail,
        Some(Refusal::Closed) => SonoraEntry::Closed,
        Some(Refusal::WrongCode | Refusal::Expired) => SonoraEntry::WrongCode,
        Some(Refusal::Busy) => SonoraEntry::Busy,
        Some(Refusal::SignedOut | Refusal::NotAServer | Refusal::Away) | None => {
            SonoraEntry::Unreachable
        }
    }
}

#[uniffi::export]
impl Sonora {
    /// The Sonora account the phone is signed in to.
    pub fn sonora_account(&self) -> Option<SonoraAccount> {
        self.following.account()
    }

    /// Reads the picture of the signed-in Sonora account, when its server makes it available.
    pub async fn sonora_account_avatar(&self) -> Result<Option<String>, CoreError> {
        let following = self.following.clone();
        self.run(async move {
            let Some(member) = following.member() else {
                return Ok(None);
            };
            let profile = account::refresh(&member).await?;
            Ok(following
                .holds(&member)
                .then(|| profile.picture())
                .flatten())
        })
        .await
    }

    /// Tells `watcher` of the Sonora account from now on.
    pub fn watch_sonora_account(&self, watcher: Arc<dyn SonoraAccountWatcher>) {
        *self
            .following
            .watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(watcher);
    }

    /// Has the server mail a code to `email`. An empty `server` means the official one.
    pub async fn ask_sonora_code(
        &self,
        server: String,
        email: String,
    ) -> Result<SonoraEntry, CoreError> {
        let email = email.trim().to_owned();
        if email.is_empty() {
            return Ok(SonoraEntry::BadEmail);
        }
        let Some(server) = account::address(&server) else {
            return Ok(SonoraEntry::BadServer);
        };
        self.run(async move { Ok(entry(account::ask(&server, &email).await)) })
            .await
    }

    /// Signs the phone in with the code mailed to `email`. `device` is what the listener knows this
    /// phone by in the list of their devices. Scrobbling to the account is on from then on, until
    /// [`Sonora::set_scrobbler`] switches it off.
    pub async fn enter_sonora_account(
        &self,
        server: String,
        email: String,
        code: String,
        device: String,
    ) -> Result<SonoraEntry, CoreError> {
        let Some(server) = account::address(&server) else {
            return Ok(SonoraEntry::BadServer);
        };
        let code: String = code.split_whitespace().collect();
        if code.is_empty() {
            return Ok(SonoraEntry::WrongCode);
        }
        let (following, accounts) = (self.following.clone(), self.accounts.clone());
        self.run(async move {
            Ok(entry(
                following
                    .enter(&accounts.settings, &server, email.trim(), &code, &device)
                    .await,
            ))
        })
        .await
    }

    /// Signs the phone out of the Sonora account.
    pub async fn leave_sonora_account(&self) -> Result<(), CoreError> {
        let following = self.following.clone();
        self.run(async move {
            following.leave().await;
            Ok(())
        })
        .await
    }

    /// Says whether the app is in front. While it is, while it plays and for a while after that, the Sonora
    /// account tells at once what other devices do. Changes made here always go out by themselves.
    pub fn follow_sonora_account(&self, front: bool) {
        self.following.come_to_front(front);
    }

    /// Switches Sonora Remote, by which the listener's devices share one playback and control each other. A phone
    /// without it plays by itself: the others neither see it nor what plays here. Friends still do, and the
    /// history is kept in step either way.
    pub fn set_sonora_remote(&self, on: bool) {
        self.accounts.settings.set_remote(on);
        self.following.share_playback(on);
    }

    /// The places the music can play at, this phone first. Empty while no other Sonora app of the
    /// listener is connected and while Sonora Remote is off. [`SonoraAccountWatcher::elsewhere`] tells when it changed.
    pub fn device_rows(&self) -> Vec<DeviceRow> {
        self.player.stage().devices()
    }

    /// Moves playback to the device `id`, or to this phone without one, with its whole queue. The player shows
    /// the other device and controls it once the music arrived there. Answers what the player shows now.
    pub fn choose_device(&self, id: Option<i64>) -> Playback {
        self.player.choose(id)
    }

    /// Says how loud the phone plays, in percent, whenever that changed.
    pub fn tell_volume(&self, percent: u8) {
        self.player.sounds_at(percent.min(100));
    }

    /// Says which source the lyrics on show for a song are from, as [`Lyrics::source`](crate::Lyrics::source) names it, or that
    /// none are shown. Other devices show the lyrics of the same source while the song plays here.
    pub fn tell_lyrics(&self, provider: String, track_id: String, source: Option<String>) {
        let source = source.map(|title| source_name(&title).to_owned());
        self.player.shows_lyrics(provider, track_id, source);
    }

    /// Sets the volume of the device that has playback, in percent.
    pub fn set_away_volume(&self, percent: u8) {
        self.player.stage().set_volume(percent.min(100));
    }
}

#[cfg(test)]
mod tests {
    use music::{Track, TrackId};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::covers::Covers;

    fn history() -> Arc<History> {
        let folder = std::env::temp_dir().join(format!("sonora-follow-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&folder).unwrap();
        Arc::new(History::open(
            folder.join("history.json"),
            Arc::new(Covers::in_memory()),
        ))
    }

    #[tokio::test]
    async fn a_log_that_came_without_its_sign_in_follows_nobody() {
        let history = history();
        history.ask(|store| store.join()).await.unwrap();
        let track = Track {
            id: Some(TrackId::from("a")),
            name: "a".into(),
            ..Default::default()
        };
        history.note("deezer:ada", track, None);
        let following = Following::of(history.clone(), None, Outbox::new().0);
        assert!(!history.ask(|store| store.follows()).await.unwrap());
        assert_eq!(following.account(), None);
        assert_eq!(history.names("deezer:ada"), ["a"]);
    }

    #[test]
    fn orders_from_before_the_phone_took_playback_stay_here() {
        assert_eq!(
            left_of([
                Errand::Order(1, Order::Next),
                Errand::Take,
                Errand::Order(1, Order::Pause),
            ]),
            [Errand::Take, Errand::Order(1, Order::Pause)]
        );
    }

    #[test]
    fn only_the_last_volume_of_a_slider_goes_to_a_device() {
        let volume = |to, percent| Errand::Order(to, Order::Volume { percent });
        assert_eq!(
            left_of([
                volume(1, 10),
                Errand::Order(1, Order::Next),
                volume(2, 50),
                volume(1, 20),
                volume(1, 30),
            ]),
            [Errand::Order(1, Order::Next), volume(2, 50), volume(1, 30)]
        );
    }

    /// A server that waits for the test to answer its connections, and somebody signed in there.
    async fn server() -> (TcpListener, Member) {
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let member = serde_json::json!({
            "server": format!("http://{}", server.local_addr().unwrap()),
            "token": "token",
            "name": "ada",
            "email": "ada@example.com",
        });
        (server, serde_json::from_value(member).unwrap())
    }

    /// Takes the next request and answers what it asks for and with what.
    async fn request(server: &TcpListener) -> (TcpStream, String, String) {
        let (mut stream, _) = server.accept().await.unwrap();
        let mut read = vec![0; 16 * 1024];
        let mut length = 0;
        let whole = |read: &[u8]| {
            let text = String::from_utf8_lossy(read).into_owned();
            let (head, body) = text.split_once("\r\n\r\n")?;
            let line = |line: &str| line.strip_prefix("content-length: ")?.parse().ok();
            let due: usize = head.lines().find_map(line).unwrap_or_default();
            let asked: Vec<_> = head.split(' ').take(2).collect();
            (body.len() >= due).then(|| (asked.join(" "), body.to_owned()))
        };
        loop {
            length += stream.read(&mut read[length..]).await.unwrap();
            if let Some((asked, body)) = whole(&read[..length]) {
                return (stream, asked, body);
            }
        }
    }

    /// Answers the next request with `status` and tells what it asked for.
    async fn answer(server: &TcpListener, status: &str) -> (String, String) {
        let (mut stream, asked, body) = request(server).await;
        let answer = format!("HTTP/1.1 {status}\r\nconnection: close\r\ncontent-length: 0\r\n\r\n");
        stream.write_all(answer.as_bytes()).await.unwrap();
        (asked, body)
    }

    /// Opens the connection the next request asks for, with Sonora Remote on or off, over which the account tells
    /// its events.
    async fn opens(server: &TcpListener, remote: bool) -> TcpStream {
        opens_by(server, &format!("kind=phone&remote={remote}")).await
    }

    /// The same for a connection that is asked for with `query`.
    async fn opens_by(server: &TcpListener, query: &str) -> TcpStream {
        const LIVE: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
        let (mut stream, asked, _) = request(server).await;
        assert_eq!(asked, format!("GET /api/live?{query}"));
        stream.write_all(LIVE).await.unwrap();
        stream
    }

    #[tokio::test]
    async fn the_other_devices_are_asked_to_pause_again_only_while_that_is_wanted() {
        let (server, member) = server().await;
        assert!(!take(&member, || false).await);
        let serving = async {
            answer(&server, "429 Too Many Requests").await;
            answer(&server, "204 No Content").await
        };
        let (told, (asked, _)) = tokio::join!(take(&member, || true), serving);
        assert!(told);
        assert_eq!(asked, "POST /api/playing/take");
    }

    #[tokio::test]
    async fn an_order_waits_for_a_device_that_is_expected_back() {
        let (server, member) = server().await;
        let serving = async {
            answer(&server, "404 Not Found").await;
            answer(&server, "204 No Content").await
        };
        let (sent, (asked, _)) = tokio::join!(deliver(&member, 1, Order::Next, || true), serving);
        assert!(sent.is_ok());
        assert_eq!(asked, "POST /api/playing/order");
        let gone = answer(&server, "404 Not Found");
        let (sent, _) = tokio::join!(deliver(&member, 1, Order::Next, || false), gone);
        assert_eq!(Refusal::of(&sent.unwrap_err()), Some(Refusal::Away));
    }

    #[tokio::test]
    async fn an_errand_that_waited_while_the_phone_slept_does_not_go_out() {
        let (server, member) = server().await;
        let following = Following::of(history(), None, Outbox::new().0);
        let at = SystemTime::now() - PATIENCE;
        for errand in [Errand::Take, Errand::Order(1, Order::Next)] {
            following.run_errand(&member, (at, errand)).await;
        }
        let asked = timeout(Duration::from_millis(200), server.accept()).await;
        assert!(asked.is_err());
    }

    #[tokio::test]
    async fn every_new_connection_hears_of_this_phone_first() {
        let (server, member) = server().await;
        let (outbox, _errands) = Outbox::new();
        let following = Following::of(history(), Some(member), outbox.clone());
        following.come_to_front(true);
        let serving = async {
            for _ in 0..2 {
                let stream = opens(&server, true).await;
                // one that fails is told again
                for status in ["503 Service Unavailable", "204 No Content"] {
                    let (asked, body) = answer(&server, status).await;
                    assert_eq!(asked, "PUT /api/live");
                    assert!(body.contains("\"idle\":true"), "{body}");
                }
                drop(stream);
                following.reconnected();
            }
            let _stream = opens(&server, true).await;
            answer(&server, "204 No Content").await;
            outbox.about.send_modify(|about| about.idle = false);
            let (_, body) = answer(&server, "204 No Content").await;
            assert!(body.contains("\"idle\":false"), "{body}");
        };
        tokio::select! {
            () = following.listen() => unreachable!(),
            () = following.pass_on() => unreachable!(),
            () = serving => {}
        }
    }

    #[tokio::test]
    async fn a_phone_without_sonora_remote_connects_apart_from_the_others() {
        let (server, member) = server().await;
        let following = Following::of(history(), Some(member), Outbox::new().0);
        following.come_to_front(true);
        let serving = async {
            let mut stream = opens(&server, true).await;
            following.share_playback(false);
            let ended = timeout(Duration::from_secs(5), stream.read(&mut [0; 16])).await;
            assert!(matches!(ended, Ok(Ok(0) | Err(_))));
            let _apart = opens(&server, false).await;
            assert!(!following.account().unwrap().remote);
            following.share_playback(true);
            opens(&server, true).await;
        };
        tokio::select! {
            () = following.listen() => unreachable!(),
            () = serving => {}
        }
    }

    #[tokio::test]
    async fn a_phone_out_of_sight_asks_for_fewer_pulses_until_it_is_looked_at() {
        let (server, member) = server().await;
        let following = Following::of(history(), Some(member), Outbox::new().0);
        let look = || {
            following
                .outbox
                .now
                .send_modify(|(_, at)| *at = Instant::now())
        };
        following.come_to_front(true);
        let serving = async {
            let _seen = opens(&server, true).await;
            following.come_to_front(false);
            look();
            let early = timeout(Duration::from_millis(200), server.accept()).await;
            assert!(early.is_err(), "a short look elsewhere opened a connection");
            following.state().left = Some(SystemTime::now() - SETTLED);
            look();
            let _unseen = opens_by(&server, "kind=phone&remote=true&pulse=90").await;
            following.come_to_front(true);
            opens(&server, true).await;
        };
        tokio::select! {
            () = following.listen() => unreachable!(),
            served = timeout(Duration::from_secs(10), serving) => served.unwrap(),
        }
    }

    #[tokio::test]
    async fn a_phone_that_rests_stays_connected_for_a_while() {
        let following = Following::of(history(), None, Outbox::new().0);
        assert!(!following.wants_word());
        following.come_to_front(true);
        assert!(following.wants_word());
        following.come_to_front(false);
        assert!(following.wants_word());
        let playing = Now::Playing(Box::default());
        let now = &following.outbox.now;
        now.send_replace((playing, Instant::now()));
        assert!(following.wants_word());
        let paused = Now::Paused(Box::default());
        now.send_replace((paused, Instant::now()));
        assert!(following.wants_word());
        let rested = SystemTime::now() - LINGER;
        following.state().rested = Some(rested + Duration::from_secs(60));
        assert!(following.wants_word());
        following.state().rested = Some(rested);
        assert!(!following.wants_word());
    }

    #[tokio::test]
    async fn an_order_from_the_lock_screen_opens_the_connection_its_answer_comes_over() {
        let (server, member) = server().await;
        let following = Following::of(history(), Some(member), Outbox::new().0);
        let (errands, waiting) = tokio::sync::mpsc::unbounded_channel();
        let waiting = tokio::sync::Mutex::new(waiting);
        let asked = async {
            let early = timeout(Duration::from_millis(200), server.accept()).await;
            assert!(early.is_err(), "nobody is there for the word of others");
            errands
                .send((SystemTime::now(), Errand::Order(1, Order::Next)))
                .unwrap();
            let mut paths = Vec::new();
            for _ in 0..2 {
                paths.push(answer(&server, "204 No Content").await.0);
            }
            paths.sort();
            paths
        };
        tokio::select! {
            () = following.listen() => unreachable!(),
            () = following.run_errands(&waiting) => unreachable!(),
            paths = asked => {
                assert_eq!(paths, ["GET /api/live?kind=phone&remote=true", "POST /api/playing/order"]);
            }
        }
    }

    fn left_of<const N: usize>(errands: [Errand; N]) -> Vec<Errand> {
        let now = SystemTime::now();
        let mut waiting = errands.into_iter().map(|errand| (now, errand)).collect();
        drop_overtaken(&mut waiting);
        waiting.into_iter().map(|(_, errand)| errand).collect()
    }
}
