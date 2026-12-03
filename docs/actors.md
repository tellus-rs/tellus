# Actors

This document explains how the tellus core works, from the public API down to the run loop:
defining actors, the actor tree, messaging, supervision and death watch. The implementation lives
in [`tellus/src`](../tellus/src). For a user-level summary see the [README](../tellus/README.md);
for event-sourced actors, which build on everything here, see [persistence.md](persistence.md).

## Overview

An actor is an independent unit of state processing one incoming message or signal at a time.
Message handling is typed and synchronous: `receive` of the [`Actor`](../tellus/src/actor.rs)
trait is a plain function from the current state and the incoming message to the next state, with
no future allocated or polled per message. Messaging via
[`ActorRef::tell`](../tellus/src/actor_ref.rs) is fire-and-forget and at-most-once, with
undeliverable messages dropped and logged as dead letters. Request-response builds on that
delivery: [`ActorRef::ask`](../tellus/src/request_response.rs) awaits a reply from outside the
actor tree and [`ActorContext::reply_to`](../tellus/src/request_response.rs) lets actors reply to
each other through their ordinary mailboxes.

Actors form a tree: an [`ActorSystem`](../tellus/src/actor_system.rs) spawns the root actor and
any actor spawns children via [`ActorContext::spawn`](../tellus/src/actor_context.rs); stopping an
actor stops its whole subtree, children first. An actor failing with an error or a panic is
stopped or restarted according to its [`SupervisionStrategy`](../tellus/src/actor_config.rs).

Death watch comes with an ordering guarantee: a terminated signal arrives behind all messages the
terminated actor has delivered to the watcher, so receiving it proves the watcher has seen every
message from that actor it will ever see.

Each actor runs as one Tokio task and owns a mailbox, unbounded by default.

## A first example

Condensed from [`01_hello.rs`](../tellus/examples/tutorials/getting_started/01_hello.rs), a root
actor which greets for the one message it receives and then stops:

```rust
let system = ActorSystem::new(Greeter);
system.root().tell(Greet("Tellus".to_string()));
system.terminated().await?;
```

```rust
impl Actor for Greeter {
    type Message = Greet;
    type State = ();
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, _: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        Ok(())
    }

    fn receive(
        &self,
        _: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        _: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        if let Incoming::Message(Greet(name)) = incoming {
            println!("Hello, {name}!");
        }
        Ok(Control::Stop)
    }
}
```

For a larger example see [`05_query.rs`](../tellus/examples/tutorials/getting_started/05_query.rs),
where a query actor asks every watched device for its reading and uses the ordering guarantee to
know when all readings are in.

## Defining an actor

The [`Actor`](../tellus/src/actor.rs) trait separates the actor value from its state:

- `Message` is the type of the received messages; actors which react to nothing use the
  uninhabited `Nothing`.
- `State` is rebuilt on every restart, while the actor value itself survives; stateless actors use
  `()`.
- `Error` is the failure type of `init` and `receive`; infallible actors use `!`, the never type.
- `Timers` is the actor's timer mode, `Untimed` or `Timed` (see timers below); only a timed
  actor's context has `start_timer` and `cancel_timer`.
- `Stash` is the actor's stash mode, `Unstashed` or `Stashed` (see stashing below); only a stashed
  actor's context has `stash` and `unstash_all`.

`init` creates the initial state and may already spawn children or send messages. `receive` takes
the state by value and returns [`Control`](../tellus/src/actor.rs): `Continue(next_state)`
designates the state handling the next message, `Stop` stops the actor. This makes an actor a
state machine over owned values, with no interior mutability required.

[`Incoming`](../tellus/src/actor.rs) is either `Message(M)` or the `Terminated(ActorId)` signal
for a watched actor. Handling both through one `receive` keeps signals ordered relative to
messages (see death watch below).

`receive` is synchronous, so it occupies a Tokio worker for its whole duration. An actor cannot be
stopped while `receive` runs, so a `receive` which never completes keeps all ancestors from
terminating. For long-running or blocking work, pipe a future to the actor itself (see piping
futures below).

## The actor tree

[`ActorSystem::new`](../tellus/src/actor_system.rs) spawns the root actor and
[`ActorContext::spawn`](../tellus/src/actor_context.rs) (available in `init` and `receive`) spawns
children, so every actor has a parent and the whole application forms a tree. Spawning returns the
child's `ActorRef` immediately; `init` runs inside the child's own task, and messages told before
it completes are queued in the mailbox.

Termination is bottom-up: a stopping actor first stops its children, each of which recursively
does the same, and only terminates itself once all descendants have. `ActorSystem::terminated`
resolves once the root, and therefore the entire tree, has terminated.

A child stopped by its parent before it ran never runs `init`, so nothing `init` would have sent
or spawned exists. A child spawned in the `receive` which returns `Control::Stop` is such a child
as long as its task has not been polled yet. It still runs the termination sequence, so its
watchers get their terminated signal and its parent terminates only behind it (see stopping and
termination below). A root whose system is stopped before the root ran skips `init` the same way.

## Configuration

[`ActorConfig`](../tellus/src/actor_config.rs) is passed via `spawn_with_config` or
`ActorSystem::with_config`, and for an event-sourced actor via `spawn_event_sourced_with_config` or
`ActorSystem::event_sourced_with_config`:

| Field                  | Default     | Meaning                                                                       |
| ---------------------- | ----------- | ----------------------------------------------------------------------------- |
| `mailbox_capacity`     | `Unbounded` | Mailbox capacity; excess messages become dead letters, with exceptions below   |
| `supervision_strategy` | `Stop`      | What happens when the actor fails: `Stop` or `Restart` with a `RestartPolicy`  |
| `trace_relation`       | `Parent`    | With `traces`, how the span for a message relates to the sender's span         |

`ActorConfig::default()` holds the defaults, and `with_mailbox_capacity`,
`with_supervision_strategy` and `with_trace_relation` each replace one field. `RestartPolicy::new(max_restarts)` paces the
restarts by `Backoff::default()`, which starts at 250 ms (`Backoff::DEFAULT_MIN`) and is capped at
4 s (`Backoff::DEFAULT_MAX`). It resets the restart count after 30 s without failure
(`RestartPolicy::DEFAULT_RESET_AFTER`). `with_backoff` and `with_reset_after` replace either.

