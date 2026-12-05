mod otel;

use crate::otel::{client_span, finished_span, received_span};
use opentelemetry::trace::{SpanId, TraceContextExt};
use std::time::Duration;
use tellus::{
    Actor, ActorContext, ActorRef, ActorSystem, Control, Incoming, ReplyTo, Timed, Unstashed,
};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tracing::{Instrument, Span, debug_span, info_span, instrument, level_filters::LevelFilter};
use tracing_opentelemetry::OpenTelemetrySpanExt;

const TIMEOUT: Duration = Duration::from_secs(5);

/// A message told inside a span which the log layer keeps and the OpenTelemetry layer drops is
/// received in a span whose parent is the exported span around it.
#[tokio::test]
async fn a_tell_inside_a_filtered_span_continues_the_exported_parent() {
    install();
    let (system, _) = filtering();
    let (client, sender) = client_span();
    let filtered = client.in_scope(|| debug_span!("filtered"));
    assert_filtered(&filtered);

    filtered.in_scope(|| system.root().tell(Message::Note));

    let received = received_span(system.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, sender.span_id());
    assert_eq!(received.span_context.trace_id(), sender.trace_id());
}

/// Of two exported ancestors of a filtered span, the nearer one becomes the parent.
#[tokio::test]
async fn a_tell_inside_a_filtered_span_continues_the_nearest_exported_ancestor() {
    install();
    let (system, _) = filtering();
    let (client, sender) = client_span();
    let nearer = client.in_scope(|| info_span!("nearer"));
    let nearer_context = nearer.context().span().span_context().clone();
    assert!(nearer_context.is_valid());
    let filtered = nearer.in_scope(|| debug_span!("filtered"));
    assert_filtered(&filtered);

    filtered.in_scope(|| system.root().tell(Message::Note));

    let received = received_span(system.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, nearer_context.span_id());
    assert_ne!(received.parent_span_id, sender.span_id());
    assert_eq!(received.span_context.trace_id(), sender.trace_id());
}

/// A message told inside a filtered span whose parent is filtered too is received in a span whose
/// parent is the exported span around both.
#[tokio::test]
async fn a_tell_inside_nested_filtered_spans_continues_the_exported_ancestor() {
    install();
    let (system, _) = filtering();
    let (client, sender) = client_span();
    let outer = client.in_scope(|| debug_span!("outer"));
    assert_filtered(&outer);
    let inner = outer.in_scope(|| debug_span!("inner"));
    assert_filtered(&inner);

    inner.in_scope(|| system.root().tell(Message::Note));

    let received = received_span(system.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, sender.span_id());
}

/// A message told from `receive` inside a filtered span entered by hand is received in a span
/// whose parent is the teller's `receive` span.
#[tokio::test]
async fn a_tell_inside_an_entered_filtered_span_continues_the_tellers_trace() {
    install();
    let (teller, mut filtered_rx) = filtering();
    let (target, _) = filtering();
    let (client, sender) = client_span();

    client.in_scope(|| {
        teller
            .root()
            .tell(Message::TellEntered(target.root().clone()))
    });

    assert_eq!(filtered_rx.recv().await, Some(true));
    let telling = received_span(teller.root().actor_id(), |span| {
        span.parent_span_id == sender.span_id()
    })
    .await;
    let received = received_span(target.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, telling.span_context.span_id());
}

/// A message told from a function instrumented at debug level is received in a span whose parent
/// is the teller's `receive` span.
#[tokio::test]
async fn a_tell_from_a_debug_instrumented_function_continues_the_tellers_trace() {
    install();
    let (teller, mut filtered_rx) = filtering();
    let (target, _) = filtering();
    let (client, sender) = client_span();

    client.in_scope(|| {
        teller
            .root()
            .tell(Message::TellInstrumented(target.root().clone()))
    });

    assert_eq!(filtered_rx.recv().await, Some(true));
    let telling = received_span(teller.root().actor_id(), |span| {
        span.parent_span_id == sender.span_id()
    })
    .await;
    let received = received_span(target.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, telling.span_context.span_id());
}

