use crate::geometry::Geom;
use crate::network::types::{
    route::{Route, RouteData},
    stop::{CompassDirection, PlatformEdge, RouteStop, RouteStopData, Stop, StopData, StopType},
};
use crate::source::Source;
use serde::Serialize;
use utoipa::ToSchema;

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
                data.platform_edges.clone(),
                Some(StopExt::MtaSubway {
                    north_headsign: data.north_headsign.clone(),
                    south_headsign: data.south_headsign.clone(),
                }),
            ),
            StopData::MtaBus(data) => (
                (!data.is_boardable).then_some(false),
                (data.direction != CompassDirection::Unknown).then_some(data.direction),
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
                    stop_type: stop_type.clone(),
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
