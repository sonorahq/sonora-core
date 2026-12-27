//! Which releases are one album put out more than once. Few services say so, so the names tell:
//! a deluxe edition, a remaster or a concert keeps the name of the album and adds to it, mostly in
//! brackets. One release of each album stands for all of them, the plainest studio one there is.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use crate::{Album, ItemId, ReleaseType};

/// What Apple Music adds to the name of a release to say its kind.
const KINDS: [&str; 2] = [" - Single", " - EP"];
/// The words that make an addition to a name a version of the release, and how far each takes it
/// from the plain album.
const WORDS: &[(&str, Grade)] = &[
    ("explicit", Grade::Explicit),
    ("uncensored", Grade::Explicit),
    ("remaster", Grade::Remaster),
    ("remastered", Grade::Remaster),
    ("reissue", Grade::Remaster),
    ("mono", Grade::Remaster),
    ("stereo", Grade::Remaster),
    ("リマスター", Grade::Remaster),
    ("clean", Grade::Clean),
    ("censored", Grade::Clean),
    ("edited", Grade::Clean),
    ("anniversary", Grade::Extended),
    ("bonus", Grade::Extended),
    ("box", Grade::Extended),
    ("collector", Grade::Extended),
    ("collectors", Grade::Extended),
    ("deluxe", Grade::Extended),
    ("exclusive", Grade::Extended),
    ("expanded", Grade::Extended),
    ("extended", Grade::Extended),
    ("デラックス", Grade::Extended),
    ("acapella", Grade::Recording),
    ("acoustic", Grade::Recording),
    ("commentary", Grade::Recording),
    ("demo", Grade::Recording),
    ("demos", Grade::Recording),
    ("instrumental", Grade::Recording),
    ("instrumentals", Grade::Recording),
    ("karaoke", Grade::Recording),
    ("live", Grade::Recording),
    ("mix", Grade::Recording),
    ("mixes", Grade::Recording),
    ("orchestral", Grade::Recording),
    ("remix", Grade::Recording),
    ("remixed", Grade::Recording),
    ("remixes", Grade::Recording),
    ("slowed", Grade::Recording),
    ("sped", Grade::Recording),
    ("unplugged", Grade::Recording),
];
/// Words that only say a version follows. They count where none of [`WORDS`] tells more.
const LOOSE: &[(&str, Grade)] = &[
    ("edition", Grade::Extended),
    ("edición", Grade::Extended),
    ("édition", Grade::Extended),
    ("version", Grade::Recording),
    ("versión", Grade::Recording),
];
/// Additions some services put after a name without brackets or a dash.
const TAILS: &[&str] = &[
    "deluxe edition",
    "deluxe version",
    "deluxe",
    "expanded edition",
    "special edition",
    "anniversary edition",
];

/// The fewest letters an album name needs for a longer one to be taken as an edition of it.
const SHORTEST: usize = 6;

/// How far a release is from the plain studio album, nearest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Grade {
    Plain,
    Explicit,
    Remaster,
    Clean,
    Extended,
    Recording,
}

/// A release name read apart: what names the album, folded for comparison, and what the rest of
/// it makes of the release.
#[derive(Debug, PartialEq, Eq)]
struct Named {
    base: String,
    grade: Grade,
}

/// The releases that are another version of one that stands for them in a listing.
pub fn repeats(releases: &[Album]) -> HashSet<ItemId> {
    groups(releases)
        .into_iter()
        .flat_map(|group| group.into_iter().skip(1))
        .map(|seat| releases[seat].id.clone())
        .collect()
}

/// `releases` with every album shown once, in the order they came in.
pub fn distinct(mut releases: Vec<Album>) -> Vec<Album> {
    let repeats = repeats(&releases);
    releases.retain(|album| !repeats.contains(&album.id));
    releases
}

/// The other versions of the release `id` among `releases`, plainest first. Empty when the
/// listing does not hold it.
pub fn versions(releases: &[Album], id: &ItemId) -> Vec<Album> {
    groups(releases)
        .into_iter()
        .find(|group| group.iter().any(|&seat| releases[seat].id == *id))
        .into_iter()
        .flatten()
        .map(|seat| &releases[seat])
        .filter(|album| album.id != *id)
        .cloned()
        .collect()
}

