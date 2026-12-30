use super::*;
use crate::feed::{Alert, TimeRange, TranslatedString, translated_string::Translation};

#[test]
fn mta_translation_language_and_format_are_shared_across_sections() {
    let alert = Alert {
        header_text: Some(TranslatedString {
            translation: vec![
                Translation {
                    text: "plain".into(),
                    language: None,
                },
                Translation {
                    text: "<b>header</b>".into(),
                    language: Some("en-html".into()),
                },
            ],
        }),
        description_text: Some(TranslatedString {
            translation: vec![Translation {
                text: "<p>description</p>".into(),
                language: Some("es-html".into()),
            }],
        }),
        ..Default::default()
    };
    let translations = mta_translations(&alert);
    assert_eq!(translations.len(), 3);
    let expected = [
        (AlertSection::Header, AlertFormat::Plain, "en", "plain"),
        (
            AlertSection::Header,
            AlertFormat::Html,
            "en",
            "<b>header</b>",
        ),
        (
            AlertSection::Description,
            AlertFormat::Html,
            "es",
            "<p>description</p>",
        ),
    ];
    for (translation, (section, format, language, text)) in translations.iter().zip(expected) {
        assert_eq!(translation.section, section);
        assert_eq!(translation.format, format);
        assert_eq!(translation.language, language);
        assert_eq!(translation.text, text);
    }
}

#[test]
fn empty_gtfs_active_period_yields_no_declared_windows() {
    let alert = Alert {
        active_period: vec![],
        ..Default::default()
    };
    assert!(active_periods(&alert).is_empty());
}

#[test]
fn periods_require_a_valid_start_and_preserve_open_ends() {
    let alert = Alert {
        active_period: vec![
            TimeRange {
                start: None,
                end: Some(200),
            },
            TimeRange {
                start: Some(i64::MAX as u64),
                end: None,
            },
            TimeRange {
                start: Some(100),
                end: None,
            },
            TimeRange {
                start: Some(200),
                end: Some(300),
            },
        ],
        ..Default::default()
    };
    let periods = active_periods(&alert);
    assert_eq!(periods.len(), 2);
    assert_eq!(periods[0].start_time.as_second(), 100);
    assert!(periods[0].end_time.is_none());
    assert_eq!(periods[1].start_time.as_second(), 200);
    assert_eq!(periods[1].end_time.unwrap().as_second(), 300);
}

#[test]
fn invalid_or_inverted_ends_reject_the_period_instead_of_opening_forever() {
    let alert = Alert {
        active_period: vec![
            TimeRange {
                start: Some(100),
                end: Some(u64::MAX),
            },
            TimeRange {
                start: Some(100),
                end: Some(i64::MAX as u64),
            },
            TimeRange {
                start: Some(300),
                end: Some(200),
            },
            TimeRange {
                start: Some(u64::MAX),
                end: None,
            },
        ],
        ..Default::default()
    };
    assert!(active_periods(&alert).is_empty());
}
