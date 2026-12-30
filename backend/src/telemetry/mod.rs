//! Optional OpenTelemetry export lifecycle (traces, metrics, logs).
//!
//! Initialized once before application construction. Misconfiguration and exporter
//! failures are fail-open: human stdout logging remains, and startup does not depend
//! on telemetry.

pub mod http;
pub mod metrics;

#[cfg(test)]
mod tests;

use std::{env, sync::OnceLock, time::Duration};

use opentelemetry::{
    InstrumentationScope, KeyValue, metrics::MeterProvider as _, trace::TracerProvider as _,
};
use opentelemetry_appender_tracing::layer::{OpenTelemetryTracingBridge, TracingSpanAttributes};
use opentelemetry_sdk::{
    logs::SdkLoggerProvider,
    metrics::SdkMeterProvider,
    resource::{EnvResourceDetector, Resource, TelemetryResourceDetector},
    trace::SdkTracerProvider,
};
use tracing::Instrument;
use tracing_opentelemetry::{OpenTelemetryLayer, OpenTelemetrySpanExt};
use tracing_subscriber::{
    EnvFilter, Layer,
    filter::{FilterExt, filter_fn},
    layer::SubscriberExt,
    util::SubscriberInitExt,
};
use uuid::Uuid;

const SERVICE_VERSION: &str = "service.version";
const SERVICE_INSTANCE_ID: &str = "service.instance.id";
const SCOPE_NAME: &str = "trainstatus.backend";
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

static TRACE_EXPORT_ENABLED: OnceLock<bool> = OnceLock::new();

#[derive(Debug, Default)]
struct Providers {
    tracer: Option<SdkTracerProvider>,
    meter: Option<SdkMeterProvider>,
    logger: Option<SdkLoggerProvider>,
}

/// Guard for initialized telemetry providers and the installed global subscriber.
pub struct TelemetryGuard {
    tracer_provider: Option<SdkTracerProvider>,
    meter_provider: Option<SdkMeterProvider>,
    logger_provider: Option<SdkLoggerProvider>,
    shutdown_called: bool,
}

/// Whether trace export was enabled by the first [`init`] call in this process.
pub fn trace_export_enabled() -> bool {
    TRACE_EXPORT_ENABLED.get().copied().unwrap_or(false)
}

struct TelemetryConfig {
    traces: bool,
    metrics: bool,
    logs: bool,
    service_name: Option<String>,
}

