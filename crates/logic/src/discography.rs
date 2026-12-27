//! The order of an artist's releases while the provider still hands them out a page at a time.

use std::collections::{HashMap, HashSet};

use music::{Album, ItemId, ReleaseDate, ReleaseType, Track};

use crate::matching::{fold, markers};

/// How many months before an album a song of it may come out and still count as its advance single.
const LEAD: i64 = 18;
/// What Apple Music adds to the name of a release to say its kind.
const KINDS: [&str; 2] = [" - Single", " - EP"];

/// How far down an artist's releases the pages read so far have come.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reach(Option<ReleaseDate>);

impl Reach {
    /// Puts the next page of releases among the ones held, newest first, leaving out any held
    /// already.
    pub fn admit(&mut self, held: &mut Vec<Album>, page: Vec<Album>) {
        let last = page.iter().rev().find_map(|album| album.release_date);
        // a page that ends on a later date than the one before it takes nothing back
        self.0 = match (self.0, last) {
            (Some(reached), Some(last)) => Some(reached.min(last)),
            (reached, last) => reached.or(last),
        };
        let mut known: HashSet<_> = held.iter().map(|album| album.id.clone()).collect();
        held.extend(
            page.into_iter()
                .filter(|album| known.insert(album.id.clone())),
        );
        *held = music::newest_first(std::mem::take(held));
    }

    /// How many of `releases`, newest first, the pages still to come leave in place. A list that
    /// mixes the kinds shows only these until the last page is in, so nothing slides in above
    /// what the listener has scrolled to. That holds for a listing that runs newest first, and a
    /// release out of its turn still goes where its date puts it. All of them while no page is in
    /// yet.
    pub fn settled(self, releases: &[Album]) -> usize {
        match self.0 {
            Some(_) => releases.partition_point(|album| album.release_date >= self.0),
            None => releases.len(),
        }
    }
}

/// Which of an artist's releases only gave out songs of a later one ahead of it, as when an album
/// comes out song by song. No service says so, so the track lists of the later releases tell.
/// The caller loads whatever [`Advances::next`] names and hands it to [`Advances::read`] until
/// nothing more is asked for.
#[derive(Clone, Debug, Default)]
pub struct Advances {
    /// The folded song titles of every release read, empty for one that could not be read.
    songs: HashMap<ItemId, HashSet<String>>,
    found: HashSet<ItemId>,
}

impl Advances {
    /// Whether every song of the release `id` is known to be on a later release.
    pub fn holds(&self, id: &ItemId) -> bool {
        self.found.contains(id)
    }

    /// The release whose track list is needed next, newest first, or `None` once `releases` are
    /// settled. An album is asked for only while a release it may have taken in is still open,
    /// so a deluxe edition usually saves reading the plain one.
    pub fn next(&self, releases: &[Album]) -> Option<ItemId> {
        releases.iter().find_map(|host| {
            let mut open = releases
                .iter()
                .filter(|single| !self.holds(&single.id) && may_precede(single, host));
            let Some(songs) = self.songs.get(&host.id) else {
                return open.next().map(|_| host.id.clone());
            };
            open.find(|single| {
                songs.contains(&title(&single.name))
                    && single.track_count > 1
                    && !self.songs.contains_key(&single.id)
            })
            .map(|single| single.id.clone())
        })
    }

    /// Takes in the track list of the release `id`. Songs that are not out yet do not count. A
    /// release that could not be loaded is handed in without tracks, so it is not asked for again.
    pub fn read(&mut self, releases: &[Album], id: &ItemId, tracks: &[Track]) {
        let songs = tracks
            .iter()
            .filter(|track| track.id.is_some())
            .map(|track| title(&track.name))
            .filter(|title| !title.is_empty())
            .collect();
        self.songs.insert(id.clone(), songs);
        let found: Vec<_> = releases
            .iter()
            .filter(|single| {
                releases
                    .iter()
                    .any(|host| may_precede(single, host) && self.takes_in(host, single))
            })
            .map(|single| single.id.clone())
            .collect();
        self.found.extend(found);
    }

