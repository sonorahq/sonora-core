//! The phone among the devices of a service's own network, such as Spotify Connect.

use account::connect::{About, listing};
use music::connect::{
    Command as Asked, Connect, Device as Listed, DeviceKind, Elsewhere, Event, Mode, Request,
    Roster, Snapshot, Start as Play,
};

use super::far::{DESK, Phone, desk, device, ids, login, queue};
use super::*;
use crate::player::far::{DeviceNote, Errand};

/// A phone whose account `one` has a network of its own.
struct Networked {
    phone: Phone,
    requests: UnboundedReceiver<Request>,
    /// Kept for the network not to end.
    _events: UnboundedSender<Event>,
}

fn speaker() -> Listed {
    Listed {
        id: "kitchen".into(),
        unit: None,
        name: "Kitchen".into(),
        kind: DeviceKind::Speaker,
        volume: 0.5,
    }
}

/// The network with the speaker, which has `state`.
fn roster(state: Option<Snapshot>) -> Roster {
    Roster {
        devices: vec![speaker()],
        elsewhere: state.map(|state| Elsewhere {
            device: speaker(),
            ours: false,
            state: Arc::new(state),
        }),
    }
}

impl Networked {
    async fn new() -> Self {
        let phone = Phone::new().await;
        let (link, requests, events) = Connect::new("phone".into());
        let link = Arc::new(link.with_queue_jump());
        phone.rig.deck.accounts.connect("one", link);
        for id in ["a", "b", "c", "d", "u", "v", "w"] {
            phone.rig.deck.accounts.remember("one", songs(&[id]));
        }
        phone.stage.join_networks();
        phone.stage.wake(true, true);
        let mut networked = Self {
            phone,
            requests,
            _events: events,
        };
        assert_eq!(networked.asked(), ["rename", "publish"]);
        networked
    }

    /// Has the phone hear `roster`.
    fn reports(&self, state: Option<Snapshot>) {
        self.hears(Event::Roster(roster(state)));
    }

    fn hears(&self, event: Event) {
        self.phone.handle.hear("one", event);
    }

    /// What the phone asked of its network since.
    fn asked(&mut self) -> Vec<String> {
        let told = |now: &Snapshot| {
            let song = now.track.as_ref().map_or("", |row| &row.id);
            format!("{song} {}", if now.playing { "plays" } else { "waits" })
        };
        let text = |request| match request {
            Request::Mode(Mode::Publish) => "publish".to_owned(),
            Request::Mode(_) => "leave".to_owned(),
            Request::Rename(_) => "rename".to_owned(),
            Request::Publish(None) => "nothing".to_owned(),
            Request::Publish(Some(now)) => told(&now),
            Request::Transfer(to) => format!("transfer to {to}"),
            Request::Jump { track, forward, .. } => format!("jump to {} {forward}", track.id),
            Request::Control(to, Asked::Start(start)) => {
                format!("{to}: start {}", told(&start.state))
            }
            Request::Control(to, Asked::Enqueue { id, .. }) => format!("{to}: queue {id}"),
            Request::Control(to, command) => format!("{to}: {command:?}"),
            _ => "something else".to_owned(),
        };
        let asked = std::iter::from_fn(|| self.requests.try_recv().ok());
        let mut asked: Vec<_> = asked.map(text).collect();
        // a place in the song that changed is told again
        asked.dedup();
        asked
    }

    /// The id the phone lists the speaker under.
    fn speaker(&self) -> i64 {
        let rows = self.phone.stage.devices();
        let row = rows.iter().find(|row| row.name == "Kitchen");
        row.and_then(|row| row.id).unwrap()
    }
}

