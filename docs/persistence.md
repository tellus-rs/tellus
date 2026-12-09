# Persistence

This document defines the guarantees of tellus persistence: event sourcing with optional
snapshots, behind the `persistence` feature. The implementation lives in
[`tellus/src/persistence`](../tellus/src/persistence). The integration tests in
[`persistence.rs`](../tellus/tests/persistence.rs) encode these guarantees; they run over the
in-memory store of the `persistence-in-memory` feature. Everything builds on the mechanics and
guarantees of [actors.md](actors.md).

## Overview

An event-sourced actor persists what happened, not what the state is. Commands arrive as ordinary
messages; [`EventSourced::handle`](../tellus/src/persistence/event_sourced.rs) validates a command
against the current state and decides which events it causes; the events are appended to an event
store and only then applied via `apply`, the one and only state transition. The state is therefore
a fold of the persisted events over a seed and is itself never stored: after a crash, a restart or
a redeployment it is recovered by replaying the events. Snapshots are an optional shortcut for
that replay, a discardable derivative of the events, never a source of truth.

The stores are pluggable behind two traits,
[`EventStore` and `SnapshotStore`](../tellus/src/persistence/store.rs), which operate on encoded
bytes; implementations live in separate backend crates, except the in-memory one for tests, which
`tellus` provides behind the `persistence-in-memory` feature. Everything below holds for any
conforming store.

A conforming store reads back every event and snapshot with manifest, schema version and payload
exactly as written. A manifest holds no NUL, so a store may keep it as text. The `persistence-tests`
feature, which implies `persistence`, adds the contract test suite
[`tellus::persistence_tests`](../tellus/src/persistence_tests.rs) which every store implementation
must pass. `event_store_contract` and `snapshot_store_contract` run all checks of one store, and
`snapshot_with_event_tail` checks the recovery read path across both. A backend crate runs the suite
from its integration tests against a real server, under a Tokio runtime.

## Defining an event-sourced actor

The [`EventSourced`](../tellus/src/persistence/event_sourced.rs) trait follows
[`Actor`](../tellus/src/actor.rs), split along the event-sourcing boundaries:

- `Command` is the type of the received messages; `Event` and `Snapshot` are the persisted types,
  both [`Versioned`](../tellus/src/persistence/versioned.rs) for schema evolution; actors without
  snapshots use the uninhabited `Nothing`.
