mod otel;

use crate::otel::{client_span, finished_span, finished_spans, is_span_of, received_span};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::Duration,
};
use tellus::{
    Actor, ActorContext, ActorId, ActorRef, ActorSystem, AppendError, Control, Effect,
    EncodedEvent, EventSourced, EventStore, InMemoryStore, Incoming, Nothing, Persistence,
    PersistenceId, ReplyTo, SchemaVersion, SeqNo, Stashed, StoredEvent, Unstashed, Untimed,
    Versioned,
};
use tokio::time::{sleep, timeout};
use tracing::Span;

const TIMEOUT: Duration = Duration::from_secs(5);

static COUNTERS_WITH_HANDLE_EXPORTED_BEFORE_THEN: Mutex<BTreeSet<ActorId>> =
    Mutex::new(BTreeSet::new());

/// A command is handled in a span whose parent is the span which sent it, and which ends when
/// `handle` returns, so it is exported before the continuations run. Its continuations run in a
/// span whose parent is the handling span, once the events are durable. A reply sent
/// from a continuation is hence received in a span whose parent is the continuation's span.
#[tokio::test]
async fn a_reply_from_a_continuation_continues_the_commands_trace() {
    let counters = ActorSystem::event_sourced(Counter, Persistence::new(InMemoryStore::default()));
    let system = ActorSystem::new(Asker);
    let (client, sender) = client_span();

    client.in_scope(|| {
        system
            .root()
            .tell(Message::Increase(counters.root().clone()))
    });

    let asker = system.root().actor_id();
    let counter = counters.root().actor_id();
    let asking = received_span(asker, |span| span.parent_span_id == sender.span_id()).await;
    let handling = finished_span("handle", counter, |span| {
        span.parent_span_id == asking.span_context.span_id()
    })
    .await;
    let continuing = finished_span("then", counter, |span| {
        span.parent_span_id == handling.span_context.span_id()
    })
    .await;
    let handle_exported = COUNTERS_WITH_HANDLE_EXPORTED_BEFORE_THEN
        .lock()
        .expect("not poisoned")
        .contains(&counter);
    assert!(handle_exported);
    received_span(asker, |span| {
        span.parent_span_id == continuing.span_context.span_id()
    })
    .await;
}

/// A command without continuations has no `then` span: of two commands, only the one with a
/// continuation runs one.
#[tokio::test]
async fn a_command_without_continuations_has_no_then_span() {
    otel::install();
    let counters = ActorSystem::event_sourced(Counter, Persistence::new(InMemoryStore::default()));
    let counter = counters.root().actor_id();

    counters.root().tell(Command::Bump);
    let count = counters
        .root()
        .ask(TIMEOUT, Command::Increase)
        .await
        .expect("the counter replies");
    assert_eq!(count, 2);

    finished_span("then", counter, |_| true).await;
    let thens = finished_spans()
        .iter()
        .filter(|span| is_span_of("then", counter, span))
        .count();
    assert_eq!(thens, 1);
}

/// The append between a command's `handle` and `then` spans runs in no span.
#[tokio::test]
async fn a_commands_append_runs_in_no_span() {
    otel::install();
    let store = SpanRecordingStore::default();
    let counters = ActorSystem::event_sourced(Counter, Persistence::new(store.clone()));

    let count = counters
        .root()
        .ask(TIMEOUT, Command::Increase)
        .await
        .expect("the counter replies");
    assert_eq!(count, 1);

    let span_names = store.span_names.lock().expect("not poisoned").clone();
    assert_eq!(span_names, [None]);
}

