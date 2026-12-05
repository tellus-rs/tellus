#[cfg(feature = "traces")]
use crate::{ActorId, TraceRelation};
#[cfg(feature = "traces")]
use error_ext::StdErrorExt;
#[cfg(all(feature = "traces", feature = "cluster"))]
use opentelemetry::trace::{SpanId, TraceFlags, TraceId, TraceState};
#[cfg(feature = "traces")]
use opentelemetry::{
    Context,
    trace::{SpanContext, TraceContextExt},
};
#[cfg(feature = "traces")]
use std::any;
#[cfg(feature = "traces")]
use tracing::{Span, error, info_span};
#[cfg(feature = "traces")]
use tracing_opentelemetry::{OpenTelemetrySpanExt, SetParentError};
#[cfg(feature = "traces")]
use tracing_subscriber::{Registry, registry::LookupSpan};

#[cfg(feature = "cluster")]
pub(crate) const TRAILER_LEN: usize = 25;

// Named by `Sealed::note_trace` of a `pub` trait, so `pub`; the module is private.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Trace {
    #[cfg(feature = "traces")]
    context: Option<Box<SpanContext>>,
}

impl Trace {
    #[inline]
    pub(crate) fn current() -> Self {
        #[cfg(feature = "traces")]
        {
            let trace = |context: &Context| {
                let span = context.span();
                span.span_context()
                    .is_valid()
                    .then(|| Box::new(span.span_context().clone()))
            };

            let current = Span::current();
            let context = trace(&current.context()).or_else(|| {
                current
                    .with_subscriber(|(id, dispatch)| {
                        let registry = dispatch.downcast_ref::<Registry>()?;
                        registry.span(id)?.scope().skip(1).find_map(|span| {
                            tracing_opentelemetry::get_otel_context(&span.id(), dispatch)
                                .and_then(|context| trace(&context))
                        })
                    })
                    .flatten()
            });
            Self { context }
        }

        #[cfg(not(feature = "traces"))]
        Self {}
    }

    #[cfg(feature = "cluster")]
    pub(crate) fn from_trailer(trailer: &[u8; TRAILER_LEN]) -> Self {
        #[cfg(feature = "traces")]
        {
            let (trace_id, rest) = trailer.split_first_chunk::<16>().expect("25 bytes hold 16");
            let (span_id, flags) = rest.split_first_chunk::<8>().expect("9 bytes hold 8");
            let context = SpanContext::new(
                TraceId::from_bytes(*trace_id),
                SpanId::from_bytes(*span_id),
                TraceFlags::new(flags[0]),
                true,
                TraceState::NONE,
            );
            Self {
                context: context.is_valid().then(|| Box::new(context)),
            }
        }

        #[cfg(not(feature = "traces"))]
        {
            let _ = trailer;
            Self {}
        }
    }

    #[cfg(feature = "cluster")]
    pub(crate) fn trailer(&self) -> Option<[u8; TRAILER_LEN]> {
        #[cfg(feature = "traces")]
        {
            self.context.as_ref().map(|context| {
                let mut trailer = [0; TRAILER_LEN];
                trailer[..16].copy_from_slice(&context.trace_id().to_bytes());
                trailer[16..24].copy_from_slice(&context.span_id().to_bytes());
                trailer[24] = context.trace_flags().to_u8();
                trailer
            })
        }

        #[cfg(not(feature = "traces"))]
        None
    }

    #[cfg(feature = "traces")]
    fn follow_from(&self, span: &Span, relation: TraceRelation) {
        let Some(context) = &self.context else {
            return;
        };

        match relation {
            TraceRelation::Parent => {
                let parent = Context::new().with_remote_span_context(SpanContext::clone(context));
                match span.set_parent(parent) {
                    Ok(()) | Err(SetParentError::LayerNotFound | SetParentError::SpanDisabled) => {}

                    Err(error @ SetParentError::AlreadyStarted) => {
                        error!(
                            error = error.as_chain(),
                            "cannot set the parent of a message span"
                        )
                    }
                }
            }

            TraceRelation::Link => span.add_link(SpanContext::clone(context)),
        }
    }
}

#[cfg(feature = "traces")]
pub(crate) fn receive_span<A>(
    actor_id: ActorId,
    _actor: &A,
    trace: &Trace,
    relation: TraceRelation,
) -> Span {
    let span = info_span!(
        target: "tellus::traces",
        parent: None,
        "receive",
        %actor_id,
        actor = any::type_name::<A>(),
    );
    trace.follow_from(&span, relation);
    span
}

#[cfg(all(feature = "traces", feature = "persistence"))]
pub(crate) fn handle_span<A>(
    actor_id: ActorId,
    _actor: &A,
    trace: &Trace,
    relation: TraceRelation,
) -> Span {
    let span = info_span!(
        target: "tellus::traces",
        parent: None,
        "handle",
        %actor_id,
        actor = any::type_name::<A>(),
    );
    trace.follow_from(&span, relation);
    span
}

#[cfg(all(feature = "traces", feature = "persistence"))]
pub(crate) fn then_span<A>(actor_id: ActorId, _actor: &A, handle_trace: Trace) -> Span {
    let span = info_span!(
        target: "tellus::traces",
        parent: None,
        "then",
        %actor_id,
        actor = any::type_name::<A>(),
    );
    handle_trace.follow_from(&span, TraceRelation::Parent);
    span
}

#[cfg(feature = "traces")]
pub(crate) fn piped_span(actor_id: ActorId, trace: &Trace) -> Span {
    let span = info_span!(
        target: "tellus::traces",
        parent: None,
        "piped",
        %actor_id,
    );
    trace.follow_from(&span, TraceRelation::Parent);
    span
}

#[cfg(all(test, feature = "traces", feature = "cluster"))]
mod tests {
    use crate::traces::Trace;
    use opentelemetry::trace::{SpanId, TraceFlags, TraceId};

    /// The trailer is the trace ID, the span ID and the flags. Decoding the IDs back out of
    /// hardcoded bytes catches a transposed field, which a round trip cannot.
    #[test]
    fn a_trace_trailer_matches_its_pinned_layout() {
        let trailer = [
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, // trace ID
            17, 18, 19, 20, 21, 22, 23, 24, // span ID
            1,  // flags: sampled
        ];

        let trace = Trace::from_trailer(&trailer);
        let context = trace.context.as_deref().expect("a valid context");
        assert_eq!(
            context.trace_id(),
            TraceId::from_hex("0102030405060708090a0b0c0d0e0f10").expect("valid hex")
        );
        assert_eq!(
            context.span_id(),
            SpanId::from_hex("1112131415161718").expect("valid hex")
        );
        assert_eq!(context.trace_flags(), TraceFlags::SAMPLED);
        assert!(context.is_remote());
        assert_eq!(trace.trailer(), Some(trailer));
    }
}