An unbounded mailbox never drops messages, but an actor which cannot keep up grows it without limit.
A bounded mailbox applies no backpressure: sends to a full mailbox fail as dead letters, while
terminated signals, the outputs of piped futures, the replies to a `reply_to` and the messages a
`Host` buffered for an entity are still delivered.

Prefer a bounded mailbox: its capacity caps the memory taken by ordinary messages, and every dropped
message shows up as a dead letter at warn level instead of as a growing process. Size it by the
number of messages the protocol allows in flight or, failing that, by the largest burst the actor
should absorb. The default is unbounded only because no capacity fits every actor.

The capacity does not cap what the actor started itself. The outputs of its piped futures and the
replies to its `reply_to` destinations pass a full mailbox, up to one per future in flight and one
per open `ReplyTo`. Nothing limits how many of those are open. An actor which pipes a future or
opens a `reply_to` per request to a slow backend can hence hold far more than its capacity, unless
it bounds its open requests itself, e.g. with a window. An actor which stashes (see stashing below)
holds up to its capacity again in the stash.

The `serde` feature makes the whole configuration deserializable, so it can come from a config file.
It also derives serde for `PersistenceId` and the cluster's observation types. The invariants it
carries, `0 < min` and `min <= max` on the backoff bounds, live in
[`Backoff`](../tellus/src/backoff.rs): its fields are private and its constructor is fallible, and
deserialization is routed through that constructor via `#[serde(try_from = "...")]`. Every container
can therefore be plain public data, since no reachable `Backoff` value is invalid. A zero minimum is
rejected because it would make every step zero. The restart loop awaits the delay, so a zero delay
would let a failing `init` spin through its whole restart limit without ever yielding.

## References and identity

An [`ActorRef`](../tellus/src/actor_ref.rs) pairs an [`ActorId`](../tellus/src/actor_id.rs) (a
UUIDv7, so IDs are unique and time-ordered) with a sender, and is cheap to clone and share. Equality
and hashing go by the `ActorId` alone, so two references to the same actor compare equal however
they were obtained. `tell` never blocks: if the actor has terminated or a bounded mailbox is full,
the message is dropped and logged as a dead letter with the actor ID and message type. Even a
delivered message may go unprocessed if the actor stops first: delivery is at-most-once, end to end.

Internally the sender is the mailbox's sending half; with the `cluster` feature it can instead be a
remote sink forwarding to an actor on another node (see the `tellus::cluster` module docs), which
also makes `ActorRef` serializable. `ActorContext::self_ref` returns a plain `&ActorRef<M>`. The
context keeps it as a `SelfRef` (in [`actor_ref.rs`](../tellus/src/actor_ref.rs)), which adds a
type-erased handle for terminated signals to the actor's mailbox; watching hands that handle to the
watched actor (see death watch below).

## Request-response

Request-response is built on top of `tell`-style delivery, not beside it. A request message
carries a [`ReplyTo`](../tellus/src/request_response.rs), a single-shot destination for the reply:
the responder calls `reply` at most once, enforced by consumption, and cannot tell how the
`ReplyTo` was created. Both creators erase their delivery mechanism behind it, so further delivery
mechanisms can be added without changing the API.

[`ActorRef::ask`](../tellus/src/request_response.rs) is the boundary API, for code outside of any
actor: `main`, tests, HTTP handlers, spawned tasks. The given function builds the request around a
oneshot-backed `ReplyTo`, the request is sent like a tell, and the returned future resolves with
the reply. Since the caller is awaiting, failures are returned instead of only logged.
`AskError::MailboxFull` or `AskError::ActorTerminated` are returned if the request cannot be sent,
with the `cluster` feature also `AskError::NotEncodable`, `AskError::TooLarge` or
`AskError::EndpointNotStarted`. Against a remote actor a full outbound queue is reported as
`MailboxFull` and an unreachable node as `ActorTerminated`. `AskError::NoReply` is returned once it
is detected that no reply can arrive anymore, i.e. when the `ReplyTo` was dropped without a reply or
the actor stopped with the request still queued. That detection is best-effort, which is why every
ask carries a timeout. `AskError::Timeout` resolves the future once the given duration has elapsed
without a reply, e.g. against a responder which keeps the `ReplyTo` alive without replying. A late
reply is dropped as a dead letter. A reply which a responder on another node cannot send is a dead
letter too, followed by a best-effort notification that no reply will come; see
[cluster.md](cluster.md). `AskError` is `#[non_exhaustive]`, so a match on it needs a wildcard arm.
Cargo compiles tellus once per build with the features of every crate in it, so one crate's
`cluster` feature adds the three variants for all the others.

[`ActorContext::reply_to`](../tellus/src/request_response.rs) is the actor side: it creates a
`ReplyTo` which delivers the reply into this actor's own mailbox, converted into its message type
by the given function, typically an enum variant constructor. No future is created or awaited; the
reply arrives through `receive` like any other message, in the normal mailbox FIFO. A full bounded
mailbox does not refuse the reply. The asker waits for it, and a `ReplyTo` replies at most once. So
the mailbox exceeds its capacity by at most one reply per open `ReplyTo`. The reply still counts
against the capacity, so ordinary senders are refused until the mailbox has drained back under it.
The output of a piped future is delivered the same way (see piping futures below). On the asker's
node, the reply becomes a dead letter only if the asker has terminated. A reply from another node
can also be lost on its way, e.g. to a full outbound queue on the responder's node; see
[cluster.md](cluster.md). A panic in the conversion does not reach the responder: it is logged at
error level with the asker's ID, and no message is delivered. This side has no `NoReply`: a missing
reply goes unnoticed. An actor which must detect one therefore declares `type Timers = Timed`,
starts a timer per request and cancels it once the reply has arrived (see timers below).

Supervision composes with the retained mailbox: a request queued behind a failing message survives
a restart and is answered by the restarted state, while a request consumed by the failing
`receive` itself is not redelivered and hence resolves as `NoReply`.

With the `cluster` feature a `ReplyTo` is serializable and travels inside messages to other nodes,
so both `ask` and `reply_to` work against remote actors through the same API. It then also names
the actor the reply is delivered to, if one awaits it, which keeps a remote reply ordered with
that actor's other messages. [cluster.md](cluster.md) spells out which parts of this contract
carry over the wire and where the `NoReply` detection weakens further.

## Piping futures

