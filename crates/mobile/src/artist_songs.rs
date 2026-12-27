//! The page that lists every song of an artist, or the listener's favorites among them.

use music::{ItemId, Track};

use crate::arrange::{self, Arrangement, Likes, SongContext};
use crate::library::{ListState, SongList};
use crate::{CoreError, Sonora};

/// The listener's favorites that name the artist `id`.
fn favorites<'a>(liked: &'a [Track], id: &'a str) -> impl Iterator<Item = &'a Track> {
    liked.iter().filter(move |track| {
        let mut artists = track.artist_refs.iter();
        artists.any(|artist| artist.id.as_ref().map(ItemId::as_str) == Some(id))
    })
}

#[uniffi::export]
impl Sonora {
    /// The songs of an artist as far as they are read, sorted and filtered: the popular ones, and
    /// all of them once `finish_artist_songs` is through. The listener's favorites by the artist are
    /// among them from the start, so a list narrowed down to those is whole at once. `loading` in
    /// the answer says whether there may be more.
    pub async fn artist_songs(
        &self,
        provider: String,
        id: String,
        wanted: Arrangement,
    ) -> Result<SongList, CoreError> {
        let (accounts, library) = (self.accounts.clone(), self.pages.library.clone());
        let opened = self.pages.opened.clone();
        self.run(async move {
            let signed = accounts.arrived(&provider).await?;
            let catalog = opened.catalog(&provider, &signed);
            let known = match catalog.pages.peek_artist_songs(&id) {
                Some(known) => known,
                None => {
                    let artist = catalog.pages.artist(&id).await?;
                    (music::artist_songs(artist.top_tracks.clone(), &id), false)
                }
            };
            let liked = library
                .likes(&provider, Some(&signed), false)
                .await
                .inspect_err(|error| log::warn!("artist: no favorites: {error:#}"))
                .unwrap_or_default();
            let arranged = tokio::task::spawn_blocking(move || {
                let (songs, whole) = known;
                let songs = music::with_favorites(songs, favorites(&liked, &id));
                let likes: Likes<_> = favorites(&liked, &id)
                    .filter_map(|track| Some((track.id.clone()?, track.added_at)))
                    .collect();
                let context = SongContext {
                    arrival: None,
                    likes: Some(&likes),
                };
                let state = ListState {
                    total: songs.len() as u32,
                    loading: !whole,
                    catalog: false,
                    choices: arrange::song_choices(&songs, &context),
                };
                let rows: Vec<Track> = arrange::songs(&songs, &wanted, &context)
                    .into_iter()
                    .map(|row| songs[row].clone())
                    .collect();
                SongList {
                    headings: arrange::song_headings(&rows, &wanted),
                    rows: accounts.copier(&provider).tracks(&rows),
                    state,
                }
            });
            Ok(arranged.await?)
        })
        .await
    }

    /// Reads every song of an artist, which `artist_songs` then has at hand for a while. Some
    /// services take a request for each album.
    pub async fn finish_artist_songs(&self, provider: String, id: String) -> Result<(), CoreError> {
        let (accounts, opened) = (self.accounts.clone(), self.pages.opened.clone());
        self.run(async move {
            let signed = accounts.arrived(&provider).await?;
            let catalog = opened.catalog(&provider, &signed);
            catalog.pages.artist_songs(&id).await.map(drop)
        })
        .await
    }
}
