//! The engine of a device against a device that the tests play themselves.

use music::connect::Elsewhere;
use music::equalizer::{Curve, EqualizerWriter};

use super::*;

struct Rig {
    network: Arc<Network>,
    player: Box<dyn Player>,
    events: Box<dyn PlaybackEvents>,
    requests: UnboundedReceiver<Request>,
    reports: UnboundedSender<Event>,
    /// What the kitchen speaker was given last.
    list: Snapshot,
}

fn song(name: &str) -> QueuedTrack {
    QueuedTrack {
        uid: format!("u-{name}"),
        ..QueuedTrack::new(name.into(), false)
    }
}

/// `names` as the queue, the playing song first.
fn queue(names: &str) -> Lineup {
    Lineup {
        songs: names.split(' ').map(song).collect(),
        repeat: Repeat::Off,
        whole: true,
    }
}

fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

fn config() -> PlaybackConfig {
    PlaybackConfig {
        tuning: Tuning::default(),
        position_interval: TICK,
        gain: 1.,
        equalizer: EqualizerWriter::new(false, false, Curve::bands(&[])).reader(),
        meter: Default::default(),
        analyzer: Default::default(),
        vault: None,
    }
}

impl Rig {
    async fn new() -> Self {
        let (link, requests, reports) = Connect::new("sonora".into());
        let network = Network::new();
        network.attach(Arc::new(link));
        network.choose((&rehearsal::speaker()).into());
        let (player, events) = network.factory().unwrap().start(config());
        let mut rig = Self {
            network,
            player,
            events,
            requests,
            reports,
            list: Snapshot::default(),
        };
        assert_eq!(rig.asked().await, "observe");
        rig
    }

    /// A speaker that plays the first of `names`.
    async fn playing(names: &str) -> Self {
        let mut rig = Self::new().await;
        rig.load(names).await;
        rig.asked().await;
        rig.plays(0, 0).await;
        rig.told().await;
        rig
    }

    async fn load(&mut self, names: &str) {
        self.network.line_up(queue(names));
        self.player
            .load(
                &TrackId::from(names.split(' ').next().unwrap()),
                Duration::ZERO,
                false,
            )
            .unwrap();
    }

    /// What the devices were asked for since the last call.
    async fn asked(&mut self) -> String {
        tokio::time::sleep(Duration::from_millis(1)).await;
        let mut asked = Vec::new();
        while let Ok(request) = self.requests.try_recv() {
            asked.push(match request {
                Request::Mode(Mode::Observe) => "observe".into(),
                Request::Mode(Mode::Off) => "off".into(),
                Request::Control(device, Order::Start(start)) => {
                    self.list = (*start.state).clone();
                    let names: Vec<_> = self
                        .list
                        .track
                        .iter()
                        .chain(&self.list.upcoming)
                        .map(|song| song.id.as_str())
                        .collect();
                    format!(
                        "{device} {} @{} {:?}",
                        names.join(" "),
                        self.list.position.as_secs(),
                        self.list.repeat.unwrap()
                    )
                }
                Request::Control(_, Order::Play) => "play".into(),
                Request::Control(_, Order::Pause) => "pause".into(),
                Request::Control(_, Order::Seek(at)) => format!("seek {}", at.as_secs()),
                Request::Control(_, Order::Repeat(repeat)) => format!("repeat {repeat:?}"),
                _ => "something else".into(),
            });
        }
        asked.join(", ")
    }

