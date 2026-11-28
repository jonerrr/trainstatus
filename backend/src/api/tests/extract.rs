use super::TimeQuery;
use chrono::{DateTime, Utc};

#[test]
fn historical_time_requires_representable_visit_and_anchor_windows() {
    for at in [
        DateTime::<Utc>::MAX_UTC.timestamp(),
        DateTime::<Utc>::MIN_UTC.timestamp(),
    ] {
        assert!(serde_json::from_value::<TimeQuery>(serde_json::json!({ "at": at })).is_err());
    }
    let at = 1_794_518_580_i64;
    let parsed: TimeQuery = serde_json::from_value(serde_json::json!({ "at": at })).unwrap();
    assert_eq!(parsed.at.unwrap().timestamp(), at);
}