/// A command an event-sourced actor stashes and unstashes again is handled both times in a span
/// whose parent is the span which sent it, not the span of the command which unstashed it.
#[tokio::test]
async fn an_unstashed_command_keeps_its_senders_trace() {
    let system = ActorSystem::event_sourced(Deferring, Persistence::new(InMemoryStore::default()));
    let (first, first_sender) = client_span();
    let (second, _) = client_span();

    first.in_scope(|| system.root().tell(Deferral::Defer));
    second.in_scope(|| system.root().tell(Deferral::Release));

    let root = system.root().actor_id();
    let deadline = async {
        loop {
            let handlings = finished_spans()
                .into_iter()
                .filter(|span| is_span_of("handle", root, span))
                .filter(|span| span.parent_span_id == first_sender.span_id())
                .count();
            if handlings == 2 {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    timeout(TIMEOUT, deadline)
        .await
        .expect("the stashed command is handled twice under its sender's span");
}

struct Asker;

#[derive(Debug)]
enum Message {
    Increase(ActorRef<Command>),
    Counted,
}

impl Actor for Asker {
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
        if let Incoming::Message(Message::Increase(counter)) = incoming {
            counter.tell(Command::Increase(context.reply_to(|_| Message::Counted)));
        }
        Ok(Control::Continue(state))
    }
}

struct Counter;

#[derive(Debug)]
enum Command {
    Bump,
    Increase(ReplyTo<u64>),
}

impl EventSourced for Counter {
    type Command = Command;
    type Event = Increased;
    type State = u64;
    type Snapshot = Nothing;
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn persistence_id(&self) -> PersistenceId {
        PersistenceId::new("counter", "traced").expect("a valid ID")
    }

    fn init(&self) -> Result<Self::State, Self::Error> {
        Ok(0)
    }

    fn init_from_snapshot(&self, snapshot: Self::Snapshot) -> Result<Self::State, Self::Error> {
        match snapshot {}
    }

    fn handle(
        &self,
        context: &ActorContext<Self::Command>,
        incoming: Incoming<Self::Command>,
        _state: &Self::State,
    ) -> Result<Effect<Self>, Self::Error> {
        let counter = context.self_ref().actor_id();
        let effect = match incoming {
            Incoming::Message(Command::Bump) => Effect::persist(Increased),

            Incoming::Message(Command::Increase(reply_to)) => {
                Effect::persist(Increased).then(move |count| {
                    let handle_exported = finished_spans()
                        .iter()
                        .any(|span| is_span_of("handle", counter, span));
                    if handle_exported {
                        COUNTERS_WITH_HANDLE_EXPORTED_BEFORE_THEN
                            .lock()
                            .expect("not poisoned")
                            .insert(counter);
                    }
                    reply_to.reply(*count)
                })
            }

            Incoming::Terminated(_) => Effect::none(),
        };
        Ok(effect)
    }

    fn apply(&self, count: Self::State, _event: Self::Event) -> Self::State {
        count + 1
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Increased;

impl Versioned for Increased {
    const MANIFEST: &'static str = "increased";
    const VERSION: SchemaVersion = SchemaVersion::new(1);
}

struct Deferring;

#[derive(Debug)]
enum Deferral {
    Defer,
    Release,
}

impl EventSourced for Deferring {
    type Command = Deferral;
    type Event = Released;
    type State = bool;
    type Snapshot = Nothing;
    type Error = !;
    type Timers = Untimed;
    type Stash = Stashed;

    fn persistence_id(&self) -> PersistenceId {
        PersistenceId::new("deferring", "traced").expect("a valid ID")
    }

    fn init(&self) -> Result<Self::State, Self::Error> {
        Ok(false)
    }

    fn init_from_snapshot(&self, snapshot: Self::Snapshot) -> Result<Self::State, Self::Error> {
        match snapshot {}
    }

    fn handle(
        &self,
        context: &ActorContext<Self::Command, Untimed, Stashed>,
        incoming: Incoming<Self::Command>,
        released: &Self::State,
    ) -> Result<Effect<Self>, Self::Error> {
        let effect = match incoming {
            Incoming::Message(Deferral::Defer) if !released => {
                context
                    .stash(incoming)
                    .expect("an unbounded stash takes the command");
                Effect::none()
            }

            Incoming::Message(Deferral::Release) => {
                context.unstash_all();
                Effect::persist(Released)
            }

            Incoming::Message(Deferral::Defer) | Incoming::Terminated(_) => Effect::none(),
        };
        Ok(effect)
    }

    fn apply(&self, _released: Self::State, _event: Self::Event) -> Self::State {
        true
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Released;

impl Versioned for Released {
    const MANIFEST: &'static str = "released";
    const VERSION: SchemaVersion = SchemaVersion::new(1);
}

/// An event store which keeps no events and records the name of the span each append runs in, if
/// any.
#[derive(Clone, Default)]
struct SpanRecordingStore {
    span_names: Arc<Mutex<Vec<Option<&'static str>>>>,
}

impl EventStore for SpanRecordingStore {
    type Error = !;

    async fn append(
        &self,
        _: &PersistenceId,
        _: SeqNo,
        _: Vec<EncodedEvent>,
    ) -> Result<(), AppendError<Self::Error>> {
        let span_name = Span::current().metadata().map(|metadata| metadata.name());
        self.span_names
            .lock()
            .expect("not poisoned")
            .push(span_name);
        Ok(())
    }

    async fn read(
        &self,
        _: &PersistenceId,
        _: SeqNo,
        _: NonZeroUsize,
    ) -> Result<Vec<StoredEvent>, Self::Error> {
        Ok(Vec::new())
    }
}
