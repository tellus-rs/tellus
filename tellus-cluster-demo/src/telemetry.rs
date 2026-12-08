//! Logging and tracing for the demo's binaries: log lines to stdout, and with an OTLP endpoint
//! also spans exported to it, the W3C trace context carried across HTTP requests.

use axum::Router;
use axum_tracing_opentelemetry::middleware::OtelAxumLayer;
use error_ext::StdErrorExt;
use http::StatusCode;
use opentelemetry::{
    KeyValue, global,
    trace::{Status, TracerProvider},
};
use opentelemetry_otlp::{ExporterBuildError, WithExportConfig};
use opentelemetry_sdk::{
    Resource,
    propagation::TraceContextPropagator,
    trace::{SdkTracerProvider, SpanExporter},
};
use opentelemetry_semantic_conventions::attribute;
use std::time::Duration;
use tracing::{Span, warn};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{
    EnvFilter, Layer, filter::LevelFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt,
};

/// How long one export to the OTLP endpoint may take.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(2);

/// How long flushing the spans may take when [Telemetry] is dropped, however many exports that
/// takes.
pub const FLUSH_DEADLINE: Duration = Duration::from_secs(3);

/// The installed logging and, with an OTLP endpoint, the span export. Dropping it flushes the
/// spans not yet exported, for at most [FLUSH_DEADLINE].
#[derive(Debug)]
pub struct Telemetry {
    provider: Option<SdkTracerProvider>,
}

impl Telemetry {
    /// Installs the global subscriber: log lines filtered by `RUST_LOG`, and with an OTLP endpoint
    /// also every span at info or above with its events at info or above, whatever `RUST_LOG`
    /// says, exported over gRPC as the service of the given name and instance. Also installs the
    /// W3C trace context as the global propagator. Must be called within a Tokio runtime. A failed
    /// export is logged.
    ///
    /// # Errors
    ///
    /// Fails if the exporter for the endpoint cannot be built.
    pub fn init(
        service_name: &'static str,
        instance: &str,
        otlp_endpoint: Option<&str>,
    ) -> Result<Self, ExporterBuildError> {
        let provider = otlp_endpoint
            .map(|endpoint| {
                opentelemetry_otlp::SpanExporter::builder()
                    .with_tonic()
                    .with_endpoint(endpoint)
                    .with_timeout(EXPORT_TIMEOUT)
                    .build()
            })
            .transpose()?
            .map(|exporter| provider(exporter, service_name, instance));
        let traces_layer = provider.as_ref().map(|provider| {
            tracing_opentelemetry::layer()
                .with_tracer(provider.tracer(service_name))
                .with_filter(LevelFilter::INFO)
        });

        tracing_subscriber::registry()
            .with(fmt::layer().with_filter(EnvFilter::from_default_env()))
            .with(traces_layer)
            .init();
        install_propagator();
        Ok(Self { provider })
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        if let Some(provider) = self.provider.take()
            && let Err(error) = provider.shutdown_with_timeout(FLUSH_DEADLINE)
        {
            warn!(error = error.as_chain(), "cannot flush the spans");
        }
    }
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

fn provider<E>(exporter: E, service_name: &'static str, instance: &str) -> SdkTracerProvider
where
    E: SpanExporter + 'static,
{
    let resource = Resource::builder()
        .with_service_name(service_name)
        .with_attribute(KeyValue::new(
            attribute::SERVICE_INSTANCE_ID,
            instance.to_string(),
        ))
        .build();
    SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build()
}

fn install_propagator() {
    global::set_text_map_propagator(TraceContextPropagator::new());
}

#[cfg(test)]
mod tests {
    use crate::telemetry::{
        FLUSH_DEADLINE, Telemetry, install_propagator, provider, record_failure, record_status,
        traced,
    };
    use axum::{Router, body::Body, routing::get};
    use http::{Request, StatusCode};
    use opentelemetry::{
        Value,
        trace::{SpanId, SpanKind, Status, TraceId, Tracer, TracerProvider as _},
    };
    use opentelemetry_sdk::{
        error::OTelSdkResult,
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

    /// Dropping the telemetry while an export hangs returns within the flush deadline and warns.
    #[test]
    fn a_hanging_export_cannot_delay_the_drop_beyond_the_flush_deadline() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let exporter = HangingExporter {
            entered: Mutex::new(entered_tx),
            release: Mutex::new(release_rx),
        };
        let telemetry = Telemetry {
            provider: Some(provider(exporter, "tellus-test", "test")),
        };
        telemetry
            .provider
            .as_ref()
            .expect("a provider")
            .tracer("tellus-test")
            .start("pending");
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let recorded = warnings.clone();

        let (dropped_tx, dropped_rx) = mpsc::channel();

        let dropping = thread::spawn(move || {
            tracing::subscriber::with_default(Registry::default().with(Warnings(recorded)), || {
                drop(telemetry);
            });
            dropped_tx.send(()).expect("the test waits for the drop");
        });
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the export has started");
        let start = Instant::now();
        let dropped = dropped_rx.recv_timeout(FLUSH_DEADLINE + Duration::from_secs(1));
        let elapsed = start.elapsed();
        release_tx
            .send(())
            .expect("the exporter waits for its release");
        dropping.join().expect("the drop returns");

        assert!(dropped.is_ok(), "the drop took longer than {elapsed:?}");
        assert_eq!(
            *warnings.lock().expect("the warnings are lockable"),
            ["cannot flush the spans"]
        );
    }

    #[derive(Debug)]
    struct HangingExporter {
        entered: Mutex<Sender<()>>,
        release: Mutex<Receiver<()>>,
    }

    impl SpanExporter for HangingExporter {
        async fn export(&self, _batch: Vec<SpanData>) -> OTelSdkResult {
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
            Ok(())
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