[`ActorContext::pipe_to_self`](../tellus/src/actor_context.rs) is how an actor uses async code
without awaiting: it spawns the given future on a new Tokio task. Once the future is ready, it
delivers the output to the actor itself, converted into its message type by the given function, just
like `reply_to`. The actor keeps handling messages meanwhile. Blocking work is piped the same way,
since the `JoinHandle` of `tokio::task::spawn_blocking` is itself a future.

The output is enqueued like a tell to this actor, except that a full bounded mailbox does not refuse
it. Why not drop it like a tell? Because the actor waits for it. An actor which tracks the piped
work in its state, e.g. a journal with one write in flight, would wait forever for an output dropped
as a dead letter. The delivery forces a reservation past the capacity, as a host does for the
messages it buffered (see hosts below). The count hence stays balanced: ordinary senders are refused
until the actor has drained back under its capacity. Only the actor itself pipes futures, so the
outputs past the capacity are bounded by the futures it has in flight. The output becomes a dead
letter only if the actor has terminated. The task is not tied to the actor's lifecycle. Stopping
does not cancel it, since canceling at an `await` could cut an operation in half. After a restart
its output is received by the new state, like any message queued in the retained mailbox. An actor
which must tell outputs of an earlier incarnation apart gives each request an identifier and keeps
the open ones in its state.

Polls of the future and the conversion run under `catch_unwind`, the shared
`catch_panic_and_log_async`: a panic is logged at error level with the actor ID, and no message is
delivered. The task's `JoinHandle` is discarded, so without that log the panic would vanish
silently.

## Timers

Timers are opt-in per actor type: `type Timers = Timed;` in an `impl Actor` or `impl EventSourced`
gives the actor's `ActorContext<M, Timed, S>` the two methods below. With `Untimed`, the default of
`ActorContext<M>`, they do not exist, so an actor which has not declared timers cannot start one,
and it runs the loop without timers (see the run loop below). The two modes are the only
implementors of the sealed [`TimerMode`](../tellus/src/timers.rs). A function shared by timed and
untimed actors takes `&ActorContext<M, T, S>` with `T: TimerMode` and `S: StashMode` (see stashing
below); `&ActorContext<M>` is the untimed, unstashed context only.

[`ActorContext::start_timer`](../tellus/src/actor_context.rs) is how a timed actor messages itself
after a delay, e.g. for a deadline, a retry or an idle timeout: `start_timer(key, message, delay)`
delivers the message once the delay has elapsed. The key, a `&'static str`, names the timer:
starting a timer under a key in use replaces that timer, and `cancel_timer(key)` cancels the timer
under the key. A delay whose deadline the clock cannot represent, e.g. `Duration::MAX`, is capped at
about 30 years. The message of a replaced or canceled timer is dropped at once, under
`drop_containing_panic`, so a panicking destructor is logged and the actor continues.

The timer's message is delivered like a tell to itself, behind the items queued for the actor when
the timer is due, so a message which arrived before the deadline is handled before it. Unlike a
tell, a due timer takes no place in the mailbox ([`mailbox.rs`](../tellus/src/mailbox.rs)): it
does not count against the capacity of a bounded mailbox, so an actor never loses its own deadline,
and `queued` does not count it.

The run loop owns the timers: the timer table keeps one Tokio sleep, which the run loop polls.
Starting a timer moves the sleep only when the new deadline is earlier, so an idle timeout restarted
on every message costs no reset. Canceling a timer leaves the sleep alone, unless no timer remains,
which drops it. When the sleep elapses, the run loop fires every due timer: it records the timer's
position, the number of items received so far plus the number queued in the mailbox at that moment.
It reads the clock before the mailbox's length, so a timer whose deadline passes in between is left
for the next firing, behind any message queued meanwhile. It then sets the sleep to the next pending
deadline, or drops it once no timer is pending. Nothing is spawned per timer, and nothing enters the
mailbox. The run loop fires timers only between two items. A deadline which passes during a long
`receive`, or during the settlement of an event-sourced actor, hence fires once that has finished,
behind any message which arrived meanwhile.

A fired timer waits in the actor's timer table ([`timers.rs`](../tellus/src/timers.rs)) with its
message, and the table counts the items the run loop receives. Once that count reaches a fired
timer's position, the run loop takes the timer instead of the next item, so the timer lands right
behind the items which were queued when it fired. Those items are still there, since only the run
loop removes items, and positions never decrease, so fired timers are taken in the order they fired.
Every `start_timer` draws a new generation from a counter which only goes up. When the run loop
takes a fired timer, it looks up the timer's slot. If the slot still holds the timer of that
generation, the timer's message is passed to `receive`. Otherwise the timer has been canceled or
replaced since, and it is dropped. A canceled or replaced timer is hence never received, even when
it was due already. The run loop takes one fired timer per iteration, received or dropped, so
skipping many stale timers still charges the cooperative budget and checks the stop signal between
them.

Which loop an actor runs is decided by its `Timers` and `Stash` types before its task is spawned
([`actor_context.rs`](../tellus/src/actor_context.rs)), one task future per combination. An
`Untimed` actor runs the loop without timers, which neither polls a sleep nor counts items. A `Timed`
one runs the loop which does both from its first iteration. No loop checks a mode. A `Timed` actor
which has no timer pending still pays for the timed loop.

A restart cancels all timers, fired ones included, since a timer encodes a deadline of the old
state; termination drops them after the messages drained from the mailbox and the stashed items (see
stopping and termination below). Either way their messages are dropped under
`drop_containing_panic`, so a panicking destructor is logged and contained.

Timers need Tokio's time driver. `start_timer` creates the sleep, so on a runtime built without the
driver it panics in the actor's own code, and the actor fails under its supervision as for any
other panic there. Timers are not the only user of the driver: a restart's backoff delay, the
timeout of `ActorRef::ask`, the store timeout of an event-sourced actor and a host's idle timeout
need it as well, in timed and untimed actors alike. Without the driver, an actor whose supervision
would restart it stops instead and terminates as usual. A host with an idle timeout fails its
`init`, under its own supervision. An event-sourced actor fails its recovery.
`#[tokio::main]` provides the driver; a runtime built by hand needs `enable_time` or `enable_all`.

