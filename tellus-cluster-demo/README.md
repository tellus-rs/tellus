# tellus-cluster-demo

A five-node tellus cluster which runs forever under continuous chaos, on Docker Compose or on
Kubernetes.

The nodes find each other through seed discovery, DNS or the Kubernetes API. Every cycle a chaos
agent kills one node, partitions two nodes off the other three, stops one with SIGTERM or rolls
all five to the other version of the application, one node per quiet window. A load balancer in
front of the nodes stays available throughout, and a verifier holds the cluster to its promises
once every quiet window. Both stacks run the same two binaries, node and verifier, and prove the
same things; what differs is who starts the containers and how a fault is injected.

## Running it

Docker Compose, with DNS discovery:

```sh
just start-cluster-demo-compose  # build the image and start everything
just logs-cluster-demo-compose   # follow all logs, or `just logs-cluster-demo-compose node1 chaos`
just stop-cluster-demo-compose   # stop everything and drop the volumes
```

Kubernetes, in a [kind](https://kind.sigs.k8s.io) cluster of its own, with either discovery:

```sh
just start-cluster-demo-k8s      # dns discovery; `just start-cluster-demo-k8s k8s` for the other
just logs-cluster-demo-k8s       # follow all logs, or `just logs-cluster-demo-k8s tellus-2`
just stop-cluster-demo-k8s       # delete the cluster
```

It needs Docker, `kind` v0.33 or later and `kubectl`.

Whichever stack runs, the same recipes look at it, since both serve the same ports:

```sh
just status-cluster-demo         # /cluster and /inspect/cluster, each from whichever node the balancer picks, and the verifier's counters
just violations-cluster-demo     # what the verifier found wanting, empty on a healthy run
just run-cluster-demo-tui        # watch it all from a terminal, see tellus-cluster-demo-tui
```

Both stacks serve the same URLs on the same ports, so everything below applies to both. Only one
of them can run at a time, since they share those ports. `just run-cluster-demo-tui` is the same
against either: it builds and runs the [terminal observer](../tellus-cluster-demo-tui) from source
on the host, not in a container, and connects to those ports.

- `http://localhost:8080/cluster`: what one node, whichever the load balancer picks, sees of the
  cluster. Repeated calls during a partition show the two sides disagreeing, and then agreeing
  again.
- `http://localhost:8080/probe`: what that node's messaging to every other member yields, a
  directory lookup at the member's address plus an ask per member. Membership converging while
  asks fail would be a bug the member list alone hides.
- `http://localhost:8091/cluster` through `http://localhost:8095/cluster`: the same, but one
  named node rather than whichever the load balancer picks, which you want while the cluster is
  split.
- `http://localhost:8091/inspect/cluster` through `http://localhost:8095/inspect/cluster` and
  `/inspect/events`: [`tellus-cluster-inspect`](../tellus-cluster-inspect), mounted as any
  application would mount it. It serves the node's `ClusterState` with every member's incarnation,
  its lifecycle and the receptionist's verdict as a snapshot, and every change of them as a
  server-sent events stream, resumable and never silently skipping. `curl -N` shows the stream, and
  the [terminal observer](../tellus-cluster-demo-tui) renders it.
- `http://localhost:8091/events` through `http://localhost:8095/events`: the demo's own stream
  beside it: the node's phase and the receptionist's counts for the demo's keys.
- `http://localhost:8091/health` through `http://localhost:8095/health`: 200, or 503 while the
  node is Downed or Leaving. The load balancer's health check and the readiness probe on Kubernetes
  use it to take the node out of rotation, as their health check settings determine.
- `http://localhost:8081/status`: the verifier's counters, including the load balancer's
  availability and the current chaos action.
- `http://localhost:8081/violations`: the latest 200 violations the verifier found, empty on a
  healthy run; `/status` counts all of them.
- `http://localhost:8081/events`: the verifier's stream: chaos transitions as it observes them,
  verdicts, violations and load balancer availability changes.
- `http://localhost:3000`: Grafana, showing the traces of the nodes, the verifier and, on Compose,
  the load balancer, and the nodes' metrics; see [Traces](#traces) and [Metrics](#metrics).

## The parts

Under Docker Compose:

- **The nodes** (`src/bin/node.rs`), five containers with static addresses on the `cluster`
  network, all sharing the network alias `tellus`, so Docker's DNS answers that one name with all
  five addresses. The `seeds` section names that one name, `DnsSeeds` resolves it and
  `cluster::bootstrap` joins through it, so nothing but the name is configured. Each node is on a
  second network, `edge`, carrying nothing but HTTP: a partitioned node stays reachable for the load
  balancer and can report that it sees everyone else as unreachable and has downed itself. Each
  node mounts `tellus-cluster-inspect` at `/inspect`, logs every transition
  `ClusterState::diff` yields between consecutive versions of `cluster::changes`, and serves the
  demo's own facts, phase and receptionist counts, as a small stream of its own at `/events`.
- **The load balancer** (`Caddyfile`), health checking all five nodes every two seconds, so a
  self-downed or leaving node leaves the rotation before it stops answering. It retries a failed
  request on another node for up to two seconds and gives up a dial after half a second, so a
  crashed node costs no request. Docker removes a killed container's interface before its DNS
  name, and a dial in between hangs. Caddy's default dial timeout of three seconds would outlast
  the retry window. It traces `/cluster` alone, the verifier's availability check, so the event
  streams it proxies open no span.
- **The chaos agent** (`chaos.sh`), rotating through four faults, one per cycle: `pumba kill` for a
  crash, `pumba netem loss --percent 100` in both directions between the two sides for a partition,
  a SIGTERM for a clean departure, and a roll of all five nodes to the other version of the
  application. The cluster handles the departure through `leave` rather than through failure
  detection. A container signaled through the Docker API counts as manually stopped, so no restart
  policy brings it back and the agent starts it again itself. The roll writes the target version to
  a file on the shared volume, which every container start reads into `CFG__ENDPOINT__APP_VERSION`.
  Then it stops and restarts the nodes one at a time, a quiet window after each, so the verifier
  checks every mixed cluster. The next roll goes back. It names the fault it is running in a state
  file, which lets the verifier tell a legitimate disagreement from a violation. It names `startup`
  there before doing anything else, so a `quiet` left behind by its predecessor is never taken for a
  quiet window. On every exit, and again at startup, it stops the pumba containers, which removes
  their rules, and starts every node, so no fault outlives it.
- **The verifier** (`src/bin/verifier.rs`), polling the load balancer twice a second. Once per quiet
  window it checks that every node is a member, that every node sees all five as Up, none of them as
  unreachable and no broken link between them. It also checks that every node's receptionist
  resolves all five workers and is settled at the version it shows. A node whose verdict judges an
  older version than its state is asked again, with at most five requests in all, since a node
  reads the verdict before the state. Every node must resolve all five subscribers of the event
  topic and have received an event from every node within the last three seconds, and every node
  must have probed and messaged every other one. An address
  listed as Up or heard from on the topic which no node advertises is a violation as well. Before
  those it checks for a split brain, two members whose Up sets do not overlap, and checks nothing
  further if it finds one. A load balancer outage longer than `TELLUS_LB_OUTAGE_SECS` is a violation
  too, at any time. Every node also reports the version of the application it runs. A verification
  seeing more than one is mixed, and its messaging check is what proves that the versions talk to
  each other. A uniform version replacing another is a violation unless every mixed cluster in
  between, one to four nodes on the new version, was verified: a roll which outruns the verifier is
  reported, not missed. It serves its own `/events` stream as well: the chaos transitions it reads
  from the state file, each verdict, each violation and each change of the load balancer's
  availability.
- **The telemetry backend** (`grafana/otel-lgtm`), one container holding an OpenTelemetry
  Collector, Tempo, Prometheus and Grafana, on the `edge` network only, so a partition leaves the
  export alone. The nodes, built with tellus's `traces` feature, the verifier and the load balancer
  export their spans to it over OTLP, and the nodes, built with tellus's `metrics` feature too,
  their metrics.

On Kubernetes the nodes are a StatefulSet of five behind a headless service, and the load balancer
is a service rather than Caddy. A partition is a pair of NetworkPolicies the agent switches on by
labeling pods, a roll is the StatefulSet's own rolling update with its partition stepped down one
ordinal per quiet window, and the agent shares a pod with the verifier so the two still meet over a
file.
[`k8s/README.md`](k8s/README.md) explains each of those, including why the nodes are a StatefulSet
when a Deployment is the natural default. The verifier is the same binary with the same
configuration, and is unaware of which stack it runs on.

## What it shows

- **Bootstrap**: five nodes starting at once resolve each other through seed discovery (one DNS
  name, or the pods of a label selector on Kubernetes). None of them admits anyone until one forms,
  the lowest address does, and the rest join it. A restarted node rejoins through the same
  discovery.
- **Departure versus death**: a node stopped with SIGTERM announces its departure, and the other
  members list it as Left within a gossip round. On Compose a killed one has to be detected and
  ends Down, so each rotation shows both ways out of a cluster next to each other. On Kubernetes
  the kill gives the node a chance to announce Left, and in the runs observed so far it did (see
  [Caveats](#caveats)).
- **Crash detection**: on Compose, a killed node's silence is noticed by the survivors' failure
  detectors and turned into a death by their downing providers, each on its own clock. On
  Kubernetes only the partition exercises this.
- **Partition resolution**: the majority downs the minority, and the minority, which cannot know
  it is the minority until it counts, downs itself. `KeepMajority` is what makes the two sides
  agree without talking to each other.
- **Restart to rejoin**: a downed node is dead for good, so the node process exits on its own,
  and the restart policy brings it back with a fresh incarnation the cluster admits.
- **Availability under all of it**: the load balancer answers throughout, which is the point of a
  cluster whose parts keep failing.
- **Cluster state as a value**: every node follows `cluster::changes` and logs each transition
  `ClusterState::diff` yields between two consecutive versions, a member joining, leaving, going
  Down, becoming unreachable or reachable again, each named by address and incarnation.
  `GET /cluster` answers the whole state, and `/inspect/events` streams every version of it.
  Versions increase by one per observed change, and a subscriber that fell behind is told of the gap
  and handed the current state instead of a transition it never saw.
- **Receptionist**: every node resolves all five workers by key without asking anyone, from the
  registrations the members replicated to it, and reports whether its directory is complete for
  its cluster state version; `GET /cluster` answers both. The probes resolve each member's worker
  from the same directory, at that member's address, before asking it.
- **Pub-sub**: every node publishes an event a second to a topic every node's listener subscribes
  to, and `GET /cluster` answers how many subscribers it resolves and whom it heard from within the
  last three seconds. A quiet window hence shows fan-out reaching every member, a restarted one
  included, through the subscription which replicated after its rejoin.
- **Rolling upgrade**: the node binary holds two versions of the application, and
  `endpoint.app_version` chooses which one a node runs: major 1 is the legacy one, major 2 the
  current one. The current one's pong, the answer to a probe, is schema version 1 and carries the
  answering node's application version, which the legacy pong lacks. Its `Schema` encodes version
  0 for a peer whose announced application version is below 2 and decodes version 0 into the
  current shape, so a legacy node and a current one probe each other without either dead-lettering
  anything; the job itself is unchanged. The roll moves the five nodes from 1.0.0 to 2.0.0 one at a
  time, with every mixed cluster verified, and the next roll moves them back, forever. A probe
  answered across versions reports no version, since the pong which crossed was version 0; the
  nodes' own versions come from `GET /cluster`. `docs/cluster.md`, "Rolling upgrades", is the
  contract this shows.

## Traces

Each probe and each availability check of the verifier starts a trace, and the W3C `traceparent`
header carries it to the node. A node handles `GET /probe` and `GET /cluster` in a server span
continuing it, and asks each other member from a `probe member` span, so tellus carries the trace on
to the member's worker. One `GET /probe` hence spans the verifier and, in a healthy cluster, all
five nodes:

1. Open Grafana at `http://localhost:3000`, then Explore, and pick the Tempo data source.
2. Search for traces of the service `tellus-verifier` named `GET /probe`, and open one.
3. Below the verifier's client span is the probed node's `GET /probe` server span, below that a
   `probe member` span per other member, and below each the `receive` span in which that member's
   worker answered. A failed ask shows as a `probe member` span marked as an error, with the
   reason as its description; the verifier probes in quiet windows, so such a trace appears only
   when a fault meets a probe.
4. The five nodes are instances of one service, `tellus-node`. Which node a span ran on is its
   resource attribute `service.instance.id`, the node's name: click a span and open its Resource
   Attributes.

The server span comes from axum-tracing-opentelemetry's `OtelAxumLayer`, the verifier's client span
and the `probe member` span from `#[instrument]`.

On Compose, a trace named `GET /cluster` shows the verifier's availability check through the load
balancer: the verifier's client span, Caddy's span and the server span of the node which answered.
Kubernetes has no Caddy, so there the check is the verifier's span and the node's.

## Metrics

Every node exports tellus's metrics over OTLP every 5 s, through
[metrics-opentelemetry](https://crates.io/crates/metrics-opentelemetry), and Prometheus in the
telemetry backend stores them. Grafana provisions the dashboard "tellus cluster" from
[`grafana/tellus.json`](grafana/tellus.json) on both stacks, at
`http://localhost:3000/d/tellus-cluster`. Each line is one node, labeled by its name, the
resource attribute `service.instance.id`. The export does not cross the partitioned network, so
both sides of a partition keep reporting.

The gauge panels and the count panels hide a sample older than 15 s. A node which is gone hence ends
its lines there instead of holding its last value for five minutes, as Prometheus would for pushed
samples. The rate panels have no such cutoff and keep plotting while their query window still holds
enough samples. Each counter has two panels: the count since the node's process started, and the
rate per second. tellus registers a dead-letter series with the first dead letter of its message
type and reason, so that dead letter shows only in the count, since a rate needs two samples. The
cluster counters start at zero when the endpoint starts, so their first event of a kind can appear
in the rate too if the backend collected a zero sample before it.

What the faults look like:

- **A kill.** On Compose, the victim's lines in the gauge and count panels break while it is down.
  The other nodes count one node death, the node whose downing provider decided it under the cause
  `downing_provider` and the others under `gossip`, and their `up` members drop to four until the
  victim has rejoined. On Kubernetes, the forced delete still sends SIGTERM first, which gives the
  victim a chance to announce Left. In the runs observed so far, the other nodes counted it as
  `left` and counted no node death. The StatefulSet creates the replacement without waiting for
  the old pod to stop, and the replacement gets a new address. In the run which verified the
  dashboard, `up` stayed at five, and the replacement started within about a second and reported
  before a sample expired, so the victim's lines did not break.
- **A partition.** Both sides report unreachable members, the minority the three nodes of the
  majority and the majority the two of the minority. The majority then moves the minority to Down,
  so its `up` members fall to three and its `down` members rise. The minority downs itself, exits
  and restarts, and rejoins once the partition heals. Lost connections and dropped frames
  (`lane_closed`) can rise as well, depending on whether a connection fails before it is closed.
- **A stop and each step of a roll.** The node leaves gracefully: the other nodes count it as
  `left` and their `up` members drop to four until it has rejoined, and they count no node death.
  The roll alternates between the two applications, one roll to the current one and the next back
  to the legacy one, so the live actors panel shows each node's worker change from `LegacyWorker`
  to `Worker` or back.

A `left` or `down` member stays in the member counts after its node has rejoined: each node keeps
the old incarnation for five minutes (`down_retention`) after learning its terminal state.

## Recording the video

`just record-cluster-demo-video` records a short video of Grafana against a running stack, either
one, for the website. It needs Node.js and ffmpeg with libvpx and libx264. The script,
[`recording/record.mjs`](recording/record.mjs), pins Playwright in its `package.json`. The recipe
installs the Chromium of that version, checks that it launches and then records two clips in
headless Chromium at 1280x720.

The first clip is a trace of a verifier probe in which the probed node asked all four other
members. Tempo must return such a trace within 60 s of a clean verification, else the take fails.
The trace must name five distinct, nonempty `service.instance.id` values, which the script logs
with the trace's ID. The clip is a drill-down in Grafana's Explore, played in real time, with a
cursor drawn into the page, since headless Chromium records none. It starts at a search for the
verifier's probes, selects the accepted trace and collapses its span tree. It then expands the
tree down to the `receive` span of one probe member on another node and opens that span's
details. The script reads `service.instance.id` from the details and fails the take unless it
names the node of that probe member. The clip ends 3 s later. The poster is its frame with the
expanded tree.

The second clip is the dashboard through a partition, with a fixed range of 180 s. In the quiet
window after a kill, the script waits for the clean point: the dashboard's own queries report five
members Up and none unreachable on all five nodes, and no per-minute panel shows an event. The range
starts there, aligned down to the 5 s step of Grafana's queries. The script then runs the plain
per-minute queries at that left edge and moves on to the next clean point while any of them counts
an event, so nothing of the kill is in view. It opens the dashboard on that range and waits until
the gauge panels' own range queries show the healthy baseline. If Grafana's answers cannot be
inspected, it waits 15 s instead and checks the baseline through Prometheus. The clip starts 10 s
before the partition. It ends once the gauge queries report the healthy state again after the
verification following the partition, and a refresh has shown it. If the partition starts less than
10 s after the clean baseline is on screen, or the recovery falls outside the range, the script
discards the clip and waits for the next rotation.

The script follows the verifier's `/events` and counts only events stamped after its hello, so the
replayed history never starts a clip. A lost stream or a wait past its deadline fails the take.
`RECORD_DEADLINE_SECS` shortens every deadline, and `RECORD_FORCE_BASELINE_FAILURE=1` holds back the
first clean point until its partition has started, which exercises the discard. ffmpeg trims each
clip, speeds the dashboard up five times and freezes its last healthy frame where the next fault
came too soon for 2.5 s of recovered view. It writes `observability.webm`, `observability.mp4` and
the poster `observability.jpg` to `recording/out`.

## Configuration

[`config/default.yaml`](config/default.yaml) carries everything the five nodes share, loaded with
[configured](https://github.com/hseeberger/configured) into tellus's own `BootstrapConfig` and
`EndpointConfig`. The compose file and the manifests add only what differs per node, as the
`CFG__NODE_NAME` and `CFG__ENDPOINT__ADVERTISED_ADDR` overrides configured layers on top. An
override is spelled `CFG__<SECTION>__<KEY>`, with double underscores between segments.

Which discovery a node uses is the one thing the default file does not carry. `CONFIG_OVERLAYS`
names [`config/dns.yaml`](config/dns.yaml) or [`config/k8s.yaml`](config/k8s.yaml), and that
overlay contributes the whole `seeds` section: overlays merge key by key, so a `seeds` in the
default file would leave a node configured for both at once, which deserializes into neither. A
node started without the variable does not start at all, which is the right answer to a node
which was never told how to find the others.

The relevant settings are:

- `bootstrap.min_nodes` (5): how many addresses, the resolved ones plus the node's own, must
  stay unchanged for the settle window before a node may form a new cluster. Joins do not wait
  for it: on every resolution, a node joins through the resolved addresses, so a restarting node
  rejoins as soon as discovery resolves one member. Sizing it to the deployment keeps five
  simultaneously starting nodes from forming two clusters which never merge. In exchange, a cold
  start forms no cluster before all five containers are running. That suits a fixed size cluster
  and not an elastic one.
- `endpoint.app_version` (1.0.0): the version of the application a node runs and announces at
  every handshake, which the roll overrides per node with `CFG__ENDPOINT__APP_VERSION`. Only
  majors 1 and 2 run; anything else, or no version at all, fails the start.
- `STARTUP_SECS`, `QUIET_SECS`, `PARTITION_SECS` and `RECOVERY_SECS` (chaos), `DEAD_SECS` and
  `STOP_WAIT_SECS` (chaos, Compose only), `FLUSH_SETTLE_SECS` and `ROLLOUT_TIMEOUT_SECS` (chaos,
  Kubernetes only), and `TELLUS_SETTLE_SECS` and `TELLUS_LB_OUTAGE_SECS` (verifier): the verifier
  only checks after the chaos agent has been quiet for the settle window. So the settle window must
  stay below the quiet window, and the quiet window must be long enough for a restarted node to
  have rejoined. A load balancer outage longer than `TELLUS_LB_OUTAGE_SECS` is a violation.
- `ROLL_QUIET_SECS` (chaos, defaults to `QUIET_SECS`): the quiet window between two nodes of one
  roll. It must stay above the settle window as well, or no mixed cluster is verified, which the
  verifier reports as `upgraded from 1.0.0 to 2.0.0 with 0 of 4 mixed clusters verified`; setting
  it to 10 is the way to see that violation on purpose. `RETRY_SECS` (chaos) is how long a roll
  step waits before retrying a failed Docker or kubectl call. `REQUEST_TIMEOUT_SECS` (chaos,
  Kubernetes only) bounds the kubectl call which clears the partition labels.
- `TELLUS_NODES`, `TELLUS_LB` and `TELLUS_CHAOS_STATE` (verifier, required): the comma separated
  base URLs of the five nodes, the base URL of the load balancer and the path of the chaos agent's
  state file.
- `otel.endpoint` (node, set by both stacks through `CFG__OTEL__ENDPOINT`) and
  `TELLUS_OTLP_ENDPOINT` (verifier): the URL of the OTLP endpoint over gRPC to export spans and,
  from a node, metrics to.
  Without it a binary exports nothing. `RUST_LOG` selects the log lines only; every span at
  `info` or above is exported with its events at `info` or above, whatever `RUST_LOG` says. A
  failed export is logged. A node flushes its last spans and metrics for at most three seconds
  when it exits, so a departure stays within Kubernetes's grace period even with the endpoint
  down.
- The chaos agents' remaining variables name what they act on, and their defaults match the
  stacks: `NODE_COUNT`, `STATE_FILE`, `OLD_VERSION` and `NEW_VERSION` in both;
  `CONTAINER_PREFIX`, `IP_PREFIX`, `INTERFACES`, `PUMBA_IMAGE`, `PUMBA_TC_IMAGE`, `VERSION_FILE`
  and `CHAOS_LABEL` on Compose; `POD_PREFIX`, `SELECTOR`, `STATEFULSET` and `FLUSH_SELECTOR` on
  Kubernetes.
- The `endpoint` section spells out the pluggable provider defaults, the adaptive phi accrual
  detector and `KeepMajority` after ten seconds of unreachability, so what the demo shows is what
  a deployment gets, visibly rather than implied. Every other `EndpointConfig` field keeps its
  default implicitly.

## Caveats

- The nodes wrap the transport in a two second connect timeout. QUIC gives up on a silent address
  only after its own handshake timeout, tens of seconds, and a partition leaves three of the four
  seeds silent. Bootstrap bounds each join attempt by its `join_attempt_timeout` itself, but a lane
  redialing a silent peer would wait out a whole handshake timeout per attempt.
- The nodes use `QuicTransport::dev`, which does not verify certificates. That lets the demo run
  without a certificate authority. A deployment uses `QuicTransport::mutual_tls`, which accepts
  only peers whose certificates verify against the cluster's certificate authority. A peer's
  advertised address is then bound to its certificate's `tellus://<ip:port>` URI SAN, or without
  one to its IP SANs.
- A node which downs itself mid-partition exits, so its container restarts without pumba's rules,
  which ends that node's side of the partition early. The fault is a container level one, and the
  demo's timings are sized so the interesting part has happened by then. Compose only: on Kubernetes
  the fault is a label on the pod, which a restarting container keeps.
- The kind cluster lowers the kubelet's restart backoff to two seconds. A node downed by the
  cluster exits on purpose, which the kubelet cannot tell from a crash loop, and its default
  backoff of up to five minutes would stall a demo whose point is continuous chaos. A real
  deployment keeps the default, so a self-downed node there is away for longer.
- The Kubernetes partition cuts with a NetworkPolicy, which drops what crosses rather than losing it
  in transit the way pumba's packet loss does. It is a cleaner fault than the network gives you, and
  it is why the Compose stack keeps pumba rather than being retired. A policy also only applies to
  connections which are new when it arrives, so the fault needs a privileged helper to forget the
  cluster's existing flows before it cuts anything at all. `k8s/README.md` explains that.
- The Kubernetes kill fault is not a crash. Even a forced delete stops the container with SIGTERM,
  and the kubelet raises every shorter grace period to two seconds. That gives the node a chance to
  announce Left, and in the runs observed so far the other nodes counted it as `left`, with no node
  death. A crash fault on Kubernetes is [#682](https://github.com/tellus-rs/tellus/issues/682). The
  fault has no fixed dead window either: the StatefulSet replaces the pod at once, and the
  replacement usually comes up on a different address. Compose needs its `DEAD_SECS` only because a
  container comes back at the same static address.
- `docker start` cannot change a container's environment, so under Compose the node's `command`
  is a shell line which reads `/chaos/version` from the shared volume into
  `CFG__ENDPOINT__APP_VERSION`, if the file exists, and then execs the node. A node which downs
  itself in the middle of a roll therefore restarts at the target version early, which the
  verifier reports as a mixed cluster it did not verify. On Kubernetes a container restart keeps
  the pod's environment, and a pod the kill fault deletes between rolls is recreated at the
  version the cluster runs.
- A roll step which cannot complete, a node which does not stop or start, a patch which fails or
  a pod which is not replaced, is retried every `RETRY_SECS` with the fault still named in the
  state file, rather than skipped: two nodes down at once would be a mixed cluster the verifier
  never saw. A roll stuck that way shows as an `upgrade` or `downgrade` state which never ends.
- The verifier's view of a roll lives in its memory, so a roll which completes between a verifier
  restart and its first verification is not held to the mixed cluster rule.
