//! Preparation and replay of source-specialized accepted poll changes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::utils::clock::trunc_micros;
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::active::{ArchivedRun, ShapeBinding, choose_shapes};
use super::identity::RunId;
use super::ingestor::{IngestionChanges, ProviderPollRejected};
use super::native_state::State;
use super::native_types::{
    FrozenVisit, Observation, Run, RunGeometry, RunMetadata, RunSample, SourceSpec, Visit,
};
use super::samples::{PointE7, SamplePageCodec, SampleRead, SampleSeal, SampleSeries, SampleStore};
use super::source::{CollectedObservation, CollectedVisit};
use super::types::{
    position::VehicleObservation,
    trip::{StopVisit, TripRun},
};
use crate::network::assets::ShapeAssets;
use crate::network::index::NetworkRevision;
use crate::storage::content::ContentId;

pub struct Prepared<S: SourceSpec> {
    pub trips: Vec<TripRun>,
    pub visits: Vec<StopVisit>,
    pub positions: Vec<VehicleObservation>,
    pub delta: Delta<S>,
    pub changes: IngestionChanges,
    pub bindings: HashMap<String, ContentId>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S::Trip: Serialize, S::Visit: Serialize",
    deserialize = "S::Trip: DeserializeOwned, S::Visit: DeserializeOwned"
))]
pub struct RunDelta<S: SourceSpec> {
    pub id: RunId,
    pub metadata: Option<RunMetadata<S>>,
    pub visits: Vec<Visit<S>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub frozen_visits: Vec<FrozenVisit>,
    pub geometry: Option<RunGeometry>,
}

/// Baselines are transient; the journal carries exact archive references instead.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(bound(
    serialize = "S::Trip: Serialize, S::Visit: Serialize, S::Position: Serialize, S::Sample: Serialize",
    deserialize = "S::Trip: DeserializeOwned, S::Visit: DeserializeOwned, S::Position: DeserializeOwned, S::Sample: DeserializeOwned"
))]
pub struct Delta<S: SourceSpec> {
    #[serde(skip)]
    pub shadows: Vec<Run<S>>,
    #[serde(skip)]
    pub sample_baselines: Vec<(RunId, SampleSeries<S>)>,
    pub runs: Vec<RunDelta<S>>,
    pub positions: Vec<Observation<S>>,
    pub samples: Vec<(RunId, RunSample<S>)>,
    pub seals: Vec<SampleSeal<S>>,
}

impl<S: SourceSpec> Delta<S> {
    pub fn restore_shadows(&mut self, archived: &[ArchivedRun]) -> Result<()> {
        let mut runs = Vec::with_capacity(archived.len());
        let mut series_list = Vec::with_capacity(archived.len());
        let mut ids = HashSet::new();
        for shadow in archived {
            let id = shadow.trip.id;
            ensure!(ids.insert(id), "duplicate shadow run");
            runs.push(Run::<S>::from_archived(shadow)?);
            series_list.push((id, S::series_from_edge(shadow.samples.clone())?));
        }
        self.shadows = runs;
        self.sample_baselines = series_list;
        Ok(())
    }

    pub fn verify(&self) -> Result<()> {
        let mut ids = HashSet::new();
        for run in &self.shadows {
            ensure!(ids.insert(run.id), "duplicate shadow run");
            ensure!(
                run.visits
                    .iter()
                    .all(|(sequence, visit)| *sequence == visit.stop_sequence),
                "shadow visit sequence mismatch"
            );
        }
        ids.clear();
        for change in &self.runs {
            ensure!(ids.insert(change.id), "duplicate run delta");
            let mut sequences = HashSet::new();
            ensure!(
                change
                    .visits
                    .iter()
                    .all(|visit| sequences.insert(visit.stop_sequence)),
                "duplicate visit delta"
            );
            ensure!(
                change
                    .frozen_visits
                    .iter()
                    .all(|frozen| sequences.insert(frozen.stop_sequence)),
                "duplicate or conflicting frozen visit sequence"
            );
        }
        let mut vehicles = HashSet::new();
        ensure!(
            self.positions
                .iter()
                .all(|position| vehicles.insert(&position.vehicle_id)),
            "duplicate observation delta"
        );
        for (_, sample) in &self.samples {
            if let Some(point) = sample.point {
                point.validate()?;
            }
        }
        Ok(())
    }

