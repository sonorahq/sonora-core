//! The pages that were opened last, as far as they are read, so one that is opened again is there
//! at once. A long playlist comes a page at a time, and so do the releases of an artist on some
//! services. A whole playlist is kept on the disk too, for the next launch.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, ensure};
use archive::catalog::CatalogSource;
use archive::playlist_pages::{self, PlaylistPages, Stamp};
use logic::discography::Reach;
use music::features::PlaylistArrival;
use music::{Album, Arrival, ItemId, Playlist, PlaylistDetail, Track};

use crate::arrange::{self, Arrangement, SongContext};
use crate::borrowed;
use crate::catalogue::kept;
use crate::covers::Covers;
use crate::downloads::Downloads;
use crate::library::{Covered as _, ListState, SongList};
use crate::models::{Album as AlbumCard, KeptPlaylist};
use crate::session::{Accounts, Signed};
use crate::{CoreError, Sonora};

/// How many opened pages of each kind are held.
const HELD: usize = 12;
/// How long something read stands in for reading it again. A phone can hold one session for days.
const FRESH: Duration = Duration::from_secs(60 * 60);
/// The longest playlist whose songs are handed over while the app waits.
const AT_ONCE: usize = 300;

/// Something a session read, which another session has no use for.
pub(crate) struct Read<T> {
    session: Weak<Signed>,
    at: SystemTime,
    pub value: T,
}

impl<T> Read<T> {
    pub fn new(signed: &Arc<Signed>, value: T) -> Self {
        Self {
            session: Arc::downgrade(signed),
            at: SystemTime::now(),
            value,
        }
    }

    /// Whether `signed` read it, and not too long ago. The clock on the wall counts, since the
    /// others stand still while a phone sleeps.
    pub fn stands(&self, signed: &Arc<Signed>) -> bool {
        self.session.as_ptr() == Arc::as_ptr(signed)
            && self.at.elapsed().is_ok_and(|age| age < FRESH)
    }
}

/// Up to `HELD` things by account and id, the one used last at the back.
pub(crate) struct Recent<T>(Mutex<VecDeque<(String, String, T)>>);

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T> Recent<T> {
    fn held(&self) -> MutexGuard<'_, VecDeque<(String, String, T)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn take(&self, slug: &str, id: &str) -> Option<T> {
        let mut held = self.held();
        let at = held
            .iter()
            .position(|(owner, own, _)| owner == slug && own == id)?;
        held.remove(at).map(|(_, _, kept)| kept)
    }

    pub fn put(&self, slug: &str, id: &str, kept: T) {
        self.take(slug, id);
        let mut held = self.held();
        held.push_back((slug.to_owned(), id.to_owned(), kept));
        while held.len() > HELD {
            held.pop_front();
        }
    }

    pub fn forget(&self, slug: &str) {
        self.held().retain(|(owner, _, _)| owner != slug);
    }

    /// What `look` finds in the thing kept under `id`.
    pub fn look<R>(&self, slug: &str, id: &str, look: impl FnOnce(&T) -> R) -> Option<R> {
        self.held()
            .iter()
            .find(|(owner, own, _)| owner == slug && own == id)
            .map(|(_, _, kept)| look(kept))
    }
}

impl<T: Clone> Recent<T> {
    fn get(&self, slug: &str, id: &str) -> Option<T> {
        self.look(slug, id, T::clone)
    }
}

impl<T> Recent<Arc<T>> {
    /// Puts `new` in the place of `old`, unless something else stands there by now.
    fn swap(&self, slug: &str, id: &str, old: &Arc<T>, new: Arc<T>) -> bool {
        let mut held = self.held();
        let place = held
            .iter_mut()
            .find(|(owner, own, _)| owner == slug && own == id);
        match place {
            Some((_, _, kept)) if Arc::ptr_eq(kept, old) => {
                *kept = new;
                true
            }
            _ => false,
        }
    }
}

pub(crate) struct Opened {
    playlists: Recent<Arc<PlaylistDetail>>,
    releases: Recent<Read<Releases>>,
    /// The albums and artists each account read, by its slug.
    catalogs: Mutex<HashMap<String, Read<Arc<CatalogSource>>>>,
    cache: storage::Cache,
    covers: Arc<Covers>,
}

