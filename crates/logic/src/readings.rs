//! Finds Japanese and Chinese text by how it is read in Latin letters, so a title is found by the
//! romaji or the pinyin typed for it.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use lyrics::romanize;

/// The most of a text that is read, in bytes. Titles and names fit, and the words kept for one
/// text grow with the square of its length.
const LONGEST: usize = 256;
/// How many texts keep their readings. Past it they are all dropped and read again as needed.
const MOST: usize = 32_768;
/// The first kana. Every kana and Han character comes at or after it, and Latin, Greek and
/// Cyrillic before it.
const FIRST_KANA: char = '\u{3041}';

/// The readings of every text a search compared, since reading one takes far longer than a
/// comparison and a search runs on every keystroke.
static READ: LazyLock<RwLock<HashMap<Box<str>, Spellings>>> = LazyLock::new(RwLock::default);

/// The readings of one text. Each holds the spelling from every word on to the end, with a space
/// before each, so a word start is found by searching for a space and the letters typed.
type Spellings = Arc<[String]>;

/// Latin text a listener typed, spelled the way readings are kept.
pub(crate) struct Typed(String);

impl Typed {
    /// `None` for text with no letters or with letters of another alphabet, which is compared as
    /// it is written.
    pub fn new(text: &str) -> Option<Self> {
        let mut letters = text.chars().filter(|letter| letter.is_alphabetic());
        let first = letters.next()?;
        (latin(first) && letters.all(latin)).then(|| Self(format!(" {}", spelled(text))))
    }
}

/// How a reading fits what was typed, the closest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Fit {
    Whole,
    Start,
    Word,
}

/// How closely a reading of `text` fits `typed`, which has to begin where a word does.
pub(crate) fn fit(text: &str, typed: &Typed) -> Option<Fit> {
    if !readable(text) {
        return None;
    }
    spellings(text)
        .iter()
        .filter_map(|spelling| match spelling.strip_prefix(&typed.0) {
            Some(rest) if rest.is_empty() || rest.starts_with(' ') => Some(Fit::Whole),
            Some(_) => Some(Fit::Start),
            None => spelling.contains(&typed.0).then_some(Fit::Word),
        })
        .min()
}

/// Whether `text` is read the way `query` is typed.
pub(crate) fn holds(text: &str, query: &str) -> bool {
    readable(text) && Typed::new(query).is_some_and(|typed| fit(text, &typed).is_some())
}

fn readable(text: &str) -> bool {
    !text.is_ascii() && text.chars().any(|letter| letter >= FIRST_KANA)
}

fn spellings(text: &str) -> Spellings {
    let kept = READ.read().unwrap_or_else(PoisonError::into_inner);
    if let Some(spellings) = kept.get(text) {
        return spellings.clone();
    }
    drop(kept);

    let spellings: Spellings = romanize::readings(&text[..text.floor_char_boundary(LONGEST)])
        .iter()
        .map(|reading| {
            let words: Vec<&str> = reading.split_whitespace().collect();
            (0..words.len())
                .map(|from| spelled(&words[from..].concat()))
                .filter(|spelling| !spelling.is_empty())
                .map(|spelling| format!(" {spelling}"))
                .collect()
        })
        .collect();
    let mut kept = READ.write().unwrap_or_else(PoisonError::into_inner);
    if kept.len() >= MOST {
        kept.clear();
    }
    kept.insert(text.into(), spellings.clone());
    spellings
}

/// The letters and digits of `text` in the one spelling both sides are compared in. Spaces,
/// accents and marks are gone, a long vowel is as short as listeners often type it, and "wo" is
/// the "o" it sounds like.
fn spelled(text: &str) -> String {
    let mut spelled = String::with_capacity(text.len());
    let letters = text
        .chars()
        .filter(|letter| latin(*letter))
        .filter_map(deunicode::deunicode_char)
        .flat_map(str::chars)
        .filter(char::is_ascii_alphanumeric)
        .map(|letter| letter.to_ascii_lowercase());
    for letter in letters {
        if letter == 'o' && spelled.ends_with('w') {
            spelled.pop();
        }
        let long = match letter {
            'a' | 'e' | 'i' | 'o' => spelled.ends_with(letter),
            'u' => spelled.ends_with(['o', 'u']),
            _ => false,
        };
        if !long {
            spelled.push(letter);
        }
    }
    spelled
}

/// Whether a character belongs to Latin text, accented letters included.
fn latin(letter: char) -> bool {
    matches!(letter, '\0'..='\u{24f}' | '\u{1e00}'..='\u{1eff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fits(text: &str, typed: &str) -> Option<Fit> {
        fit(text, &Typed::new(typed)?)
    }

    #[test]
    fn a_title_is_found_however_its_romaji_is_spaced() {
        for typed in ["yoru ni kakeru", "yorunikakeru", "Yoru Nikakeru"] {
            assert_eq!(fits("夜に駆ける", typed), Some(Fit::Whole), "{typed}");
        }
        assert_eq!(fits("夜に駆ける", "yor"), Some(Fit::Start));
        assert_eq!(fits("夜に駆ける", "kakeru"), Some(Fit::Word));
        assert_eq!(fits("夜に駆ける", "akeru"), None);
    }

    #[test]
    fn long_vowels_are_found_as_they_are_commonly_typed() {
        for typed in ["toukyou", "tokyo", "tōkyō", "tookyoo"] {
            assert_eq!(fits("東京", typed), Some(Fit::Whole), "{typed}");
        }
        for typed in ["teeze", "teze", "tēze"] {
            assert_eq!(
                fits("残酷な天使のテーゼ", typed),
                Some(Fit::Word),
                "{typed}"
            );
        }
    }

    #[test]
    fn han_characters_are_found_by_romaji_and_by_pinyin() {
        assert_eq!(fits("群青", "gunjou"), Some(Fit::Whole));
        assert_eq!(fits("群青", "qun qing"), Some(Fit::Whole));
    }

    #[test]
    fn only_latin_letters_are_read() {
        assert!(Typed::new("夜").is_none());
        assert!(Typed::new("мир").is_none());
        assert!(Typed::new("2024").is_none());
        assert_eq!(fits("Дорога", "doroga"), None);
    }
}
