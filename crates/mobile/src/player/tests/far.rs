//! The phone among the listener's other Sonora apps. Everything it says is read as another app reads it, and
//! everything it hears was written as another app writes it.

use account::connect::{About, Handover, Login, There, details, hand_over, repeat_there};
use account::{Device, Elsewhere, Now, Order as Asked, Song, Spot};
use music::connect::{
    Collection, QueuedTrack, Repeat as Repeats, Shuffle, Snapshot, Start as Play,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::*;
use crate::player::far::{DeviceNote, DeviceRow, Errand, Outbox, Sent, Stage};

const PHONE: i64 = 1;
pub(super) const DESK: i64 = 7;
const TABLET: i64 = 8;

/// What `told` is once it went through the account.
pub(super) fn passed<T: Serialize, U: DeserializeOwned>(told: &T) -> U {
    serde_json::from_str(&serde_json::to_string(told).unwrap()).unwrap()
}

pub(super) fn wired(id: &str) -> Song {
    account::song("one", &song(id))
}

/// The account of the phone with the service `one`, as the desktop knows it.
pub(super) fn login() -> Login {
    Login::new("one", "one", None, None)
}

pub(super) fn row(id: &str) -> QueuedTrack {
    QueuedTrack {
        uid: format!("there-{id}"),
        ..QueuedTrack::new(id.into(), false)
    }
}

/// Another app that is signed in to `logins`.
pub(super) fn device(id: i64, name: &str, logins: Vec<Login>, idle: bool) -> Device {
    let about = About {
        logins,
        idle,
        sessions: true,
        ..About::default()
    };
    Device {
        id,
        name: format!("Sonora on {name}"),
        kind: "computer".into(),
        about: Some(serde_json::to_value(about).unwrap()),
    }
}

pub(super) fn desk() -> Device {
    device(DESK, "desk", vec![login()], false)
}

/// The player of another app with the queue `ids`, on the one at `index`.
pub(super) fn queue(ids: &[&str], index: usize, playing: bool) -> Snapshot {
    Snapshot {
        track: Some(row(ids[index])),
        previous: ids[..index].iter().map(|id| row(id)).collect(),
        upcoming: ids[index + 1..].iter().map(|id| row(id)).collect(),
        playing,
        position: Duration::from_secs(60),
        duration: Duration::from_secs(180),
        shuffle: Some(Shuffle::Off),
        repeat: Some(Repeats::Off),
        ..Snapshot::default()
    }
}

/// What the account passes on of the app `id`, which plays `state` from `login`.
fn told_by(id: i64, login: Option<Login>, state: Snapshot) -> Option<Elsewhere> {
    let provider = login
        .as_ref()
        .map_or("one", |login| &login.provider)
        .to_owned();
    let wired = |row: &QueuedTrack| Song {
        provider: provider.clone(),
        ..wired(&row.id)
    };
    let song = wired(state.track.as_ref().unwrap());
    Some(passed(&Elsewhere {
        id,
        song,
        device: "Sonora on desk".into(),
        position_ms: state.position.as_millis() as u64,
        playing: state.playing,
        next: state.upcoming.iter().map(wired).collect(),
        began: Some(7_000),
        shuffle: state.shuffle.is_some_and(Shuffle::shuffles),
        repeat: repeat_there(state.repeat.unwrap_or_default()),
        volume: Some(50),
        details: details(login, None, &Arc::new(state)),
    }))
}

pub(super) fn plays(ids: &[&str], index: usize, playing: bool) -> Option<Elsewhere> {
    told_by(DESK, Some(login()), queue(ids, index, playing))
}

/// What an app told that knows nothing of queues with uids.
fn old(id: i64, ids: &[&str], playing: bool) -> Option<Elsewhere> {
    let told = told_by(id, Some(login()), queue(ids, 0, playing));
    told.map(|told| Elsewhere {
        details: None,
        ..told
    })
}

/// A phone that is connected to the account, with its player and what it says to the others.
pub(super) struct Phone {
    pub rig: Rig,
    pub handle: Handle,
    pub stage: Arc<Stage>,
    pub outbox: Arc<Outbox>,
    sent: UnboundedReceiver<Sent>,
}

impl Phone {
    /// A phone next to the app on the desk.
    pub async fn new() -> Self {
        let mut rig = Rig::new();
        // the account is signed in anew, for the phone to learn which one it is
        rig.deck.accounts.sign_out("one");
        rig.provider.stored.store(true, Ordering::Relaxed);
        rig.deck.accounts.restore("one").await.unwrap();
        let (outbox, sent) = Outbox::new();
        let stage = rig.stage(outbox.clone());
        let (teller, usher) = (stage.clone(), stage.clone());
        rig.deck.listener = stage.clone();
        rig.deck.teller = Arc::new(move |now| teller.plays(now));
        rig.deck.seats = Arc::new(move |news| usher.seated(news));
        let handle = Handle {
            stage: stage.clone(),
            ..rig.handle()
        };
        stage.opened();
        stage.connected(vec![desk()]);
        Self {
            rig,
            handle,
            stage,
            outbox,
            sent,
        }
    }

    /// A phone that plays an album, which the others were told of.
    pub async fn playing(ids: &[&str], index: usize) -> Self {
        let mut phone = Self::new().await;
        phone.rig.album(ids, index).reaches(30);
        assert_eq!(phone.sent(), [Errand::Take]);
        phone.stage.took();
        phone
    }

    /// Lets the player carry out what waits for it, and what that brings.
    pub async fn settle(&mut self) {
        let patience = Duration::from_millis(100);
        while let Ok(Some(command)) = tokio::time::timeout(patience, self.rig.incoming.recv()).await
        {
            self.rig.deck.take(command);
        }
    }

    /// What the phone asked of the account since.
    pub fn sent(&mut self) -> Vec<Errand> {
        std::iter::from_fn(|| self.sent.try_recv().ok())
            .map(|(_, errand)| errand)
            .collect()
    }

    /// The one order the phone sent since, as the device it is for reads it.
    pub fn order(&mut self) -> (i64, Asked) {
        let sent = self.sent();
        let [Errand::Order(to, order)] = sent.as_slice() else {
            panic!("not one order: {sent:?}");
        };
        (*to, passed(order))
    }

    /// What another app reads of the phone, or nothing while it has no playback.
    pub fn told(&self) -> Option<There> {
        let playing = match self.outbox.now.borrow().0.clone() {
            Now::Over => return None,
            Now::Playing(playing) | Now::Paused(playing) => *playing,
        };
        Some(There::new(&passed(&Elsewhere {
            id: PHONE,
            song: playing.song?,
            device: "phone".into(),
            position_ms: playing.position_ms,
            playing: !playing.paused,
            next: playing.next,
            began: playing.began,
            shuffle: playing.shuffle,
            repeat: playing.repeat,
            volume: playing.volume,
            details: playing.details,
        })))
    }

    pub fn idle(&self) -> bool {
        self.outbox.about.borrow().idle
    }

    pub fn name(&self) -> String {
        let track = self.handle.playback().track;
        track.map(|track| track.name).unwrap_or_default()
    }

    /// What the app shows: the songs played, the current one and the coming ones.
    pub fn shown(&self) -> (String, String, String) {
        let queue = self.handle.queue();
        let names = |songs: &[Queued]| -> String {
            let names: Vec<_> = songs.iter().map(|song| song.track.name.clone()).collect();
            names.join(" ")
        };
        (
            names(&queue.past),
            queue.current.map(|track| track.name).unwrap_or_default(),
            names(&queue.upcoming),
        )
    }

    pub fn row(&self, id: Option<i64>) -> DeviceRow {
        let mut rows = self.stage.devices().into_iter();
        rows.find(|row| row.id == id).unwrap()
    }

    pub fn problems(&self) -> Vec<Problem> {
        std::mem::take(&mut self.rig.told.problems.lock().unwrap())
    }

    /// Reads a start as the app it is for does.
    fn read(order: Asked) -> (Handover, Vec<Song>) {
        let Asked::Start {
            songs,
            position_ms,
            state,
            ..
        } = order
        else {
            panic!("not a start: {order:?}");
        };
        let handed = Handover::read(&state.unwrap(), Duration::from_millis(position_ms));
        (handed.unwrap(), songs)
    }
}

pub(super) fn ids(rows: &[QueuedTrack]) -> String {
    let ids: Vec<_> = rows.iter().map(|row| row.id.as_str()).collect();
    ids.join(" ")
}

fn lost(device: &str) -> Vec<Problem> {
    vec![Problem::DeviceLost {
        device: device.into(),
    }]
}

#[tokio::test]
async fn a_song_that_starts_here_takes_playback_until_another_device_does() {
    let mut phone = Phone::new().await;
    assert!(phone.idle());
    phone.rig.album(&["a", "b", "c"], 1).reaches(30);
    assert_eq!(phone.sent(), [Errand::Take]);
    assert!(!phone.idle());
    let there = phone.told().unwrap();
    assert_eq!(there.login, Some(login()));
    assert!(there.state.playing);
    assert_eq!(there.state.track.as_ref().unwrap().id, "b");
    assert!(there.state.position >= Duration::from_secs(30));
    phone.stage.took();

    phone.stage.taken();
    phone.stage.found(plays(&["u", "y"], 0, true));
    phone.settle().await;
    assert!(!phone.rig.deck.wants_play);
    assert!(phone.idle() && phone.told().is_none());
    assert!(phone.outbox.now.borrow().1.elapsed() >= account::GAP);
    assert_eq!(phone.name(), "u");
    assert_eq!(phone.sent(), []);
}

#[tokio::test]
async fn the_phone_tells_its_whole_player() {
    let mut phone = Phone::playing(&["a", "b", "c", "d"], 0).await;
    phone.rig.ends().sounds();
    phone.rig.send(Command::Repeat(Repeat::All));
    phone.rig.send(queued("one", &["q"], QueuePlacement::End));
    let there = phone.told().unwrap();
    let state = &there.state;
    assert_eq!(
        (ids(&state.previous), ids(&state.upcoming)),
        ("a".into(), "q c d".into())
    );
    assert!(state.upcoming[0].queued && !state.upcoming[1].queued);
    assert_eq!(state.context, Some(Collection::Album("al".into())));
    assert_eq!(state.repeat, Some(Repeats::All));
    assert!(state.tracks().all(|row| !row.uid.is_empty()));
    assert!(there.began.is_some());

    phone.rig.send(Command::Pause);
    let there = phone.told().unwrap();
    assert!(!there.state.playing && !phone.idle());
}

#[tokio::test]
async fn the_source_of_the_lyrics_goes_with_the_song_they_are_of() {
    let mut phone = Phone::playing(&["a", "b"], 0).await;
    let shows = |phone: &Phone, track: &str| {
        let handle = &phone.handle;
        handle.shows_lyrics("one".into(), track.into(), Some("LrcLib".into()));
    };
    phone.settle().await;
    assert_eq!(phone.told().unwrap().lyrics, None);
    shows(&phone, "a");
    phone.settle().await;
    assert_eq!(phone.told().unwrap().lyrics.as_deref(), Some("LrcLib"));
    phone.rig.send(Command::Next);
    phone.settle().await;
    assert_eq!(phone.told().unwrap().lyrics, None);
    // a paused song is not told again for its lyrics alone
    phone.rig.send(Command::Pause);
    phone.settle().await;
    shows(&phone, "b");
    phone.settle().await;
    assert_eq!(phone.told().unwrap().lyrics, None);
    phone.rig.send(Command::Toggle);
    phone.settle().await;
    assert_eq!(phone.told().unwrap().lyrics.as_deref(), Some("LrcLib"));
}

#[tokio::test]
async fn the_source_of_the_lyrics_there_is_known_here() {
    let phone = Phone::new().await;
    let tells = |lyrics: Option<&str>| {
        let state = Arc::new(queue(&["u", "y"], 0, true));
        plays(&["u", "y"], 0, true).map(|told| Elsewhere {
            details: details(Some(login()), lyrics.map(str::to_owned), &state),
            ..told
        })
    };
    let source = || phone.handle.playback().away.unwrap().lyrics;
    phone.stage.found(tells(None));
    assert_eq!(source(), None);
    phone.stage.found(tells(Some("Apple Music")));
    assert_eq!(source().as_deref(), Some("lrc.red"));
    // the next song is shown before anything is known of its lyrics there
    phone.handle.tap(Command::Next);
    assert_eq!(phone.name(), "y");
    assert_eq!(source(), None);
}

#[tokio::test]
async fn songs_of_a_guest_account_stay_out_of_what_others_are_told() {
    let mut phone = Phone::playing(&["a", "b", "c"], 0).await;
    phone.rig.sign_in("two", Features::default());
    phone.rig.send(queued("two", &["g"], QueuePlacement::Next));
    let there = phone.told().unwrap();
    assert_eq!(ids(&there.state.upcoming), "b c");
    assert_eq!(there.tracks.len(), 3);
    // places and gaps count what was told
    phone.handle.obey(Asked::Move {
        from: 1,
        gap: 0,
        track: "c".into(),
        uid: None,
    });
    phone.settle().await;
    assert_eq!(phone.rig.upcoming(), "g c b");
}

#[tokio::test]
async fn a_long_queue_with_a_long_history_stays_a_report_the_server_takes() {
    let mut phone = Phone::new().await;
    let long: Vec<_> = (0..3_000)
        .map(|at| music::Track {
            name: format!("{at} {}", "a long name ".repeat(12)),
            album: "an album with a long name ".repeat(8).into(),
            ..song(&format!("{at:022}"))
        })
        .collect();
    phone.rig.send(Command::Play {
        slug: "one".into(),
        tracks: long,
        index: 0,
        origin: None,
    });
    for _ in 0..40 {
        phone.rig.sounds().send(Command::Next);
    }
    let now = phone.outbox.now.borrow().0.clone();
    let Now::Playing(playing) = now else {
        panic!("{now:?}");
    };
    let length = serde_json::to_vec(&playing).unwrap().len();
    assert!(length < 120 * 1024, "{length}");
    let state = phone.told().unwrap().state;
    assert_eq!(state.upcoming.len(), account::MOST_NEXT);
    assert!(!state.previous.is_empty());
}

#[tokio::test]
async fn a_paused_device_is_shown_and_plays_on_there() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["w", "u", "y", "z"], 1, false));
    phone.settle().await;
    let shown = phone.handle.playback();
    let away = shown.away.unwrap();
    assert_eq!(
        (shown.status, away.id, &*away.name),
        (Status::Paused, DESK, "desk")
    );
    assert_eq!(away.volume, Some(50));
    assert_eq!(shown.position_ms, 60_000);
    assert_eq!(phone.shown(), ("w".into(), "u".into(), "y z".into()));
    assert!(phone.row(Some(DESK)).current && !phone.row(None).current);

    assert_eq!(phone.handle.tap(Command::Toggle).status, Status::Playing);
    assert_eq!(phone.order(), (DESK, Asked::Resume));
    assert!(phone.idle() && phone.rig.calls().is_empty());
}

