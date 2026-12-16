//! A node of the cluster demo: a tellus remoting endpoint which bootstraps via DNS or Kubernetes
//! seed discovery and registers a worker under a well known key. It serves an HTTP API answering
//! what it sees of the cluster and whether it can still message every other member.
//!
//! Configured by `config/default.yaml` plus one of the `config/dns.yaml` and `config/k8s.yaml`
//! overlays, which is what chooses the discovery. The per-node `CFG__` environment overrides
//! [configured](https://github.com/hseeberger/configured) layers on top, see `Config`. A node
//! downed by the cluster exits, e.g. on the minority side of a partition, which downs itself. The
//! orchestrator's restart then mints the fresh incarnation which alone can rejoin.
//!
//! The binary holds two applications, chosen by the major of `endpoint.app_version`: the legacy
//! one (major 1) answers a probe in the old shape of the pong, the current one (major 2) in the
//! new shape, encoded as the old one for a legacy peer. A rolling upgrade restarts the nodes one
//! at a time with the other version, which is what the chaos agent does.

use anyhow::{Context, anyhow};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::get,
};
use configured::{Configured, LoadOptions};
use error_ext::StdErrorExt;
use opentelemetry::trace::Status;
use opentelemetry_semantic_conventions::attribute;
use serde::{Deserialize, Serialize};
use std::{
    any::type_name_of_val,
    collections::{BTreeMap, BTreeSet},
    error::Error,
    future,
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tellus::{
    Actor, ActorContext, ActorSystem, Control, Incoming, ReplyTo, SchemaVersion, Unstashed,
    Untimed,
    cluster::{
        self, AppVersion, BootstrapConfig, Change, ClusterState, EndpointConfig, Key, Manifest,
        Member, MemberState, Peer, Schema, SeedDiscovery, Transition, UnsupportedSchemaVersion,
        codec::{Codec, CodecError},
        pubsub::{self, Topic},
        receptionist::{self, ReceptionistError},
        transport::{ConnectedControl, QuicConnection, QuicTransport, Transport, TransportError},
    },
};
use tellus_bootstrap_dns::{DnsSeeds, Query};
use tellus_bootstrap_k8s::{K8sSeeds, Pods};
use tellus_cluster_demo::{
    ClusterView, NodeEvent, Phase, Probe, ProbeOutcome, ProbeReport,
    telemetry::{self, Telemetry},
};
use tellus_cluster_inspect::{
    InspectConfig,
    events::{self, EventLog, now_millis},
};
use thiserror::Error;
use tokio::{
    join,
    net::TcpListener,
    signal::unix::{Signal, SignalKind, signal},
    sync::watch,
    task::JoinSet,
    time::{sleep, timeout},
};
use tracing::{Instrument, Span, debug, error, field::Empty, info, instrument, warn};
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// The latest event's sequence number and arrival per publisher, shared by the listener writing
/// it and the HTTP API reading it.
type Heard = Arc<Mutex<BTreeMap<SocketAddr, (u64, Instant)>>>;

const HTTP_PORT: u16 = 8080;
const WORKER_KEY: &str = "worker";
const EVENT_TOPIC: &str = "events";
const PUBLISH_INTERVAL: Duration = Duration::from_secs(1);
const EVENT_FRESHNESS: Duration = Duration::from_secs(3);
const EVENTS_KEPT: NonZeroUsize = NonZeroUsize::new(1024).unwrap();
// Must exceed the time a load balancer takes to drop a node that fails its health check.
const UNHEALTHY_LINGER: Duration = Duration::from_secs(5);
const LEAVE_TIMEOUT: Duration = Duration::from_secs(10);
const ASK_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let Config {
        node_name,
        seeds,
        bootstrap,
        endpoint,
        otel,
    } = Config::load(LoadOptions::default()).context("load configuration")?;
    let _telemetry = Telemetry::init(
        "tellus-node",
        &node_name,
        otel.as_ref().map(|otel| otel.endpoint.as_str()),
    )
    .context("initialize telemetry")?;
    let mut shutdown = ShutdownSignals::new()?;
    let app_version = endpoint
        .app_version
        .clone()
        .context("endpoint.app_version is not configured")?;
    let generation = generation(&app_version)?;
    let addr = endpoint.advertised_addr;
    start_endpoint(endpoint)?;

    let inspect = tellus_cluster_inspect::router(InspectConfig::default(), future::pending())
        .context("inspect router")?;
    let state = Arc::new(NodeState::new(node_name, addr, app_version.clone()));
    tokio::spawn(log_changes());
    info!(name = %state.name, %addr, %app_version, "endpoint started, bootstrapping");

    let heard = state.heard.clone();
    match generation {
        Generation::Legacy => {
            let worker = LegacyWorker { addr, heard };
            run::<LegacyJob, _>(seeds, bootstrap, state, inspect, worker, &mut shutdown).await
        }

        Generation::Current => {
            let worker = Worker {
                addr,
                heard,
                app_version,
            };
            run::<Job, _>(seeds, bootstrap, state, inspect, worker, &mut shutdown).await
        }
    }
}