In a unit test no timer fires by itself (see testing below). `TestContext::timed` creates the
context of a timed actor, and [`TestContext::timers`](../tellus/src/testing.rs) lists the pending
timers with the time remaining. `TestContext::fire_timer` fires one as the run loop would, whatever
its delay. `take_incoming` then returns its message behind the items which were queued when it
fired, unless the actor cancels or replaces the timer first. `fire_timer` returns `false` for an
unknown key and for a timer which has fired already.

## Stashing

An actor which waits for something, e.g. the output of a piped future, sometimes must not handle
other messages before it arrives. [`ActorContext::stash`](../tellus/src/actor_context.rs) defers
such a message. It takes the `Incoming` as `receive` got it, so a terminated signal keeps its place
behind the messages of the stopped actor, and the death watch ordering guarantee survives stashing.
`ActorContext::unstash_all` hands everything stashed back to the run loop, which receives it one
`receive` per item and in the order it was stashed, so per-sender FIFO holds. The actor decides what
it defers and when it handles it, which keeps the explicitness of synchronous handlers; an `await`
would defer everything. Akka Typed's `StashBuffer` is the model, with three differences: a full
stash hands the item back instead of throwing, signals can be stashed, and unstashed items go
through the run loop one `receive` at a time instead of being handled inside the call.

Stashing is opt-in per actor type: `type Stash = Stashed;` in an `impl Actor` or `impl EventSourced`
gives the actor's `ActorContext<M, T, Stashed>` the two methods. With `Unstashed`, the default of
`ActorContext<M, T>`, they do not exist, so an actor which has not declared a stash cannot stash, and
it runs the loop without a stash (see the run loop below). The two modes are the only implementors
of the sealed [`StashMode`](../tellus/src/stash.rs).

`stash` and `unstash_all` are requests. They take effect once the item at hand is settled: for a
plain actor when `receive` or `init` has returned successfully, for an event-sourced one when
`recovered` has returned or once the command's events are durable (see
[persistence.md](persistence.md)). A failure before that discards them, so an actor which stashes
the item it is handling and then fails does not get that item back after the restart. An append
which fails or exceeds the store timeout discards them too, even if the store has committed its
events. The requests made while handling one item take effect in the order they were made:
`stash(x)` followed by `unstash_all` hands `x` back, while `unstash_all` followed by `stash(x)`
keeps it stashed.

The run loop receives unstashed items ahead of a due timer and of the mailbox; only a stop by the
parent comes first. Timers keep their positions, which count mailbox receptions only (see timers
above), so unstashed items never move a timer ahead of the messages queued before it fired. The
items one `unstash_all` hands back form a drain. An `unstash_all` made while receiving one of them
is held until the drain is over. It then takes effect right away if the stash is smaller than when
the drain began, and otherwise once one item from the mailbox has been received. A due timer does
not count as that item. An actor which stashes every item again, as a retry loop does, hence waits
for its next message instead of draining forever. Each immediate release needs a smaller stash than
the drain before it began with, so the mailbox waits behind at most as many drains as there are
stashed items. A drain thus cannot starve the mailbox.

The stash has the capacity of the mailbox: unbounded with an unbounded mailbox, `n` with a mailbox
bounded to `n`, counting the unstashed items not received yet and the requests made so far. A
terminated signal skips that capacity and does not count, as it does in the mailbox. A stashed
message counts whatever its origin, so the outputs of piped futures and the replies to `reply_to`
destinations, which pass a full mailbox, do not pass a full stash. A full stash hands the incoming
back as the error of `stash`, and the actor decides what to do with it. A stashed item has left the
mailbox and frees its capacity, so a bounded actor holds at most twice its capacity in mailbox and
stash together. `queued` counts the mailbox only.

The stash lives on the context ([`stash.rs`](../tellus/src/stash.rs)). A restart hands every stashed
item back. After `init`, or after recovery and `recovered` for an event-sourced actor, the new state
first receives the rest of a drain which the restart interrupted, and then the stashed items in the
order of each item's last `stash`. Had nothing failed, the drain would have gone on with its rest,
and the actor's next `unstash_all` would have handed back the stash in that order. An Akka Typed
`StashBuffer` kept across the restart holds the items in the same order. The new state decides for
itself what to do with them. Termination drops the stashed items like the queued ones, under
`drop_containing_panic`, so a `ReplyTo` stashed inside a request resolves its `ask` as `NoReply`.
`unwatch` drops every terminated signal of the unwatched actor from the stash. That includes the
signals already unstashed but not received yet, and those stashed earlier in the same `receive`. A
signal stashed after `unwatch` is kept, so the actor receives it once it unstashes. An unstashed
item skips the unwatch check of the run loop, which consumed the watch when the signal first
arrived. Event-sourced actors stash the same way through `handle`, since both run loops take their
next item through the same code. A `Stashed` actor which never stashes pays one length check per
item in the run loop and one check for requests once the item is settled. An `Unstashed` actor pays
nothing, since its loop holds no stash code.

In a unit test, `TestContext::stashed` creates the context of a stashed actor and
`TestContext::timed_stashed` one with timers. [`TestContext::take_stashed`](../tellus/src/testing.rs)
returns what the actor has stashed and `TestContext::take_unstashed` what `unstash_all` handed to the
run loop, in the order it would be received. Both apply the requests made so far first (see testing
below).

## Mailboxes

