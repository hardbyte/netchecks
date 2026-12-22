//! Operator health endpoints and optional OTLP metrics export.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{serve, Router};
use chrono::{DateTime, Utc};
use opentelemetry::metrics::{Counter, Histogram, Meter, MeterProvider, UpDownCounter};
use opentelemetry::KeyValue;
use opentelemetry_otlp::{MetricExporter, Protocol, WithExportConfig};
use opentelemetry_sdk::metrics::{Instrument, PeriodicReader, SdkMeterProvider, Stream};
use opentelemetry_sdk::Resource;
use tokio::net::TcpListener;

use crate::checks::CheckSnapshot;
use crate::crd::{CheckResult, CheckStatus};

const SERVICE_NAME: &str = "netchecks-operator";

/// Series the SDK keeps per `netchecks.check.*` metric before it folds the rest
/// into one overflow series. Its default of 2000 is only 500 rules, because
/// `netchecks.check.status` has a series for each possible result.
const CHECK_CARDINALITY_LIMIT: usize = 20_000;

#[derive(Clone)]
pub struct OperatorObservability {
    ready: Arc<AtomicBool>,
    metrics: Option<Arc<Metrics>>,
}

struct Metrics {
    provider: SdkMeterProvider,
    reconcile_total: Counter<u64>,
    reconcile_duration_ms: Histogram<u64>,
    reconcile_inflight: UpDownCounter<i64>,
    assertions_total: Counter<u64>,
    policy_reports_updated: Counter<u64>,
    probe_duration_seconds: Histogram<f64>,
}

pub struct ReconcileGuard {
    metrics: Option<Arc<Metrics>>,
    started_at: Instant,
}

impl OperatorObservability {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            ready: Arc::new(AtomicBool::new(false)),
            metrics: init_metrics_from_env()?,
        })
    }

    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::Relaxed);
    }

    pub fn mark_not_ready(&self) {
        self.ready.store(false, Ordering::Relaxed);
    }

    pub fn start_reconcile(&self) -> ReconcileGuard {
        if let Some(metrics) = &self.metrics {
            metrics.reconcile_inflight.add(1, &[]);
        }
        ReconcileGuard {
            metrics: self.metrics.clone(),
            started_at: Instant::now(),
        }
    }

    pub fn record_assertion_count(&self, name: &str) {
        if let Some(metrics) = &self.metrics {
            metrics
                .assertions_total
                .add(1, &[KeyValue::new("name", name.to_string())]);
        }
    }

    pub fn record_policy_report_updated(&self) {
        if let Some(metrics) = &self.metrics {
            metrics.policy_reports_updated.add(1, &[]);
        }
    }

    pub fn record_probe_duration(&self, name: &str, probe_type: &str, duration_seconds: f64) {
        if let Some(metrics) = &self.metrics {
            metrics.probe_duration_seconds.record(
                duration_seconds,
                &[
                    KeyValue::new("name", name.to_string()),
                    KeyValue::new("type", probe_type.to_string()),
                ],
            );
        }
    }

    /// Export the latest outcome and freshness of the checks returned by `checks`.
    ///
    /// `checks` is called on every export, and only what it returns is
    /// exported, so the series of a deleted check end.
    pub fn observe_checks(
        &self,
        checks: impl Fn() -> Vec<CheckSnapshot> + Clone + Send + Sync + 'static,
    ) {
        let Some(metrics) = &self.metrics else {
            return;
        };
        let meter = metrics.provider.meter(SERVICE_NAME);

        let all_checks = checks.clone();
        meter
            .u64_observable_gauge("netchecks.check.status")
            .with_description("Result of the latest run of a check: 1 for the current status")
            .with_callback(move |observer| {
                for check in all_checks() {
                    for result in CheckResult::ALL {
                        let mut attributes = check_attributes(&check).to_vec();
                        attributes.push(KeyValue::new("status", result.as_str()));
                        observer.observe(u64::from(check.status.result == result), &attributes);
                    }
                }
            })
            .build();

        let gauge = |name: &'static str,
                     description: &'static str,
                     value: fn(&CheckStatus) -> Option<f64>| {
            let checks = checks.clone();
            meter
                .f64_observable_gauge(name)
                .with_unit("s")
                .with_description(description)
                .with_callback(move |observer| {
                    for check in checks() {
                        if let Some(value) = value(&check.status) {
                            observer.observe(value, &check_attributes(&check));
                        }
                    }
                })
                .build();
        };
        gauge(
            "netchecks.check.last_run.timestamp",
            "Unix time at which the probe last ran",
            |status| status.last_run_time.map(unix_seconds),
        );
        gauge(
            "netchecks.check.last_success.timestamp",
            "Unix time at which the check last passed",
            |status| status.last_success_time.map(unix_seconds),
        );
        gauge(
            "netchecks.check.last_duration",
            "How long the check took in its last run",
            |status| status.last_duration_seconds,
        );
    }

    pub fn shutdown(&self) -> anyhow::Result<()> {
        if let Some(metrics) = &self.metrics {
            metrics.provider.shutdown()?;
        }
        Ok(())
    }
}