    /// What the queue was told since the last call, the ticking position left out.
    async fn told(&mut self) -> String {
        let mut told = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(1), self.events.next()).await
        {
            told.push(match event {
                PlaybackEvent::Playing { at, .. } => format!("playing @{}", at.as_secs()),
                PlaybackEvent::Paused { at, .. } => format!("paused @{}", at.as_secs()),
                PlaybackEvent::Seeked { at, .. } => format!("seeked @{}", at.as_secs()),
                PlaybackEvent::Ended { .. } => "ended".into(),
                PlaybackEvent::Commanded(Order::SelectQueue(uid)) => format!("at {uid}"),
                PlaybackEvent::Commanded(Order::Play) => "resumed".into(),
                PlaybackEvent::Commanded(Order::Pause) => "stopped".into(),
                PlaybackEvent::Commanded(Order::Released) => "released".into(),
                _ => continue,
            });
        }
        told.join(", ")
    }

    /// The song at `place` of the list as a device reports it.
    fn state(&self, place: usize, at: u64, playing: bool) -> Snapshot {
        let songs: Vec<_> = self
            .list
            .track
            .iter()
            .chain(&self.list.upcoming)
            .cloned()
            .collect();
        Snapshot {
            track: Some(songs[place].clone()),
            index: Some(place),
            upcoming: songs[place + 1..].to_vec(),
            position: secs(at),
            duration: secs(180),
            playing,
            stamp: Some(SystemTime::now()),
            ..Default::default()
        }
    }

    async fn report(&mut self, elsewhere: Option<(Device, Snapshot)>) {
        let elsewhere = elsewhere.map(|(device, state)| Elsewhere {
            device,
            state: Arc::new(state),
            ours: false,
        });
        let devices = vec![rehearsal::phone(), rehearsal::speaker()];
        self.reports
            .send(Event::Roster(Roster { devices, elsewhere }))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    async fn plays(&mut self, place: usize, at: u64) {
        self.report(Some((rehearsal::speaker(), self.state(place, at, true))))
            .await;
    }

    async fn stands(&mut self, place: usize, at: u64) {
        self.report(Some((rehearsal::speaker(), self.state(place, at, false))))
            .await;
    }

    async fn wait(&mut self, seconds: u64) {
        tokio::time::sleep(secs(seconds)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_device_gets_the_song_with_those_behind_it_and_is_heard_once_it_plays() {
    let mut rig = Rig::new().await;
    rig.load("a b c").await;
    assert_eq!(rig.asked().await, "speaker a b c @0 Off");
    assert_eq!(rig.told().await, "");
    rig.plays(0, 0).await;
    assert_eq!(rig.told().await, "playing @0");
    rig.wait(30).await;
    assert_eq!(rig.network.held().position().as_secs(), 30);
}

#[tokio::test(start_paused = true)]
async fn the_queue_follows_a_device_that_went_on_by_itself() {
    let mut rig = Rig::playing("a b c d").await;
    // Sonora slept through one song.
    rig.plays(2, 5).await;
    assert_eq!(rig.told().await, "at u-c");
    rig.load("c d").await;
    assert_eq!(
        (rig.told().await.as_str(), rig.asked().await.as_str()),
        ("playing @5", "")
    );
}

#[tokio::test(start_paused = true)]
async fn a_skip_starts_the_list_from_the_next_song() {
    let mut rig = Rig::playing("a b c").await;
    rig.load("b c").await;
    assert_eq!(rig.asked().await, "speaker b c @0 Off");
    // The song from before the skip is still reported.
    rig.report(Some((
        rehearsal::speaker(),
        Snapshot {
            track: Some(song("a")),
            index: Some(7),
            playing: true,
            ..Default::default()
        },
    )))
    .await;
    assert_eq!(rig.told().await, "");
    rig.plays(0, 0).await;
    assert_eq!(rig.told().await, "playing @0");
}

#[tokio::test(start_paused = true)]
async fn pause_and_play_reach_the_device_and_come_back_from_it() {
    let mut rig = Rig::playing("a b").await;
    rig.player.pause();
    assert_eq!(rig.asked().await, "pause");
    rig.stands(0, 10).await;
    assert_eq!(rig.told().await, "paused @10");
    rig.player.play();
    assert_eq!(rig.asked().await, "play");
    rig.plays(0, 10).await;
    assert_eq!(rig.told().await, "playing @10");
    // The buttons of the Spotify app.
    rig.stands(0, 12).await;
    assert_eq!(rig.told().await, "stopped");
    rig.player.pause();
    rig.plays(0, 12).await;
    assert_eq!(rig.told().await, "resumed");
    rig.player.play();
    assert_eq!(
        (rig.told().await.as_str(), rig.asked().await.as_str()),
        ("playing @12", "")
    );
}

#[tokio::test(start_paused = true)]
async fn a_seek_ignores_the_place_from_before_it() {
    let mut rig = Rig::playing("a b").await;
    rig.player.seek(secs(90));
    assert_eq!(rig.asked().await, "seek 90");
    rig.plays(0, 3).await;
    assert_eq!(rig.told().await, "");
    rig.plays(0, 90).await;
    assert!(rig.told().await.starts_with("seeked @90"));
}

#[tokio::test(start_paused = true)]
async fn edits_of_the_coming_songs_go_out_once_and_where_the_song_is() {
    let mut rig = Rig::playing("a b c").await;
    rig.wait(20).await;
    rig.network.line_up(queue("a c b"));
    rig.network.line_up(queue("a c"));
    assert_eq!(rig.asked().await, "");
    rig.wait(2).await;
    assert_eq!(rig.asked().await, "speaker a c @21 Off");
}

#[tokio::test(start_paused = true)]
async fn songs_added_behind_the_last_one_break_no_sound() {
    let mut rig = Rig::playing("a b").await;
    rig.network.line_up(queue("a b c"));
    rig.wait(5).await;
    assert_eq!(rig.asked().await, "");
    // The last song the device knows ends, and the queue brings the next.
    rig.plays(1, 0).await;
    rig.told().await;
    rig.load("b c").await;
    rig.told().await;
    rig.wait(181).await;
    assert_eq!(rig.told().await, "ended");
    rig.load("c").await;
    assert_eq!(rig.asked().await, "speaker c @0 Off");
}

#[tokio::test(start_paused = true)]
async fn an_edit_while_paused_waits_for_play() {
    let mut rig = Rig::playing("a b c").await;
    rig.player.pause();
    rig.stands(0, 10).await;
    rig.asked().await;
    rig.network.line_up(queue("a c"));
    rig.wait(3).await;
    assert_eq!(rig.asked().await, "");
    rig.player.play();
    assert_eq!(rig.asked().await, "speaker a c @10 Off");
}

#[tokio::test(start_paused = true)]
async fn repeat_is_set_without_starting_over() {
    let mut rig = Rig::playing("a b").await;
    rig.network.line_up(Lineup {
        repeat: Repeat::One,
        ..queue("a b")
    });
    rig.wait(3).await;
    assert_eq!(rig.asked().await, "repeat One");
    rig.network.line_up(Lineup {
        repeat: Repeat::All,
        ..queue("a b")
    });
    rig.wait(3).await;
    assert_eq!(rig.asked().await, "repeat All");
}

#[tokio::test(start_paused = true)]
async fn a_part_of_a_repeated_queue_does_not_go_round() {
    let mut rig = Rig::new().await;
    rig.network.line_up(Lineup {
        repeat: Repeat::All,
        whole: false,
        ..queue("a b")
    });
    rig.player.load(&"a".into(), Duration::ZERO, false).unwrap();
    assert_eq!(rig.asked().await, "speaker a b @0 Off");
}

#[tokio::test(start_paused = true)]
async fn songs_of_spotifys_own_after_the_last_one_are_stopped() {
    let mut rig = Rig::playing("a").await;
    rig.wait(179).await;
    rig.told().await;
    let own = Snapshot {
        track: Some(song("z")),
        index: Some(4),
        playing: true,
        stamp: Some(SystemTime::now()),
        ..Default::default()
    };
    rig.report(Some((rehearsal::speaker(), own))).await;
    assert_eq!(rig.told().await, "ended");
    rig.wait(3).await;
    assert_eq!(rig.asked().await, "pause");
}

#[tokio::test(start_paused = true)]
async fn another_client_that_takes_over_is_left_alone() {
    let mut rig = Rig::playing("a b").await;
    rig.wait(20).await;
    rig.told().await;
    let own = Snapshot {
        track: Some(song("z")),
        index: Some(0),
        playing: true,
        stamp: Some(SystemTime::now()),
        context: Some(music::connect::Collection::Album("z".into())),
        ..Default::default()
    };
    rig.report(Some((rehearsal::speaker(), own))).await;
    rig.wait(20).await;
    assert_eq!(
        (rig.told().await.as_str(), rig.asked().await.as_str()),
        ("released", "")
    );
    assert_eq!(rig.network.take_lost(), None);
    rig.player.play();
    assert_eq!(rig.asked().await, "speaker a b @20 Off");
}

#[tokio::test(start_paused = true)]
async fn music_moved_to_another_device_is_followed_there() {
    let mut rig = Rig::playing("a b").await;
    rig.report(Some((rehearsal::phone(), rig.state(0, 8, true))))
        .await;
    assert_eq!(rig.network.chosen().unwrap().name, "iPhone");
    assert_eq!(rig.told().await, "");
    rig.player.pause();
    assert_eq!(rig.network.held().held.as_ref().unwrap().device, "phone");
}

#[tokio::test(start_paused = true)]
async fn a_device_that_does_not_answer_is_named() {
    let mut rig = Rig::new().await;
    rig.load("a b").await;
    rig.wait(13).await;
    assert_eq!(rig.told().await, "released");
    assert_eq!(rig.network.take_lost().as_deref(), Some("Kitchen"));
}

#[tokio::test(start_paused = true)]
async fn a_device_that_vanishes_is_named_after_a_while() {
    let mut rig = Rig::playing("a b").await;
    rig.report(None).await;
    rig.wait(5).await;
    assert_eq!(rig.told().await, "");
    // The connection came back in time.
    rig.plays(0, 6).await;
    rig.wait(11).await;
    assert_eq!(rig.told().await, "");
    rig.report(None).await;
    rig.wait(11).await;
    assert_eq!(rig.told().await, "released");
    assert_eq!(rig.network.take_lost().as_deref(), Some("Kitchen"));
}

#[tokio::test(start_paused = true)]
async fn a_device_that_ignores_play_gets_the_list_once_more() {
    let mut rig = Rig::playing("a b").await;
    rig.player.pause();
    rig.stands(0, 10).await;
    rig.asked().await;
    rig.player.play();
    assert_eq!(rig.asked().await, "play");
    rig.wait(5).await;
    assert_eq!(rig.asked().await, "speaker a b @10 Off");
    rig.stands(0, 10).await;
    rig.told().await;
    rig.wait(5).await;
    assert_eq!(
        (rig.told().await.as_str(), rig.asked().await.as_str()),
        ("released", "")
    );
}

#[tokio::test(start_paused = true)]
async fn an_engine_that_was_replaced_reaches_the_device_no_more() {
    let mut rig = Rig::playing("a b").await;
    let old = std::mem::replace(
        &mut rig.player,
        rig.network.factory().unwrap().start(config()).0,
    );
    rig.load("a b").await;
    rig.asked().await;
    old.pause();
    drop(old);
    assert_eq!(rig.asked().await, "");
}

#[tokio::test(start_paused = true)]
async fn the_spotify_app_of_this_phone_is_found_once_it_opened() {
    let rig = Rig::new().await;
    let before = [];
    let (found, ()) = tokio::join!(rig.network.arrival(&before), async {
        tokio::time::sleep(secs(6)).await;
        let roster = Roster {
            devices: vec![rehearsal::speaker(), rehearsal::phone()],
            elsewhere: None,
        };
        rig.reports.send(Event::Roster(roster)).unwrap();
    });
    assert_eq!(found.unwrap().id, "phone");
    // One that was listed all along only has to wake up.
    let started = Instant::now();
    assert_eq!(
        rig.network.arrival(&["phone".into()]).await.unwrap().id,
        "phone"
    );
    assert_eq!(started.elapsed(), WAKING);
}

#[tokio::test(start_paused = true)]
async fn a_spotify_app_that_never_opens_is_given_up() {
    let rig = Rig::new().await;
    let started = Instant::now();
    assert_eq!(rig.network.arrival(&[]).await, None);
    assert_eq!(started.elapsed(), OPENING);
}

#[test]
fn only_spotify_turns_to_devices() {
    assert!(turns_to_devices("spotify"));
    assert!(
        !["youtube", "jellyfin", "apple", "deezer"]
            .into_iter()
            .any(turns_to_devices)
    );
}

#[tokio::test(start_paused = true)]
async fn publish_mode_activates_when_enabled_and_observe_wins_for_denied_devices() {
    let (link, mut requests, _reports) = Connect::new("phone".into());
    let network = Network::new();
    network.attach(Arc::new(link));
    network.configure(true, "Sonora (Pixel)".into());
    tokio::time::sleep(Duration::from_millis(1)).await;

    let mut seen = Vec::new();
    while let Ok(req) = requests.try_recv() {
        match req {
            Request::Rename(Naming::Custom(name)) => seen.push(format!("rename:{name}")),
            Request::Mode(Mode::Publish) => seen.push("publish".into()),
            Request::Mode(Mode::Observe) => seen.push("observe".into()),
            Request::Mode(Mode::Off) => seen.push("off".into()),
            _ => {}
        }
    }
    assert_eq!(seen, vec!["rename:Sonora (Pixel)", "publish"]);

    network.configure(false, "Sonora (Pixel)".into());
    tokio::time::sleep(Duration::from_millis(1)).await;
    let mut off = false;
    while let Ok(req) = requests.try_recv() {
        if matches!(req, Request::Mode(Mode::Off)) {
            off = true;
        }
    }
    assert!(off);

    network.configure(true, "Sonora (Pixel)".into());
    network.choose((&rehearsal::speaker()).into());
    tokio::time::sleep(Duration::from_millis(1)).await;
    let mut last_mode = None;
    while let Ok(req) = requests.try_recv() {
        if let Request::Mode(mode) = req {
            last_mode = Some(match mode {
                Mode::Observe => "observe",
                Mode::Publish => "publish",
                Mode::Off => "off",
            });
        }
    }
    assert_eq!(last_mode, Some("observe"));
}

#[tokio::test(start_paused = true)]
async fn connect_watcher_receives_volume_notices_and_transfer_commands() {
    #[derive(Default)]
    struct Seen {
        states: Mutex<Vec<ConnectState>>,
        volumes: Mutex<Vec<u8>>,
        notices: Mutex<Vec<ConnectNotice>>,
    }
    impl ConnectWatcher for Seen {
        fn state_changed(&self, state: ConnectState) {
            self.states.lock().unwrap().push(state);
        }
        fn volume(&self, percent: u8) {
            self.volumes.lock().unwrap().push(percent);
        }
        fn notice(&self, notice: ConnectNotice) {
            self.notices.lock().unwrap().push(notice);
        }
    }

    let (link, mut requests, reports) = Connect::new("phone".into());
    let network = Network::new();
    network.configure(true, "Sonora (Pixel)".into());
    network.attach(Arc::new(link));
    let watcher = Arc::new(Seen::default());
    network.set_connect_watcher(watcher.clone());

    reports.send(Event::Command(Order::Volume(0.5))).unwrap();
    reports
        .send(Event::TransferFailed("speaker".into()))
        .unwrap();
    let roster = Roster {
        devices: vec![rehearsal::speaker()],
        elsewhere: Some(Elsewhere {
            device: rehearsal::speaker(),
            state: Arc::new(Snapshot {
                playing: true,
                volume: 0.4,
                ..Default::default()
            }),
            ours: false,
        }),
    };
    reports.send(Event::Roster(roster)).unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;

    assert_eq!(*watcher.volumes.lock().unwrap(), vec![50]);
    assert_eq!(
        *watcher.notices.lock().unwrap(),
        vec![ConnectNotice::TransferFailed]
    );
    let latest = watcher.states.lock().unwrap().last().cloned().unwrap();
    assert!(latest.available && latest.enabled && latest.remote_playing);
    assert_eq!(latest.active_device.as_ref().unwrap().id, "speaker");
    assert_eq!(latest.active_device.as_ref().unwrap().volume, Some(40));

    // Outgoing volume + transfer + tapped transport forwarding.
    network.set_remote_volume(65);
    assert!(network.takes(&Command::Tapped(1, Box::new(Command::Toggle))));
    network.transfer(Some("speaker".into()));
    network.transfer(None);
    tokio::time::sleep(Duration::from_millis(5)).await;

    let mut controls = Vec::new();
    let mut transfers = Vec::new();
    while let Ok(req) = requests.try_recv() {
        match req {
            Request::Control(id, Order::Volume(v)) => {
                controls.push(format!("vol:{id}:{:.2}", v));
            }
            Request::Control(id, Order::Pause) => controls.push(format!("pause:{id}")),
            Request::Transfer(id) => transfers.push(id),
            _ => {}
        }
    }
    assert_eq!(controls, vec!["vol:speaker:0.65", "pause:speaker"]);
    assert_eq!(transfers, vec!["speaker", "phone"]);
}

#[tokio::test(start_paused = true)]
async fn publish_deduplicates_snapshots_and_resets_on_off() {
    let (link, mut requests, _reports) = Connect::new("phone".into());
    let network = Network::new();
    network.configure(true, "Sonora (Pixel)".into());
    network.attach(Arc::new(link));

    let snap1 = Arc::new(Snapshot {
        playing: true,
        volume: 0.5,
        position: Duration::from_secs(10),
        track: Some(QueuedTrack::new("t1".into(), false)),
        ..Default::default()
    });
    // The same snapshot twice, and one that says nothing new: it goes out once.
    network.publish(Some(snap1.clone()));
    network.publish(Some(snap1.clone()));
    network.publish(Some(Arc::new(Snapshot {
        volume: 0.502,
        position: Duration::from_secs(11),
        ..(*snap1).clone()
    })));
    assert_eq!(published(&mut requests, |_| true), 1);

    // A pause is news.
    network.publish(Some(Arc::new(Snapshot {
        playing: false,
        ..(*snap1).clone()
    })));
    assert_eq!(published(&mut requests, |_| true), 1);

    // Clearing what was published goes out once, however often it is said.
    network.publish(None);
    network.publish(None);
    assert_eq!(published(&mut requests, |snapshot| snapshot.is_none()), 1);

    // Turning Connect off forgets what was published, so it goes out again afterwards.
    network.configure(false, "Sonora (Pixel)".into());
    network.configure(true, "Sonora (Pixel)".into());
    assert_eq!(published(&mut requests, |_| true), 0);
    network.publish(Some(snap1));
    assert_eq!(published(&mut requests, |_| true), 1);
}

/// How many snapshots `wanted` saw published since the last call.
fn published(
    requests: &mut UnboundedReceiver<Request>,
    wanted: impl Fn(&Option<Arc<Snapshot>>) -> bool,
) -> usize {
    let mut count = 0;
    while let Ok(request) = requests.try_recv() {
        if let Request::Publish(snapshot) = request
            && wanted(&snapshot)
        {
            count += 1;
        }
    }
    count
}

#[tokio::test(start_paused = true)]
async fn remote_toggle_optimistically_updates_playing_and_transfer_releases_claim() {
    #[derive(Default)]
    struct Seen(Mutex<Vec<ConnectState>>);
    impl ConnectWatcher for Seen {
        fn state_changed(&self, state: ConnectState) {
            self.0.lock().unwrap().push(state);
        }
        fn volume(&self, _percent: u8) {}
        fn notice(&self, _notice: ConnectNotice) {}
    }

    let (link, mut requests, reports) = Connect::new("phone".into());
    let network = Network::new();
    network.configure(true, "Sonora (Pixel)".into());
    network.attach(Arc::new(link));
    let watcher = Arc::new(Seen::default());
    network.set_connect_watcher(watcher.clone());

    let roster = Roster {
        devices: vec![rehearsal::speaker()],
        elsewhere: Some(Elsewhere {
            device: rehearsal::speaker(),
            state: Arc::new(Snapshot {
                playing: true,
                ..Default::default()
            }),
            ours: false,
        }),
    };
    reports.send(Event::Roster(roster)).unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let latest = watcher.0.lock().unwrap().last().cloned().unwrap();
    assert!(latest.remote_playing);
    while requests.try_recv().is_ok() {}

    // A tap pauses the device with the screen following along, and the next one plays it again.
    assert!(network.takes(&Command::Toggle));
    assert!(!watcher.0.lock().unwrap().last().unwrap().remote_playing);
    assert_eq!(controls(&mut requests), vec!["pause:speaker"]);

    assert!(network.takes(&Command::Toggle));
    assert!(watcher.0.lock().unwrap().last().unwrap().remote_playing);
    assert_eq!(controls(&mut requests), vec!["play:speaker"]);

    // Music taken back to this phone is carried out here, and handed on once it left again.
    network.transfer(None);
    assert!(!network.takes(&Command::Next));
    network.transfer(Some("speaker".into()));
    assert!(network.takes(&Command::Next));
}

/// The transport commands the device was given since the last call.
fn controls(requests: &mut UnboundedReceiver<Request>) -> Vec<String> {
    let mut controls = Vec::new();
    while let Ok(request) = requests.try_recv() {
        match request {
            Request::Control(id, Order::Play) => controls.push(format!("play:{id}")),
            Request::Control(id, Order::Pause) => controls.push(format!("pause:{id}")),
            _ => {}
        }
    }
    controls
}

#[tokio::test(start_paused = true)]
async fn jam_actions_require_publish_mode() {
    #[derive(Default)]
    struct Seen {
        notices: Mutex<Vec<ConnectNotice>>,
    }
    impl ConnectWatcher for Seen {
        fn state_changed(&self, _state: ConnectState) {}
        fn volume(&self, _percent: u8) {}
        fn notice(&self, notice: ConnectNotice) {
            self.notices.lock().unwrap().push(notice);
        }
    }

    let (link, mut requests, _reports) = Connect::new("phone".into());
    let network = Network::new();
    network.attach(Arc::new(link));
    let watcher = Arc::new(Seen::default());
    network.set_connect_watcher(watcher.clone());
    tokio::time::sleep(Duration::from_millis(1)).await;
    assert!(!network.connect_state().enabled, "the mode starts off");

    network.start_jam();
    network.peek_jam("link".into());
    network.join_jam("link".into());
    tokio::time::sleep(Duration::from_millis(5)).await;

    assert_eq!(
        *watcher.notices.lock().unwrap(),
        vec![
            ConnectNotice::JamNeedsConnect,
            ConnectNotice::JamNeedsConnect,
            ConnectNotice::JamNeedsConnect
        ]
    );
    let mut jams = 0;
    while let Ok(req) = requests.try_recv() {
        if matches!(req, Request::Start | Request::Peek(_) | Request::Join(_)) {
            jams += 1;
        }
    }
    assert_eq!(jams, 0);
}

#[tokio::test(start_paused = true)]
async fn jam_requests_and_events_round_trip() {
    #[derive(Default)]
    struct Seen {
        notices: Mutex<Vec<ConnectNotice>>,
    }
    impl ConnectWatcher for Seen {
        fn state_changed(&self, _state: ConnectState) {}
        fn volume(&self, _percent: u8) {}
        fn notice(&self, notice: ConnectNotice) {
            self.notices.lock().unwrap().push(notice);
        }
    }

    let (link, mut requests, reports) = Connect::new("phone".into());
    let network = Network::new();
    network.configure(true, "Sonora (Pixel)".into());
    network.attach(Arc::new(link));
    let watcher = Arc::new(Seen::default());
    network.set_connect_watcher(watcher.clone());

    tokio::time::sleep(Duration::from_millis(1)).await;
    while requests.try_recv().is_ok() {}

    network.start_jam();
    network.peek_jam("jam-link".into());
    network.join_jam("jam-link".into());
    network.kick_jam_member("other".into());
    network.leave_jam();
    tokio::time::sleep(Duration::from_millis(5)).await;

    let mut sent = Vec::new();
    while let Ok(req) = requests.try_recv() {
        sent.push(match req {
            Request::Start => "start".into(),
            Request::Peek(link) => format!("peek:{link}"),
            Request::Join(link) => format!("join:{link}"),
            Request::Kick(member) => format!("kick:{member}"),
            Request::Leave => "leave".into(),
            _ => continue,
        });
    }
    assert_eq!(
        sent,
        vec!["start", "peek:jam-link", "join:jam-link", "kick:other", "leave"]
    );

    let member = |id: &str, username: &str, name: &str| MusicJamMember {
        id: id.into(),
        username: username.into(),
        name: name.into(),
        ..Default::default()
    };
    let jam = |members: Vec<MusicJamMember>, link: Option<&str>| MusicJam {
        members,
        owner: true,
        link: link.map(str::to_owned),
    };

    reports
        .send(Event::Invite(Some(MusicInvite {
            link: "jam-link".into(),
            jam: jam(vec![member("m1", "henk", "Henk")], Some("jam-link")),
        })))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let invite = network.connect_state().invite.unwrap();
    assert_eq!(invite.link, "jam-link");
    assert_eq!(invite.jam.members.len(), 1);

    network.dismiss_jam_invite();
    assert!(network.connect_state().invite.is_none());

    reports
        .send(Event::Jam(Some(jam(
            vec![
                member("m1", "henk", "Henk"),
                member("m2", "anna", "Anna"),
            ],
            Some("jam-link"),
        ))))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let state = network.connect_state();
    let current = state.jam.clone().unwrap();
    assert!(state.invite.is_none());
    assert!(current.owner);
    assert_eq!(current.members.len(), 2);
    assert_eq!(current.link.as_deref(), Some("jam-link"));
    assert_eq!(network.jam_member_name("m1").as_deref(), Some("Henk"));
    assert_eq!(network.jam_member_name("anna").as_deref(), Some("Anna"));

    // A partial update carries no link, so the link of an owned Jam is kept.
    reports
        .send(Event::Jam(Some(jam(
            vec![member("m1", "henk", "Henk")],
            None,
        ))))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let current = network.connect_state().jam.unwrap();
    assert!(current.owner);
    assert_eq!(current.link.as_deref(), Some("jam-link"));
    assert_eq!(current.members.len(), 1);

    reports.send(Event::Jam(None)).unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert!(network.connect_state().jam.is_none());

    reports.send(Event::JamFailed).unwrap();
    reports.send(Event::LeaveFailed).unwrap();
    reports.send(Event::Invite(None)).unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    assert_eq!(
        *watcher.notices.lock().unwrap(),
        vec![
            ConnectNotice::JamFailed,
            ConnectNotice::JamLeaveFailed,
            ConnectNotice::JamFailed
        ]
    );
}