A mailbox ([`mailbox.rs`](../tellus/src/mailbox.rs)) is a FIFO channel of `Incoming<M>` split
into a `MailboxHandle` (the sending half, cloned into every `ActorRef`) and a `Mailbox` (the
receiving half, owned by the actor's run loop). Messages from one sender are received in the order
they were sent.

The channel ([`channel.rs`](../tellus/src/channel.rs)) is a queue behind one lock with a single
waker slot. A sender appends under the lock and wakes the receiver only after releasing it. Once
the receiver's own batch has run empty, it swaps the whole queue for that empty batch under the
lock, so a backlog costs one lock acquisition per batch instead of one per item. If the queue was
empty as well, the receiver parks. Before that, it frees each buffer with room for more than 1024
items. The memory of a burst is hence not kept for the actor's lifetime, but a later burst beyond
1024 items allocates again.

The underlying channel is always unbounded; a bounded mailbox is enforced by a lock-free reservation
counter ([`quota.rs`](../tellus/src/quota.rs)) in front of it: a message reserves capacity before it
is enqueued and releases it when it is received. A terminated signal enqueues into the same FIFO
channel, which keeps it behind the queued messages. It bypasses the capacity check, since a
terminated signal must never be dropped.

An actor reads its own mailbox depth through `ActorContext::queued`: the number of items not
received yet, terminated signals included. Due timers are not items, so they are not counted (see
timers above), and neither are stashed items (see stashing above). An actor which writes to a
database or a socket can flush once its mailbox has run empty, and one which is overloaded can shed
load, both as part of its own protocol. For the actor itself the value is a lower bound, since only
the actor removes items. The run loop drops the terminated signals of unwatched actors before
`receive` sees them, so the count can exceed what `receive` will get by that many. `queued` reads
the length of the shared queue under its lock and adds the items left in the receiver's batch, which
the receiver records with every receive. The depth is deliberately not on `ActorRef`: for a remote
reference it would need a round trip, so other actors ask through the actor's protocol. Nor is it
flow control, since senders do not see it; for that, bound the mailbox.

The mailbox also owns watcher registration ([`watch.rs`](../tellus/src/watch.rs)): watchers are
collected in a map keyed by watcher ID which termination takes and closes atomically. A watcher
racing with termination hence either registers in time and is signaled, or fails registration and
learns immediately that the actor has terminated. Either way no watcher is lost. Registration is
O(1) and two-sided: watching twice registers once as a property of the map, and each watching actor
records what it watches, so `unwatch` and the watcher's own termination deregister it. Dead watchers
hence never accumulate.

## The run loop

`spawn` in [`actor_context.rs`](../tellus/src/actor_context.rs), reached via
`ActorContext::spawn_with_config` and by `spawn_root`, spawns one Tokio task per actor. It runs one
of four task futures, chosen by the actor's `Timers` and `Stash` types (see timers and stashing
above):

1. Probe whether the parent has stopped this actor, and if so go to step 4 without running `init`.
   Otherwise run `init`; a failure is fed to supervision just like a failure of `receive`, so under
   `Restart` even the first initialization is retried.
2. Loop: wait (biased) for the parent's stop signal, a due timer, a fired timer whose position has
   been reached, or the next item from the mailbox. Fire a due timer instead of receiving anything;
   pass the message of a fired timer, or the item, to `receive`. An `Untimed` actor's loop waits
   for the stop signal and the mailbox alone. A `Stashed` actor's loop takes an unstashed item
   first, behind the stop signal only (see stashing above).
3. Map the result to an outcome: `Continue` carries the next state, an error or panic consults the
   `SupervisionStrategy` (`Restart` or `Stop`), `Control::Stop` stops.
4. On stop, run the termination sequence below.

An event-sourced actor runs one of four task futures of its own, chosen the same way, in
[`persistence/spawn.rs`](../tellus/src/persistence/spawn.rs) and described in
[persistence.md](persistence.md). Recovery takes the place of step 1, and `handle` plus the
settlement of its effect take the place of `receive`. It shares the wait of step 2 (the
`next_incoming` macros), the restart decision (`should_restart`) and `terminate` with the four loops
above.

Both `init` and `receive` run under `catch_unwind`, so a panic is handled exactly like a returned
error: logged with the actor ID and fed to supervision. An error is logged with its source as a
separate field, so a wrapped cause stays queryable instead of being flattened into the message. The
biased select ensures a stop signal is honored before further queued messages once the parent is
stopping, and a due timer is fired before the next item is taken. For both, one item can go first
when the cooperative budget runs out. Before each wait, the loop consumes one unit of Tokio's
cooperative budget (`consume_budget`). The mailbox's receive is not part of that budget, so without
this a mailbox which never runs empty would keep the actor's task ready forever. Once the budget is
used up, the actor yields its worker. Other tasks, timers and its own stop signal then get to run,
also on a current-thread runtime.

## Tracing

