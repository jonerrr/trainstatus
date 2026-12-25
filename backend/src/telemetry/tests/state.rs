use crate::{
    source::Source,
    telemetry::metrics::{Metrics, TrajectorySummary},
};
use opentelemetry::metrics::MeterProvider;
use opentelemetry_sdk::metrics::{
    InMemoryMetricExporter, SdkMeterProvider,
    data::{AggregatedMetrics, MetricData, ResourceMetrics},
};

fn values(exports: &[ResourceMetrics], name: &str) -> Vec<f64> {
    exports
        .iter()
        .flat_map(|r| r.scope_metrics())
        .flat_map(|s| s.metrics())
        .filter(|m| m.name() == name)
        .flat_map(|m| match m.data() {
            AggregatedMetrics::U64(MetricData::Gauge(g)) => g
                .data_points()
                .map(|p| p.value() as f64)
                .collect::<Vec<_>>(),
            AggregatedMetrics::F64(MetricData::Gauge(g)) => {
                g.data_points().map(|p| p.value()).collect()
            }
            _ => panic!("expected gauge"),
        })
        .collect()
}
#[test]
fn unpublished_summaries_are_absent_and_empty_publications_are_zero() {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter.clone())
        .build();
    let metrics = Metrics::new(provider.meter("summary-check"));
    provider.force_flush().unwrap();
    let before = exporter.get_finished_metrics().unwrap();
    assert!(values(&before, "trainstatus.alerts.entities").is_empty());
    assert!(values(&before, "trainstatus.trajectory.entities").is_empty());
    metrics.alerts_published(Source::MtaSubway, 2);
    metrics.trajectory_published(
        Source::MtaSubway,
        TrajectorySummary {
            plans: 1,
            render_units: 3,
            committed_at: Some(jiff::Timestamp::now() - jiff::SignedDuration::from_secs(60)),
        },
    );
    exporter.reset();
    provider.force_flush().unwrap();
    let published = exporter.get_finished_metrics().unwrap();
    assert_eq!(values(&published, "trainstatus.alerts.entities"), vec![2.]);
    let mut counts = values(&published, "trainstatus.trajectory.entities");
    counts.sort_by(f64::total_cmp);
    assert_eq!(counts, vec![1., 3.]);
    assert!(values(&published, "trainstatus.trajectory.snapshot.age")[0] >= 60.);
    metrics.alerts_published(Source::MtaSubway, 0);
    metrics.trajectory_published(
        Source::MtaSubway,
        TrajectorySummary {
            plans: 0,
            render_units: 0,
            committed_at: None,
        },
    );
    exporter.reset();
    provider.force_flush().unwrap();
    let empty = exporter.get_finished_metrics().unwrap();
    assert_eq!(values(&empty, "trainstatus.alerts.entities"), vec![0.]);
    assert_eq!(
        values(&empty, "trainstatus.trajectory.entities"),
        vec![0., 0.]
    );
    assert!(values(&empty, "trainstatus.trajectory.snapshot.age").is_empty());
    provider.shutdown().unwrap();
}

#[test]
fn archive_metrics_record_seal_prune_and_cold_read_instruments() {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_periodic_exporter(exporter.clone())
        .build();
    let metrics = Metrics::new(provider.meter("archive-check"));

    metrics.record_archive_seal(Source::MtaBus, "success", 1.25, 4096);
    metrics.record_archive_seal(Source::MtaBus, "error", 0.5, 0);
    metrics.record_archive_pruned(Source::MtaBus, 2);
    metrics.record_archive_cold_read(Source::MtaBus, "hit");
    metrics.record_archive_cold_read(Source::MtaBus, "error");

    provider.force_flush().unwrap();
    let exports = exporter.get_finished_metrics().unwrap();

    let assert_bounded_attrs = |name: &str, allowed: &[&str]| {
        let mut found = false;
        for metric in exports
            .iter()
            .flat_map(|r| r.scope_metrics())
            .flat_map(|s| s.metrics())
            .filter(|m| m.name() == name)
        {
            found = true;
            match metric.data() {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                    for point in sum.data_points() {
                        for kv in point.attributes() {
                            assert!(
                                allowed.contains(&kv.key.as_str()),
                                "unexpected attr {} on {name}",
                                kv.key.as_str()
                            );
                        }
                    }
                }
                AggregatedMetrics::F64(MetricData::Histogram(hist)) => {
                    for point in hist.data_points() {
                        for kv in point.attributes() {
                            assert!(
                                allowed.contains(&kv.key.as_str()),
                                "unexpected attr {} on {name}",
                                kv.key.as_str()
                            );
                        }
                    }
                }
                _ => panic!("unexpected metric data variant for {name}"),
            }
        }
        assert!(found, "missing metric {name}");
    };

    assert_bounded_attrs(
        "trainstatus.archive.seal.duration",
        &["trainstatus.source", "trainstatus.outcome"],
    );
    assert_bounded_attrs("trainstatus.archive.sealed_bytes", &["trainstatus.source"]);
    assert_bounded_attrs(
        "trainstatus.archive.pruned_partitions",
        &["trainstatus.source"],
    );
    assert_bounded_attrs(
        "trainstatus.archive.cold_reads",
        &["trainstatus.source", "trainstatus.outcome"],
    );

    let sum_for = |name: &str| -> u64 {
        exports
            .iter()
            .flat_map(|r| r.scope_metrics())
            .flat_map(|s| s.metrics())
            .filter(|m| m.name() == name)
            .flat_map(|m| match m.data() {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                    sum.data_points().map(|p| p.value()).collect::<Vec<_>>()
                }
                _ => panic!("expected u64 sum for {name}"),
            })
            .sum()
    };
    let hist_count = |name: &str| -> u64 {
        exports
            .iter()
            .flat_map(|r| r.scope_metrics())
            .flat_map(|s| s.metrics())
            .filter(|m| m.name() == name)
            .flat_map(|m| match m.data() {
                AggregatedMetrics::F64(MetricData::Histogram(hist)) => {
                    hist.data_points().map(|p| p.count()).collect::<Vec<_>>()
                }
                _ => panic!("expected f64 histogram for {name}"),
            })
            .sum()
    };

    assert_eq!(hist_count("trainstatus.archive.seal.duration"), 2);
    assert_eq!(sum_for("trainstatus.archive.sealed_bytes"), 4096);
    assert_eq!(sum_for("trainstatus.archive.pruned_partitions"), 2);
    assert_eq!(sum_for("trainstatus.archive.cold_reads"), 2);

    provider.shutdown().unwrap();
}