#[tokio::test]
async fn a_tap_shows_what_it_leads_to_until_the_device_tells() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["u", "y", "z"], 0, true));
    let paused = phone.handle.tap(Command::Toggle);
    assert_eq!(paused.status, Status::Paused);
    assert_eq!(phone.order(), (DESK, Asked::Pause));
    let skipped = phone.handle.tap(Command::Next);
    assert_eq!(skipped.track.unwrap().name, "y");
    assert!(skipped.tap > paused.tap);
    assert_eq!(phone.order(), (DESK, Asked::Next));
    // what it told before the tap does not bring the old song back
    phone.stage.found(plays(&["u", "y", "z"], 0, false));
    assert_eq!(phone.shown(), ("u".into(), "y".into(), "z".into()));
    phone.stage.found(plays(&["u", "y", "z"], 1, true));
    assert_eq!(phone.name(), "y");
    // and a tap it never carries out is taken back
    phone.handle.tap(Command::Next);
    assert_eq!(phone.name(), "z");
    phone.stage.wait(Duration::from_secs(11));
    assert_eq!(phone.name(), "y");
    assert_eq!(phone.problems(), lost("desk"));
}

#[tokio::test]
async fn the_modes_and_the_volume_change_there() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["u", "y"], 0, true));
    assert!(phone.handle.tap(Command::Shuffle(true)).shuffle);
    assert_eq!(phone.order().1, Asked::Shuffle { on: true });
    assert_eq!(
        phone.handle.tap(Command::Repeat(Repeat::One)).repeat,
        Repeat::One
    );
    assert_eq!(
        phone.order().1,
        Asked::Repeat {
            repeat: account::Repeat::One
        }
    );
    phone.stage.set_volume(30);
    assert_eq!(phone.order().1, Asked::Volume { percent: 30 });
    phone.stage.found(plays(&["u", "y"], 0, true));
    let shown = phone.handle.playback();
    assert_eq!(shown.away.unwrap().volume, Some(30));
    let sought = phone.handle.tap(Command::Seek(Duration::from_secs(120)));
    assert_eq!(sought.position_ms / 1000, 120);
    assert_eq!(
        phone.order().1,
        Asked::Seek {
            position_ms: 120_000
        }
    );
    // past its opening a song starts over
    let back = phone.handle.tap(Command::Previous);
    assert_eq!(
        (back.track.unwrap().name, back.position_ms),
        ("u".into(), 0)
    );
    assert_eq!(phone.order().1, Asked::Previous);
}

