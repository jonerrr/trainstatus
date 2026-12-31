use crate::geometry::Geom;
use crate::network::types::{
    route::{Route, RouteData},
    stop::{self, RouteStop, RouteStopData, Stop, StopData},
};
use crate::source::Source;
use serde::Serialize;
use utoipa::ToSchema;

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum EgressType {
    Staircase,
    Elevator,
    Escalator,
    FareControl,
    Door,
    Exit,
    Ramp,
    Unknown,
}

impl From<stop::EgressType> for EgressType {
    fn from(value: stop::EgressType) -> Self {
        match value {
            stop::EgressType::Staircase => Self::Staircase,
            stop::EgressType::Elevator => Self::Elevator,
            stop::EgressType::Escalator => Self::Escalator,
            stop::EgressType::FareControl => Self::FareControl,
            stop::EgressType::Door => Self::Door,
            stop::EgressType::Exit => Self::Exit,
            stop::EgressType::Ramp => Self::Ramp,
            stop::EgressType::Unknown => Self::Unknown,
        }
    }
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum VerticalDirection {
    Up,
    Down,
    None,
}

impl From<stop::VerticalDirection> for VerticalDirection {
    fn from(value: stop::VerticalDirection) -> Self {
        match value {
            stop::VerticalDirection::Up => Self::Up,
            stop::VerticalDirection::Down => Self::Down,
            stop::VerticalDirection::None => Self::None,
        }
    }
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlatformDirection {
    North,
    South,
}

impl From<stop::PlatformDirection> for PlatformDirection {
    fn from(value: stop::PlatformDirection) -> Self {
        match value {
            stop::PlatformDirection::North => Self::North,
            stop::PlatformDirection::South => Self::South,
        }
    }
}

#[derive(Serialize, Debug, Clone, ToSchema)]
pub struct CarMarker {
    /// The label on the platform. Usually is a number representing the amount of cars in the consist.
    /// Sometimes its "S" or "OPTO S", which seems to be short for the motorman's stop board.
    pub marked_as: String,
    /// One-person operations
    pub is_opto: bool,
    /// Length of the consist in feet that this marker is meant to accommodate
    pub consist_length_ft: Option<f32>,
    /// Position of the marker on the platform in feet starting from the railway north end of the platform
    /// The value can be between 0 and the length of the platform edge.
    pub position_ft: f32,
    /// Direction of the trips that the marker is for.
    pub direction: PlatformDirection,
}

impl From<&stop::CarMarker> for CarMarker {
    fn from(marker: &stop::CarMarker) -> Self {
        Self {
            marked_as: marker.marked_as.clone(),
            is_opto: marker.is_opto,
            consist_length_ft: marker.consist_length_ft,
            position_ft: marker.position_ft,
            direction: marker.direction.into(),
        }
    }
}

#[derive(Serialize, Debug, Clone, ToSchema)]
pub struct PlatformTransfer {
    pub to_platform_edge: String,
    /// Provider-declared path accessibility, not current elevator availability.
    pub accessible: bool,
}

impl From<&stop::PlatformTransfer> for PlatformTransfer {
    fn from(transfer: &stop::PlatformTransfer) -> Self {
        Self {
            to_platform_edge: transfer.to_platform_edge.clone(),
            accessible: transfer.accessible,
        }
    }
}

#[derive(Serialize, Debug, Clone, ToSchema)]
pub struct StreetExit {
    pub id: i32,
    pub intersection: Vec<String>,
    /// Whether the provider marks the path from this platform point as accessible.
    pub accessible: bool,
}

impl From<&stop::StreetExit> for StreetExit {
    fn from(exit: &stop::StreetExit) -> Self {
        Self {
            id: exit.id,
            intersection: exit.intersection.clone(),
            accessible: exit.accessible,
        }
    }
}

#[derive(Serialize, Debug, Clone, ToSchema)]
pub struct EgressPoint {
    pub id: i32,
    pub egress_type: EgressType,
    /// Position of the egress point on the platform in feet from a reference point
    pub position_ft: f32,
    pub vertical_direction: VerticalDirection,
    /// Street exits reachable from this point on the platform.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub street_exits: Vec<StreetExit>,
    /// Connections from this platform point to other platform edges.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transfer_paths: Vec<PlatformTransfer>,
}

impl From<&stop::EgressPoint> for EgressPoint {
    fn from(point: &stop::EgressPoint) -> Self {
        Self {
            id: point.id,
            egress_type: point.egress_type.into(),
            position_ft: point.position_ft,
            vertical_direction: point.vertical_direction.into(),
            street_exits: point.street_exits.iter().map(StreetExit::from).collect(),
            transfer_paths: point
                .transfer_paths
                .iter()
                .map(PlatformTransfer::from)
                .collect(),
        }
    }
}

#[derive(Serialize, Debug, Clone, ToSchema)]
pub struct PlatformEdge {
    pub id: String,
    pub length_ft: f32,
    pub car_markers: Vec<CarMarker>,
    pub egress_points: Vec<EgressPoint>,
}

impl From<&stop::PlatformEdge> for PlatformEdge {
    fn from(edge: &stop::PlatformEdge) -> Self {
        Self {
            id: edge.id.clone(),
            length_ft: edge.length_ft,
            car_markers: edge.car_markers.iter().map(CarMarker::from).collect(),
            egress_points: edge.egress_points.iter().map(EgressPoint::from).collect(),
        }
    }
}

#[derive(Clone, Serialize, Debug, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StopType {
    FullTime,
    PartTime,
    LateNight,
    RushHourOneDirection,
    RushHour,
    /// Train serves this stop weekdays ~6am-9:30pm only, used for F-M Swap
    WeekdayOnly,
    /// Train serves this stop nights and weekends only, used for F-M Swap
    NightsWeekendsOnly,
    /// Just in case the MTA adds a new stop type we don't know about yet
    Unknown,
}

impl From<&stop::StopType> for StopType {
    fn from(value: &stop::StopType) -> Self {
        match value {
            stop::StopType::FullTime => Self::FullTime,
            stop::StopType::PartTime => Self::PartTime,
            stop::StopType::LateNight => Self::LateNight,
            stop::StopType::RushHourOneDirection => Self::RushHourOneDirection,
            stop::StopType::RushHour => Self::RushHour,
            stop::StopType::WeekdayOnly => Self::WeekdayOnly,
            stop::StopType::NightsWeekendsOnly => Self::NightsWeekendsOnly,
            stop::StopType::Unknown => Self::Unknown,
        }
    }
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum CompassDirection {
    SW,
    S,
    SE,
    E,
    W,
    NE,
    NW,
    N,
    Unknown,
}

impl From<stop::CompassDirection> for CompassDirection {
    fn from(value: stop::CompassDirection) -> Self {
        match value {
            stop::CompassDirection::SW => Self::SW,
            stop::CompassDirection::S => Self::S,
            stop::CompassDirection::SE => Self::SE,
            stop::CompassDirection::E => Self::E,
            stop::CompassDirection::W => Self::W,
            stop::CompassDirection::NE => Self::NE,
            stop::CompassDirection::NW => Self::NW,
            stop::CompassDirection::N => Self::N,
            stop::CompassDirection::Unknown => Self::Unknown,
        }
    }
}

#[derive(Serialize, ToSchema)]
pub struct Catalog {
    pub source: Source,
    pub routes: Vec<CatalogRoute>,
    pub stops: Vec<CatalogStop>,
}

/// Default headsign for one of a route's published direction IDs.
#[derive(Serialize, ToSchema)]
pub struct RouteDirection {
    /// Matches `ServiceTrip.direction` for trips on this route.
    pub direction_id: i16,
    pub headsign: String,
}

#[derive(Serialize, ToSchema)]
pub struct CatalogRoute {
    #[schema(example = "1")]
    pub id: String,
    #[schema(example = "1")]
    pub short_name: String,
    #[schema(example = "Broadway - 7 Avenue Local")]
    pub long_name: String,
    #[schema(example = "#EE352E")]
    pub color: String,
    #[schema(example = "#FFFFFF")]
    pub text_color: String,
    /// Destination headsigns; `direction_id` matches a service trip's `direction`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directions: Vec<RouteDirection>,
    /// True when the route operates as a shuttle replacement/service.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub is_shuttle: bool,
}

#[derive(Serialize, ToSchema)]
pub struct CatalogNearbyStop {
    pub stop_id: String,
    pub source: Source,
    /// Straight-line distance between stop points, rounded to integer meters.
    pub distance_m: u32,
}

/// Agency-unique stop metadata that does not map to shared stop capabilities.
#[derive(Serialize, ToSchema)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum StopExt {
    MtaSubway {
        north_headsign: String,
        south_headsign: String,
    },
}

#[derive(Serialize, ToSchema)]
pub struct CatalogStop {
    #[schema(example = "101")]
    pub id: String,
    #[schema(example = "Van Cortlandt Park-242 St")]
    pub name: String,
    /// WGS 84 latitude in degrees.
    pub lat: f64,
    /// WGS 84 longitude in degrees.
    pub lon: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nearby_stops: Vec<CatalogNearbyStop>,
    /// Present and `false` only when passengers cannot board at this stop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_boardable: Option<bool>,
    /// Compass sector describing travel direction through the stop, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction: Option<CompassDirection>,
    /// Station complex/group identifier shared across co-located platforms.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub station_group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platform_edges: Vec<PlatformEdge>,
    /// Agency-specific stop fields omitted when an agency has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ext: Option<StopExt>,
    /// Routes serving this stop, ordered by route ID.
    pub routes: Vec<CatalogStopRoute>,
}

/// Published direction membership at a stop, with optional destination headsign.
#[derive(Serialize, ToSchema)]
pub struct StopRouteDirection {
    /// Unknown provider direction remains absent rather than becoming direction 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub direction_id: Option<i16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headsign: Option<String>,
}

/// Agency-unique stop-route membership metadata.
#[derive(Serialize, ToSchema)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum StopRouteExt {
    MtaSubway { stop_type: StopType },
}

