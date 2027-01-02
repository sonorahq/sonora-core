//! The listener's Sonora account: signing in to it in the browser or with a mailed code, and keeping the
//! history here and the one it holds the same. It is an account of its own and works whichever provider is signed
//! in, or none. No UI toolkit underneath.

mod browser;
pub mod connect;
mod friends;
mod live;
mod now;
pub mod place;

use std::fmt;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use archive::history::Store;
use music::answer::Bounded as _;
use music::cover::is_public;
use music::{
    ArtistRef, Isrc, ItemId, SongRef, Track, TrackId, TrackMeta, UNKNOWN_ARTIST, credentials, link,
    picture,
};
use reqwest::{Method, RequestBuilder, StatusCode, Url};
use serde::{Deserialize, Serialize};
use wire::{AskCode, Enter, Entered, Synced};

pub use archive::history::Favorite;
pub use browser::Browser;
pub use friends::{
    Glance, befriend, dismiss, feed, friends, glance, invite, named, suggest, unfriend,
};
pub use live::{News, follow, introduce, order, pass_orders, take};
pub use now::{GAP, Now, Told, pass_on};
pub use wire::{
    Amount, Artist, Asked, Bar, Device, Echo, Elsewhere, Friend, Friends, Heard, Invited,
    MOST_NEXT, Order, Past, Person, Playing, Ranked, Repeat, SessionAsk, Song, Spot, Stats,
};

/// The official server.
pub const OFFICIAL: &str = "https://sono.rs";
/// What the account goes by among the scrobbling services, in the settings of every app.
pub const SCROBBLER: &str = "sonora";
/// The folder the sign-in is kept in, among those of the providers.
const FOLDER: &str = "sonora";
/// How long a request waits for its answer.
const PATIENCE: Duration = Duration::from_secs(20);

/// A listener signed in on this device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    /// The server the account is on.
    pub server: String,
    token: String,
    /// What the listener goes by there.
    pub name: String,
    pub email: String,
    /// What the server calls the listener's picture. See [`Member::picture`].
    #[serde(default)]
    face: Option<String>,
}

/// What the account says about the listener, who may change it on the web at any time.
#[derive(Deserialize)]
struct Profile {
    name: String,
    email: String,
    face: Option<String>,
}

impl Member {
    /// The address of the listener's page.
    pub fn page(&self) -> String {
        self.page_of(&self.name)
    }

    /// The address of the listener's picture, when they have one.
    pub fn picture(&self) -> Option<String> {
        Some(self.face(self.face.as_deref()?))
    }
}

/// Why the server turned a request down, for the app to say in its own words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The address is not one mail can be sent to.
    BadAddress,
    /// The server takes no new accounts.
    Closed,
    /// The code is wrong or ran out.
    WrongCode,
    /// The sign-in was finished in the browser too late.
    Expired,
    /// Nothing at the address lets an app sign in through the browser, as on an older server.
    NotAServer,
    /// The device was signed out from elsewhere.
    SignedOut,
    /// Too much was asked in a short time.
    Busy,
    /// The device an order is for is not connected.
    Away,
}

impl Refusal {
    /// The refusal behind an error, if it is one.
    pub fn of(error: &anyhow::Error) -> Option<Self> {
        error.downcast_ref().copied()
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadAddress => "the server cannot send mail to this address",
            Self::Closed => "the server takes no new accounts",
            Self::WrongCode => "the code is wrong or ran out",
            Self::Expired => "the sign-in ran out",
            Self::NotAServer => "the server has no sign-in for apps",
            Self::SignedOut => "the device was signed out",
            Self::Busy => "the server was asked too often",
            Self::Away => "the device is not connected",
        })
    }
}

impl std::error::Error for Refusal {}

/// The address of the server `typed` stands for, or the official one when nothing is typed. A bare
/// host is taken to mean https, except on this computer.
pub fn address(typed: &str) -> Option<String> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Some(OFFICIAL.to_owned());
    }
    let here = ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .any(|host| typed == *host || typed.starts_with(&format!("{host}:")));
    let written = match (typed.contains("://"), here) {
        (true, _) => typed.to_owned(),
        (false, true) => format!("http://{typed}"),
        (false, false) => format!("https://{typed}"),
    };
    let url = Url::parse(&written).ok()?;
    url.host_str()?;
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