#[tokio::test]
async fn a_speaker_that_plays_shows_in_place_of_the_phone_and_is_controlled() {
    let mut phone = Networked::new().await;
    phone.reports(Some(queue(&["a", "b", "c"], 1, true)));
    assert_eq!(phone.phone.shown(), ("a".into(), "b".into(), "c".into()));
    let playback = phone.phone.handle.playback();
    let away = playback.away.unwrap();
    assert_eq!(
        (away.name.as_str(), away.volume, away.edits_queue),
        ("Kitchen", Some(50), false)
    );
    assert_eq!(playback.status, Status::Playing);
    let row = phone.phone.row(Some(phone.speaker()));
    assert!(row.current && row.note == Some(DeviceNote::Playing));

    let uid = phone.phone.handle.queue().upcoming[0].uid.clone();
    phone.phone.handle.send(Command::Toggle);
    phone.phone.handle.send(Command::Jump(uid));
    phone.phone.stage.set_volume(30);
    phone
        .phone
        .handle
        .send(queued("one", &["u"], QueuePlacement::Next));
    assert_eq!(
        phone.asked(),
        [
            "kitchen: Pause",
            "jump to c true",
            "kitchen: Volume(0.3)",
            "kitchen: queue u"
        ]
    );
    assert_eq!(phone.phone.sent(), []);
    // it shows at once what was asked of it
    assert_eq!(phone.phone.name(), "c");
    assert_eq!(phone.phone.handle.playback().away.unwrap().volume, Some(30));
}

#[tokio::test]
async fn a_song_that_starts_here_takes_playback_until_the_network_gives_it_away() {
    let mut phone = Networked::new().await;
    phone.reports(Some(queue(&["u"], 0, true)));
    phone.phone.rig.album(&["a", "b"], 0).reaches(30);
    let asked = phone.asked();
    assert_eq!(asked.first().map(String::as_str), Some("kitchen: Pause"));
    assert_eq!(asked.last().map(String::as_str), Some("a plays"));
    assert_eq!(phone.phone.name(), "a");

    phone.hears(Event::Command(Asked::Released));
    phone.reports(Some(queue(&["v"], 0, true)));
    phone.phone.settle().await;
    assert!(!phone.phone.rig.deck.wants_play);
    assert_eq!(phone.phone.name(), "v");
    assert_eq!(phone.asked(), ["nothing"]);
}

#[tokio::test]
async fn the_music_here_moves_to_the_speaker_with_its_queue() {
    let mut phone = Networked::new().await;
    phone.reports(None);
    phone.phone.rig.album(&["a", "b"], 0).reaches(30);
    phone.asked();
    let speaker = phone.speaker();
    phone.phone.handle.choose(Some(speaker));
    assert_eq!(phone.asked(), ["transfer to kitchen"]);
    assert!(phone.phone.row(Some(speaker)).pending);
    phone.hears(Event::Command(Asked::Released));
    phone.reports(Some(queue(&["a", "b"], 0, true)));
    let row = phone.phone.row(Some(speaker));
    assert!(row.current && !row.pending);

    // and back again
    phone.phone.handle.choose(None);
    phone.phone.settle().await;
    phone.phone.rig.sounds();
    assert_eq!(phone.phone.rig.current(), "a");
    let asked = phone.asked();
    assert_eq!(asked[..2], ["nothing", "kitchen: Pause"]);
    assert_eq!(asked.last().unwrap(), "a plays");
    assert!(phone.phone.row(None).current);
}

#[tokio::test]
async fn a_queue_that_was_never_played_here_starts_on_the_speaker() {
    let mut phone = Networked::new().await;
    phone.reports(None);
    phone.phone.stage.connected(vec![desk()]);
    phone
        .phone
        .stage
        .found(super::far::plays(&["a", "b"], 0, true));
    let speaker = phone.speaker();
    phone.phone.handle.choose(Some(speaker));
    assert_eq!(phone.asked(), ["kitchen: start a plays"]);
    phone.reports(Some(queue(&["a", "b"], 0, true)));
    // the account does not tell the app that had the music
    assert_eq!(phone.phone.order(), (DESK, account::Order::Pause));
}

#[tokio::test]
async fn a_paused_song_here_takes_nothing_from_a_device_that_plays() {
    let mut phone = Networked::new().await;
    phone.reports(None);
    phone.phone.rig.album(&["a", "b"], 0).reaches(30);
    phone.phone.rig.send(Command::Pause);
    assert_eq!(phone.asked(), ["a plays", "a waits"]);
    phone.phone.stage.wake(false, false);
    assert_eq!(phone.asked(), ["leave"]);
    phone.phone.stage.wake(true, true);
    assert_eq!(phone.asked(), ["rename", "publish"]);
    phone.reports(Some(queue(&["v"], 0, true)));
    assert_eq!(phone.asked(), Vec::<String>::new());
    assert_eq!(phone.phone.name(), "v");

    // with nothing playing elsewhere the network hears of it again
    phone.phone.rig.send(Command::Resume);
    phone.phone.rig.sounds().send(Command::Pause);
    phone.phone.stage.wake(false, false);
    phone.phone.stage.wake(true, true);
    phone.asked();
    phone.reports(None);
    assert_eq!(phone.asked(), ["a waits"]);
}