#[derive(Serialize, ToSchema)]
pub struct CatalogStopRoute {
    pub route_id: String,
    /// Static position of the stop along the route, omitted when unknown or 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequence: Option<i16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directions: Vec<StopRouteDirection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ext: Option<StopRouteExt>,
}

impl Catalog {
    pub fn new(source: Source, routes: &[Route], stops: &[Stop]) -> Self {
        Self {
            source,
            routes: routes.iter().map(CatalogRoute::from).collect(),
            stops: stops.iter().map(CatalogStop::from).collect(),
        }
    }
}

impl From<&Route> for CatalogRoute {
    fn from(route: &Route) -> Self {
        let (directions, is_shuttle) = match &route.data {
            RouteData::MtaBus(data) => (
                data.directions
                    .iter()
                    .map(|d| RouteDirection {
                        direction_id: d.direction_id,
                        headsign: d.headsign.clone(),
                    })
                    .collect(),
                data.service_types.iter().any(|s| s == "SHUTTLE"),
            ),
            RouteData::MtaSubway | RouteData::NjtBus => (Vec::new(), false),
        };
        Self {
            id: route.id.clone(),
            short_name: route.short_name.clone(),
            long_name: route.long_name.clone(),
            color: route.color.clone(),
            text_color: route.text_color.clone(),
            directions,
            is_shuttle,
        }
    }
}

