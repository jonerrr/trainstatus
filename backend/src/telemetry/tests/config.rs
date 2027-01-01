use std::collections::HashMap;

use super::super::TelemetryConfig;

fn lookup_from<'a>(
    env: &'a HashMap<&'static str, &'static str>,
) -> impl Fn(&str) -> Option<String> + 'a {
    move |key| env.get(key).map(|value| (*value).to_owned())
}

#[test]
fn telemetry_config_respects_flags_endpoints_and_service_name() {
    let empty = HashMap::new();
    let cfg = TelemetryConfig::from_lookup(lookup_from(&empty));
    assert!(!cfg.traces && !cfg.metrics && !cfg.logs);
    assert_eq!(cfg.service_name, None);

    let generic = HashMap::from([
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318"),
        ("OTEL_SERVICE_NAME", "  custom-svc  "),
    ]);
    let cfg = TelemetryConfig::from_lookup(lookup_from(&generic));
    assert!(cfg.traces && cfg.metrics && cfg.logs);
    assert_eq!(cfg.service_name.as_deref(), Some("custom-svc"));

    let disabled_sdk = HashMap::from([
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318"),
        ("OTEL_SDK_DISABLED", "true"),
        ("OTEL_SERVICE_NAME", "   "),
    ]);
    let cfg = TelemetryConfig::from_lookup(lookup_from(&disabled_sdk));
    assert!(!cfg.traces && !cfg.metrics && !cfg.logs);
    assert_eq!(cfg.service_name, None);

    let per_signal = HashMap::from([
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318"),
        ("OTEL_METRICS_EXPORTER", "none"),
        ("OTEL_LOGS_EXPORTER", "none"),
    ]);
    let cfg = TelemetryConfig::from_lookup(lookup_from(&per_signal));
    assert!(cfg.traces && !cfg.metrics && !cfg.logs);

    let signal_endpoint = HashMap::from([(
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "http://127.0.0.1:4318/v1/metrics",
    )]);
    let cfg = TelemetryConfig::from_lookup(lookup_from(&signal_endpoint));
    assert!(!cfg.traces && cfg.metrics && !cfg.logs);

    let blank_endpoint = HashMap::from([("OTEL_EXPORTER_OTLP_ENDPOINT", "   ")]);
    let cfg = TelemetryConfig::from_lookup(lookup_from(&blank_endpoint));
    assert!(!cfg.traces && !cfg.metrics && !cfg.logs);

    let case_insensitive = HashMap::from([
        ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:4318"),
        ("OTEL_TRACES_EXPORTER", "NONE"),
        ("OTEL_SDK_DISABLED", "TRUE"),
    ]);
    let cfg = TelemetryConfig::from_lookup(lookup_from(&case_insensitive));
    assert!(!cfg.traces && !cfg.metrics && !cfg.logs);
}
