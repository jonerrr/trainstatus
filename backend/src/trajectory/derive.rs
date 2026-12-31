use std::{borrow::Borrow, collections::HashMap, sync::Arc};

use jiff::SignedDuration;
use opentelemetry::KeyValue;

use super::{
    cache::TrajectoryCache,
    calculator::{TrajectoryCalculator, compute_trajectory},
    continuity::ContinuityStatsBatch,
    render_units::build_trip_render,
    snapshot::snapshot_from_persisted_trip,
    types::{HotSnapshot, TrajectoryConfig, VehicleLocations},
};
use crate::operations::{
    ingestor::SourceSnapshot,
    types::{position::VehicleObservation, trip::StopVisit},
};
use crate::telemetry::metrics;

/// CPU derivation has no stores or database handle. Scheduling and publication
/// belong to the source engine, which supplies only committed snapshots.
#[derive(Clone)]
pub struct TrajectoryDeriver {
    _engine: Arc<TrajectoryCalculator>,
    cache: Arc<TrajectoryCache>,
}

impl TrajectoryDeriver {
    pub fn new(engine: Arc<TrajectoryCalculator>, cache: Arc<TrajectoryCache>) -> Self {
        Self {
            _engine: engine,
            cache,
        }
    }

    pub async fn derive(
        &self,
        snapshot: impl Borrow<SourceSnapshot>,
    ) -> anyhow::Result<HotSnapshot> {
        let started = std::time::Instant::now();
        let snapshot = snapshot.borrow();
        let source = snapshot.source;
        anyhow::ensure!(
            snapshot.network_revision.source == source,
            "Static revision belongs to another source"
        );
        tracing::debug!(
            { trainstatus.source = source.as_str(), trainstatus.trips = snapshot.trips.len() },
            "deriving trajectories from committed snapshot"
        );
        let at = snapshot.committed_at;
        let previous = self.cache.get_hot(source).await;
        let cache = self.cache.clone();
        let trips = snapshot.trips.clone();
        let stop_times = snapshot.stop_times.clone();
        let positions = snapshot.positions.clone();
        let revision = snapshot.network_revision.clone();

        tokio::task::spawn_blocking(move || {
            let mut stops: HashMap<crate::operations::identity::RunId, Vec<StopVisit>> =
                HashMap::new();
            let mut pos_by_trip: HashMap<
                crate::operations::identity::RunId,
                Vec<VehicleObservation>,
            > = HashMap::new();
            for stop in stop_times {
                stops.entry(stop.trip_id).or_default().push(stop);
            }
            for position in positions {
                if let Some(id) = position.trip_id {
                    pos_by_trip.entry(id).or_default().push(position);
                }
            }
            let config = TrajectoryConfig::for_source(source);
            let max_history_age = SignedDuration::from_secs(super::gps::HISTORY_AGE_S as i64);
            let mut hot = HotSnapshot {
                generated_at: at,
                committed_at: Some(at),
                trips: Vec::new(),
                plans: HashMap::new(),
                gps_history: HashMap::new(),
                encoded: Arc::new(std::sync::OnceLock::new()),
            };
            let mut stats = ContinuityStatsBatch::default();
            let mut trip_successes = 0usize;
            let mut trip_errors = 0usize;

            for trip in &trips {
                let trip_stops = stops.remove(&trip.id).unwrap_or_default();
                let trip_positions = pos_by_trip.remove(&trip.id).unwrap_or_default();
                let prev = previous
                    .as_ref()
                    .and_then(|hot| hot.plans.get(&trip.id).map(Arc::as_ref));
                let history = previous
                    .as_ref()
                    .and_then(|hot| hot.gps_history.get(&trip.id));

                let result = (|| {
                    let (mut input, shape_geom) = snapshot_from_persisted_trip(
                        trip,
                        trip_stops,
                        trip_positions,
                        &revision,
                        &cache,
                        at,
                    )?;
                    // Positions are WGS84 observations, independent of shape changes.
                    if let VehicleLocations::Live(positions) = &mut input.locations {
                        if let Some(history) = history {
                            for old in history {
                                if !positions.iter().any(|p| {
                                    p.updated_at == old.updated_at && p.vehicle_id == old.vehicle_id
                                }) {
                                    positions.push(old.clone());
                                }
                            }
                        }
                        positions.retain(|p| {
                            let age = at.duration_since(p.updated_at);
                            p.geom.is_some()
                                && age >= SignedDuration::ZERO
                                && age <= max_history_age
                        });
                        positions.sort_by_key(|p| p.updated_at);
                        if positions.len() > 8 {
                            positions.drain(..positions.len() - 8);
                        }
                    }
                    let compatible = prev.filter(|p| p.shape.key == input.shape_key);
                    let computed =
                        compute_trajectory(source, &input, compatible, &shape_geom, &config)?;
                    let render = build_trip_render(source, &input, &computed.trajectory);
                    Ok::<_, anyhow::Error>((
                        trip.id,
                        computed,
                        render,
                        compatible.is_some(),
                        match input.locations {
                            VehicleLocations::Live(positions) => positions,
                            VehicleLocations::Historical(_) => Vec::new(),
                        },
                    ))
                })();

                match result {
                    Ok((id, computed, render, had_prev, positions)) => {
                        trip_successes += 1;
                        if let (Some(m), Some(gap)) = (
                            metrics::metrics(),
                            computed.continuity_stats.live_anchor_gap_m,
                        ) {
                            m.anchor_gap.record(gap, m.attrs(source));
                        }
                        stats.record(computed.continuity_stats, had_prev);
                        hot.plans.insert(id, render.trajectory.clone());
                        hot.gps_history.insert(id, positions);
                        hot.trips.push(render);
                    }
                    Err(error) => {
                        trip_errors += 1;
                        tracing::debug!(
                            { trainstatus.source = source.as_str(), trainstatus.trip.id = %trip.id, error.message = %format_args!("{error:#}") },
                            "skipping invalid trajectory input"
                        );
                    }
                }
            }

            if let Some(m) = metrics::metrics() {
                let base = m.attrs(source)[0].clone();
                if trip_successes > 0 {
                    m.trajectory_inputs.add(
                        trip_successes as u64,
                        &[
                            base.clone(),
                            KeyValue::new("trainstatus.outcome", "success"),
                        ],
                    );
                }
                if trip_errors > 0 {
                    m.trajectory_inputs.add(
                        trip_errors as u64,
                        &[base, KeyValue::new("trainstatus.outcome", "error")],
                    );
                }
            }

            hot.trips.sort_by(|a, b| a.trip_id.cmp(&b.trip_id));
            if let Some(m) = metrics::metrics() {
                m.continuity(source, &stats);
            }
            stats.log_summary(source.as_str());
            tracing::debug!(
                { trainstatus.source = source.as_str(), elapsed_ms = started.elapsed().as_millis(), trainstatus.render_units = hot.render_unit_count() },
                "trajectory derivation completed"
            );
            Ok(hot)
        })
        .await?
    }
}