#[tokio::test]
async fn similar_songs_are_switched_there_by_an_app_that_tells_of_them() {
    let mut phone = Phone::new().await;
    let telling = |on| {
        let state = Snapshot {
            autoplay: Some(on),
            ..queue(&["u", "y"], 0, true)
        };
        told_by(DESK, Some(login()), state)
    };
    phone.stage.found(telling(false));
    let shown = phone.handle.playback();
    assert!(!shown.autoplay && shown.away.unwrap().switches_autoplay);
    assert!(phone.handle.tap(Command::Autoplay(true)).autoplay);
    assert_eq!(phone.order(), (DESK, Asked::Autoplay { on: true }));
    // a word from before the tap does not undo it, and one that never comes does
    phone.stage.found(telling(false));
    assert!(phone.handle.playback().autoplay);
    phone.stage.wait(Duration::from_secs(11));
    assert!(!phone.handle.playback().autoplay);
    // the phone keeps its own setting
    assert!(phone.rig.deck.order.autoplay());

    phone.stage.found(plays(&["u", "y"], 0, true));
    assert!(!phone.handle.playback().away.unwrap().switches_autoplay);
}

#[tokio::test]
async fn a_late_report_does_not_undo_a_skip_back() {
    let songs = ["t", "u", "y", "z"];
    let report = |index: usize| {
        let mut state = queue(&songs, index, true);
        state.position = Duration::ZERO;
        told_by(DESK, Some(login()), state)
    };
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&songs, 0, true));
    let ways = [
        Command::Next,
        Command::Next,
        Command::Next,
        Command::StepBack,
        Command::StepBack,
    ];
    let shown = ways.map(|way| phone.handle.tap(way).track.unwrap().name);
    assert_eq!(shown, ["u", "y", "z", "y", "u"]);
    assert_eq!(phone.sent().len(), 5);
    // the desk carries them out one after another, and tells of each
    for index in [1, 2, 3, 2, 1] {
        phone.stage.found(report(index));
        assert_eq!(phone.name(), "u");
    }
    // from there on its word counts again
    phone.stage.found(report(2));
    assert_eq!(phone.name(), "y");
}