- `Timers` is the timer mode, `Untimed` or `Timed`, as for `Actor` (see
  [actors.md](actors.md#timers)).
- `Stash` is the stash mode, `Unstashed` or `Stashed`, as for `Actor` (see
  [actors.md](actors.md#stashing)).
- `persistence_id` names the actor's event stream.
- `init` is the pure seed of the fold and `init_from_snapshot` its snapshot-based alternative;
  `recovered` runs once after recovery and is the place to touch the world.
- `handle` takes the state by reference and returns an
  [`Effect`](../tellus/src/persistence/effect.rs): `persist`/`persist_all` name the caused events,
  `stop`/`and_stop` stop the actor, and `then` attaches a continuation running once the events are
  durable and applied, the only safe place for outward-facing actions.
- `apply` folds one event into the state. `snapshot` optionally offers a snapshot after an effect
  with events, once its events have been applied and its continuations have run. It sees only the
  state, so a policy such as every 100 events counts in the state. An error or a panic in it or in
  encoding its snapshot, or a failed save, is logged and never fails the actor.

Spawning uses dedicated entry points carrying the [`Persistence`](../tellus/src/persistence.rs)
wiring, an event store plus optional snapshot store, codec and store timeout (see [Store
timeout](#store-timeout)), built as `Persistence::new(store.clone()).with_snapshot_store(store)`:
`ActorSystem::event_sourced` for the root and `ActorContext::spawn_event_sourced` for children, each
with a `_with_config` variant taking the ordinary `ActorConfig`. Unlike a plain actor value, which
only needs `Send`, an event-sourced one must also be `Sync`: it is borrowed across the store awaits
during recovery and settlement. Everything else, mailboxes, supervision, death watch and
termination, works exactly as for plain actors.

## Identity

An event stream is identified by a `PersistenceId`, an application-chosen pair of `entity_type` and
`entity_id` which is stable across incarnations, time and nodes: every spawn of "order 42" names the
same stream. It is unrelated to `ActorId`, which is fresh per spawn and distinguishes incarnations;
over time many `ActorId`s serve one `PersistenceId`.

`PersistenceId::new` fails unless both segments are non-empty, at most 255 bytes long and free of
slashes and NULs. Its error, `InvalidPersistenceId`, is `EmptySegment`, `SegmentTooLong`,
`SlashInSegment` or `NulInSegment`, each naming the `PersistenceIdSegment` it refers to.
`entity_type()` and `entity_id()` return the segments. The text form joins them as
`entity_type/entity_id`; `Display` writes it and `FromStr` parses it back, failing with
`MissingSeparator` on a string without a slash. With the `serde` feature, a `PersistenceId`
serializes as its text form and deserializes through `FromStr`, so a deserialized one is validated
like any other.

## Recovery

On every spawn and every restart, before the first command:

1. The latest snapshot, if any, is loaded; `init_from_snapshot` turns it into the state covering
   every event before the snapshot's sequence number. Without a snapshot, `init` produces the seed
   state.
2. The events from that sequence number on are read in order, in pages, and folded via `apply`.
   A page shorter than requested ends the replay, which is why `EventStore::read` requires a store
   to return fewer events than its `limit` only where the stream ends.
3. `recovered` runs exactly once on the resulting state. This is the place to touch the world:
   spawn children, re-arm timers, register with other actors.

`init` is skipped whenever a snapshot is loaded and used, and runs only when there is none or it is
discarded. So it must be nothing but the pure seed of the fold; world-touching work in `init` would
silently disappear the moment snapshots are enabled. `recovered` runs unless the actor is stopped
first, and never during replay.

An actor stopped by its parent before it ran skips recovery altogether, as a plain actor skips
`init` (see [actors.md](actors.md#the-actor-tree)). The store sees no load and no read, and neither
`init`, `init_from_snapshot` nor `recovered` runs. An actor stopped during recovery never runs
`recovered`, also when the stop arrives while recovery runs without awaiting.

With `type Stash = Stashed`, an event-sourced actor stashes through `handle` as a plain actor does
through `receive` (see [actors.md](actors.md#stashing)): a command stashed while the actor waits,
e.g. for a piped future, is received again after `unstash_all`, ahead of the mailbox. Both calls are
requests, gated on durability like the other effects. They take effect once the command's events are
durable, or once `recovered` has returned. They are discarded whenever the command fails before its
events are observed durable: a failed or panicking `handle`, a failure to encode an event, a
sequence number overflow, or an append which fails, panics or exceeds the store timeout. That holds
even if the store has committed the events, which a restart then replays. A failure once the actor
has observed a successful append, or when the command produces no events, in `apply` or in a
continuation, keeps them. The stash is runtime state like a timer, neither persisted nor recreated
by replay, but unlike a timer it survives a restart: the recovered state receives the stashed
commands first, after `recovered`.

A `Timed` event-sourced actor starts its timers (see [actors.md](actors.md#timers)) in `recovered`
and `handle`; `init` has no context. A timer is runtime state, neither persisted nor recreated by
replay, and a restart cancels it. `recovered` runs on every restart, so it is where to start the
timer again. A `then` continuation gets only the state and has no context, so it cannot start a
timer.

## Replay and live execution

`apply` is pure and total: no I/O, no failure, no dependence on the clock, on randomness or on
per-incarnation values such as `ActorRef`s. Replay runs the `apply` calls of the events after the
snapshot it starts from, if any, in the order the live actor ran them, on the events as decoded from
the store. It reconstructs the same state if every event and snapshot survives its codec's round
trip (see [Guarantees and limitations](#guarantees-and-limitations)). Effects never run during
replay; recovery is observable only through `recovered`.

## Effects and durability

`handle` returns an `Effect`: which events to persist, whether to stop, and what to do afterward.
Events are durable, as defined by the store, before they are applied. A continuation attached via
`then` runs after its events are durable and applied, and never on replay: it is the only safe place
for outward-facing actions such as replying to an ask or telling another actor. On an effect without
events, `then` runs right after `handle`.

All events of one `Effect` are appended atomically: after a crash the stream contains all of them
or none, never a prefix.

Durability of events is guaranteed; delivery of effects is not. A crash between the append and
`then` loses the continuation, and it is not re-run on recovery, so outward-facing actions are
at-most-once, exactly like `tell`. A panicking continuation fails the actor. Its events stay
durable, and the continuations after it are lost like those of a crash.

## Ordering

Writes are strict: a command is fully settled before the next incoming is taken from the mailbox.
Fully settled means that its events are durable and applied, its `then` has run and the save of a
due snapshot has been attempted. A failed snapshot save is logged at warn level, and settlement
still completes. The mailbox guarantees of [actors.md](actors.md) carry over unchanged: messages
from one sender arrive in send order, and a terminated signal arrives behind all messages the
terminated actor delivered. A parent's stop is honored before recovery, at any point during
recovery and between commands, never in the middle of one command settling, and the termination
sequence is the same as for any actor. A settlement takes at most the store timeout per store call,
so a stop waits for it at most that long for the append and that long again for a due snapshot save
(see [Store timeout](#store-timeout)).

## Failure and supervision

A failure of `handle`, a failure to encode an event, a failed append, an append exceeding the store
timeout, or a panic in `handle`, `apply` or a continuation is an actor failure and consults the
`SupervisionStrategy`, exactly like a failure of `receive` in a plain actor. `Restart` recovers by
replaying from the store, which also reconciles an ambiguous append. If the append reached the store
before the replay reads the stream, replay picks its events up. If not, they were never applied
either, since `apply` runs only after the append. An append which reaches the store only after the
replay is the one case replay does not reconcile (see [Store timeout](#store-timeout)). There is no
retry logic besides supervision.

Failures during recovery divide in two. A failure of `init`, `init_from_snapshot`, event decoding or
`apply`, or a stored event whose sequence number is not the next one expected, is deterministic: a
restart fails identically, and so it escalates through the restart limit to a stop. An undecodable
snapshot, one whose decoding panics included, is the one exception, discarded in favor of full
replay (see schema evolution below). A failure of `recovered`, or a failure or panic of a store
itself while loading the snapshot or reading events, the store timeout included, is an ordinary
startup failure, e.g. a struggling dependency, which a restart with backoff may well fix. A failed
snapshot load is deliberately not traded for full replay, so a snapshot store failure surfaces
through supervision instead of silently turning every recovery into a full replay.

A failure to save a snapshot, the store timeout included, is logged and never fails the actor:
losing a snapshot only makes the next recovery replay more events. `NoSnapshots`, the snapshot store
of a `Persistence` without one, drops an offered snapshot with a warning.

The log events of the failures above, and of a discarded snapshot, also name the actor's event
stream in the field `persistence_id`. Where a failure concerns a position in the stream, such as the
event a replay failed on, the log event carries that position too.
[observability.md](observability.md#logging) names the fields.

## Store timeout

Every store call is bounded by the timeout of its `Persistence`, which is
`Persistence::DEFAULT_TIMEOUT`, 10 s, unless `Persistence::with_timeout` sets another. That refuses
zero. A timeout the clock cannot represent from the start of a store call, e.g. `Duration::MAX`, is
capped there at about 30 years. The timeout bounds each call on its own: the snapshot load and every
page read of a recovery, and the append and the snapshot save of a settlement. A load or read which
exceeds it fails recovery like a store failure, and an append which exceeds it fails the actor like
a failed append. A snapshot save which exceeds it is logged like a failed save, and settlement
completes.

The timeout gives up on a call by dropping its future. That ends nothing the call has started
outside the process: a statement sent to a database server runs on there, and an append which the
actor has given up on may still store its events. The timeout is hence a backstop, not the way a
call ends. A store bounds its own calls, e.g. by a statement timeout in the server, and the sum of
its bounds stays below the `Persistence` timeout, so that the store's own failure, which is
definite, comes first. The README of
[tellus-persistence-postgres](../tellus-persistence-postgres/README.md#timeouts) says how for
PostgreSQL.

An append which exceeds the timeout is ambiguous: its events may have been stored or not, and the
logged error says so. As for any ambiguous append, the replay of the next incarnation decides,
provided the append has reached the store by the time the replay reads the stream. One case stays
open whatever the store bounds: a call which fails after the store has begun to commit and before
its answer has arrived, through a lost connection, a crash, or a stalled commit which the backstop
ends. Such an append can land after the replay. Its events are then in the stream but not in the
state. The next append claims the same position, conflicts and fails its command into supervision.
The restart after that conflict replays the late events, so the state matches the stream again, but
the command whose append conflicted is lost, like any command whose append fails.

A shutdown waits for a settlement under way, but only as long as its store calls take: at most the
timeout for the append, and at most the timeout again for a due snapshot save. An append which the
shutdown gives up on is ambiguous as above. The next incarnation's replay picks its events up if
they have landed by then. If they land later, they make that incarnation's next append conflict.

## Fencing

Every append is conditional on the expected next sequence number, and the store rejects an
append whose expectation does not match the stream head, below or above. Hence no two appends
extend a stream from the same head. Atomicity of each append batch is a separate requirement on
the store. Two incarnations of one `PersistenceId` can be alive at once, through a network
partition under remoting or through plain misconfiguration. Then one of them loses each append
race: its failure goes through supervision, and a restarted loser replays the winner's events
instead of overwriting them. The stream never loses events, and the store is the arbiter, not the
nodes.

This is optimistic concurrency, not exclusive ownership. A restarted loser may win the next
append race, so two live incarnations can alternate as writers of one stream, each append
consistent with the events before it. Keeping one writer for a whole period needs an ownership
fence in the store, which tellus does not provide.

## Sequence numbers

Sequence numbers are per `PersistenceId`, gapless, and start at 0, carried by the `SeqNo` type. A
`SeqNo` names either a stored event's position or the position at which the next event is appended,
which is `SeqNo::ZERO` for an empty stream. One type covers both because every use is a position
replay resumes at, never one it resumes after. A snapshot records the sequence number at which
replay resumes, the fencing expectation is the position the next append claims, and a read starts at
the given position inclusively. No position is ever converted between a position replay resumes at
and one it resumes after.

The last position is `u64::MAX`, and `SeqNo::succ` and `SeqNo::advanced_by` answer `None` beyond it.
A command whose events would advance a stream beyond it fails the actor under its supervision, and
nothing is appended. Replay fails recovery at a stored event at the last position, since no position
is left to resume at. `InMemoryStore` refuses such an append with `SeqNoOverflow`. A store may end
positions earlier: the PostgreSQL store keeps them in BIGINT columns, so they end at `i64::MAX` (see
the [limits](../tellus-persistence-postgres/README.md#limits) of its README).

## Schema evolution

Events outlive the code that wrote them, so the stored representation carries what evolution needs.
Every stored event and snapshot carries a manifest, a stable name independent of the Rust type path,
and a schema version, both outside the payload
([`Versioned`](../tellus/src/persistence/versioned.rs)); the payload itself is encoded
self-describingly by a [`Codec`](../tellus/src/persistence/codec.rs), CBOR by default.
`Persistence::with_codec` selects another codec, such as the provided `Json`, whose payloads are
readable in the store. `Json` fails to encode a NaN or an infinity, which JSON cannot represent.
Stored records do not name their codec, so it must not change once events are written. A custom
codec wraps its serializer's errors via `EncodeError::new` and `PayloadError::new`. Old versions can
be upcast on read by overriding `Versioned::decode`: the current code declares which versions it
still decodes and converts them while replaying. A version which is neither current nor upcast is
rejected on read, and the store is never rewritten. A stored manifest other than the type's
`Versioned::MANIFEST` is rejected as well, before `Versioned::decode` is called. A rejected event
fails recovery; a snapshot that can no longer be decoded is discarded and recovery falls back to
full replay, so snapshots never need migration code.

Both provided codecs write three kinds of value which they do not read back, and `Cbor` a fourth:

- **Nesting:** an event or snapshot can nest at most 127 sequences, maps, structs or newtype
  variants with `Json`. With `Cbor` it is 256, or 255 when the nesting is in newtype variants. A
  struct variant counts twice, so 63 and 127 of them nest. A deeper event is stored, but every
  recovery fails on it, and a deeper snapshot is discarded at every recovery. Input taken from
  outside, such as a JSON document a client sent, should therefore have its depth limited before it
  goes into an event.
- **`Some(None)`:** neither codec preserves it. `Some(None)`, `Some(())` and `Some(Value::Null)` are
  written as null and read back as `None`, so a recovered state differs from the live one without
  any error. A value with three states should be an enum, like
  `enum Patch<T> { Keep, Clear, Set(T) }`. For a struct field, `serde_with`'s `double_option` works
  too, since both codecs write a struct as a map and a missing field is a state of its own:

  ```rust
  #[serde(
      default,
      skip_serializing_if = "Option::is_none",
      with = "::serde_with::rust::double_option"
  )]
  nickname: Option<Option<String>>,
  ```

  It works only for struct fields, though, and all three attributes are needed.
- **Skipped elements:** a tuple variant or a tuple struct of two or more fields writes a
  `#[serde(skip_deserializing)]` field, but does not read it back. Neither codec decodes such a
  value, like `Reading(7, 99)` of `struct Reading(u32, #[serde(skip_deserializing)] u64)`. Such an
  event is stored, but every recovery fails on it, and such a snapshot is discarded at every
  recovery. With `Cbor`, a struct with a `#[serde(flatten)]` field or a sequence serialized without
  a known length can take the unread part as entries or elements of its own. Such a value inside it
  then still decodes. With `#[serde(skip)]` the field is not written either. Without
  `#[serde(deny_unknown_fields)]`, a struct with named fields reads a `skip_deserializing` field
  back as its default.
- **Addresses:** `Cbor` writes a `SocketAddr` or an `IpAddr` inside an internally tagged enum, an
  untagged enum or a flattened struct, but does not read it back. Such an event is stored, but every
  recovery fails on it, and such a snapshot is discarded at every recovery.

`EncodedEvent::manifest` and `EncodedSnapshot::manifest` are `Cow<'static, str>`: framework-created
values borrow `Versioned::MANIFEST` without allocating per event, while stores use the owned form
for manifests read from durable storage. Custom stores should bind or compare `manifest.as_ref()`
and build a value read from storage with `.into()` on the `String`.

## Testing

The methods of `EventSourced` are plain synchronous functions, so an entity's logic can be unit
tested without a system, a mailbox or a store. `init`, `init_from_snapshot`, `apply` and `snapshot`
take no context at all; replaying events is a fold of `apply` over `init`. `handle` and `recovered`
need an `ActorContext`, which `TestContext` provides with the `test-util` feature. `Effect::none`
persists nothing, e.g. for a command which only reads the state. With `test-util`, an `Effect` is
inspectable with `events` and `stop_requested`. `settle` runs it the way settlement does once the
events are durable: it applies the events to the state in order and then runs the `then`
continuations in order on the resulting state. Whatever a continuation sends to the entity itself is
read back with `take_incoming`.

```rust
use serde::{Deserialize, Serialize};
use std::assert_matches;
use tellus::{
    ActorContext, Effect, EventSourced, Incoming, Nothing, PersistenceId, ReplyTo,
    SchemaVersion, Unstashed, Untimed, Versioned,
    testing::{TestContext, settle},
};

struct Counter;

#[derive(Debug)]
enum Command {
    Increase(ReplyTo<u64>),
    Total(u64),
}

#[derive(Serialize, Deserialize)]
struct Increased;

impl Versioned for Increased {
    const MANIFEST: &'static str = "increased";
    const VERSION: SchemaVersion = SchemaVersion::new(1);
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
        PersistenceId::new("counter", "1").expect("the segments are valid")
    }

    fn init(&self) -> Result<Self::State, Self::Error> {
        Ok(0)
    }

    fn init_from_snapshot(&self, snapshot: Self::Snapshot) -> Result<Self::State, Self::Error> {
        match snapshot {}
    }

    fn handle(
        &self,
        _: &ActorContext<Self::Command>,
        incoming: Incoming<Self::Command>,
        _: &Self::State,
    ) -> Result<Effect<Self>, Self::Error> {
        match incoming {
            Incoming::Message(Command::Increase(reply_to)) => {
                Ok(Effect::persist(Increased).then(move |count| reply_to.reply(*count)))
            }

            _ => Ok(Effect::none()),
        }
    }

    fn apply(&self, count: Self::State, _: Self::Event) -> Self::State {
        count + 1
    }
}

let mut test_context = TestContext::new();
let reply_to = test_context.context().reply_to(Command::Total);

let effect = Counter
    .handle(
        test_context.context(),
        Incoming::Message(Command::Increase(reply_to)),
        &0,
    )
    .unwrap();
assert_eq!(effect.events().len(), 1);
assert!(!effect.stop_requested());

let settlement = settle(&Counter, 0, effect);
assert_eq!(settlement.state, 1);
assert!(!settlement.stop);
assert_matches!(
    test_context.take_incoming().as_slice(),
    [Incoming::Message(Command::Total(1))]
);
```

`settle` leaves out everything about the store: encoding, appending, snapshots and sequence
numbers. Those are covered by the contract suite every store passes, and by the tests of
`tellus` itself, which run the guarantees above over an in-memory store. `InMemoryStore::events`
and `InMemoryStore::snapshot` return what that store holds for a `PersistenceId`. A test which
spawns the entity, sends a command with `tell` and then reads the store has to wait for the
settlement, since `tell` returns before the command is handled; it mostly tests those guarantees
again.

## Guarantees and limitations

- An appended event is never modified or deleted: the stream is append-only and is the single
  source of truth.
- The recovered state is the live state if every event and snapshot survives its codec's round trip.
  Recovery runs `apply` over the decoded events, starting from the decoded snapshot if there is one,
  with effects suppressed and `recovered` as the only world-touching step. Live execution applies
  the original events, while recovery decodes the snapshot and the events. A lossy round trip, such
  as `Some(None)` or a `#[serde(skip)]` field, hence makes the two states differ without any error.
- Events of one effect are atomic and durable before they are applied; sequence numbers are
  gapless per `PersistenceId`.
- Conditional appends fence concurrent incarnations per append: of two appends from the same
  head one wins, the loser fails into supervision and replays. This is optimistic concurrency, not
  exclusive ownership: two live incarnations can alternate as writers.
- Outward-facing actions are at-most-once: a crash can lose a `then` continuation, never an
  event.
- Every store call is bounded by the store timeout, and so is a shutdown: it waits for a settlement
  under way at most the timeout per store call. An append given up on is ambiguous, and the replay
  of the next incarnation decides unless the append lands after it.
- Strict writes serialize commands: nothing overlaps a command's settlement, which bounds
  throughput per actor by store latency.
- Saving a due snapshot is part of settlement, so a command which triggers one also waits for the
  save. Snapshots shorten recovery; they do not speed up writes.