/// An artist's releases where the service hands out a part of them a page at a time.
struct Releases {
    /// The ones read so far, newest first.
    held: Vec<Album>,
    reach: Reach,
    /// The ones an artist's page has not read yet.
    pages: music::Pages<Album>,
    /// Whether the service may have more of them.
    more: bool,
}

impl Releases {
    fn page(&self, accounts: &Accounts, slug: &str) -> ReleasePage {
        ReleasePage {
            albums: accounts.copier(slug).albums(&self.held),
            settled: self.reach.settled(&self.held) as u32,
            more: self.more,
        }
    }
}

impl Opened {
    pub fn new(cache: storage::Cache, covers: Arc<Covers>) -> Self {
        Self {
            playlists: Recent::default(),
            releases: Recent::default(),
            catalogs: Mutex::default(),
            cache,
            covers,
        }
    }

    /// Drops what is held of an account. What the disk has of it goes with its library.
    pub fn forget(&self, slug: &str) {
        self.playlists.forget(slug);
        self.releases.forget(slug);
        self.catalogs().remove(slug);
    }

    fn catalogs(&self) -> MutexGuard<'_, HashMap<String, Read<Arc<CatalogSource>>>> {
        self.catalogs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The albums and artists of `signed`, which reads each once and has it at hand from then on. It
    /// starts empty with every session and again after `FRESH`.
    pub fn catalog(&self, slug: &str, signed: &Arc<Signed>) -> Arc<CatalogSource> {
        let mut catalogs = self.catalogs();
        if let Some(read) = catalogs.get(slug)
            && read.stands(signed)
        {
            return read.value.clone();
        }
        let made = Arc::new(CatalogSource::new(signed.api.clone(), &signed.features));
        catalogs.insert(slug.to_owned(), Read::new(signed, made.clone()));
        made
    }

    /// The releases of an artist as far as `signed` read them by the page.
    pub fn releases(
        &self,
        accounts: &Accounts,
        slug: &str,
        signed: &Arc<Signed>,
        id: &str,
    ) -> Option<ReleasePage> {
        self.releases.look(slug, id, |read| {
            read.stands(signed).then(|| read.value.page(accounts, slug))
        })?
    }

    fn pages(&self, slug: &str) -> PlaylistPages {
        PlaylistPages::new(self.cache.clone(), slug)
    }

    /// Writes a playlist that is read to its end down for the next launch. Its songs missing is a
    /// mistake services make, and such a list is not kept.
    fn keep(&self, slug: &str, id: &str, detail: &Arc<PlaylistDetail>) {
        let empty = detail.tracks.is_empty() && detail.playlist.track_count > 0;
        if detail.continuation.is_some() || empty {
            return;
        }
        let (pages, covers) = (self.pages(slug), self.covers.clone());
        let (slug, id, at) = (slug.to_owned(), ItemId::provider(id), playlist_pages::now());
        let detail = detail.clone();
        tokio::task::spawn_blocking(move || {
            let mut bare = |cover: &str| Some(covers.bare(&slug, cover));
            let (mut playlist, mut tracks) = (detail.playlist.clone(), detail.tracks.clone());
            // It is looked for by the id its page was opened with.
            playlist.id = id;
            playlist.covers(&mut bare);
            tracks.iter_mut().for_each(|track| track.covers(&mut bare));
            pages.keep(Stamp::of(&playlist), &playlist, &tracks, at);
        });
    }

    /// Takes a playlist off the disk whose change nobody could follow there.
    fn discard(&self, slug: &str, id: &str) {
        let (pages, id) = (self.pages(slug), ItemId::provider(id));
        tokio::task::spawn_blocking(move || pages.remove(&id));
    }

    /// Holds the playlist the disk kept from its last whole read, unless it is held already, and
    /// says whether it is held now.
    pub async fn recall(&self, accounts: &Accounts, slug: &str, id: &str) -> Result<bool> {
        if self.held(slug, id).is_some() {
            return Ok(true);
        }
        let (pages, covers) = (self.pages(slug), self.covers.clone());
        let (owner, own) = (slug.to_owned(), ItemId::provider(id));
        let read = tokio::task::spawn_blocking(move || {
            let mut detail = pages.read(&own)?;
            let mut signed = |cover: &str| covers.signed(&owner, cover);
            detail.playlist.covers(&mut signed);
            detail
                .tracks
                .iter_mut()
                .for_each(|track| track.covers(&mut signed));
            Some(detail)
        });
        let read = read.await.context("cut short")?;
        // Its page may have been read while the disk was.
        if let Some(detail) = read
            && self.held(slug, id).is_none()
        {
            self.hold(accounts, slug, id, detail);
        }
        Ok(self.held(slug, id).is_some())
    }