impl From<&Stop> for CatalogStop {
    fn from(stop: &Stop) -> Self {
        let (lon, lat) = point(&stop.geom);
        let (is_boardable, direction, station_group_id, platform_edges, ext) = match &stop.data {
            StopData::MtaSubway(data) => (
                None,
                None,
                (!data.station_group_id.is_empty()).then(|| data.station_group_id.clone()),
                data.platform_edges.iter().map(PlatformEdge::from).collect(),
                Some(StopExt::MtaSubway {
                    north_headsign: data.north_headsign.clone(),
                    south_headsign: data.south_headsign.clone(),
                }),
            ),
            StopData::MtaBus(data) => (
                (!data.is_boardable).then_some(false),
                (data.direction != stop::CompassDirection::Unknown)
                    .then_some(data.direction.into()),
                None,
                Vec::new(),
                None,
            ),
            StopData::NjtBus(_) => (None, None, None, Vec::new(), None),
        };
        Self {
            id: stop.id.clone(),
            name: stop.name.clone(),
            lat,
            lon,
            nearby_stops: stop
                .nearby_stops
                .iter()
                .map(|nearby| CatalogNearbyStop {
                    stop_id: nearby.stop_id.clone(),
                    source: nearby.source,
                    distance_m: nearby.distance_m.max(0.0).round() as u32,
                })
                .collect(),
            is_boardable,
            direction,
            station_group_id,
            platform_edges,
            ext,
            routes: stop.routes.iter().map(CatalogStopRoute::from).collect(),
        }
    }
}

impl From<&RouteStop> for CatalogStopRoute {
    fn from(route_stop: &RouteStop) -> Self {
        let (directions, ext) = match &route_stop.data {
            RouteStopData::MtaSubway { stop_type } => (
                Vec::new(),
                Some(StopRouteExt::MtaSubway {
                    stop_type: stop_type.into(),
                }),
            ),
            RouteStopData::MtaBus { direction_ids, .. } => (
                direction_ids
                    .iter()
                    .map(|&id| StopRouteDirection {
                        direction_id: Some(id),
                        headsign: None,
                    })
                    .collect(),
                None,
            ),
            RouteStopData::NjtBus { directions } => (
                directions
                    .iter()
                    .map(|d| StopRouteDirection {
                        direction_id: d.direction_id,
                        headsign: (!d.headsign.is_empty()).then(|| d.headsign.clone()),
                    })
                    .collect(),
                None,
            ),
        };
        Self {
            route_id: route_stop.route_id.clone(),
            stop_sequence: (route_stop.stop_sequence != 0).then_some(route_stop.stop_sequence),
            directions,
            ext,
        }
    }
}

fn point(geom: &Geom) -> (f64, f64) {
    let (lon, lat) = match &geom.0 {
        geo::Geometry::Point(point) => (point.x(), point.y()),
        other => geo::Centroid::centroid(other).map_or((0., 0.), |point| (point.x(), point.y())),
    };
    (super::round_e7(lon), super::round_e7(lat))
}

pub fn encode(
    source: Source,
    routes: &[Route],
    stops: &[Stop],
) -> anyhow::Result<crate::network::catalog::CatalogResponse> {
    Ok(crate::network::catalog::CatalogResponse::new(
        bytes::Bytes::from(serde_json::to_vec(&Catalog::new(source, routes, stops))?),
    ))
}
