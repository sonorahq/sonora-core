//! The order of an artist's releases while the provider still hands them out a page at a time.

use std::collections::HashSet;

use music::{Album, ReleaseDate};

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

#[cfg(test)]
mod tests {
    use super::*;
    use music::ItemId;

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
}