    /// Reads a whole playlist anew behind the copy of it that is held, and puts it in the place of
    /// that. A playlist that was changed meanwhile stays as the change left it.
    pub async fn renew(
        &self,
        accounts: &Accounts,
        slug: &str,
        signed: &Signed,
        id: &str,
    ) -> Result<()> {
        let Some(before) = self.held(slug, id) else {
            return Ok(());
        };
        let mut detail = Self::head(signed, id).await?;
        while let Some(next) = detail.continuation.take() {
            let (tracks, after) = signed.api.playlist_continuation(&next).await?;
            detail.tracks.extend(tracks);
            // A page that points at itself would be read for ever.
            detail.continuation = after.filter(|after| *after != next);
        }
        ensure!(
            !detail.tracks.is_empty() || detail.playlist.track_count == 0,
            "the service listed no songs of a playlist that has some"
        );
        let count = detail.tracks.len() as u32;
        detail.playlist.track_count = detail.playlist.track_count.max(count);
        let detail = Arc::new(detail);
        if self.playlists.swap(slug, id, &before, detail.clone()) {
            accounts.set_partial(slug, id, false);
            self.keep(slug, id, &detail);
        }
        Ok(())
    }

    /// Drops a playlist, whose next look reads it anew.
    pub fn forget_playlist(&self, slug: &str, id: &str) {
        self.playlists.take(slug, id);
        self.discard(slug, id);
    }

    /// Changes what is held of a playlist's own description.
    pub fn amend(&self, slug: &str, id: &str, amend: impl FnOnce(&mut Playlist)) {
        let Some(mut detail) = self.playlists.get(slug, id) else {
            return self.discard(slug, id);
        };
        amend(&mut Arc::make_mut(&mut detail).playlist);
        self.keep(slug, id, &detail);
        self.playlists.put(slug, id, detail);
    }