/// This node's configuration: `config/default.yaml` for everything the five nodes share, one of
/// the `config/dns.yaml` and `config/k8s.yaml` overlays for `seeds`, the `CFG__NODE_NAME` and
/// `CFG__ENDPOINT__ADVERTISED_ADDR` environment overrides for what differs per node, and
/// `CFG__ENDPOINT__APP_VERSION` for the application a rolling upgrade moves the node to, and
/// `CFG__OTEL__ENDPOINT` for where to export spans and metrics, without which neither is exported.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    node_name: String,
    seeds: Seeds,
    bootstrap: BootstrapConfig,
    endpoint: EndpointConfig,
    otel: Option<Otel>,
}

/// Where to export spans and metrics: the URL of an OTLP endpoint over gRPC.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Otel {
    endpoint: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Seeds {
    Dns(Query),
    K8s(Pods),
}

/// Which application the node runs, by the major of its application version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Generation {
    Legacy,
    Current,
}

/// What the HTTP API needs beyond the process-wide remoting endpoint.
struct NodeState {
    name: String,
    addr: SocketAddr,
    app_version: AppVersion,
    started_at: u64,
    phase: watch::Sender<Phase>,
    heard: Heard,
    events: Arc<EventLog<NodeEvent>>,
}

impl NodeState {
    fn new(name: String, addr: SocketAddr, app_version: AppVersion) -> Self {
        let started_at = now_millis();
        Self {
            name,
            addr,
            app_version,
            started_at,
            phase: watch::Sender::new(Phase::Bootstrapping),
            heard: Heard::default(),
            events: Arc::new(EventLog::new(started_at, EVENTS_KEPT)),
        }
    }

    fn phase(&self) -> Phase {
        *self.phase.borrow()
    }

    fn set_phase(&self, phase: Phase) {
        self.phase.send_replace(phase);
    }

    fn publishers(&self) -> BTreeSet<SocketAddr> {
        let now = Instant::now();
        self.heard
            .lock()
            .expect("not poisoned")
            .iter()
            .filter(|(_, (_, at))| now.duration_since(*at) < EVENT_FRESHNESS)
            .map(|(addr, _)| *addr)
            .collect()
    }
}

enum Bootstrap {
    Member,
    Shutdown,
}

/// SIGTERM and SIGINT, listened to from the start, so a signal arriving between two waits for it
/// is not lost.
struct ShutdownSignals {
    terminate: Signal,
    interrupt: Signal,
}

impl ShutdownSignals {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            terminate: signal(SignalKind::terminate()).context("SIGTERM handler")?,
            interrupt: signal(SignalKind::interrupt()).context("SIGINT handler")?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => (),
            _ = self.interrupt.recv() => (),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReceptionistCounts {
    workers: usize,
    subscribers: usize,
}

/// The job of one application: what a probe asks a worker and what its answer says, the answering
/// node's Up count and its application version, `None` when the pong carries none.
trait Probing
where
    Self: Manifest + Send + 'static,
{
    type Pong: Schema + Send + 'static;

    fn ping(reply_to: ReplyTo<Self::Pong>) -> Self;

    fn stop() -> Self;

    fn outcome(pong: Self::Pong) -> (usize, Option<String>);
}

/// The actor every node registers: it answers a ping, so probing proves messaging works, not
/// only that the member lists agree.
struct Worker {
    addr: SocketAddr,
    heard: Heard,
    app_version: AppVersion,
}

impl Actor for Worker {
    type Message = Job;
    type State = ();
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, context: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        subscribe_listener(context, &self.heard);
        Ok(())
    }