#[tokio::test]
async fn previous_means_on_the_device_what_the_phone_shows() {
    let mut phone = Phone::new().await;
    // it has seen the song before play there, so it knows its name
    phone.stage.found(plays(&["u", "y", "z"], 0, true));
    let mut state = queue(&["u", "y", "z"], 1, true);
    state.position = Duration::from_secs(4);
    phone.stage.found(told_by(DESK, Some(login()), state));
    assert_eq!(phone.name(), "y");
    // past its opening the song starts over, whatever the clock of the desk says by then
    phone.handle.tap(Command::Previous);
    assert_eq!(phone.name(), "y");
    assert_eq!(phone.order().1, Asked::Seek { position_ms: 0 });
    // and from its opening it goes to the song before by name
    phone.handle.tap(Command::Previous);
    assert_eq!(phone.name(), "u");
    let order = phone.order().1;
    assert!(matches!(order, Asked::Jump { uid: Some(uid), .. } if uid == "there-u"));
}

#[tokio::test]
async fn every_edit_of_the_queue_there_names_the_occurrence() {
    let mut phone = Phone::new().await;
    phone
        .stage
        .found(plays(&["v", "w", "u", "y", "z"], 1, true));
    phone.settle().await;
    let queue = phone.handle.queue();
    let uid = |at: usize| queue.upcoming[at].uid.clone();
    phone.handle.send(Command::Remove(uid(1)));
    let Asked::Remove {
        place,
        track,
        uid: named,
    } = phone.order().1
    else {
        panic!("not a removal");
    };
    assert_eq!(
        (place, &*track, named.as_deref()),
        (1, "y", Some("there-y"))
    );
    assert_eq!(phone.shown().2, "u z");
    phone.handle.send(Command::Move(1, 0));
    let Asked::Move {
        from,
        gap,
        uid: named,
        ..
    } = phone.order().1
    else {
        panic!("not a move");
    };
    assert_eq!((from, gap, named.as_deref()), (1, 0, Some("there-z")));
    assert_eq!(phone.shown().2, "z u");
    phone
        .handle
        .send(queued("one", &["q"], QueuePlacement::Gap(1)));
    let Asked::Queue { songs, gap, .. } = phone.order().1 else {
        panic!("not a song to queue");
    };
    assert_eq!((&*songs[0].track, gap), ("q", Some(1)));
    assert_eq!(phone.shown().2, "z q u");
    phone.handle.send(Command::ClearUpcoming);
    assert_eq!(phone.order().1, Asked::Clear);
    assert_eq!(phone.shown().2, "");
    // a song played before is only found by its uid
    phone.handle.tap(Command::Jump(queue.past[0].uid.clone()));
    let Asked::Jump {
        track, uid: named, ..
    } = phone.order().1
    else {
        panic!("not a jump");
    };
    assert_eq!((&*track, named.as_deref()), ("v", Some("there-v")));
    assert_eq!(phone.name(), "v");
}

#[tokio::test]
async fn the_queue_of_an_older_app_is_changed_by_its_places() {
    let mut phone = Phone::new().await;
    let desk = Device {
        about: None,
        ..desk()
    };
    phone.stage.connected(vec![desk]);
    phone.stage.found(old(DESK, &["u", "y", "z"], true));
    assert_eq!(phone.shown().2, "y z");
    let uid = phone.handle.queue().upcoming[1].uid.clone();
    phone.handle.send(Command::Remove(uid));
    let removed = Asked::Remove {
        place: 1,
        track: "z".into(),
        uid: None,
    };
    assert_eq!(phone.order().1, removed);
}