/// Has the server mail a code to `email`.
pub async fn ask(server: &str, email: &str) -> Result<()> {
    let asked = AskCode {
        email: email.to_owned(),
    };
    let request = http().post(format!("{server}/api/session")).json(&asked);
    send(request, |status| match status {
        StatusCode::BAD_REQUEST => Some(Refusal::BadAddress),
        StatusCode::FORBIDDEN => Some(Refusal::Closed),
        _ => None,
    })
    .await?;
    Ok(())
}

/// What stands before the name of a device in the list of the listener's devices.
const APP: &str = "Sonora on ";

/// What the listener calls the device the account knows as `device`.
pub fn called(device: &str) -> &str {
    device.strip_prefix(APP).unwrap_or(device)
}

/// Signs this device in with the mailed code. `device` is what the listener calls it.
pub async fn enter_as(server: &str, email: &str, code: &str, device: &str) -> Result<Member> {
    let entered = Enter {
        email: email.to_owned(),
        code: code.to_owned(),
        device: Some(format!("{APP}{device}")),
    };
    let request = http()
        .post(format!("{server}/api/session/code"))
        .json(&entered);
    let Entered { token, name } = send(request, |status| match status {
        StatusCode::BAD_REQUEST => Some(Refusal::BadAddress),
        StatusCode::FORBIDDEN => Some(Refusal::WrongCode),
        _ => None,
    })
    .await?
    .json_within()
    .await
    .context("cannot read the sign-in")?;
    trust(server);
    Ok(Member {
        server: server.to_owned(),
        token,
        name,
        email: email.trim().to_lowercase(),
        face: None,
    })
}

/// The sign-in with the name, address and picture the account has now.
pub async fn refresh(member: &Member) -> Result<Member> {
    let profile: Profile = signed(member, Method::GET, "/api/session", |request| request)
        .await?
        .json_within()
        .await
        .context("cannot read the account")?;
    Ok(Member {
        name: profile.name,
        email: profile.email,
        face: profile.face,
        ..member.clone()
    })
}

/// Keeps the sign-in for the next launch. It writes a file, so it blocks.
pub fn keep(member: &Member) -> Result<()> {
    let body = serde_json::to_vec(member).context("cannot encode the sign-in")?;
    credentials::write(&file(), &body).context("cannot keep the sign-in")
}

/// The listener who signed in here before. It reads a file, so it blocks.
pub fn restore() -> Option<Member> {
    let body = std::fs::read(file()).ok()?;
    let member: Member = serde_json::from_slice(&body)
        .inspect_err(|error| log::warn!("account: cannot read the sign-in: {error}"))
        .ok()?;
    trust(&member.server);
    Some(member)
}

/// The address the pictures of the accounts on `server` lie under.
fn faces(server: &str) -> String {
    format!("{server}/api/faces/")
}

/// Lets pictures load from `server`, and lets other listeners name the picture of their account
/// there.
fn trust(server: &str) {
    picture::trust(server);
    picture::share(&faces(server));
}

/// Forgets the sign-in of this device.
pub fn forget() {
    credentials::remove(&file());
}

/// Ends the sign-in on the server. What the device handed in stays with the account.
pub async fn leave(member: &Member) -> Result<()> {
    signed(member, Method::DELETE, "/api/session", |request| request).await?;
    Ok(())
}

/// A song that plays, as the account is told of it. A file of the listener's own goes without its
/// path, and a cover from the listener's own server does not go at all.
pub fn song(provider: &str, track: &Track) -> Song {
    Song {
        provider: provider.to_owned(),
        track: track
            .id
            .as_ref()
            .and_then(TrackId::provider)
            .unwrap_or_default()
            .to_owned(),
        name: track.name.clone(),
        artists: match track.artist_refs.is_empty() {
            true => vec![Artist {
                name: track.artists.to_string(),
                ..Artist::default()
            }],
            false => track
                .artist_refs
                .iter()
                .map(|artist| Artist {
                    name: artist.name.clone(),
                    id: artist.id.as_ref().map(|id| id.as_str().to_owned()),
                    channel: artist.channel,
                })
                .collect(),
        },
        album: track.album.to_string(),
        album_id: track.album_id.as_ref().map(|id| id.as_str().to_owned()),
        cover: track
            .cover
            .as_deref()
            .filter(|cover| is_public(cover))
            .map(str::to_owned),
        duration_ms: track.duration.as_millis() as u64,
        explicit: track.explicit,
        isrc: track
            .meta
            .isrc
            .as_deref()
            .and_then(Isrc::read)
            .map(String::from),
    }
}