    fn receive(
        &self,
        _: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        let Incoming::Message(job) = incoming else {
            unreachable!("worker only receives Job")
        };

        match job {
            Job::Ping { reply_to } => {
                reply_to.reply(Pong {
                    addr: self.addr,
                    up_members: up_addrs().len(),
                    app_version: Some(self.app_version.to_string()),
                });
                Ok(Control::Continue(state))
            }

            Job::Stop => Ok(Control::Stop),
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Job {
    Ping { reply_to: ReplyTo<Pong> },
    Stop,
}

impl Schema for Job {}

impl Manifest for Job {
    const MANIFEST: &'static str = "job";
}

impl Probing for Job {
    type Pong = Pong;

    fn ping(reply_to: ReplyTo<Pong>) -> Self {
        Job::Ping { reply_to }
    }

    fn stop() -> Self {
        Job::Stop
    }

    fn outcome(pong: Pong) -> (usize, Option<String>) {
        (pong.up_members, pong.app_version)
    }
}

/// The current pong, version 1: version 0, which the legacy application still answers with, had
/// no application version. Encoded as version 0 for a peer below application version 2, decoded
/// from version 0 without an application version.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Pong {
    addr: SocketAddr,
    up_members: usize,
    app_version: Option<String>,
}

impl Schema for Pong {
    const VERSION: SchemaVersion = SchemaVersion::new(1);

    fn encode(&self, codec: Codec, peer: &Peer) -> Result<(SchemaVersion, Vec<u8>), CodecError> {
        if peer.app_version().is_none_or(|version| version.major < 2) {
            let view = PongV0 {
                addr: self.addr,
                up_members: self.up_members,
            };
            return Ok((SchemaVersion::new(0), codec.encode(&view)?));
        }
        Ok((Self::VERSION, codec.encode(self)?))
    }

    fn decode(
        codec: Codec,
        schema_version: SchemaVersion,
        payload: &[u8],
    ) -> Result<Self, CodecError> {
        if schema_version == SchemaVersion::new(0) {
            let PongV0 { addr, up_members } = codec.decode(payload)?;
            return Ok(Pong {
                addr,
                up_members,
                app_version: None,
            });
        }
        if schema_version == Self::VERSION {
            return codec.decode(payload);
        }
        Err(CodecError::make_decoding(UnsupportedSchemaVersion::new::<
            Self,
        >(schema_version)))
    }
}

/// Version 0 of the pong, as encoded for and decoded from the legacy application.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PongV0 {
    addr: SocketAddr,
    up_members: usize,
}

/// The legacy application's worker: it answers in the old shape of the pong, which the current
/// application knows as version 0.
struct LegacyWorker {
    addr: SocketAddr,
    heard: Heard,
}

impl Actor for LegacyWorker {
    type Message = LegacyJob;
    type State = ();
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, context: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        subscribe_listener(context, &self.heard);
        Ok(())
    }

    fn receive(
        &self,
        _: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        let Incoming::Message(job) = incoming else {
            unreachable!("worker only receives LegacyJob")
        };

        match job {
            LegacyJob::Ping { reply_to } => {
                reply_to.reply(LegacyPong {
                    addr: self.addr,
                    up_members: up_addrs().len(),
                });
                Ok(Control::Continue(state))
            }

            LegacyJob::Stop => Ok(Control::Stop),
        }
    }
}

/// The legacy application's job, under the same manifest as [Job]: its one shape is version 0 of
/// the current one.
#[derive(Serialize, Deserialize)]
enum LegacyJob {
    Ping { reply_to: ReplyTo<LegacyPong> },
    Stop,
}

impl Schema for LegacyJob {}

impl Manifest for LegacyJob {
    const MANIFEST: &'static str = "job";
}

impl Probing for LegacyJob {
    type Pong = LegacyPong;

    fn ping(reply_to: ReplyTo<LegacyPong>) -> Self {
        LegacyJob::Ping { reply_to }
    }

    fn stop() -> Self {
        LegacyJob::Stop
    }

    fn outcome(pong: LegacyPong) -> (usize, Option<String>) {
        (pong.up_members, None)
    }
}

/// The legacy application's pong, version 0 of [Pong].
#[derive(Debug, Serialize, Deserialize)]
struct LegacyPong {
    addr: SocketAddr,
    up_members: usize,
}

impl Schema for LegacyPong {}

/// The worker's child, subscribed to the event topic: it records the latest event of every
/// publisher, so a node's view shows whom pub-sub currently reaches it from.
struct Listener {
    heard: Heard,
}

impl Actor for Listener {
    type Message = Event;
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
        state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        if let Incoming::Message(event) = incoming {
            self.heard
                .lock()
                .expect("not poisoned")
                .insert(event.from, (event.seq, Instant::now()));
        }
        Ok(Control::Continue(state))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Event {
    from: SocketAddr,
    seq: u64,
}

impl Schema for Event {}

impl Manifest for Event {
    const MANIFEST: &'static str = "event";
}

/// A [QuicTransport] whose connect gives up after `CONNECT_TIMEOUT`.
struct BoundedConnect(QuicTransport);

impl Transport for BoundedConnect {
    type Connection = QuicConnection;

    fn data_streams(&self) -> Option<NonZeroUsize> {
        self.0.data_streams()
    }

    async fn connect(
        &self,
        addr: SocketAddr,
        max_frame_size: usize,
    ) -> Result<ConnectedControl<QuicConnection>, TransportError> {
        match timeout(CONNECT_TIMEOUT, self.0.connect(addr, max_frame_size)).await {
            Ok(connected) => connected,
            Err(_) => Err(TransportError::other(anyhow!("connect timeout"))),
        }
    }