impl ReconcileGuard {
    pub fn record_result(self, result: &str, reason: &str) {
        if let Some(metrics) = &self.metrics {
            metrics.reconcile_total.add(
                1,
                &[
                    KeyValue::new("result", result.to_string()),
                    KeyValue::new("reason", reason.to_string()),
                ],
            );
            metrics
                .reconcile_duration_ms
                .record(self.started_at.elapsed().as_millis() as u64, &[]);
        }
    }
}

impl Drop for ReconcileGuard {
    fn drop(&mut self) {
        if let Some(metrics) = &self.metrics {
            metrics.reconcile_inflight.add(-1, &[]);
        }
    }
}

fn check_attributes(check: &CheckSnapshot) -> [KeyValue; 3] {
    [
        // Not `namespace`, which Prometheus sets to the namespace of the scrape target.
        KeyValue::new("assertion_namespace", check.namespace.clone()),
        KeyValue::new("name", check.assertion.clone()),
        KeyValue::new("rule", check.status.name.clone()),
    ]
}

fn unix_seconds(time: DateTime<Utc>) -> f64 {
    time.timestamp_millis() as f64 / 1000.0
}

fn check_metrics_view(instrument: &Instrument) -> Option<Stream> {
    if !instrument.name().starts_with("netchecks.check.") {
        return None;
    }
    Stream::builder()
        .with_cardinality_limit(CHECK_CARDINALITY_LIMIT)
        .build()
        .ok()
}

pub async fn serve_health(
    bind_addr: SocketAddr,
    observability: OperatorObservability,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(bind_addr).await?;
    let app = Router::new()
        .route("/livez", get(livez))
        .route("/readyz", get(readyz))
        // Legacy endpoint for backward compatibility
        .route("/healthz", get(livez))
        .with_state(observability);

    serve(listener, app).await?;
    Ok(())
}

fn init_metrics_from_env() -> anyhow::Result<Option<Arc<Metrics>>> {
    if !otel_metrics_enabled() {
        return Ok(None);
    }

    let exporter = MetricExporter::builder()
        .with_tonic()
        .with_protocol(Protocol::Grpc)
        .build()?;

    let reader = PeriodicReader::builder(exporter).build();
    let provider = SdkMeterProvider::builder()
        .with_reader(reader)
        .with_view(check_metrics_view)
        .with_resource(
            Resource::builder_empty()
                .with_attributes([
                    KeyValue::new("service.name", SERVICE_NAME),
                    KeyValue::new("service.version", env!("CARGO_PKG_VERSION")),
                ])
                .build(),
        )
        .build();

    let meter = provider.meter(SERVICE_NAME);
    Ok(Some(Arc::new(Metrics::new(provider, meter))))
}

fn otel_metrics_enabled() -> bool {
    let metrics_exporter = std::env::var("OTEL_METRICS_EXPORTER").ok();
    if matches!(metrics_exporter.as_deref(), Some("none")) {
        return false;
    }

    std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
        || std::env::var_os("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT").is_some()
}

impl Metrics {
    fn new(provider: SdkMeterProvider, meter: Meter) -> Self {
        Self {
            provider,
            reconcile_total: meter
                .u64_counter("netchecks.reconcile.total")
                .with_description("Total reconciliations by result and reason")
                .build(),
            reconcile_duration_ms: meter
                .u64_histogram("netchecks.reconcile.duration")
                .with_unit("ms")
                .with_description("Reconciliation duration in milliseconds")
                .build(),
            reconcile_inflight: meter
                .i64_up_down_counter("netchecks.reconcile.inflight")
                .with_description("In-flight reconciliations")
                .build(),
            assertions_total: meter
                .u64_counter("netchecks.assertions.total")
                .with_description("Total network assertions processed")
                .build(),
            policy_reports_updated: meter
                .u64_counter("netchecks.policy_reports.updated")
                .with_description("PolicyReport create/update count")
                .build(),
            probe_duration_seconds: meter
                .f64_histogram("netchecks.probe.duration")
                .with_unit("s")
                .with_description("Time spent by netchecks probe running assertions")
                .build(),
        }
    }
}

