# Observability

This document explains what tellus tells about a running system: traces which follow a request
from actor to actor and from node to node, the events it logs, the metrics it records, the cluster
state a node observes and the profiling instrumentation of its hot paths. tellus emits traces and
events through [`tracing`](https://crates.io/crates/tracing) and metrics through
[`metrics`](https://crates.io/crates/metrics), and installs neither a subscriber nor a recorder of
its own, so what is recorded, filtered and exported is the application's choice. Everything builds on the mechanics of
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
[`how_to_trace_messages_across_nodes`](../tellus/examples/how_to/trace_messages_across_nodes.rs)
asks an actor on a second node and prints both nodes' spans with their trace and parent IDs.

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

## Metrics

The `metrics` feature records metrics through the `metrics` facade. The application installs the
recorder and exporter, for example `metrics-exporter-prometheus`. It must install the recorder
before it spawns an actor or starts the endpoint: a metric registered before then stays bound to the
no-op recorder. Without the feature, nothing is recorded and no `metrics` dependency is built.
[`how_to_export_metrics`](../tellus/examples/how_to/export_metrics.rs) installs a Prometheus
recorder and prints the samples of a failure, a restart and a dead letter. The
[cluster demo](../tellus-cluster-demo#metrics) exports its nodes' metrics over OTLP to Grafana,
where a dashboard shows them per node while the chaos agent kills, partitions, stops and rolls
nodes.

tellus records through `metrics` 0.25, so the application's recorder has to come from the same
version. A recorder installed through another version records nothing from tellus, and tellus logs
nothing about it. A recorder must not panic. Only a panicking decrement of `tellus_actors` is
contained; a panic in any other recorder call unwinds the actor's task, and its watchers are never
signaled.

Every metric is recorded off the path of a delivered message: once per lifecycle or failure event,
once per store call or once per dropped frame. Two of them can still run often. A store histogram
records every store call, so once per persisted command and twice when it saves a snapshot. The
dead-letter counter records every message `tell` drops, which under overload can be most of them. The labels are closed sets. An actor is
labeled by its type, `actor_type` from `std::any::type_name`, never by its ID, since IDs are
unbounded. No metric is labeled by a peer's address, since the facade cannot retire a series and
every departed address would leave one behind; the log lines name the peer.

| Metric | Type | Labels | Records |
|---|---|---|---|
| `tellus_actors` | gauge | `actor_type` | Live actors, counted from the start of an actor's task until its destructor has run, so the gauge has dropped once its terminated signal is sent |
| `tellus_actor_failures_total` | counter | `actor_type`, `phase`, `kind` | Errors (`kind` `error`) and panics (`panic`) supervision handles, by `phase`: `init` or `receive` for an `Actor`, `recovery`, `handle` or `settlement` for an `EventSourced` actor |
| `tellus_actor_restarts_total` | counter | `actor_type` | Restarts after a failure |
| `tellus_dead_letters_total` | counter | `message_type`, `reason` | Messages `tell` dropped and logged as a dead letter, by `reason`: `mailbox_full` or `terminated`, and across nodes `outbound_queue_full`, `node_unreachable`, `not_encodable`, `frame_too_large` or `endpoint_not_started` |
| `tellus_store_operation_duration_seconds` | histogram | `actor_type`, `operation` | The duration of each store call, `append`, `read`, `snapshot_save` or `snapshot_load` |
| `tellus_store_failures_total` | counter | `actor_type`, `operation` | Store calls which failed, timed out or panicked |
| `tellus_append_conflicts_total` | counter | `actor_type` | Appends refused with `AppendError::Conflict` |
| `tellus_recovery_duration_seconds` | histogram | `actor_type`, `outcome` | One sample per recovery attempt, restarts included, `recovered` or `failed` |
| `tellus_cluster_members` | gauge | `state` | Members per state, `up`, `left` or `down`, in this node's view |
| `tellus_cluster_unreachable_members` | gauge | none | The Up members outside this node's component of the reachability graph, `ClusterState::unreachable` |
| `tellus_cluster_node_deaths_total` | counter | `cause` | Members this node moved to Down, by `cause`: `downing_provider`, `manual`, `gossip` or `superseded` |
| `tellus_cluster_connections_lost_total` | counter | `reason` | Connections closed by a transport error or a protocol violation, once per connection |
| `tellus_cluster_frames_dropped_total` | counter | `reason` | Outbound frames lost after their lane admitted them, once per frame: `lane_closed`, `in_flight`, `oversize` or `not_encodable` |

A metric comes into being with its first event, so the first event of a kind shows in a count but
not in a rate, which needs a sample before the increase. The three cluster counters are the
exception: starting the endpoint registers every series of them at zero. Their first increment can
appear in a rate if the backend collected a zero sample before the event.

Each failure counts in exactly one phase. A panicking `persistence_id`, a failed snapshot load, a failed
replay and a failing `recovered` fail the recovery; a snapshot which cannot be decoded is discarded and replay starts
from the beginning, so that alone fails nothing. An event which cannot be encoded, a failed or
conflicting append, a panicking `apply` and a failing continuation fail the settlement of the
command. An append conflict is not a store
failure: it counts in `tellus_append_conflicts_total` and as a settlement failure.

A `Persistence` without a snapshot store, which uses `NoSnapshots`, records no `snapshot_load` and
no `snapshot_save`.

A recovery attempt starts before `persistence_id` and ends once `recovered` has returned. An attempt
which a stop interrupts records no sample.

A node death is the first transition of a member to Down in this node's member list. The cause is
taken from the change which made it, so concurrent paths cannot count one death twice. A node which
downs itself counts nothing here, and neither does a graceful departure: a member which left stays
Left, whether its drain completes or times out.

`tellus_dead_letters_total` counts only what `tell` drops. Other dead letters are logged at warn
level but not counted: a reply which arrives after its ask has timed out, a message a `Host` refuses
because its buffer is full or drops because its entity has terminated, and on the receiving node a
message for an unknown actor or one which cannot be decoded.

A message dropped before a frame exists is a dead letter, and a frame dropped after its lane admitted
it counts in `tellus_cluster_frames_dropped_total`, so no message counts in both. An ask refused
before its frame enters the lane returns its error to the caller and counts in neither. A frame in
flight is one its writer took from the lane but has not yet handed to the transport, lost when the
transport's send fails or the writer is aborted.

A connection which its peer closes cleanly is no loss. A connection which fails as a whole, for
example timed out or reset, whose stream fails, which carries a frame that cannot be decoded, an
oversize frame or a frame out of protocol, or whose transport send fails, counts once, even when
several of these happen together. A panicking reader or writer task closes the connection too, but
it is a fault of tellus, logged at error level, and not counted.

### Cost

Each store call reads the clock twice for its duration. Against the in-memory store, whose calls
take well under a microsecond, persisting a command took 14 to 20% longer with the feature and no
recorder installed, and 21 to 38% longer with a Prometheus recorder. A store reached over the
network takes far longer per call, so the same two clock reads are a much smaller share.

The dead-letter counter runs only when a message becomes a dead letter, so a delivered message does
not pay for it. A sender overflowing a mailbox pays once per dropped message, and with a recorder
installed, sustained overflow costs considerably more than without one.

The feature allocates even without a recorder installed. Spawning an actor allocates about 240
more bytes, and an event-sourced actor about 900 more, plus about 200 once it has persisted an
event and saved a snapshot. A local dead letter allocates 96 bytes once per mailbox and reason,
since the mailbox keeps its counters. A remote dead letter allocates 96 bytes every time, and a
dropped frame, a node death and a lost connection 48 bytes each.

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