/// The versions a service names itself of the album called `name`, together with the ones the names
/// tell, each once and plainest first. One the service knows under another name, such as
/// `emails i can't send fwd:`, counts as an extended edition.
pub fn merged(name: &str, own: Vec<Album>, named: Vec<Album>) -> Vec<Album> {
    let base = read(name).base;
    let mut seen = HashSet::new();
    let mut albums: Vec<_> = own
        .into_iter()
        .chain(named)
        .filter(|album| seen.insert(album.id.clone()))
        .collect();
    albums.sort_by_key(|album| {
        let named = read(&album.name);
        let grade = match named.base == base {
            true => named.grade,
            false => named.grade.max(Grade::Extended),
        };
        closeness(album, grade)
    });
    albums
}

/// A release name without what Apple Music adds to say the kind of the release.
pub fn without_kind(name: &str) -> &str {
    KINDS
        .iter()
        .find_map(|kind| name.strip_suffix(kind))
        .unwrap_or(name)
}

/// The seats of `releases`, grouped by album, with the release that stands for each album first
/// and the rest from the plainest on.
fn groups(releases: &[Album]) -> Vec<Vec<usize>> {
    let mut names: Vec<_> = releases.iter().map(|album| read(&album.name)).collect();
    join_editions(&mut names);
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut named: HashMap<(bool, &str), Vec<usize>> = HashMap::new();
    // The plain releases come first, since two of them may be different albums of one name, and
    // each version then goes to the one it is closest to.
    let plain = |seat: &usize| names[*seat].grade == Grade::Plain;
    let seats = 0..releases.len();
    let ordered = seats
        .clone()
        .filter(plain)
        .chain(seats.filter(|seat| !plain(seat)));
    for seat in ordered {
        let album = &releases[seat];
        let held = named
            .entry((
                album.release_type == ReleaseType::Single,
                names[seat].base.as_str(),
            ))
            .or_default();
        let home = held
            .iter()
            .copied()
            .filter(|&group| {
                let first = &releases[groups[group][0]];
                same_artist(album, first)
                    && match plain(&seat) {
                        true => same_album(album, first),
                        false => may_follow(album, first),
                    }
            })
            .min_by_key(|&group| year(album).abs_diff(year(&releases[groups[group][0]])));
        match home {
            Some(group) => groups[group].push(seat),
            None => {
                held.push(groups.len());
                groups.push(vec![seat]);
            }
        }
    }
    for group in &mut groups {
        group.sort_by_key(|&seat| (closeness(&releases[seat], names[seat].grade), seat));
    }
    groups
}

/// How close a release is to the plain studio album, least for the closest. Of two alike the
/// explicit one wins, then the one with fewer tracks.
fn closeness(album: &Album, grade: Grade) -> (Grade, Reverse<bool>, u32) {
    let tracks = match album.track_count {
        0 => u32::MAX,
        count => count,
    };
    (grade, Reverse(album.explicit), tracks)
}

/// Puts a name such as `For All The Dogs Scary Hours Edition` with the album of `names` it
/// starts with, since nothing but that album tells where the name ends and the addition begins.
fn join_editions(names: &mut [Named]) {
    let plain: HashSet<String> = names.iter().map(|named| named.base.clone()).collect();
    for named in names {
        if named.grade != Grade::Plain || !named.base.ends_with("edition") {
            continue;
        }
        let album = plain
            .iter()
            .filter(|base| base.len() < named.base.len() && named.base.starts_with(base.as_str()))
            .filter(|base| base.chars().count() >= SHORTEST)
            .max_by_key(|base| base.len());
        if let Some(album) = album {
            named.base = album.clone();
            named.grade = Grade::Extended;
        }
    }
}

/// Whether two releases of one plain name are one album. An artist can use a name twice, as
/// Weezer did, so they have to agree on the kind and on the year or the number of tracks. Where
/// a service gives no numbers, a clean and an explicit release of any year are still a pair.
fn same_album(left: &Album, right: &Album) -> bool {
    let (first, second) = (year(left), year(right));
    let same_tracks = match (left.track_count, right.track_count) {
        (0, _) | (_, 0) => left.explicit != right.explicit,
        (left, right) => left == right,
    };
    left.release_type == right.release_type
        && left.release_type != ReleaseType::Podcast
        && (first == second || first == 0 || second == 0 || same_tracks)
}

/// Whether `version` may be a version of `album` by its year. A remaster cannot come out before
/// the album, though services are sometimes a year off. A year nobody knows rules nothing out.
fn may_follow(version: &Album, album: &Album) -> bool {
    year(version) == 0 || year(version) + 1 >= year(album)
}