/// The track that `song` stands for on a device signed in to the same service. It cannot be played
/// when it is a file of another device. What the server says may only name a song of a service and a
/// cover on the web, never a file, a share or a stream for this device to open. Its names are cut to a
/// length that can be drawn.
pub fn track(song: &Song) -> Track {
    let names: Vec<&str> = song.artists.iter().map(|artist| &*artist.name).collect();
    let id = (!song.track.is_empty())
        .then(|| TrackId::from(song.track.as_str()))
        .filter(|id| id.provider().is_some());
    Track {
        playable: id.is_some(),
        id,
        name: song.name.clone(),
        artists: names.join(", ").into(),
        artist_refs: song
            .artists
            .iter()
            .map(|artist| ArtistRef {
                name: artist.name.clone(),
                id: artist.id.as_deref().map(ItemId::read),
                channel: artist.channel,
            })
            .collect(),
        album: song.album.as_str().into(),
        album_id: song.album_id.as_deref().map(ItemId::read),
        cover: song
            .cover
            .as_deref()
            .filter(|cover| picture::is_web(cover))
            .map(Into::into),
        duration: music::length(Duration::from_millis(song.duration_ms)),
        explicit: song.explicit,
        meta: TrackMeta {
            isrc: song.isrc.as_deref().and_then(Isrc::read).map(String::from),
            ..TrackMeta::default()
        }
        .into(),
        ..Track::default()
    }
    .fitted()
}

/// What finds `song` on another service, or `None` for a song without a title.
pub fn song_ref(song: &Song) -> Option<SongRef> {
    let artists = song.artists.iter().map(|artist| artist.name.trim());
    (!song.name.trim().is_empty()).then(|| SongRef {
        title: song.name.clone(),
        artists: artists
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect(),
        album: song.album.clone(),
        duration: music::length(Duration::from_millis(song.duration_ms)),
        isrc: song.isrc.as_deref().and_then(Isrc::read),
        explicit: song.explicit,
    })
}

/// Whether the slugs `one` and `other` stand for the same service. A second account with a service has a
/// number behind the service's own slug.
pub fn same_service(one: &str, other: &str) -> bool {
    let service = |slug: &str| {
        slug.split_once('-')
            .map_or(slug, |(service, _)| service)
            .to_owned()
    };
    service(one) == service(other)
}

/// Tells the account what plays here, or that nothing does.
async fn playing(member: &Member, playing: &Playing) -> Result<()> {
    signed(member, Method::POST, "/api/playing", |request| {
        request.json(playing)
    })
    .await?;
    Ok(())
}

/// Hands the changes made here to the account and takes in the ones made elsewhere, until both sides
/// hold the same. Returns whether the history here changed. It stops once another account was signed in
/// to, whose history is not for `member`.
pub async fn sync(member: &Member, store: &Store) -> Result<bool> {
    let mut changed = false;
    let mut visit = None;
    loop {
        let reader = store.clone();
        let sent = tokio::task::spawn_blocking(move || reader.outgoing())
            .await
            .context("the read stopped")??;
        let Some(sent) = sent else {
            return Ok(changed);
        };
        if *visit.get_or_insert(sent.visit) != sent.visit {
            // what the log holds from here on is for the account signed in to since
            return Ok(changed);
        }
        let answer: Synced = signed(member, Method::POST, "/api/sync", |request| {
            request.json(&sent.asked)
        })
        .await?
        .json_within()
        .await
        .context("cannot read what the account holds")?;
        if answer.more && !sent.more && answer.seq <= sent.asked.since {
            bail!("the account promises more and tells nothing new");
        }
        let more = sent.more || answer.more;
        let writer = store.clone();
        changed |= tokio::task::spawn_blocking(move || writer.take_in(&sent, &answer))
            .await
            .context("the write stopped")??;
        if !more {
            return Ok(changed);
        }
    }
}