#[tokio::test]
async fn new_music_plays_on_the_device_on_show() {
    let mut phone = Phone::new().await;
    let state = Snapshot {
        shuffle: Some(Shuffle::Smart),
        ..queue(&["u", "y"], 0, true)
    };
    phone.stage.found(told_by(DESK, Some(login()), state));
    let shown = phone.handle.tap(Command::PlayAny {
        slug: "one".into(),
        tracks: songs(&["a", "b", "c", "d"]),
        origin: Some(album()),
        shuffled: false,
        opener: Some(1),
    });
    assert_eq!(
        (shown.track.unwrap().name, shown.status),
        ("b".into(), Status::Loading)
    );
    assert_eq!(shown.origin.unwrap().name, "");
    let (to, order) = phone.order();
    let (handed, sent) = Phone::read(order);
    let state = &handed.start.state;
    assert_eq!((to, handed.login), (DESK, Some(login())));
    assert_eq!(
        (state.shuffle, state.upcoming.len()),
        (Some(Shuffle::Smart), 3)
    );
    assert_eq!(state.context, Some(Collection::Album("al".into())));
    assert_eq!(sent.len(), 4);
    // the device reads the rest of its collection by itself
    phone.handle.send(Command::Complete {
        slug: "one".into(),
        origin: album(),
        rest: songs(&["e"]),
    });
    assert_eq!(phone.sent(), []);
    assert!(phone.idle() && phone.rig.calls().is_empty());
}

#[tokio::test]
async fn music_the_device_cannot_play_starts_here() {
    let mut phone = Phone::new().await;
    phone.rig.sign_in("two", Features::default());
    phone.stage.found(plays(&["u", "y"], 0, true));
    phone.handle.tap(Command::Play {
        slug: "two".into(),
        tracks: songs(&["a"]),
        index: 0,
        origin: None,
    });
    phone.settle().await;
    assert_eq!(phone.name(), "a");
    assert_eq!(phone.sent(), [Errand::Take]);
    assert!(phone.rig.deck.wants_play && phone.handle.playback().away.is_none());
}

#[tokio::test]
async fn the_music_of_a_device_that_is_gone_goes_on_here_once() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["w", "u", "y"], 1, false));
    // it was opened anew and has no music any more
    phone
        .stage
        .connected(vec![device(DESK, "desk", vec![login()], true)]);
    phone.settle().await;
    let shown = phone.handle.playback();
    assert_eq!((shown.status, shown.away), (Status::Paused, None));
    assert_eq!(shown.position_ms, 60_000);
    assert_eq!(phone.shown(), ("w".into(), "u".into(), "y".into()));
    assert!(phone.idle() && phone.sent().is_empty());

    phone.rig.send(Command::ClearUpcoming);
    phone.stage.found(plays(&["w", "u", "y"], 1, false));
    phone.settle().await;
    assert_eq!(phone.shown().2, "", "the same state is not taken twice");

    phone.handle.tap(Command::Resume);
    phone.settle().await;
    assert_eq!(phone.sent(), [Errand::Take]);
    phone.rig.sounds();
    assert_eq!(phone.told().unwrap().began, Some(7_000));
}

#[tokio::test]
async fn music_of_the_phone_is_not_replaced_by_what_a_device_left() {
    let mut phone = Phone::playing(&["a", "b"], 0).await;
    phone.rig.send(Command::Pause);
    phone.stage.found(plays(&["u"], 0, false));
    phone
        .stage
        .connected(vec![device(TABLET, "tablet", vec![login()], true)]);
    phone.settle().await;
    assert_eq!(phone.name(), "a");
}

#[tokio::test]
async fn music_moves_to_a_device_with_its_whole_queue() {
    let mut phone = Phone::playing(&["a", "b", "c", "d"], 1).await;
    phone.rig.send(Command::Repeat(Repeat::All));
    let began = phone.told().unwrap().began;
    let mut rows = phone.outbox.rows.subscribe();
    rows.borrow_and_update();
    let shown = phone.handle.choose(Some(DESK));
    assert_eq!((shown.status, shown.away), (Status::Playing, None));
    assert!(rows.has_changed().unwrap());
    assert!(phone.row(Some(DESK)).pending);
    let (to, order) = phone.order();
    let Asked::Start {
        began: told,
        position_ms,
        ..
    } = &order
    else {
        panic!("not a start");
    };
    assert_eq!(*told, began);
    assert!(*position_ms >= 30_000);
    let (handed, songs) = Phone::read(order);
    let state = handed.start.state.clone();
    assert_eq!((to, handed.login), (DESK, Some(login())));
    assert_eq!((ids(&state.upcoming), songs.len()), ("c d".into(), 3));
    assert_eq!(state.repeat, Some(Repeats::All));
    assert!(state.playing);

    // the desk plays it and takes playback
    phone
        .stage
        .found(told_by(DESK, Some(login()), (*state).clone()));
    phone.stage.taken();
    phone.settle().await;
    assert!(!phone.rig.deck.wants_play);
    let shown = phone.handle.playback();
    assert_eq!((phone.name(), shown.status), ("b".into(), Status::Playing));
    assert_eq!(shown.away.unwrap().id, DESK);
    assert!(!phone.row(Some(DESK)).pending);
    assert_eq!(phone.row(Some(DESK)).note, Some(DeviceNote::Playing));
    assert_eq!(phone.sent(), []);
}

#[tokio::test]
async fn a_move_that_does_not_arrive_is_given_up() {
    let phone = Phone::playing(&["a", "b"], 0).await;
    phone.handle.choose(Some(DESK));
    phone.stage.wait(Duration::from_secs(21));
    assert!(!phone.row(Some(DESK)).pending);
    assert_eq!(phone.problems(), lost("desk"));

    // it leaves before it has the music
    phone.handle.choose(Some(DESK));
    phone.stage.connected(Vec::new());
    assert_eq!(phone.problems(), lost("desk"));
    assert!(phone.rig.deck.wants_play && phone.handle.playback().away.is_none());
}

