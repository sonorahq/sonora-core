//! Keeps sign-ins out of the lists an app writes. The cover addresses of a Subsonic or Plex server
//! carry what signs the listener in, so a list stores them with those values blank. The values
//! themselves lie beside the account's sign-in and go with it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::Deserialize;

use crate::{credentials, picture};

const FILE: &str = "covers.json";

/// The query parameters that sign a cover's address, by the text that tells such an address.
const SIGNED: [(&str, &[&str]); 2] = [
    ("/rest/getCoverArt?", &["u", "t", "s"]),
    ("X-Plex-Token=", &["X-Plex-Token"]),
];

/// Where a server answers with a picture and nothing else. A list can hold an address somebody else
/// wrote, and signing any other would have the server do in the listener's name whatever it asks.
const PICTURES: [&str; 2] = ["/rest/getCoverArt", "/photo/:/transcode"];

/// The values that sign one server's covers, by parameter.
type Signature = BTreeMap<String, String>;

/// What signs the covers of one account, by the scheme and host of the server that takes it. An
/// account can move to another server, and neither may be sent what signs in to the other.
type Servers = BTreeMap<String, Signature>;

/// The shapes `covers.json` was written in.
#[derive(Deserialize)]
#[serde(untagged)]
enum Kept {
    Servers(Servers),
    /// One signature that names no server, which the first versions of the phone apps wrote.
    Nameless(Signature),
}

/// The signatures of every account, by its slug. Learning and forgetting one writes or deletes a
/// small file.
pub struct Covers {
    known: Mutex<HashMap<String, Servers>>,
    /// The accounts that signed out. A list of theirs that is still being written teaches nothing.
    closed: Mutex<HashSet<String>>,
    /// Where an account's signatures are kept. Without it nothing outlives this object.
    folder: Option<fn(&str) -> PathBuf>,
}

impl Default for Covers {
    fn default() -> Self {
        Self::new()
    }
}

impl Covers {
    /// Keeps the signatures in the accounts' own folders.
    pub fn new() -> Self {
        Self {
            known: Mutex::default(),
            closed: Mutex::default(),
            folder: Some(credentials::dir),
        }
    }

    /// Keeps the signatures nowhere but here, for tests.
    pub fn in_memory() -> Self {
        Self {
            known: Mutex::default(),
            closed: Mutex::default(),
            folder: None,
        }
    }

    /// `cover` of the account `slug` with its signature blank, which is kept for [`Self::signed`].
    pub fn bare(&self, slug: &str, cover: &str) -> String {
        let mut signature = Signature::new();
        let bare = rewrite(cover, |key, value| {
            if !value.is_empty() {
                signature.insert(key.to_owned(), value.to_owned());
            }
            Some(String::new())
        });
        if !signature.is_empty() {
            self.learn(slug, server(cover), signature);
        }
        bare.unwrap_or_else(|| cover.to_owned())
    }

    /// `cover` as the server answers it, or nothing when it was stored blank and no signature for
    /// its server is known or the address is not that of a picture. One that was never signed comes back
    /// as it is.
    pub fn signed(&self, slug: &str, cover: &str) -> Option<String> {
        if !SIGNED.iter().any(|(mark, _)| cover.contains(mark)) {
            return Some(cover.to_owned());
        }
        let mut known = self.held();
        let servers = known
            .entry(slug.to_owned())
            .or_insert_with(|| self.read(slug));
        let named = servers.get(server(cover));
        let signature = named
            .or_else(|| servers.get("").filter(|_| picture::is_own(cover)))
            .filter(|_| is_picture(cover));
        rewrite(cover, |key, value| match value.is_empty() {
            true => signature?.get(key).cloned(),
            false => Some(value.to_owned()),
        })
    }

    /// Forgets the signatures of an account that signed out, and learns none for it until
    /// [`Self::open`] is called.
    pub fn forget(&self, slug: &str) {
        self.closed().insert(slug.to_owned());
        self.held().remove(slug);
        if let Some(folder) = self.folder {
            credentials::remove(&folder(slug).join(FILE));
        }
    }

    /// Learns signatures for `slug` again, which was signed in to.
    pub fn open(&self, slug: &str) {
        self.closed().remove(slug);
    }

