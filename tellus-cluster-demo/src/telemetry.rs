//! Logging and tracing for the demo's binaries: log lines to stdout, and with an OTLP endpoint
//! also spans exported to it, the W3C trace context carried across HTTP requests.

use axum::{Router, extract::MatchedPath};
use error_ext::StdErrorExt;
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode};
use opentelemetry::{
    Context, KeyValue,
    propagation::{Extractor, Injector, TextMapPropagator},
    trace::TracerProvider,
};
use opentelemetry_otlp::{ExporterBuildError, WithExportConfig};
use opentelemetry_sdk::{
    Resource,
    propagation::TraceContextPropagator,
    trace::{SdkTracerProvider, SpanExporter},
};
use std::time::Duration;
use tower_http::trace::TraceLayer;
use tracing::{Span, field::Empty, info_span, warn};
use tracing_opentelemetry::{OpenTelemetrySpanExt, SetParentError};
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
    /// says, exported over gRPC as the service of the given name and instance. Must be called
    /// within a Tokio runtime. A failed export is logged.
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
    router.route_layer(
        TraceLayer::new_for_http()
            .make_span_with(server_span)
            .on_request(())
            .on_response(record_response)
            .on_failure(()),
    )
}

/// A span for a request to the given URL, named after its method and route, which starts a trace
/// of its own.
pub fn client_span(method: &str, route: &str, url: &str) -> Span {
    let name = format!("{method} {route}");
    info_span!(
        parent: None,
        "http",
        otel.name = name.as_str(),
        otel.kind = "client",
        otel.status_code = Empty,
        otel.status_description = Empty,
        http.request.method = method,
        url.full = url,
        http.response.status_code = Empty,
    )
}

/// Records a response's status on the span of its request, marking a server error as a failure.
pub fn record_status(span: &Span, status: StatusCode) {
    span.record("http.response.status_code", status.as_u16());
    if status.is_server_error() {
        span.record("otel.status_code", "ERROR");
    }
}

/// Marks the span as failed for the given reason.
pub fn record_failure(span: &Span, reason: &str) {
    span.record("otel.status_code", "ERROR");
    span.record("otel.status_description", reason);
}

/// Writes the span's trace context into the headers.
pub fn inject(span: &Span, headers: &mut HeaderMap) {
    TraceContextPropagator::new().inject_context(&span.context(), &mut HeaderInjector(headers));
}

/// Reads the trace context from the headers; without one, the context has no span.
fn extract(headers: &HeaderMap) -> Context {
    TraceContextPropagator::new().extract(&HeaderExtractor(headers))
}

fn provider<E>(exporter: E, service_name: &'static str, instance: &str) -> SdkTracerProvider
where
    E: SpanExporter + 'static,
{
    let resource = Resource::builder()
        .with_service_name(service_name)
        .with_attribute(KeyValue::new("service.instance.id", instance.to_string()))
        .build();
    SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource)
        .build()
}

fn server_span<B>(request: &Request<B>) -> Span {
    let method = request.method();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or(request.uri().path(), MatchedPath::as_str);
    let name = format!("{method} {route}");
    let span = info_span!(
        "http",
        otel.name = name.as_str(),
        otel.kind = "server",
        otel.status_code = Empty,
        http.request.method = %method,
        http.route = route,
        http.response.status_code = Empty,
    );
    match span.set_parent(extract(request.headers())) {
        Ok(()) | Err(SetParentError::LayerNotFound | SetParentError::SpanDisabled) => {}
        Err(error) => warn!(
            error = error.as_chain(),
            "cannot continue the request's trace"
        ),
    }
    span
}

fn record_response<B>(response: &Response<B>, _latency: Duration, span: &Span) {
    record_status(span, response.status());
}

struct HeaderInjector<'a>(&'a mut HeaderMap);

impl Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        match (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            (Ok(name), Ok(value)) => {
                self.0.insert(name, value);
            }
            _ => warn!(key, value, "cannot write a trace context header"),
        }
    }
}

struct HeaderExtractor<'a>(&'a HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(HeaderName::as_str).collect()
    }
}

#[cfg(test)]
mod tests {
    use crate::telemetry::{
        FLUSH_DEADLINE, Telemetry, client_span, extract, inject, provider, traced,
    };
    use axum::{Router, body::Body, routing::get};
    use http::{HeaderMap, Request};
    use opentelemetry::trace::{SpanId, SpanKind, TraceContextExt, Tracer, TracerProvider as _};
    use opentelemetry_sdk::{
        error::OTelSdkResult,
        trace::{InMemorySpanExporter, SdkTracerProvider, SpanData, SpanExporter},
    };
    use std::{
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
        field::{Field, Visit},
    };
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    use tracing_subscriber::{
        Layer, Registry,
        layer::{Context, SubscriberExt},
    };

    /// A trace context written into headers reads back as the same span context, marked remote.
    #[test]
    fn a_trace_context_round_trips_through_headers() {
        let (provider, _exporter) = in_memory();
        let _default = tracing::subscriber::set_default(subscriber(&provider));
        let span = client_span("GET", "/probe", "http://node1:8080/probe");
        let mut headers = HeaderMap::new();

        inject(&span, &mut headers);

        let sent = span.context().span().span_context().clone();
        let received = extract(&headers).span().span_context().clone();
        assert!(sent.is_valid());
        assert_eq!(received.trace_id(), sent.trace_id());
        assert_eq!(received.span_id(), sent.span_id());
        assert!(received.is_remote());
    }

    /// Headers without a trace context yield a context without a span.
    #[test]
    fn headers_without_a_trace_context_yield_none() {
        assert!(!extract(&HeaderMap::new()).span().span_context().is_valid());
    }

    /// A traced route handles a request in a server span named after its method and route, whose
    /// parent is the client span which sent the request.
    #[tokio::test]
    async fn a_traced_request_continues_the_clients_trace() {
        let (provider, exporter) = in_memory();
        let _default = tracing::subscriber::set_default(subscriber(&provider));
        let client = client_span("GET", "/probe", "http://node1:8080/probe");
        let mut headers = HeaderMap::new();
        inject(&client, &mut headers);
        let mut request = Request::get("/probe")
            .body(Body::empty())
            .expect("a valid request");
        *request.headers_mut() = headers;

        drop(probe_router().oneshot(request).await.expect("a response"));

        let client = client.context().span().span_context().clone();
        let server = server_span(&exporter);
        assert_eq!(server.span_context.trace_id(), client.trace_id());
        assert_eq!(server.parent_span_id, client.span_id());
    }

    /// A request without a trace context is handled in a server span which starts a trace.
    #[tokio::test]
    async fn an_untraced_request_starts_a_trace() {
        let (provider, exporter) = in_memory();
        let _default = tracing::subscriber::set_default(subscriber(&provider));
        let request = Request::get("/probe")
            .body(Body::empty())
            .expect("a valid request");

        drop(probe_router().oneshot(request).await.expect("a response"));

        assert_eq!(server_span(&exporter).parent_span_id, SpanId::INVALID);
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
        Registry::default()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("tellus-test")))
    }

    fn probe_router() -> Router {
        traced(Router::new().route("/probe", get(|| async { "probed" })))
    }

    fn server_span(exporter: &InMemorySpanExporter) -> SpanData {
        exporter
            .get_finished_spans()
            .expect("the finished spans are readable")
            .into_iter()
            .find(|span| span.span_kind == SpanKind::Server)
            .filter(|span| span.name == "GET /probe")
            .expect("a server span named GET /probe")
    }
}
