//! The playlists and artists whose pages were opened last, as far as they are read. A long
//! playlist comes a page at a time, and so do the releases of an artist on some services.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, Result};
use logic::discography::Reach;
use music::features::PlaylistArrival;
use music::{Album, Arrival, Playlist, PlaylistDetail, Track};

use crate::arrange::{self, Arrangement, SongContext};
use crate::borrowed;
use crate::catalogue::kept;
use crate::downloads::Downloads;
use crate::library::{ListState, SongList};
use crate::models::Album as AlbumCard;
use crate::session::{Accounts, Signed};
use crate::{CoreError, Sonora};

/// How many opened pages of each kind are held.
const HELD: usize = 12;

/// Up to `HELD` things by account and id, the one used last at the back.
struct Recent<T>(Mutex<VecDeque<(String, String, T)>>);

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T> Recent<T> {
    fn held(&self) -> MutexGuard<'_, VecDeque<(String, String, T)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self, slug: &str, id: &str) -> Option<T> {
        let mut held = self.held();
        let at = held
            .iter()
            .position(|(owner, own, _)| owner == slug && own == id)?;
        held.remove(at).map(|(_, _, kept)| kept)
    }

    fn put(&self, slug: &str, id: &str, kept: T) {
        self.take(slug, id);
        let mut held = self.held();
        held.push_back((slug.to_owned(), id.to_owned(), kept));
        while held.len() > HELD {
            held.pop_front();
        }
    }

    fn forget(&self, slug: &str) {
        self.held().retain(|(owner, _, _)| owner != slug);
    }
}

impl<T: Clone> Recent<T> {
    fn get(&self, slug: &str, id: &str) -> Option<T> {
        self.held()
            .iter()
            .find(|(owner, own, _)| owner == slug && own == id)
            .map(|(_, _, kept)| kept.clone())
    }
}

#[derive(Default)]
pub(crate) struct Opened {
    playlists: Recent<Arc<PlaylistDetail>>,
    releases: Recent<Releases>,
}

/// An artist's releases where the service hands out a part of them a page at a time.
struct Releases {
    /// The ones read so far, newest first.
    held: Vec<Album>,
    reach: Reach,
    /// The ones an artist's page has not read yet.
    pages: music::Pages<Album>,
}

impl Opened {
    pub fn forget(&self, slug: &str) {
        self.playlists.forget(slug);
        self.releases.forget(slug);
    }

    /// Drops a playlist, whose next look reads it anew.
    pub fn forget_playlist(&self, slug: &str, id: &str) {
        self.playlists.take(slug, id);
    }

    /// Changes what is held of a playlist's own description.
    pub fn amend(&self, slug: &str, id: &str, amend: impl FnOnce(&mut Playlist)) {
        if let Some(mut detail) = self.playlists.get(slug, id) {
            amend(&mut Arc::make_mut(&mut detail).playlist);
            self.playlists.put(slug, id, detail);
        }
    }

    /// Changes the songs held of a playlist and answers how many there are now. One that is not
    /// read to its end is dropped, since the place its next page starts at has moved.
    pub fn amend_songs(
        &self,
        slug: &str,
        id: &str,
        amend: impl FnOnce(&mut Vec<Track>),
    ) -> Option<usize> {
        let mut detail = self
            .playlists
            .take(slug, id)
            .filter(|detail| detail.continuation.is_none())?;
        let held = Arc::make_mut(&mut detail);
        amend(&mut held.tracks);
        let count = held.tracks.len();
        held.playlist.track_count = count as u32;
        self.playlists.put(slug, id, detail);
        Some(count)
    }

    /// Holds a playlist as far as it is read. The accounts know whether that is all of it, since
    /// playing one of which a part is missing reads the rest.
    fn hold(
        &self,
        accounts: &Accounts,
        slug: &str,
        id: &str,
        detail: PlaylistDetail,
    ) -> Arc<PlaylistDetail> {
        accounts.set_partial(slug, id, detail.continuation.is_some());
        let detail = Arc::new(detail);
        self.playlists.put(slug, id, detail.clone());
        detail
    }