    fn learn(&self, slug: &str, server: &str, signature: Signature) {
        let mut known = self.held();
        if self.closed().contains(slug) {
            return;
        }
        let servers = known
            .entry(slug.to_owned())
            .or_insert_with(|| self.read(slug));
        if servers.get(server) == Some(&signature) {
            return;
        }
        servers.remove("");
        servers.insert(server.to_owned(), signature);
        let Some(folder) = self.folder else { return };
        let written = serde_json::to_vec(servers)
            .map_err(anyhow::Error::from)
            .and_then(|bytes| credentials::write(&folder(slug).join(FILE), &bytes));
        if let Err(error) = written {
            log::warn!("covers: the signature of {slug} is not kept: {error:#}");
        }
    }

    fn read(&self, slug: &str) -> Servers {
        self.folder
            .and_then(|folder| std::fs::read(folder(slug).join(FILE)).ok())
            .map(|bytes| parse(&bytes))
            .unwrap_or_default()
    }

    fn closed(&self) -> MutexGuard<'_, HashSet<String>> {
        self.closed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn held(&self) -> MutexGuard<'_, HashMap<String, Servers>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `cover` without what signs the listener in, which is the same for every sign-in.
pub fn blank(cover: &str) -> String {
    rewrite(cover, |_, _| Some(String::new())).unwrap_or_else(|| cover.to_owned())
}

/// Reads `covers.json` in either shape. A nameless signature goes under an empty server, which
/// signs for the ones the listener signed in to until the account's own server teaches one.
fn parse(bytes: &[u8]) -> Servers {
    match serde_json::from_slice(bytes) {
        Ok(Kept::Servers(servers)) => servers,
        Ok(Kept::Nameless(signature)) => Servers::from([(String::new(), signature)]),
        Err(_) => Servers::new(),
    }
}

/// Whether the server at `address` answers it with a picture, by the path alone.
fn is_picture(address: &str) -> bool {
    let path = address.split(['?', '#']).next().unwrap_or_default();
    PICTURES.iter().any(|picture| path.ends_with(picture))
}

/// The scheme and host of an address.
fn server(address: &str) -> &str {
    let host = address.find("://").map_or(0, |at| at + 3);
    let end = address[host..]
        .find('/')
        .map_or(address.len(), |at| host + at);
    &address[..end]
}

/// `cover` with each signing parameter's value replaced in its place, since the providers compare
/// addresses as text. Nothing when `value` has none for one of them.
fn rewrite(cover: &str, mut value: impl FnMut(&str, &str) -> Option<String>) -> Option<String> {
    let Some((_, keys)) = SIGNED.iter().find(|(mark, _)| cover.contains(mark)) else {
        return Some(cover.to_owned());
    };
    let Some((path, query)) = cover.split_once('?') else {
        return Some(cover.to_owned());
    };
    let parts: Option<Vec<String>> = query
        .split('&')
        .map(|part| match part.split_once('=') {
            Some((key, old)) if keys.contains(&key) => Some(format!("{key}={}", value(key, old)?)),
            _ => Some(part.to_owned()),
        })
        .collect();
    Some(format!("{path}?{}", parts?.join("&")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUBSONIC: &str = "https://a.example/rest/getCoverArt?u=ada&t=tok&s=salt&v=1.16.1&c=sonora&f=json&id=al-1&size=300";
    const PLEX: &str =
        "https://b.example/photo/:/transcode?width=300&url=%2Flib&X-Plex-Token=secret";

    #[test]
    fn a_stored_cover_has_no_sign_in_and_gets_it_back() {
        let covers = Covers::in_memory();
        for (slug, cover, secrets) in [
            ("subsonic", SUBSONIC, vec!["ada", "tok", "salt"]),
            ("plex", PLEX, vec!["secret"]),
        ] {
            let bare = covers.bare(slug, cover);
            assert!(
                secrets.iter().all(|secret| !bare.contains(secret)),
                "{bare}"
            );
            assert_eq!(covers.bare(slug, &bare), bare);
            assert_eq!(covers.signed(slug, &bare).as_deref(), Some(cover));
            covers.forget(slug);
            assert_eq!(covers.signed(slug, &bare), None);
        }
    }

    #[test]
    fn a_list_written_after_the_sign_out_brings_no_sign_in_back() {
        let covers = Covers::in_memory();
        let bare = covers.bare("plex", PLEX);
        covers.forget("plex");
        assert_eq!(covers.bare("plex", PLEX), bare);
        assert_eq!(covers.signed("plex", &bare), None);
        covers.open("plex");
        covers.bare("plex", PLEX);
        assert_eq!(covers.signed("plex", &bare).as_deref(), Some(PLEX));
    }

    #[test]
    fn a_server_is_never_sent_what_signs_in_to_another() {
        let covers = Covers::in_memory();
        let moved = SUBSONIC
            .replace("a.example", "c.example")
            .replace("t=tok", "t=other");
        let old = covers.bare("subsonic", SUBSONIC);
        let bare = covers.bare("subsonic", &moved);
        assert_eq!(covers.signed("subsonic", &old).as_deref(), Some(SUBSONIC));
        assert_eq!(covers.signed("subsonic", &bare), Some(moved));
        let elsewhere = old.replace("a.example", "d.example");
        assert_eq!(covers.signed("subsonic", &elsewhere), None);
    }

    #[test]
    fn only_the_address_of_a_picture_is_signed() {
        let covers = Covers::in_memory();
        covers.bare("subsonic", SUBSONIC);
        covers.bare("plex", PLEX);
        for (slug, address) in [
            (
                "subsonic",
                "https://a.example/rest/deletePlaylist?id=1&u=&t=&s=&x=/rest/getCoverArt?",
            ),
            (
                "subsonic",
                "https://a.example/rest/deletePlaylist?u=&t=&s=#/rest/getCoverArt?",
            ),
            (
                "plex",
                "https://b.example/library/sections/1/refresh?X-Plex-Token=",
            ),
            (
                "plex",
                "https://b.example/library/sections/1/refresh?x=/photo/:/transcode&X-Plex-Token=",
            ),
        ] {
            assert_eq!(covers.signed(slug, address), None, "{address}");
        }
    }

    #[test]
    fn a_signature_kept_without_its_server_signs_until_one_is_learned() {
        let covers = Covers::in_memory();
        let kept = parse(br#"{"s":"salt","t":"tok","u":"ada"}"#);
        covers.held().insert("subsonic".into(), kept);
        let whole = SUBSONIC.replace("a.example", "nameless.example");
        let bare = blank(&whole);
        assert_eq!(covers.signed("subsonic", &bare), None);
        picture::trust("https://nameless.example");
        assert_eq!(covers.signed("subsonic", &bare), Some(whole));
        assert_eq!(covers.signed("subsonic", &blank(SUBSONIC)), None);
        covers.bare("subsonic", &SUBSONIC.replace("a.example", "c.example"));
        assert_eq!(covers.signed("subsonic", &bare), None);
        let servers = covers.held()["subsonic"].clone();
        assert_eq!(parse(&serde_json::to_vec(&servers).unwrap()), servers);
    }

    #[test]
    fn a_blank_address_is_the_same_for_every_sign_in_and_names_none() {
        let again = SUBSONIC
            .replace("t=tok", "t=other")
            .replace("s=salt", "s=pepper");
        assert_eq!(blank(SUBSONIC), blank(&again));
        for (cover, secret) in [
            (SUBSONIC, "tok"),
            (SUBSONIC, "salt"),
            (SUBSONIC, "ada"),
            (PLEX, "secret"),
        ] {
            assert!(!blank(cover).contains(secret));
        }
        assert_ne!(blank(SUBSONIC), blank(&SUBSONIC.replace("al-1", "al-2")));
    }

    #[test]
    fn a_public_cover_stays_as_it_is() {
        let covers = Covers::in_memory();
        let cover = "https://i.ytimg.com/vi/x/hq.jpg?s=1&t=2";
        assert_eq!(blank(cover), cover);
        assert_eq!(covers.bare("youtube", cover), cover);
        assert_eq!(covers.signed("youtube", cover).as_deref(), Some(cover));
    }
}