impl TelemetryConfig {
    fn from_env() -> Self {
        Self::from_lookup(|key| env::var(key).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let nonempty = |key: &str| get(key).is_some_and(|raw| !raw.trim().is_empty());
        let signal_enabled = |exporter_key: &str, endpoint_key: &str| {
            if get("OTEL_SDK_DISABLED").is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
                || get(exporter_key).is_some_and(|v| v.trim().eq_ignore_ascii_case("none"))
            {
                return false;
            }
            nonempty("OTEL_EXPORTER_OTLP_ENDPOINT") || nonempty(endpoint_key)
        };
        Self {
            traces: signal_enabled("OTEL_TRACES_EXPORTER", "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
            metrics: signal_enabled(
                "OTEL_METRICS_EXPORTER",
                "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
            ),
            logs: signal_enabled("OTEL_LOGS_EXPORTER", "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT"),
            service_name: get("OTEL_SERVICE_NAME").and_then(|raw| {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            }),
        }
    }
}

/// Read runtime configuration, construct optional OTLP providers, and install subscriber layers.
pub async fn init() -> TelemetryGuard {
    let config = TelemetryConfig::from_env();
    let traces = config.traces;
    let metrics = config.metrics;
    let logs = config.logs;

    let (providers, failed_signals) = if traces || metrics || logs {
        let resource = build_resource(config.service_name);
        tokio::task::spawn_blocking(move || build_providers(traces, metrics, logs, resource))
            .await
            .unwrap_or_else(|_| {
                // A panic during construction must still surface as a warning.
                let enabled = [(traces, "traces"), (metrics, "metrics"), (logs, "logs")];
                let failed = enabled
                    .into_iter()
                    .filter_map(|(on, name)| {
                        on.then_some((name, "initialization task panicked".to_owned()))
                    })
                    .collect();
                (Providers::default(), failed)
            })
    } else {
        (Providers::default(), Vec::new())
    };

    let _ = TRACE_EXPORT_ENABLED.set(providers.tracer.is_some());

    install_subscriber(providers.tracer.as_ref(), providers.logger.as_ref());
    for (signal, error) in failed_signals {
        tracing::warn!(
            name: "telemetry.exporter.init_failed",
            target: "telemetry",
            { trainstatus.telemetry.signal = signal, error.message = %error },
            "telemetry exporter failed to initialize for this signal"
        );
    }
    if let Some(provider) = providers.meter.as_ref() {
        metrics::initialize(provider.meter_with_scope(backend_scope()));
    }

    TelemetryGuard {
        tracer_provider: providers.tracer,
        meter_provider: providers.meter,
        logger_provider: providers.logger,
        shutdown_called: false,
    }
}

impl TelemetryGuard {
    /// Shut down meter, tracer, and logger in parallel under one shared 5s deadline.
    pub async fn shutdown(mut self) {
        self.shutdown_called = true;
        let meter = self.meter_provider.take();
        let tracer = self.tracer_provider.take();
        let logger = self.logger_provider.take();
        let _ =
            tokio::task::spawn_blocking(move || shutdown_providers(meter, tracer, logger)).await;
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        if self.shutdown_called {
            return;
        }
        let meter = self.meter_provider.take();
        let tracer = self.tracer_provider.take();
        let logger = self.logger_provider.take();
        if meter.is_none() && tracer.is_none() && logger.is_none() {
            return;
        }
        // Avoid blocking directly on an async worker thread during unwind.
        if tokio::runtime::Handle::try_current().is_ok() {
            let _ = std::thread::Builder::new()
                .name("telemetry-shutdown".into())
                .spawn(move || shutdown_providers(meter, tracer, logger));
        } else {
            shutdown_providers(meter, tracer, logger);
        }
    }
}

fn shutdown_providers(
    meter: Option<SdkMeterProvider>,
    tracer: Option<SdkTracerProvider>,
    logger: Option<SdkLoggerProvider>,
) {
    let deadline = std::time::Instant::now() + SHUTDOWN_TIMEOUT;
    std::thread::scope(|scope| {
        if let Some(provider) = meter.as_ref() {
            scope.spawn(move || {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if let Err(err) = provider.shutdown_with_timeout(remaining) {
                    warn_provider_operation("metrics", "shutdown", err);
                }
            });
        }
        if let Some(provider) = tracer.as_ref() {
            scope.spawn(move || {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if let Err(err) = provider.shutdown_with_timeout(remaining) {
                    warn_provider_operation("traces", "shutdown", err);
                }
            });
        }
        if let Some(provider) = logger.as_ref() {
            scope.spawn(move || {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if let Err(err) = provider.shutdown_with_timeout(remaining) {
                    warn_provider_operation("logs", "shutdown", err);
                }
            });
        }
    });
}

fn build_providers(
    traces: bool,
    metrics: bool,
    logs: bool,
    resource: Resource,
) -> (Providers, Vec<(&'static str, String)>) {
    let mut providers = Providers::default();
    let mut failed = Vec::new();

    if traces {
        match opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .build()
        {
            Ok(exporter) => {
                providers.tracer = Some(
                    SdkTracerProvider::builder()
                        .with_resource(resource.clone())
                        .with_batch_exporter(exporter)
                        .build(),
                );
            }
            Err(err) => failed.push(("traces", err.to_string())),
        }
    }

    if metrics {
        match opentelemetry_otlp::MetricExporter::builder()
            .with_http()
            .build()
        {
            Ok(exporter) => {
                providers.meter = Some(
                    SdkMeterProvider::builder()
                        .with_resource(resource.clone())
                        .with_periodic_exporter(exporter)
                        .build(),
                );
            }
            Err(err) => failed.push(("metrics", err.to_string())),
        }
    }

    if logs {
        match opentelemetry_otlp::LogExporter::builder()
            .with_http()
            .build()
        {
            Ok(exporter) => {
                providers.logger = Some(
                    SdkLoggerProvider::builder()
                        .with_resource(resource)
                        .with_batch_exporter(exporter)
                        .build(),
                );
            }
            Err(err) => failed.push(("logs", err.to_string())),
        }
    }

    (providers, failed)
}

fn build_resource(service_name: Option<String>) -> Resource {
    let mut builder = Resource::builder_empty()
        .with_service_name("trainstatus-backend")
        .with_attribute(KeyValue::new(SERVICE_VERSION, crate::VERSION))
        .with_attribute(KeyValue::new(
            SERVICE_INSTANCE_ID,
            Uuid::now_v7().to_string(),
        ))
        .with_detector(Box::new(TelemetryResourceDetector))
        .with_detector(Box::new(EnvResourceDetector::new()));

    if let Some(service_name) = service_name {
        builder = builder.with_service_name(service_name);
    }

    builder.build()
}

fn backend_scope() -> InstrumentationScope {
    InstrumentationScope::builder(SCOPE_NAME)
        .with_version(crate::VERSION)
        .build()
}

fn install_subscriber(
    tracer_provider: Option<&SdkTracerProvider>,
    logger_provider: Option<&SdkLoggerProvider>,
) {
    let fmt_layer = tracing_subscriber::fmt::layer().with_filter(stdout_env_filter());
    let otel_layer = tracer_provider.map(|provider| {
        open_telemetry_span_layer(provider.tracer_with_scope(backend_scope())).with_filter(
            filter_fn(|metadata| metadata.is_span() && metadata.target().starts_with("backend")),
        )
    });
    let log_layer = logger_provider.map(|provider| log_layer(provider, stdout_env_filter()));
    tracing_subscriber::registry()
        .with(fmt_layer)
        .with(otel_layer)
        .with(log_layer)
        .init();
}

fn log_layer<S>(provider: &SdkLoggerProvider, env_filter: EnvFilter) -> impl Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    OpenTelemetryTracingBridge::builder(provider)
        .with_tracing_span_attributes(TracingSpanAttributes::allowlist([
            "trainstatus.source",
            "trainstatus.operation",
        ]))
        .build()
        .with_filter(
            filter_fn(|metadata| metadata.target().starts_with("backend"))
                .and(filter_fn(|metadata| metadata.is_span()).or(env_filter)),
        )
}

fn open_telemetry_span_layer<S>(
    tracer: opentelemetry_sdk::trace::Tracer,
) -> OpenTelemetryLayer<S, opentelemetry_sdk::trace::Tracer>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    OpenTelemetryLayer::new(tracer)
        .with_context_activation(true)
        .with_error_events_to_status(false)
        .with_error_events_to_exceptions(false)
        .with_error_records_to_exceptions(false)
        .with_location(false)
        .with_threads(false)
        .with_tracked_inactivity(false)
}

fn stdout_env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("backend=info,tower_http=info,opentelemetry=warn,telemetry=warn")
    })
}