    async fn accept(&self, max_frame_size: usize) -> Result<QuicConnection, TransportError> {
        self.0.accept(max_frame_size).await
    }
}

#[derive(Debug, Error)]
#[error("no worker replicated from {0}")]
struct NoWorker(SocketAddr);

fn generation(app_version: &AppVersion) -> anyhow::Result<Generation> {
    match app_version.major {
        1 => Ok(Generation::Legacy),
        2 => Ok(Generation::Current),
        major => Err(anyhow!(
            "endpoint.app_version {app_version} has major {major}, this demo runs 1 and 2 only"
        )),
    }
}

/// The dev transport, which does not verify certificates: this cluster runs on a private network,
/// a production one would use [QuicTransport::mutual_tls].
///
/// Must bind the advertised address, not the unspecified one: the dev certificate carries the bind
/// address's IP, which the dialer's identity check requires to match the advertised address.
fn start_endpoint(config: EndpointConfig) -> anyhow::Result<()> {
    let transport = QuicTransport::dev(config.advertised_addr).context("dev QUIC transport")?;
    let transport = BoundedConnect(transport);

    cluster::start_endpoint(config, transport).context("remoting endpoint")
}

async fn log_changes() {
    let mut changes = cluster::changes().expect("remoting endpoint started");
    let mut previous = None::<ClusterState>;
    loop {
        match changes.next().await {
            Change::State(current) => {
                let version = current.version();
                if let Some(previous) = &previous {
                    for transition in current.diff(previous) {
                        let member = transition.member();
                        let what = match transition {
                            Transition::Up(_) | Transition::Left(_) | Transition::Down(_) => {
                                "member changed"
                            }
                            Transition::Forgotten(_) => "member forgotten",
                            Transition::Unreachable(_) => "member unreachable",
                            Transition::Reachable(_) => "member reachable again",
                        };
                        info!(
                            version,
                            addr = %member.addr(),
                            incarnation = %member.incarnation(),
                            state = %member.state(),
                            what
                        );
                    }
                }
                previous = Some(current);
            }

            Change::Settled(settlement) => debug!(
                version = settlement.version(),
                settled = settlement.settled(),
                "receptionist verdict"
            ),

            Change::Gap { dropped } => warn!(dropped, "fell behind the cluster state"),
        }
    }
}

/// Everything after the endpoint has started, for the application the node runs: the HTTP API,
/// bootstrap, the worker's registration and the node's end, downed or leaving.
async fn run<J, A>(
    seeds: Seeds,
    bootstrap: BootstrapConfig,
    state: Arc<NodeState>,
    inspect: Router,
    worker: A,
    shutdown: &mut ShutdownSignals,
) -> anyhow::Result<()>
where
    J: Probing,
    A: Actor<Message = J> + Send + 'static,
    A::State: Send + 'static,
{
    tokio::spawn(serve_http::<J>(state.clone(), inspect));
    tokio::spawn(record_events::<J>(state.clone()));

    let bootstrap = match seeds {
        Seeds::Dns(query) => {
            let seeds = DnsSeeds::new(query).context("DNS seed discovery")?;
            bootstrap_or_shutdown(seeds, bootstrap, shutdown).await?
        }

        Seeds::K8s(pods) => {
            let seeds = K8sSeeds::new(pods)
                .await
                .context("Kubernetes seed discovery")?;
            bootstrap_or_shutdown(seeds, bootstrap, shutdown).await?
        }
    };
    if matches!(bootstrap, Bootstrap::Shutdown) {
        info!("shutdown requested before having joined");
        return Ok(());
    }

    let system = ActorSystem::new(worker);
    cluster::register(&Key::new(WORKER_KEY), system.root()).context("registering the worker")?;
    state.set_phase(Phase::Member);
    info!(name = %state.name, "member of the cluster");
    let publishing = tokio::spawn(publish_events(state.addr));

    tokio::select! {
        () = await_downed() => {
            state.set_phase(Phase::Downed);
            error!("downed by the cluster, exiting so a restart rejoins");
            sleep(UNHEALTHY_LINGER).await;
            Err(anyhow!("downed by the cluster"))
        }

        () = shutdown.recv() => {
            state.set_phase(Phase::Leaving);
            info!("shutdown requested, leaving the cluster");
            publishing.abort();
            system.root().tell(J::stop());
            let (departure, ()) = join!(
                timeout(LEAVE_TIMEOUT, cluster::leave_on_terminated(system)),
                sleep(UNHEALTHY_LINGER)
            );
            let departure = departure
                .context("the departure was not announced within the timeout")?
                .context("leaving the cluster")?;
            if departure.is_acknowledged() {
                info!(acknowledged = ?departure.acknowledged(), "left the cluster");
            } else {
                warn!(
                    acknowledged = ?departure.acknowledged(),
                    unacknowledged = ?departure.unacknowledged(),
                    timed_out = ?departure.timed_out(),
                    departed = ?departure.departed(),
                    "left the cluster, not every peer acknowledged the departure"
                );
            }
            Ok(())
        }
    }
}

async fn serve_http<J>(state: Arc<NodeState>, inspect: Router)
where
    J: Probing,
{
    let traced = telemetry::traced(
        Router::new()
            .route("/cluster", get(cluster::<J>))
            .route("/probe", get(probe::<J>)),
    );
    let router = Router::new()
        .route("/health", get(health))
        .route("/events", get(events))
        .merge(traced)
        .with_state(state)
        .nest("/inspect", inspect);

    let addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, HTTP_PORT));
    match TcpListener::bind(addr).await {
        Ok(listener) => {
            if let Err(error) = axum::serve(listener, router).await {
                error!(error = error.as_chain(), "HTTP API stopped");
            }
        }

        Err(error) => error!(error = error.as_chain(), %addr, "cannot bind the HTTP API"),
    }
}

