mod otel;

use crate::otel::{client_span, finished_span, finished_spans, is_span_of, received_span};
use opentelemetry::{
    Context,
    trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState},
};
use std::{
    num::{NonZeroU32, NonZeroUsize},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use tellus::{
    Actor, ActorConfig, ActorContext, ActorId, ActorRef, ActorSystem, Backoff, Control, Host,
    HostConfig, HostEnvelope, Hosted, Incoming, ReplyTo, RestartPolicy, Stashed,
    SupervisionStrategy, Timed, TraceRelation, Unstashed, Untimed,
};
use tokio::{
    sync::{Notify, mpsc, oneshot},
    task,
    time::{sleep, timeout},
};
use tracing::{Instrument, info_span};
use tracing_opentelemetry::OpenTelemetrySpanExt;

const TIMEOUT: Duration = Duration::from_secs(5);

/// A told message is received in a span whose parent is the span which told it, in the same trace.
#[tokio::test]
async fn a_told_message_continues_the_senders_trace() {
    let system = ActorSystem::new(Plain);
    let (client, sender) = client_span();

    client.in_scope(|| system.root().tell(Message::Note));

    let received = received_span(system.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, sender.span_id());
    assert_eq!(received.span_context.trace_id(), sender.trace_id());
    assert!(!received.parent_span_is_remote);
}

/// A told message keeps the sender's trace state, so a vendor's entry survives the hop.
#[tokio::test]
async fn a_told_message_keeps_the_senders_trace_state() {
    otel::install();
    let system = ActorSystem::new(Plain);
    let trace_state =
        TraceState::from_key_value([("vendor", "value")]).expect("the entry is valid");
    let upstream = SpanContext::new(
        TraceId::from_bytes([7; 16]),
        SpanId::from_bytes([7; 8]),
        TraceFlags::SAMPLED,
        true,
        trace_state,
    );
    let client = info_span!("client");
    client
        .set_parent(Context::new().with_remote_span_context(upstream))
        .expect("the client span has not started");

    client.in_scope(|| system.root().tell(Message::Note));

    let received = received_span(system.root().actor_id(), |_| true).await;
    assert_eq!(
        received.span_context.trace_id(),
        TraceId::from_bytes([7; 16])
    );
    assert_eq!(
        received.span_context.trace_state().get("vendor"),
        Some("value")
    );
}

/// With [TraceRelation::Link] the span for a message starts a trace of its own and links to the
/// span which sent it.
#[tokio::test]
async fn a_linked_actor_starts_a_trace_linking_to_the_sender() {
    let system = ActorSystem::with_config(
        Plain,
        ActorConfig::default().with_trace_relation(TraceRelation::Link),
    );
    let (client, sender) = client_span();

    client.in_scope(|| system.root().tell(Message::Note));

    let received = received_span(system.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, SpanId::INVALID);
    assert_ne!(received.span_context.trace_id(), sender.trace_id());
    let links = received
        .links
        .links
        .iter()
        .map(|link| link.span_context.span_id())
        .collect::<Vec<_>>();
    assert_eq!(links, [sender.span_id()]);
}

/// A request sent by an ask is received in a span whose parent is the asking span.
#[tokio::test]
async fn an_ask_continues_the_askers_trace() {
    let system = ActorSystem::new(Plain);
    let (client, sender) = client_span();

    system
        .root()
        .ask(TIMEOUT, Message::Ask)
        .instrument(client)
        .await
        .expect("the actor replies");

    let received = received_span(system.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, sender.span_id());
}

/// A reply delivered to an actor through [ActorContext::reply_to] is received in a span whose
/// parent is the span of the responder which replied.
#[tokio::test]
async fn a_reply_to_an_actor_continues_the_responders_trace() {
    let system = ActorSystem::new(Plain);
    let responder = ActorSystem::new(Plain);

    system
        .root()
        .tell(Message::Forward(responder.root().clone()));

    let responding = received_span(responder.root().actor_id(), |_| true).await;
    received_span(system.root().actor_id(), |span| {
        span.parent_span_id == responding.span_context.span_id()
    })
    .await;
}

/// An item stashed and unstashed again is received both times in a span whose parent is the span
/// which sent it, not the span of the message which unstashed it.
#[tokio::test]
async fn an_unstashed_message_keeps_its_senders_trace() {
    let system = ActorSystem::new(Stashing);
    let (first, first_sender) = client_span();
    let (second, _) = client_span();

    first.in_scope(|| system.root().tell(StashingMessage::Stash));
    second.in_scope(|| system.root().tell(StashingMessage::Unstash));

    let root = system.root().actor_id();
    let deadline = async {
        loop {
            let receipts = finished_spans()
                .into_iter()
                .filter(|span| is_span_of("receive", root, span))
                .filter(|span| span.parent_span_id == first_sender.span_id())
                .count();
            if receipts == 2 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(TIMEOUT, deadline)
        .await
        .expect("the stashed message is received twice under its sender's span");
}

/// An item which `init` stashes after a restart is received in a span which continues no trace,
/// not the trace of the message whose failure caused the restart.
#[tokio::test]
async fn an_item_stashed_after_a_restart_does_not_continue_the_failed_trace() {
    let system = ActorSystem::with_config(
        Restarting {
            restarted: AtomicBool::new(false),
        },
        ActorConfig::default().with_supervision_strategy(SupervisionStrategy::Restart(
            RestartPolicy {
                max_restarts: NonZeroU32::new(1).expect("1 is not zero"),
                backoff: Backoff::new(Duration::from_nanos(1), Duration::from_nanos(1))
                    .expect("the bounds are valid"),
                reset_after: Duration::ZERO,
            },
        )),
    );
    let (client, sender) = client_span();

    client.in_scope(|| system.root().tell(RestartingMessage::Fail));

    let root = system.root().actor_id();
    let fresh = received_span(root, |span| span.parent_span_id != sender.span_id()).await;
    assert_eq!(fresh.parent_span_id, SpanId::INVALID);
    assert_ne!(fresh.span_context.trace_id(), sender.trace_id());
}

/// A timer's message is received in a span whose parent is the span which started the timer.
#[tokio::test]
async fn a_timer_continues_the_trace_which_started_it() {
    let system = ActorSystem::new(Timing);
    let (client, sender) = client_span();

    client.in_scope(|| system.root().tell(TimingMessage::Start));

    let root = system.root().actor_id();
    let starting = received_span(root, |span| span.parent_span_id == sender.span_id()).await;
    received_span(root, |span| {
        span.parent_span_id == starting.span_context.span_id()
    })
    .await;
}

/// The output of a piped future is received in a span whose parent is the span which piped it.
#[tokio::test]
async fn a_piped_output_continues_the_trace_which_piped_it() {
    let system = ActorSystem::new(Plain);
    let (client, sender) = client_span();

    client.in_scope(|| system.root().tell(Message::Pipe));

    let root = system.root().actor_id();
    let piping = received_span(root, |span| span.parent_span_id == sender.span_id()).await;
    received_span(root, |span| {
        span.parent_span_id == piping.span_context.span_id()
    })
    .await;
}

/// A message sent from a piped future is received in a span whose parent is the `piped` span,
/// which is a child of the span which piped the future.
#[tokio::test]
async fn a_message_sent_from_a_piped_future_continues_the_trace_which_piped_it() {
    let target = ActorSystem::new(Plain);
    let system = ActorSystem::new(Plain);
    let (client, sender) = client_span();

    client.in_scope(|| system.root().tell(Message::PipeTell(target.root().clone())));

    let root = system.root().actor_id();
    let piping = received_span(root, |span| span.parent_span_id == sender.span_id()).await;
    let piped = finished_span("piped", root, |span| {
        span.parent_span_id == piping.span_context.span_id()
    })
    .await;
    let received = received_span(target.root().actor_id(), |_| true).await;
    assert_eq!(received.parent_span_id, piped.span_context.span_id());
}

/// The `piped` span stays open while the future runs, after the piping `receive` span has
/// finished, and finishes once the future has.
#[tokio::test]
async fn a_piped_span_closes_when_the_future_has_finished() {
    let system = ActorSystem::new(Plain);
    let (client, sender) = client_span();
    let (started_tx, started_rx) = oneshot::channel();
    let gate = Arc::new(Notify::new());

    client.in_scope(|| {
        system.root().tell(Message::PipeGated {
            started_tx,
            gate: gate.clone(),
        })
    });

    started_rx.await.expect("the piped future starts");
    let root = system.root().actor_id();
    let piping = received_span(root, |span| span.parent_span_id == sender.span_id()).await;
    assert!(
        !finished_spans()
            .iter()
            .any(|span| is_span_of("piped", root, span)),
        "the piped span is still open"
    );

    gate.notify_one();
    finished_span("piped", root, |span| {
        span.parent_span_id == piping.span_context.span_id()
    })
    .await;
}

/// The `piped` span starts at the `pipe_to_self` call, before the piping `receive` span has
/// finished, so it includes the time the task waits to be scheduled.
#[tokio::test]
async fn a_piped_span_starts_at_the_pipe_to_self_call() {
    let system = ActorSystem::new(Plain);
    let (client, sender) = client_span();

    client.in_scope(|| system.root().tell(Message::PipeAndBlock));

    let root = system.root().actor_id();
    let piping = received_span(root, |span| span.parent_span_id == sender.span_id()).await;
    let piped = finished_span("piped", root, |span| {
        span.parent_span_id == piping.span_context.span_id()
    })
    .await;
    assert!(piped.start_time < piping.end_time);
}

/// A message a host buffers while its entity stops is received by the next incarnation in a span
/// whose parent is the host's span which buffered it.
#[tokio::test]
async fn a_buffered_message_continues_the_hosts_trace() {
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let hold = Arc::new(Notify::new());
    let host = {
        let hold = hold.clone();
        Host::new(
            HostConfig::new(NonZeroUsize::new(4).expect("4 is not zero"))
                .with_idle_timeout(Duration::from_millis(50))
                .expect("50ms is not zero"),
            move |_: &u8, context: &ActorContext<HostEnvelope<u8, EntityMessage>>| {
                context.spawn(Entity {
                    events_tx: events_tx.clone(),
                    hold: hold.clone(),
                })
            },
        )
    };
    let system = ActorSystem::new(host);

    system.root().tell(HostEnvelope {
        key: 1,
        message: EntityMessage::Note,
    });
    let first = next_event(&mut events_rx).await;
    let passivating = next_event(&mut events_rx).await;
    assert_eq!(passivating, EntityEvent::Passivating(first.actor_id()));

    let (client, sender) = client_span();
    client.in_scope(|| {
        system.root().tell(HostEnvelope {
            key: 1,
            message: EntityMessage::Note,
        })
    });
    let routing = received_span(system.root().actor_id(), |span| {
        span.parent_span_id == sender.span_id()
    })
    .await;
    hold.notify_one();

    let second = next_event(&mut events_rx).await;
    assert_ne!(second.actor_id(), first.actor_id());
    received_span(second.actor_id(), |span| {
        span.parent_span_id == routing.span_context.span_id()
    })
    .await;
}

struct Plain;

#[derive(Debug)]
enum Message {
    Note,
    Ask(ReplyTo<()>),
    Forward(ActorRef<Message>),
    Replied,
    Pipe,
    PipeTell(ActorRef<Message>),
    PipeGated {
        started_tx: oneshot::Sender<()>,
        gate: Arc<Notify>,
    },
    PipeAndBlock,
    Piped,
}

impl Actor for Plain {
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
        context: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        match incoming {
            Incoming::Message(Message::Ask(reply_to)) => reply_to.reply(()),

            Incoming::Message(Message::Forward(responder)) => {
                responder.tell(Message::Ask(context.reply_to(|()| Message::Replied)))
            }

            Incoming::Message(Message::Pipe) => context.pipe_to_self(async {}, |()| Message::Piped),

            Incoming::Message(Message::PipeTell(target)) => context.pipe_to_self(
                async move {
                    task::yield_now().await;
                    target.tell(Message::Note)
                },
                |()| Message::Piped,
            ),

            Incoming::Message(Message::PipeGated { started_tx, gate }) => context.pipe_to_self(
                async move {
                    started_tx.send(()).expect("the test awaits the start");
                    gate.notified().await;
                },
                |()| Message::Piped,
            ),

            Incoming::Message(Message::PipeAndBlock) => {
                context.pipe_to_self(async {}, |()| Message::Piped);
                thread::sleep(Duration::from_millis(10));
            }

            Incoming::Message(Message::Note | Message::Replied | Message::Piped)
            | Incoming::Terminated(_) => {}
        }
        Ok(Control::Continue(state))
    }
}

struct Stashing;

#[derive(Debug)]
enum StashingMessage {
    Stash,
    Unstash,
}

impl Actor for Stashing {
    type Message = StashingMessage;
    type State = bool;
    type Error = !;
    type Timers = Untimed;
    type Stash = Stashed;

    fn init(
        &self,
        _: &ActorContext<Self::Message, Untimed, Stashed>,
    ) -> Result<Self::State, Self::Error> {
        Ok(false)
    }

    fn receive(
        &self,
        context: &ActorContext<Self::Message, Untimed, Stashed>,
        incoming: Incoming<Self::Message>,
        unstashed: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        match incoming {
            Incoming::Message(StashingMessage::Stash) if !unstashed => {
                context
                    .stash(incoming)
                    .expect("an unbounded stash takes the message");
            }

            Incoming::Message(StashingMessage::Unstash) => {
                context.unstash_all();
                return Ok(Control::Continue(true));
            }

            Incoming::Message(StashingMessage::Stash) | Incoming::Terminated(_) => {}
        }
        Ok(Control::Continue(unstashed))
    }
}

struct Restarting {
    restarted: AtomicBool,
}

#[derive(Debug)]
enum RestartingMessage {
    Fail,
    Fresh,
}

impl Actor for Restarting {
    type Message = RestartingMessage;
    type State = ();
    type Error = !;
    type Timers = Untimed;
    type Stash = Stashed;

    fn init(
        &self,
        context: &ActorContext<Self::Message, Untimed, Stashed>,
    ) -> Result<Self::State, Self::Error> {
        if self.restarted.swap(true, Ordering::Relaxed) {
            context
                .stash(Incoming::Message(RestartingMessage::Fresh))
                .expect("an unbounded stash takes the message");
            context.unstash_all();
        }
        Ok(())
    }

    fn receive(
        &self,
        _context: &ActorContext<Self::Message, Untimed, Stashed>,
        incoming: Incoming<Self::Message>,
        state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        if let Incoming::Message(RestartingMessage::Fail) = incoming {
            panic!("failing on purpose");
        }
        Ok(Control::Continue(state))
    }
}

struct Timing;

#[derive(Debug)]
enum TimingMessage {
    Start,
    Tick,
}

impl Actor for Timing {
    type Message = TimingMessage;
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
        if let Incoming::Message(TimingMessage::Start) = incoming {
            context.start_timer("tick", TimingMessage::Tick, Duration::from_millis(1));
        }
        Ok(Control::Continue(state))
    }
}

struct Entity {
    events_tx: mpsc::UnboundedSender<EntityEvent>,
    hold: Arc<Notify>,
}

#[derive(Debug)]
enum EntityMessage {
    Note,
    Die,
}

#[derive(Debug, PartialEq, Eq)]
enum EntityEvent {
    Noted(ActorId),
    Passivating(ActorId),
}

impl EntityEvent {
    fn actor_id(&self) -> ActorId {
        match self {
            EntityEvent::Noted(actor_id) | EntityEvent::Passivating(actor_id) => *actor_id,
        }
    }
}

impl Actor for Entity {
    type Message = Hosted<EntityMessage>;
    type State = ();
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, _: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        Ok(())
    }

    fn receive(
        &self,
        context: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        let actor_id = context.self_ref().actor_id();

        match incoming {
            Incoming::Message(Hosted::Message(EntityMessage::Note)) => {
                let _ = self.events_tx.send(EntityEvent::Noted(actor_id));
            }

            Incoming::Message(Hosted::Passivate) => {
                // Must be created before the report, which a release may follow at once!
                let released = self.hold.clone().notified_owned();
                let _ = self.events_tx.send(EntityEvent::Passivating(actor_id));
                let entity = context.self_ref().clone();
                task::spawn(async move {
                    released.await;
                    entity.tell(Hosted::Message(EntityMessage::Die));
                });
            }

            Incoming::Message(Hosted::Message(EntityMessage::Die)) => return Ok(Control::Stop),

            Incoming::Terminated(_) => {}
        }
        Ok(Control::Continue(state))
    }
}

async fn next_event(events_rx: &mut mpsc::UnboundedReceiver<EntityEvent>) -> EntityEvent {
    timeout(TIMEOUT, events_rx.recv())
        .await
        .expect("the entity reports in time")
        .expect("the entity is alive")
}
