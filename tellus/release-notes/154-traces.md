### Messages can be traced across actors and nodes

The new `traces` feature handles each message inside an info span named `receive`, and each command
of an event-sourced actor inside `handle` and `then` spans. Each message carries the trace of the
span which sent it, so the work one message causes in other actors, and with `cluster` on other
nodes, forms one trace. The trace is an OpenTelemetry span context, read from the current span
through `tracing-opentelemetry`, so an application installs that layer to carry it, from
`tracing-opentelemetry` 0.34 with `opentelemetry` 0.33; without the layer, or with one of other
versions, the spans exist but carry nothing. `how_to_trace_messages` shows the setup. The spans have the target `tellus::traces`, so a filter
can turn them off without silencing tellus's other info output.

Tracing costs throughput, so the feature is off by default, and without it tellus enters no span
and captures no trace. With the feature on, the messaging benchmarks took 12 to 76% longer
without the layer installed and 6 to 22 times as long with it, so enable it where you need the
traces.

`ActorConfig` has a new field, `trace_relation`: with `TraceRelation::Parent`, the default, an
actor's span is a child of the sender's span; with `TraceRelation::Link` it starts a trace of its
own and links to the sender's span. A struct literal of `ActorConfig` has to name the field, or
use `..ActorConfig::default()`.

The cluster wire protocol is now version 3, and a node speaks versions 2 and 3. Version 3 appends
the trace to `Message`, `Reply` and `Multicast` frames when one is active. A node of this release
talks to a node of 0.6 in version 2, without traces, so a rolling upgrade needs no extra step.