/// A favorite song as the account is told of it, or `None` for something that is no song or a file
/// without tags.
pub fn favorite(track: &Track) -> Option<Favorite> {
    track.id.as_ref().filter(|id| !id.is_station())?;
    let artist = match track.artist_refs.first() {
        Some(artist) => artist.name.clone(),
        None => track.artists.to_string(),
    };
    let named = !artist.trim().is_empty() && artist != UNKNOWN_ARTIST;
    (named && !track.name.trim().is_empty()).then(|| Favorite {
        artist,
        title: track.name.clone(),
        at: track.added_at.map(|at| at.saturating_mul(1_000)),
    })
}

/// Tells the account of the songs in `favorites` it has not heard of and of the likes
/// [`Store::unloved`] noted. What cannot be sent is found again the next time.
pub async fn love(member: &Member, store: &Store, favorites: Vec<Favorite>) -> Result<()> {
    let reader = store.clone();
    let untold = tokio::task::spawn_blocking(move || reader.untold(&favorites))
        .await
        .context("the read stopped")??;
    for part in untold {
        signed(member, Method::POST, "/api/loves", |request| {
            request.json(&part.asked)
        })
        .await?;
        let writer = store.clone();
        tokio::task::spawn_blocking(move || writer.told(&part))
            .await
            .context("the write stopped")??;
    }
    Ok(())
}

/// Sends a request in the listener's name.
async fn signed(
    member: &Member,
    method: Method,
    path: &str,
    fill: impl FnOnce(RequestBuilder) -> RequestBuilder,
) -> Result<reqwest::Response> {
    let request = http()
        .request(method, format!("{}{path}", member.server))
        .bearer_auth(&member.token);
    send(fill(request), |status| {
        (status == StatusCode::UNAUTHORIZED).then_some(Refusal::SignedOut)
    })
    .await
}

/// Sends a request and turns an answer that is no success into an error, a [`Refusal`] when `refusal`
/// knows what its status means there.
async fn send(
    request: RequestBuilder,
    refusal: impl FnOnce(StatusCode) -> Option<Refusal>,
) -> Result<reqwest::Response> {
    let answer = request.send().await.context("cannot reach the server")?;
    let status = answer.status();
    if status.is_success() {
        return Ok(answer);
    }
    match refusal(status) {
        Some(refusal) => Err(refusal.into()),
        None if status == StatusCode::TOO_MANY_REQUESTS => Err(Refusal::Busy.into()),
        None => bail!("the server answered {status}"),
    }
}

/// The client every request to a server goes through. It is of this crate alone, so [`reconnect`] leaves
/// the connections to every other service as they are.
static HTTP: LazyLock<Mutex<reqwest::Client>> = LazyLock::new(|| Mutex::new(client()));

/// Has every request from now on go over a new connection. One that led through a network that is gone
/// looks open for long, and whatever is sent over it waits in vain.
pub fn reconnect() {
    *HTTP.lock().unwrap_or_else(PoisonError::into_inner) = client();
}