    /// Holds the downloaded copy of a playlist, which is all of it.
    pub fn downloaded(
        &self,
        accounts: &Accounts,
        downloads: &Downloads,
        slug: &str,
        id: &str,
    ) -> Option<Arc<PlaylistDetail>> {
        Some(self.hold(accounts, slug, id, downloads.playlist(slug, id)?))
    }

    /// What is held of a playlist, however much that is.
    fn held(&self, slug: &str, id: &str) -> Option<Arc<PlaylistDetail>> {
        self.playlists.get(slug, id)
    }

    /// Reads the head of a playlist anew and holds it.
    pub async fn playlist(
        &self,
        accounts: &Accounts,
        slug: &str,
        signed: &Signed,
        id: &str,
    ) -> Result<Arc<PlaylistDetail>> {
        let mut detail = signed.api.playlist(id).await?;
        if detail.playlist.cover.is_none() {
            let song = detail
                .tracks
                .iter()
                .find_map(|track| track.cover.as_deref());
            detail.playlist.cover =
                song.map(|cover| borrowed::large(&*signed.api, cover.to_owned()));
        }
        Ok(self.hold(accounts, slug, id, detail))
    }

    pub async fn known(
        &self,
        accounts: &Accounts,
        slug: &str,
        signed: &Signed,
        id: &str,
    ) -> Result<Arc<PlaylistDetail>> {
        match self.playlists.get(slug, id) {
            Some(detail) => Ok(detail),
            None => self.playlist(accounts, slug, signed, id).await,
        }
    }

    /// Reads a playlist to its end from wherever the last read stopped. Every page is held as it
    /// lands, so a read that fails goes on from there the next time. A playlist that is changed
    /// meanwhile is read on from what is held of it then.
    pub async fn finish(
        &self,
        accounts: &Accounts,
        slug: &str,
        signed: &Signed,
        id: &str,
    ) -> Result<Arc<PlaylistDetail>> {
        let mut detail = self.known(accounts, slug, signed, id).await?;
        while let Some(next) = detail.continuation.clone() {
            let (tracks, after) = signed.api.playlist_continuation(&next).await?;
            if !self
                .playlists
                .get(slug, id)
                .is_some_and(|held| Arc::ptr_eq(&held, &detail))
            {
                detail = self.known(accounts, slug, signed, id).await?;
                continue;
            }
            let mut grown = PlaylistDetail::clone(&detail);
            grown.tracks.extend(tracks);
            // A page that points at itself would be read for ever.
            grown.continuation = after.filter(|after| *after != next);
            grown.playlist.track_count = grown.playlist.track_count.max(grown.tracks.len() as u32);
            detail = self.hold(accounts, slug, id, grown);
        }
        Ok(detail)
    }
}

/// An artist's releases with one more page of them read.
#[derive(Clone, Debug, Default, PartialEq, uniffi::Record)]
pub struct ReleasePage {
    /// Every release read so far, newest first. Empty where the service
    /// hands out nothing by the page.
    pub albums: Vec<AlbumCard>,
    /// How many of them from the top no later page moves, which is what a list with singles in it
    /// shows while there may be more.
    pub settled: u32,
    /// Whether the service may have more of them.
    pub more: bool,
}

/// Which end of its playlists a service adds to, where their songs carry no dates.
pub(crate) fn arrival(signed: &Signed) -> Option<Arrival> {
    signed
        .features
        .get::<PlaylistArrival>()
        .map(|arrival| arrival.0)
}

/// The rows of a playlist in the order and with the filters chosen for it.
pub(crate) fn arranged(
    detail: &PlaylistDetail,
    arrival: Option<Arrival>,
    wanted: &Arrangement,
) -> (Vec<Track>, ListState) {
    // Only a playlist the listener fills by hand comes in the order its songs were added.
    let arrival = arrival.filter(|_| detail.playlist.takes_tracks());
    let context = SongContext {
        arrival,
        likes: None,
    };
    let rows = arrange::songs(&detail.tracks, wanted, &context);
    let state = ListState {
        total: detail.tracks.len() as u32,
        loading: detail.continuation.is_some(),
        catalog: false,
        choices: arrange::song_choices(&detail.tracks, &context),
    };
    (
        rows.into_iter()
            .map(|row| detail.tracks[row].clone())
            .collect(),
        state,
    )
}