    /// Whether `host` has the song `single` is named after and every other song on it. One with a
    /// remix or a B-side of its own is not an advance single.
    fn takes_in(&self, host: &Album, single: &Album) -> bool {
        let Some(songs) = self.songs.get(&host.id) else {
            return false;
        };
        let whole = match self.songs.get(&single.id) {
            Some(own) => !own.is_empty() && own.is_subset(songs),
            None => single.track_count <= 1,
        };
        whole && songs.contains(&title(&single.name))
    }
}

/// Whether `single` may be an advance single of `host`, going by their kinds, sizes and dates. A
/// host whose name marks another recording, such as a concert, takes in nothing.
fn may_precede(single: &Album, host: &Album) -> bool {
    matches!(single.release_type, ReleaseType::Single | ReleaseType::Ep)
        && matches!(host.release_type, ReleaseType::Album | ReleaseType::Ep)
        && single.id != host.id
        && (host.track_count == 0 || host.track_count > single.track_count)
        && markers(&host.name).is_empty()
        && leads(single, host)
}

/// Whether `single` came out within [`LEAD`] of `host` and not after it. Where only the years are
/// known, the same year or the one before is close enough.
fn leads(single: &Album, host: &Album) -> bool {
    let month = |album: &Album| {
        let (year, month, _) = album.release_date?.parts();
        Some(i64::from(year) * 12 + i64::from(month?))
    };
    match (month(single), month(host)) {
        (Some(first), Some(last)) => {
            single.release_date <= host.release_date && last - first <= LEAD
        }
        _ => single.year > 0 && host.year > 0 && (0..=1).contains(&(host.year - single.year)),
    }
}

