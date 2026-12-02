use opentelemetry::trace::TraceContextExt;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tellus::{Actor, ActorContext, ActorSystem, Control, Incoming, ReplyTo, Unstashed, Untimed};
use tracing::{
    Instrument, Span, Subscriber, info_span,
    span::{Attributes, Id},
};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{
    EnvFilter, Layer, Registry,
    layer::{Context, SubscriberExt},
};

const TIMEOUT: Duration = Duration::from_secs(5);

/// Without the OpenTelemetry layer the spans have no context to carry: messages flow as before,
/// and the actor handles them in a span which continues no trace.
#[tokio::test]
async fn without_the_layer_messages_flow_and_carry_no_context() {
    tracing::subscriber::set_global_default(Registry::default())
        .expect("no global subscriber is set yet");
    let system = ActorSystem::new(Probe);

    let has_context = system
        .root()
        .ask(TIMEOUT, Message)
        .instrument(info_span!("client"))
        .await
        .expect("the probe replies");

    assert!(!has_context);
}

/// The spans are at info level with the target `tellus::traces`: an `info` filter keeps them, and
/// `info,tellus::traces=off` drops them.
#[tokio::test]
async fn the_spans_pass_an_info_filter_and_are_dropped_by_their_target() {
    assert!(span_names_under("info").await.contains(&"receive"));
    assert!(
        !span_names_under("info,tellus::traces=off")
            .await
            .contains(&"receive")
    );
}

struct Probe;

#[derive(Debug)]
struct Message(ReplyTo<bool>);

impl Actor for Probe {
    type Message = Message;
    type State = ();
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, _: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        Ok(())
    }

    fn receive(
        &self,
        _context: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        if let Incoming::Message(Message(reply_to)) = incoming {
            let context = Span::current().context();
            reply_to.reply(context.span().span_context().is_valid());
        }
        Ok(Control::Continue(state))
    }
}

/// Records the name of every span it is told about.
struct SpanNames(Arc<Mutex<Vec<&'static str>>>);

impl<S> Layer<S> for SpanNames
where
    S: Subscriber,
{
    fn on_new_span(&self, attributes: &Attributes<'_>, _: &Id, _: Context<'_, S>) {
        self.0
            .lock()
            .expect("the span names are lockable")
            .push(attributes.metadata().name());
    }
}

/// The names of the spans created while a probe answers an ask, under the given filter.
async fn span_names_under(filter: &str) -> Vec<&'static str> {
    let names = Arc::new(Mutex::new(Vec::new()));
    let subscriber = Registry::default()
        .with(EnvFilter::new(filter))
        .with(SpanNames(names.clone()));
    let _default = tracing::subscriber::set_default(subscriber);
    let system = ActorSystem::new(Probe);

    system
        .root()
        .ask(TIMEOUT, Message)
        .await
        .expect("the probe replies");

    names.lock().expect("the span names are lockable").clone()
}