fn warn_provider_operation(
    signal: &'static str,
    operation: &'static str,
    error: opentelemetry_sdk::error::OTelSdkError,
) {
    tracing::warn!(
        target: "telemetry",
        { trainstatus.telemetry.signal = signal,
          trainstatus.telemetry.operation = operation,
          error.message = %format_args!("{error:?}") },
        "telemetry provider operation failed"
    );
}

#[derive(Clone, Copy)]
pub enum Operation {
    RealtimePoll,
    RealtimeCollect,
    RealtimeIngest,
    StaticImport,
    AlertsPoll,
    TrajectoryRefresh,
}
impl Operation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RealtimePoll => "realtime.poll",
            Self::RealtimeCollect => "realtime.collect",
            Self::RealtimeIngest => "realtime.ingest",
            Self::StaticImport => "static.import",
            Self::AlertsPoll => "alerts.poll",
            Self::TrajectoryRefresh => "trajectory.refresh",
        }
    }
}

pub fn operation_error_type(error: &anyhow::Error) -> std::borrow::Cow<'static, str> {
    for cause in error.chain() {
        if let Some(error) = cause.downcast_ref::<reqwest::Error>() {
            return crate::integrations::http::error_type(error);
        }
    }
    "operation_failed".into()
}

pub async fn operation<T, F>(
    source: crate::source::Source,
    operation: Operation,
    future: F,
) -> anyhow::Result<T>
where
    F: Future<Output = anyhow::Result<T>>,
{
    let name = operation.as_str();
    let root = matches!(
        operation,
        Operation::RealtimePoll
            | Operation::AlertsPoll
            | Operation::TrajectoryRefresh
            | Operation::StaticImport
    );
    let span = if root {
        tracing::info_span!(parent: None, "trainstatus.operation",
            otel.name = name, trainstatus.source = source.as_str(),
            trainstatus.operation = name, error.type = tracing::field::Empty,
            trainstatus.snapshot.committed_at = tracing::field::Empty)
    } else {
        tracing::info_span!("trainstatus.operation",
            otel.name = name, trainstatus.source = source.as_str(),
            trainstatus.operation = name, error.type = tracing::field::Empty)
    };
    async {
        let start = metrics::metrics().map(|_| std::time::Instant::now());
        let result = future.await;
        if let Err(error) = &result {
            let error_type = operation_error_type(error);
            span.record("error.type", error_type.as_ref());
            span.set_status(opentelemetry::trace::Status::error(""));
        }
        if let (Some(metrics), Some(start)) = (metrics::metrics(), start) {
            metrics.operation.record(
                start.elapsed().as_secs_f64(),
                &[
                    metrics.attrs(source)[0].clone(),
                    KeyValue::new("trainstatus.operation", name),
                    KeyValue::new(
                        "trainstatus.outcome",
                        if result.is_ok() { "success" } else { "error" },
                    ),
                ],
            );
        }
        result
    }
    .instrument(span.clone())
    .await
}