/// An ask polled inside a filtered span, itself inside the entered exported span, is received in a
/// span whose parent is that exported span.
#[tokio::test]
async fn an_ask_inside_a_filtered_span_continues_the_exported_parent() {
    install();
    let (system, _) = filtering();
    let (client, sender) = client_span();
    let filtered = client.in_scope(|| debug_span!("filtered"));
    assert_filtered(&filtered);

    system
        .root()
        .ask(TIMEOUT, Message::Ask)
        .instrument(filtered)
        .instrument(client)
        .await
        .expect("the actor replies");

    let received = received_span(system.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, sender.span_id());
}

/// An ask polled inside a filtered span whose exported parent is not entered is received in a
/// span whose parent is that exported span.
#[tokio::test]
async fn an_ask_inside_a_filtered_span_continues_its_declared_parent() {
    install();
    let (system, _) = filtering();
    let (client, sender) = client_span();
    let filtered = debug_span!(parent: &client, "filtered");
    assert_filtered(&filtered);

    system
        .root()
        .ask(TIMEOUT, Message::Ask)
        .instrument(filtered)
        .await
        .expect("the actor replies");

    let received = received_span(system.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, sender.span_id());
}

/// A reply sent through [ReplyTo] inside a filtered span is received in a span whose parent is
/// the responder's `receive` span.
#[tokio::test]
async fn a_reply_inside_a_filtered_span_continues_the_responders_trace() {
    install();
    let (asker, _) = filtering();
    let (responder, mut filtered_rx) = filtering();

    asker
        .root()
        .tell(Message::Forward(responder.root().clone()));

    assert_eq!(filtered_rx.recv().await, Some(true));
    let responding = received_span(responder.root().actor_id(), |_| true).await;
    received_span(asker.root().actor_id(), |span| {
        span.parent_span_id == responding.span_context.span_id()
    })
    .await;
}

/// The output of a future piped inside a filtered span is received in a span whose parent is the
/// piping `receive` span.
#[tokio::test]
async fn a_piped_output_inside_a_filtered_span_continues_the_piping_trace() {
    install();
    let (system, mut filtered_rx) = filtering();
    let (client, sender) = client_span();

    client.in_scope(|| system.root().tell(Message::Pipe));

    assert_eq!(filtered_rx.recv().await, Some(true));
    let root = system.root().actor_id();
    let piping = received_span(root, |span| span.parent_span_id == sender.span_id()).await;
    received_span(root, |span| {
        span.parent_span_id == piping.span_context.span_id()
    })
    .await;
}

/// A future piped inside a filtered span runs in a `piped` span whose parent is the piping
/// `receive` span.
#[tokio::test]
async fn a_future_piped_inside_a_filtered_span_runs_below_the_piping_trace() {
    install();
    let (system, mut filtered_rx) = filtering();
    let (client, sender) = client_span();

    client.in_scope(|| system.root().tell(Message::Pipe));

    assert_eq!(filtered_rx.recv().await, Some(true));
    let root = system.root().actor_id();
    let piping = received_span(root, |span| span.parent_span_id == sender.span_id()).await;
    finished_span("piped", root, |span| {
        span.parent_span_id == piping.span_context.span_id()
    })
    .await;
}

/// A timer started inside a filtered span fires a message received in a span whose parent is the
/// `receive` span which started it.
#[tokio::test]
async fn a_timer_started_inside_a_filtered_span_continues_the_starting_trace() {
    install();
    let (system, mut filtered_rx) = filtering();
    let (client, sender) = client_span();

    client.in_scope(|| system.root().tell(Message::Start));

    assert_eq!(filtered_rx.recv().await, Some(true));
    let root = system.root().actor_id();
    let starting = received_span(root, |span| span.parent_span_id == sender.span_id()).await;
    received_span(root, |span| {
        span.parent_span_id == starting.span_context.span_id()
    })
    .await;
}

