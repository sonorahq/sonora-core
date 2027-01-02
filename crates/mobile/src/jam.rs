//! The Jam of the Spotify account, a group session in which everyone hears the same music. Spotify keeps it,
//! and the phone takes part as one of the account's devices, so it needs Spotify Connect to be on.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use music::connect::{self, Event, Request};

use crate::Sonora;
use crate::connect::SPOTIFY;

/// One person in a Jam.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct JamMember {
    /// What removing them goes by.
    pub id: String,
    /// The account of theirs, which opens their profile.
    pub username: String,
    pub name: String,
    pub image: Option<String>,
    pub host: bool,
    pub you: bool,
}

/// A Jam, whether the listener is in it or was only asked to join.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct Jam {
    pub members: Vec<JamMember>,
    /// Whether the listener started it, so leaving ends it for everyone.
    pub owner: bool,
    /// The link that brings others in, for the one who started it.
    pub link: Option<String>,
}

/// A Jam that a link leads to, for the listener to join or not.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct JamInvite {
    pub link: String,
    pub jam: Jam,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct JamState {
    /// Whether a Jam can be started or joined right now.
    pub available: bool,
    pub jam: Option<Jam>,
    pub invite: Option<JamInvite>,
}

/// What the listener is to hear of a Jam.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum JamNotice {
    /// It could not be started or joined.
    Failed,
    /// The link names no Jam that goes on.
    Unreadable,
    LeaveFailed,
    /// The listener keeps the phone off Spotify Connect, without which there are no Jams.
    NeedsConnect,
    /// The listener ended the Jam for everyone.
    Ended,
    /// The listener left the Jam of somebody else.
    Left,
}

/// Hears of the Jam, from a background thread.
#[uniffi::export(with_foreign)]
pub trait JamWatcher: Send + Sync {
    fn changed(&self, state: JamState);
    fn notice(&self, notice: JamNotice);
}

impl From<connect::Jam> for Jam {
    fn from(jam: connect::Jam) -> Self {
        let member = |member: connect::JamMember| JamMember {
            id: member.id,
            username: member.username,
            name: member.name,
            image: member.image,
            host: member.host,
            you: member.you,
        };
        Self {
            members: jam.members.into_iter().map(member).collect(),
            owner: jam.owner,
            link: jam.link,
        }
    }
}

#[derive(Default)]
struct State {
    shown: JamState,
    /// What the app was told last.
    told: JamState,
    /// A link that was opened before the phone was one of Spotify's devices.
    asked: Option<String>,
    /// Whether the listener asked to leave and has yet to be out.
    leaving: bool,
}

/// What is known of the Jam of the Spotify account.
#[derive(Default)]
pub(crate) struct Jams {
    state: Mutex<State>,
    watcher: Mutex<Option<Arc<dyn JamWatcher>>>,
}

impl Jams {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn tell(&self, tell: impl FnOnce(&dyn JamWatcher)) {
        // the app may ask for something right away, so nothing stays locked while it hears
        let watcher = {
            let watcher = self.watcher.lock().unwrap_or_else(PoisonError::into_inner);
            watcher.clone()
        };
        if let Some(watcher) = watcher {
            tell(&*watcher);
        }
    }

    /// Makes `change` and tells the app what came of it.
    fn change(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.state());
        self.announce();
    }

    /// Tells the app how the Jam stands once that changed. It must not be called with the stage locked, since
    /// the app may look at the player at once.
    pub fn announce(&self) {
        let mut state = self.state();
        if state.told == state.shown {
            return;
        }
        let now = state.shown.clone();
        state.told = now.clone();
        drop(state);
        self.tell(|watcher| watcher.changed(now));
    }

    pub fn is_on(&self) -> bool {
        self.state().shown.jam.is_some()
    }

    /// Takes in whether the phone is one of Spotify's devices. Answers the link that waited for it. The app
    /// hears of it with the next [`Self::announce`].
    pub fn joined(&self, available: bool) -> Option<String> {
        let mut state = self.state();
        state.shown = JamState {
            available,
            ..JamState::default()
        };
        state.leaving = false;
        state.asked.take_if(|_| available)
    }

    /// Takes in what Spotify tells of a Jam.
    pub fn hear(&self, event: Event) {
        let mut notice = None;
        match event {
            Event::Jam(jam) => self.change(|state| {
                let known = state.shown.jam.take();
                let owned = known.as_ref().is_some_and(|known| known.owner);
                let mut jam = jam.map(Jam::from);
                // an update to the listener's own Jam can come without its link and its owner, and a Jam with
                // another host is not theirs
                if let (Some(jam), Some(known)) = (&mut jam, known)
                    && known.owner
                    && jam.link.is_none()
                    && !jam.members.iter().any(|member| member.host && !member.you)
                {
                    (jam.owner, jam.link) = (true, known.link);
                }
                if jam.is_some() {
                    state.shown.invite = None;
                } else if std::mem::take(&mut state.leaving) {
                    notice = Some(match owned {
                        true => JamNotice::Ended,
                        false => JamNotice::Left,
                    });
                }
                state.shown.jam = jam;
            }),
            Event::Invite(invite) => {
                if invite.is_none() {
                    notice = Some(JamNotice::Unreadable);
                }
                self.change(|state| {
                    state.shown.invite = invite.map(|invite| JamInvite {
                        link: invite.link,
                        jam: invite.jam.into(),
                    });
                });
            }
            Event::JamFailed => notice = Some(JamNotice::Failed),
            Event::LeaveFailed => {
                self.state().leaving = false;
                notice = Some(JamNotice::LeaveFailed);
            }
            _ => {}
        }
        if let Some(notice) = notice {
            self.tell(|watcher| watcher.notice(notice));
        }
    }

    /// What the member that Spotify knows as `id` is called.
    pub fn name_of(&self, id: &str) -> Option<String> {
        let state = self.state();
        let mut members = state.shown.jam.as_ref()?.members.iter();
        let member = members.find(|member| member.id == id || member.username == id)?;
        (!member.name.is_empty()).then(|| member.name.clone())
    }
}