#[tokio::test]
async fn a_pause_on_the_way_reaches_both_devices() {
    let mut phone = Phone::playing(&["a", "b"], 0).await;
    phone.handle.choose(Some(DESK));
    phone.sent();
    phone.handle.tap(Command::Toggle);
    phone.settle().await;
    assert_eq!(phone.order(), (DESK, Asked::Pause));
    assert!(!phone.rig.deck.wants_play);
}

#[tokio::test]
async fn a_paused_queue_stays_here_while_the_other_device_still_reads_it() {
    let mut phone = Phone::new().await;
    phone.rig.send(Command::Play {
        slug: "one".into(),
        tracks: songs(&["a", "b", "c", "d"]),
        index: 0,
        origin: None,
    });
    phone.rig.sounds();
    phone.stage.took();
    phone.rig.send(Command::Pause);
    let idle = device(DESK, "desk", vec![login()], true);
    phone.stage.connected(vec![idle]);
    phone.handle.choose(Some(DESK));
    // it knows a part of the songs so far, and says later that it has music
    phone.stage.found(plays(&["a", "b", "d"], 0, false));
    phone.settle().await;
    assert_eq!(phone.rig.upcoming(), "b c d");
    assert_eq!(phone.shown().2, "b d");

    // the music is left once the device is gone
    phone.stage.connected(vec![]);
    phone.settle().await;
    assert_eq!(phone.rig.upcoming(), "b d");
}

#[tokio::test]
async fn a_long_queue_comes_back_whole_after_the_other_device_went_on_in_it() {
    let names: Vec<_> = (0..100).map(|at| format!("n{at}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    let mut phone = Phone::new().await;
    phone.rig.send(Command::Play {
        slug: "one".into(),
        tracks: songs(&names),
        index: 0,
        origin: None,
    });
    phone.rig.sounds();
    phone.stage.took();
    phone.stage.taken();
    phone.settle().await;

    let there = plays(&names, 2, true);
    let told = There::new(there.as_ref().unwrap()).state;
    assert_eq!(told.upcoming.len(), account::MOST_NEXT);
    phone.stage.found(there);
    phone.handle.choose(None);
    phone.settle().await;
    let (_, current, upcoming) = phone.shown();
    assert_eq!((&*current, upcoming), ("n2", names[3..].join(" ")));

    // a queue that is another one takes the place of the one here
    let mut other = names.clone();
    other.swap(4, 5);
    phone.stage.took();
    phone.stage.taken();
    phone.stage.found(plays(&other, 2, true));
    phone.handle.choose(None);
    phone.settle().await;
    assert_eq!(phone.shown().2, other[3..=52].join(" "));
}

#[tokio::test]
async fn the_songs_played_before_come_back_with_those_played_there() {
    let names: Vec<_> = (0..60).map(|at| format!("n{at}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    let mut phone = Phone::new().await;
    phone.rig.send(Command::Play {
        slug: "one".into(),
        tracks: songs(&names),
        index: 30,
        origin: None,
    });
    phone.rig.sounds();
    phone.stage.took();
    phone.stage.taken();
    phone.settle().await;

    // an app tells the last ten songs it played
    let mut there = queue(&names, 32, false);
    there.previous.drain(..22);
    phone.stage.found(told_by(DESK, Some(login()), there));
    phone.handle.choose(None);
    phone.settle().await;
    let whole = (names[..32].join(" "), "n32".into(), names[33..].join(" "));
    assert_eq!(phone.shown(), whole);
}

#[tokio::test]
async fn music_comes_here_with_its_whole_queue() {
    let mut phone = Phone::new().await;
    let state = Snapshot {
        shuffle: Some(Shuffle::Smart),
        repeat: Some(Repeats::One),
        ..queue(&["w", "u", "y", "z"], 1, true)
    };
    phone.stage.found(told_by(DESK, Some(login()), state));
    let shown = phone.handle.choose(None);
    assert_eq!(
        (shown.status, shown.away.is_none()),
        (Status::Loading, true)
    );
    assert_eq!(shown.position_ms / 1000, 60);
    assert_eq!(phone.sent(), [Errand::Take]);
    phone.stage.took();
    phone.settle().await;
    phone.rig.sounds();
    assert_eq!(phone.shown(), ("w".into(), "u".into(), "y z".into()));
    let there = phone.told().unwrap();
    assert_eq!(there.state.shuffle, Some(Shuffle::Smart));
    assert_eq!(there.state.repeat, Some(Repeats::One));
    assert_eq!(
        (ids(&there.state.upcoming), there.began),
        ("y z".into(), Some(7_000))
    );
    // its last word before it paused changes nothing
    phone.stage.found(plays(&["w", "u", "y", "z"], 1, true));
    phone.settle().await;
    assert!(phone.rig.deck.wants_play && !phone.idle());
}

#[tokio::test]
async fn paused_music_comes_here_paused() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["u", "y"], 0, false));
    assert_eq!(phone.handle.choose(None).status, Status::Paused);
    phone.settle().await;
    assert_eq!(
        (phone.name(), phone.rig.deck.wants_play),
        ("u".into(), false)
    );
    assert_eq!(phone.sent(), [Errand::Take]);
    assert!(!phone.told().unwrap().state.playing && !phone.idle());
}

#[tokio::test]
async fn a_song_started_right_after_the_music_came_here_plays_here() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["u", "y"], 0, true));
    phone.handle.choose(None);
    // the player has not even begun to take the music in
    let shown = phone.handle.tap(Command::Play {
        slug: "one".into(),
        tracks: songs(&["a", "b"]),
        index: 0,
        origin: None,
    });
    assert_eq!((shown.track.unwrap().name, shown.away), ("a".into(), None));
    phone.stage.found(plays(&["u", "y"], 0, true));
    phone.settle().await;
    assert_eq!(phone.rig.current(), "a");
    assert_eq!(phone.name(), "a");
    assert_eq!(phone.sent(), [Errand::Take]);
    assert!(phone.rig.deck.wants_play);
}

