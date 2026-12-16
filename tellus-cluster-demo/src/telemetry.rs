//! Logging, tracing and metrics for the demo's binaries: log lines to stdout, and with an OTLP
//! endpoint also spans and tellus's metrics exported to it, the W3C trace context carried across
//! HTTP requests.

use axum::Router;
use axum_tracing_opentelemetry::middleware::OtelAxumLayer;
use error_ext::StdErrorExt;
use http::StatusCode;
use metrics_opentelemetry::{OpenTelemetryMetrics, OpenTelemetryRecorder, metrics};
use opentelemetry::{
    KeyValue, global,
    metrics::MeterProvider,
    trace::{Status, TracerProvider},
};
use opentelemetry_otlp::{ExporterBuildError, WithExportConfig};
use opentelemetry_sdk::{
    Resource,
    error::{OTelSdkError, OTelSdkResult},
    metrics::{PeriodicReader, SdkMeterProvider, exporter::PushMetricExporter},
    propagation::TraceContextPropagator,
    trace::{SdkTracerProvider, SpanExporter},
};
use opentelemetry_semantic_conventions::attribute;
use std::{
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;
use tracing::{Span, warn};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{
    EnvFilter, Layer, filter::LevelFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt,
};

/// How long one export to the OTLP endpoint may take.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(2);

/// How often the metrics are exported.
const EXPORT_INTERVAL: Duration = Duration::from_secs(5);

/// How long flushing the spans and the metrics may take together when [Telemetry] is dropped,
/// however many exports that takes.
pub const FLUSH_DEADLINE: Duration = Duration::from_secs(3);

/// The installed logging and, with an OTLP endpoint, the export of spans and metrics. Dropping it
/// flushes the spans and metrics not yet exported, for at most [FLUSH_DEADLINE] in all.
#[derive(Debug)]
pub struct Telemetry {
    tracer_provider: Option<SdkTracerProvider>,
    meter_provider: Option<SdkMeterProvider>,
}

impl Telemetry {
    /// Installs the global subscriber: log lines filtered by `RUST_LOG`, and with an OTLP endpoint
    /// also every span at info or above with its events at info or above, whatever `RUST_LOG`
    /// says, exported over gRPC as the service of the given name and instance. With an OTLP
    /// endpoint it also installs the global `metrics` recorder, which exports every 5 s to the
    /// same endpoint, so it must be called before the tellus endpoint is started and before the
    /// first actor is spawned. Also installs the W3C trace context as the
    /// global propagator. Must be called within a Tokio runtime. A failed export is logged.
    ///
    /// # Errors
    ///
    /// Fails if an exporter for the endpoint cannot be built or a `metrics` recorder is installed
    /// already.
    pub fn init(
        service_name: &'static str,
        instance: &str,
        otlp_endpoint: Option<&str>,
    ) -> Result<Self, InitError> {
        let (tracer_provider, meter_provider) = match otlp_endpoint {
            Some(endpoint) => {
                let resource = resource(service_name, instance);
                let span_exporter = opentelemetry_otlp::SpanExporter::builder()
                    .with_tonic()
                    .with_endpoint(endpoint)
                    .with_timeout(EXPORT_TIMEOUT)
                    .build()?;
                let metric_exporter = opentelemetry_otlp::MetricExporter::builder()
                    .with_tonic()
                    .with_endpoint(endpoint)
                    .with_timeout(EXPORT_TIMEOUT)
                    .build()?;
                (
                    Some(tracer_provider(span_exporter, resource.clone())),
                    Some(meter_provider(metric_exporter, resource)),
                )
            }

            None => (None, None),
        };

        if let Some(meter_provider) = &meter_provider {
            let metrics = OpenTelemetryMetrics::new(meter_provider.meter(service_name));
            metrics::set_global_recorder(OpenTelemetryRecorder::new(metrics))
                .map_err(|_| InitError::RecorderInstalled)?;
        }

        let traces_layer = tracer_provider.as_ref().map(|provider| {
            tracing_opentelemetry::layer()
                .with_tracer(provider.tracer(service_name))
                .with_filter(LevelFilter::INFO)
        });
        tracing_subscriber::registry()
            .with(fmt::layer().with_filter(EnvFilter::from_default_env()))
            .with(traces_layer)
            .init();
        install_propagator();
        Ok(Self {
            tracer_provider,
            meter_provider,
        })
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        let deadline = Instant::now() + FLUSH_DEADLINE;
        let spans = self
            .tracer_provider
            .take()
            .map(|provider| shut_down(move || provider.shutdown_with_timeout(FLUSH_DEADLINE)));
        let metrics = self
            .meter_provider
            .take()
            .map(|provider| shut_down(move || provider.shutdown()));
        if let Some(Err(error)) = spans.map(|spans| await_shutdown(&spans, deadline)) {
            warn!(error = error.as_chain(), "cannot flush the spans");
        }
        if let Some(Err(error)) = metrics.map(|metrics| await_shutdown(&metrics, deadline)) {
            warn!(error = error.as_chain(), "cannot flush the metrics");
        }
    }
}

/// Errors possibly returned by [Telemetry::init].
#[derive(Debug, Error)]
pub enum InitError {
    /// An exporter for the OTLP endpoint cannot be built.
    #[error("cannot build an OTLP exporter")]
    Exporter(#[from] ExporterBuildError),

    /// A `metrics` recorder is installed already.
    #[error("a metrics recorder is installed already")]
    RecorderInstalled,
}

/// The given routes, each request handled in a server span named after its method and route,
/// whose parent is the trace context of the request's headers.
pub fn traced<S>(router: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    router.route_layer(OtelAxumLayer::default())
}

/// Records a response's status on the span of its request, marking a server error as a failure.
pub fn record_status(span: &Span, status: StatusCode) {
    span.record(
        attribute::HTTP_RESPONSE_STATUS_CODE,
        i64::from(status.as_u16()),
    );
    if status.is_server_error() {
        span.set_status(Status::error(""));
    }
}

/// Marks the span as failed for the given reason.
pub fn record_failure(span: &Span, reason: &str) {
    span.set_status(Status::error(reason.to_owned()));
}

fn resource(service_name: &'static str, instance: &str) -> Resource {
    Resource::builder()
        .with_service_name(service_name)
        .with_attribute(KeyValue::new(
            attribute::SERVICE_INSTANCE_ID,
            instance.to_string(),
        ))
        .build()
}

fn tracer_provider<E>(exporter: E, resource: Resource) -> SdkTracerProvider
where
    E: SpanExporter + 'static,
{
    SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build()
}

fn meter_provider<E>(exporter: E, resource: Resource) -> SdkMeterProvider
where
    E: PushMetricExporter,
{
    let reader = PeriodicReader::builder(exporter)
        .with_interval(EXPORT_INTERVAL)
        .build();
    SdkMeterProvider::builder()
        .with_reader(reader)
        .with_resource(resource)
        .build()
}

fn install_propagator() {
    global::set_text_map_propagator(TraceContextPropagator::new());
}

/// Runs the shutdown on a thread of its own, which is left behind if it outlasts its deadline.
fn shut_down<F>(shutdown: F) -> mpsc::Receiver<OTelSdkResult>
where
    F: FnOnce() -> OTelSdkResult + Send + 'static,
{
    let (result_tx, result_rx) = mpsc::channel();
    thread::spawn(move || {
        // Nobody receives after the deadline, for which the waiting side has warned already.
        let _ = result_tx.send(shutdown());
    });
    result_rx
}

fn await_shutdown(
    result_rx: &mpsc::Receiver<OTelSdkResult>,
    deadline: Instant,
) -> Result<(), ShutdownError> {
    match result_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(result) => result.map_err(ShutdownError::Failed),
        Err(RecvTimeoutError::Timeout) => Err(ShutdownError::DeadlinePassed),
        Err(RecvTimeoutError::Disconnected) => Err(ShutdownError::Panicked),
    }
}

#[derive(Debug, Error)]
enum ShutdownError {
    #[error("the shutdown failed")]
    Failed(#[source] OTelSdkError),

    #[error("the shutdown did not finish within {FLUSH_DEADLINE:?}")]
    DeadlinePassed,

    #[error("the shutdown panicked")]
    Panicked,
}

#[cfg(test)]
mod tests {
    use crate::telemetry::{
        FLUSH_DEADLINE, Telemetry, install_propagator, meter_provider, record_failure,
        record_status, resource, traced, tracer_provider,
    };
    use axum::{Router, body::Body, routing::get};
    use http::{Request, StatusCode};
    use opentelemetry::{
        Value,
        metrics::MeterProvider,
        trace::{SpanId, SpanKind, Status, TraceId, Tracer, TracerProvider as _},
    };
    use opentelemetry_sdk::{
        error::OTelSdkResult,
        metrics::{Temporality, data::ResourceMetrics, exporter::PushMetricExporter},
        trace::{InMemorySpanExporter, SdkTracerProvider, SpanData, SpanExporter},
    };
    use opentelemetry_semantic_conventions::attribute;
    use std::{
        assert_matches,
        fmt::Debug,
        sync::{
            Arc, Mutex,
            mpsc::{self, Receiver, Sender},
        },
        thread,
        time::{Duration, Instant},
    };
    use tower::ServiceExt;
    use tracing::{
        Event, Level, Subscriber,
        field::{Empty, Field, Visit},
        info_span,
    };
    use tracing_subscriber::{
        Layer, Registry,
        filter::LevelFilter,
        layer::{Context, SubscriberExt},
    };

    const TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";
    const SPAN_ID: &str = "b7ad6b7169203331";

    /// A traced route handles a request in a server span named after its method and route, whose
    /// parent is the span named by the request's `traceparent` header.
    #[tokio::test]
    async fn a_traced_request_continues_the_clients_trace() {
        install_propagator();
        let (provider, exporter) = in_memory();
        let _default = tracing::subscriber::set_default(subscriber(&provider));
        let request = Request::get("/probe")
            .header("traceparent", format!("00-{TRACE_ID}-{SPAN_ID}-01"))
            .body(Body::empty())
            .expect("a valid request");

        drop(router().oneshot(request).await.expect("a response"));

        let server = server_span(&exporter, "GET /probe");
        assert_eq!(
            server.span_context.trace_id(),
            TraceId::from_hex(TRACE_ID).expect("a valid trace ID")
        );
        assert_eq!(
            server.parent_span_id,
            SpanId::from_hex(SPAN_ID).expect("a valid span ID")
        );
    }

    /// A request without a trace context is handled in a server span which starts a trace.
    #[tokio::test]
    async fn an_untraced_request_starts_a_trace() {
        install_propagator();
        let (provider, exporter) = in_memory();
        let _default = tracing::subscriber::set_default(subscriber(&provider));
        let request = Request::get("/probe")
            .body(Body::empty())
            .expect("a valid request");

        drop(router().oneshot(request).await.expect("a response"));

        assert_eq!(
            server_span(&exporter, "GET /probe").parent_span_id,
            SpanId::INVALID
        );
    }

    /// A server error is recorded on the server span as its integer status code and marks the
    /// span as failed.
    #[tokio::test]
    async fn a_server_error_marks_the_server_span_as_failed() {
        install_propagator();
        let (provider, exporter) = in_memory();
        let _default = tracing::subscriber::set_default(subscriber(&provider));
        let request = Request::get("/fail")
            .body(Body::empty())
            .expect("a valid request");

        drop(router().oneshot(request).await.expect("a response"));

        let server = server_span(&exporter, "GET /fail");
        let status_code = server
            .attributes
            .iter()
            .find(|key_value| key_value.key.as_str() == attribute::HTTP_RESPONSE_STATUS_CODE)
            .map(|key_value| key_value.value.clone());
        assert_eq!(status_code, Some(Value::I64(500)));
        assert_matches!(server.status, Status::Error { .. });
    }

    /// A failure sets the span's status to Error with its reason as the description, and a server
    /// error recorded as a response's status sets it to Error and records the integer status code.
    #[test]
    fn failures_set_the_span_status() {
        let (provider, exporter) = in_memory();
        let _default = tracing::subscriber::set_default(subscriber(&provider));
        let failed = info_span!("failed");
        let answered = info_span!("answered", { attribute::HTTP_RESPONSE_STATUS_CODE } = Empty);

        record_failure(&failed, "connection refused");
        record_status(&answered, StatusCode::INTERNAL_SERVER_ERROR);
        drop((failed, answered));

        let spans = exporter
            .get_finished_spans()
            .expect("the finished spans are readable");
        let span = |name| {
            spans
                .iter()
                .find(|span| span.name == name)
                .expect("a span of each name")
        };
        assert_eq!(span("failed").status, Status::error("connection refused"));
        let answered = span("answered");
        assert_eq!(answered.status, Status::error(""));
        let status_code = answered
            .attributes
            .iter()
            .find(|key_value| key_value.key.as_str() == attribute::HTTP_RESPONSE_STATUS_CODE)
            .map(|key_value| key_value.value.clone());
        assert_eq!(status_code, Some(Value::I64(500)));
    }

    /// Dropping the telemetry while both a span export and a metric export hang returns within
    /// the flush deadline, which both share, and warns once for each.
    #[test]
    fn a_hanging_export_cannot_delay_the_drop_beyond_the_flush_deadline() {
        let (span_exporter, span_entered_rx, span_release_tx) = HangingExporter::new();
        let (metric_exporter, metric_entered_rx, metric_release_tx) = HangingExporter::new();
        let telemetry = Telemetry {
            tracer_provider: Some(tracer_provider(
                span_exporter,
                resource("tellus-test", "test"),
            )),
            meter_provider: Some(meter_provider(
                metric_exporter,
                resource("tellus-test", "test"),
            )),
        };
        telemetry
            .tracer_provider
            .as_ref()
            .expect("a tracer provider")
            .tracer("tellus-test")
            .start("pending");
        telemetry
            .meter_provider
            .as_ref()
            .expect("a meter provider")
            .meter("tellus-test")
            .u64_counter("pending")
            .build()
            .add(1, &[]);
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let recorded = warnings.clone();
        let (dropped_tx, dropped_rx) = mpsc::channel();

        let start = Instant::now();
        let dropping = thread::spawn(move || {
            tracing::subscriber::with_default(Registry::default().with(Warnings(recorded)), || {
                drop(telemetry);
            });
            dropped_tx.send(()).expect("the test waits for the drop");
        });
        let dropped = dropped_rx.recv_timeout(FLUSH_DEADLINE + Duration::from_secs(1));
        let elapsed = start.elapsed();
        let span_entered = span_entered_rx.try_recv();
        let metric_entered = metric_entered_rx.try_recv();
        span_release_tx
            .send(())
            .expect("the span exporter waits for its release");
        metric_release_tx
            .send(())
            .expect("the metric exporter waits for its release");
        dropping.join().expect("the drop returns");

        assert!(span_entered.is_ok(), "the span export has started");
        assert!(metric_entered.is_ok(), "the metric export has started");
        assert!(dropped.is_ok(), "the drop took longer than {elapsed:?}");
        assert_eq!(
            *warnings.lock().expect("the warnings are lockable"),
            ["cannot flush the spans", "cannot flush the metrics"]
        );
    }

    #[derive(Debug)]
    struct HangingExporter {
        entered: Mutex<Sender<()>>,
        release: Mutex<Receiver<()>>,
    }

    impl HangingExporter {
        fn new() -> (Self, Receiver<()>, Sender<()>) {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let exporter = Self {
                entered: Mutex::new(entered_tx),
                release: Mutex::new(release_rx),
            };
            (exporter, entered_rx, release_tx)
        }

        fn hang(&self) {
            self.entered
                .lock()
                .expect("the sender is lockable")
                .send(())
                .expect("the test waits for the export");
            self.release
                .lock()
                .expect("the receiver is lockable")
                .recv()
                .expect("the test releases the export");
        }
    }

    impl SpanExporter for HangingExporter {
        async fn export(&self, _batch: Vec<SpanData>) -> OTelSdkResult {
            self.hang();
            Ok(())
        }
    }

    impl PushMetricExporter for HangingExporter {
        async fn export(&self, _metrics: &ResourceMetrics) -> OTelSdkResult {
            self.hang();
            Ok(())
        }

        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }

        fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
            Ok(())
        }

        fn temporality(&self) -> Temporality {
            Temporality::Cumulative
        }
    }

    /// Records the message of every warning.
    struct Warnings(Arc<Mutex<Vec<String>>>);

    impl<S> Layer<S> for Warnings
    where
        S: Subscriber,
    {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            if *event.metadata().level() == Level::WARN {
                let mut message = Message(String::new());
                event.record(&mut message);
                self.0
                    .lock()
                    .expect("the warnings are lockable")
                    .push(message.0);
            }
        }
    }

    struct Message(String);

    impl Visit for Message {
        fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
            if field.name() == "message" {
                self.0 = format!("{value:?}");
            }
        }
    }

    fn in_memory() -> (SdkTracerProvider, InMemorySpanExporter) {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        (provider, exporter)
    }

    fn subscriber(provider: &SdkTracerProvider) -> impl Subscriber + Send + Sync {
        Registry::default().with(
            tracing_opentelemetry::layer()
                .with_tracer(provider.tracer("tellus-test"))
                .with_filter(LevelFilter::INFO),
        )
    }

    fn router() -> Router {
        traced(
            Router::new()
                .route("/probe", get(|| async { "probed" }))
                .route("/fail", get(|| async { StatusCode::INTERNAL_SERVER_ERROR })),
        )
    }

    fn server_span(exporter: &InMemorySpanExporter, name: &str) -> SpanData {
        exporter
            .get_finished_spans()
            .expect("the finished spans are readable")
            .into_iter()
            .find(|span| span.span_kind == SpanKind::Server && span.name == name)
            .unwrap_or_else(|| panic!("a server span named {name}"))
    }
}