/// Whether two releases may be by one artist, which holds where either names none.
fn same_artist(left: &Album, right: &Album) -> bool {
    left.artist_refs.is_empty() || right.artist_refs.is_empty() || left.shares_artist(right)
}

fn year(album: &Album) -> u32 {
    match album.release_date {
        Some(date) => date.year(),
        None => album.year.unsigned_abs(),
    }
}

/// Reads `name` apart. An addition that is no version, as in `Weezer (Blue Album)`, stays in the
/// name, and so does a new recording an artist puts their name to, as in `1989 (Taylor's Version)`.
fn read(name: &str) -> Named {
    let name = without_kind(name.trim())
        .replace(['（', '［'], "(")
        .replace(['）', '］'], ")");
    let mut grade = Grade::Plain;
    let mut kept = String::new();
    let mut rest = name.as_str();
    while let Some(open) = rest.find(['(', '[']) {
        let Some(close) = closing(&rest[open..]) else {
            break;
        };
        let end = open + close;
        kept.push_str(&rest[..open]);
        match graded(&rest[open + 1..end]) {
            Some(found) => grade = grade.max(found),
            None => kept.push_str(&rest[open..=end]),
        }
        rest = &rest[end + 1..];
    }
    kept.push_str(rest);

    let mut base = kept.trim();
    if let Some((front, found)) = base
        .rsplit_once(" - ")
        .and_then(|(front, back)| Some((front, graded(back)?)))
    {
        base = front;
        grade = grade.max(found);
    }
    if let Some(front) = TAILS.iter().find_map(|tail| without_tail(base, tail)) {
        base = front;
        grade = grade.max(Grade::Extended);
    }
    let base = fold(base);
    match base.is_empty() {
        true => Named {
            base: fold(&name),
            grade: Grade::Plain,
        },
        false => Named { base, grade },
    }
}

/// Where the bracket `text` opens with is closed, counting the ones inside it.
fn closing(text: &str) -> Option<usize> {
    let mut depth = 0;
    text.char_indices().find_map(|(at, letter)| {
        match letter {
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            _ => {}
        }
        (depth == 0).then_some(at)
    })
}

/// What `addition` makes of a release, or `None` when it is no version of one.
fn graded(addition: &str) -> Option<Grade> {
    let addition = addition.to_lowercase().replace('’', "'");
    if addition.contains("'s version") {
        return None;
    }
    let words: Vec<_> = addition
        .split(|letter: char| !letter.is_alphanumeric())
        .collect();
    let most = |known: &[(&str, Grade)]| {
        known
            .iter()
            .filter(|(word, _)| words.contains(word))
            .map(|(_, grade)| *grade)
            .max()
    };
    // `Weezer (Red Album International Version)` is still an album of its own name
    let names_album = words.contains(&"album");
    most(WORDS).or_else(|| most(LOOSE).filter(|_| !names_album))
}

/// `name` without `tail` at its end, whatever its case, when a name is left in front of it.
fn without_tail<'a>(name: &'a str, tail: &str) -> Option<&'a str> {
    let at = name.len().checked_sub(tail.len())?;
    let (front, back) = name.split_at_checked(at)?;
    let bare = front.trim_end_matches([' ', ':', '-', ',']);
    (back.eq_ignore_ascii_case(tail) && bare.len() < front.len() && !bare.is_empty())
        .then_some(bare)
}