/// The load balancer's health check: a node downed by the cluster or leaving it is taken out of
/// rotation before its process exits.
async fn health(State(state): State<Arc<NodeState>>) -> StatusCode {
    if matches!(state.phase(), Phase::Downed | Phase::Leaving) {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    }
}

async fn cluster<J>(State(state): State<Arc<NodeState>>) -> Json<ClusterView>
where
    J: Probing,
{
    let ReceptionistCounts {
        workers,
        subscribers,
    } = receptionist_counts::<J>();

    // The verdict first, then the state, so the verdict is never newer than the state.
    let settlement = receptionist::settlement().expect("remoting endpoint started");
    let cluster_state = cluster::cluster_state()
        .expect("remoting endpoint started")
        .current();
    Json(ClusterView {
        name: state.name.clone(),
        phase: state.phase(),
        app_version: state.app_version.to_string(),
        state: Arc::unwrap_or_clone(cluster_state),
        settlement,
        workers,
        subscribers,
        publishers: state.publishers(),
    })
}

fn receptionist_counts<J>() -> ReceptionistCounts
where
    J: Probing,
{
    let workers = receptionist::lookup(&Key::<J>::new(WORKER_KEY))
        .map(|workers| workers.len())
        .unwrap_or_else(|error| {
            match error {
                error @ ReceptionistError::NoLongerMember => {
                    debug!(error = error.as_chain(), "cannot resolve the workers");
                }
                error => error!(error = error.as_chain(), "cannot resolve the workers"),
            }
            0
        });
    let subscribers = receptionist::lookup(Topic::<Event>::new(EVENT_TOPIC).key())
        .map(|subscribers| subscribers.len())
        .unwrap_or_else(|error| {
            match error {
                error @ ReceptionistError::NoLongerMember => {
                    debug!(error = error.as_chain(), "cannot resolve the subscribers");
                }
                error => error!(error = error.as_chain(), "cannot resolve the subscribers"),
            }
            0
        });

    ReceptionistCounts {
        workers,
        subscribers,
    }
}

async fn probe<J>(State(state): State<Arc<NodeState>>) -> Json<ProbeReport>
where
    J: Probing,
{
    let mut tasks = JoinSet::new();
    for addr in up_addrs().into_iter().filter(|addr| *addr != state.addr) {
        tasks.spawn(
            async move {
                let outcome = probe_member::<J>(addr).await;
                Probe { addr, outcome }
            }
            .in_current_span(),
        );
    }

    let mut probes = tasks.join_all().await;
    probes.sort_by_key(|probe| probe.addr);

    Json(ProbeReport {
        name: state.name.clone(),
        probes,
    })
}

/// The worker is resolved from the directory on every probe rather than cached, so a member whose
/// registrations never replicated here is reported as failed; the ask is what crosses the wire.
#[instrument(
    name = "probe member",
    skip_all,
    fields(
        { attribute::SERVER_ADDRESS } = %addr.ip(),
        { attribute::SERVER_PORT } = i64::from(addr.port()),
        { attribute::ERROR_TYPE } = Empty,
    ),
)]
async fn probe_member<J>(addr: SocketAddr) -> ProbeOutcome
where
    J: Probing,
{
    let start = Instant::now();

    let worker = match receptionist::lookup_at(&Key::<J>::new(WORKER_KEY), addr) {
        Ok(workers) => match workers.into_iter().next() {
            Some(worker) => worker,
            None => return traced_failure(NoWorker(addr)),
        },

        Err(error) => return traced_failure(error),
    };

    match worker.ask(ASK_TIMEOUT, J::ping).await {
        Ok(pong) => {
            let (up_members, app_version) = J::outcome(pong);
            ProbeOutcome::Success {
                millis: start.elapsed().as_millis(),
                up_members,
                app_version,
            }
        }

        Err(error) => traced_failure(error),
    }
}

fn traced_failure<E>(error: E) -> ProbeOutcome
where
    E: Error,
{
    let span = Span::current();
    span.record(attribute::ERROR_TYPE, type_name_of_val(&error));
    let error = error.as_chain();
    span.set_status(Status::error(error.clone()));
    ProbeOutcome::Failure(error)
}

