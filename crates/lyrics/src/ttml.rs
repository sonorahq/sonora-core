use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use roxmltree::{Document, Node, NodeId};

use music::{Lyrics, LyricsLane, LyricsLine, LyricsWord, Voice};

const META: &str = "http://www.w3.org/ns/ttml#metadata";
const XML: &str = "http://www.w3.org/XML/1998/namespace";
/// The namespace lrc.red names the origin of a copied sheet in.
const ORIGIN: &str = "https://lrc.red/ns/src";
const BACKGROUND: &str = "x-bg";
/// How deep a sheet may nest its elements. Real ones stay under ten.
const DEEPEST: usize = 64;
/// The most attributes one element may have, and the most namespaces a sheet may declare. Real ones
/// have a handful. The parser compares every attribute with the others of its element and copies the
/// namespaces of a parent to each child that declares one, so both grow with the square of a sheet.
const MOST_MARKS: usize = 1_000;
const ASIDES: [&str; 2] = ["x-translation", "x-roman"];

pub struct Sheet {
    pub lyrics: Lyrics,
    pub writers: Vec<String>,
    /// The service lrc.red copied the sheet from, when the sheet names one.
    pub origin: Option<String>,
}

/// Reads a TTML sheet, and refuses one larger than [`LARGEST_SHEET`](crate::LARGEST_SHEET), nested
/// deeper than any song needs or marked up with more than [`MOST_MARKS`].
pub fn parse(xml: &str) -> Result<Sheet> {
    if xml.len() > crate::LARGEST_SHEET {
        bail!("the ttml is too large");
    }
    if !is_plainly_marked(xml) {
        bail!("the ttml has too many attributes");
    }
    let document = Document::parse(xml).context("cannot read the ttml")?;
    if !is_shallow(&document) {
        bail!("the ttml nests too deep");
    }
    let singers = singers(&document);
    let lead = lead(&document, &singers);
    let mut lines: Vec<LyricsLine> = paragraphs(&document)
        .filter_map(|paragraph| line(paragraph, lead, &singers))
        .collect();

    let timed = lines
        .iter()
        .any(|line| line.end.is_some() || line.words.is_some());
    let lyrics = match timed {
        true => {
            super::lrc::normalize(&mut lines);
            Lyrics::Synced {
                lines: lines.into(),
            }
        }
        false => crate::plain(
            lines
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    };

    Ok(Sheet {
        lyrics,
        writers: writers(&document),
        origin: document
            .root_element()
            .attribute((ORIGIN, "src"))
            .map(str::to_owned),
    })
}

/// Whether a sheet stays within [`MOST_MARKS`], told before it is parsed. No attribute may hold a `<`,
/// so what stands between two of them has every attribute of an element.
fn is_plainly_marked(xml: &str) -> bool {
    xml.matches("xmlns").count() <= MOST_MARKS
        && xml
            .split('<')
            .all(|element| element.matches('=').count() <= MOST_MARKS)
}

/// Whether no element sits deeper than [`DEEPEST`], since spans are read by recursion. Nodes come in
/// document order, so a parent's depth is known before its children ask for it.
fn is_shallow(document: &Document) -> bool {
    let mut depths: HashMap<NodeId, usize> = HashMap::new();
    document.descendants().all(|node| {
        let depth = node
            .parent()
            .and_then(|parent| depths.get(&parent.id()))
            .map_or(0, |above| above + 1);
        if node.has_children() {
            depths.insert(node.id(), depth);
        }
        depth <= DEEPEST
    })
}

fn paragraphs<'a>(document: &'a Document<'a>) -> impl Iterator<Item = Node<'a, 'a>> {
    document.descendants().filter(|node| named(*node, "p"))
}

