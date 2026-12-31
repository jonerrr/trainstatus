use super::normalize_subway_direction;

#[test]
fn normalizes_subway_directions_to_north_south() {
    assert_eq!(normalize_subway_direction("NORTH"), Some(1));
    assert_eq!(normalize_subway_direction("EAST"), Some(1));
    assert_eq!(normalize_subway_direction("SOUTH"), Some(3));
    assert_eq!(normalize_subway_direction("WEST"), Some(3));
    assert_eq!(normalize_subway_direction("UP"), None);
}

#[test]
fn helium_origin_remains_wall_time_on_dst_transition_dates() {
    for (observed, expected) in [
        ("2026-03-08T05:30:00Z", "2026-03-08T05:30:00Z"),
        ("2026-11-01T04:30:00Z", "2026-11-01T04:30:00Z"),
    ] {
        let at = observed.parse().unwrap();
        assert_eq!(
            super::parse_created_at_from_trip_id("1W 0030 WHL/DIT", at),
            Some(expected.parse().unwrap()),
        );
    }
}

#[test]
fn parse_created_at_handles_dst_spring_forward_gap_without_early_abort() {
    // 2026-03-08 02:30 ET does not exist (clocks jump 02:00 -> 03:00).
    // At 2026-03-08T08:00:00Z (04:00 EDT), yesterday's 02:30 EST (2026-03-07T07:30:00Z)
    // is 24.5h ago (outside window), while tomorrow's 02:30 EDT (2026-03-09T06:30:00Z)
    // is 22.5h away. At 2026-03-08T06:30:00Z (01:30 EST), yesterday is 23h ago.
    // Specifically test that 02:30 on 2026-03-08 does not abort evaluating tomorrow when
    // now = 2026-03-09T01:00:00Z (21:00 EDT on Mar 8 -> Mar 9 02:30 EDT is 5.5h ahead!).
    let now: jiff::Timestamp = "2026-03-09T01:00:00Z".parse().unwrap();
    let expected: jiff::Timestamp = "2026-03-09T06:30:00Z".parse().unwrap();
    assert_eq!(
        super::parse_created_at_from_trip_id("1W 0230 WHL/DIT", now),
        Some(expected),
    );
}

#[test]
fn parse_created_at_resolves_origin_in_dst_spring_forward_gap() {
    // 2026-03-08 02:30 ET falls in the spring-forward gap (02:00 EST -> 03:00 EDT).
    // Resolving with the pre-transition EST (-05:00) offset yields 07:30Z.
    let now: jiff::Timestamp = "2026-03-08T08:00:00Z".parse().unwrap();
    let expected: jiff::Timestamp = "2026-03-08T07:30:00Z".parse().unwrap();
    assert_eq!(
        super::parse_created_at_from_trip_id("1W 0230 WHL/DIT", now),
        Some(expected),
    );
}