With the `traces` feature, the run loop handles each message inside a `receive` span, and each item
in the mailbox carries the trace of the span which sent it, timers, piped futures, a host's buffer
and the stash included. A terminated signal carries no trace. Without the feature the trace is a
zero-sized value and the run loop enters no span. The spans, the relation to the sender and the
setup are in [observability.md](observability.md#tracing).

## Stopping and termination

Every actor owns a Tokio watch channel; its children hold receiver clones and every child task
selects on it (the "parent stopping" branch of the run loop). The termination sequence, in
`terminate` and `stop_children` in [`actor_context.rs`](../tellus/src/actor_context.rs):

```mermaid
sequenceDiagram
    participant A as stopping actor
    participant C as children
    participant W as watchers
    A->>A: drop state (destructors run)
    A->>A: drain mailbox, drop queued, stashed and timer messages
    A->>A: unwatch every watched actor
    A->>C: stop signal (watch channel)
    C->>C: same sequence, recursively
    C-->>A: channel closed (all receivers dropped)
    A->>A: drop actor value (destructors run)
    A->>W: terminated signals (into their mailboxes)
```

The state goes first: it is consumed by the `receive` which decided to stop, or dropped right
where the parent's stop signal is received, in both cases before the children are stopped. A
resource an actor keeps in its state is hence gone while its children may still be running; what
outlives the whole subtree belongs in the actor value.

The closed channel is the completion barrier: a child drops its receiver clone only when its task
ends, so the channel closing proves every child has terminated. Only then does the actor drop its
own value and finally signal its watchers: a terminated signal must prove that the actor's
destructors have run.

An actor stopped by its parent before it ran has no state to drop, since `init` never ran, and
otherwise runs the same sequence. It is a normal stop, not a failure, so supervision is not
consulted. Its watchers get an ordinary terminated signal once its actor value has been dropped.
Whether a child has run before its parent stops it is up to the scheduler. On a current-thread
runtime, a child spawned in the `receive` which stops its parent has not. On a multi-thread runtime,
another worker may already have run its `init`.

The mailbox is closed and drained in one step right after the state is dropped and before the
children are stopped, so senders observe the termination while the children still stop. A send
accepted before the closure is drained with the queue, and a local send which observes the closure
is refused as `ActorTerminated`. A request from another node is refused only once it arrives, so its
ask ends as `NoReply` or `Timeout` instead (see [cluster.md](cluster.md)). The destructors of the
drained messages run as part of the sequence, outside the mailbox's lock. A request still queued at
closure is hence detached at closure and dropped during termination, which resolves its ask as
`NoReply` instead of pending forever. The ask's deadline can still expire before its reply channel
closes. The stashed items are dropped after the drained ones and the messages of the actor's timers
after those, so a `ReplyTo` inside one resolves its ask as `NoReply` too. The actor then unwatches
every actor it watches, still before the children are stopped.

The root actor has no parent, so `ActorSystem::stop` is that channel from the outside: it sends on
the very sender which keeps the root alive, shared between the system and the root's watcher
registry. Dropping a system therefore still stops nothing, since the registry holds the other
reference. The root stops where it would stop for a parent, between messages and never inside one.
The message it is handling is finished first and, for an event-sourced actor, so is its settlement,
whose store calls each wait at most the store timeout (see
[persistence.md](persistence.md#store-timeout)).
Its `then` continuations run once the events are durable, so the acknowledgment of a settled command
is still sent. The commands still queued are drained, and their asks resolve as `NoReply`. Await
`ActorSystem::terminated` for the tree to be gone. Without `ActorSystem::stop`, a root actor would
need a message of its own for shutdown. An actor whose message type is not its own to choose, such
as a `Host`, cannot have one.

## Supervision and restarts

[`SupervisionStrategy`](../tellus/src/actor_config.rs) decides what happens when `init` or
`receive` fails: `Stop` (the default) runs the termination sequence, `Restart` rebuilds the
actor's state, limited and paced by its `RestartPolicy`.

A restart stops the children (they belong to the failed state), waits for the backoff delay, then
re-runs `init` on the same actor value: anything the actor value itself carries survives, only the
state is rebuilt. The mailbox is retained, so messages queued behind the failing one are processed
by the restarted state and keep queuing during the backoff; the failing message itself is consumed
and not redelivered. Before restarting, the loop probes whether the parent has meanwhile started
stopping and stops instead; the parent stopping also interrupts a backoff delay in progress.

Restarts are counted: the n-th counted restart is delayed by `backoff.min() * 2^(n-1)`
([`backoff.rs`](../tellus/src/backoff.rs)), capped at `backoff.max()`. When the actor fails again
after `max_restarts` counted restarts, it stops, which is how a persistent failure escalates to the
watchers. The restart count, and with it the backoff, resets once the actor has run for at least
`reset_after` without failing. Failures of `init` count the same way, including the first
initialization at spawn, so a failing initializer, e.g. one connecting to a struggling
dependency, is retried with backoff instead of looping hot.

Watches survive a restart: the restarted state can receive terminated signals for actors the
previous incarnation watched, including its own stopped children if it watched them. Timers do not:
a restart cancels them (see timers above).

## Death watch

`ActorContext::watch(other)` registers this actor as a watcher of `other`; once `other` has
terminated, this actor receives `Incoming::Terminated(other.actor_id())`. If `other` has already
terminated, registration fails and the signal is delivered right away, so watching is race-free.

An actor whose task ends without terminating is abandoned, for example when its runtime shuts down
while it runs. Its watchers are dropped without a signal, since a terminated signal proves that the
actor's destructors and descendants are gone, which is unknown here. A watch registered later gets
no signal either.

`ActorContext::unwatch(other)` reverts a watch with a strong contract: after it returns, no
terminated signal for `other` is received, even if `other` has already terminated and the signal
is already enqueued. The one exception is a signal the actor stashes after the call (see stashing
above). This is enforced on the watcher's side: the run loop delivers a terminated signal only if
its sender is still watched, consuming the watch, so a stale signal is dropped before `receive` ever
sees it. The same watcher-side bookkeeping deregisters a terminating actor from everything it still
watches.

With the `cluster` feature an actor on another node can be watched the same way; a synthesized
signal for a downed node then carries a weaker contract, spelled out in
[cluster.md](cluster.md).

A watcher (in [`watch.rs`](../tellus/src/watch.rs)) is essentially a sending handle into the
watching actor's own mailbox, handed to the watched actor. At termination, after its destructors
have run, the watched actor sends the terminated signal through it: into the same FIFO channel as
all the messages it delivered to the watcher before, which is the entire mechanism behind the
ordering guarantee. No coordination is needed beyond the shared queue.

At-most-once delivery bounds what the signal can prove: a message dropped as a dead letter, e.g.
told to a full bounded mailbox, never entered the queue. Receiving the signal hence proves that
the watcher has seen every message from the terminated actor it will ever see: each arrived before
the signal or was dropped as a dead letter.

## Hosts

A [`Host`](../tellus/src/host.rs) hosts entities: actors identified by a key, spawned on the first
message for that key and, if configured, passivated once no message has been routed to them through
the host for a while. Messages told to an entity's reference directly, the replies and piped outputs
it receives and its own timers do not count, so an entity busy with those alone is idle to the
host. Its own messages are `HostEnvelope { key, message }`, so a host is spawned like any other
actor and its entities are addressed through `tell` and `ask` with an envelope. The entities are
its children, hence stopping it stops them first.

A `HostConfig` sets the buffer described below, 64 messages per entity by default, and the idle
timeout. `HostConfig::new(buffer)` takes the buffer as a `NonZeroUsize`. Passivation is off unless
`HostConfig::with_idle_timeout` sets a timeout, and that method refuses zero. With the `serde`
feature a `HostConfig` is deserializable like the actor configuration. Both fields are optional: an
omitted `buffer` is 64, and an omitted `idle_timeout` leaves passivation off. Deserialization goes
through `with_idle_timeout`, so a zero idle timeout is refused there as well, with
`InvalidHostConfig::ZeroIdleTimeout`:

```yaml
buffer: 128
idle_timeout: 5m
```

`Host::new(config, spawn)` creates the host from a `HostConfig` and one function, `spawn`. It is a
`Fn(&K, &ActorContext<HostEnvelope<K, M>>) -> ActorRef<Hosted<M>>`, called with the entity's key and
the host's own context. It must spawn a fresh child through the context it is handed, on every call,
e.g. via `ActorContext::spawn` or `ActorContext::spawn_event_sourced`; it must not return an actor
it has returned before, nor one from outside the host's subtree. One entity per key, stopping the
entities with the host and the delivery of buffered messages all rest on that, and the signature
cannot enforce it.

An entity's message type is `Hosted<M>`, where `M` is its domain message. The host wraps every
message routed to it in `Hosted::Message` and asks it to stop with `Hosted::Passivate`, since an
actor is stopped by itself or by its parent alone. A `HostEnvelope` carries the bare `M`, so
clients cannot request passivation through the host, and the domain messages need no stop variant.
A message told to the entity's reference directly has to be wrapped, e.g. via `into()`. That
includes `Hosted::Passivate`, which, told directly, bypasses the host's buffering like any message
which stops the entity.

Passivation is what makes a host more than a map of references: it frees the memory of entities
nobody talks to. That is safe only where the entity's state is recoverable or disposable, which is
the case for event-sourced entities, whose next incarnation replays what the store holds.

Passivation ends an entity's timers with the rest of its state, and they are not restarted
automatically in the next incarnation. An event-sourced entity can record a deadline in its state
and start the timer again in `recovered`. That restores the timer only once a message has spawned
the next incarnation; nothing wakes a passivated entity at its deadline, so this is not a durable
scheduled delivery. An entity can also defer stopping on `Hosted::Passivate` while a deadline is
pending. From the moment the host sent that message, it buffers the messages routed through it for
that entity until the entity has stopped (see below). Messages sent to the entity's reference
directly, and its own timers, still reach the stopping incarnation.

The host cannot wake itself with a timer (see timers above), since its own message type is reserved
for its entities. It therefore spawns a ticker child per period, an actor which stops itself once
the idle timeout has elapsed: the terminated signal of that child is the sweep. The host creates
the ticker's sleep itself, so a missing time driver fails the host instead of the ticker, whose
termination would count as a sweep. The ticker holds its sleeping task in a guard which aborts it
when the ticker stops, since terminating an actor does not cancel the tasks it spawned.

A sweep asks every entity idle for at least the timeout to stop, and only an entity whose mailbox
accepted that message counts as stopping. A full mailbox leaves the entity live and eligible at the
next sweep, so a `Hosted::Passivate` is never silently lost. An entity which has not stopped by the
following sweep is logged at debug level as pending, without any claim about why. It may be
finishing a long command, a recovery or a persistence settlement before it reaches the queued
message.

While an entity stops, messages for it are buffered rather than sent, since the stopping
incarnation would process them only by accident. On its terminated signal the host spawns the
replacement if it buffered any message for it, delivers the buffer in order and only then takes its
next message, so one sender's order holds across a passivation. Otherwise the next message for the
key spawns the replacement. The buffer is bounded; beyond it the newest message is refused and
logged as a dead letter, the way a full mailbox refuses one. The delivery of the buffer forces a
reservation past the entity's mailbox capacity rather than bypassing the quota. A mailbox smaller
than the buffer hence loses nothing the host accepted. The count stays balanced: the receiver
releases every forced item like any other, and ordinary senders are refused until it has drained
back under its capacity.

An entity which stops on its own, e.g. under `SupervisionStrategy::Stop` after a failure, is
forgotten on its terminated signal and spawned afresh by the next message for its key. Until the
host has received that signal, it takes the entity for live, so messages routed to it meanwhile are
dead letters.

Ownership across nodes is not part of this. A host is local: it is the single-node half of the
sharded regions the roadmap describes, where the owner of a key is computed from the member list
rather than being wherever the message happened to arrive. Neither a host's nor an entity's
reference crosses nodes, since `HostEnvelope` and `Hosted` implement no `Schema`. A remote client
reaches an entity through a local actor of the application which forwards to the host.

## Resolving `ActorSystem::terminated`

`spawn_root` in [`actor_system.rs`](../tellus/src/actor_system.rs) spawns the root actor through
the same `spawn` path as any child and registers a watcher directly in the root's watcher
registry. The watcher's handler resolves the oneshot behind `terminated()` and also owns the
sender of the root's stop channel, so the root keeps running exactly until its own termination has
signaled the watchers and drops them. If the root has already terminated when the watcher is
registered, registration fails and the oneshot is resolved right away, mirroring the race-free
watch registration. Dropping the `ActorSystem` without awaiting it does not stop the tree; the
root stops on its own terms.

`terminated()` returns `Result<(), TerminatedError>`. Its only variant, `WatchRoot`, means the
oneshot was dropped unresolved, which no ordinary termination does. That happens when the root is
abandoned (see death watch above): its watcher is dropped unsignaled, and with it the oneshot's
sender. A root abandoned before its watcher was registered refuses the registration as abandoned,
and the watcher is dropped the same way.

## Panicking destructors

The cleanup drops the framework makes itself run under `catch_unwind` (`drop_containing_panic` in
[`actor_context.rs`](../tellus/src/actor_context.rs)). These are the state dropped when the parent
stops the actor, the message of a replaced or canceled timer, and the timer messages and discarded
stash requests dropped at a restart. At termination they are the actor value, the mailbox, the timer
messages and the stashed items. A destructor panic is hence logged, and what the framework was doing
carries on: a replace, cancel or restart completes, and so does termination, including the signals
to the watchers. A destructor panic on a normal return of `receive` is equally contained: when
`receive` returns an error and the state's destructor panics while the frame returns, that panic is
caught like any other and fed to supervision. The locks the framework holds itself recover from
poisoning ([`sync.rs`](../tellus/src/sync.rs)), so a panic contained by supervision cannot disable
the watcher registry. A failure the framework logs, an actor's error as well as a store error under
persistence, is formatted and then dropped in two separate unwind boundaries (`dispose_error`). A
panic in its `Display`, `source` or `Drop` is hence logged and contained too, even when both
formatting and destructor panic. The payload of every caught panic is dropped in a boundary of its
own as well (`drop_panic_payload`). If that destructor panics too, the payload of the second panic
is leaked rather than dropped, so no chain of panicking payloads can unwind the actor's task.

None of this covers a task which the runtime cancels. A Tokio runtime shutting down drops the
futures of the actors still running, and with each the state and the messages its run loop holds.
Those destructors run outside these boundaries, with one exception: the actor's watchers, which
the abandoned task drops under `drop_containing_panic` (see death watch above).

Equally out of reach is a panic during a panic: `init` or `receive` panics, and while that
panic unwinds, the destructor of a value still alive in the frame (the state, the message, a
local) panics as well. Rust aborts the process on a panic during unwinding, below `catch_unwind`
and hence below supervision. This is inherent to Rust, not specific to tellus: keep destructors
panic-free.

## Testing

An actor's logic can be unit tested without a running system. `init`, `receive` and the other
methods are plain synchronous functions, and the only argument which cannot be built by hand is the
`ActorContext`. With the `test-util` feature, [`TestContext`](../tellus/src/testing.rs) provides
one together with the mailbox behind it. Everything the actor sends to itself, directly or through
a `ReplyTo`, can be read back in order with `take_incoming`.

```rust
use tellus::{Actor, ActorContext, Control, Incoming, Unstashed, Untimed, testing::TestContext};

struct Countdown;

impl Actor for Countdown {
    type Message = u32;
    type State = u32;
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, _: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        Ok(0)
    }

    fn receive(
        &self,
        context: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        sum: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        let Incoming::Message(n) = incoming else {
            return Ok(Control::Stop);
        };

        if n > 0 {
            context.self_ref().tell(n - 1);
        }
        Ok(Control::Continue(sum + n))
    }
}

let mut test_context = TestContext::new();

let control = Countdown
    .receive(test_context.context(), Incoming::Message(3), 0)
    .unwrap();

assert_eq!(control, Control::Continue(3));
assert_eq!(test_context.take_incoming(), [Incoming::Message(2)]);
```

Calling an actor directly differs from running it in a few ways:

- The run loop drops a terminated signal whose sender is no longer watched; a direct call to
  `receive` sees every signal it is given.
- No timer fires by itself; `fire_timer` fires one (see timers above). `take_incoming` drops
  canceled or replaced timers for everything it returns at once, not item by item between calls to
  `receive` as the run loop does. A cancel made while handling one item hence cannot drop a timer
  behind it. To test such a cancel, pass the earlier item to `receive` directly, then call
  `take_incoming`.
- `TestContext::timed`, like `TestContext::new`, needs no Tokio runtime. `timers` lists the pending
  timers as [`PendingTimer`](../tellus/src/testing.rs) values, each with its key and the time
  `remaining`, measured on Tokio's clock. A test which asserts `remaining` pauses that clock, e.g.
  with `#[tokio::test(start_paused = true)]`.
- Nothing supervises the call: an error or a panic reaches the test, and nothing restarts the
  actor.
- `TestContext::stashed` and `TestContext::timed_stashed` are the contexts of a stashed actor,
  without and with timers. Only they have `take_stashed` and `take_unstashed`, which apply the stash
  requests made so far, even after a failed call, whose requests the run loop discards. They never
  hold an `unstash_all`, since a direct call is no drain.
  `TestContext::stashed_with_mailbox_capacity` and
  `TestContext::timed_stashed_with_mailbox_capacity` bound the mailbox, and with it the stash, so a
  test can fill the stash.
- `spawn` starts a real child actor, hence needs a Tokio runtime, for example `#[tokio::test]`.
  Dropping the `TestContext` asks the children to stop without waiting for them.
- To test `watch`, simulate the watched actor with a second `TestContext`: watch its `self_ref()`,
  then call `terminate`. Like an actor's termination, `terminate` stops the children, waits until
  every descendant has terminated and only then sends the terminated signal to the watchers.
  A `TestContext` owns neither an actor value nor a state, so a test of destructor order has to
  drop those itself.

These tests cover the actor's logic. Mailbox delivery, supervision and the ordering guarantees
described in this document belong to the run loop and have tests of their own. A test which spawns
a system, sends a message with `tell` and then reads some result mostly tests those again, and it
has to wait for the actor, since `tell` returns before the message is handled.

## Guarantees and limitations

- `tell` is fire-and-forget and at-most-once: no acknowledgments, no redelivery, dead letters
  are logged, not returned.
- Messages from one sender arrive in send order; terminated signals are ordered behind the
  watched actor's delivered messages and prove its destructors have run.
- Termination closes the mailbox. A message still queued at closure is detached at closure and
  dropped during termination, outside the mailbox's lock, so an `ask` whose request it is can still
  reach its deadline before its reply channel closes. A local send which observes the closure is
  refused: `tell` logs it as a dead letter and `ask` returns `ActorTerminated`. A request from
  another node is refused only once it arrives, so its ask ends as `NoReply` or `Timeout`. A bounded
  mailbox can still refuse a send as full before it closes.
- `receive` is synchronous and cannot await; long-running or blocking work runs in a future
  piped to the actor via `pipe_to_self`, whose output arrives as a message, at most once, and is
  not refused by a full bounded mailbox.
- Request-response is at-most-once too: `ask` resolves exactly once, with the reply or an error,
  at the latest when its timeout elapses, and never redelivers; a `reply_to` reply arrives at most
  once and is not refused by a full bounded mailbox. On the asker's node it becomes a dead letter
  only if the asker is gone; a reply from another node can also be lost on its way. A missing reply
  is never reported. Detecting one takes a timer per request.
- An actor stopped by its parent before it ran never runs `init`, and an event-sourced one never
  starts recovery. Either still terminates like any stopping actor.
- A canceled or replaced timer is never received, even when it was due already.
- A message which arrived before a timer's deadline is handled before the timer's message. The run
  loop fires a due timer between two items, so it can also land behind messages which arrived
  while the actor was busy, e.g. in a long `receive` or an event-sourced settlement.
- Stashed items are received after `unstash_all`, ahead of a due timer and of the mailbox but behind
  a stop by the parent, in the order of each item's last `stash`. A drain cannot starve the mailbox.
  A restart hands the stash back to the new state, and termination drops it like the mailbox.
- A host has at most one incarnation of an entity at any time: a replacement is spawned only once
  the previous one's terminated signal has arrived.
- A message for an entity which is stopping is enqueued to its next incarnation, in order, up to the
  configured buffer, whatever that entity's mailbox capacity; beyond the buffer the newest is
  refused and logged as a dead letter. The host promises only the enqueue. Whether the incarnation
  processes the message depends on it initializing, or recovering, and on it not stopping first,
  exactly as for any `tell`. A message routed to an entity which stopped on its own is a dead letter
  until the host has received that entity's terminated signal.
- An entity is asked to passivate only once no message has been routed to it through the host for
  at least the configured timeout, and a host checks that about once per timeout. There is no upper
  bound on when the entity has stopped: the host's own mailbox, scheduling, the entity finishing
  the command it is on and, for an event-sourced entity, its settlement all come first. An entity
  which does not stop on `Hosted::Passivate` is never passivated, and messages for it queue in the
  host's buffer until it does.
- These guarantees are stated for actors in one process; [cluster.md](cluster.md) spells out how
  they extend to actors on other nodes and where they weaken.
