use super::*;

#[test]
fn a_description_comes_apart_into_what_can_be_pressed() {
    let text = " Drop at 1:23, buy at https://example.com/a. 9:59 \n";
    let parts = described(text, Duration::from_secs(200));
    let joined: String = parts
        .iter()
        .map(|part| match part {
            DescriptionPart::Text { text }
            | DescriptionPart::Link { text, .. }
            | DescriptionPart::Moment { text, .. } => text.as_str(),
        })
        .collect();
    assert_eq!(joined, text.trim());
    assert_eq!(
        parts[1],
        DescriptionPart::Moment {
            text: "1:23".into(),
            at_ms: 83_000
        }
    );
    assert_eq!(
        parts[3],
        DescriptionPart::Link {
            text: "https://example.com/a".into(),
            url: "https://example.com/a".into()
        }
    );
    assert!(described("  ", Duration::ZERO).is_empty());
}
