use crate::support::contracts;
use crate::support::mta_bus_dataset;
use backend::network::types::{route::RouteData, stop::RouteStopData};

#[test]
fn static_fixture_normalizes_routes_stops_and_shapes() {
    let dataset = mta_bus_dataset();
    contracts::assert_static_dataset_contract(&dataset);
    for (id, direction_id, expected) in [
        ("B82+", 0, "Spring Crk Seaview via Kings"),
        ("B15", 0, "JFK Airport"),
        ("Q30", 1, "Jamaica LIRR"),
        ("Q70+", 0, "LaGuardia Link Fare Free Terminals B-C"),
        ("B1", 1, "Manhattan Beach Kingsboro CC"),
        ("X38", 1, "Coney Isl Sea Gte via 23 St-FDR/Crop"),
    ] {
        let route = dataset.routes.iter().find(|route| route.id == id).unwrap();
        let RouteData::MtaBus(data) = &route.data else {
            panic!("MTA bus route")
        };
        assert_eq!(
            data.directions
                .iter()
                .find(|direction| direction.direction_id == direction_id)
                .unwrap()
                .headsign,
            expected
        );
    }

    let route = dataset
        .routes
        .iter()
        .find(|route| route.id == "Q70+")
        .unwrap();
    let RouteData::MtaBus(data) = &route.data else {
        panic!("Q70+ should have MTA bus route data");
    };
    assert_eq!(data.shape_ids, ["SBS700048"]);
    let airport_stop = dataset
        .route_stops
        .iter()
        .find(|stop| stop.route_id == "Q70+" && stop.stop_id == "904246")
        .expect("Q70+ serves stop 904246");
    assert_eq!(airport_stop.stop_sequence, 2);
    let RouteStopData::MtaBus {
        direction_ids,
        shape_ids,
    } = &airport_stop.data
    else {
        panic!("Q70+ stop should have MTA bus route-stop data");
    };
    assert_eq!(direction_ids.as_slice(), [0]);
    assert_eq!(shape_ids.as_slice(), ["SBS700048"]);
    assert!(dataset.shapes.iter().any(|shape| shape.id == "SBS700048"));
}
