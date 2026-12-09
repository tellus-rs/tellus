# Observability

This document explains what tellus tells about a running system: traces which follow a request
from actor to actor and from node to node, the events it logs, the cluster state a node observes and
the profiling instrumentation of its hot paths. tellus emits all of it through
[`tracing`](https://crates.io/crates/tracing) and installs no subscriber of its own, so what is
recorded, filtered and exported is the application's choice. Everything builds on the mechanics of
[actors.md](actors.md), [persistence.md](persistence.md) and [cluster.md](cluster.md).

## Tracing

With the `traces` feature, tellus handles each message inside a span and carries the trace of the
span which sent it, so the work one request causes across actors, and with `cluster` across nodes,
forms one trace. The trace is an OpenTelemetry span context, read from the current span through
[`tracing-opentelemetry`](https://crates.io/crates/tracing-opentelemetry), and the feature is off
by default.

### Setup

The trace travels only when the application installs the OpenTelemetry layer, here with an exporter
printing every finished span to stdout, as in
[`how_to_trace_messages`](../tellus/examples/how_to/trace_messages.rs):

```rust
let provider = SdkTracerProvider::builder()
    .with_simple_exporter(opentelemetry_stdout::SpanExporter::default())
    .build();
tracing_subscriber::registry()
    .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("how-to")))
    .init();
```

tellus reads the span context through `tracing-opentelemetry` 0.34 and `opentelemetry` 0.33, so
the application's layer has to come from the same versions. A layer of another version carries no
trace, and tellus logs nothing about it.

Without the layer the spans exist, and events logged while handling a message belong to them, but
they carry nothing from one actor to the next. The spans are at info level with the target
`tellus::traces`, so a filter can turn them off or keep them apart from tellus's other output, for
example `info,tellus::traces=off`. A filter
which drops them drops the trace with them: the next actor's span starts a trace of its own.

A single filter in front of the whole subscriber decides over log lines and spans alike, so set to
`warn` it drops every tellus span and with them every trace. Give the OpenTelemetry layer a filter
of its own instead, and the log filter decides over log lines only, as in the
[cluster demo](../tellus-cluster-demo/src/telemetry.rs):

```rust
let traces_layer = tracing_opentelemetry::layer()
    .with_tracer(provider.tracer("my-service"))
    .with_filter(LevelFilter::INFO);
tracing_subscriber::registry()
    .with(fmt::layer().with_filter(EnvFilter::from_default_env()))
    .with(traces_layer)
    .init();
```

The OpenTelemetry layer's filter also selects the events it attaches to the exported spans: with
the filter above, they carry the events at info or above, whatever the log filter says.

With a log filter at debug, a message can be sent inside a span which the log layer keeps and the
OpenTelemetry layer drops. tellus then carries the trace of the closest ancestor of that span which
the OpenTelemetry layer exported. That lookup needs a subscriber built on
`tracing_subscriber::Registry`, as above. With another subscriber such a message starts a trace of
its own. In a `traces` build without the OpenTelemetry layer, every send inside a span makes that
lookup in vain, which costs about 25 ns from a span with one ancestor and about 10 ns more for each
further one.

### Spans

The run loop handles each message inside a span named `receive`, with the fields `actor_id` and
`actor`, the actor's type name. The span covers `receive` alone, so its duration is the handling
time, and every event logged while handling the message belongs to it.

An event-sourced actor's command gets a `handle` span covering `handle`. Once the events are
durable, its `then` continuations run in a `then` span whose parent is the `handle` span, so a reply
sent from a continuation continues the command's trace. The append between the two is in no span,
and a command without continuations has no `then` span.

A future piped with `pipe_to_self` runs in a span named `piped`, with the field `actor_id`, whose
parent is the span which piped it. The span runs from the `pipe_to_self` call until the future's
task finishes, including time the task spends waiting to be scheduled.

These spans cover `receive`, `handle`, a continuation and a piped future, so an application puts no
`#[instrument]` or span of its own on them. To show a step of the handling on its own, it calls a
function with `#[instrument]`, whose span becomes a child of the span tellus entered.
[`how_to_trace_messages`](../tellus/examples/how_to/trace_messages.rs) computes a total that way.

### Causality

Each item in the mailbox carries the trace of the span which sent it, captured by `tell`, `ask` and
a reply through `ReplyTo`. The span for a message hence continues the sender's trace. How it
relates to the sender's span is the actor's `trace_relation` in its
[`ActorConfig`](../tellus/src/actor_config.rs). With `TraceRelation::Parent`, the default, the span
is a child of the sender's span. With `TraceRelation::Link` it starts a trace of its own and links
to the sender's span, which suits an actor whose work outlives the request that triggered it.

Where a message does not leave the sender's span directly, tellus carries the trace explicitly. A
timer's message continues the span which started the timer, and the output of a piped future the
span which piped it. What the piped future sends continues its `piped` span. If the span which piped
it is one the OpenTelemetry layer drops, finding its exported ancestor needs a subscriber built on
`tracing_subscriber::Registry`, as for a tell. A contextual span created while the future is running
becomes a child of `piped` when `piped` is enabled. A span created in `receive` and attached to the
future with `Instrument` keeps the parent assigned when it was created. Work spawned onto another
task runs outside `piped`, even when the piped future is that task's `JoinHandle`. A tell from there
starts a trace of its own. A message a host buffered continues the host's span which buffered it,
and an unstashed item the span which originally sent it. A terminated signal has no sender and
carries no trace.

An `ask` sends its request when its future is first polled, usually at its first `.await`, and the
request carries the trace of the span current then. Inside an `#[instrument]` async function, or a
handler below a tracing middleware, that is the caller's span, and nothing more is needed. If the
OpenTelemetry layer drops that span, the request carries the trace of its closest exported ancestor,
as in [Setup](#setup). Code without a current span, such as `main`, attaches one with `Instrument`,
never by holding the guard of `Span::enter` across the `.await`: while the future is suspended, the
span stays entered on the thread, and other tasks running there are attributed to it.

```rust
let total = system
    .root()
    .ask(Duration::from_secs(1), |reply_to| Price { items, reply_to })
    .instrument(info_span!("checkout"))
    .await?;
```

Without a current span, or with one whose trace tellus cannot find, the request carries no trace.
The asked actor's span then starts a trace of its own: the work the ask causes still forms one
trace, but the caller's side is missing.

### Across nodes

With `cluster`, a message, a reply or a multicast sent from a traced span carries the trace ID, the
span ID and the trace flags of that span on the wire, in a trailer of protocol version 3. The
receiving node continues the trace, its span's parent marked remote, and a forwarded `ReplyTo`
passes the trace on. A node of tellus 0.6 speaks version 2 only, so a connection to it carries no
traces. A frame which would no longer fit `max_frame_size` with the trailer goes out without it.
The trailer carries no trace state: within a node an actor's span keeps the sender's trace state,
including vendor entries, but the span which receives a remote message starts with an empty one.
The wire format is in the wire model of [cluster.md](cluster.md#the-wire-model).

The [cluster demo](../tellus-cluster-demo#traces) exports its traces to Grafana. Below, one probe
of its verifier: the probed node's server span continues the verifier's request, and each of its
asks to the four other nodes continues into the `receive` span of the worker which answered.
Every node reports as the service `tellus-node`; a span's resource attribute
`service.instance.id` names the node it ran on.

![A probe of the cluster demo as one trace in Grafana](images/probe-trace.png)

### Cost

Without the feature, tellus has no spans, and the trace each item carries is a zero-sized value,
so neither the mailbox nor the run loop does anything for it. In the stack sweeps of the messaging,
persistence and cluster benchmarks, every row stayed within 3% of a build before tracing.

With the feature, every message enters a span and captures a trace. On the messaging benchmarks,
whose actors do next to nothing per message, that took 12 to 76% longer without the OpenTelemetry
layer installed and 6 to 22 times as long with it. Persisting commands took 9 to 21% longer without
the layer and 4 to 5 times as long with it, and remote messaging up to 4% longer without it. An actor
doing real work per message pays the same absolute cost per message, hence a smaller share.

## Logging

tellus logs through `tracing` events, each naming the actor it concerns in the field `actor_id`.
At error level it logs what an actor's supervision has to handle: an error returned or a panic
raised by `init`, `receive`, `handle` or a continuation, and a stop because the restart limit is
exceeded. At warn level it logs dead letters, messages which were not delivered because the
recipient has stopped or its bounded mailbox is full, locally as well as across nodes. The cluster
logs at info level what changes this node's membership, such as a departed node or a held-back join,
and the details of connections and handshakes at debug level.

An event about an error carries it in the field `error`: the error's message followed by the
messages of all its sources, joined with ": ", in text and in JSON alike.

An event-sourced actor logs at error level a failed recovery, a failure of `handle` or of a
continuation, and a failure to encode, append or apply its events. At warn level it logs a snapshot
which it discarded or did not save. These events also name the actor's event stream in the field
`persistence_id`, unless `persistence_id` itself panicked or the error failed to display. An event
which concerns a position in the stream carries it as well, under the name the store traits give it.
`seq_no` is the event a replay failed on, and `from_seq_no` the start of a page whose read failed or
whose replay panicked. `next_seq_no` is the position of the first event an append wrote or would
have written, or the position at which a snapshot resumes replay. `NoSnapshots`, the snapshot store
of a `Persistence` without one, logs a dropped snapshot at warn level with `persistence_id` and
`next_seq_no`. A store does not know the actor, so that event has no `actor_id`.

The cluster logs at warn level a member which another member reports directly unreachable, every
minute while the link stays broken, and at error level a foreign cluster found at a discovered
address. Both are also part of the cluster state below.

The examples which set up logging use `tracing-subscriber` with the level taken from `RUST_LOG`,
for example `RUST_LOG=tellus=debug`.

## Cluster observation

With `cluster`, a node observes the cluster through three calls, described in the cluster state
section of [cluster.md](cluster.md#cluster-state). `cluster::lifecycle` answers where this node stands:
`Unformed`, `Formed` or `Downed`. `cluster::cluster_state` subscribes to the current versioned
`ClusterState`: the members, the unreachable ones, the broken links and the foreign clusters.
`cluster::changes` streams every version with the receptionist's settled verdict, announcing a gap
where a consumer fell behind. `ClusterState::diff` turns two values into the transitions between
them. [`how_to_observe_a_cluster`](../tellus/examples/how_to/observe_a_cluster.rs) shows them in
use.

[`tellus-cluster-inspect`](../tellus-cluster-inspect) serves the same over HTTP: an axum `Router`,
mounted by the application behind its own authentication, answering the current snapshot at
`GET /cluster` and streaming every change as server-sent events at `GET /events`.

## Profiling

The `hotpath` features instrument the hot paths of messaging and persistence for the
[`hotpath`](https://crates.io/crates/hotpath) profiler. `hotpath` measures time per call,
`hotpath-alloc` allocations per call, and `hotpath-callgrind` instruction counts under Valgrind's
Callgrind; `hotpath-cloud` uploads the reports. They are off by default, and without them the
instrumentation compiles away.

The instrumented functions are the send path (`tell`, `ask`, `reserve`, `try_send_counted`), the
mailbox's `recv`, the run loop's `receive_incoming` and `terminate`, and for persistence the
settlement and recovery of an event-sourced actor (`settle_or_log_failure`, `encode_events`,
`append_events`, `apply_events`, `encode_snapshot`, `save_snapshot`, `recover_or_log_failure`,
`read_page`, `replay_page`).

Two examples drive them: [`profile`](../tellus/examples/profile.rs) floods one actor and then runs
ask round trips, and [`profile_persistence`](../tellus/examples/profile_persistence.rs) settles and
recovers commands against the in-memory store. In the repository, `just profile` and `just
profile-alloc` run the first, `just profile-persistence` and `just profile-persistence-alloc` the
second. Read a report as relative attribution rather than absolute cost: the instrumentation itself
costs time at the scale of nanoseconds, and an async function is measured over its future's
lifetime, waiting included. Criterion benchmarks stay the measure of absolute regressions.