    pub fn validate(&self, state: &State<S>) -> Result<()> {
        self.verify()?;
        let shadows: HashSet<_> = self.shadows.iter().map(|run| run.id).collect();
        // Eviction is not journaled. Replay can already hold the predecessor of
        // an archived baseline, in which case that hot predecessor wins.
        for change in &self.runs {
            let exists = state.runs.contains_key(&change.id) || shadows.contains(&change.id);
            ensure!(
                exists || (change.metadata.is_some() && change.geometry.is_some()),
                "new run delta lacks metadata or geometry"
            );
            ensure!(
                exists || change.frozen_visits.is_empty(),
                "new run delta cannot contain frozen visits"
            );
        }
        Ok(())
    }

    /// A validated commit applies without allocation-heavy aggregate replacement or IO.
    pub fn apply(self, state: &mut State<S>, store: &SampleStore) {
        for run in self.shadows {
            state.runs.entry(run.id).or_insert(run);
        }
        for mut change in self.runs {
            let run = match state.runs.entry(change.id) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => entry.insert(Run {
                    id: change.id,
                    metadata: change.metadata.take().expect("validated new run metadata"),
                    geometry: change.geometry.take().expect("validated new run geometry"),
                    visits: BTreeMap::new(),
                    bounds: None,
                }),
            };
            if let Some(metadata) = change.metadata {
                run.metadata = metadata;
            }
            if let Some(geometry) = change.geometry {
                run.geometry = geometry;
            }
            if !change.visits.is_empty() || !change.frozen_visits.is_empty() {
                for visit in change.visits {
                    run.visits.insert(visit.stop_sequence, visit);
                }
                for frozen in change.frozen_visits {
                    if let Some(visit) = run.visits.get_mut(&frozen.stop_sequence) {
                        visit.last_seen_at = Some(frozen.last_seen_at);
                    }
                }
                run.refresh_bounds();
            }
        }
        for position in self.positions {
            state
                .positions
                .insert(position.vehicle_id.clone(), position);
        }
        for (id, series) in self.sample_baselines {
            store.track_series(&series);
            state.samples.entry(id).or_insert_with(|| Arc::new(series));
        }
        for (id, sample) in self.samples {
            Arc::make_mut(state.samples.entry(id).or_default()).insert(sample);
        }
        for seal in self.seals {
            store.apply_seal(
                Arc::make_mut(state.samples.entry(seal.run).or_default()),
                seal,
            );
        }
    }
}