/// `text` in lowercase letters and digits. A name made of neither, such as `÷`, stays as it is.
fn fold(text: &str) -> String {
    let folded: String = text
        .chars()
        .filter(|letter| letter.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    match folded.is_empty() {
        true => text.trim().to_owned(),
        false => folded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn album(name: &str, year: i32, tracks: u32) -> Album {
        Album {
            id: ItemId::provider(format!("{name}/{year}/{tracks}")),
            name: name.into(),
            year,
            track_count: tracks,
            ..Album::default()
        }
    }

    fn shown(releases: Vec<Album>) -> Vec<String> {
        distinct(releases)
            .into_iter()
            .map(|album| album.name)
            .collect()
    }

    #[test]
    fn names_part_from_what_makes_them_a_version() {
        let cases = [
            ("Short n' Sweet", "shortnsweet", Grade::Plain),
            ("Short n’ Sweet (Deluxe)", "shortnsweet", Grade::Extended),
            ("Nevermind [2011 Remaster]", "nevermind", Grade::Remaster),
            (
                "Nevermind (Super Deluxe) [Explicit]",
                "nevermind",
                Grade::Extended,
            ),
            ("Abbey Road (2019 Mix)", "abbeyroad", Grade::Recording),
            ("Revolver [Mono]", "revolver", Grade::Remaster),
            ("Scorpion - Clean Version", "scorpion", Grade::Clean),
            ("Fearless: Deluxe Edition", "fearless", Grade::Extended),
            ("Issues (Live at Home)", "issues", Grade::Recording),
            ("Eclipse (Tour Edition)", "eclipse", Grade::Extended),
            (
                "1989 (Taylor’s Version) [Deluxe]",
                "1989taylorsversion",
                Grade::Extended,
            ),
            ("Weezer (Blue Album)", "weezerbluealbum", Grade::Plain),
            (
                "Barbie (Soundtrack) [Bonus Track Version]",
                "barbiesoundtrack",
                Grade::Extended,
            ),
            (
                "Weezer (Red Album International Version)",
                "weezerredalbuminternationalversion",
                Grade::Plain,
            ),
            ("Rotoscope - Single", "rotoscope", Grade::Plain),
            ("÷ (Deluxe)", "÷", Grade::Extended),
            ("Deluxe", "deluxe", Grade::Plain),
            ("(Live)", "live", Grade::Plain),
            ("Live Through This", "livethroughthis", Grade::Plain),
            ("Unclosed (Deluxe", "uncloseddeluxe", Grade::Plain),
        ];
        for (name, base, grade) in cases {
            assert_eq!(
                read(name),
                Named {
                    base: base.into(),
                    grade
                },
                "{name}"
            );
        }
    }

    #[test]
    fn the_plainest_studio_version_stands_for_the_album() {
        let clean = album("Sweet", 2024, 12);
        let explicit = Album {
            id: ItemId::provider("explicit"),
            explicit: true,
            ..clean.clone()
        };
        let releases = vec![
            album("Sweet (Deluxe)", 2025, 17),
            clean,
            explicit.clone(),
            album("Sweet (Live)", 2025, 9),
            album("Other", 2020, 10),
        ];
        let kept = distinct(releases.clone());
        assert_eq!(kept, [explicit.clone(), releases[4].clone()]);

        let versions = versions(&releases, &releases[0].id);
        let names: Vec<_> = versions.iter().map(|album| album.name.as_str()).collect();
        assert_eq!(names, ["Sweet", "Sweet", "Sweet (Live)"]);
        assert_eq!(versions[0], explicit);
    }

    #[test]
    fn without_a_plain_one_the_closest_to_it_stands_for_the_album() {
        let releases = vec![
            album("Hits (Live)", 2003, 12),
            album("Hits (Deluxe Edition)", 2002, 20),
            album("Hits (Remastered)", 2010, 12),
        ];
        assert_eq!(shown(releases.clone()), ["Hits (Remastered)"]);
        assert_eq!(shown(releases[..2].to_vec()), ["Hits (Deluxe Edition)"]);
    }

    #[test]
    fn albums_that_only_share_a_name_stay_apart() {
        let single = Album {
            release_type: ReleaseType::Single,
            ..album("Weezer", 1994, 1)
        };
        let releases = vec![
            album("Weezer", 2001, 10),
            album("Weezer", 1994, 11),
            album("Weezer (Deluxe Edition)", 1995, 24),
            single,
        ];
        assert_eq!(shown(releases.clone()), ["Weezer", "Weezer", "Weezer"]);
        assert_eq!(versions(&releases, &releases[0].id), []);
        assert_eq!(versions(&releases, &releases[1].id), [releases[2].clone()]);

        let later = vec![
            album("Weezer (2024 Remaster)", 2024, 10),
            album("Weezer", 2026, 10),
        ];
        assert_eq!(distinct(later.clone()), later);
    }

    #[test]
    fn an_edition_without_brackets_goes_to_the_album_its_name_starts_with() {
        let releases = vec![
            album("For All The Dogs Scary Hours Edition", 2023, 29),
            album("For All The Dogs", 2023, 23),
            album("First Edition", 1967, 10),
        ];
        assert_eq!(shown(releases), ["For All The Dogs", "First Edition"]);
    }

    #[test]
    fn what_a_service_names_itself_joins_the_named_ones_in_order() {
        let live = album("Sweet (Live)", 2025, 9);
        let plain = album("Sweet", 2024, 12);
        let forward = album("sweet fwd:", 2025, 11);
        let own = vec![forward.clone(), live.clone()];
        let merged = merged("Sweet (Deluxe)", own, vec![plain.clone(), live.clone()]);
        assert_eq!(merged, [plain, forward, live]);
    }
}
