# Clustered remoting

This document explains how tellus remoting (the `cluster` feature) works and which of the core
guarantees from [actors.md](actors.md) carry over the network, which weaken, and why. The
implementation lives in [`tellus/src/cluster`](../tellus/src/cluster). Its public API is flat for
what every node calls, with one submodule per pluggable family (`transport`, `downing`, `failure`,
`formation`), one for the payload codec (`codec`) and one each for the directory and the fan-out
over it (`receptionist`, `pubsub`). [`tellus-cluster-demo`](../tellus-cluster-demo) runs five
nodes of it under continuous crashes, departures, partitions and rolling upgrades.

## Overview

Remoting makes actors on different nodes message each other through the same API as local ones,
and every set of nodes doing so is a *cluster*.

`ActorRef` is location transparent: it implements `Serialize` and `Deserialize`, both failing with
`RefError::EndpointNotStarted` until the endpoint is started. Message types embed reference fields,
e.g. `reply_to: ActorRef<Reply>`, and work unchanged no matter where their counterpart lives.

Each process runs at most one remoting endpoint, started via `cluster::start_endpoint` with a
`Transport` (the provided one is QUIC via quinn, TLS included) and an `EndpointConfig`. The separate
`cluster-dev` feature adds `QuicTransport::dev`, which skips certificate verification and hence
exists only where it is asked for. [Configuration](#configuration) lists the keys of the endpoint,
of bootstrap and of the QUIC transport.

Membership is not optional. A started endpoint is *not* a cluster and admits nobody, `cluster::form`
makes it a cluster of one, and `cluster::join` makes it a member of the cluster one of its seed
addresses is in. Only members message each other. A handshake from a node which is neither a member
nor joining is refused, and so are a join toward a node which is a member of nothing and a handshake
from a member of another cluster. The member list is gossiped, so every member learns every other
from one seed address. A node shutting down cleanly announces its own departure with
`cluster::leave` instead of leaving the cluster to detect its silence. `cluster::lifecycle` reports
where an endpoint stands: `Unformed` after the start, `Formed` once it is a member of a cluster of
one or of many, and `Downed` once it was downed or left, which is final for the process. A leaving
node is `Downed` once `leave` has finished draining or `leave_timeout` has passed, or as soon as
its departure ends without a report.

A node gets into a cluster by joining it, and it gets its first reference to a remote actor by
discovery: `cluster::register` names a local actor and `receptionist::lookup_at` resolves that name
at a member's address from the replicated registrations. The seed addresses themselves can be
discovered instead of configured: `cluster::bootstrap` resolves them through a `SeedDiscovery`,
joins through them on every resolution and forms a cluster only once the view settles, see
Membership. `serialize_ref` and `deserialize_ref` remain for exchanging a reference out of band,
e.g. through configuration; the bytes carry the message type's manifest, so a wrong-typed resolution
is refused like a mistyped lookup. Every further reference travels inside messages.

Death watch works across nodes through the ordinary `ActorContext::watch`, with the weakened
contract below. Request-response works across nodes too: `ReplyTo` is serializable like a
reference, so `ActorRef::ask` and `ActorContext::reply_to` work unchanged against remote actors.
The `NoReply` detection of `ask` is weakened as described below; `reply_to` has no `NoReply` at
all, so a missing reply goes unreported there, on one node as across nodes.

A node's identity is its advertised address plus an *incarnation*, a UUID minted exactly once per
process start, so a restarted node is distinguishable from its predecessor and no process can ever
resurrect an incarnation.

## Configuration

With the `serde` feature `EndpointConfig`, `BootstrapConfig` and `QuicConfig` are deserializable,
e.g. from YAML. A key left out takes its default, an unknown key is refused, and a duration is
written like `250ms`, `10s` or `5m`. The codec is chosen by its name, as in `codec: postcard`. The
failure detector, the downing provider and the formation provider are each chosen by the name of
one of their provided implementations. An implementation without keys is given by its bare name,
as in `formation_provider: majority`. One with keys maps its name to them, as in
`downing_provider: { keep_majority: { after: 10s } }`, where `{}` takes every default, as in
`failure_detector: { phi_accrual: {} }`. The `deadline` detector maps its name to the deadline
itself, as in `failure_detector: { deadline: 3s }`. A custom implementation is still assigned in
code. The transport is not chosen by name:
`QuicTransport::from_config` builds it from a `QuicConfig`.

An invalid `EndpointConfig` or `BootstrapConfig` is refused by deserialization just as it is by
`start_endpoint` and `cluster::bootstrap`. Every constraint below is checked that way, except the
one on `down_watermarks`, which relates the values of different nodes. A `QuicConfig` is plain data:
its server name and the PEM files its paths name are validated by `QuicTransport::from_config`,
which reads them. Deserializing one is hence not yet a check that the node can present an identity.
A duration the clock cannot represent, e.g. `Duration::MAX` in code, is capped at about thirty
years, as a timer's delay is.

`EndpointConfig`:

| Key | Default | Constraint |
| --- | --- | --- |
| `advertised_addr` | required | neither an unspecified IP nor port 0 |
| `outbound_capacity` | 8192 | not 0 |
| `max_streams_per_peer` | 16 | not 0; lowered to what the transport offers, 100 for QUIC |
| `max_frame_size` | 1048576 (1 MiB) | at least 205, the widest handshake; may differ per node |
| `codec` | `postcard` | `postcard` or `cbor` |
| `app_version` | none | a semantic version, at most 64 bytes rendered |
| `heartbeat_interval` | 1s | not 0 |
| `watch_refresh_interval` | 2s | not 0 |
| `failure_detector` | `phi_accrual` | `phi_accrual` or `deadline`, see below |
| `failure_detector.phi_accrual.threshold` | 8.0 | finite and positive |
| `failure_detector.phi_accrual.max_sample_size` | 200 | at least 2, at most 10000 |
| `failure_detector.phi_accrual.min_std_deviation` | 100ms | not 0 |
| `failure_detector.phi_accrual.acceptable_pause` | 3s | 0 adds no pause; the margin left must cover the intervals, see below |
| `failure_detector.phi_accrual.warmup_deadline` | 5s | not 0 |
| `failure_detector.deadline` | none | not 0 |
| `downing_provider` | `keep_majority` | `keep_majority` or `down_after_deadline` |
| `downing_provider.keep_majority.after` | 10s | 0 adds no grace once a member leaves the reachability component |
| `downing_provider.down_after_deadline.after` | none | 0 adds no grace once a member leaves the reachability component |
| `down_retention` | 5m | not 0 |
| `down_watermarks` | 4096 | not 0; not larger than on the nodes joining this one |
| `leave_timeout` | 3s | not 0 |
| `reconnect_backoff.min` | 250ms | not 0; required once `reconnect_backoff` is given |
| `reconnect_backoff.max` | 3s | not below `min`; required once `reconnect_backoff` is given |
| `max_connect_attempts` | 8 | not 0 |
| `ambiguous_join_bound` | 30s | not 0 |
| `change_capacity` | 256 | a power of two, at most 65536 |

The failure detector must tolerate the longer of `heartbeat_interval` and `watch_refresh_interval`
after a burst of traffic, see [Failure detection](#failure-detection-and-node-death).

`BootstrapConfig`:

| Key | Default | Constraint |
| --- | --- | --- |
| `min_nodes` | 2 | not 0 |
| `settle` | 3s | 0 decides on the second resolution seeing the same addresses |
| `resolve_interval` | 1s | not 0 |
| `join_attempt_timeout` | 5s | not 0 |
| `formation_provider` | `majority` | `majority`, `majority_with_fallback`, `unanimous` or `explicit` |
| `formation_provider.majority_with_fallback.after` | none | 0 passes over on the first unavailable round |
| `probe_interval` | 30s | not 0; `null` turns the probe off |

`QuicConfig`:

| Key | Default | Constraint |
| --- | --- | --- |
| `bind_addr` | required | port 0 lets the OS choose |
| `cert_chain` | required | the path of a PEM file holding this node's certificate chain |
| `key` | required | the path of a PEM file holding the chain's private key |
| `roots` | required | the path of a PEM file holding the cluster's certificate authority |
| `server_name` | required | a DNS name or an IP address the certificates are issued for |

## Membership

A member's state is a three point lattice per incarnation: `Up < Left < Down`, and removal is
absence. `Left` is a departure the member announced itself, `Down` a death decided by the cluster,
so a downing after a departure wins. A detailed Left or Down entry is terminal and is the
incarnation's *tombstone*. Its address can also retain a *watermark*, the greatest dead incarnation
seen there (see Retention). Both *fence* what they cover, refusing it as dead: a tombstone its own
incarnation, a watermark its incarnation and every predecessor at that address. Everything which
asks whether an incarnation is dead treats Left as dead; only the receiving side of its connection
treats it differently, see Leaving. A restarted node returns as a fresh incarnation, never by
leaving Left or Down. That monotonicity makes the member list a state-based CRDT: merging is union
by node with the larger state per incarnation, hence commutative, associative and idempotent. So
duplicated, reordered or crossed gossip cannot corrupt it, and no versioning or anti-entropy
machinery is needed.

### Joining

`cluster::join` tries its seed addresses in order with the reconnect backoff between rounds, no
internal timeout, until one admits the joiner. It fails at once with `NoSeeds` when the seeds hold
no address but this node's own, since joining never forms. A join rides one dedicated connection:
the handshake names the joiner with `Join` intent, the seed admits it as Up and answers with its
member snapshot, which the joiner merges as *one* snapshot once its last chunk has arrived. Reading
that snapshot is bounded by `heartbeat_interval`; a seed which takes longer counts as a failed
attempt. A connection lost mid stream hence leaves no fragment of a cluster the joiner never joined.
Every further frame rides ordinary lanes. Only a node which is itself a member admits a join; a node
which is not answers `NoCluster`, which is retryable, so a seed list shared by nodes that are all
still starting forms nothing on its own. A node which is not a member but pinned to a cluster (see
below) answers `Joining` instead, while its member snapshot is pending and between attempts after a
failed one alike. That is retryable too, and formation counts it as unavailable: the pinned node is
no evidence that no cluster exists. The joiner's own address is skipped in every position. A member
joining again refreshes its member snapshot. The seed replaces its inbound connection from that node
with the join's, so the member's lane to that seed reconnects. A cluster is the transitive closure
of joins. Independent clusters must not share seeds: a joiner becomes a member of whichever seed
admits it first, and the two clusters never merge, since every handshake names its cluster (see
cluster identity below).

### Join holdback

A member holds back joins while any Up member is outside its reachability component, the same
members `ClusterState::unreachable` reports. A broken link between two members inside the component
does not count. A held join is answered `JoinsHeld`, which is retryable, so `cluster::join` keeps
retrying until the unreachable member is reachable again or downed. Why hold back? A side of a
partition which admitted new nodes could grow into a majority of its own, while the other side still
counts itself the majority too. A join from a younger incarnation at the address of an Up member is
admitted all the same, since it supersedes that member (see [Supersession](#supersession)), and so
is a member joining again. A member which is leaving holds back every join which would add a member,
see [Leaving](#leaving). Bootstrap retries a held seed and never asks the formation provider about
that round, since the refusal proves that a cluster exists there.

### Exclusive and pinned joins

Joining is exclusive and, once a cluster has answered, pinned. At most one join attempt runs per
endpoint, because two overlapping ones could be admitted by two different clusters before either is
recorded, leaving both counting this node; further callers queue. An attempt is abandoned if its
caller goes away while it waits its turn or for the transport to connect, since nothing has been
sent by then. From the `Join` handshake on it runs to its conclusion, since the peer may already
count this node from that moment. Once a seed's handshake, address and identity have been validated,
that address is *pinned*: only its cluster may admit this node afterward, and nothing may be formed
beside it. A round under a pin asks the pinned address first and then the other seeds. A seed of
another cluster refuses this node by its cluster ID (see cluster identity below), while another
member of the pinned cluster admits it, so a join completes even when the pinned address has gone
away for good. The pin then moves to that member's address. The pin is released by a completed join,
by the pinned address answering `NoCluster` or `Joining`, by this node being downed, or by bootstrap
seeing the address leave a newly settled discovery view. An answer of `NoCluster` or `Joining`
proves that the process at the pinned address has restarted, but the cluster which admitted this
node may live on in the other seeds. A round in which the pinned address answers `NoCluster` hence
goes on to the other seeds, and formation is decided on a round over every seed, not on that answer
alone. A pinned address answering as a member of another cluster has restarted too, and has formed
or joined that cluster since. Its pin is released only at the end of the round's pass over the
seeds, so the other seeds of that pass can still admit this node into the pinned cluster only.
Another member of the pinned cluster answering in that pass keeps the pin. Once the pin is released,
the same round makes another pass over every seed without it. The same holds whenever any pin is
released while a pass runs, by this round or by another caller, and the pass has collected an answer
refusing a cluster ID. Neither `cluster::join` nor bootstrap hence decides anything on answers
refusing a cluster ID which is no longer pinned. The address which answered as a member of another
cluster may admit this node in that pass. A round which ends pinned is retried by `cluster::join`
and by bootstrap. A round whose unpinned pass finds every seed a member of another cluster fails
`cluster::join` with `ForeignCluster`.

### Ambiguous joins

An attempt can also fail after its `Join` handshake was sent but before the seed's member snapshot
has arrived whole. That covers a timeout while exchanging handshakes, a closed connection, an
undecodable or unexpected first frame and a transport error. It also covers a reply which fails the
dialer's own checks: an advertised address other than the dialed one, an identity which does not
cover it, a dead incarnation, another codec or a reply naming no cluster. A join task which panics
once its transport connection is established counts too, even before the handshake is sent. The seed
may have admitted this node in each of these cases, so the endpoint records the address as
*ambiguous* and logs a warning. It records one whenever this node is unformed, pinned or not. A
failure after the pin, such as a panic or a member snapshot larger than the joiner accepts, leaves
the pin in place and is recorded as well, and so is a failure at another seed of the pinned cluster.
While the pin holds it refuses formation by itself. Once the pin is released, a record which has
not run out refuses it, since that seed may count this node. While any record refuses formation,
`cluster::form` fails with `FormError::JoinAmbiguous`, and bootstrap reports that as a declined
formation. Unless a
pin holds, any cluster may still admit this node, since nothing proves which cluster, if any,
admitted it. The record ends once that address answers `NoCluster` or `Joining`, which proves that
its process has restarted since, once a join completes, once bootstrap sees the address leave a
settled discovery view, or once this node has formed or been downed. Any other refusal leaves the
record in place: a seed refusing this node as a member of another cluster, for example, refuses the
ID a later pin names, not the earlier attempt, which it may still count. A record stops refusing
formation once `EndpointConfig::ambiguous_join_bound` (see [Configuration](#configuration)) has
passed since the first ambiguous attempt at its address. A later ambiguous attempt there renews
nothing, even once that deadline has passed. An address failing every attempt the same way hence
holds formation back for one bound, however often bootstrap asks it meanwhile. Only a record which
has ended starts over with the next ambiguous attempt. A record taken under a pin counts from its
first attempt too, so it may have run out by the time the pin is released.

### Cluster identity

Every cluster has an ID, a UUIDv7 minted when a node forms it, so clusters
order by formation time. A joiner learns its seed's ID from the seed's reply handshake and holds it
*provisionally*, together with the pin. It *commits* the ID only once the seed's member snapshot has
arrived whole, right before merging it, and from then on it is a member of that cluster for good.
`ClusterState::cluster` reports the committed ID, `None` before there is one. While the pin lasts,
the provisional ID counts like a committed one: every handshake this node sends, `Member` and `Join`
alike, carries the committed ID, else the provisional one, and every admission compares the peer's
ID against that same one. A handshake naming another cluster is refused as `ForeignCluster` and
logged at error level, and a dialer refuses a reply handshake naming another cluster the same way.
Both directions compare cluster IDs before the Down fences, so the refusal is `ForeignCluster` even
at the address of an incarnation this node holds Down, and a dial answered that way fails as
`ForeignCluster`, not as dead. An old fence hence never downs a node of another cluster. A handshake
naming this cluster, or none, still meets the fence. So a node which one cluster admitted cannot
also be admitted by an independently formed one while the pin lasts, and a seed answering with
another ID never replaces the pin. Releasing the pin drops the provisional ID with it, so a later
formation mints a fresh one. A node which has formed or joined a cluster is never admitted by
another: `cluster::join` fails with `ForeignCluster` once every seed of a round answered as a member
of another cluster. A `Probe` handshake is answered with the reply handshake, which names this
node's cluster, and is never admitted.

### Forming

A cluster comes into being by decision, never as a side effect. `cluster::form` makes this node a
cluster of one for a deployment which decides for itself. It is refused if this node is already a
member or has been downed. It fails with `FormError::JoinInFlight` while a join attempt runs, with
`FormError::ClusterPinned` while a cluster is pinned and with `FormError::JoinAmbiguous` while an
ambiguous join refuses formation. Otherwise `cluster::bootstrap` decides through a
`FormationProvider`, a pluggable trait like the `DowningProvider`; its provided implementations are
`Majority` (the default), `MajorityWithFallback`, `Unanimous` and `Explicit`. The provider sees the
*universe*, every resolved address united with this node's own, what each attempted address answered
and when the round ended. An answer is `NoCluster`, `Held` (a cluster holding back joins) or
`Unavailable`, which includes a seed answering `Joining`. Bootstrap passes every round which did not
admit this node to `observe`, including the rounds which must not form. It asks `form` only on a
round over a settled view which no seed admitted. `form` answers `Decision::Form` or
`Decision::Decline` with a reason: `NotLowest`, `NoMajority`, `Explicit` or `Other` for a custom
provider, while bootstrap adds `Ambiguous` for a formation the endpoint refused. A decline is logged
at warn level when its reason or its universe differs from the previous decline, at debug level
otherwise, so a node waiting for others says why once. `Majority` forms once a strict majority of
the universe, this node included, is known to be no cluster, and only at the lowest address of the
universe. The lowest-address condition ensures that only one node forms for a shared universe. The
majority stops a partitioned minority from re-forming if the universe holds every node. Both
conditions are on the universe rather than on who answered, so a node which cannot reach the lowest
address forms nothing. Formation liveness is hence a requirement on discovery, which must stop
resolving nodes that are gone. A reduced view must still satisfy `min_nodes` for the next-lowest
address to inherit the role. `Unanimous` forms only once every address of the universe is known to
be no cluster, again at the lowest, so any one unreachable address blocks a cold start. `Explicit`
never forms: the deployment calls `cluster::form` on one node, and bootstrap only ever joins.

`MajorityWithFallback` is the opt-in for a discovery which cannot be trusted to drop nodes that are
gone (`formation_provider: { majority_with_fallback: { after: 60s } }`). It keeps the strict
majority. The address which may form, though, is the lowest of the universe minus every address
which has answered nothing but unavailable for at least `after`. An address's timer starts with the
first round it is unavailable in; any other answer, and any round which did not attempt it, resets
the timer. The timers follow every observed round, so a round answered `Held` resets the timer as
well, although it never forms. An address unavailable again afterward waits a fresh `after`. It
trades uniqueness for liveness: a lowest address which is merely unreachable from some nodes, not
gone, can form a cluster of its own beside the one they form. A lowest address which is a member of
a cluster already, but unreachable from the others, is passed over just the same: an address which
does not answer looks like one which is gone, so the others form a second cluster. The foreign
cluster probe (see bootstrap below) reports such a double formation in
`ClusterState::foreign_clusters` on both sides, but the two clusters never merge.

### Bootstrap

`cluster::bootstrap` turns the seed addresses from configuration into discovery. A `SeedDiscovery`
resolves them; the provided ones are `FixedSeeds` in tellus, SRV and A/AAAA records in the
[`tellus-bootstrap-dns`](../tellus-bootstrap-dns) crate and pods listed by label selector in the
[`tellus-bootstrap-k8s`](../tellus-bootstrap-k8s) crate. The *universe* is the resolved set united
with this node's own address. On every resolution, bootstrap attempts to join through every resolved
address but this node's own, lowest first, in one round, so a node finds an existing cluster at
once. It pauses for `resolve_interval` after every round, then resolves again. A round waits for
each attempt at most `join_attempt_timeout` (5 s by default) and counts an attempt which outlasts it
as unavailable. Without that bound a silent address would hold the round until QUIC gives up on it,
30 s, so two silent addresses below a live member would use up a 60 s bootstrap timeout. The default
leaves room for a QUIC handshake, which takes milliseconds on a LAN, plus the `Join` handshake and
the member snapshot, each bounded by `heartbeat_interval`. An attempt which times out before it has
sent its `Join` handshake is abandoned, and the round goes on once it has given the join permit
back, so it leaves nothing behind. One which has sent its `Join` handshake runs to its conclusion,
since the seed may count this node already, and the round waits for it, at most two
`heartbeat_interval`s longer: one for the answer to the handshake, one for the member snapshot. Its
outcome counts for the round as if it had come in time: an admission makes this node a member, a
held join forbids forming, a validated answer pins the address, and a failure short of a definitive
answer is ambiguous, see above. Only the formation decision waits for the view to settle. It is
taken on a round over a universe which has held at least `min_nodes` addresses unchanged for the
settle window (`settle`), and only when none of them admitted this node. A round can take a while,
and a node registering meanwhile is not in its universe. So bootstrap resolves again after such a
round and decides only if that resolution shows the same universe, still settled. A changed universe
starts the settle window over, and the next round is taken over it. That adds no retry loop of its
own: a discovery which keeps changing its set blocks the decision as long as it changes, as the
settle window always did, while the order of the resolved addresses never matters. Joins go on in
every round regardless. A settled view holding fewer than `min_nodes` addresses blocks that
decision, so it is logged at warn level on every resolution. A round held back by a seed
(`JoinsHeld`) is only observed and never asked to `form`. So is a round in which every seed is a
member of another cluster: bootstrap retries it, while `cluster::join` fails on such a round with
`JoinError::ForeignCluster`. Bootstrap returns as soon as this node is a member, its own formation
included, and at once when it already is. Membership owns failure detection and downing from then
on. `min_nodes` counts the universe while the formation provider counts what its addresses answered.
That distinction keeps a restarted node from re-forming inside a partition: discovery is unaffected
by a partition, reachability is not. `FixedSeeds` should hence name every node: a partitioned
minority holding most of the seeds can otherwise form a second cluster after a restart. A list
missing nodes can also form several clusters at a cold start, without any partition. Resolve
failures are retried and restart the settle window, since nothing was observed during them. There is
no overall timeout, so the call is bounded by the caller's timeout. `Downed` is fatal per process
and means the caller should exit, letting the restart mint the fresh incarnation. What does this not
prevent? Nodes deciding on views with *different lowest addresses* can still form separate clusters,
which never merge on their own, since the formation rule is only as good as the universe it is taken
over. The settle window and the `min_nodes` floor make that less likely, so size `min_nodes` to the
deployment when possible (see Limitations).

### Foreign cluster probe

Once bootstrap has made this node a member, it spawns a task which keeps
the discovery and resolves it again every `probe_interval` (see [Configuration](#configuration);
`None` turns it off). It probes every resolved address which is neither this node nor an Up member
here, all of a round at once and the round bounded by the interval. A probe connects, sends a
`Probe` handshake, reads the reply handshake and closes. A reply naming another cluster than this
node's committed one is a *foreign cluster*. So are the handshakes this node refuses as
`ForeignCluster` and the dials answered by another cluster's reply. Each appears in
`ClusterState::foreign_clusters` with its address and cluster ID, and the list is logged at error
level every 5 min while it is not empty. An entry is dropped once it has gone unconfirmed for three
probe intervals (90 s by default), or once its address is an Up member here. Two clusters never
merge, so an entry is a split for an operator to resolve, see Limitations. The task stops once this
node is downed. Nothing is reported before this node has committed a cluster.

### Gossip

Every `heartbeat_interval` each node sends one gossip frame to every Up member. That
frame carries the full member list unless the member has been sent the current list already, in
which case it is empty. Every 10th tick sends the full list regardless. A node records per member
the version of the list it last sent in full, and only once the frames were queued on the lane. A
reconnect drops that record, so the next tick sends the full list again. A node also pushes its
full member list whenever the list changes locally, and the acceptor of every connection sends its
snapshot as the first frame behind the handshake. Every gossip frame, empty or not, doubles as a
heartbeat, so there is no separate ping. A member with a currently disconnected lane is skipped.
The skip is keyed on transport connectivity, never on suspicion. The uncounted system-frame queues
hence stay bounded while a member is retried, and two healthy nodes can never talk each other into
mutual silence. The push on a local change goes only to members whose lane is connected; the
periodic one also dials a member which has no lane yet. A state change hence reaches every member
with a live path within one gossip round per hop of connectivity; convergence is eventual, not
agreed, see downing below. Direct-link reachability rides the same tick: an edge change is versioned
by its observer, and every statement a node mints, accepts from a peer or promotes is queued and
fanned out once per tick, deduplicated by version at every hop. A statement is *merged* the moment
it arrives, so this node's own decisions never wait, and only its *forwarding* costs a round.
Reachability hence spreads one hop per tick exactly as membership does, and a burst of edge changes
costs one push per member per tick rather than one fan-out per record. Like gossip, a push skips a
disconnected lane. A statement naming a node which is not a member here yet cannot be merged, and
its observer resends only to its own peers, so a relayed one would be lost for good. Such a record
is therefore parked in a bounded table and admitted once membership catches up, which resumes the
relay past this node. A parked record naming a node which is Down here, or parked for longer than
`down_retention`, can never be admitted and is dropped. Connection setup sends the full observation
table, and every tick re-asserts this node's own standing unreachable statements, which together
repair a record lost with a connection rather than dropped on arrival.

Batching bounds each frame's size but not the replication, since every node forwards every
statement it accepts to every Up peer, the one it came from included. A single edge change hence
still costs O(n^2) copies of that record across the cluster, and a partition breaking e edges costs
O(e * n^2). That is an accepted bound, not one this design removes: it is the same order as the
membership push, and a smaller fan-out would trade the deterministic spread that downing agreement
rests on for a probabilistic one. Reachability is free while a cluster is healthy, since nothing is
then queued or re-asserted; membership is not, since every node sends a gossip frame to every peer
each tick, which is O(n^2) frames per interval across the cluster. While the list is unchanged those
frames are empty, but every 10th tick still copies the whole list, O(n^3) entries. Both are
deliberately simple for the cluster sizes this targets, and neither is meant for hundreds of nodes.

### Refusal

An inbound `Member` handshake from a node which is not an Up member is answered with a
refusal the dialer treats as retryable, since gossip may not have carried that node's join
everywhere yet. The backoff retry succeeds once it has. A dead incarnation's handshake is refused
finally. The outbound direction is optimistic: a send toward a node this endpoint does not know yet,
e.g. a reference which arrived ahead of the gossip naming its node, dials anyway and lets the far
side judge. A send toward a Left or Down incarnation is refused locally. Four more sends fail
locally: a send while this node is downed or leaving, a send toward another incarnation at this
node's own address, a send toward an address currently refused (see the wire model), and a send
toward a lane already bound to another incarnation at that address. In that last case a send toward
a successor fails until this node learns of its predecessor's death, one gossip hop away, since a
reference alone is no proof the predecessor is gone. A send toward another incarnation at this
node's own address opens no lane, since that lane would connect this node to itself. A reference to
an actor of this node's predecessor, e.g. one serialized before a restart and read back afterward at
the same address, hence fails fast.

### Supersession

A join from a younger incarnation at an address an Up member already advertises
proves the old process is gone, so the old incarnation is downed and the new one admitted. A join
from an older incarnation is refused as Down and downs the joiner instead. Where both directions
race, the younger incarnation wins: UUIDv7 incarnations order by minting time, assuming the
restarting host's clock did not regress. The direct join handshake stays the primary path; the
ordering only makes the gossip merge convergent.

### Leaving

`cluster::leave` announces a departure instead of leaving it to be detected: this node moves its own
entry to Left, pushes that member list to every Up member, stops sending anything else, drains its
lanes, and severs. The announcement goes to every Up member, a lane still being dialed included.
Sends are refused right after it, so it cannot grow a queue the way the periodic gossip would. A
send racing the leave on another thread may still be queued behind it, and it is drained with the
rest. Each lane's writers write out what is queued, the frame a writer holds included, and finish
every data stream. Then the control stream carries a `Drained` marker as its final frame, naming the
number of data streams this node opened on that connection. Directly in front of the marker, on the
same control stream, this node writes its own entry as Left. It does so on every connection which
carries a marker, also on one toward a member which has left or toward a node not known here,
neither of which the announcement reaches. The peer answers with a `DrainAck` once exactly that many
data streams have ended cleanly and every frame they carried was dispatched, provided it still
defers the departure. This node then closes the connection and counts the peer as acknowledged,
unless the lane handled a lost connection during the drain (see below). An acknowledgment proves
that every frame queued for the peer reached the framework's delivery path there, a local mailbox or
a logged dead letter. It does not prove that any actor handled them. The whole exchange is bounded
by `leave_timeout`: one deadline for every lane, not restarted between the phases. A lane goes to
the incarnation its latest connection reached, else to the newest one a send on it was addressed to.
It is drained unless that incarnation is Down when the departure begins, or older than a Left or
Down incarnation at its address without being Left itself. Such a lane is neither waited for nor
reported, since a node death already turned what was queued for it into dead letters or failed asks.
A lane toward a node not known here is drained too. A lane waiting out a reconnect backoff when the
departure begins dials again at once, and a lane keeps dialing until the departure has ended, so a
peer is reached whatever state its lane was in. Only once no member is Up at its address any more
does a lane which dials or backs off give up, at once, a connect still pending included. A
connection closed before the `DrainAck`, a read error and a writer which failed or could not finish
its stream never count as acknowledged; the marker is not even sent after a failed writer. Once a
lane has handled a lost or severed connection after this node began draining its lanes, a `DrainAck`
on a later connection does not count either, since frames the lost connection carried may never have
reached the peer. What matters is when the lane handles the loss, not when the connection broke. So
a connection which broke shortly before the drain began can rule out the acknowledgment as well. An
acknowledgment says nothing about frames lost with a connection whose loss the lane handled before
the drain began. A member which is gone already costs that timeout and then learns the departure
from another member's gossip, or, with no live path at all, from its own failure detection. Two
nodes may leave at the same time. Each then usually learns the other's departure and runs its death
while its own drain towards the other may still be waiting. Either leaver may wait out
`leave_timeout` for the other, also after it learned the other's departure. The other's `DrainAck`
is still taken then, while every other frame from that incarnation is dropped, so nothing arrives
behind its synthesized signals. The call returns a `Departure`, which lists the peers which
acknowledged the drain, those which did not since the connection ended first, a stream failed or a
connection was lost during the drain (each logged as a warning) or their lane gave up dialing, and
those which had not answered within `leave_timeout`. A fourth list holds the peers which left the
cluster themselves before they acknowledged: the incarnation the lane goes to is Left once the last
lane has ended, and whether it got what was queued for it is unknown. That includes a Left peer
whose lane handled a lost connection during the drain, even if a later connection carried its
acknowledgment. The peers are classified only then, so the report does not depend on the order in
which the drains of the lanes end. An acknowledgment takes precedence over a Left, while a Down, a
suspicion or a closed connection never makes a peer departed. `Departure::is_acknowledged` holds
only if every peer acknowledged, and `Departure::is_complete` also accepts the departed ones, which
is what a node leaving together with others can expect at best. Concurrent calls share the one
departure and its report, which runs in a task of its own. So none severs the connections another is
still waiting on, and a caller which is canceled only stops waiting. Leaving again after the
departure has ended returns its report as well. A node downed before it began to leave fails with
`LeaveError::Downed`. An endpoint which has neither formed nor joined a cluster has nothing to
leave. It fails with `LeaveError::Unformed` and stays as it was, so it can still form or join one. A
join in progress does not count as a membership: it may still make this node a member after the
refused leave. A departure which ends without a report, e.g. since its task panicked, fails safe. A
supervisor awaiting that task then latches this node Downed and severs every connection. Only after
that does it publish the failure, so every caller, concurrent or later, gets
`LeaveError::Incomplete` and never a report claiming an acknowledgment. Leaving is terminal per
incarnation exactly as being downed is, so the process is expected to exit, and only a restart
rejoins.

A leaving node admits no new member. From the moment its own entry is Left, this node answers a join
from a new address, and one which would supersede a member, with `JoinsHeld`. Sends are refused
right after its departure is announced, so no other member would learn of a later admission, and the
joiner would be a member in this node's list alone. The joiner retries as after any held join. Such
a join ends the joiner's round, so the seeds behind this node are asked only once it is gone, at the
latest after `leave_timeout`. A member joining again is still admitted, since that adds nothing to
announce. A leaving node starts no join itself: from the call to `cluster::leave` on,
`cluster::join` fails as `JoinError::Downed`. A join already running then ends as it would
otherwise, except that a refusal as Down severs nothing (see [Self-down](#self-down)).

The departure is part of the gossiped state, so a member recognizes it however it arrives: from the
leaver itself, or relayed by a third member, which can reach it before the leaver's own announcement
does. A member learning it treats the incarnation as dead at once: it sends nothing more to it,
refuses its joins and stops counting it as a member. The node death sequence, though, waits for
every inbound connection from that incarnation, counted from its admission, and for one the leaver
is yet to open. While the departure is deferred, this member admits the leaver's `Member` handshake
to drain, and only that one. That connection carries everything the leaver queued for this member,
and its streams are not ordered against the control stream the departure rides. So every stream of
the connection is read to its end, and a closed connection ends no reader early: what a stream still
buffers is delivered first. A stream which the close cut within a frame ends there, and the other
streams are still read to their end. Data streams which ended before the leaver's `Drained` marker
count toward the number it announces, and so do streams accepted only after it. Once that number has
ended, this member answers with a `DrainAck` and keeps the connection open until the leaver closes
it. The wait is bounded by this member's own `leave_timeout`, counted from when it learned the
departure and not restarted by the marker; past it, no `DrainAck` is sent. Then the death runs,
once, after the last connection's readers have finished: pending asks fail, the leaver's
registrations are evicted, the remaining watchers get synthesized signals. A reconnect which
supersedes a reader takes over its drain, since the superseded reader is no longer the last
connection. One abandoned before its reader started has drained nothing and does not end the wait.
While the departure is deferred, only a reconnect of the leaver itself supersedes its reader. A
successor admitted at the leaver's address meanwhile gets a reader of its own beside the leaver's,
whichever of the two connections was admitted first.
Without any connection from the leaver, the death waits for one, up to the same deadline. A death
which runs at that deadline is logged as a warning only where a connection of the leaver was
awaited, since the leaver was Up here or has connected to drain. The death of a leaver whose
departure this member merely learned of, as a joiner does from its seed's snapshot, is logged at
debug level. A downing of the leaver learned meanwhile ends the wait immediately, and the member is
Down from then on. Completing the drain changes only local state; the replicated state stays Left. A
drain frame outside a deferred departure breaks the protocol and closes its connection, like an
undecodable frame. That is a `Drained` marker on a data stream or from a member whose departure this
node does not defer, and a `DrainAck` on an accepted connection or toward a node which is not
leaving.

### Self-down

A Down watermark at a node's own address can cover its incarnation. When gossip or a
final refusal tells the node so, it honors the verdict: it logs at error level, severs every
connection, and refuses everything from then on; `cluster::join` fails as `Downed`. A younger
incarnation at this node's own address, arriving as a join or as an Up entry in gossip, has the same
effect, since it proves this process is the predecessor. Only a restarted process, with a fresh
incarnation, can rejoin. Honoring the verdict keeps the synthesized signals other nodes flushed
true. A leave is the same sever and the same latch, chosen by this node and announced first. It is
hence logged as the departure it is rather than at error level. A leaving node told its own Down
back, by gossip or a refusal, leaves that latch to its leave. Neither settles anything locally:
watchers of remote actors get no signal, asks resolve only by their timeout and actor-origin
requests not at all, which is why the process is expected to exit.

Until the leave latches, the leaving node goes on as before. A gossiped Down turns its own entry
Down, and the rest of that gossip applies as usual, the departures and deaths of other members
included. A downing provider's self-down is left to the leave the same way, and the membership loop
keeps running, so a deferred departure of another member still ends at its deadline. A join refused
as Down fails as `JoinError::Downed` and severs nothing, so the drain goes on.

### Retention

A detailed Left or Down entry is dropped `down_retention` after this node learned of
it, but its address keeps the greatest Left or Down UUIDv7 incarnation as a compact watermark,
together with its state, merged along the same lattice. A node learning a swept departure from a
setup snapshot hence learns a departure, not a downing. That watermark refuses the dead process and
every predecessor while allowing a restart, whose incarnation compares greater. The retention window
covers frames and gossip still naming the detailed entry in flight; after it expires,
`cluster::members` omits the dead incarnation while the fence stays. Only an incarnation this node
saw Up gets a detailed entry: one which was Down before this node learned of it becomes its fence
alone. So `cluster::members` and `ClusterState` lists may differ between nodes in which dead
incarnations they still show. Adopting every Down as a detailed entry instead would make a node
joining a long-running cluster gossip every fence it was handed, at every heartbeat, for a whole
retention window.

Watermarks ride connection setup, not the heartbeat. The periodic gossip carries the member list
alone, so it stays the size of the cluster however many addresses the cluster has outlived.
Connection setup exchanges snapshots carrying the watermarks too. The acceptor sends its snapshot
behind its handshake, and the dialer sends its own over the freshly bound lane. That is enough to
converge, because a node absent longer than the retention has to reconnect before it can say
anything, and either side of that reconnect hands the other its fences. A snapshot is split into as
many `Gossip` frames as `max_frame_size` demands, every one but the last marked `more` so a joiner
reads the whole of it; the merge, being a CRDT union, absorbs the chunks in any order.
`cluster::start_endpoint` refuses a `max_frame_size` below 205 bytes, the widest handshake. That
floor also holds one member and one reachability record with their envelopes, so chunking always
keeps a snapshot within it. `down_watermarks` caps the set, which bounds both the memory an endpoint
spends on outlived addresses and the time a connection setup takes to hand them over. Above the cap,
a watermark this node learned longer than `down_retention` ago is evicted, the earliest learned
first. Learning a newer incarnation at an address counts as learning its watermark anew; hearing the
same one again does not. A watermark learned within the retention is kept above the cap, so a death
this node has just learned is not forgotten at once, and a warning is logged when the set first
exceeds the cap. Twice `down_watermarks` is a hard ceiling, beyond which the earliest learned
watermark is evicted regardless. A detailed Left or Down entry still refuses its own incarnation
until it is swept, whether or not its watermark remains. A joiner accepts a snapshot of at most 2^16
members plus twice its own `down_watermarks` fences. Hence `down_watermarks` must not be larger on
any node than on the nodes joining it, and in practice it is the same on every node. An address
whose watermark has been evicted and whose detailed entry, if any, has been swept falls back to the
behavior it had before watermarks. A zombie's `Member` handshake is then refused as an unknown
member rather than told it is dead, and its `Join` handshake is admitted again.

The fence relies on UUIDv7 incarnations being monotone at an address. In particular, a host whose
clock moves backward across a restart can mint an incarnation below the watermark and be refused
until an operator intervenes.

### Members and downing

`cluster::members` answers the member list of the current cluster state (see below), `cluster::down`
downs a member by address, e.g. for an operator who knows a node is gone for good, and
`cluster::leave` leaves the cluster. `cluster::down` fails with `DownError::NotAMember` when no Up
member advertises the address, which is worth retrying while gossip converges. It fails with
`DownError::ThisNode` for this node's own address, since a node ends its own membership with
`cluster::leave`. That holds while it is leaving and after it has left, too. A process whose
lifetime is one actor system's lifetime calls `cluster::leave_on_terminated` in place of
`ActorSystem::terminated`: waiting for the tree first is what puts the departure behind every terminated signal the tree owes remote watchers. When the actor
system did not terminate cleanly, it still announces the departure and then fails with
`LeaveError::Terminated`. On an endpoint which has neither formed nor joined a cluster, it fails
with `LeaveError::Unformed` once the actor system has terminated.

### Example

[`examples/cluster.rs`](../tellus/examples/cluster.rs) runs all of this in four processes. It joins
through one seed address and converges on a member list nothing was configured with. Every survivor
downs a killed node into a synthesized terminated signal, and at the end the survivors leave, which
shows both ways out of a cluster in one run.

## The wire model

Every connection opens with one handshake in each direction. Its *envelope* is frozen across all
protocol versions: the `Frame` discriminant 0, the protocol magic, and the oldest and the newest
protocol version the sender speaks. The receiver decodes the envelope on its own first, negotiates
the newest version both ranges hold, and only then decodes the body with that version's schema. A
version extends the previous one's body only by appending fields, so the body of any version
decodes as the body of an older one. The dialer sends the body of its newest version, and the
acceptor answers with the body of the negotiated version. Without a version in common the acceptor
answers with its bare envelope and closes, the dialer fails the attempt as incompatible, and both
log the two ranges. A frame or field a later version adds is sent only to a peer which negotiated
that version. This build speaks versions 2 and 3, so it speaks version 2 to a node of tellus 0.6
and a rolling upgrade from 0.6 works. Both versions have the same body, which names the node, its
intent (`Member`, `Join` or `Probe`), its cluster ID, if it has one, the name of its codec, the
version of its application, if one is configured, and its `max_frame_size`. A peer naming another
codec is refused as `CodecMismatch`. The frames carrying a message, a reply or a multicast carry
the schema version of their payload, see Rolling upgrades; nothing gates that field, since version
1, the one of tellus 0.5, is not spoken: a 0.5 node and this one refuse each other at the handshake.

Version 3 adds the trace trailer. With the `traces` feature (see
[observability.md](observability.md#tracing)), a message, a reply or a multicast sent from a
traced span is followed on the wire by 25 bytes: the trace ID, the span ID and the trace flags of
the sending span, but not its trace state. The receiving node continues that trace, its span's
parent marked remote. The trailer is written only
on a connection which negotiated version 3, only when the sending span has a trace, and only if the
frame still fits `max_frame_size` with it; otherwise the frame goes out without it and that one
message starts no remote child. Admission checks the frame without the trailer, so a message which
fits is never refused for it. On a version 3 connection a reader accepts exactly no trailer or one
of 25 bytes behind those three frames, and nothing behind any other frame; a node without the
`traces` feature parses the trailer and drops it. A forwarded `ReplyTo` passes the trace on, so a
reply chained over two hops still continues the span which replied.

Each side sends toward a peer at the smaller of the two `max_frame_size` values, so the nodes of a
cluster may use different values, and a rolling deployment can change it. Every frame toward the
peer respects that smaller value: a message, a reply or a multicast beyond it fails at the send, and
the member, reachability and registrations snapshots are chunked to it. Wherever this document
speaks of a frame beyond `max_frame_size` on the sending side, it means that smaller value. Before
the first handshake with a peer has completed, a send is measured against this node's own value. A
frame queued then which turns out too large for the peer is dropped by the lane's writer as a dead
letter, never sent. Each side still refuses a received frame beyond its own value. A handshake
advertising a value below the floor of 205 bytes fails like one carrying an over-long string, see
Rolling upgrades.

All frames from one node toward another ride one lane: a set of outbound queues drained by one
connection. Sending enqueues synchronously at `tell` time; the receiving endpoint injects into local
mailboxes in arrival order. The queues are unbounded underneath with a reservation counter in front,
exactly like a local mailbox. One counter serves the whole lane, so `outbound_capacity` means the
same thing however many queues share it. Ordinary messages, multicasts and replies are subject to
the capacity, a multicast as one slot however many targets it names. System frames (watch
registration, terminated signals, reply-dropped notifications, gossip) bypass it but ride the same
queues, since a terminated signal must never be dropped and must never overtake. One frame kind does
not ride a queue at all: a registration snapshot for the receptionist sits in a slot next to the
control queue, replaced by every newer one. That slot bounds the pending snapshots to one per peer.

A lane is not one queue but a *control* queue plus a bounded pool of *data* queues, one per stream
of the connection, `max_streams_per_peer` of them at most. A frame delivered to an actor picks its
stream by hashing that actor's ID. The terminated and reply frames below hash another key, and a
`ReplyCanceled` frame rides the stream of the request it cancels (see Guarantees). `Watch`,
`Unwatch` and every remaining frame ride the control stream. A `Multicast` frame, which carries one
payload to several actors of the receiving node, names only targets hashing onto one stream and
rides it, so each target still receives it on its own stream. FIFO holds per recipient rather than
per node, and a large message only delays frames toward recipients hashing onto the same stream. The
mapping never travels the wire: the receiving side dispatches by the target named in the frame, so
only the sender has to agree with itself.

That the terminated signal names its *watcher* is what carries the ordering guarantee across this
split. A `Terminated` frame hashes onto the watcher's stream, the same one the messages the dying
actor sent that watcher ride, so the shared queue orders them. It costs one frame per watcher rather
than one per node. A `Reply` frame names the actor it is *delivered to* for the same reason: it
rides that actor's stream, behind whatever the responder told it before replying. A reply no actor
awaits, the answer to an `ask`, names none and keys on its nonce instead, which spreads such replies
over the data streams rather than putting a user payload on the control stream.

How many data streams a lane gets is a property of the transport, not an assumption: `Transport`
reports it, and a transport without streams reports none. QUIC reports the concurrent stream limit
it sets on its own transport config, `QuicTransport::DATA_STREAMS` (100). A larger
`max_streams_per_peer` is hence lowered to that limit rather than failing every connection. With no
data stream every frame rides the control stream, which is one ordered lane per peer carrying
everything. The guarantees hold there by the same argument rather than as a special case, which
keeps the abstraction implementable over a stream-less transport such as TCP. `Transport::connect`
must bound itself, since a silent address would stall the join attempt holding it, and joins run one
at a time per endpoint. `QuicTransport` bounds a handshake by its idle timeout, which
`QuicTransport::new` takes and refuses unless it is above the 10 s keep-alive, and which the other
constructors set to `QuicTransport::DEFAULT_IDLE_TIMEOUT` (30 s).

How much a larger pool buys was measured with `just bench-streams <streams>`, which sets
`max_streams_per_peer` on every node. One node keeps 64 asks of 64 KiB outstanding toward one actor
of a second node, 16,000 in all after a warm-up of 2,000. Meanwhile four serial probers ask 256 echo
actors on that second node, which share the transfer's lane, and 256 on a third node, which do not.
Every prober cycles over all echoes, so each echo is asked equally often. All three processes ran on
one 10-core arm64 machine over loopback, in release mode. Five runs per stream count followed one
discarded run each, interleaved:

| Streams | Bulk throughput (best, range) | Same node p50 | Same node p99 (best, range) | Other node p99 |
| --- | --- | --- | --- | --- |
| 16 | 11,385 messages/s, 711.6 MiB/s (685.3 to 711.6) | 366 to 403 us | 5.91 ms (5.91 to 6.10 ms) | 258 to 280 us |
| 100 | 10,871 messages/s, 679.4 MiB/s (664.1 to 679.4) | 364 to 388 us | 2.05 ms (2.05 to 5.42 ms) | 269 to 296 us |

An ask toward an echo hashing onto the transfer's stream waits behind the queued bulk, about 6 ms
here, which sets the same node p99 with 16 streams. About one recipient in `max_streams_per_peer`
hashes onto that stream. So 100 streams lowered the p99 to about 2 ms in four of five runs, but not
in the fifth. The p99.9 stayed at 6.1 to 7.0 ms with either count, and no ask in any run took more
than 10 ms. Every run with 100 streams moved less bulk than every run with 16, 4.5% less at best and
3.1% less on average. The default hence stays at 16:
a larger pool shrinks the share of blocked recipients without removing the blocking, and costs
throughput.

All data streams are opened when the connection is established, not on first use. A peer admitting
fewer concurrent streams than this node opens then fails the connection at setup, into the ordinary
reconnect path. Opened on demand, a stream that was never granted would instead stall whichever
queue happened to hash onto it, silently and forever, since these streams live as long as the
connection. For the same reason a stream failing at the receiver, with an oversize or truncated
frame or a reset, ends the whole connection there. The other streams are not left running beside a
dead one, and only a stream its sender finished ends quietly. The one exception is the connection of
a departing node, see Leaving, whose other streams are read to their end.

A departing node ends each of its connections with two control frames, see Leaving. `Drained`
is the last frame on its control stream, sent after every data stream is finished, and names how
many data streams the connection had. `DrainAck` answers it on the reply direction of the control
stream, which otherwise carries only the accepting side's setup frames.

A lost connection is reconnected, at once if it lived at least one `heartbeat_interval`, else with
exponential backoff; frames queued while the link is down are delivered after the reconnect, in
order. There is no replay of frames already handed to a dead connection: delivery stays
at-most-once, per-sender FIFO becomes "in order, with gaps". An address no Up member advertises is
given up after `max_connect_attempts` failed attempts, turning its queued frames into dead letters.
A member's address is retried until the downing provider settles its fate, whatever the attempts
fail with, since giving it up would fire synthesized signals for a node which is Up. Giving up is
not final: a later message dials again. An address no Up member advertises is given up at the first
attempt, not after `max_connect_attempts`, when the failure is one which retrying cannot change.
That is an answer which does not speak this protocol or shares no version with it, a failed identity
or address check, a node of another cluster or with another codec, or a frame beyond
`max_frame_size`. Such an address is refused, and a send toward it fails without dialing. The
refusal expires after 10 s. Every further refusal doubles that backoff, up to 10 min. A refusal
expired for longer than 10 min is forgotten, so the next one starts at 10 s again. An inbound
handshake from the address, an admitted join from it or a gossiped Up member at it lifts the refusal
at once and resets the backoff. Any other transport failure, a TLS handshake failure included, is
not refused: it is retried like any other retryable failure, up to `max_connect_attempts` times per
lane towards an address no Up member advertises. A refusal as Down refuses no address either: it
tells this node that it is dead itself, so this node downs itself (see *Self-down* above). A leaving
node leaves that to its leave, and its departure counts that peer as unacknowledged. A connection's
reader is aborted before the next one is dialed, so two readers for one peer can never interleave a
frame buffered on the dead connection behind a frame from the new one.

A lane belongs to an address but serves one incarnation: the handshake names the peer it is
connected to. From then on a frame addressed to any other incarnation at that address is a local
dead letter rather than traffic written onto its successor's connection. A reference which outlived
the node it names hence fails fast, close to the sender, instead of being dropped as an unknown
target on the far side. Frames already sitting in the lane's queues when a reconnect's handshake
reveals the successor are the exception: they drain onto the new connection and die on the far side,
a message as an unknown target and a reply as one naming another incarnation, at-most-once either
way.

## Guarantees

- **The tell contract extends verbatim.** Fire-and-forget, at-most-once; an unreachable node, a
  full outbound queue, a message encoding beyond `max_frame_size` and an undecodable payload all
  become logged dead letters. Undecodable includes a payload whose embedded reference names an
  actor of the receiving node which has already terminated or takes another message type: the whole
  message is the dead letter then, unlike a local tell to a terminated actor, which costs only
  itself. Undecodable also includes a payload, of a message or of a reply, whose `Schema::decode`
  panics. The panic is logged at error level, and the stream reader goes on with the next frame.
- **Per-sender FIFO holds** for messages from one sender to one target, "with gaps" across
  reconnects as above.
- **Remote death watch has two tiers**, indistinguishable in the API:
  - A *real termination*, delivered over the wire, keeps the full local contract: the terminated
    signal arrives behind all messages the terminated actor delivered to the watcher, and it proves
    the actor's destructors have run. This is because the wire watcher fires inside the target's
    local termination sequence. Its `Terminated` frame rides the same queue as the messages the
    actor sent that watcher before, the one their shared recipient hashes onto.
  - A *synthesized signal*, flushed when the watched actor's member is downed, proves none of that:
    the actor may be alive across a network partition and its destructors may never run. It
    guarantees exactly one thing, made true by construction rather than observation: **after the
    signal, no message from that actor is ever delivered through this endpoint again.** The node
    death sequence finds the incarnation Left or Down and stops all delivery from it before the
    signals are flushed. From then on a handshake from a Left or Down incarnation is refused; a Left
    one is admitted only while its death is deferred, before any signal is flushed. Distinguishing a
    crashed node from an unreachable one is impossible in an asynchronous network; this weakening is
    fundamental, not an implementation gap.

    Two cases fire the same signal without the node death sequence, and the promise above does not
    cover them. The first is a `Watch` frame this node cannot send: toward a refused address, toward
    another incarnation at this node's own address, toward a lane bound to another incarnation, or
    while this node is downed or leaving. The second is a lane given up for an address no Up member
    advertises, which signals every incarnation watched there. Neither marks the watched incarnation
    Down.
  - A *clean leave* keeps the real tier as the normal case rather than as a promise:
    `cluster::leave_on_terminated` announces the departure only once the local tree has terminated.
    So every `Terminated` frame it owes is queued first, and the drain covers those streams too. The
    announcement rides the control stream while the signals ride their watchers' data streams, and
    those are not ordered against each other. A peer learning the departure first, from the leaver
    or relayed, keeps reading every stream of the leaver's connection to its end, a closed
    connection included. So the messages and real signals behind it are still delivered before the
    node death sequence runs. The peer acknowledges the drain only once every data stream the leaver
    announced has ended and its frames were dispatched. Only a stream which does not end within the
    peer's `leave_timeout`, or a downing of the leaver in between, turns what is still unread into
    synthesized signals. Exactly once survives either way: the node death sequence takes the watcher
    entries, so a real signal arriving second finds none and fires nothing.
- **Watching a dead incarnation signals immediately.** A watch on a node already Left or Down fires
  the synthesized signal right away, except on a Left node whose connection still drains, where it
  fires with that node's deferred death. A node merely not known yet does not fire on that account:
  gossip converges per hop, and sending to such a node works, so firing on it would break the one
  promise the synthesized signal makes. It fires only when the `Watch` frame cannot be sent, see
  above. A node which never becomes a member is answered instead when its lane is given up, together
  with the asks that lane fails.
- **Unwatch keeps its contract.** It is enforced on the watcher's side in the run loop, which does
  not know or care whether a signal came from the local or a remote actor.
- **Watching is race-free.** A `Watch` for an already terminated (or never bound) actor is
  answered with an immediate terminated signal by the watched node, mirroring the local atomic
  registration close. A `Watch` for an abandoned actor (see [actors.md](actors.md)) is never
  answered, since no termination happened. Its route stays bound for that reason, also when it is
  bound after the abandonment, so the watch cannot pass for one of a never bound actor. A remote
  watcher of an abandoned actor hence gets only the synthesized signal, should its node be downed.
- **Request-response crosses nodes through the same API.** Serializing a `ReplyTo` moves the reply
  destination into a nonce-keyed pending table on its origin node. The receiving node gets a proxy
  whose reply rides a `Reply` frame back to the origin, and dropping the proxy without a reply sends
  a `ReplyDropped` frame instead. An ask still resolves exactly once, at latest at its timeout, and
  a `reply_to` reply stays FIFO with the responder's other messages to the asker, since the `Reply`
  frame names that actor and hence rides its stream. The `NoReply` detection weakens to best-effort.
  A request which cannot be queued fails the ask as it does locally: a full outbound queue as
  `MailboxFull`, and an unreachable node as `ActorTerminated`. An unreachable node means a Left or
  Down incarnation, a refused address, another incarnation at this node's own address, a lane bound
  to another incarnation or this node being downed or leaving. A request which encodes beyond
  `max_frame_size` fails as `TooLarge` and one the codec cannot encode as `NotEncodable`, both at
  the send rather than by timeout. `ReplyDropped` is fire-and-forget: one lost with its connection
  resolves the ask by its timeout, since a reply is not idempotent and nothing reply-related is
  replayed on a reconnect. An ask canceled before that releases its entry itself, so a lost
  notification costs it nothing.
- **A lost reply leaves the ask to `ReplyDropped`, downing or its timeout.** A proxy's reply which
  cannot be sent, because it cannot be encoded, for lack of outbound capacity, because it exceeds
  `max_frame_size` or because the node is unreachable, is logged as a dead letter. A panic in the
  reply's `Schema::encode` counts as a reply which cannot be encoded. It is logged at error level
  and reaches neither the responder nor, on a node which forwards the reply, that node's stream
  reader. The proxy then attempts the same `ReplyDropped` as for a dropped one. That attempt fails
  if the node is unreachable, and a reply which was queued successfully and lost afterward takes no
  such path, so then the ask's timeout remains the fallback. Downing a member fails every pending
  ask toward it as `NoReply`, after the tombstone and quiesce, so such a `NoReply` is never followed
  by its reply. Every member is heartbeated, so a vanished node's asks are settled by the downing
  provider, watched or not. Giving up a stale lane, one toward an address no Up member advertises
  anymore, fails the asks stamped with its peers the same way. If the transport reports the loss too
  late, the ask timeout still resolves the request.
- **A dropped request or reply releases the reply destinations it carries.** A message or reply
  frame names its payload's reply destinations next to the payload. So a request the receiving node
  dead-letters undecoded, e.g. toward a meanwhile terminated actor, is answered with `ReplyDropped`
  for each of them, and such an ask resolves as `NoReply` rather than by its timeout. A reply the
  asker's node dead-letters is answered the same way, whether it arrives after its ask ended, names
  another incarnation or fails to decode. A reply destination carried in a reply for the asker's
  current incarnation is hence released at the responder by that `ReplyDropped`, rather than kept
  until the responding actor terminates. One carried in a reply for a predecessor at the asker's
  address is not released by the frame. The responder stamped its entry with the predecessor, while
  the `ReplyDropped` comes from the current incarnation, so the responder ignores it, as described
  below. The responder releases that entry once it fences the predecessor as Left or Down. A request
  or reply this node itself drops, one whose framed size exceeds `max_frame_size` or one lost with
  its connection before the transport has taken it, releases the same destinations locally, since
  such a frame never reaches its peer as a whole. One lost with its connection after the transport
  has taken it is not released when it is lost, but only later, for instance once this node fences
  that peer. Only the peer a request was sent to settles it. A pending entry is stamped with that
  peer before its frame is queued. A `Reply` frame naming a nonce stamped with anybody else is
  dropped as a dead letter, and a `ReplyDropped` frame naming one is ignored. Nonces are unique to
  one process only, since every process counts from zero. So both frames also name the incarnation
  which asked. One naming another incarnation of this node, such as its predecessor at the same
  address, is dropped or ignored the same way and settles nothing here.
- **A pending entry lives only as long as its ask or its actor.** An ask which ends without its
  reply, by its timeout or by its future being dropped, releases its own reply destination, the one
  no actor awaits. So an ask which nothing answers costs its entry only until its timeout, not until
  the node dies. A destination the request carried for an actor is that actor's to wait for and
  stays. An actor-origin request has no timeout at all, so its entry is instead bounded by the life
  of the actor awaiting the reply: that actor's termination evicts it, through the same watcher
  mechanism the reference registry evicts routes with.
- **A forwarded `ReplyTo` chains through every hop, and so does its cancellation.** A `ReplyTo` may
  be forwarded to a third node, and each hop chains its reply through the previous one. The hop in
  the middle holds an entry of its own, stamped with the next node and remembering the origin it
  forwards for. Downing evicts it with either: with its next node, which owes the reply, as for any
  request, and with its origin, which nothing would deliver the reply to anymore. An entry which was
  sent can also be released without its reply, by an ask's timeout or drop or by its recipient's
  termination. Its node then sends a `ReplyCanceled` frame to the peer it was sent to, on the stream
  which carried the request. That frame is never sent before the request is queued, so the
  cancellation never overtakes it. That peer releases what it forwarded on behalf of that entry and
  cancels further down the chain in turn, so no hop outlives the origin's interest. The cancellation
  outlives the receipt: a reply destination forwarded only after it was canceled is canceled at its
  next peer right behind the request carrying it. A cancellation is fire-and-forget like
  `ReplyDropped`: one lost with its connection leaves the hop's entry to downing.
- **A `ReplyTo` serialized outside tellus is bound by its ask or its actor.** A `ReplyTo` serialized
  anywhere else, e.g. through a codec call of the application's own, is stamped with no peer, so
  neither downing nor a cancellation reaches its entry, and its bytes may never come home. No
  `Reply` or `ReplyDropped` frame settles such an entry either, since a frame settles only an entry
  stamped with its sender; only the bytes returning to this node and being deserialized there do. An
  ask's destination is hence also bound by the ask itself: once the ask has returned or its future
  was dropped, the membership tick releases the entry, canceling it at its peer if it was sent. An
  actor-origin destination stays bound by its actor.

## Discovery

The first reference cannot travel inside a message, so it is resolved by name instead.
`cluster::register(&Key::new("worker-pool"), actor_ref)` names an actor of this node, and fails with
`RegisterError::NotLocal` for a reference to an actor of another node.
`receptionist::lookup_at(&Key::new("worker-pool"), addr)` resolves that name at the Up member
advertising `addr`, from the registrations that member replicated here (see Receptionist below). No
frame is sent for a lookup: the answer is this node's copy of the member's registrations. Only
`cluster::form` or a join makes a node a member, and an address no Up member advertises answers
empty.

A `Key<M>` carries the message type next to the name, and the type travels as its manifest: `M`
implements `cluster::Manifest`, whose `MANIFEST` is a stable name chosen by the application, e.g.
`"worker-job"`. A key naming another manifest is refused as `TypeMismatch` rather than resolved into
a reference which drops every message told to it. The bytes of `serialize_ref` carry the manifest
the same way. A reference inside a message carries only its node and actor ID. On the node of the
actor it names, decoding a reference as another message type fails, since that node checks the type
the actor was bound with. The whole message is then dead-lettered as undecodable. On any other node
nothing checks its type.

tellus compares manifests, but it cannot check that a manifest names the same type on every node. A
manifest must be unique per type across the cluster, and every node must use a compatible payload
schema for it, which the schema version every payload carries checks, see Rolling upgrades below.
Collisions across nodes are unsupported: the receiving node decodes a payload with
its own type for the manifest. Two different types whose serialized layouts are compatible hence
decode, and the message delivered is silently misinterpreted; incompatible layouts are dead-lettered
as undecodable. Debug builds panic when two types of one process claim the same manifest, and that
is the only collision detected. tellus implements `Manifest` for no type of its own or of the
standard library. So every manifest in a cluster is one the application chose.

Discovery has these properties:

- **A lookup names one address, the directory holds every member.** Resolution composes with
  whatever names addresses already, DNS or an orchestrator, rather than duplicating it;
  `receptionist::lookup` is the same answer over every Up member at once.
- **An empty answer is the ordinary answer while a cluster starts up**: while the node at the
  address has not joined yet, while it has joined but not registered anything, and while its
  registrations have not been replicated here yet. Replication takes a round with no stated bound.
  Callers poll `lookup_at` or watch `receptionist::subscribe`. `receptionist::settled` says only
  that a snapshot from every Up member has arrived; a registration or termination after that
  snapshot shows up with the next replication.
- **More than one actor may hold one key**, and a lookup answers with every one of them at that
  address; pub-sub below is the directory used for fan-out.
- **A registration lives as long as the actor.** Naming an actor binds it exactly as serializing a
  reference to it does, and the same eviction drops both once it terminates.
- **The answer names an incarnation**, since a replica is held per member incarnation, so a
  resolved reference is the same kind of reference as one which arrived inside a message and stops
  working when that node is replaced.
- **Registering an actor which has terminated already registers nothing**, and returns `Ok`, since
  the registration would outlive its actor by no time at all.

## Rolling upgrades

A message type changes while nodes of the old and of the new application run side by side, so every
payload carries what crossing that boundary needs. Every type crossing nodes implements
`cluster::Schema`, which `Manifest` requires: a schema version, `VERSION`, sent alongside every
payload of the type; `decode`, which the receiver calls with the version the payload carries; and
`encode`, which the sender calls with the `Peer` the payload is for. The defaults encode and decode
the current shape as `VERSION`, 0 unless overridden, and refuse every other version. A `decode`
override refuses a version it cannot decode the same way, with `UnsupportedSchemaVersion` as the
source of its `CodecError`. tellus implements `Schema` for the types with one shape forever: `bool`,
`char`, the integer and float primitives, `String`, `()`, and `Option` and `Vec` of each of those,
plus `ActorRef` and `ReplyTo`. A container of an application type is no `Schema`, since its
elements' hooks would never run; the application wraps it in a type of its own. A field of an
application type inside a message is the same case: its hooks never run either, so a change inside
it bumps the enclosing type's `VERSION`. `Result` is no `Schema` either, so a reply of
`Result<T, E>` crosses nodes in a type of the application, usually an enum. Since `Manifest`
requires `Schema`, a published or registered type deserializes as well as it serializes.

Old code cannot be taught a new shape, so only the new code bridges the two. New code reading an
old payload is an upcast: `decode` matches the old version, decodes the old shape into its own type
and converts, as persistence does in `Versioned::decode`. Old code reading a new payload needs the
new code to send the old shape: `encode` reads `Peer::app_version`, the version of the application
the peer announced at its handshake, and encodes the old shape when that version predates the
change, usually through a view borrowing the fields of the current shape. The announced version is
the `app_version` of `EndpointConfig`, a semantic version compared by semver precedence. It is
`None` when the peer configured none, and before a handshake with the peer has completed, which a
message enqueued ahead of the first connection sees, since a payload is encoded when it is told. An
`encode` override treats `None` as the oldest version it still encodes. That makes those first
messages lossy, between two new nodes too: they go out in the oldest shape, and the receiver's
upcast delivers them without a trace of what the old shape lacks. Encoding the current shape for
`None` instead would make them dead letters at an old peer during a rollout, so delivering them is
the better of the two, and the window is one handshake, see Limitations. A downcast maps a value
the old shape has no place for, a new variant for instance, onto that shape as the application
decides: to an old variant or a default, or by omitting the data the old shape cannot represent. It
encodes the result with `Codec::encode` and fails only where that fails. A tell which fails to
encode is a dead letter at the sender, and the request of an ask fails the ask as `NotEncodable`. A
reply which fails to encode is logged as a dead letter, and its proxy attempts `ReplyDropped`.
Besides its application version, `Peer` names the node it stands for with `Peer::addr` and
`Peer::incarnation`. The `Pong` of the cluster demo
([`node.rs`](../tellus-cluster-demo/src/bin/node.rs)) overrides both hooks: it encodes version 0
for a peer below application version 2 and decodes version 0 into its current shape.

A payload of a version the receiving type does not decode is a dead letter: the warning names the
type and both versions, an ask fails as `NoReply`, and nothing is decoded with the wrong shape. That
holds in every codec. With postcard, which is positional, a shape changed without a version bump is
the one thing nothing catches. Two fields of one type swapped, a field replaced by another of the
same type, a field whose type changed, or a variant inserted or reordered decode silently wrong; a
`u32` read as `i32` turns 7 into -4, since postcard zigzag-encodes signed integers. A field added or
removed at the end is a dead letter, and elsewhere usually one: a field added in front of a string
or a vec can be absorbed by it. So every change to a shape bumps `VERSION`. Under postcard a field
must not be skipped with `#[serde(skip_serializing_if = ...)]`, since postcard writes nothing for a
skipped field and the receiver reads the next field's bytes in its place. The payload's shape hence
varies with the value under one `VERSION`, even with the same type on both sides, and the payload
can decode as another value without an error.

A rolling upgrade then takes one rollout: the new binary bumps `VERSION`, decodes the old version
and encodes it for peers whose application version predates the change, and the operator rolls it
out node by node. A rollback brings old peers back, which the same `encode` serves, as long as the
next release keeps the downcast. Without the sender route, two rollouts do the same: first a release
which decodes both shapes but still sends the old one, then one which sends the new one. A reply
forwarded through a node is re-encoded there with that node's schema and the origin's application
version, as is any payload the node sends. `tellus-cluster-demo` runs that rollout as one of its
faults: five nodes of one binary alternate between application versions 1.0.0 and 2.0.0, one node
per quiet window, with every mixed cluster verified.

CBOR, the other codec, is a safety net for a forgotten bump, not a replacement for it. It writes the
name of every named field and every enum variant into the payload, and the receiver matches them by
name. Fields in another order and a variant inserted or reordered hence decode correctly. An integer
field whose type changed decodes as the same number where the new type holds it, a `u32` 7 as an
`i32` 7. Where the new type does not hold the number, as for a `u32` holding 3,000,000,000 read as
an `i32`, the payload fails to decode. A named field added with `#[serde(default)]` decodes in both
directions: old code skips it, and new code defaults it where it is missing. A `ReplyTo` in a
skipped field is never answered, so its ask resolves by its timeout. A field added to a tuple struct
or a tuple variant fails to decode at old code, with or without `#[serde(default)]`. A removed field
still fails to decode at old code unless old code defaults it, and so does a field replaced by
another. A tuple struct or a tuple variant reduced to one field becomes a newtype struct or a
newtype variant, which fails to decode at old code even with `#[serde(default)]` on the removed
field. A named `Option` field counts as defaulted, since a derived `Deserialize` reads a missing one
as `None`. A new variant sent to old code fails to decode too. Each of these failures to decode is a
dead letter, so every change to a shape bumps `VERSION` under CBOR as well, and one rule covers both
codecs. The fields of a tuple, a tuple struct and a tuple variant have no names, so two of them of
one type swapped decode crosswise under both codecs.

CBOR writes `Some(None)`, `Some(())` and `Some` of a unit struct as null and reads them back as
`None` without an error, as the codecs of persistence do, see [persistence.md](persistence.md).
`Option<()>`, one of the types tellus implements `Schema` for, hence delivers `Some(())` as `None`.
Under CBOR, an application's own `SocketAddr` or `IpAddr` inside an internally tagged enum, an
untagged enum or a flattened struct encodes and fails to decode, a dead letter.

The names make a payload larger, the more so the smaller its values: the variant `Ping { seq: 7 }`
takes 12 bytes instead of postcard's 2, the struct `Order { id: 2, item: "pen", quantity: 3 }` 24
instead of 6, and a hundred readings of a device number, a float like 20.37 and a millisecond
timestamp 3,902 instead of 1,501. CBOR writes a float in 3, 5 or 9 bytes, the fewest which keep its
value, so readings like 20.25, which half precision holds, take 3,302. A long string costs about as
much as under postcard, and so does a byte string, but a `Vec<u8>` up to twice as much, since CBOR
writes a byte from 24 up in two bytes.

`just bench-cluster` ran five times under each codec on two Linux machines with 8 vCPUs, one x86_64
(AMD EPYC 9R14) and one arm64 (Neoverse-V1), with every node of a run on the machine's loopback.
Under CBOR, the median throughput of pipelined tells was 50 to 55% lower than under postcard, that
of pipelined asks 9 to 10% lower and that of pipelined actor-origin requests 20 to 37% lower. A
single round trip of each kind took 1.9 to 4.9 us longer in the median, 4 to 13%. The bulk transfer
moved a median of 592 MiB/s under postcard and 32 MiB/s under CBOR on the x86_64 machine, and 454
and 28 MiB/s on the arm64 one.

The bulk transfer's messages carry a `Vec<u8>` of 64 KiB of zeros. Under both codecs, serde writes a
`Vec<u8>` element by element, as a sequence of `u8` values, and reads it back the same way. Postcard
writes each element as one byte, the same bytes as for a byte string. CBOR writes each element as an
integer of its own. On machines of the same two kinds, the codec alone took 96 us under postcard and
2,204 us under CBOR to encode and decode one such message on x86_64, and 128 and 2,639 us on arm64.
With the payload declared as a byte string, it took 2.5 and 5.3 us on x86_64, and 2.2 and 5.6 us on
arm64.

Under CBOR, a byte payload should therefore be written as a byte string, for example as a `Vec<u8>`
field declared with `#[serde(with = "serde_bytes")]` of the `serde_bytes` crate. CBOR then writes
one header holding the length, followed by the bytes. Postcard writes the same bytes for either
declaration, so under postcard declaring an existing `Vec<u8>` field with `serde_bytes` changes no
shape. Under CBOR it changes the field from an array to a byte string, which bumps `VERSION` like
every change to a shape. Without the bump, either declaration still decodes the other's payload in a
struct and in an externally or adjacently tagged enum. Inside an internally tagged or untagged enum
or a flattened struct, which serde decodes from a buffered copy, old code fails to decode the byte
string, while new code still decodes the array. A message of type `Vec<u8>`, one of the types tellus
implements `Schema` for, is written element by element too, so a byte payload sent as a message of
its own should be wrapped in a type of the application.

Every node of a cluster uses one codec. Its name rides every handshake, and a peer naming another
one is refused as `CodecMismatch`, terminal like `ForeignCluster`, so switching the codec is no
rolling upgrade. The codec is one of the variants of `cluster::codec::Codec`, so there is no custom
codec. Persistence has a `Codec` of its own, a trait an application may implement, see
[persistence.md](persistence.md). The rendered application version is bounded to 64 bytes, refused
by `start_endpoint`. A dialer's handshake whose codec name or application version exceeds 64 bytes,
or whose application version is not a semantic version, fails the acceptor's checks. The acceptor
drops the connection without a refusal, and the dialer retries as after any failed connection
attempt: towards an address no Up member advertises up to `max_connect_attempts` times, towards a
member until the downing provider settles its fate. A reply handshake failing the same checks fails
the dial like an answer which does not speak this protocol, see The wire model. The widest
handshake, 205 bytes, is the floor of `max_frame_size`. A handshake advertising a `max_frame_size`
below the floor fails the same checks (`HandshakeError::FrameSizeTooSmall`), so the acceptor drops
it without a refusal too. The acceptor logs the handshake error at warn level in each of these
cases.

## Receptionist

`cluster::receptionist::lookup(&key)` answers every actor registered under a key on every Up member,
this node included, without sending a frame. `receptionist::subscribe(&key)` returns a
`Subscription` whose `changed` resolves whenever that set changes and whose `current` reads it.
`receptionist::settled(version)` says whether the answer is complete for a cluster state version.
The key is the `Key<M>` of discovery, so a name registered on an Up member only for other message
types is refused as `TypeMismatch` by `lookup` and `current` alike, never answered as an empty set.

Once this node's own entry is Left or Down, because it left, was downed or downed itself, `lookup`,
`lookup_at` and `current` fail as `NoLongerMember`. Every answer lists Up members only, so an answer
would leave out this node's own registrations and read like a cluster where nobody registered. A
node which is leaving answers as usual until its entry is Left, which is the first step of `leave`.
`cluster::lifecycle` still reports `Formed` until `leave` has finished draining or `leave_timeout`
has passed. A departure which ends without a report, e.g. since its task panicked, makes it
`Downed` as soon as it ends. A node which never formed or joined a cluster has an Up entry of its
own and answers its own registrations. `subscribe`, `settled` and `settlement` answer from no
resolved set and still answer; a `Subscription` taken earlier fails on its next `current`.

Every node replicates the full set of its own registrations as one versioned snapshot per origin
incarnation, grouped by key: each key (kind, name, manifest) once, followed by the IDs of the actors
registered under it. It goes out on every connection setup, in both directions, on every change of
the registry, and it is offered again to every Up peer each `watch_refresh_interval`. That offer
catches up a lane which did not exist when the registry changed; a lane already holding the current
version is sent nothing. Toward a peer the snapshot is not queued but put into a slot on the lane,
which a newer snapshot replaces. The control stream's single writer writes the slot's snapshot chunk
by chunk, back to back. So at most one snapshot is pending per peer whatever the writer's speed, and
a snapshot is contiguous on the stream. Chunks are numbered and sized within `max_frame_size`, an
empty set being one chunk; a key's group may be split across chunks, and a registration which cannot
fit one frame is refused at `register` as `Oversize`. Toward a peer with a smaller `max_frame_size`,
a registration which does not fit one of its frames is left out of its snapshot with a warning. The
receiver reassembles chunks per version in a sparse buffer local to the connection, so memory
follows what is received rather than what a frame declares, and merges the parts of a split group.
It drops a snapshot whose chunks hold more registrations or more bytes than a node may register. It
refuses an empty group and an empty chunk of a snapshot of several, so the chunk count is bounded as
well. It applies a snapshot once every chunk is present, drops an older version when a newer one
begins, and keeps the highest version per origin; a partial snapshot dies with its connection. This
node is an origin too: its own registry set is applied as the self replica through the same path, so
local and remote registrations are one thing to a lookup.

Eviction is synchronous. A member's replica is removed in the node death sequence, before the
synthesized terminated signals are flushed. Every answer is filtered against the Up members at the
moment of reading, both the entries and the origins holding a name under other types. So a lookup
never names an actor of an incarnation this node has marked Down, and a Down origin never turns an
answer into a type mismatch. A snapshot which arrived before its origin was Up here is kept hidden
and wakes nobody, since the set it answers does not change. It becomes visible when the origin is
Up, which is the one change subscribers are woken for. Likewise a snapshot which arrives after its
origin's Down, one already past the delivery gate, is discarded and the published set kept: the
eviction which follows is the one change, an empty snapshot included. A snapshot is stored and
published under the membership lock which judged its origin Up, so a death landing meanwhile waits
for it and then evicts what was published, a second real change rather than a duplicate of the
first. A lane given up on evicts nothing, since a member may stay Up through the other direction.

`settled(version)` is true exactly when `version` is the current cluster state version and every
member Up in it, other than this node, has delivered a snapshot which lookups answer from, an empty
one included. A snapshot held for a member not yet Up does not count, since lookups skip it until
the member is. A replica exists only through its incarnation's own snapshot and leaves with its
Down, so a version whose Up set gained a member is not settled until that member has delivered and
is Up. This is what tells an empty answer from an incomplete one. `cluster::changes` carries the
same judgment as `Change::Settled`, a `Settlement` of version and verdict. It is sent under the
replica lock whenever the verdict or the version it judges changes, in order with the states. So a
consumer learns a flip without polling and never sees a verdict before the state it judges.
`receptionist::settlement` and `settled(version)` compute fresh.

The guarantee is eventual: after the last change, every connected member's answer converges to the
same set, and no answer names an actor of an incarnation this node has marked Down. A subscriber
sees a registration once the origin's set has reached this node and the origin is Up, never earlier
and never after the origin is Down. Cluster-aware routers, round-robin or consistent hashing over
the resolved set, fall out of this without further work.

## Pub-sub

A topic is a key under another name: `cluster::pubsub::Topic<M>` wraps the `Key<M>` of discovery.
`pubsub::subscribe(&topic, actor_ref)` registers an actor of this node under it, and
`pubsub::publish(&topic, message)` resolves the topic through the receptionist and tells each
resolved subscriber, this node's own included. This node's own subscribers are told first, each a
clone of the message, which is why `M: Clone` is required. There is no mediator and no second queue.
The message is serialized only if a subscriber lives on another node, and then once per node, since
`Schema::encode` may shape it per peer. Toward each node, the subscribers hashing onto one data
stream share one `Multicast` frame, which names them all and carries the payload once. A group too
large for `max_frame_size` is split over several frames on that stream, in order. The receiving node
delivers a multicast to each of its targets in turn, and a target it cannot deliver to is a dead
letter of its own. The answer is the number of subscribers told, never of deliveries: an unreachable
node or a full outbound queue makes the message a dead letter for every subscriber its frame names,
as for a `tell`.

Serializing a `ReplyTo` moves its destination into this node's pending replies, so one
destination cannot travel to several nodes. A message whose serialization takes one is possible
only through a cloneable wrapper an application writes around a `ReplyTo`. The node whose encoding
took the destination gets it as an ordinary message frame to its first subscriber alone, which
receives the working destination, and every further subscriber of that node is told on its own,
finds the destination taken and gets a dead letter. A node whose encoding left the destination
alone, e.g. an older peer for which `encode` omits it, gets its multicast as usual. A local
subscriber, told first, receives its clone as for any local `tell`.

A topic and a discovery key of the same name are distinct keys, since the key's kind travels with
it. So a lookup of `Key::new(name)` never lists the subscribers of the topic `name`, and neither
turns the other into a type mismatch. `receptionist::lookup` and `receptionist::subscribe` on
`topic.key()` are how an application reads or watches the subscriber set.

There is no unsubscribe, exactly as there is no `cluster::unregister`: a subscription lives as long
as its actor, and an actor which leaves a topic while running subscribes a child it can stop
instead. The type rule is the receptionist's: a publish is refused as `TypeMismatch` only when the
name is held on Up members for other message types and for none of the topic's. Subscribers of the
matching type are told whatever else the name is held for. Likewise, a publish on a node whose own
entry is Left or Down tells nobody and fails as `NoLongerMember`, rather than answer `0` as if the
topic had no subscribers.

The guarantee is the `tell` contract restated for a set of recipients, and nothing beyond it.
Delivery is at-most-once per subscriber. Sequential publishes from one node reach one subscriber in
publish order, interleaved with that node's direct tells to it in send order. That holds since every
frame toward one actor rides the one stream of the lane toward its node, a multicast included, "in
order, with gaps" across reconnects. Concurrent publishes fan out interleaved and may reach two
subscribers in either order. A subscriber can receive only the publishes made after its registration
reached the publishing node and its origin was Up there. It receives none earlier and none after its
node is Down there, which is the receptionist's visibility and eviction rule rather than anything
pub-sub adds.

## Failure detection and node death

Every Up member is heartbeated: the periodic gossip is the heartbeat, and every inbound frame counts
as one. A pluggable `FailureDetector` per member turns silence into a local *directly unreachable*
mark, cleared again by the next heartbeat. The default is the phi accrual detector, which learns
each member's inter-arrival distribution and turns one threshold into a per-member deadline. The
deadline detector remains the deterministic choice, e.g. for tests. Since traffic counts, a burst
teaches a detector intervals near zero, after which the silence until the next heartbeat or watch
refresh is the longest a healthy member stays quiet. `cluster::start_endpoint` hence feeds one
detector such a burst and refuses a configuration under which it would not survive the longer of
`heartbeat_interval` and `watch_refresh_interval`. Direct unreachability is an observation, not
member state: its versioned edge is relayed so every connected member can derive the same
reachability graph.

A node warns `member directly unreachable` for every Up member its own detector marks, and repeats
the warning every minute while the mark lasts. A member outside this node's component is the
downing provider's to resolve. A broken link is not: it is a direct edge reported unreachable while
both of its ends stay inside the component, since they still reach each other through other
members. No provider downs either end, so the link lasts until it heals or an operator removes one
end with `cluster::down`, which the warning names as the remedy. Once the statement has been
relayed, every member of the component lists the link in `ClusterState::broken_links` (see
Cluster state).

Downing is a separate decision, made by the pluggable `DowningProvider`. It is polled every tick
with the members outside this node's connected component, the *unreachable* members which
`ClusterState::unreachable` lists. They are passed as `Disconnected` rather than as direct
unreachability marks. An edge is absent if either endpoint reports the other unreachable; an absent
direct edge does not split a component while an alternate path exists. A member hence leaves the
component only once every direct edge between it and the rest of the component has been reported
broken, by either end, and those statements have been relayed here. How long downing takes from then
on is the provider's choice: `KeepMajority` downs only once every unreachable member has been
unreachable for its `after`. A provider's verdict is either the members to down or a *self-down*,
which is what lets a provider resolve a partition instead of only observing one.

Downing runs the node death sequence: mark Down (the tombstone), close the lane, wait out in-flight
deliveries, fail the pending asks, evict the member's registrations, flush the synthesized signals.
A new incarnation joining at a member's address downs the old incarnation the same way, as does
`cluster::down`. So does a member's announced departure, once that member's connection has drained
(see Leaving). A self-down severs every connection instead, exactly as an incarnation which learns
through gossip that it was downed elsewhere.

The default is `KeepMajority`, with the deadline `after` from [Configuration](#configuration). Once
every unreachable member has been unreachable that long, the side seeing a strict majority of the Up
members downs the others and any other side downs itself. An even split goes to the side holding the
member with the lowest address. At most one side of a partition hence survives, provided the member
lists agreed before it. A partition into more than two sides can leave none: when no side holds a
strict majority, nor exactly half including the lowest address, every side downs itself. Two sides
which never gossiped a new member to each other can both count themselves the majority; deciding
from gossiped membership rather than from an external arbiter cannot rule that out. In a cluster of
two every failure is an even split: the higher address downs itself even when it is the lower one
which crashed. So a two-node deployment which must survive either one failing needs a third member.
`DownAfterDeadline` is the unilateral alternative, downing whatever is unreachable past a deadline:
each side of a partition downs the other and one cluster becomes two, each satisfying its own
synthesized-signal contract. It is a development and testing choice, where downing on nothing but a
deadline is what makes a node death reproducible.

What no provider removes is the fundamental part: a crashed node and an unreachable one are
indistinguishable, so a surviving side downs members which may well still be running, and a
minority keeps working until it notices and downs itself. Either way a downed node rejoins only as
a restarted process, and the synthesized signals stay true for the endpoint which flushed them,
which is exactly what the weaker tier of the watch contract promises.

The watch protocol is self-healing without any redelivery machinery: `Watch` frames are re-sent
after every reconnect and re-asserted every `watch_refresh_interval` (registration is idempotent
on the watched node). A `Watch` or `Terminated` frame lost with a broken connection is hence
compensated on the next connection or the next refresh. A re-sent `Watch` for a meanwhile
terminated actor is answered with `Terminated` right away. The refresh covers the loss a reconnect
cannot see: a `Terminated` frame lost with the *watched* side's connection while the watcher's own
lane never broke. The healed answer still reflects a real termination, delayed by at most the
refresh interval, which stays below the failure detection deadline, so a quiet pair heals by
answer rather than by a false node death. The downing provider covers the remaining case of a node
that never comes back.

## Cluster state

`cluster::cluster_state` subscribes to this node's view of the cluster. Like `cluster::lifecycle`
and `cluster::changes`, it fails with `ClusterStateError::EndpointNotStarted` before the endpoint is
started, and `cluster::members` with `MembersError::EndpointNotStarted`. It returns a
`ClusterStateSubscription` whose `current` answers the versioned `ClusterState` as of now, whose
`changed` resolves once a newer version has been published and whose `wait_for` resolves with the
first state it reads which satisfies a predicate. Underneath is a `tokio::sync::watch` channel which
holds the current value in an `Arc`. A value is the member list plus the Up members this node
derives as unreachable, both of the same version. A value also names this node, address and
incarnation, so a consumer tells its own entry from a predecessor's at the same address.
`Member::incarnation` exposes the same identity per member, opaque and ordered. A value also names
its cluster as a `ClusterId` once this node has committed one, `None` before. A `ClusterId` is
opaque too, and ordered by formation time. `Member` always serializes, since gossip carries it in
that form. `ClusterState` serializes with the `serde` feature, and a deserialized `ClusterState` is
a mirror, nothing in tellus consumes it. There are no deltas: `ClusterState::diff` computes the
transitions between two values. A stream of whole values hence needs no catch-up snapshot, which
removes the race between a snapshot and a stream of transitions. A `Transition` names one member:
`Up`, `Left` or `Down` when it is newly listed in that state, and `Forgotten` when its Left or Down
entry was swept after its retention. `Unreachable` and `Reachable` say that an Up member entered or
left the unreachable set. A value also lists the foreign clusters seen at discovered addresses (see
the foreign cluster probe under Membership), each with its address and cluster ID, ordered by
address. A change of that list is a change of the value like any other, but `ClusterState::diff`
yields no transition for it, since it says nothing about this cluster's members.

A value also lists the broken links (see Failure detection and node death). Each is the observer
and the subject of one unreachable statement whose two ends are Up members inside this node's
component, ordered by observer, then subject. A link both ends report broken is hence listed
twice, once per direction. Members outside the component are in the unreachable set instead, so a
statement involving one of them is never a broken link. The list is derived from the same member
list and reachability graph as the unreachable set. A change of it is a change of the value, and
`ClusterState::diff` yields no transition for it either.

The value is published by the mutation, not by a loop. Every path which changes the member list or
the reachability graph runs through one update operation on the endpoint. Under one guard, it
applies the change and promotes the parked reachability evidence the change made admissible. It then
derives the unreachable set and the broken links from the resulting member list and publishes the
value. The membership loop is one caller, its retention sweep and foreign cluster expiry included.
The gossip and reachability merges, a join admission, a `down` call, node death, a self-down, a
leave, forming a cluster and a foreign cluster sighting are the others. A gossip merge applies every
outcome, a superseded incarnation's Down included, inside the same update. So no value ever holds
two Up incarnations at one address or a member Up which the merged gossip declared Down. Only the
consequences of a death (closing the lane, failing asks, flushing synthesized signals) run outside.
The last value matters most: a self-down and a leave end the membership loop for good. Both publish
this node's own entry before that, Down after a self-down and Left after a leave, which a
loop-driven publication could never show. A self-down on a leaving node ends nothing, since it is
left to the leave, and a leave during which this node learned its own Down publishes Down instead.

Two things follow from publishing at the mutation rather than at the tick. A reachability
statement which arrives from a peer and cuts this node's component dates the member's
unreachability on arrival rather than at the next tick, so a deadline provider can fire up to one
heartbeat earlier. And the value is published only on an observable difference: a heartbeat whose
merge changes nothing publishes nothing, so versions count observable changes exactly.

The guarantee: every value a subscriber observes was this node's cluster state after some change,
derived under the same guard as the change. Versions increase strictly, one per observable change. A
value's members are what `cluster::members` answered at that version, since `members` reads the
current published value. Its unreachable set is derived from that member list. Separate calls may
straddle an update. The subscription holds the current value only: a subscriber which reads less
often than the state changes skips intermediate values, which a renderer deriving from the current
value never notices. A consumer which needs every version takes `cluster::changes` instead: one
whole value per version and one settled verdict per change of it, in publication order. They come
from a single bounded channel of `change_capacity` entries (see [Configuration](#configuration)).
Where the consumer fell behind it gets an explicit gap naming how many changes the channel
overwrote. The current value and verdict follow and supersede whatever the channel still held. A lag
is hence always announced and ends on the current value, and the order of publication is kept
throughout. The channel buffers for a subscriber that exists; a new one starts from the current
value and verdict. Both are fed by the same update: the watch first, then the channel under the
receptionist's lock. That lock keeps its own copy of the published state and never touches the
watch. So the stream never shows a version the watch has not, nor a verdict before the state it
judges. A consumer holds no lock of the endpoint: the subscription hands every state out as an
`Arc`. So a consumer may keep a state for as long as it likes, ask the receptionist with it in hand
and call `cluster::down` or `cluster::form`, which publish on the caller's thread. The value
deliberately omits the instant since which a member has been unreachable: that feeds the downing
provider's deadline, and a consumer deriving from the Up set has no use for it.

## Trust

TLS is mandatory for QUIC, but server-only TLS authenticates just the dialed side: any client able
to reach the port can complete a handshake. Production deployments hence use mutual TLS via
`QuicTransport::mutual_tls`. Every node presents one certificate as both its server and its client
identity, verified against the cluster's certificate authority. Revocation is not checked, so a
certificate stays trusted until it expires, which favors short-lived certificates. A stranger hence
cannot complete a connection and reaches neither the protocol nor the membership. Every node's
certificate must also be issued for the cluster's `server_name`, which every dialer verifies with
TLS; the address binding below comes on top of that. Issuing and renewing the certificates is
established automation, e.g. cert-manager on Kubernetes, whose `Certificate` requests both forms of
address binding below. SPIRE cannot issue either form. The SPIFFE X.509 SVID specification forbids a
URI SAN next to the `spiffe://` ID, which excludes the `tellus://` form, but it permits other SAN
types, IP addresses included. A SPIRE registration entry adds DNS names only, though, so an SVID
issued by SPIRE carries no IP address SAN either.

The TLS configuration uses rustls's process default `CryptoProvider` if the application has
installed one, otherwise ring's default provider. tellus never installs a process default itself.
QUIC needs TLS 1.3 with the `TLS13_AES_128_GCM_SHA256` cipher suite. An installed provider lacking
either makes `QuicTransport::mutual_tls` fail; it does not fall back to ring. `QuicTransport::dev`
chooses the provider of its client side the same way, while its server side always uses ring's
default provider.

An authenticated node is additionally bound to the address it advertises: where the transport
proves a peer identity, the admission requires the certificate to cover the advertised address, in
both directions, and drops a mismatch without an answer. A certificate covers an address in one of
two ways. If it carries a URI subject alternative name of the form `tellus://<ip:port>`, the
advertised address must equal one of these URIs exactly, and its IP address SANs are ignored. The
scheme is matched case-insensitively, and an IPv6 address is written in brackets, as in
`tellus://[fd00::7]:4000`. Without such a URI, the advertised IP must be among the certificate's
iPAddress SANs, which covers every port of that IP. URIs of other schemes, such as SPIFFE IDs, are
ignored. DNS names are not resolved and hence never matched against the advertised address.

The two forms differ in what an authenticated-but-lying node can claim. With a `tellus://` URI it
cannot claim another member's address and have the healthy node there downed. With IP SANs alone the
binding holds per IP rather than per address: the node can claim any port of an IP its certificate
names. That is safe only while every IP hosts at most one node, as with one pod per IP on
Kubernetes. Nodes sharing an IP need certificates with the URI form. cert-manager issues it via the
`uris` field of a `Certificate`, next to `ipAddresses` for the IP form. Its CSI driver, which issues
a certificate per pod, accepts IP address SANs only literally and substitutes no pod IP into either
form. So pods with changing IPs get their certificates from a step of the deployment's own, e.g. an
init container requesting one for the pod's IP. Only mutual TLS closes the gap, because without a
client certificate the accepting side sees no identity to check.

`QuicTransport::dev` mints its certificate with the bind IP and asks for no client certificate. In
development the check hence holds for the dialer only, and only where the bind IP is the advertised
one: a node bound to an unspecified address but advertising another fails it. Everything under that
transport is unverified. One boundary remains documented rather than closed: certificates are read
once at startup, so a renewal takes a process restart until hot rotation via quinn's server config
swap is added.

## Limitations

- **One endpoint per process, at one address.** An endpoint is never stopped or restarted, so a
  node which was downed or has left exits, and only a restarted process, with a fresh incarnation,
  rejoins. Every member must reach a node at the address it advertises, since a dialer refuses a
  reply handshake naming another address than the dialed one. The advertised address is an IP and
  a port, so it can be neither a hostname nor an address which some members see translated by
  NAT. A node coming back at a new address is a new node. Its old incarnation stays Up at the old
  address until failure detection and the downing provider down it.
- **Both directions must be dialable, and one capacity serves each peer.** A node sends everything
  toward a peer over the connection it dialed itself, so a pair in which only one side can dial the
  other looks like a broken link or a partition. All actors of a node share one `outbound_capacity`
  per peer. A burst toward one actor of a node can hence turn every other tell toward that node into
  a dead letter until the queue drains.
- **Head-of-line blocking is bounded rather than gone.** Recipients hashing onto the same stream
  still delay each other, and a pool of `max_streams_per_peer` streams cannot separate an unbounded
  number of recipients. About one recipient in `max_streams_per_peer` shares a stream with a given
  bulk transfer. With the default of 16, an ask toward such a recipient waited about 6 ms behind a
  transfer of 64 asks of 64 KiB on loopback, which set the p99 of all asks toward that node. 100
  streams lowered that p99 to about 2 ms in four of five runs, at 3 to 4.5% less bulk throughput.
- **A partition can split the cluster for a while, or for good.** Downing decides from gossiped
  membership and versioned reachability, not from an external arbiter. `KeepMajority` lets at most
  one side of a partition survive, provided the member lists agreed before it. Two sides whose lists
  disagreed can both count themselves the majority. Joins are held back while a member is outside
  the component, so neither side can grow into a majority by admitting new nodes. A partition into
  more than two sides downs every side when no side holds a strict majority, nor exactly half
  including the lowest address. Even when one side survives, both run until the minority's own
  deadline passes and it downs itself. In that window the majority may already have downed the
  minority's members and flushed synthesized signals for actors which still run. `DownAfterDeadline`
  splits the cluster by design. Downed members must restart to rejoin, and the split-brain problem
  itself is fundamental.
- **Gossip costs a frame per member and heartbeat interval.** Every node sends one frame to every
  member every heartbeat interval, O(n^2) frames per interval across the cluster. A frame carries
  the full member list only after a change, after a reconnect and on every 10th tick, so an idle
  cluster copies its O(n^3) entries once per 10 intervals rather than every interval. On an idle
  cluster on loopback (`just bench-gossip <size>`, default intervals, frame payload without framing
  or transport overhead), gossip took 320 bytes/s across 5 nodes and 1,333 bytes/s across 8 nodes.
  When every frame carried the full list, it took 2,660 and 11,815 bytes/s. An empty frame still
  pays the per-frame framing and transport overhead. That is fine for the cluster sizes this
  targets, not for hundreds of nodes.
- **A broken link is left to an operator.** When two members cannot reach each other directly but
  both stay inside the component, no provider downs either. Between exactly those two, frames are
  queued while the lane keeps dialing, and messages become dead letters once `outbound_capacity`
  is full. Asks between them resolve only by their timeout, and actor-origin requests not at all.
  Watches between them fire neither a real nor a synthesized signal. The link lasts until it heals
  or an operator downs one end with `cluster::down`. It is visible: each end warns
  `member directly unreachable` every minute and names `cluster::down` as the remedy. Once the
  statement has been relayed, every member of the component lists the link in
  `ClusterState::broken_links`. Why not down one end automatically? That would let one end of a
  working cluster manufacture the other's tombstone.
- **A leave is acknowledged by the peer's delivery path, not by its actors.** The departure is
  gossiped as Left, however it reaches a member. A peer answers the leaver's `Drained` marker with a
  `DrainAck` once every data stream has ended and its frames were dispatched to a mailbox or a
  logged dead letter. No actor need have handled them. A `DrainAck` does not count once the lane has
  handled a lost connection after the drain began, even one which broke before. A peer which does
  not acknowledge within the leaver's `leave_timeout` appears in the `Departure` as unacknowledged
  or timed out, or as departed if it is Left once the last lane has ended. A peer which learns the
  departure before the leaver's connection exists, e.g. right after the cluster converged, waits for
  that connection up to its own `leave_timeout`. When the leaver never reaches it, its death and its
  watchers' synthesized signals come that much later. A peer the leaver cannot reach still learns
  the departure through relayed gossip or, with no live path at all, through failure detection and
  downing. A peer defers the leaver's death for at most its own `leave_timeout`. Whatever is still
  unread then, e.g. behind a stalled stream, is lost, and its watchers get synthesized signals
  instead of real ones. A departure which ends without a report fails safe: this node is downed and
  severed first, and every caller gets `LeaveError::Incomplete`. Whether the peers received what was
  queued for them is then unknown.
- **Bootstrap decides from what discovery shows.** Under `Majority`, two nodes form separate
  clusters only when their views have different lowest addresses, e.g. when discovery shows each of
  them a different subset of the deployment. Take a deployment of N nodes whose discovery resolves
  no other address. With `min_nodes > N/2`, every two settled views share an address. That rules out
  disjoint views, but not overlapping ones whose lowest addresses differ. A view missing an address
  throughout the settle window is what the majority is computed against. Formation fails closed,
  which costs liveness: while the lowest address of the universe does not answer, nothing forms. A
  discovery which keeps resolving nodes that are gone hence never lets a cold start finish.
  `MajorityWithFallback` is the opt-in which restores that liveness at the price of uniqueness: a
  lowest address which is unreachable rather than gone can form a second cluster. One which is a
  member of a cluster already is passed over too while it is unavailable for `after`, so the others
  form a second cluster beside it.
- **Two clusters never merge.** The foreign cluster probe lists the other cluster in
  `ClusterState::foreign_clusters` on both sides, and each side logs it at error level every 5
  min. Recovering is an operator's task: stop every node of the younger cluster, the one with the
  greater ID, since cluster IDs order by formation time, then start them again. A node restarted
  while others of the younger cluster still run can join that cluster again, since bootstrap joins
  through whichever resolved address admits it first.
- **An ambiguous join postpones formation, within a bound.** A join attempt which fails after it
  started to send its `Join` handshake, or panics once its connection is established, short of a
  definitive answer and before the member snapshot has arrived, leaves an ambiguity: the seed may
  have admitted this node. The endpoint refuses to form until that address answers `NoCluster` or
  `Joining`, leaves a settled discovery view or `ambiguous_join_bound` has passed since the first
  ambiguous attempt at that address. Joins continue through any seed meanwhile. Past the bound this
  node can form although the seed's cluster still counts it as a member, until that cluster's
  failure detection and downing remove it. Pinning on the ambiguity instead would hold bootstrap
  back behind any slow seed, which costs more than the ambiguity does.
- **Fences are bounded.** Detailed Left and Down entries are remembered for `down_retention`. After
  that, the greatest incarnation per address remains as a watermark with its state, which refuses
  zombie processes while admitting a newer restart. Watermarks ride connection setup rather than the
  heartbeat. `down_watermarks` caps them softly, since a watermark learned within the retention is
  kept, and twice `down_watermarks` is the hard ceiling. An address evicted from a long-churning
  cluster falls back to the behavior before watermarks: a zombie's `Join` handshake is admitted
  again. `down_watermarks` must not be larger on any node than on the nodes joining it, so in
  practice it is the same on every node.
- **The identity binding matches `tellus://` URI SANs and IP address SANs only.** A deployment
  whose certificates carry nothing but DNS names, the `server_name` among them, must issue them
  with the advertised addresses added. SPIRE cannot issue either form, see Trust.
- **A refusal costs one attempt per backoff.** An address no Up member advertises is refused when it
  answered without speaking this protocol, shares no version with it, failed the identity or address
  check, belongs to another cluster, uses another codec or sent a frame beyond `max_frame_size`. A
  refused address is not dialed again until the refusal expires, after 10 s doubling up to 10 min
  with every further refusal. A refusal expired for 10 min is forgotten, so the next one starts at
  10 s again. A member's address is never refused but retried, logging each failure. A tellus node
  coming up at a refused address is reachable at once when it dials this node, joins it or is
  gossiped as Up. Otherwise it is reachable from here once the refusal expires.
- **Registrations are replicated whole.** Every change of a node's registrations sends its full set
  to every Up peer as one snapshot; there are no deltas. A node with many registrations which change
  often hence pays for the whole set on every change. 2^20 registrations and 64 MiB per node are
  safety caps, not a sizing target. `cluster::register` enforces them with `TooMany` and `TooLarge`,
  and every receiver enforces them again while reassembling a snapshot, so a peer cannot make this
  node buffer more. The bytes are counted as if every registration carried its key, which bounds the
  snapshot however it is grouped. A single registration is bounded by the frame size. The cap of
  2^16 members, plus twice `down_watermarks` fences, applies to join snapshots only.
- **A shape is known to the application alone.** tellus carries a schema version with every
  payload and hands the peer's application version to every `encode`, but which shape a peer
  understands, how an old one is upcast and how a new one is encoded for an old peer is the
  application's `Schema` implementation. A shape changed without a version bump is caught by
  nothing under postcard and only in part under CBOR, see Rolling upgrades. A tellus 0.5 node does
  not speak this protocol version at all. A message told toward a fresh incarnation before its
  handshake has completed is encoded with `None` as the peer's version, hence in the oldest shape
  the application still encodes, and the receiver's upcast delivers it without a trace of what that
  shape lacks. The window is the handshake of the first connection. A lane toward a new member
  usually opens through gossip before an application holds a reference at that address, but a
  reference carried in a message from a third node can arrive earlier.
- **Postcard has no limit on nesting, and CBOR decodes at most 256 levels.** Under postcard, a node
  can encode and send a message which nests deeper than the receiving node can decode. Decoding it
  overflows the stack of the thread running the stream reader. That aborts the receiving node's
  process, and no dead letter is logged. In a release build, a value of
  `enum Tree { Leaf, Node(Box<Tree>) }` nested 30,000 levels deep arrived and one nested 40,000
  levels deep aborted the node. Both nodes ran on macOS on arm64, the stream reader on a Tokio
  worker thread with its default stack of 2 MiB. Under CBOR, a `Tree` arrives with up to 255 nodes,
  since its leaf takes a level too. A deeper message still encodes, so the sender sends it, and the
  receiving node logs it as a dead letter. Input taken from outside, such as a JSON document a
  client sent, should therefore have its depth limited before it goes into a message.
- **A publish costs one frame per node and data stream, not one per node.** A node's subscribers
  spread over the streams of the lane toward it like any recipients, so a topic with many
  subscribers on one node costs up to `max_streams_per_peer` frames toward it. The receiving node
  decodes the payload once per subscriber. A per-node mediator would send one frame, at the price of
  a hop and a second queue between publisher and subscriber; it is not part of this version.
