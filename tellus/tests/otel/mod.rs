//! Exports the spans of a test binary to memory through the OpenTelemetry layer, so a test can
//! assert how tellus related them. One global subscriber serves every test of a binary; a test
//! finds its spans by the actors it spawned. The first install decides whether a log layer sits
//! beside the OpenTelemetry layer.

use opentelemetry::trace::{SpanContext, TraceContextExt, TracerProvider};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use std::{io, sync::OnceLock, time::Duration};
use tellus::ActorId;
use tokio::time::{sleep, timeout};
use tracing::{Span, info_span, level_filters::LevelFilter};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{Layer, Registry, fmt, layer::SubscriberExt};

const TIMEOUT: Duration = Duration::from_secs(5);

static EXPORTER: OnceLock<InMemorySpanExporter> = OnceLock::new();

/// Installs the global subscriber exporting to memory, unless it is installed already.
pub fn install() {
    install_with_log_layer(None);
}

/// Installs the global subscriber exporting to memory, unless it is installed already. With a log
/// level, a log layer filtered at that level sits beside the OpenTelemetry layer, which is then
/// filtered at info.
pub fn install_with_log_layer(log_level: Option<LevelFilter>) {
    EXPORTER.get_or_init(|| {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("tellus-tests");
        match log_level {
            Some(log_level) => tracing::subscriber::set_global_default(
                Registry::default()
                    .with(fmt::layer().with_writer(io::sink).with_filter(log_level))
                    .with(
                        tracing_opentelemetry::layer()
                            .with_tracer(tracer)
                            .with_filter(LevelFilter::INFO),
                    ),
            ),
            None => tracing::subscriber::set_global_default(
                Registry::default().with(tracing_opentelemetry::layer().with_tracer(tracer)),
            ),
        }
        .expect("no global subscriber is set yet");
        exporter
    });
}

/// A span outside of any actor, standing for the code which sends to one, with its context.
pub fn client_span() -> (Span, SpanContext) {
    install();
    let span = info_span!("client");
    let span_context = span.context().span().span_context().clone();
    assert!(
        span_context.is_valid(),
        "the OpenTelemetry layer is installed"
    );
    (span, span_context)
}

/// The first finished `receive` span of the given actor which matches.
pub async fn received_span<F>(actor_id: ActorId, matches: F) -> SpanData
where
    F: FnMut(&SpanData) -> bool,
{
    finished_span("receive", actor_id, matches).await
}

/// The first finished span of the given name and actor which matches.
pub async fn finished_span<F>(name: &str, actor_id: ActorId, mut matches: F) -> SpanData
where
    F: FnMut(&SpanData) -> bool,
{
    let found = async {
        loop {
            let found = finished_spans()
                .into_iter()
                .find(|span| is_span_of(name, actor_id, span) && matches(span));
            if let Some(span) = found {
                return span;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(TIMEOUT, found)
        .await
        .unwrap_or_else(|_| panic!("no matching {name} span of {actor_id}"))
}

/// Every span finished so far, of every test in this binary.
pub fn finished_spans() -> Vec<SpanData> {
    install();
    EXPORTER
        .get()
        .expect("the subscriber is installed")
        .get_finished_spans()
        .expect("the finished spans are readable")
}

/// Whether the span has the given name and names the given actor.
pub fn is_span_of(name: &str, actor_id: ActorId, span: &SpanData) -> bool {
    span.name == name
        && span.attributes.iter().any(|attribute| {
            attribute.key.as_str() == "actor_id" && attribute.value.as_str() == actor_id.to_string()
        })
}
