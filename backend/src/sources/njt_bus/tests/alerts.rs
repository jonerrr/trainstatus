use super::*;
use crate::feed::{TimeRange, TranslatedString, translated_string::Translation};

#[test]
fn alerts_without_starts_keep_the_same_identity_across_polls() {
    let at: Timestamp = "2025-05-01T12:00:00Z".parse().unwrap();
    let mut alert = Alert {
        description_text: Some(TranslatedString {
            translation: vec![Translation {
                text: "Service detour".into(),
                language: Some("en".into()),
            }],
        }),
        ..Default::default()
    };
    for periods in [
        vec![],
        vec![TimeRange {
            start: None,
            end: Some(1_800_000_000),
        }],
    ] {
        alert.active_period = periods;
        let parse = |when| {
            NjtBusAlerts
                .process_alert("undated".into(), alert.clone(), when)
                .unwrap()
        };
        let first = parse(at);
        let later = parse(at + jiff::SignedDuration::from_mins(1));
        assert_eq!(first.created_at, None);
        assert_eq!(first.id, later.id);
        assert_ne!(first.recorded_at, later.recorded_at);
        assert_eq!(first.active_periods.len(), alert.active_period.len());
    }
}
