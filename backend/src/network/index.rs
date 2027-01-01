use super::publication::NetworkPublication;
use super::retired::RetiredNetworkIndex;
use super::{
    catalog::CatalogResponse,
    dataset::NetworkDataset,
    schedule::{SCHEDULE_RETENTION, ScheduledOccurrence, ScheduledTripEntry},
    types::{
        route::{Route, RouteData},
        stop::{RouteStopData, Stop, StopData},
    },
};
use crate::geometry::Geom;
use crate::source::Source;
use jiff::Timestamp;
use std::{collections::HashMap, path::Path, sync::Arc};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TripPattern {
    pub route_id: String,
    pub direction: i16,
    pub shape_id: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct TripPatternRevision {
    pub patterns: HashMap<String, TripPattern>,
    pub stop_remap: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct IndexedRoute {
    pub color: String,
    pub shape_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct IndexedStop {
    pub data: StopData,
    pub geom: Geom,
}

#[derive(Debug, Clone)]
pub struct NetworkRevision {
    pub source: Source,
    /// Per-source import revision identity; preserved across cross-source `with_stops` updates.
    pub revision_id: uuid::Uuid,
    pub imported_at: Timestamp,
    /// Installed by import/restore before publishing; absent on dataset-only revisions.
    pub catalog: Option<Arc<CatalogResponse>>,
    pub routes: Arc<HashMap<String, IndexedRoute>>,
    pub stops: Arc<HashMap<String, IndexedStop>>,
    pub shapes: super::shape_index::ShapeIndex,
    pub route_stop_shapes: Arc<HashMap<(String, String), Vec<String>>>,
    pub trip_patterns: Arc<HashMap<String, TripPattern>>,
    pub stop_remap: Arc<HashMap<String, String>>,
    pub gtfs_stop_to_station: Arc<HashMap<String, String>>,
    pub scheduled_trips: Arc<HashMap<String, HashMap<String, ScheduledTripEntry>>>,
}

fn index_routes(routes: impl IntoIterator<Item = Route>) -> HashMap<String, IndexedRoute> {
    routes
        .into_iter()
        .map(|route| {
            let shape_ids = match route.data {
                RouteData::MtaBus(data) => data.shape_ids,
                RouteData::MtaSubway | RouteData::NjtBus => Vec::new(),
            };
            (
                route.id.to_uppercase(),
                IndexedRoute {
                    color: crate::utils::color::normalize_hex_color(&route.color),
                    shape_ids,
                },
            )
        })
        .collect()
}

type RouteStopShapes = HashMap<(String, String), Vec<String>>;

fn index_stops_with_routes(stops: Vec<Stop>) -> (HashMap<String, IndexedStop>, RouteStopShapes) {
    let mut route_stop_shapes = HashMap::new();
    let indexed = stops
        .into_iter()
        .map(|stop| {
            for route_stop in stop.routes {
                let shape_ids = match route_stop.data {
                    RouteStopData::MtaBus { shape_ids, .. } => shape_ids,
                    RouteStopData::MtaSubway { .. } | RouteStopData::NjtBus { .. } => Vec::new(),
                };
                route_stop_shapes.insert(
                    (
                        route_stop.route_id.to_uppercase(),
                        route_stop.stop_id.to_uppercase(),
                    ),
                    shape_ids,
                );
            }
            (
                stop.id.to_uppercase(),
                IndexedStop {
                    data: stop.data,
                    geom: stop.geom,
                },
            )
        })
        .collect();
    (indexed, route_stop_shapes)
}

fn index_gtfs_stop_to_station(stops: &HashMap<String, IndexedStop>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for (station_id, stop) in stops {
        if let StopData::MtaSubway(data) = &stop.data
            && !data.gtfs_stop_id.is_empty()
        {
            map.insert(data.gtfs_stop_id.to_uppercase(), station_id.clone());
        }
    }
    map
}

impl NetworkRevision {
    /// Build a new revision with fresh schedule expiration. Import/restore use
    /// persisted entries instead so earlier service dates keep their own expiry.
    pub fn from_dataset(dataset: &NetworkDataset) -> Self {
        let expires_at = jiff::Timestamp::now() + SCHEDULE_RETENTION;
        Self::from_dataset_with_schedules(
            dataset,
            dataset
                .scheduled_trips
                .iter()
                .cloned()
                .map(|trip| ScheduledTripEntry { trip, expires_at }),
        )
    }

    pub fn from_dataset_with_schedules(
        dataset: &NetworkDataset,
        schedules: impl IntoIterator<Item = ScheduledTripEntry>,
    ) -> Self {
        let routes = index_routes(dataset.routes.iter().cloned());
        let stops: HashMap<String, IndexedStop> = dataset
            .stops
            .iter()
            .map(|stop| {
                (
                    stop.id.to_uppercase(),
                    IndexedStop {
                        data: stop.data.clone(),
                        geom: stop.geom.clone(),
                    },
                )
            })
            .collect();
        let gtfs_stop_to_station = index_gtfs_stop_to_station(&stops);
        let shapes = dataset
            .shapes
            .iter()
            .map(|shape| (shape.id.clone(), shape.geom.clone()))
            .collect();
        let route_stop_shapes = dataset
            .route_stops
            .iter()
            .map(|route_stop| {
                let shape_ids = match &route_stop.data {
                    RouteStopData::MtaBus { shape_ids, .. } => shape_ids.clone(),
                    RouteStopData::MtaSubway { .. } | RouteStopData::NjtBus { .. } => Vec::new(),
                };
                (
                    (
                        route_stop.route_id.to_uppercase(),
                        route_stop.stop_id.to_uppercase(),
                    ),
                    shape_ids,
                )
            })
            .collect();

        Self {
            source: dataset.source,
            revision_id: uuid::Uuid::now_v7(),
            imported_at: Timestamp::now(),
            catalog: None,
            routes: Arc::new(routes),
            stops: Arc::new(stops),
            shapes: super::shape_index::ShapeIndex::from_prepared(shapes),
            route_stop_shapes: Arc::new(route_stop_shapes),
            trip_patterns: Arc::new(dataset.trip_patterns.clone()),
            stop_remap: Arc::new(dataset.stop_remap.clone()),
            gtfs_stop_to_station: Arc::new(gtfs_stop_to_station),
            scheduled_trips: Arc::new(schedule_index(schedules)),
        }
    }

    pub fn shape(&self, id: &str) -> anyhow::Result<Option<Arc<Geom>>> {
        self.shapes.get(id)
    }

    pub fn with_stops(&self, stops: Vec<Stop>, catalog: CatalogResponse) -> Self {
        let mut revision = self.clone();
        let (stops, route_stop_shapes) = index_stops_with_routes(stops);
        let gtfs_stop_to_station = index_gtfs_stop_to_station(&stops);
        revision.stops = Arc::new(stops);
        revision.route_stop_shapes = Arc::new(route_stop_shapes);
        revision.gtfs_stop_to_station = Arc::new(gtfs_stop_to_station);
        revision.catalog = Some(Arc::new(catalog));
        revision
    }

    pub fn set_schedules(&mut self, trips: impl IntoIterator<Item = ScheduledTripEntry>) {
        self.scheduled_trips = Arc::new(schedule_index(trips));
    }

    pub fn scheduled_trip(
        &self,
        trip_id: &str,
        service_date: &str,
        at: Timestamp,
    ) -> Option<ScheduledOccurrence<'_>> {
        let entry = self.scheduled_trips.get(trip_id)?.get(service_date)?;
        (entry.expires_at > at).then(|| entry.trip.occurrence())
    }

    pub fn try_from_sections(
        source: Source,
        routes: Vec<Route>,
        stops: Vec<Stop>,
        shapes: super::shape_index::ShapeIndex,
        trip_patterns: HashMap<String, TripPattern>,
        stop_remap: HashMap<String, String>,
    ) -> Option<Self> {
        if routes.is_empty() && stops.is_empty() {
            return None;
        }
        if source == Source::NjtBus && trip_patterns.is_empty() {
            return None;
        }
        let routes = index_routes(routes);
        let (stops, route_stop_shapes) = index_stops_with_routes(stops);
        let gtfs_stop_to_station = index_gtfs_stop_to_station(&stops);
        Some(Self {
            source,
            revision_id: uuid::Uuid::now_v7(),
            imported_at: Timestamp::now(),
            catalog: None,
            routes: Arc::new(routes),
            stops: Arc::new(stops),
            shapes,
            route_stop_shapes: Arc::new(route_stop_shapes),
            trip_patterns: Arc::new(trip_patterns),
            stop_remap: Arc::new(stop_remap),
            gtfs_stop_to_station: Arc::new(gtfs_stop_to_station),
            scheduled_trips: Arc::new(HashMap::new()),
        })
    }
}

fn schedule_index(
    trips: impl IntoIterator<Item = ScheduledTripEntry>,
) -> HashMap<String, HashMap<String, ScheduledTripEntry>> {
    let mut index: HashMap<String, HashMap<String, ScheduledTripEntry>> = HashMap::new();
    let mut templates = HashMap::new();
    let mut pointers = HashMap::new();
    for mut entry in trips {
        let original = &entry.trip.template;
        let key = Arc::as_ptr(original);
        let canonical = pointers.entry(key).or_insert_with(|| {
            let canonical = templates
                .entry(original.clone())
                .or_insert_with(|| original.clone());
            (original.clone(), canonical.clone())
        });
        entry.trip.template = canonical.1.clone();
        let trip = &entry.trip;
        index
            .entry(trip.template.trip_id.clone())
            .or_default()
            .insert(trip.start_date.strftime("%Y%m%d").to_string(), entry);
    }
    index
}

#[derive(Clone, Default)]
struct NetworkRegistry {
    revisions: HashMap<Source, Arc<NetworkRevision>>,
    retired: RetiredNetworkIndex,
    source_updated_at: HashMap<Source, Timestamp>,
}

#[derive(Clone)]
pub struct NetworkIndex {
    registry: Arc<std::sync::RwLock<NetworkRegistry>>,
    shape_caches: Arc<[super::shape_index::GeometryCache; Source::ALL.len()]>,
    shape_assets: Arc<[std::sync::Mutex<Option<super::assets::ShapeAssets>>; Source::ALL.len()]>,
}

impl Default for NetworkIndex {
    fn default() -> Self {
        Self {
            registry: Arc::default(),
            shape_caches: Arc::new(std::array::from_fn(|_| {
                super::shape_index::new_geometry_cache()
            })),
            shape_assets: Arc::new(std::array::from_fn(|_| std::sync::Mutex::new(None))),
        }
    }
}

impl NetworkIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn shape_cache(&self, source: Source) -> super::shape_index::GeometryCache {
        self.shape_caches[source.index()].clone()
    }

    pub fn shape_assets(
        &self,
        root: &Path,
        source: Source,
    ) -> anyhow::Result<super::assets::ShapeAssets> {
        let dir = super::assets::shape_dir(root, source);
        let mut slot = self.shape_assets[source.index()].lock().unwrap();
        if let Some(assets) = slot.as_ref() {
            anyhow::ensure!(
                assets.primary_root() == dir,
                "network index shape assets already opened for {}",
                assets.primary_root().display()
            );
            return Ok(assets.clone());
        }
        let assets = super::assets::ShapeAssets::open_dir(&dir)?;
        *slot = Some(assets.clone());
        Ok(assets)
    }

    pub fn publish_bundle(&self, revisions: Vec<NetworkRevision>) {
        let mut registry = self.registry.write().unwrap();
        for revision in revisions {
            registry
                .revisions
                .insert(revision.source, Arc::new(revision));
        }
    }

    pub fn publish_publication(
        &self,
        publication: &NetworkPublication,
        revisions: Vec<NetworkRevision>,
        retired: RetiredNetworkIndex,
    ) {
        let mut registry = self.registry.write().unwrap();
        for revision in revisions {
            registry
                .revisions
                .insert(revision.source, Arc::new(revision));
        }
        registry.retired = retired;
        registry.source_updated_at = publication
            .sources
            .iter()
            .map(|(source, source_ref)| (*source, source_ref.updated_at))
            .collect();
    }

    pub fn source_updated_at(&self, source: Source) -> Option<Timestamp> {
        self.registry
            .read()
            .unwrap()
            .source_updated_at
            .get(&source)
            .copied()
    }

    pub fn get(&self, source: Source) -> Option<Arc<NetworkRevision>> {
        self.registry
            .read()
            .unwrap()
            .revisions
            .get(&source)
            .cloned()
    }

    pub fn has_route(&self, source: Source, route_id: &str) -> bool {
        self.with_registry(|registry| {
            let key = route_id.to_uppercase();
            registry
                .revisions
                .get(&source)
                .is_some_and(|revision| revision.routes.contains_key(&key))
                || registry
                    .retired
                    .routes
                    .get(&source)
                    .is_some_and(|routes| routes.contains_key(&key))
        })
    }

    pub fn resolve_alert_stop_id(&self, source: Source, stop_id: &str) -> String {
        self.with_registry(|registry| {
            if let Some(revision) = registry.revisions.get(&source) {
                if let Some(canonical) = revision.stop_remap.get(stop_id) {
                    return canonical.to_uppercase();
                }
                let upper = stop_id.to_uppercase();
                if revision.stops.contains_key(&upper) {
                    return upper;
                }
                if let Some(station) = revision.gtfs_stop_to_station.get(&upper) {
                    return station.clone();
                }
                return upper;
            }
            stop_id.to_uppercase()
        })
    }

    pub fn has_stop(&self, source: Source, stop_id: &str) -> bool {
        self.with_registry(|registry| {
            let key = stop_id.to_uppercase();
            registry
                .revisions
                .get(&source)
                .is_some_and(|revision| revision.stops.contains_key(&key))
                || registry
                    .retired
                    .stops
                    .get(&source)
                    .is_some_and(|stops| stops.contains_key(&key))
        })
    }

    pub fn route_color(&self, source: Source, route_id: &str) -> Option<String> {
        self.with_registry(|registry| {
            let key = route_id.to_uppercase();
            registry
                .revisions
                .get(&source)
                .and_then(|revision| revision.routes.get(&key))
                .map(|route| route.color.clone())
                .or_else(|| {
                    registry
                        .retired
                        .routes
                        .get(&source)?
                        .get(&key)
                        .map(|route| route.color.clone())
                })
        })
    }

    pub fn stop(&self, source: Source, stop_id: &str) -> Option<IndexedStop> {
        self.with_registry(|registry| {
            let key = stop_id.to_uppercase();
            registry
                .revisions
                .get(&source)
                .and_then(|revision| revision.stops.get(&key).cloned())
                .or_else(|| {
                    let retired = registry.retired.stops.get(&source)?.get(&key)?;
                    Some(IndexedStop {
                        data: retired.data.clone(),
                        geom: retired.geom.clone(),
                    })
                })
        })
    }

    pub fn route(&self, source: Source, route_id: &str) -> Option<IndexedRoute> {
        self.with_registry(|registry| {
            let key = route_id.to_uppercase();
            registry
                .revisions
                .get(&source)
                .and_then(|revision| revision.routes.get(&key).cloned())
                .or_else(|| {
                    let retired = registry.retired.routes.get(&source)?.get(&key)?;
                    Some(IndexedRoute {
                        color: retired.color.clone(),
                        shape_ids: Vec::new(),
                    })
                })
        })
    }

    fn with_registry<T>(&self, f: impl FnOnce(&NetworkRegistry) -> T) -> T {
        let registry = self.registry.read().unwrap();
        f(&registry)
    }
}

#[cfg(test)]
#[path = "tests/index.rs"]
mod tests;
