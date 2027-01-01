use backend::network::dataset::NetworkDataset;

use super::TestOwners;

pub fn assert_static_dataset_contract(dataset: &NetworkDataset) {
    let report = dataset.validate().expect("static dataset should validate");
    assert!(report.route_count > 0, "dataset must include routes");
    assert!(report.stop_count > 0, "dataset must include stops");
    assert!(
        report.missing_route_references.is_empty(),
        "route_stops must reference known routes"
    );
    assert!(
        report.missing_stop_references.is_empty(),
        "route_stops must reference known stops"
    );
}

pub async fn assert_static_persistence_contract(dataset: &NetworkDataset, stores: &TestOwners) {
    stores
        .network
        .persist(dataset.clone())
        .await
        .expect("first static import should persist");

    stores
        .network
        .persist(dataset.clone())
        .await
        .expect("second static import should be idempotent");

    let response = stores.catalog.response(dataset.source).await.unwrap();
    let catalog: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
    let routes = catalog["routes"].as_array().unwrap();
    let stops = catalog["stops"].as_array().unwrap();
    assert_eq!(routes.len(), dataset.routes.len());
    assert_eq!(stops.len(), dataset.stops.len());
    let cold = super::test_owners(stores.storage.clone(), backend::utils::clock::Clock::System);
    let revision = cold.network.network_index().get(dataset.source).unwrap();
    assert_eq!(
        serde_json::to_value(revision.trip_patterns.as_ref()).unwrap(),
        serde_json::to_value(&dataset.trip_patterns).unwrap()
    );
    assert_eq!(*revision.stop_remap, dataset.stop_remap);
    for expected in &dataset.route_stops {
        let stop = stops
            .iter()
            .find(|stop| stop["id"] == expected.stop_id)
            .unwrap();
        assert!(stop["routes"].as_array().unwrap().iter().any(|actual| {
            actual["route_id"] == expected.route_id.to_uppercase()
                && actual
                    .get("stop_sequence")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
                    == i64::from(expected.stop_sequence)
        }));
    }
    assert_eq!(revision.shapes.len(), dataset.shapes.len());
    for expected in &dataset.shapes {
        assert_eq!(
            serde_json::to_value(revision.shape(&expected.id).unwrap().unwrap().as_ref()).unwrap(),
            serde_json::to_value(&expected.geom).unwrap()
        );
    }
    for expected in &dataset.routes {
        let actual = routes
            .iter()
            .find(|route| route["id"] == expected.id)
            .unwrap();
        assert_eq!(actual["long_name"], expected.long_name);
        assert_eq!(actual["short_name"], expected.short_name);
        assert_eq!(
            actual["color"],
            format!("#{}", expected.color.trim_start_matches('#').to_uppercase())
        );
    }
    for expected in &dataset.stops {
        let actual = stops.iter().find(|stop| stop["id"] == expected.id).unwrap();
        assert_eq!(actual["name"], expected.name);
        assert!(actual.get("data").is_none());
        match &expected.data {
            backend::network::types::stop::StopData::MtaSubway(data) => {
                assert_eq!(actual["ext"]["source"], "mta_subway");
                assert_eq!(actual["ext"]["north_headsign"], data.north_headsign);
                assert_eq!(actual["ext"]["south_headsign"], data.south_headsign);
                if !data.station_group_id.is_empty() {
                    assert_eq!(actual["station_group_id"], data.station_group_id);
                }
            }
            backend::network::types::stop::StopData::MtaBus(data) => {
                assert_eq!(
                    actual.get("is_boardable").and_then(|v| v.as_bool()),
                    (!data.is_boardable).then_some(false)
                );
                assert!(actual.get("ext").is_none());
            }
            backend::network::types::stop::StopData::NjtBus(_) => {
                assert!(actual.get("ext").is_none());
            }
        }
        assert_eq!(revision.stops[&expected.id].geom.0, expected.geom.0);
    }
}