/// A message told inside a filtered span without a parent starts a trace of its own, even when
/// that span is entered inside an exported one.
#[tokio::test]
async fn a_tell_inside_a_detached_filtered_span_starts_a_trace() {
    install();
    let (system, _) = filtering();
    let (client, sender) = client_span();
    let detached = debug_span!(parent: None, "detached");
    assert_filtered(&detached);

    client.in_scope(|| detached.in_scope(|| system.root().tell(Message::Note)));

    let received = received_span(system.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, SpanId::INVALID);
    assert_ne!(received.span_context.trace_id(), sender.trace_id());
}

fn install() {
    otel::install_with_log_layer(Some(LevelFilter::DEBUG));
}

fn filtering() -> (ActorSystem<Message>, UnboundedReceiver<bool>) {
    let (filtered_tx, filtered_rx) = mpsc::unbounded_channel();
    (ActorSystem::new(Filtering { filtered_tx }), filtered_rx)
}

fn assert_filtered(span: &Span) {
    assert!(is_filtered(span), "the span is logged but not exported");
}

/// Whether the span is enabled, by the log layer, but carries no OpenTelemetry context, since
/// the OpenTelemetry layer dropped it.
fn is_filtered(span: &Span) -> bool {
    !span.is_disabled() && !span.context().span().span_context().is_valid()
}

/// Sends from inside a filtered span as its messages ask, reporting whether that span was
/// filtered.
struct Filtering {
    filtered_tx: UnboundedSender<bool>,
}

impl Filtering {
    fn report(&self) {
        let _ = self.filtered_tx.send(is_filtered(&Span::current()));
    }

    #[instrument(level = "debug", skip_all)]
    fn tell_instrumented(&self, target: &ActorRef<Message>) {
        self.report();
        target.tell(Message::Note);
    }
}

#[derive(Debug)]
enum Message {
    Note,
    Ask(ReplyTo<()>),
    TellEntered(ActorRef<Message>),
    TellInstrumented(ActorRef<Message>),
    Forward(ActorRef<Message>),
    AskFiltered(ReplyTo<()>),
    Replied,
    Pipe,
    Piped,
    Start,
    Tick,
}

impl Actor for Filtering {
    type Message = Message;
    type State = ();
    type Error = !;
    type Timers = Timed;
    type Stash = Unstashed;

    fn init(&self, _: &ActorContext<Self::Message, Timed>) -> Result<Self::State, Self::Error> {
        Ok(())
    }

    fn receive(
        &self,
        context: &ActorContext<Self::Message, Timed>,
        incoming: Incoming<Self::Message>,
        state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        let Incoming::Message(message) = incoming else {
            return Ok(Control::Continue(state));
        };
        match message {
            Message::Ask(reply_to) => reply_to.reply(()),

            Message::TellEntered(target) => {
                let filtered = debug_span!("filtered");
                let _entered = filtered.enter();
                self.report();
                target.tell(Message::Note);
            }

            Message::TellInstrumented(target) => self.tell_instrumented(&target),

            Message::Forward(responder) => responder.tell(Message::AskFiltered(
                context.reply_to(|()| Message::Replied),
            )),

            Message::AskFiltered(reply_to) => debug_span!("filtered").in_scope(|| {
                self.report();
                reply_to.reply(());
            }),

            Message::Pipe => debug_span!("filtered").in_scope(|| {
                self.report();
                context.pipe_to_self(async {}, |()| Message::Piped);
            }),

            Message::Start => debug_span!("filtered").in_scope(|| {
                self.report();
                context.start_timer("tick", Message::Tick, Duration::from_millis(1));
            }),

            Message::Note | Message::Replied | Message::Piped | Message::Tick => {}
        }
        Ok(Control::Continue(state))
    }
}