fn http() -> reqwest::Client {
    HTTP.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn client() -> reqwest::Client {
    tls::builder()
        .timeout(PATIENCE)
        // the server's pulse keeps the open connection alive, and probes in between would wake a phone's radio
        .tcp_keepalive(None)
        .tcp_keepalive_interval(None)
        .tcp_keepalive_retries(None)
        // a code or the history sent on elsewhere would reach a server nobody signed in to
        .redirect(link::same_host())
        .build()
        .unwrap_or_default()
}

fn file() -> PathBuf {
    credentials::dir(FOLDER).join(credentials::FILE)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use music::cover::signed::Covers;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    use super::*;

    #[test]
    fn an_address_reads_the_way_it_is_typed() {
        for (typed, address) in [
            ("", Some(OFFICIAL)),
            ("  ", Some(OFFICIAL)),
            ("fm.ada.example", Some("https://fm.ada.example")),
            ("fm.ada.example/user/ada", Some("https://fm.ada.example")),
            ("localhost:8080", Some("http://localhost:8080")),
            ("http://192.168.0.2:8080/", Some("http://192.168.0.2:8080")),
            ("ftp://ada.example", None),
            ("two words", None),
        ] {
            assert_eq!(super::address(typed).as_deref(), address, "{typed}");
        }
    }

    #[test]
    fn a_song_of_the_account_names_nothing_on_this_device() {
        let told = |id: &str, cover: &str| {
            track(&Song {
                track: id.to_owned(),
                cover: Some(cover.to_owned()),
                duration_ms: u64::MAX,
                ..Song::default()
            })
        };
        for id in [
            "local:/home/ada/Song.flac",
            r"local:\\files.example\share\Song.flac",
            "station:http://192.168.0.1/",
        ] {
            let track = told(id, "https://a.example/1.jpg");
            assert!(track.id.is_none() && !track.playable, "{id}");
            assert!(track.cover.is_some());
        }
        for cover in [
            "file:///dev/zero",
            r"file://\\files.example\share\1.png",
            r"\\files.example\share\1.png",
            "/home/ada/1.png",
        ] {
            let track = told("7", cover);
            assert_eq!(track.cover, None, "{cover}");
            assert!(track.id.is_some() && track.playable);
        }
        assert_eq!(told("7", "").duration, music::LONGEST_TRACK);
    }

    /// The server passes the songs of an order on unread, and a queue is drawn and saved.
    #[test]
    fn a_song_of_the_account_has_names_that_can_be_drawn() {
        let long = "a\u{301}".repeat(100_000);
        let track = track(&Song {
            track: "7".to_owned(),
            name: long.clone(),
            album: long.clone(),
            artists: vec![Artist {
                name: long,
                ..Artist::default()
            }],
            ..Song::default()
        });
        let names = [&*track.name, &*track.artists, &*track.album];
        for name in names.into_iter().chain([&*track.artist_refs[0].name]) {
            assert!(name.len() <= 1024 && name.starts_with('a'));
        }
    }

    #[test]
    fn a_song_keeps_its_recording_on_the_way_to_another_device() {
        let mut played = Track::default();
        played
            .meta
            .edit(|meta| meta.isrc = Some("GBAAP0300011".to_owned()));
        let told = track(&song("spotify", &played));
        assert_eq!(told.meta.isrc.as_deref(), Some("GBAAP0300011"));

        let unreadable = Song {
            isrc: Some("no code".to_owned()),
            ..Song::default()
        };
        assert_eq!(track(&unreadable).meta.isrc, None);
    }

    /// Answers every request on a port of its own with `answer` and counts them.
    async fn server(answer: String) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                if stream.read(&mut [0; 4096]).await.unwrap_or_default() == 0 {
                    continue;
                }
                stream.write_all(answer.as_bytes()).await.ok();
                stream.shutdown().await.ok();
            }
        });
        (address, asked)
    }

    fn member(server: String) -> Member {
        Member {
            server,
            token: "token".into(),
            name: "ada".into(),
            email: String::new(),
            face: None,
        }
    }

    #[tokio::test]
    async fn a_code_is_never_sent_on_to_another_host() {
        let (elsewhere, asked) = server("HTTP/1.1 500 No\r\n\r\n".into()).await;
        let elsewhere = elsewhere.replace("127.0.0.1", "localhost");
        let (home, _) = server(format!(
            "HTTP/1.1 307 Moved\r\nLocation: {elsewhere}/\r\nContent-Length: 0\r\n\r\n"
        ))
        .await;
        assert!(enter_as(&home, "ada@a.example", "1", "desk").await.is_err());
        assert_eq!(asked.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_server_that_always_promises_more_is_left() {
        let folder = tempfile::tempdir().unwrap();
        let database = storage::Database::at(folder.path().join("state.sqlite"));
        let store = Store::new(database, Arc::new(Covers::in_memory()));
        store.join().unwrap();
        let body = r#"{"seq":0,"more":true,"history":{}}"#;
        let (home, asked) = server(format!(
            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ))
        .await;
        let synced = timeout(Duration::from_secs(5), sync(&member(home), &store)).await;
        assert!(synced.expect("the sync ends").is_err());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }
}
