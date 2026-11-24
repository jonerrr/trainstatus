use super::*;

#[derive(Debug, Serialize, Deserialize)]
struct Stored<T: Compact> {
    #[serde(with = "super")]
    value: T,
}

#[test]
fn domain_statuses_use_strings_and_storage_retains_compact_codes() {
    for status in [
        SubwayStopStatus::EnRoute,
        SubwayStopStatus::Arriving,
        SubwayStopStatus::AtStation,
        SubwayStopStatus::Departed,
        SubwayStopStatus::PresumedDeparted,
        SubwayStopStatus::Other("HOLD".into()),
    ] {
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, format!("\"{}\"", status.as_str()));
        assert_eq!(
            serde_json::from_str::<SubwayStopStatus>(&json).unwrap(),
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
        if let Ok(code) = visit.status.to_code() {
            assert_eq!(encoded["value"]["status"], code);
        } else {
            assert_eq!(encoded["value"]["status"], "HOLD");
        }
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
    for relationship in [
        StopScheduleRelationship::Scheduled,
        StopScheduleRelationship::Skipped,
        StopScheduleRelationship::NoData,
        StopScheduleRelationship::Unscheduled,
    ] {
        let json = serde_json::to_string(&relationship).unwrap();
        assert!(json.starts_with('"'));
        assert_eq!(
            serde_json::from_str::<StopScheduleRelationship>(&json).unwrap(),
            relationship
        );
        assert_eq!(
            serde_json::to_value(&Stored {
                value: BusStopTimeData {
                    schedule_relationship: relationship
                }
            })
            .unwrap()["value"],
            relationship.to_u8()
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
    for code in 0..=8 {
        let occupancy = OccupancyStatus::from_u8(code).unwrap();
        let sample = NjtBusSampleData {
            deviation: None,
            occupancy_status: occupancy,
        };
        assert_eq!(
            serde_json::to_value(&sample).unwrap()["occupancy_status"],
            serde_json::to_value(occupancy).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&Stored {
                value: sample.clone()
            })
            .unwrap()["value"]["occupancy_status"],
            code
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