async fn events(State(state): State<Arc<NodeState>>, headers: HeaderMap) -> impl IntoResponse {
    let replay = state.events.replay(events::last_event_id(&headers));
    let hello = NodeEvent::Hello {
        name: state.name.clone(),
        addr: state.addr,
        app_version: state.app_version.to_string(),
        started_at: state.started_at,
        resumed: replay.resumed,
    };
    let anchor = replay.anchor;

    events::sse(
        &state.events,
        replay.into_items(state.started_at),
        anchor,
        hello,
        future::pending(),
    )
}

async fn bootstrap_or_shutdown<D>(
    seeds: D,
    config: BootstrapConfig,
    shutdown: &mut ShutdownSignals,
) -> anyhow::Result<Bootstrap>
where
    D: SeedDiscovery,
{
    tokio::select! {
        result = cluster::bootstrap(seeds, config) => {
            result.context("bootstrapping the cluster")?;
            Ok(Bootstrap::Member)
        }

        () = shutdown.recv() => Ok(Bootstrap::Shutdown),
    }
}

/// Spawns the worker's listener and subscribes it to the event topic.
fn subscribe_listener<M>(context: &ActorContext<M>, heard: &Heard)
where
    M: Send + 'static,
{
    let listener = context.spawn(Listener {
        heard: heard.clone(),
    });
    pubsub::subscribe(&Topic::new(EVENT_TOPIC), &listener).expect("remoting endpoint started");
}

/// Publishes one event per interval to the topic every node's listener subscribes to, so a quiet
/// window shows fan-out reaching every member.
async fn publish_events(addr: SocketAddr) {
    let topic = Topic::new(EVENT_TOPIC);
    let mut seq = 0;
    loop {
        sleep(PUBLISH_INTERVAL).await;
        seq += 1;
        match pubsub::publish(&topic, Event { from: addr, seq }) {
            Ok(told) => debug!(seq, told, "published an event"),
            Err(error @ ReceptionistError::NoLongerMember) => {
                debug!(error = error.as_chain(), "cannot publish an event");
            }
            Err(error) => error!(error = error.as_chain(), "cannot publish an event"),
        }
    }
}

async fn record_events<J>(state: Arc<NodeState>)
where
    J: Probing,
{
    let mut phase_rx = state.phase.subscribe();
    let mut workers =
        receptionist::subscribe(&Key::<J>::new(WORKER_KEY)).expect("remoting endpoint started");
    let mut subscribers = receptionist::subscribe(Topic::<Event>::new(EVENT_TOPIC).key())
        .expect("remoting endpoint started");

    state.events.push(NodeEvent::Phase {
        phase: *phase_rx.borrow_and_update(),
    });
    let mut counts = receptionist_counts::<J>();
    record_counts(&state, counts);

    loop {
        tokio::select! {
            changed = phase_rx.changed() => {
                if changed.is_err() {
                    return;
                }
                state.events.push(NodeEvent::Phase {
                    phase: *phase_rx.borrow_and_update(),
                });
            }

            () = workers.changed() => {
                match workers.current() {
                    Ok(_) => {}
                    Err(error @ ReceptionistError::NoLongerMember) => {
                        debug!(error = error.as_chain(), "cannot resolve the workers");
                    }
                    Err(error) => error!(error = error.as_chain(), "cannot resolve the workers"),
                }
            }

            () = subscribers.changed() => {
                match subscribers.current() {
                    Ok(_) => {}
                    Err(error @ ReceptionistError::NoLongerMember) => {
                        debug!(error = error.as_chain(), "cannot resolve the subscribers");
                    }
                    Err(error) => error!(error = error.as_chain(), "cannot resolve the subscribers"),
                }
            }
        }
        let current = receptionist_counts::<J>();
        if current != counts {
            counts = current;
            record_counts(&state, counts);
        }
    }
}

fn record_counts(state: &NodeState, counts: ReceptionistCounts) {
    state.events.push(NodeEvent::Receptionist {
        workers: counts.workers,
        subscribers: counts.subscribers,
    });
}

/// By incarnation: a predecessor's Down entry at the same address does not count.
async fn await_downed() {
    let mut changes = cluster::changes().expect("remoting endpoint started");
    loop {
        if let Change::State(state) = changes.next().await
            && state
                .this_member()
                .is_none_or(|member| member.state() == MemberState::Down)
        {
            return;
        }
    }
}

fn up_addrs() -> BTreeSet<SocketAddr> {
    members()
        .into_iter()
        .filter(|member| member.state() == MemberState::Up)
        .map(|member| member.addr())
        .collect()
}

fn members() -> Vec<Member> {
    cluster::members().expect("remoting endpoint started")
}