#[tokio::test]
async fn a_paused_song_brought_here_takes_playback_from_the_network() {
    let mut phone = Networked::new().await;
    phone.reports(Some(queue(&["a", "b"], 0, true)));
    phone.reports(Some(queue(&["a", "b"], 0, false)));
    phone.phone.handle.choose(None);
    phone.phone.settle().await;
    assert_eq!(phone.asked(), ["a waits"]);
    assert!(phone.phone.row(None).current);
}

#[tokio::test]
async fn a_queue_edit_made_elsewhere_keeps_the_songs_the_network_was_not_told_of() {
    let mut phone = Networked::new().await;
    phone.reports(None);
    let names: Vec<String> = (0..120).map(|song| format!("s{song}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    phone.phone.rig.deck.accounts.remember("one", songs(&names));
    phone.phone.rig.album(&names, 0).reaches(30);
    let order = &phone.phone.rig.deck.order;
    let upcoming = order.connect_upcoming().skip(1).take(79);
    let upcoming = upcoming.collect();
    phone.hears(Event::Command(Asked::SetQueue { upcoming }));
    phone.phone.settle().await;
    assert_eq!(phone.phone.rig.deck.order.upcoming().count(), 118);
    assert!(phone.phone.rig.upcoming().starts_with("s2 s3"));
    assert!(phone.phone.rig.upcoming().ends_with("s118 s119"));
}

#[tokio::test]
async fn a_sonora_app_on_the_network_is_listed_once() {
    let phone = Networked::new().await;
    let about = About {
        logins: vec![login()],
        listed: vec![listing("one", "kitchen")],
        ..About::default()
    };
    let twin = account::Device {
        about: Some(serde_json::to_value(about).unwrap()),
        ..device(DESK, "desk", vec![login()], false)
    };
    phone.reports(Some(queue(&["a"], 0, true)));
    assert_eq!(phone.phone.stage.devices().len(), 3);
    phone.phone.stage.connected(vec![twin]);
    let names: Vec<_> = phone.phone.stage.devices();
    let names: Vec<_> = names.iter().map(|row| row.name.as_str()).collect();
    assert_eq!(names, ["", "desk"]);
    let about = phone.phone.outbox.about.borrow().clone();
    assert_eq!(about.listed, [listing("one", "phone")]);
}

#[tokio::test]
async fn the_network_needs_no_sonora_account() {
    let mut phone = Networked::new().await;
    phone.phone.stage.take_part(false);
    phone.reports(Some(queue(&["a"], 0, true)));
    assert_eq!(phone.phone.name(), "a");
    phone.phone.rig.send(Command::Play {
        slug: "one".into(),
        tracks: songs(&["c", "d"]),
        index: 0,
        origin: None,
    });
    phone.phone.rig.sounds();
    assert_eq!(phone.asked(), ["kitchen: Pause", "c plays"]);
    assert_eq!(phone.phone.sent(), Vec::<Errand>::new());
    assert_eq!(phone.phone.name(), "c");
}

#[tokio::test]
async fn what_another_device_sends_plays_here() {
    let mut phone = Networked::new().await;
    phone.reports(Some(queue(&["a", "b", "c"], 1, true)));
    phone.hears(Event::Command(Asked::Start(Play {
        state: Arc::new(queue(&["a", "b", "c"], 1, true)),
        preserve_queue: true,
        restart: true,
    })));
    phone.phone.settle().await;
    phone.phone.rig.sounds();
    assert_eq!(phone.phone.shown(), ("a".into(), "b".into(), "c".into()));
    assert!(phone.phone.handle.playback().away.is_none());
    // the network has stopped the speaker by itself
    assert_eq!(phone.asked(), ["b plays"]);
    let line = phone.phone.told().unwrap();
    assert_eq!(ids(&line.state.upcoming), "c");
}
