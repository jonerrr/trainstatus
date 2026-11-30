use serde_json::json;

use super::*;

#[derive(Debug, Serialize, Deserialize)]
struct Stored<T: Compact> {
    #[serde(with = "super")]
    value: T,
}

#[test]
fn domain_statuses_use_strings_and_storage_retains_compact_codes() {
    for (status, expected_wire, expected_compact) in [
        (SubwayStopStatus::EnRoute, json!("EN_ROUTE"), json!(0)),
        (SubwayStopStatus::Arriving, json!("ARRIVING"), json!(1)),
        (SubwayStopStatus::AtStation, json!("AT_STATION"), json!(2)),
        (SubwayStopStatus::Departed, json!("DEPARTED"), json!(3)),
        (
            SubwayStopStatus::PresumedDeparted,
            json!("PRESUMED_DEPARTED"),
            json!(4),
        ),
        (
            SubwayStopStatus::Other("HOLD".into()),
            json!("HOLD"),
            json!("HOLD"),
        ),
    ] {
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json, expected_wire);
        assert_eq!(
            serde_json::from_value::<SubwayStopStatus>(json).unwrap(),
            status
        );
        let visit = MtaSubwayStopTimeData {
            status,
            platform_edges: vec![],
        };
        let encoded = serde_json::to_value(&Stored {
            value: visit.clone(),
        })
        .unwrap();
        assert_eq!(encoded["value"]["status"], expected_compact);
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(
            &Stored {
                value: visit.clone(),
            },
            &mut bytes,
        )
        .unwrap();
        let decoded: Stored<MtaSubwayStopTimeData> =
            ciborium::de::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(decoded.value, visit);
    }
    for (relationship, expected_wire, expected_compact) in [
        (StopScheduleRelationship::Scheduled, "Scheduled", 0u8),
        (StopScheduleRelationship::Skipped, "Skipped", 1),
        (StopScheduleRelationship::NoData, "NoData", 2),
        (StopScheduleRelationship::Unscheduled, "Unscheduled", 3),
    ] {
        let json = serde_json::to_value(relationship).unwrap();
        assert_eq!(json, expected_wire);
        assert_eq!(
            serde_json::from_value::<StopScheduleRelationship>(json).unwrap(),
            relationship
        );
        assert_eq!(
            serde_json::to_value(&Stored {
                value: BusStopTimeData {
                    schedule_relationship: relationship
                }
            })
            .unwrap()["value"],
            expected_compact
        );
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(
            &Stored {
                value: BusStopTimeData {
                    schedule_relationship: relationship,
                },
            },
            &mut bytes,
        )
        .unwrap();
        let decoded: Stored<BusStopTimeData> = ciborium::de::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(decoded.value.schedule_relationship, relationship);
    }
    for (occupancy, expected_wire, expected_compact) in [
        (OccupancyStatus::Empty, "Empty", 0u8),
        (OccupancyStatus::ManySeatsAvailable, "ManySeatsAvailable", 1),
        (OccupancyStatus::FewSeatsAvailable, "FewSeatsAvailable", 2),
        (OccupancyStatus::StandingRoomOnly, "StandingRoomOnly", 3),
        (
            OccupancyStatus::CrushedStandingRoomOnly,
            "CrushedStandingRoomOnly",
            4,
        ),
        (OccupancyStatus::Full, "Full", 5),
        (
            OccupancyStatus::NotAcceptingPassengers,
            "NotAcceptingPassengers",
            6,
        ),
        (OccupancyStatus::NoDataAvailable, "NoDataAvailable", 7),
        (OccupancyStatus::NotBoardable, "NotBoardable", 8),
    ] {
        let sample = NjtBusSampleData {
            deviation: None,
            occupancy_status: occupancy,
        };
        assert_eq!(
            serde_json::to_value(&sample).unwrap()["occupancy_status"],
            expected_wire
        );
        assert_eq!(
            serde_json::to_value(&Stored {
                value: sample.clone()
            })
            .unwrap()["value"]["occupancy_status"],
            expected_compact
        );
        let mut bytes = Vec::new();
        ciborium::ser::into_writer(
            &Stored {
                value: sample.clone(),
            },
            &mut bytes,
        )
        .unwrap();
        let decoded: Stored<NjtBusSampleData> =
            ciborium::de::from_reader(bytes.as_slice()).unwrap();
        assert_eq!(decoded.value, sample);
    }
    assert!(serde_json::from_str::<SubwayStopStatus>("0").is_err());
    assert!(serde_json::from_str::<StopScheduleRelationship>("0").is_err());
    assert!(serde_json::from_str::<Stored<BusStopTimeData>>("{\"value\":9}").is_err());
}