fn writers(document: &Document) -> Vec<String> {
    document
        .descendants()
        .filter(|node| named(*node, "songwriter"))
        .filter_map(|node| node.text())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

fn singers<'a>(document: &'a Document<'a>) -> HashMap<&'a str, bool> {
    document
        .descendants()
        .filter(|node| named(*node, "agent"))
        .filter_map(|node| {
            let id = node.attribute((XML, "id"))?;
            Some((id, node.attribute("type") == Some("person")))
        })
        .collect()
}

fn lead<'a>(document: &'a Document<'a>, singers: &HashMap<&str, bool>) -> Option<&'a str> {
    paragraphs(document)
        .filter_map(|paragraph| paragraph.attribute((META, "agent")))
        .find(|agent| sings(singers, agent))
}

fn line(paragraph: Node, lead: Option<&str>, singers: &HashMap<&str, bool>) -> Option<LyricsLine> {
    let (mut words, secondary) = sung(paragraph);
    let text = match words.is_empty() {
        true => spoken(paragraph),
        false => joined(&mut words),
    };
    if text.is_empty() && secondary.is_empty() {
        return None;
    }

    let start = stamp(paragraph, "begin")
        .or_else(|| words.first().map(|word| word.start))
        .or_else(|| secondary.first().map(|lane| lane.start))
        .unwrap_or(Duration::ZERO);
    let end = stamp(paragraph, "end").or_else(|| words.last().map(|word| word.end));

    Some(LyricsLine {
        start,
        end: end.map(|end| end.max(start)),
        text,
        romanized: None,
        words: (!words.is_empty()).then_some(words),
        secondary,
        voice: voice(paragraph, lead, singers),
    })
}

fn voice(paragraph: Node, lead: Option<&str>, singers: &HashMap<&str, bool>) -> Voice {
    let Some(agent) = paragraph.attribute((META, "agent")) else {
        return Voice::Lead;
    };
    match sings(singers, agent) && Some(agent) != lead {
        true => Voice::Counter,
        false => Voice::Lead,
    }
}

fn sings(singers: &HashMap<&str, bool>, agent: &str) -> bool {
    singers.get(agent).copied().unwrap_or(false)
}

fn sung(parent: Node) -> (Vec<LyricsWord>, Vec<LyricsLane>) {
    let mut words: Vec<LyricsWord> = Vec::new();
    let mut lanes = Vec::new();
    for child in parent.children() {
        if child.is_text() {
            if let Some(word) = words.last_mut() {
                word.text.push_str(child.text().unwrap_or_default());
            }
            continue;
        }
        if !child.is_element() {
            continue;
        }
        match role(child) {
            Some(BACKGROUND) => lanes.extend(lane(child)),
            Some(role) if ASIDES.contains(&role) => {}
            _ if child.has_attribute("begin") => {
                let Some(word) = word(child) else { continue };
                match (word.text.trim().is_empty(), words.last_mut()) {
                    (false, _) => words.push(word),
                    (true, Some(previous)) => previous.text.push_str(&word.text),
                    (true, None) => {}
                }
            }
            _ => {
                let (inner, mut nested) = sung(child);
                words.extend(inner);
                lanes.append(&mut nested);
            }
        }
    }
    (words, lanes)
}

fn lane(span: Node) -> Option<LyricsLane> {
    let (mut words, _) = sung(span);
    let text = joined(&mut words);
    if text.is_empty() {
        return None;
    }
    Some(LyricsLane {
        start: stamp(span, "begin").or_else(|| words.first().map(|word| word.start))?,
        end: stamp(span, "end").or_else(|| words.last().map(|word| word.end)),
        text,
        romanized: None,
        words: Some(words),
    })
}

/// A timed span as one word. A span that holds only a space is still a word here, so the caller
/// can keep that space between the words around it.
fn word(span: Node) -> Option<LyricsWord> {
    let start = stamp(span, "begin")?;
    let end = stamp(span, "end").unwrap_or(start);
    let text: String = span
        .children()
        .filter(Node::is_text)
        .filter_map(|node| node.text())
        .collect();
    Some(LyricsWord {
        start,
        end: end.max(start),
        text,
    })
}

fn spoken(paragraph: Node) -> String {
    paragraph
        .descendants()
        .filter(Node::is_text)
        .filter(|node| !aside(*node))
        .filter_map(|node| node.text())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn aside(node: Node) -> bool {
    node.ancestors()
        .filter_map(role)
        .any(|role| role == BACKGROUND || ASIDES.contains(&role))
}

/// The text the words spell. The space before the first word and after the last is cut from the
/// words too, so each word is still found in the text it is part of.
fn joined(words: &mut [LyricsWord]) -> String {
    if let Some(first) = words.first_mut() {
        first.text = first.text.trim_start().to_owned();
    }
    if let Some(last) = words.last_mut() {
        let kept = last.text.trim_end().len();
        last.text.truncate(kept);
    }
    words.iter().map(|word| word.text.as_str()).collect()
}

fn role<'a>(node: Node<'a, 'a>) -> Option<&'a str> {
    node.attribute((META, "role"))
}

fn named(node: Node, name: &str) -> bool {
    node.is_element() && node.tag_name().name() == name
}

fn stamp(node: Node, name: &str) -> Option<Duration> {
    let stamp = node.attribute(name)?.trim().trim_end_matches('s');
    let mut seconds = 0f64;
    for part in stamp.split(':') {
        seconds = seconds * 60. + part.parse::<f64>().ok()?;
    }
    if !seconds.is_finite() {
        return None;
    }
    super::lrc::within_reach(seconds.max(0.))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spans are read by recursion, and a stack that runs out takes the app with it.
    #[test]
    fn a_sheet_nested_without_end_is_refused() {
        let deep = 100_000;
        let xml = format!(
            "<tt><body><p begin=\"1\" end=\"2\">{}la{}</p></body></tt>",
            "<span>".repeat(deep),
            "</span>".repeat(deep)
        );
        assert!(parse(&xml).is_err());
    }

    /// Each child that declares a namespace takes a copy of every one above it, which costs hundreds of
    /// megabytes at the size a sheet may have.
    #[test]
    fn a_sheet_of_nothing_but_marks_is_refused() {
        let many =
            |mark: &str| -> String { (0..20_000).map(|at| format!(" {mark}{at}=\"a\"")).collect() };
        for marks in [many("xmlns:n"), many("n")] {
            let xml = format!(
                "<tt{marks}><body>{}</body></tt>",
                "<p xmlns:own=\"a\"/>".repeat(100)
            );
            assert!(xml.len() < crate::LARGEST_SHEET);
            assert!(parse(&xml).is_err());
        }
    }

    #[test]
    fn a_copied_sheet_names_its_origin() {
        let sheet = |attributes: &str| {
            let xml = format!(
                r#"<tt xmlns="http://www.w3.org/ns/ttml" {attributes}><body>
                <p begin="0.150" end="0.750">la</p></body></tt>"#
            );
            parse(&xml).unwrap()
        };
        let copied = sheet(r#"xmlns:lrcsrc="https://lrc.red/ns/src" lrcsrc:src="kugou""#);
        assert_eq!(copied.origin.as_deref(), Some("kugou"));
        assert_eq!(sheet("").origin, None);
    }
}