#[cfg(test)]
mod tests {
    use crate::{
        Config, Generation, Heard, Job, LegacyJob, LegacyPong, Listener, NodeState, Pong, PongV0,
        Seeds, ShutdownSignals, generation, probe,
    };
    use axum::{Router, body::Body, http::Request, routing::get};
    use configured::{Configured, LoadOptions};
    use metrics_opentelemetry::{OpenTelemetryMetrics, OpenTelemetryRecorder, metrics};
    use opentelemetry::{
        Value,
        metrics::MeterProvider,
        trace::{Status, TracerProvider},
    };
    use opentelemetry_sdk::{
        metrics::{
            InMemoryMetricExporter, SdkMeterProvider,
            data::{ResourceMetrics, ScopeMetrics},
        },
        trace::{InMemorySpanExporter, SdkTracerProvider},
    };
    use opentelemetry_semantic_conventions::attribute;
    use std::{
        assert_matches, env,
        net::{Ipv4Addr, SocketAddr},
        num::NonZeroU16,
        process::{self, Command},
        sync::Arc,
        time::Duration,
    };
    use tellus::{
        ActorSystem, SchemaVersion,
        cluster::{
            self, AppVersion, EndpointConfig, Schema,
            codec::{Codec, CodecError},
            transport::QuicTransport,
        },
    };
    use tellus_bootstrap_dns::Query;
    use tellus_bootstrap_k8s::{Pods, Port};
    use tellus_cluster_demo::telemetry;
    use tokio::time::{Instant, sleep, timeout};
    use tower::ServiceExt;
    use tracing_subscriber::{Layer, Registry, filter::LevelFilter, layer::SubscriberExt};

    const CODEC: Codec = Codec::Postcard;

    fn addr() -> SocketAddr {
        "172.28.0.11:7878".parse().expect("valid")
    }

    /// The shipped configuration must keep deserializing into tellus's own config types; the
    /// per-node overrides are what the compose file and the manifests set, and each overlay must
    /// contribute exactly its own discovery.
    /// Both overlays are asserted by one test, since the overrides are process-global environment
    /// variables which two tests would race on.
    #[test]
    fn the_shipped_config_loads() {
        let options = LoadOptions::default()
            .config_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/config"))
            .config_env_prefix("CFG");
        unsafe {
            env::set_var("CFG__NODE_NAME", "node1");
            env::set_var("CFG__ENDPOINT__ADVERTISED_ADDR", "172.28.0.11:7878");
        }

        let config =
            Config::load(options.clone().config_overlays(["dns"])).expect("the dns overlay loads");

        assert_eq!(config.node_name, "node1");
        assert_eq!(config.endpoint.advertised_addr, addr());
        assert_eq!(config.endpoint.app_version, Some(AppVersion::new(1, 0, 0)));
        assert_eq!(config.bootstrap.min_nodes.get(), 5);
        assert!(config.otel.is_none(), "no spans are exported by default");
        let Seeds::Dns(query) = config.seeds else {
            panic!("the dns overlay yields DNS discovery")
        };
        assert_eq!(
            query,
            Query::Ip {
                name: "tellus".to_string(),
                port: NonZeroU16::new(7_878).expect("7878 is not zero"),
            }
        );

        unsafe {
            env::set_var("CFG__ENDPOINT__APP_VERSION", "2.0.0");
            env::set_var("CFG__OTEL__ENDPOINT", "http://lgtm:4317");
        }
        let config =
            Config::load(options.clone().config_overlays(["k8s"])).expect("the k8s overlay loads");

        assert_eq!(config.endpoint.app_version, Some(AppVersion::new(2, 0, 0)));
        assert_eq!(
            config.otel.map(|otel| otel.endpoint).as_deref(),
            Some("http://lgtm:4317")
        );
        let Seeds::K8s(pods) = config.seeds else {
            panic!("the k8s overlay yields Kubernetes discovery")
        };
        assert_eq!(
            pods,
            Pods {
                namespace: None,
                label_selector: "app=tellus".to_string(),
                port: Port::Number(NonZeroU16::new(7_878).expect("7878 is not zero")),
                list_timeout: Pods::DEFAULT_LIST_TIMEOUT,
            }
        );

        assert!(Config::load(options.config_overlays::<_, &str>([])).is_err());
    }

    #[test]
    fn the_major_chooses_the_application() {
        let generation_of = |version: &str| generation(&version.parse().expect("semver")).ok();

        assert_eq!(generation_of("1.9.3"), Some(Generation::Legacy));
        assert_eq!(generation_of("2.0.0"), Some(Generation::Current));
        assert_eq!(generation_of("0.9.0"), None);
        assert_eq!(generation_of("3.0.0"), None);
    }

    #[test]
    fn a_pong_upcasts_from_version_zero_and_refuses_others() {
        let legacy = CODEC
            .encode(&PongV0 {
                addr: addr(),
                up_members: 4,
            })
            .expect("encodes");
        assert_eq!(
            Pong::decode(CODEC, SchemaVersion::new(0), &legacy).expect("decodes"),
            Pong {
                addr: addr(),
                up_members: 4,
                app_version: None,
            }
        );

        let current = Pong {
            addr: addr(),
            up_members: 5,
            app_version: Some("2.0.0".to_string()),
        };
        let payload = CODEC.encode(&current).expect("encodes");
        assert_eq!(
            Pong::decode(CODEC, Pong::VERSION, &payload).expect("decodes"),
            current
        );

        assert_matches!(
            Pong::decode(CODEC, SchemaVersion::new(2), &payload),
            Err(CodecError::Decode(_))
        );
    }