async fn livez() -> &'static str {
    "ok"
}

async fn readyz(State(observability): State<OperatorObservability>) -> impl IntoResponse {
    if observability.ready.load(Ordering::Relaxed) {
        (StatusCode::OK, "ready")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "not ready")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, Gauge, MetricData, ResourceMetrics};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

    use super::{
        check_metrics_view, livez, otel_metrics_enabled, readyz, Metrics, OperatorObservability,
        ReconcileGuard, SERVICE_NAME,
    };
    use crate::checks::CheckSnapshot;
    use crate::crd::{CheckResult, CheckStatus};

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn test_observability() -> (
        OperatorObservability,
        SdkMeterProvider,
        InMemoryMetricExporter,
    ) {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .with_view(check_metrics_view)
            .build();
        let meter = provider.meter(SERVICE_NAME);
        let observability = OperatorObservability {
            ready: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            metrics: Some(Arc::new(Metrics::new(provider.clone(), meter))),
        };

        (observability, provider, exporter)
    }

    fn metric_exists(metrics: &[ResourceMetrics], name: &str) -> bool {
        metrics.iter().any(|resource_metrics| {
            resource_metrics
                .scope_metrics()
                .flat_map(|scope_metrics| scope_metrics.metrics())
                .any(|metric| metric.name() == name)
        })
    }

    fn u64_sum_value(metrics: &[ResourceMetrics], name: &str) -> Option<u64> {
        metrics
            .iter()
            .flat_map(|resource_metrics| resource_metrics.scope_metrics())
            .flat_map(|scope_metrics| scope_metrics.metrics())
            .find(|metric| metric.name() == name)
            .and_then(|metric| match metric.data() {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => sum
                    .data_points()
                    .next()
                    .map(|data_point| data_point.value()),
                _ => None,
            })
    }

    #[test]
    fn otel_metrics_stay_disabled_without_endpoint() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        unsafe {
            std::env::remove_var("OTEL_EXPORTER_OTLP_ENDPOINT");
            std::env::remove_var("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT");
            std::env::remove_var("OTEL_METRICS_EXPORTER");
        }
        assert!(!otel_metrics_enabled());
    }

    #[test]
    fn otel_metrics_enable_with_explicit_endpoint() {
        let _guard = ENV_LOCK.lock().expect("env lock should not be poisoned");
        unsafe {
            std::env::set_var("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4317");
            std::env::remove_var("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT");
            std::env::remove_var("OTEL_METRICS_EXPORTER");
        }
        assert!(otel_metrics_enabled());
        unsafe {
            std::env::remove_var("OTEL_EXPORTER_OTLP_ENDPOINT");
        }
    }

    #[tokio::test]
    async fn health_endpoints_reflect_readiness() {
        let (observability, _provider, _exporter) = test_observability();

        assert_eq!(livez().await, "ok");

        let not_ready = readyz(State(observability.clone())).await.into_response();
        assert_eq!(not_ready.status(), StatusCode::SERVICE_UNAVAILABLE);

        observability.mark_ready();
        let ready = readyz(State(observability)).await.into_response();
        assert_eq!(ready.status(), StatusCode::OK);
    }

    #[test]
    fn metrics_are_recorded_and_flushed() {
        let (observability, provider, exporter) = test_observability();

        let guard: ReconcileGuard = observability.start_reconcile();
        observability.record_assertion_count("test-assertion");
        observability.record_policy_report_updated();
        observability.record_probe_duration("test", "http", 1.5);
        guard.record_result("success", "Reconciled");

        provider.force_flush().expect("flush should succeed");

        let metrics = exporter
            .get_finished_metrics()
            .expect("metrics should be exported");

        assert!(metric_exists(&metrics, "netchecks.reconcile.total"));
        assert!(metric_exists(&metrics, "netchecks.reconcile.duration"));
        assert_eq!(
            u64_sum_value(&metrics, "netchecks.assertions.total"),
            Some(1)
        );
        assert_eq!(
            u64_sum_value(&metrics, "netchecks.policy_reports.updated"),
            Some(1)
        );
    }

    /// Every exported series of a metric in the latest export, as sorted
    /// `label=value` pairs followed by the value.
    fn latest_series(exporter: &InMemoryMetricExporter, name: &str) -> Vec<String> {
        fn format<T: ToString + Copy>(gauge: &Gauge<T>) -> Vec<String> {
            gauge
                .data_points()
                .map(|point| {
                    let mut labels: Vec<String> = point
                        .attributes()
                        .map(|kv| format!("{}={}", kv.key, kv.value))
                        .collect();
                    labels.sort();
                    format!("{} {}", labels.join(","), point.value().to_string())
                })
                .collect()
        }
        let exports = exporter.get_finished_metrics().unwrap();
        let mut series: Vec<String> = exports
            .last()
            .iter()
            .flat_map(|resource_metrics| resource_metrics.scope_metrics())
            .flat_map(|scope_metrics| scope_metrics.metrics())
            .filter(|metric| metric.name() == name)
            .flat_map(|metric| match metric.data() {
                AggregatedMetrics::U64(MetricData::Gauge(gauge)) => format(gauge),
                AggregatedMetrics::F64(MetricData::Gauge(gauge)) => format(gauge),
                _ => panic!("{name} should be a gauge"),
            })
            .collect();
        series.sort();
        series
    }

    fn snapshot(rule: &str, status: CheckStatus) -> CheckSnapshot {
        CheckSnapshot {
            namespace: "ns".to_string(),
            assertion: "na".to_string(),
            status: CheckStatus {
                name: rule.to_string(),
                ..status
            },
        }
    }

    #[test]
    fn check_metrics_follow_the_current_checks() {
        let (observability, provider, exporter) = test_observability();
        let checks = Arc::new(Mutex::new(vec![
            snapshot(
                "failing",
                CheckStatus {
                    result: CheckResult::Fail,
                    last_run_time: Some("2026-01-01T00:01:00.5Z".parse().unwrap()),
                    last_success_time: Some("2026-01-01T00:00:00Z".parse().unwrap()),
                    last_duration_seconds: Some(1.25),
                    ..CheckStatus::never_completed("")
                },
            ),
            snapshot("new", CheckStatus::never_completed("")),
        ]));
        let source = checks.clone();
        observability.observe_checks(move || source.lock().unwrap().clone());

        provider.force_flush().unwrap();
        let labels = "assertion_namespace=ns,name=na";
        assert_eq!(
            latest_series(&exporter, "netchecks.check.status"),
            [
                format!("{labels},rule=failing,status=error 0"),
                format!("{labels},rule=failing,status=fail 1"),
                format!("{labels},rule=failing,status=pass 0"),
                format!("{labels},rule=failing,status=unknown 0"),
                format!("{labels},rule=new,status=error 0"),
                format!("{labels},rule=new,status=fail 0"),
                format!("{labels},rule=new,status=pass 0"),
                format!("{labels},rule=new,status=unknown 1"),
            ]
        );
        for (metric, value) in [
            ("netchecks.check.last_run.timestamp", "1767225660.5"),
            ("netchecks.check.last_success.timestamp", "1767225600"),
            ("netchecks.check.last_duration", "1.25"),
        ] {
            // A check that never completed has no times
            assert_eq!(
                latest_series(&exporter, metric),
                [format!("{labels},rule=failing {value}")]
            );
        }

        // The series of a deleted check end with it
        checks.lock().unwrap().remove(0);
        provider.force_flush().unwrap();
        assert_eq!(latest_series(&exporter, "netchecks.check.status").len(), 4);
        assert!(latest_series(&exporter, "netchecks.check.last_run.timestamp").is_empty());
    }

    #[test]
    fn check_metrics_are_not_folded_into_an_overflow_series() {
        let (observability, provider, exporter) = test_observability();
        observability.observe_checks(|| {
            (0..1000)
                .map(|i| snapshot(&format!("rule-{i}"), CheckStatus::never_completed("")))
                .collect()
        });
        provider.force_flush().unwrap();
        assert_eq!(
            latest_series(&exporter, "netchecks.check.status").len(),
            4000
        );
    }
}
