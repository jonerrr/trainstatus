use crate::{source::Source, utils::source_snapshot::SourceSnapshot};
use jiff::Timestamp;
use opentelemetry::{
    KeyValue,
    metrics::{Counter, Histogram, Meter},
};
use std::sync::{Arc, OnceLock};

static METRICS: OnceLock<Metrics> = OnceLock::new();
pub fn metrics() -> Option<&'static Metrics> {
    METRICS.get()
}
pub fn initialize(meter: Meter) {
    let _ = METRICS.set(Metrics::new(meter));
}

const HTTP: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1., 2.5, 5., 7.5, 10.,
];
const OPERATION: &[f64] = &[
    0.01, 0.05, 0.1, 0.25, 0.5, 1., 2.5, 5., 10., 30., 60., 120., 300., 600.,
];
const OBSERVATION: &[f64] = &[1., 5., 15., 30., 60., 120., 300., 600., 1800.];
const GAP: &[f64] = &[1., 5., 10., 25., 50., 100., 250., 500., 1000.];

struct AlertSummary {
    count: usize,
    committed_at: Timestamp,
}
pub struct TrajectorySummary {
    pub plans: usize,
    pub render_units: usize,
    pub committed_at: Option<Timestamp>,
}

pub struct Metrics {
    meter: Meter,
    pub operation: Histogram<f64>,
    changed: Counter<u64>,
    pub static_recovery: Counter<u64>,
    observation_age: Histogram<f64>,
    pub trajectory_inputs: Counter<u64>,
    pub continuity_discards: Counter<u64>,
    pub knots_removed: Counter<u64>,
    pub anchor_gap: Histogram<f64>,
    pub server_duration: Histogram<f64>,
    pub client_duration: Histogram<f64>,
    capture_failures: Counter<u64>,
    capture_dropped: Counter<u64>,
    capture_dropped_bytes: Counter<u64>,
    archive_seal_duration: Histogram<f64>,
    archive_sealed_bytes: Counter<u64>,
    archive_pruned_partitions: Counter<u64>,
    archive_cold_reads: Counter<u64>,
    gc_failures: Counter<u64>,
    source_attrs: [[KeyValue; 1]; 3],
    alerts: Arc<SourceSnapshot<AlertSummary>>,
    trajectories: Arc<SourceSnapshot<TrajectorySummary>>,
    // The SDK owns observable callbacks; only their registration needs a guard.
    state: OnceLock<()>,
    capture: OnceLock<()>,
}
fn histogram(
    meter: &Meter,
    name: &'static str,
    unit: &'static str,
    boundaries: &[f64],
) -> Histogram<f64> {
    meter
        .f64_histogram(name)
        .with_unit(unit)
        .with_boundaries(boundaries.to_vec())
        .build()
}
fn source_attrs() -> [[KeyValue; 1]; 3] {
    Source::ALL.map(|source| [KeyValue::new("trainstatus.source", source.as_str())])
}
fn age(now: Timestamp, committed: Timestamp) -> f64 {
    now.duration_since(committed).as_micros().max(0) as f64 / 1_000_000.
}
impl Metrics {
    pub fn new(meter: Meter) -> Self {
        let alerts = Arc::new(SourceSnapshot::<AlertSummary>::new());
        let trajectories = Arc::new(SourceSnapshot::<TrajectorySummary>::new());
        let alert_store = alerts.clone();
        let attrs = source_attrs();
        meter
            .u64_observable_gauge("trainstatus.alerts.entities")
            .with_unit("{alert}")
            .with_callback(move |observer| {
                for source in Source::ALL {
                    if let Some(summary) = alert_store.get(source) {
                        observer.observe(summary.count as u64, &attrs[source.index()]);
                    }
                }
            })
            .build();
        let alert_store = alerts.clone();
        let attrs = source_attrs();
        meter
            .f64_observable_gauge("trainstatus.alerts.snapshot.age")
            .with_unit("s")
            .with_callback(move |observer| {
                let now = Timestamp::now();
                for source in Source::ALL {
                    if let Some(summary) = alert_store.get(source) {
                        observer.observe(age(now, summary.committed_at), &attrs[source.index()]);
                    }
                }
            })
            .build();
        let trajectory_store = trajectories.clone();
        let attrs = source_attrs();
        meter
            .u64_observable_gauge("trainstatus.trajectory.entities")
            .with_unit("{entity}")
            .with_callback(move |observer| {
                for source in Source::ALL {
                    if let Some(summary) = trajectory_store.get(source) {
                        for (entity, count) in [
                            ("plan", summary.plans),
                            ("render_unit", summary.render_units),
                        ] {
                            observer.observe(
                                count as u64,
                                &[
                                    attrs[source.index()][0].clone(),
                                    KeyValue::new("trainstatus.entity", entity),
                                ],
                            );
                        }
                    }
                }
            })
            .build();
        let trajectory_store = trajectories.clone();
        let attrs = source_attrs();
        meter
            .f64_observable_gauge("trainstatus.trajectory.snapshot.age")
            .with_unit("s")
            .with_callback(move |observer| {
                let now = Timestamp::now();
                for source in Source::ALL {
                    if let Some(summary) = trajectory_store.get(source)
                        && let Some(committed) = summary.committed_at
                    {
                        observer.observe(age(now, committed), &attrs[source.index()]);
                    }
                }
            })
            .build();
        Self {
            operation: histogram(&meter, "trainstatus.operation.duration", "s", OPERATION),
            changed: meter
                .u64_counter("trainstatus.realtime.changed")
                .with_unit("{entity}")
                .build(),
            static_recovery: meter
                .u64_counter("trainstatus.realtime.static_recovery")
                .with_unit("{recovery}")
                .build(),
            observation_age: histogram(
                &meter,
                "trainstatus.live.vehicle_observation.age",
                "s",
                OBSERVATION,
            ),
            trajectory_inputs: meter
                .u64_counter("trainstatus.trajectory.inputs")
                .with_unit("{trip}")
                .build(),
            continuity_discards: meter
                .u64_counter("trainstatus.trajectory.continuity.discards")
                .with_unit("{discard}")
                .build(),
            knots_removed: meter
                .u64_counter("trainstatus.trajectory.knots.removed")
                .with_unit("{knot}")
                .build(),
            anchor_gap: histogram(&meter, "trainstatus.trajectory.live_anchor.gap", "m", GAP),
            server_duration: histogram(&meter, "http.server.request.duration", "s", HTTP),
            client_duration: histogram(&meter, "http.client.request.duration", "s", HTTP),
            capture_failures: meter
                .u64_counter("trainstatus.capture.failures")
                .with_unit("{attempt}")
                .build(),
            capture_dropped: meter
                .u64_counter("trainstatus.capture.dropped")
                .with_unit("{event}")
                .build(),
            capture_dropped_bytes: meter
                .u64_counter("trainstatus.capture.dropped_bytes")
                .with_unit("By")
                .build(),
            archive_seal_duration: histogram(
                &meter,
                "trainstatus.archive.seal.duration",
                "s",
                OPERATION,
            ),
            archive_sealed_bytes: meter
                .u64_counter("trainstatus.archive.sealed_bytes")
                .with_unit("By")
                .build(),
            archive_pruned_partitions: meter
                .u64_counter("trainstatus.archive.pruned_partitions")
                .with_unit("{partition}")
                .build(),
            archive_cold_reads: meter
                .u64_counter("trainstatus.archive.cold_reads")
                .with_unit("{read}")
                .build(),
            gc_failures: meter
                .u64_counter("trainstatus.operations.gc.failures")
                .with_unit("{failure}")
                .build(),
            meter,
            source_attrs: source_attrs(),
            alerts,
            trajectories,
            state: OnceLock::new(),
            capture: OnceLock::new(),
        }
    }
    pub fn record_capture_failure(
        &self,
        source: Source,
        stream: crate::recording::format::StreamKind,
        stage: crate::recording::format::FailureStage,
    ) {
        self.capture_failures.add(
            1,
            &[
                self.source_attrs[source.index()][0].clone(),
                KeyValue::new("trainstatus.capture.stream", stream.as_str()),
                KeyValue::new("trainstatus.capture.stage", stage.as_str()),
            ],
        );
    }
    pub fn record_capture_drop(
        &self,
        source: Source,
        reason: crate::recording::format::GapReason,
        bytes: u64,
    ) {
        let attrs = [
            self.source_attrs[source.index()][0].clone(),
            KeyValue::new("trainstatus.reason", reason.as_str()),
        ];
        self.capture_dropped.add(1, &attrs);
        self.capture_dropped_bytes.add(bytes, &attrs);
    }
    pub fn record_archive_seal(
        &self,
        source: Source,
        outcome: &'static str,
        duration_secs: f64,
        bytes: u64,
    ) {
        self.archive_seal_duration.record(
            duration_secs,
            &[
                self.source_attrs[source.index()][0].clone(),
                KeyValue::new("trainstatus.outcome", outcome),
            ],
        );
        if bytes > 0 {
            self.archive_sealed_bytes.add(bytes, self.attrs(source));
        }
    }
    pub fn record_archive_pruned(&self, source: Source, count: u64) {
        if count > 0 {
            self.archive_pruned_partitions
                .add(count, self.attrs(source));
        }
    }
    pub fn record_archive_cold_read(&self, source: Source, outcome: &'static str) {
        self.archive_cold_reads.add(
            1,
            &[
                self.source_attrs[source.index()][0].clone(),
                KeyValue::new("trainstatus.outcome", outcome),
            ],
        );
    }
    pub fn record_operations_gc_failure(&self, source: Source) {
        self.gc_failures.add(1, self.attrs(source));
    }
    pub fn attrs(&self, source: Source) -> &[KeyValue; 1] {
        &self.source_attrs[source.index()]
    }
    pub fn committed(&self, snapshot: &crate::operations::ingestor::SourceSnapshot) {
        let source = self.source_attrs[snapshot.source.index()][0].clone();
        let changes = snapshot.changes;
        for (entity, count) in [
            ("trip", changes.trips),
            ("stop_time", changes.stop_times),
            ("vehicle_observation", changes.positions),
            ("resolved_shape", changes.resolved_shapes),
        ] {
            self.changed.add(
                count as u64,
                &[source.clone(), KeyValue::new("trainstatus.entity", entity)],
            );
        }
        for observation in &snapshot.positions {
            self.observation_age.record(
                age(snapshot.committed_at, observation.updated_at),
                self.attrs(snapshot.source),
            );
        }
    }
    pub fn alerts_published(&self, source: Source, count: usize) {
        self.alerts.replace(
            source,
            AlertSummary {
                count,
                committed_at: Timestamp::now(),
            },
        );
    }
    pub fn trajectory_published(&self, source: Source, summary: TrajectorySummary) {
        self.trajectories.replace(source, summary);
    }
    pub fn continuity(
        &self,
        source: Source,
        stats: &crate::trajectory::continuity::ContinuityStatsBatch,
    ) {
        let attr = self.attrs(source)[0].clone();
        for (reason, count) in [
            ("stale_prev_state", stats.stale_prev_state_discarded),
            ("backward_gap", stats.backward_gap_discarded),
            ("forward_jump", stats.forward_jump_discarded),
        ] {
            self.continuity_discards.add(
                count as u64,
                &[attr.clone(), KeyValue::new("trainstatus.reason", reason)],
            );
        }
        for (reason, count) in [
            ("pre_anchor", stats.pre_anchor_knots_dropped),
            ("backtracking", stats.backtracking_knots_removed),
        ] {
            self.knots_removed.add(
                count,
                &[attr.clone(), KeyValue::new("trainstatus.reason", reason)],
            );
        }
    }
    fn register_state(
        &self,
        live: crate::operations::live::LiveSnapshots,
        network: crate::network::index::NetworkIndex,
    ) {
        self.state.get_or_init(|| {
            let attrs = source_attrs();
            let ready_live = live.clone();
            self.meter
                .u64_observable_gauge("trainstatus.live.ready")
                .with_unit("1")
                .with_callback(move |observer| {
                    for source in Source::ALL {
                        observer.observe(
                            u64::from(ready_live.get(source).is_some()),
                            &attrs[source.index()],
                        );
                    }
                })
                .build();
            let attrs = source_attrs();
            let count_live = live.clone();
            self.meter
                .u64_observable_gauge("trainstatus.live.entities")
                .with_unit("{entity}")
                .with_callback(move |observer| {
                    for source in Source::ALL {
                        if let Some(snapshot) = count_live.get(source) {
                            let located = snapshot
                                .positions
                                .iter()
                                .filter(|p| p.geom.is_some())
                                .count();
                            let linked = snapshot
                                .positions
                                .iter()
                                .filter(|p| p.trip_id.is_some())
                                .count();
                            for (entity, count) in [
                                ("trip", snapshot.trips.len()),
                                ("stop_time", snapshot.stop_times.len()),
                                ("vehicle_observation", snapshot.positions.len()),
                                ("located_vehicle", located),
                                ("linked_vehicle", linked),
                            ] {
                                observer.observe(
                                    count as u64,
                                    &[
                                        attrs[source.index()][0].clone(),
                                        KeyValue::new("trainstatus.entity", entity),
                                    ],
                                );
                            }
                        }
                    }
                })
                .build();
            let attrs = source_attrs();
            self.meter
                .f64_observable_gauge("trainstatus.live.snapshot.age")
                .with_unit("s")
                .with_callback(move |observer| {
                    let now = Timestamp::now();
                    for source in Source::ALL {
                        if let Some(snapshot) = live.get(source) {
                            observer
                                .observe(age(now, snapshot.committed_at), &attrs[source.index()]);
                        }
                    }
                })
                .build();
            let attrs = source_attrs();
            self.meter
                .u64_observable_gauge("trainstatus.static.entities")
                .with_unit("{entity}")
                .with_callback(move |observer| {
                    for source in Source::ALL {
                        if let Some(revision) = network.get(source) {
                            for (entity, count) in [
                                ("route", revision.routes.len()),
                                ("stop", revision.stops.len()),
                                ("shape", revision.shapes.len()),
                            ] {
                                observer.observe(
                                    count as u64,
                                    &[
                                        attrs[source.index()][0].clone(),
                                        KeyValue::new("trainstatus.entity", entity),
                                    ],
                                );
                            }
                        }
                    }
                })
                .build();
        });
    }
    fn register_capture(&self, handle: Arc<crate::recording::runtime::CaptureTelemetry>) {
        self.capture.get_or_init(|| {
            let status_handle = handle.clone();
            self.meter
                .u64_observable_gauge("trainstatus.capture.status")
                .with_unit("1")
                .with_callback(move |observer| {
                    observer.observe(
                        u64::from(status_handle.is_active()),
                        &[
                            KeyValue::new(
                                "trainstatus.capture.mode",
                                status_handle.mode().as_str(),
                            ),
                            KeyValue::new(
                                "trainstatus.capture.reason",
                                status_handle.reason().as_str(),
                            ),
                        ],
                    );
                })
                .build();
            let age_handle = handle.clone();
            self.meter
                .f64_observable_gauge("trainstatus.capture.last_event.age")
                .with_unit("s")
                .with_callback(move |observer| {
                    if let Some(last) = age_handle.last_event_at() {
                        observer.observe(age(Timestamp::now(), last), &[]);
                    }
                })
                .build();
            let queue_handle = handle.clone();
            self.meter
                .u64_observable_gauge("trainstatus.capture.queue_bytes")
                .with_unit("By")
                .with_callback(move |observer| {
                    observer.observe(queue_handle.queue_bytes(), &[]);
                })
                .build();
            let disk_handle = handle.clone();
            self.meter
                .u64_observable_gauge("trainstatus.capture.disk_remaining_bytes")
                .with_unit("By")
                .with_callback(move |observer| {
                    observer.observe(disk_handle.disk_remaining_bytes(), &[]);
                })
                .build();
            self.meter
                .u64_observable_gauge("trainstatus.capture.seal_backlog")
                .with_unit("{segment}")
                .with_callback(move |observer| {
                    observer.observe(handle.seal_backlog(), &[]);
                })
                .build();
        });
    }
}
pub fn register_state(
    live: crate::operations::live::LiveSnapshots,
    network: crate::network::index::NetworkIndex,
) {
    if let Some(metrics) = metrics() {
        metrics.register_state(live, network);
    }
}
pub fn register_capture(handle: Arc<crate::recording::runtime::CaptureTelemetry>) {
    if let Some(metrics) = metrics() {
        metrics.register_capture(handle);
    }
}