/// The name of a song or a release, folded for comparison. Whatever stands in brackets stays, so
/// a remix or a version with a guest is not taken for the song itself.
fn title(name: &str) -> String {
    let name = KINDS
        .iter()
        .find_map(|kind| name.strip_suffix(kind))
        .unwrap_or(name);
    fold(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use music::TrackId;

    fn dated(id: &str, date: &str) -> Album {
        Album {
            id: ItemId::provider(id),
            release_date: ReleaseDate::parse(date),
            ..Album::default()
        }
    }

    fn ids(releases: &[Album]) -> Vec<&str> {
        releases.iter().map(|album| album.id.as_str()).collect()
    }

    #[test]
    fn pages_mix_with_the_albums_and_hold_back_what_later_ones_may_precede() {
        let mut held = vec![
            dated("new album", "2025-03-01"),
            dated("old album", "2012"),
            dated("undated album", ""),
        ];
        let mut reach = Reach::default();
        assert_eq!(reach.settled(&held), 3);

        let page = vec![
            dated("single", "2026-01-09"),
            dated("new album", "2025-03-01"),
            dated("older single", "2022-05-20"),
        ];
        reach.admit(&mut held, page);
        assert_eq!(
            ids(&held),
            [
                "single",
                "new album",
                "older single",
                "old album",
                "undated album"
            ]
        );
        assert_eq!(reach.settled(&held), 3);

        reach.admit(&mut held, vec![dated("first single", "2010-02-01")]);
        assert_eq!(
            ids(&held)[3..],
            ["old album", "first single", "undated album"]
        );
        assert_eq!(reach.settled(&held), 5);
    }

    fn release(name: &str, kind: ReleaseType, tracks: u32, date: &str) -> Album {
        let release_date = ReleaseDate::parse(date);
        Album {
            name: name.into(),
            release_type: kind,
            track_count: tracks,
            year: release_date.map_or(0, |date| date.year() as i32),
            ..dated(&format!("{name} {date}"), date)
        }
    }

    /// Settles `releases` from the track lists by release name, and answers with the names of the
    /// advance singles and of what had to be read.
    fn settle<'a>(
        releases: &'a [Album],
        lists: &[(&str, &[&str])],
    ) -> (Vec<&'a str>, Vec<&'a str>) {
        let mut advances = Advances::default();
        let mut read = Vec::new();
        while let Some(id) = advances.next(releases) {
            let album = releases.iter().find(|album| album.id == id).unwrap();
            let songs = lists.iter().find(|(name, _)| *name == album.name);
            let tracks: Vec<_> = songs
                .into_iter()
                .flat_map(|(_, songs)| songs.iter())
                .map(|song| Track {
                    id: Some(TrackId::from(*song)),
                    name: (*song).into(),
                    ..Track::default()
                })
                .collect();
            advances.read(releases, &id, &tracks);
            read.push(album.name.as_str());
            assert!(read.len() <= releases.len());
        }
        let found = releases
            .iter()
            .filter(|album| advances.holds(&album.id))
            .map(|album| album.name.as_str())
            .collect();
        (found, read)
    }

    #[test]
    fn songs_given_out_ahead_of_an_album_are_its_advance_singles() {
        use ReleaseType::{Album, Ep, Single};
        let releases = [
            release("Mourning", Single, 1, "2026-09-08"),
            release("Tsunami Sea", Album, 11, "2025-03-07"),
            release("Crystal Roses - Single", Single, 1, "2025-03-04"),
            release("Perfect Soul", Single, 2, "2024-11-17"),
            release("Soft Spine", Single, 2, "2024-09-06"),
            release("The Fear of Fear", Ep, 6, "2023-11-03"),
            release("The Void", Single, 1, "2023-04-19"),
            release("Soft Spine", Single, 1, "2019-01-01"),
        ];
        let lists: [(&str, &[&str]); 4] = [
            (
                "Tsunami Sea",
                &["Crystal Roses", "Perfect Soul", "Soft Spine"],
            ),
            ("Perfect Soul", &["Perfect Soul", "Soft Spine"]),
            ("Soft Spine", &["Soft Spine", "Soft Spine (Remix)"]),
            ("The Fear of Fear", &["The Void", "Jaded"]),
        ];
        let (found, read) = settle(&releases, &lists);
        assert_eq!(
            found,
            ["Crystal Roses - Single", "Perfect Soul", "The Void"]
        );
        assert_eq!(
            read,
            [
                "Tsunami Sea",
                "Perfect Soul",
                "Soft Spine",
                "The Fear of Fear"
            ]
        );
    }

    #[test]
    fn a_deluxe_edition_spares_the_plain_one_and_a_failed_read_settles() {
        use ReleaseType::{Album, Single};
        let releases = [
            release("Sweet (Deluxe)", Album, 17, "2025-02-14"),
            release("Sweet", Album, 12, "2024-08-23"),
            release("Espresso", Single, 1, "2024-04-12"),
        ];
        let songs: &[&str] = &["Espresso"];
        let (found, read) = settle(&releases, &[("Sweet (Deluxe)", songs)]);
        assert_eq!((found, read), (vec!["Espresso"], vec!["Sweet (Deluxe)"]));

        let (found, read) = settle(&releases, &[]);
        assert_eq!((found, read), (vec![], vec!["Sweet (Deluxe)", "Sweet"]));
    }

    #[test]
    fn other_recordings_and_bare_years_are_told_apart() {
        use ReleaseType::{Album, Single};
        let songs: &[&str] = &["Song"];
        let live = [
            release("Live at Home", Album, 9, "2025-05-01"),
            release("Song", Single, 1, "2025-01-01"),
        ];
        assert!(settle(&live, &[("Live at Home", songs)]).1.is_empty());

        let years = [
            release("Record", Album, 9, "2025"),
            release("Song", Single, 0, "2024"),
            release("Song (Remix)", Single, 0, "2025"),
            release("Song", Single, 0, "2023"),
        ];
        let (found, _) = settle(&years, &[("Record", songs)]);
        assert_eq!(found, ["Song"]);
    }
}