impl Sonora {
    /// Asks something of Spotify about a Jam, which takes the phone to be one of its devices.
    fn ask_jam(&self, request: Request) {
        let network = self.accounts.joined(SPOTIFY);
        match network.filter(|_| self.accounts.jams.state().shown.available) {
            Some(network) => network.send(request),
            None => (self.accounts.jams).tell(|watcher| watcher.notice(JamNotice::NeedsConnect)),
        }
    }
}

#[uniffi::export]
impl Sonora {
    /// Tells `watcher` of the Jam of the Spotify account from now on, and how it stands right now.
    pub fn watch_jam(&self, watcher: Arc<dyn JamWatcher>) {
        let jams = &self.accounts.jams;
        *jams.watcher.lock().unwrap_or_else(PoisonError::into_inner) = Some(watcher.clone());
        let mut state = jams.state();
        let now = state.shown.clone();
        state.told = now.clone();
        drop(state);
        watcher.changed(now);
    }

    pub fn jam_state(&self) -> JamState {
        self.accounts.jams.state().shown.clone()
    }

    /// Starts a Jam with the music of the account. It has its link once Spotify made it.
    pub fn start_jam(&self) {
        self.ask_jam(Request::Start);
    }

    /// Looks up the Jam that `link` leads to, which then is in [`JamState::invite`]. A link that opened the
    /// app waits until the phone is one of Spotify's devices.
    pub fn peek_jam(&self, link: String) {
        let mut state = self.accounts.jams.state();
        if !state.shown.available && self.accounts.settings.joins(SPOTIFY) {
            state.asked = Some(link);
            return;
        }
        drop(state);
        self.ask_jam(Request::Peek(link));
    }

    /// Joins the Jam of the invite on show. Spotify then has the phone play along.
    pub fn join_jam(&self) {
        let invite = self.jam_state().invite;
        self.dismiss_jam_invite();
        if let Some(invite) = invite {
            self.ask_jam(Request::Join(invite.link));
        }
    }

    pub fn dismiss_jam_invite(&self) {
        self.accounts.jams.change(|state| state.shown.invite = None);
    }

    /// Leaves the Jam, which ends it for everyone when the listener started it.
    pub fn leave_jam(&self) {
        self.accounts.jams.state().leaving = true;
        self.ask_jam(Request::Leave);
    }

    /// Takes the member `id` out of the listener's own Jam.
    pub fn remove_from_jam(&self, id: String) {
        self.ask_jam(Request::Kick(id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Seen(Mutex<Vec<JamNotice>>);

    impl JamWatcher for Seen {
        fn changed(&self, _: JamState) {}
        fn notice(&self, notice: JamNotice) {
            self.0.lock().unwrap().push(notice);
        }
    }

    fn jam(owner: bool, link: Option<&str>) -> connect::Jam {
        connect::Jam {
            members: vec![connect::JamMember {
                id: "m1".into(),
                username: "ada".into(),
                name: "Ada".into(),
                ..Default::default()
            }],
            owner,
            link: link.map(str::to_owned),
        }
    }

    #[test]
    fn a_jam_keeps_its_link_and_says_how_it_ended() {
        let (jams, seen) = (Jams::default(), Arc::new(Seen::default()));
        *jams.watcher.lock().unwrap() = Some(seen.clone());
        jams.joined(true);
        jams.hear(Event::Jam(Some(jam(true, Some("link")))));
        jams.hear(Event::Jam(Some(jam(false, None))));
        let known = jams.state().shown.jam.clone().unwrap();
        assert_eq!((known.owner, known.link.as_deref()), (true, Some("link")));
        assert_eq!(jams.name_of("ada").as_deref(), Some("Ada"));
        assert_eq!(jams.name_of("bob"), None);
        jams.state().leaving = true;
        jams.hear(Event::Jam(None));
        // one that ends by itself is no news of the listener's doing
        jams.hear(Event::Jam(Some(jam(false, None))));
        jams.hear(Event::Jam(None));
        jams.hear(Event::Invite(None));
        assert_eq!(
            *seen.0.lock().unwrap(),
            [JamNotice::Ended, JamNotice::Unreadable]
        );
    }

    #[test]
    fn a_link_that_opened_the_app_waits_for_the_connection() {
        let jams = Jams::default();
        jams.state().asked = Some("link".into());
        assert_eq!(jams.joined(false), None);
        assert_eq!(jams.joined(true).as_deref(), Some("link"));
        assert_eq!(jams.joined(true), None);
    }
}
