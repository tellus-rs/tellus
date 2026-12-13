### Actors, persistence and the cluster record metrics

The new `metrics` feature records metrics through the [`metrics`](https://crates.io/crates/metrics)
facade, version 0.25: live actors, failures by phase and kind and restarts per actor type, and the
messages `tell` drops as dead letters per message type. With `persistence` it records the duration
and failures of store calls, append conflicts and recovery attempts, and with `cluster` the members
per state, unreachable members, node deaths by cause, lost connections and dropped frames.
`docs/observability.md` lists every metric with its labels.

tellus installs no recorder. Install one of `metrics` 0.25, for example from
`metrics-exporter-prometheus`, before spawning an actor or starting the endpoint: a metric
registered before the recorder is installed stays bound to the no-op recorder. A recorder of
another `metrics` version records nothing from tellus. The feature is off by default, and without
it nothing is recorded.
