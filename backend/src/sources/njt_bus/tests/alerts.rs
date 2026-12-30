use super::*;
use crate::feed::{TranslatedString, translated_string::Translation};

#[test]
fn alert_without_active_period_is_preserved_for_observed_presence() {
    let at: Timestamp = "2025-05-01T12:00:00Z".parse().unwrap();
    let alert = Alert {
        description_text: Some(TranslatedString {
            translation: vec![Translation {
                text: "Service detour".into(),
                language: Some("en".into()),
            }],
        }),
        ..Default::default()
    };
    let parsed = NjtBusAlerts
        .process_alert("njt-no-period".into(), alert, at)
        .expect("missing active_period must not drop NJT alert");
    assert_eq!(parsed.created_at, at);
    assert!(parsed.active_periods.is_empty());
}
