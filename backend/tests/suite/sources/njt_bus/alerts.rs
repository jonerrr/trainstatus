use crate::support::alerts::fixture_alert_where;
use backend::alerts::gtfs::GtfsAlertSource;
use backend::alerts::types::AlertFormat;
use backend::alerts::types::AlertSection;
use backend::source::Source;
use backend::sources::njt_bus::alerts::NjtBusAlerts;

#[test]
fn detour_alert_uses_period_identity_and_description_with_default_language() {
    let observed_at = jiff::Timestamp::from_second(1_800_000_000).unwrap();
    let (entity_id, input) = fixture_alert_where(Source::NjtBus, |alert| {
        alert.description_text.is_some()
            && !alert.active_period.is_empty()
            && !alert.informed_entity.is_empty()
    });
    let alert = NjtBusAlerts
        .process_alert(entity_id.clone(), input.clone(), observed_at)
        .unwrap();
    let translations = &alert.translations;
    let periods = &alert.active_periods;
    let entities = &alert.entities;
    assert!(!periods.is_empty());
    assert!(!entities.is_empty());
    assert_eq!(alert.original_id, entity_id.clone());
    assert_eq!(alert.recorded_at, observed_at);
    assert_eq!(
        NjtBusAlerts
            .process_alert(
                entity_id,
                input,
                observed_at + jiff::SignedDuration::from_mins(1)
            )
            .unwrap()
            .created_at,
        alert.created_at
    );
    assert_eq!(translations.len(), 1);
    assert_eq!(translations[0].section, AlertSection::Description);
    assert_eq!(translations[0].format, AlertFormat::Plain);
    assert_eq!(translations[0].language, "en");
    assert!(!translations[0].text.is_empty());
    assert!(
        entities
            .iter()
            .any(|e| e.route_id.is_some() || e.stop_id.is_some())
    );
}

#[test]
fn route_only_alert_is_skipped_and_undated_alert_uses_observed_presence() {
    let observed_at = jiff::Timestamp::from_second(1_800_000_000).unwrap();
    let (_, input) = fixture_alert_where(Source::NjtBus, |alert| {
        alert.description_text.is_some() && !alert.active_period.is_empty()
    });
    let mut route_only = input.clone();
    route_only.description_text = None;
    assert!(
        NjtBusAlerts
            .process_alert("route-only".into(), route_only, observed_at)
            .is_none()
    );
    let mut undated = input;
    undated.active_period.clear();
    let parsed = NjtBusAlerts
        .process_alert("undated".into(), undated, observed_at)
        .expect("undated NJT alert should use observed presence");
    assert_eq!(parsed.created_at, observed_at);
    assert!(parsed.active_periods.is_empty());
}