pub fn prepare<S: SamplePageCodec>(
    state: &State<S>,
    history: SampleRead<'_, S>,
    inputs: &[(TripRun, Vec<CollectedVisit>)],
    positions: Vec<CollectedObservation>,
    revision: &NetworkRevision,
    shadows: &HashMap<RunId, ArchivedRun>,
    assets: &ShapeAssets,
) -> Result<Prepared<S>> {
    let SampleRead {
        series: samples,
        store: sample_store,
    } = history;
    ensure!(revision.source == S::SOURCE, "network source mismatch");
    let mut delta = Delta {
        shadows: Vec::new(),
        sample_baselines: Vec::new(),
        runs: Vec::new(),
        positions: Vec::new(),
        samples: Vec::new(),
        seals: Vec::new(),
    };
    let mut changes = IngestionChanges::default();
    let mut baselines = HashMap::new();
    let mut samples_seen = HashSet::new();
    for (id, shadow) in shadows {
        if state.runs.contains_key(id) {
            continue;
        }
        ensure!(shadow.trip.id == *id, "shadow run id mismatch");
        let run = Run::<S>::from_archived(shadow)?;
        delta
            .sample_baselines
            .push((*id, S::series_from_edge(shadow.samples.clone())?));
        baselines.insert(*id, delta.shadows.len());
        delta.shadows.push(run);
    }
    let mut candidates: HashMap<RunId, Run<S>> = HashMap::new();
    let mut trip_order = Vec::with_capacity(inputs.len());
    for (trip, _) in inputs {
        let mut candidate = Run::<S>::from_trip(trip.clone())?;
        let prior = candidates
            .get(&trip.id)
            .or_else(|| state.runs.get(&trip.id))
            .or_else(|| baselines.get(&trip.id).map(|index| &delta.shadows[*index]));
        if let Some(prior) = prior {
            if candidate.geometry.is_empty()
                || candidate
                    .geometry
                    .provider_ids()
                    .eq(prior.geometry.provider_ids())
            {
                candidate.geometry.clone_from(&prior.geometry);
            }
            candidate.metadata.partition_date = prior.metadata.partition_date;
        }
        if !candidates.contains_key(&trip.id) {
            trip_order.push(trip.id);
        }
        candidates.insert(trip.id, candidate);
    }
    let mut stops = Vec::new();
    let mut seen = HashMap::new();
    for (trip, visits) in inputs {
        for visit in visits {
            let mut visit = visit.clone().with_trip_id(trip.id);
            visit.stop_id = visit.stop_id.to_uppercase();
            visit.arrival = trunc_micros(visit.arrival);
            visit.departure = trunc_micros(visit.departure);
            visit.updated_at = trunc_micros(visit.updated_at);
            let _ = Visit::<S>::from_edge(visit.clone(), trip.id, trip.updated_at)?;
            match seen.entry((trip.id, visit.stop_sequence)) {
                std::collections::hash_map::Entry::Occupied(entry) => {
                    if entry.get() != &visit {
                        return Err(ProviderPollRejected("Conflicting visit sequence").into());
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(visit.clone());
                    stops.push(visit);
                }
            }
        }
    }
    let mut stops_by_run: HashMap<RunId, Vec<&StopVisit>> = HashMap::new();
    for stop in &stops {
        stops_by_run.entry(stop.trip_id).or_default().push(stop);
    }
    let mut trips: Vec<_> = trip_order
        .iter()
        .map(|id| candidates[id].to_trip())
        .collect();
    for (id, shape) in choose_shapes(&trips, &stops, revision)? {
        if let Some(candidate) = candidates.get_mut(&id)
            && candidate.geometry.is_empty()
        {
            candidate.geometry = RunGeometry::Unresolved(vec![shape]);
            changes.resolved_shapes += 1;
        }
    }
    for candidate in candidates.values_mut() {
        if let RunGeometry::Unresolved(ids) = &candidate.geometry
            && !ids.is_empty()
        {
            let mut bindings = Vec::with_capacity(ids.len());
            for provider in ids {
                let asset_id = if let Some(asset) = revision.shapes.asset_id(provider) {
                    Some(asset)
                } else {
                    revision
                        .shape(provider)?
                        .map(|geometry| assets.put(&geometry))
                        .transpose()?
                };
                let Some(asset_id) = asset_id else { break };
                bindings.push(ShapeBinding {
                    provider_shape_id: provider.clone(),
                    asset_id,
                });
            }
            if bindings.len() == ids.len() {
                candidate.geometry = RunGeometry::Accepted(bindings);
            }
        }
    }
    let mut live_bindings = HashMap::new();
    for trip in &mut trips {
        let geometry = &candidates[&trip.id].geometry;
        trip.shape_ids = match geometry {
            RunGeometry::Unresolved(_) => Vec::new(),
            RunGeometry::Accepted(bindings) => bindings
                .iter()
                .map(|binding| {
                    let alias = binding.alias();
                    live_bindings.insert(alias.clone(), binding.asset_id);
                    alias
                })
                .collect(),
        };
    }
    let trip_payloads: HashMap<RunId, S::Trip> = candidates
        .iter()
        .map(|(&id, run)| (id, run.metadata.data.clone()))
        .collect();
    for (id, candidate) in candidates {
        let prior = state
            .runs
            .get(&id)
            .or_else(|| baselines.get(&id).map(|index| &delta.shadows[*index]));
        let metadata_changed = prior.is_none_or(|run| run.metadata != candidate.metadata);
        if metadata_changed
            || prior.is_none_or(|run| {
                !run.geometry
                    .provider_ids()
                    .eq(candidate.geometry.provider_ids())
            })
        {
            changes.trips += 1;
        }
        let geometry_changed = prior.is_none_or(|run| run.geometry != candidate.geometry);
        let mut present_sequences = HashSet::new();
        let mut changed_visits = Vec::new();
        for stop in stops_by_run.get(&id).into_iter().flatten() {
            let visit = Visit::<S>::from_edge((*stop).clone(), id, candidate.metadata.updated_at)?;
            present_sequences.insert(visit.stop_sequence);
            if prior.and_then(|run| run.visits.get(&visit.stop_sequence)) != Some(&visit) {
                changes.stop_times += 1;
                changed_visits.push(visit);
            }
        }
        let mut frozen_visits = Vec::new();
        if let Some(prior) = prior {
            for (&sequence, old_visit) in &prior.visits {
                if !present_sequences.contains(&sequence) && old_visit.last_seen_at.is_none() {
                    frozen_visits.push(FrozenVisit {
                        stop_sequence: sequence,
                        last_seen_at: prior.metadata.updated_at,
                    });
                }
            }
            frozen_visits.sort_unstable_by_key(|visit| visit.stop_sequence);
        }
        if metadata_changed
            || !changed_visits.is_empty()
            || !frozen_visits.is_empty()
            || geometry_changed
        {
            delta.runs.push(RunDelta {
                id,
                metadata: metadata_changed.then_some(candidate.metadata),
                visits: changed_visits,
                frozen_visits,
                geometry: geometry_changed.then_some(candidate.geometry),
            });
        }
    }
    let mut unique = HashMap::new();
    for mut position in positions {
        position.updated_at = trunc_micros(position.updated_at);
        position.stop_id = position.stop_id.map(|stop| stop.to_uppercase());
        if let Some(geo::Geometry::Point(point)) = position.geom.as_ref().map(|geom| &geom.0)
            && PointE7::from_point(*point).is_none()
        {
            tracing::warn!(source = %S::SOURCE, "discarding invalid vehicle coordinates");
            position.geom = None;
        }
        let position = Observation::<S>::from_collected(position)?;
        match unique.entry(position.vehicle_id.clone()) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let old: &Observation<S> = entry.get();
                if position.updated_at > old.updated_at {
                    entry.insert(position);
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(position);
            }
        }
    }
    let mut unique: Vec<_> = unique.into_values().collect();
    unique.sort_by(|a, b| a.vehicle_id.cmp(&b.vehicle_id));
    let mut live_positions = Vec::with_capacity(unique.len());
    for mut position in unique {
        let prior = state.positions.get(&position.vehicle_id);
        if let Some(existing) = prior {
            if position.updated_at < existing.updated_at {
                live_positions.push(existing.clone().into_edge());
                continue;
            }
            if position.updated_at == existing.updated_at {
                position.geom.clone_from(&existing.geom);
            }
        }
        if prior != Some(&position) {
            changes.positions += 1;
            delta.positions.push(position.clone());
        }
        if let Some(run) = position.run {
            let id = run.id;
            let series = samples.get(&id).map(Arc::as_ref).or_else(|| {
                baselines
                    .get(&id)
                    .map(|&index| &delta.sample_baselines[index].1)
            });
            let exists = series
                .map(|series| sample_store.contains(series, position.updated_at))
                .transpose()?
                .unwrap_or(false);
            if !exists && samples_seen.insert((id, position.updated_at)) {
                let point = match position.geom.as_ref().map(|geom| &geom.0) {
                    Some(geo::Geometry::Point(point)) => PointE7::from_point(*point),
                    _ => None,
                };
                let trip_data = trip_payloads
                    .get(&id)
                    .or_else(|| state.runs.get(&id).map(|run| &run.metadata.data))
                    .or_else(|| {
                        baselines
                            .get(&id)
                            .map(|&index| &delta.shadows[index].metadata.data)
                    });
                let data = S::sample_from_observation(&position, trip_data);
                delta.samples.push((
                    id,
                    RunSample {
                        observed_at: position.updated_at,
                        point,
                        vehicle_id: position.vehicle_id.clone(),
                        stop_id: position.stop_id.clone(),
                        data,
                    },
                ));
            }
        }
        live_positions.push(position.into_edge());
    }
    let sample_baselines = delta
        .sample_baselines
        .iter()
        .map(|(id, series)| (*id, series))
        .collect();
    delta.seals = sample_store.prepare_seals(samples, &sample_baselines, &delta.samples)?;
    delta.validate(state)?;
    Ok(Prepared {
        trips,
        visits: stops,
        positions: live_positions,
        delta,
        changes,
        bindings: live_bindings,
    })
}