    /// Changes the songs held of a playlist and answers how many there are now. One that is not
    /// read to its end is dropped, since the place its next page starts at has moved.
    pub fn amend_songs(
        &self,
        slug: &str,
        id: &str,
        amend: impl FnOnce(&mut Vec<Track>),
    ) -> Option<usize> {
        let whole = self
            .playlists
            .take(slug, id)
            .filter(|detail| detail.continuation.is_none());
        let Some(mut detail) = whole else {
            self.discard(slug, id);
            return None;
        };
        let held = Arc::make_mut(&mut detail);
        amend(&mut held.tracks);
        let count = held.tracks.len();
        held.playlist.track_count = count as u32;
        self.keep(slug, id, &detail);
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

    /// The first page of a playlist, with a cover of its songs where it has none.
    async fn head(signed: &Signed, id: &str) -> Result<PlaylistDetail> {
        let mut detail = signed.api.playlist(id).await?;
        if detail.playlist.cover.is_none() {
            let song = detail
                .tracks
                .iter()
                .find_map(|track| track.cover.as_deref());
            detail.playlist.cover =
                song.map(|cover| borrowed::large(&*signed.api, cover.to_owned()));
        }
        Ok(detail)
    }

    /// Reads the head of a playlist anew and holds it.
    pub async fn playlist(
        &self,
        accounts: &Accounts,
        slug: &str,
        signed: &Signed,
        id: &str,
    ) -> Result<Arc<PlaylistDetail>> {
        let detail = self.hold(accounts, slug, id, Self::head(signed, id).await?);
        self.keep(slug, id, &detail);
        Ok(detail)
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
            self.keep(slug, id, &detail);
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

impl Sonora {
    /// The rows of a playlist as the app takes them. It sorts, which takes a while for a long one.
    fn song_list(
        accounts: &Accounts,
        downloads: &Downloads,
        slug: &str,
        id: &str,
        detail: &PlaylistDetail,
        wanted: &Arrangement,
    ) -> SongList {
        let arrival = match accounts.signed(slug) {
            Ok(signed) => arrival(&signed),
            Err(_) => downloads.arrival(slug, id),
        };
        let (rows, state) = arranged(detail, arrival, wanted);
        SongList {
            rows: accounts.copier(slug).tracks(&rows),
            headings: Vec::new(),
            state,
        }
    }
}

#[uniffi::export]
impl Sonora {
    /// A playlist whose page was opened before, or nothing. It asks nobody, so a page can call it
    /// before it draws. `renew_playlist` brings it up to date behind that.
    pub fn kept_playlist(
        &self,
        provider: String,
        id: String,
        wanted: Arrangement,
    ) -> Option<KeptPlaylist> {
        let detail = self.pages.opened.held(&provider, &id)?;
        let (accounts, downloads) = (&self.accounts, &self.downloads);
        let songs = (detail.tracks.len() <= AT_ONCE)
            .then(|| Self::song_list(accounts, downloads, &provider, &id, &detail, &wanted));
        Some(KeptPlaylist {
            playlist: accounts.copier(&provider).playlist(&detail.playlist),
            songs,
        })
    }

    /// Looks for a playlist that no page has opened since the launch among those kept on the
    /// disk, and says whether `kept_playlist` has it now. Without a network the downloaded copy goes
    /// first.
    pub async fn recall_playlist(&self, provider: String, id: String) -> Result<bool, CoreError> {
        let (accounts, opened) = (self.accounts.clone(), self.pages.opened.clone());
        let (downloads, reachable) = (self.downloads.clone(), self.network.reachable());
        self.run(async move {
            let offline = !reachable && opened.held(&provider, &id).is_none();
            if offline
                && opened
                    .downloaded(&accounts, &downloads, &provider, &id)
                    .is_some()
            {
                return Ok(true);
            }
            opened.recall(&accounts, &provider, &id).await
        })
        .await
    }

    /// Reads a playlist its page already shows anew, to its last song. `playlist_rows` has the new
    /// rows once it returns, and the old ones when it fails.
    pub async fn renew_playlist(&self, provider: String, id: String) -> Result<(), CoreError> {
        let (accounts, opened) = (self.accounts.clone(), self.pages.opened.clone());
        self.run(async move {
            let signed = accounts.arrived(&provider).await?;
            opened.renew(&accounts, &provider, &signed, &id).await
        })
        .await
    }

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
            tokio::task::spawn_blocking(move || {
                Self::song_list(&accounts, &downloads, &provider, &id, &detail, &wanted)
            })
            .await
            .context("cut short")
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
    /// the others. `first` starts from the top, where the ones read a short while ago are at hand.
    pub async fn artist_releases(
        &self,
        provider: String,
        id: String,
        first: bool,
    ) -> Result<ReleasePage, CoreError> {
        let (accounts, opened) = (self.accounts.clone(), self.pages.opened.clone());
        let signed = accounts.arrived(&provider).await?;
        self.run(async move {
            if first && let Some(page) = opened.releases(&accounts, &provider, &signed, &id) {
                return Ok(page);
            }
            let read = match first {
                true => match signed.api.artist_releases(&id).await? {
                    Some(pages) => {
                        let catalog = opened.catalog(&provider, &signed);
                        let held = match catalog.peek_artist_catalogue(&id) {
                            Some(whole) => whole.albums.clone(),
                            None => signed.api.artist_catalogue(&id, &[]).await?.albums,
                        };
                        Some(Read::new(
                            &signed,
                            Releases {
                                held,
                                reach: Reach::default(),
                                pages,
                                more: true,
                            },
                        ))
                    }
                    None => None,
                },
                false => opened.releases.take(&provider, &id),
            };
            let Some(mut read) = read else {
                return Ok(ReleasePage::default());
            };
            let releases = &mut read.value;
            let page = releases.pages.recv().await.transpose()?;
            releases.more = page.is_some();
            if let Some(page) = page {
                releases.reach.admit(&mut releases.held, page.items);
            }
            let page = releases.page(&accounts, &provider);
            opened.releases.put(&provider, &id, read);
            Ok(page)
        })
        .await
    }
}