#[tokio::test]
async fn what_the_phones_own_player_reports_is_never_about_another_device() {
    let mut phone = Phone::playing(&["a", "b"], 0).await;
    phone.stage.taken();
    phone.stage.found(plays(&["u", "y"], 0, true));
    phone.settle().await;
    phone.handle.said(Some(Command::StepBack));
    phone.handle.said(Some(Command::Pause));
    phone.settle().await;
    assert_eq!(phone.sent(), []);
    assert_eq!(phone.name(), "u");
    // play was pressed on it
    phone.handle.said(Some(Command::Resume));
    phone.settle().await;
    assert_eq!(phone.sent(), [Errand::Take]);
    assert_eq!(phone.name(), "a");
}

#[tokio::test]
async fn music_moves_between_two_other_devices() {
    let mut phone = Phone::new().await;
    let tablet = device(TABLET, "tablet", vec![login()], true);
    phone.stage.connected(vec![desk(), tablet.clone()]);
    phone.stage.found(plays(&["w", "u", "y"], 1, true));
    phone.handle.choose(Some(TABLET));
    let (to, order) = phone.order();
    let (handed, _) = Phone::read(order);
    let state = handed.start.state;
    assert_eq!(
        (to, ids(&state.previous), ids(&state.upcoming)),
        (TABLET, "w".into(), "y".into())
    );
    assert!(phone.row(Some(TABLET)).pending && phone.row(Some(DESK)).current);
    phone
        .stage
        .found(told_by(TABLET, Some(login()), (*state).clone()));
    assert!(phone.row(Some(TABLET)).current && !phone.row(Some(TABLET)).pending);
    assert_eq!(phone.sent(), [], "the tablet has the desk pause itself");

    // an older app does not, so the phone does
    let old_desk = Device {
        about: None,
        ..desk()
    };
    phone.stage.connected(vec![old_desk, tablet]);
    phone.handle.choose(Some(DESK));
    assert_eq!(phone.order().0, DESK);
    phone.stage.found(old(DESK, &["u", "y"], true));
    assert_eq!(phone.order(), (TABLET, Asked::Pause));
}

#[tokio::test]
async fn music_only_moves_to_a_device_with_the_same_account() {
    let mut phone = Phone::playing(&["a", "b"], 0).await;
    let other = Login::new("one", "somebody", None, None);
    phone.stage.connected(vec![
        desk(),
        device(TABLET, "tablet", vec![other], true),
        device(9, "attic", vec![Login::new("two", "one", None, None)], true),
    ]);
    let service = || "One".to_owned();
    assert!(phone.row(Some(DESK)).reachable);
    let tablet = phone.row(Some(TABLET));
    assert_eq!(
        (tablet.reachable, tablet.note),
        (false, Some(DeviceNote::OtherAccount { service: service() }))
    );
    let attic = phone.row(Some(9));
    assert_eq!(
        (attic.reachable, attic.note),
        (false, Some(DeviceNote::SignedOut { service: service() }))
    );
    phone.handle.choose(Some(TABLET));
    assert_eq!(phone.sent(), []);
}

#[tokio::test]
async fn music_of_an_account_that_is_not_here_plays_on_beside_the_phone() {
    let mut phone = Phone::new().await;
    let other = Login::new("one", "somebody", None, None);
    phone
        .stage
        .found(told_by(DESK, Some(other), queue(&["u"], 0, true)));
    assert!(phone.handle.playback().away.is_none());
    let here = phone.row(None);
    assert!(!here.current && !here.reachable);
    assert_eq!(
        here.note,
        Some(DeviceNote::OtherAccount {
            service: "One".into()
        })
    );
    assert!(phone.row(Some(DESK)).current);
    phone.handle.choose(None);
    assert_eq!(phone.sent(), []);
    // what is started plays here and has it pause
    phone.rig.album(&["a"], 0);
    assert_eq!(phone.sent(), [Errand::Take]);
    assert!(phone.row(None).current);
}

#[tokio::test]
async fn a_change_of_the_accounts_reaches_the_others_and_the_rows() {
    let phone = Phone::playing(&["a"], 0).await;
    assert_eq!(phone.outbox.about.borrow().logins, [login()]);
    let mut rows = phone.outbox.rows.subscribe();
    rows.borrow_and_update();
    phone
        .stage
        .connected(vec![device(DESK, "desk", Vec::new(), true)]);
    assert!(rows.has_changed().unwrap());
    let follows = phone.stage.follow_accounts();
    let follows = tokio::time::timeout(Duration::from_millis(50), follows);
    let leaves = async { phone.rig.deck.accounts.sign_out("one") };
    let _ = tokio::join!(follows, leaves);
    assert!(phone.outbox.about.borrow().logins.is_empty());
}

#[tokio::test]
async fn a_device_that_an_order_does_not_reach_leaves_its_music_here() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["u", "y"], 0, true));
    phone.handle.tap(Command::Next);
    phone.stage.lost(DESK);
    phone.settle().await;
    assert_eq!(phone.problems(), lost("desk"));
    let shown = phone.handle.playback();
    assert_eq!((shown.status, shown.away), (Status::Paused, None));
    assert_eq!(phone.shown(), ("".into(), "u".into(), "y".into()));
    assert!(phone.stage.devices().is_empty());
}

#[tokio::test]
async fn a_new_connection_changes_nothing_by_itself() {
    let mut phone = Phone::playing(&["a", "b"], 0).await;
    phone.stage.found(plays(&["u"], 0, false));
    // the desk is said to play the song it was on, as one that fell asleep
    phone.stage.found(plays(&["u"], 0, true));
    phone.stage.wait(Duration::from_secs(11));
    phone.stage.opened();
    phone.stage.connected(vec![desk()]);
    phone.stage.found(plays(&["u"], 0, true));
    phone.settle().await;
    assert!(phone.rig.deck.wants_play);
    // while there was no connection the desk took playback with another one
    phone.stage.opened();
    phone.stage.found(plays(&["z"], 0, true));
    phone.settle().await;
    assert!(!phone.rig.deck.wants_play && phone.idle());
    assert_eq!(phone.name(), "z");
}