    /// The legacy application's shapes are what the current one encodes for it and decodes from
    /// it, byte for byte, and they are version 0, which the legacy application announces.
    #[test]
    fn the_legacy_shapes_are_version_zero_of_the_current_ones() {
        let legacy_pong = CODEC
            .encode(&LegacyPong {
                addr: addr(),
                up_members: 3,
            })
            .expect("encodes");
        let pong_v0 = CODEC
            .encode(&PongV0 {
                addr: addr(),
                up_members: 3,
            })
            .expect("encodes");
        assert_eq!(legacy_pong, pong_v0);
        assert_eq!(LegacyPong::VERSION, SchemaVersion::new(0));

        let legacy_stop = CODEC.encode(&LegacyJob::Stop).expect("encodes");
        let stop = CODEC.encode(&Job::Stop).expect("encodes");
        assert_eq!(legacy_stop, stop);
        assert_eq!(LegacyJob::VERSION, Job::VERSION);
    }

    /// A signal which arrives before anything waits for it is kept for the next wait.
    #[tokio::test]
    async fn a_signal_before_the_wait_is_not_lost() {
        let mut shutdown = ShutdownSignals::new().expect("signal handlers");
        let status = Command::new("kill")
            .args(["-TERM", &process::id().to_string()])
            .status()
            .expect("kill runs");
        assert!(status.success());

        timeout(Duration::from_secs(5), shutdown.recv())
            .await
            .expect("the signal is received");
    }

    /// A node probes every other member in a `probe member` span below the server span of its
    /// `GET /probe`. A failed probe marks its span as failed, with its reason and the type of its
    /// error.
    #[tokio::test]
    async fn a_failed_probe_is_recorded_in_a_span_below_the_server_span() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let _default = tracing::subscriber::set_default(
            Registry::default().with(
                tracing_opentelemetry::layer()
                    .with_tracer(provider.tracer("tellus-test"))
                    .with_filter(LevelFilter::INFO),
            ),
        );
        let transport = QuicTransport::dev(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .expect("a dev transport");
        let member = transport.local_addr().expect("a bound address");
        cluster::start_endpoint(EndpointConfig::new(member), transport)
            .expect("the endpoint starts");
        cluster::form().expect("a cluster of one forms");
        let state = NodeState::new("node1".to_string(), addr(), AppVersion::new(2, 0, 0));
        let router = telemetry::traced(Router::new().route("/probe", get(probe::<Job>)))
            .with_state(Arc::new(state));
        let request = Request::get("/probe")
            .body(Body::empty())
            .expect("a valid request");

        drop(router.oneshot(request).await.expect("a response"));

        let spans = exporter
            .get_finished_spans()
            .expect("the finished spans are readable");
        let span = |name| {
            spans
                .iter()
                .find(|span| span.name == name)
                .expect("a span of each name")
        };
        let (server, probed) = (span("GET /probe"), span("probe member"));
        assert_eq!(probed.parent_span_id, server.span_context.span_id());
        assert_eq!(
            probed.status,
            Status::error(format!("no worker replicated from {member}"))
        );
        let value = |key| {
            probed
                .attributes
                .iter()
                .find(|key_value| key_value.key.as_str() == key)
                .map(|key_value| key_value.value.clone())
        };
        assert_eq!(
            value(attribute::SERVER_ADDRESS),
            Some(Value::from(member.ip().to_string()))
        );
        assert_eq!(
            value(attribute::SERVER_PORT),
            Some(Value::I64(i64::from(member.port())))
        );
        assert_eq!(
            value(attribute::ERROR_TYPE),
            Some(Value::from("node::NoWorker"))
        );
    }

    /// What tellus records reaches the OpenTelemetry exporter. A recorder of another `metrics`
    /// version than tellus's receives nothing.
    #[tokio::test]
    async fn the_recorder_receives_what_tellus_records() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        let metrics = OpenTelemetryMetrics::new(provider.meter("tellus-test"));
        let recorder = OpenTelemetryRecorder::new(metrics);
        let _recorder = metrics::set_default_local_recorder(&recorder);

        let _system = ActorSystem::new(Listener {
            heard: Heard::default(),
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            provider.force_flush().expect("the export succeeds");
            let exported = exporter
                .get_finished_metrics()
                .expect("the finished metrics are readable");
            let arrived = exported
                .iter()
                .flat_map(ResourceMetrics::scope_metrics)
                .flat_map(ScopeMetrics::metrics)
                .any(|metric| metric.name() == "tellus_actors");
            if arrived {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "tellus_actors did not reach the exporter within 5 s; the recorder may record \
                 through another `metrics` version than tellus"
            );
            sleep(Duration::from_millis(10)).await;
        }
    }
}