#[uniffi::export]
impl Sonora {
    /// The songs of a playlist opened before, as far as they are read, sorted and filtered. Only the
    /// lists of the library have headings.
    pub async fn playlist_rows(
        &self,
        provider: String,
        id: String,
        wanted: Arrangement,
    ) -> Result<SongList, CoreError> {
        let (accounts, opened) = (self.accounts.clone(), self.pages.opened.clone());
        let downloads = self.downloads.clone();
        self.run(async move {
            let detail = match opened.held(&provider, &id) {
                Some(detail) => detail,
                None => {
                    let fresh = async {
                        opened
                            .playlist(
                                &accounts,
                                &provider,
                                &*accounts.arrived(&provider).await?,
                                &id,
                            )
                            .await
                    };
                    kept(&accounts, &provider, fresh, || {
                        opened.downloaded(&accounts, &downloads, &provider, &id)
                    })
                    .await?
                }
            };
            let arrival = match accounts.signed(&provider) {
                Ok(signed) => arrival(&signed),
                Err(_) => downloads.arrival(&provider, &id),
            };
            let (rows, state) =
                tokio::task::spawn_blocking(move || arranged(&detail, arrival, &wanted))
                    .await
                    .context("cut short")?;
            Ok(SongList {
                rows: accounts.copier(&provider).tracks(&rows),
                headings: Vec::new(),
                state,
            })
        })
        .await
    }

    /// Reads the rest of a long playlist and returns once its last song is in. One that failed on
    /// the way goes on from there when it is asked again.
    pub async fn finish_playlist(&self, provider: String, id: String) -> Result<(), CoreError> {
        let (accounts, opened) = (self.accounts.clone(), self.pages.opened.clone());
        let downloads = self.downloads.clone();
        self.run(async move {
            if opened
                .held(&provider, &id)
                .is_some_and(|detail| detail.continuation.is_none())
            {
                return Ok(());
            }
            let fresh = async {
                opened
                    .finish(
                        &accounts,
                        &provider,
                        &*accounts.arrived(&provider).await?,
                        &id,
                    )
                    .await
            };
            kept(&accounts, &provider, fresh, || {
                opened.downloaded(&accounts, &downloads, &provider, &id)
            })
            .await
            .map(drop)
        })
        .await
    }

    /// Reads the next releases of an artist whose service hands them out a page at a time in among
    /// the others. `first` starts from the top.
    pub async fn artist_releases(
        &self,
        provider: String,
        id: String,
        first: bool,
    ) -> Result<ReleasePage, CoreError> {
        let (accounts, opened) = (self.accounts.clone(), self.pages.opened.clone());
        let signed = accounts.arrived(&provider).await?;
        self.run(async move {
            let read = match first {
                true => match signed.api.artist_releases(&id).await? {
                    Some(pages) => {
                        let held = signed.api.artist_catalogue(&id, &[]).await?.albums;
                        Some(Releases {
                            held,
                            reach: Reach::default(),
                            pages,
                        })
                    }
                    None => None,
                },
                false => opened.releases.take(&provider, &id),
            };
            let Some(mut read) = read else {
                return Ok(ReleasePage::default());
            };
            let page = read.pages.recv().await.transpose()?;
            let more = page.is_some();
            if let Some(page) = page {
                read.reach.admit(&mut read.held, page.items);
            }
            let page = ReleasePage {
                albums: accounts.copier(&provider).albums(&read.held),
                settled: read.reach.settled(&read.held) as u32,
                more,
            };
            if more {
                opened.releases.put(&provider, &id, read);
            }
            Ok(page)
        })
        .await
    }
}