#[tokio::test]
async fn a_server_that_forgot_the_devices_leaves_the_stage_as_it_is() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["u"], 0, true));
    let there = |phone: &Phone| phone.handle.playback().away.is_some();
    // the phone is back before the desk
    phone.stage.opened();
    phone.stage.found(None);
    phone.stage.connected(Vec::new());
    phone.stage.wait(Duration::from_secs(15));
    phone.settle().await;
    assert!(there(&phone) && phone.name() == "u");
    // the desk is back, and tells of its song a moment later
    phone.stage.connected(vec![desk()]);
    assert!(there(&phone));
    phone.stage.found(plays(&["z"], 0, true));
    phone.stage.wait(Duration::from_secs(21));
    assert!(there(&phone) && phone.name() == "z");
}

#[tokio::test]
async fn a_device_that_stays_away_after_a_new_connection_leaves_the_stage() {
    let phone = Phone::new().await;
    phone.stage.found(plays(&["u"], 0, true));
    phone.stage.opened();
    phone.stage.found(None);
    phone.stage.connected(Vec::new());
    phone.stage.wait(Duration::from_secs(21));
    assert!(phone.handle.playback().away.is_none());
    assert!(phone.stage.devices().is_empty());
}

#[tokio::test]
async fn a_device_that_is_back_without_music_leaves_the_stage_soon() {
    let phone = Phone::new().await;
    phone.stage.found(plays(&["u"], 0, true));
    phone.stage.opened();
    phone.stage.found(None);
    phone.stage.connected(vec![desk()]);
    phone.stage.wait(Duration::from_secs(4));
    assert!(phone.handle.playback().away.is_none());
    assert_eq!(phone.name(), "");
}

#[tokio::test]
async fn a_claim_nobody_heard_of_goes_out_with_the_next_connection() {
    let mut phone = Phone::new().await;
    phone.rig.album(&["a"], 0);
    assert_eq!(phone.sent(), [Errand::Take]);
    phone.stage.opened();
    assert_eq!(phone.sent(), [Errand::Take]);
    // the desk took playback just before the others heard of the phone, and pauses for it
    phone.stage.taken();
    phone.stage.found(plays(&["u"], 0, true));
    phone.stage.took();
    phone.stage.found(plays(&["u"], 0, false));
    phone.stage.wait(Duration::from_secs(11));
    phone.settle().await;
    assert!(phone.rig.deck.wants_play && !phone.idle());
}

#[tokio::test]
async fn a_device_that_plays_on_after_both_set_out_has_playback() {
    let mut phone = Phone::new().await;
    phone.rig.album(&["a"], 0);
    phone.stage.taken();
    phone.stage.found(plays(&["u"], 0, true));
    phone.stage.took();
    phone.stage.wait(Duration::from_secs(11));
    phone.settle().await;
    assert!(!phone.rig.deck.wants_play && phone.idle());
    assert_eq!(phone.name(), "u");
}

#[tokio::test]
async fn nothing_of_the_other_devices_stays_after_a_sign_out() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["u"], 0, false));
    phone.stage.forget();
    phone.settle().await;
    assert!(phone.stage.devices().is_empty());
    assert_eq!(phone.name(), "");
}

#[tokio::test]
async fn a_phone_without_sonora_remote_plays_by_itself() {
    let mut phone = Phone::playing(&["a", "b"], 0).await;
    phone.stage.take_part(false);
    let song = |phone: &Phone| Some(phone.told()?.state.track.as_ref()?.id.clone());
    // the account hears of it for the friends, who see the song alone
    assert_eq!(song(&phone).as_deref(), Some("a"));
    let Now::Playing(told) = phone.outbox.now.borrow().0.clone() else {
        panic!("nothing plays");
    };
    assert_eq!(
        (told.next.len(), told.details, told.volume),
        (0, None, None)
    );
    assert!(phone.idle());
    assert!(phone.stage.devices().is_empty());
    phone.rig.album(&["c"], 0).reaches(30);
    phone.settle().await;
    assert!(phone.rig.deck.wants_play);
    assert_eq!(song(&phone).as_deref(), Some("c"));
    assert!(phone.idle());
    assert_eq!(phone.sent(), []);

    // it plays on as the listener switches that back on, so the others pause
    phone.stage.take_part(true);
    assert_eq!(song(&phone).as_deref(), Some("c"));
    phone.stage.opened();
    assert_eq!(phone.sent(), [Errand::Take]);
}

#[tokio::test]
async fn a_phone_that_rests_shows_the_others_once_sonora_remote_is_back_on() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["u"], 0, true));
    phone.stage.take_part(false);
    phone.settle().await;
    assert_eq!(phone.name(), "");
    phone.stage.take_part(true);
    phone.stage.opened();
    phone.stage.connected(vec![desk()]);
    phone.stage.found(plays(&["u"], 0, true));
    assert_eq!(phone.name(), "u");
    assert_eq!(phone.sent(), []);
}

/// A start another app sends, as [`hand_over`] writes it.
pub(super) fn start(state: Snapshot) -> Asked {
    let start = Play {
        state: Arc::new(state.handed_over()),
        preserve_queue: true,
        restart: true,
    };
    passed(&hand_over(&start, Some(login()), Some(7_000), |id| {
        Some(wired(id))
    }))
}

/// The player of an app on the desk that starts `ids` of an album.
pub(super) fn from_album(ids: &[&str], index: usize) -> Snapshot {
    Snapshot {
        context: Some(Collection::Album("al".into())),
        index: Some(index),
        ..queue(ids, index, true)
    }
}

/// How a song is queued by another app.
pub(super) fn queues(id: &str, spot: Spot, gap: Option<usize>) -> Asked {
    Asked::Queue {
        songs: vec![wired(id)],
        spot,
        gap,
    }
}
