use crate::{
    ActorId,
    channel::Receiver,
    cluster::{
        endpoint::{ConnectionDirection, EndpointInner, InboundSlot, MemberAdmission},
        failure::PeerLiveness,
        frame::{
            Frame, Handshake, HandshakeEnvelope, HandshakeError, HandshakeIntent, HandshakeV2,
            RefusalReason,
        },
        lanes::{Drain, Generation},
        membership::{self, JoinAdmission, Member, MemberState},
        node::{ClusterId, NodeId},
        receptionist::{self, Assembler, Snapshot},
        reply,
        transport::{
            ConnectedControl, Connection, FrameReceiver, FrameSender, PeerIdentity, Transport,
            TransportError,
        },
        watch,
    },
    metric::{self, ConnectionLoss, DeathCause, FrameDrop},
    quota::Quota,
};
use error_ext::StdErrorExt;
use semver::Version;
use std::{
    future::pending,
    iter, mem,
    net::SocketAddr,
    slice,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use thiserror::Error;
use tokio::{
    select,
    sync::oneshot::{self, error::TryRecvError},
    task::{self, JoinError, JoinSet},
    time::{Instant, sleep, timeout},
};
use tracing::{debug, error, info, warn};

#[cfg(test)]
use crate::sync::lock;
#[cfg(test)]
use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};

const BATCH_FRAMES: usize = 64;
const BATCH_LEN: usize = 64 * 1_024;

const MAX_SNAPSHOT_MEMBERS: usize = 1 << 16;

type OutboundRx = Arc<tokio::sync::Mutex<Receiver<Frame<'static>>>>;
type DrainAnswer = Result<(), Option<ConnectionLoss>>;

/// Every dead letter this module logs, so a test can prove one happened.
#[cfg(test)]
static DEAD_LETTERS: LazyLock<Mutex<HashSet<ActorId>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub(crate) struct DialRequest {
    pub(crate) addr: SocketAddr,
    pub(crate) generation: Generation,
    pub(crate) control_rx: Receiver<Frame<'static>>,
    pub(crate) data_rx: Vec<Receiver<Frame<'static>>>,
    pub(crate) quota: Quota,
    pub(crate) snapshot_rx: tokio::sync::watch::Receiver<Option<Arc<Snapshot>>>,
    pub(crate) connected_tx: tokio::sync::watch::Sender<Option<NodeId>>,
    pub(crate) done_tx: oneshot::Sender<Drain>,
}

pub(crate) struct JoinRequest {
    pub(crate) addr: SocketAddr,
    pub(crate) result_tx: oneshot::Sender<Result<(), ConnectError>>,
    pub(crate) abandon_rx: Option<oneshot::Receiver<()>>,
}

pub(crate) struct ProbeRequest {
    pub(crate) addr: SocketAddr,
    pub(crate) result_tx: oneshot::Sender<Result<Option<ClusterId>, ConnectError>>,
}

/// Why a connection attempt failed. [ConnectError::is_retryable] tells the transient failures
/// from the final ones.
#[derive(Debug, Error)]
pub(crate) enum ConnectError {
    #[error(transparent)]
    Transport(#[from] TransportError),

    #[error("connection closed before handshake")]
    Closed,

    #[error("timed out opening {0} data streams")]
    DataStreams(usize),

    #[error("timed out exchanging handshakes")]
    HandshakeTimeout,

    #[error("first frame is not a handshake")]
    NotAHandshake,

    #[error("cannot decode handshake frame")]
    Decode(#[from] postcard::Error),

    #[error(transparent)]
    Handshake(#[from] HandshakeError),

    #[error("peer refused the handshake: {0}")]
    Refused(RefusalReason),

    #[error("peer identity does not cover its advertised address")]
    Identity,

    #[error("node dialed at {dialed} advertises {advertised}")]
    AddressMismatch {
        advertised: SocketAddr,
        dialed: SocketAddr,
    },

    #[error("this node has been downed")]
    SelfDowned,

    #[error("join attempt abandoned by its caller")]
    Abandoned,

    #[error("dead node incarnation")]
    Dead,

    #[error("member snapshot exceeds {0} entries")]
    SnapshotTooLarge(usize),

    #[error("node is a member of the other cluster {0}")]
    ForeignCluster(ClusterId),

    #[error("join answered without a cluster ID")]
    NoClusterId,

    #[error("peer encodes payloads with {theirs}, this node with {ours}")]
    CodecMismatch { ours: &'static str, theirs: String },
}

impl ConnectError {
    /// A peer which is no member of any cluster has restarted since any join it admitted.
    pub(crate) fn proves_restart(&self) -> bool {
        matches!(
            self,
            ConnectError::Refused(RefusalReason::NoCluster | RefusalReason::Joining)
        )
    }

    /// A transport failure other than an oversize frame, a closed connection and a silent peer are
    /// retryable. A refusal as an unknown member is retryable: gossip may not have reached it yet.
    /// A refusal from a node which is no cluster yet, or not yet a member of the cluster which
    /// admitted it, is retryable until it has formed one or joined one. A refusal holding back
    /// joins is retryable until the unreachable member is reachable again or downed, or until the
    /// leaving node is gone. `Dead`, a dead incarnation known to this node, is retryable, since its
    /// successor may come up at the same address. A peer refusing this node as `Down` is final.
    fn is_retryable(&self) -> bool {
        match self {
            ConnectError::Transport(TransportError::FrameTooLarge { .. }) => false,

            ConnectError::Transport(_)
            | ConnectError::Closed
            | ConnectError::DataStreams(_)
            | ConnectError::HandshakeTimeout
            | ConnectError::Refused(RefusalReason::UnknownMember)
            | ConnectError::Refused(RefusalReason::NoCluster)
            | ConnectError::Refused(RefusalReason::JoinsHeld)
            | ConnectError::Refused(RefusalReason::Joining)
            | ConnectError::Dead => true,

            ConnectError::NotAHandshake
            | ConnectError::SnapshotTooLarge(_)
            | ConnectError::Decode(_)
            | ConnectError::Handshake(_)
            | ConnectError::Refused(RefusalReason::Down)
            | ConnectError::Refused(RefusalReason::ForeignCluster)
            | ConnectError::Refused(RefusalReason::CodecMismatch)
            | ConnectError::ForeignCluster(_)
            | ConnectError::CodecMismatch { .. }
            | ConnectError::NoClusterId
            | ConnectError::Identity
            | ConnectError::AddressMismatch { .. }
            | ConnectError::SelfDowned
            | ConnectError::Abandoned => false,
        }
    }

    fn refuses_address(&self, member_at_addr: bool) -> bool {
        !self.is_retryable() && !member_at_addr
    }

    /// Meaningful only for a failure after the `Join` handshake was sent.
    fn leaves_join_ambiguous(&self) -> bool {
        match self {
            ConnectError::Transport(_)
            | ConnectError::Closed
            | ConnectError::DataStreams(_)
            | ConnectError::HandshakeTimeout
            | ConnectError::NotAHandshake
            | ConnectError::Decode(_)
            | ConnectError::Identity
            | ConnectError::AddressMismatch { .. }
            | ConnectError::Dead
            | ConnectError::SnapshotTooLarge(_)
            | ConnectError::NoClusterId
            | ConnectError::CodecMismatch { .. } => true,

            ConnectError::Refused(_)
            | ConnectError::ForeignCluster(_)
            | ConnectError::Handshake(_)
            | ConnectError::SelfDowned
            | ConnectError::Abandoned => false,
        }
    }
}

pub(crate) async fn accept_loop<T>(transport: Arc<T>, endpoint: &'static EndpointInner)
where
    T: Transport,
{
    loop {
        match transport
            .accept(endpoint.config().max_frame_size.get())
            .await
        {
            Ok(connection) => {
                task::spawn(run_accepted(connection, endpoint));
            }

            Err(error) => {
                error!(
                    error = error.as_chain(),
                    "remoting endpoint cannot accept connections"
                );
                break;
            }
        }
    }
}

pub(crate) async fn dial_loop<T>(
    transport: Arc<T>,
    mut dial_request_rx: Receiver<DialRequest>,
    endpoint: &'static EndpointInner,
) where
    T: Transport,
{
    while let Some(request) = dial_request_rx.recv().await {
        task::spawn(run_peer(transport.clone(), request, endpoint));
    }
}

pub(crate) async fn join_loop<T>(
    transport: Arc<T>,
    mut join_request_rx: Receiver<JoinRequest>,
    endpoint: &'static EndpointInner,
) where
    T: Transport,
{
    while let Some(request) = join_request_rx.recv().await {
        let addr = request.addr;
        let admission_possible = Arc::new(AtomicBool::new(false));
        let join = run_join(
            transport.clone(),
            request,
            admission_possible.clone(),
            endpoint,
        );
        if let Err(error) = task::spawn(join).await {
            error!(seed_addr = %addr, error = error.as_chain(), "join attempt failed unexpectedly");
            if admission_possible.load(Ordering::Acquire) {
                endpoint.record_ambiguous_join(addr);
            }
            let _ = endpoint.finish_join(addr, Err(ConnectError::Closed));
        }
    }
}

pub(crate) async fn probe_loop<T>(
    transport: Arc<T>,
    mut probe_request_rx: Receiver<ProbeRequest>,
    endpoint: &'static EndpointInner,
) where
    T: Transport,
{
    while let Some(request) = probe_request_rx.recv().await {
        task::spawn(run_probe(transport.clone(), request, endpoint));
    }
}

/// The data streams, in the order of the lane's data queues.
struct Connected<C>
where
    C: Connection,
{
    frame_senders: Vec<C::Sender>,
    frame_receiver: C::Receiver,
    greeting: Greeting,
    identity: Option<PeerIdentity>,
}

/// A peer's handshake, its body read with the schema of the negotiated version.
struct Greeting {
    version: u16,
    node: NodeId,
    intent: HandshakeIntent,
    cluster: Option<ClusterId>,
    codec: String,
    app_version: Option<Version>,
    max_frame_size: usize,
}

/// This node, whether it is leaving, and the peer's answer to the drain marker of its departure.
struct LeaveSignals {
    node: NodeId,
    leaving: &'static AtomicBool,
    drain_ack_rx: oneshot::Receiver<DrainAnswer>,
}

enum WriterEnd {
    LaneClosed,
    Acknowledged,
    Unacknowledged(Option<ConnectionLoss>),
    ConnectionLost(Option<ConnectionLoss>),
    Severed(u64),
}

enum ReadEnd {
    Closed,
    Poisoned(Option<ConnectionLoss>),
    Drained(u32),
    DrainAcknowledged,
}

/// What a departed peer announced it drained, and how many of its data streams have ended.
#[derive(Default)]
struct InboundDrain {
    announced: Option<u32>,
    ended: u32,
    acknowledged: bool,
}

impl InboundDrain {
    fn is_complete(&self) -> bool {
        !self.acknowledged && self.announced == Some(self.ended)
    }
}

/// A spoofed identity gets no answer, so the connection is dropped silently rather than refused
/// with a message.
enum Admission {
    Admit(PeerLiveness, InboundSlot),
    Probe,
    Refuse(RefusalReason),
    Drop,
}

/// What an admitted connection hands its reader: the negotiated protocol version, the peer's
/// liveness and its place among the peer's inbound connections.
struct Admitted {
    version: u16,
    liveness: PeerLiveness,
    inbound: InboundSlot,
}

/// The handshake is bounded by the heartbeat interval, so an unauthenticated dialer cannot pin
/// this task; the admission decides before the reply handshake.
async fn run_accepted<C>(connection: C, endpoint: &'static EndpointInner)
where
    C: Connection,
{
    let establishing = timeout(endpoint.config().heartbeat_interval, async {
        let (mut frame_sender, mut frame_receiver) = match connection.accept_control().await {
            Ok(halves) => halves,
            Err(error) => {
                warn!(error = error.as_chain(), "cannot open inbound connection");
                return None;
            }
        };

        let greeting = match recv_handshake(&mut frame_receiver).await {
            Ok(greeting) => greeting,

            Err(ConnectError::Handshake(HandshakeError::Incompatible { ours, theirs })) => {
                warn!(
                    ?ours,
                    ?theirs,
                    "refusing connection, no common protocol version"
                );
                let envelope = HandshakeEnvelope::this_build().encode();
                answer_and_close(&mut frame_sender, &mut frame_receiver, envelope).await;
                return None;
            }

            Err(error) => {
                warn!(error = error.as_chain(), "cannot receive inbound handshake");
                return None;
            }
        };
        let Greeting {
            version,
            node: peer,
            intent,
            cluster,
            codec,
            app_version,
            max_frame_size,
        } = greeting;
        let frame_limit = endpoint.config().max_frame_size.get().min(max_frame_size);

        let admission = admit_inbound(
            peer,
            intent,
            cluster,
            &codec,
            connection.peer_identity(),
            endpoint,
        );
        let (liveness, inbound) = match admission {
            Admission::Admit(liveness, inbound) => {
                endpoint.record_peer(peer, app_version, max_frame_size);
                (liveness, inbound)
            }

            Admission::Probe => {
                let reply =
                    Frame::Handshake(Handshake::new(handshake(endpoint, HandshakeIntent::Member)));
                let reply = reply.encode_into(Vec::new());
                answer_and_close(&mut frame_sender, &mut frame_receiver, reply).await;
                return None;
            }

            Admission::Refuse(reason) => {
                let refusal = Frame::Refused { reason }.encode_into(Vec::new());
                answer_and_close(&mut frame_sender, &mut frame_receiver, refusal).await;
                return None;
            }

            Admission::Drop => return None,
        };

        if let Err(error) = send_handshake(
            &mut frame_sender,
            handshake(endpoint, HandshakeIntent::Member),
        )
        .await
        {
            warn!(%peer, error = error.as_chain(), "cannot send outbound handshake");
            return None;
        }
        let members = endpoint.membership().handshake_snapshot();
        for frame in membership::snapshot_frames(members, frame_limit) {
            if let Err(error) = send_frame(&mut frame_sender, &frame).await {
                warn!(%peer, error = error.as_chain(), "cannot send member snapshot");
                return None;
            }
        }
        for frame in endpoint.reachability_snapshot_frames(frame_limit) {
            if let Err(error) = send_frame(&mut frame_sender, &frame).await {
                warn!(%peer, error = error.as_chain(), "cannot send reachability snapshot");
                return None;
            }
        }
        // A joiner stops reading after the member snapshot, so only a member gets the rest.
        if intent == HandshakeIntent::Member {
            let registrations = receptionist::fit(&endpoint.registrations_snapshot(), frame_limit);
            for frame in &registrations.frames {
                if let Err(error) = send_frame(&mut frame_sender, frame).await {
                    warn!(%peer, error = error.as_chain(), "cannot send registrations snapshot");
                    return None;
                }
            }
        }

        Some((
            frame_sender,
            frame_receiver,
            peer,
            version,
            liveness,
            inbound,
        ))
    })
    .await;

    let established = match establishing {
        Ok(established) => established,

        Err(_) => {
            debug!("timed out establishing inbound connection");
            return;
        }
    };
    let Some((frame_sender, frame_receiver, peer, version, liveness, inbound)) = established else {
        return;
    };
    debug!(%peer, version, "inbound connection established");
    endpoint.unrefuse(peer.addr());

    endpoint
        .supersede_inbound_reader(peer, |shutdown_rx| async move {
            let severed = read_streams(
                connection,
                frame_sender,
                frame_receiver,
                peer,
                Admitted {
                    version,
                    liveness,
                    inbound,
                },
                endpoint,
                shutdown_rx,
            )
            .await;
            if let Some(generation) = severed {
                endpoint.note_severed(peer.addr(), ConnectionDirection::Inbound, generation);
            }
        })
        .await;
}

/// The identity check comes first, so an unproven address reaches nothing, not even the
/// supersession. The cluster check precedes the Down check, so a node of another cluster never
/// meets this cluster's Down fences; both precede any admission.
fn admit_inbound(
    peer: NodeId,
    intent: HandshakeIntent,
    cluster: Option<ClusterId>,
    codec: &str,
    identity: Option<PeerIdentity>,
    endpoint: &'static EndpointInner,
) -> Admission {
    if endpoint.downed() {
        return Admission::Drop;
    }
    if !identity_binds(peer, identity) {
        warn!(%peer, "dropping connection, certificate does not cover the advertised address");
        return Admission::Drop;
    }
    if codec != endpoint.codec().name() {
        error!(%peer, codec, this_codec = endpoint.codec().name(), "refusing connection, another payload codec");
        return Admission::Refuse(RefusalReason::CodecMismatch);
    }
    if intent == HandshakeIntent::Probe {
        debug!(%peer, "answering probe");
        return Admission::Probe;
    }
    if let Some(this_cluster) = endpoint.effective_cluster()
        && let Some(cluster) = cluster
        && cluster != this_cluster
    {
        error!(%peer, %cluster, %this_cluster, "refusing connection, a member of another cluster");
        endpoint.sight_cluster(peer.addr(), Some(cluster));
        return Admission::Refuse(RefusalReason::ForeignCluster);
    }
    if intent != HandshakeIntent::Member && endpoint.membership().is_down(peer) {
        warn!(%peer, "refusing connection, dead node incarnation");
        return Admission::Refuse(RefusalReason::Down);
    }

    match intent {
        HandshakeIntent::Member => match endpoint.admit_member(peer) {
            MemberAdmission::Member(inbound) => {
                Admission::Admit(endpoint.track_liveness(peer), inbound)
            }

            MemberAdmission::Draining(inbound) => {
                debug!(%peer, "admitting a departed node to drain its connection");
                Admission::Admit(endpoint.track_liveness(peer), inbound)
            }

            MemberAdmission::Dead => {
                warn!(%peer, "refusing connection, dead node incarnation");
                Admission::Refuse(RefusalReason::Down)
            }

            MemberAdmission::Unknown => {
                debug!(%peer, "refusing connection, not (yet) a member");
                Admission::Refuse(RefusalReason::UnknownMember)
            }
        },

        HandshakeIntent::Join => {
            if let Some(refusal) = endpoint.join_refusal() {
                debug!(%peer, ?refusal, "refusing join, this node is not a member of any cluster yet");
                return Admission::Refuse(refusal);
            }

            let (admission, inbound) = endpoint
                .update(|membership, reachability| {
                    let mut departures = endpoint.departures();
                    let admission = membership.admit_join(peer, reachability);
                    let inbound = matches!(
                        admission,
                        JoinAdmission::Admitted { .. } | JoinAdmission::AlreadyUp
                    )
                    .then(|| endpoint.count_inbound(&mut departures, peer));
                    (admission, inbound)
                })
                .result;
            match (admission, inbound) {
                (JoinAdmission::Admitted { superseded }, Some(inbound)) => {
                    if let Some((previous, outcome)) = superseded {
                        warn!(%peer, %previous, "node death, address superseded by a joining incarnation");
                        if outcome.is_death() {
                            metric::node_death(DeathCause::Superseded);
                        }
                        endpoint.death_consequences(previous, outcome);
                    }
                    debug!(%peer, "member joined");
                    endpoint.unrefuse(peer.addr());
                    endpoint.receptionist().origin_up(peer);
                    endpoint.push_gossip();
                    Admission::Admit(endpoint.track_liveness(peer), inbound)
                }

                (JoinAdmission::AlreadyUp, Some(inbound)) => {
                    Admission::Admit(endpoint.track_liveness(peer), inbound)
                }

                (JoinAdmission::Admitted { .. } | JoinAdmission::AlreadyUp, None) => {
                    unreachable!("an admitted join is counted as an inbound connection")
                }

                (JoinAdmission::Dead, _) => {
                    warn!(%peer, "refusing join, dead node incarnation");
                    Admission::Refuse(RefusalReason::Down)
                }

                (JoinAdmission::Held { unreachable }, _) => {
                    info!(%peer, %unreachable, "holding back join, a member is unreachable");
                    Admission::Refuse(RefusalReason::JoinsHeld)
                }

                (JoinAdmission::Leaving, _) => {
                    info!(%peer, "holding back join, this node is leaving");
                    Admission::Refuse(RefusalReason::JoinsHeld)
                }

                (JoinAdmission::Stale { outcome }, _) => {
                    warn!(%peer, "refusing join, stale incarnation for its address");
                    if outcome.is_death() {
                        metric::node_death(DeathCause::Superseded);
                    }
                    endpoint.death_consequences(peer, outcome);
                    Admission::Refuse(RefusalReason::Down)
                }

                (JoinAdmission::SupersedesThisNode, _) => {
                    warn!(%peer, "a younger incarnation joins at this node's address");
                    endpoint.self_down();
                    Admission::Drop
                }
            }
        }

        HandshakeIntent::Probe => Admission::Probe,
    }
}

/// The [JoinSet] is awaited on every exit, else a successor reader overlaps a delivery draining
/// here; a poisoned stream ends the whole connection, unless its peer's departure is deferred.
/// Neither a finished stream nor a closed connection ends a reader: each runs until its own
/// stream ends, so a departed peer's last frames are delivered before its death. A departed
/// peer's drain marker is acknowledged once exactly as many data streams as it announces have
/// ended cleanly, those which ended before it included. The generation of the sever which ended
/// it, if one did.
async fn read_streams<C>(
    connection: C,
    mut frame_sender: C::Sender,
    control_rx: C::Receiver,
    peer: NodeId,
    admitted: Admitted,
    endpoint: &'static EndpointInner,
    mut shutdown_rx: tokio::sync::watch::Receiver<()>,
) -> Option<u64>
where
    C: Connection,
{
    let Admitted {
        version,
        liveness,
        mut inbound,
    } = admitted;
    inbound.reading();
    let mut sever_rx = endpoint.sever_rx();

    let mut readers = JoinSet::new();
    let control = readers
        .spawn(read_frames(
            control_rx,
            peer,
            version,
            liveness.clone(),
            endpoint,
        ))
        .id();
    let mut drain = InboundDrain::default();
    let mut open = true;
    let mut severed = None;
    let mut loss = None;

    while open || !readers.is_empty() {
        select! {
            biased;

            _ = shutdown_rx.changed() => break,

            _ = sever_rx.changed() => {
                severed = Some(*sever_rx.borrow_and_update());
                break;
            }

            joined = readers.join_next_with_id(), if !readers.is_empty() => {
                let (id, end) = match joined {
                    Some(Ok(ended)) => ended,

                    Some(Err(error)) => {
                        error!(%peer, error = error.as_chain(), "closing connection, stream reader failed");
                        break;
                    }

                    None => continue,
                };

                match end {
                    ReadEnd::Closed if id != control => drain.ended = drain.ended.saturating_add(1),

                    ReadEnd::Closed => {}

                    ReadEnd::Drained(data_streams)
                        if id == control && endpoint.departure_deferred(peer) =>
                    {
                        drain.announced = Some(data_streams);
                    }

                    ReadEnd::Poisoned(_) if endpoint.departure_deferred(peer) => {
                        debug!(%peer, "a stream of a departing peer failed, reading the others to their end");
                    }

                    ReadEnd::Poisoned(reader_loss) => {
                        loss = loss.or(reader_loss);
                        break;
                    }

                    ReadEnd::Drained(_) | ReadEnd::DrainAcknowledged => {
                        warn!(%peer, "closing connection, a drain frame outside a deferred departure");
                        loss = loss.or(Some(ConnectionLoss::UnexpectedFrame));
                        break;
                    }
                }

                if drain.is_complete() && endpoint.departure_deferred(peer) {
                    drain.acknowledged = true;
                    match send_frame(&mut frame_sender, &Frame::DrainAck).await {
                        Ok(()) => debug!(%peer, data_streams = drain.ended, "departure drained"),

                        Err(error) => warn!(%peer, error = error.as_chain(), "cannot acknowledge the departure's drain"),
                    }
                }
            },

            accepted = connection.accept_data(), if open => match accepted {
                Ok(Some(data_rx)) => {
                    readers.spawn(read_frames(data_rx, peer, version, liveness.clone(), endpoint));
                }

                Ok(None) => open = false,

                Err(error) => {
                    debug!(%peer, error = error.as_chain(), "no further inbound stream");
                    loss = loss.or(Some(ConnectionLoss::ConnectionFailed));
                    open = false;
                }
            },
        }
    }

    if let Some(loss) = loss {
        metric::connection_lost(loss);
    }
    readers.shutdown().await;
    drop(frame_sender);
    drop(inbound);
    severed
}

/// Abort and await the reader before the next dial, or two readers can overlap.
async fn run_peer<T>(transport: Arc<T>, request: DialRequest, endpoint: &'static EndpointInner)
where
    T: Transport,
{
    let DialRequest {
        addr,
        generation,
        control_rx,
        data_rx,
        quota,
        snapshot_rx,
        connected_tx,
        done_tx,
    } = request;
    let streams = data_rx.len();
    let mut drain = Drain::Unacknowledged;
    let mut lost_while_leaving = false;
    let outbound_rx = iter::once(control_rx)
        .chain(data_rx)
        .map(|outbound_rx| Arc::new(tokio::sync::Mutex::new(outbound_rx)))
        .collect::<Vec<_>>();
    let mut sever_rx = endpoint.sever_rx();
    let mut attempts = 0u32;

    loop {
        if endpoint.downed() {
            break;
        }
        if endpoint.leaving() && !endpoint.membership().has_up_member_at(addr) {
            debug!(peer_addr = %addr, "giving up the drain, no member is Up at the address");
            break;
        }

        let connected = select! {
            connected = connect(transport.as_ref(), addr, streams, endpoint) => connected,

            () = no_member_up_while_leaving(endpoint, addr) => {
                debug!(peer_addr = %addr, "giving up the drain, no member is Up at the address");
                break;
            }
        };
        let established = match connected {
            Ok(mut connected) => {
                let identity = connected.identity.take();
                admit_outbound(&connected.greeting, addr, identity, endpoint)
                    .map(|liveness| (connected, liveness))
            }

            Err(error) => Err(error),
        };

        match established {
            Ok((connected, liveness)) => {
                let Connected {
                    frame_senders,
                    frame_receiver,
                    greeting,
                    identity: _,
                } = connected;
                let peer = greeting.node;
                let frame_limit = endpoint
                    .config()
                    .max_frame_size
                    .get()
                    .min(greeting.max_frame_size);
                let (lost_tx, mut lost_rx) = oneshot::channel();
                let (drain_ack_tx, drain_ack_rx) = oneshot::channel();
                let reader = task::spawn(async move {
                    match read_frames(frame_receiver, peer, greeting.version, liveness, endpoint)
                        .await
                    {
                        ReadEnd::DrainAcknowledged if endpoint.leaving() => {
                            let _ = drain_ack_tx.send(Ok(()));
                        }

                        ReadEnd::Closed => {
                            let _ = lost_tx.send(None);
                            let _ = drain_ack_tx.send(Err(None));
                        }

                        ReadEnd::Poisoned(loss) => {
                            let _ = lost_tx.send(loss);
                            let _ = drain_ack_tx.send(Err(loss));
                        }

                        ReadEnd::Drained(_) | ReadEnd::DrainAcknowledged => {
                            warn!(%peer, "closing connection, a drain frame outside a departure");
                            let loss = Some(ConnectionLoss::UnexpectedFrame);
                            let _ = lost_tx.send(loss);
                            let _ = drain_ack_tx.send(Err(loss));
                        }
                    }
                });

                endpoint.bind_lane(addr, generation, peer);
                connected_tx.send_replace(Some(peer));
                let connected_at = Instant::now();
                debug!(%peer, version = greeting.version, "outbound connection established");

                endpoint.reset_gossiped_version(peer);
                // The heartbeat omits the watermarks, so this is the only path carrying this
                // side's fences to the acceptor!
                let members = endpoint.membership().handshake_snapshot();
                for frame in membership::snapshot_frames(members, frame_limit) {
                    if let Err(error) = endpoint.send(peer, frame) {
                        warn!(%peer, error = error.as_chain(), "cannot send member snapshot");
                    }
                }
                for frame in endpoint.reachability_snapshot_frames(frame_limit) {
                    if let Err(error) = endpoint.send(peer, frame) {
                        warn!(%peer, error = error.as_chain(), "cannot send reachability snapshot");
                    }
                }

                // Watch frames lost with a connection must be re-sent here; idempotent remotely.
                for (target, watcher) in endpoint.watchers().watches(peer) {
                    if let Err(error) = endpoint.send(peer, Frame::Watch { target, watcher }) {
                        warn!(%peer, actor_id = %target, error = error.as_chain(), "cannot re-establish remote watch");
                    }
                }
                let end = write_streams(
                    frame_senders,
                    &outbound_rx,
                    &quota,
                    addr,
                    frame_limit,
                    greeting.version,
                    snapshot_rx.clone(),
                    LeaveSignals {
                        node: endpoint.node(),
                        leaving: endpoint.leaving_flag(),
                        drain_ack_rx,
                    },
                    async {
                        select! {
                            _ = sever_rx.changed() => {
                                WriterEnd::Severed(*sever_rx.borrow_and_update())
                            }

                            Ok(loss) = &mut lost_rx => WriterEnd::ConnectionLost(loss),
                        }
                    },
                )
                .await;
                endpoint.mark_lane_disconnected(addr, generation);
                reader.abort();
                let _ = reader.await;

                match end {
                    WriterEnd::Acknowledged if lost_while_leaving => {
                        warn!(
                            peer_addr = %addr,
                            "drain acknowledged, but a connection broke during the departure"
                        );
                        break;
                    }

                    WriterEnd::Acknowledged => {
                        drain = Drain::Acknowledged;
                        break;
                    }

                    WriterEnd::LaneClosed => break,

                    WriterEnd::Unacknowledged(loss) => {
                        if let Some(loss) = loss {
                            metric::connection_lost(loss);
                        }
                        break;
                    }

                    WriterEnd::ConnectionLost(loss) => {
                        if let Some(loss) = loss {
                            metric::connection_lost(loss);
                        }
                        lost_while_leaving |= endpoint.leaving();
                    }

                    WriterEnd::Severed(sever) => {
                        lost_while_leaving |= endpoint.leaving();
                        endpoint.note_severed(addr, ConnectionDirection::Outbound, sever);
                    }
                }

                // One heartbeat is the shortest lifetime proving the peer answered here.
                if connected_at.elapsed() >= endpoint.config().heartbeat_interval {
                    attempts = 0;
                } else {
                    attempts += 1;

                    if !backoff_or_give_up(endpoint, addr, attempts).await {
                        break;
                    }
                }
            }

            Err(ConnectError::Refused(RefusalReason::Down)) => {
                endpoint.self_down();
                break;
            }

            Err(ConnectError::SelfDowned) => break,

            Err(error) if error.refuses_address(endpoint.membership().has_up_member_at(addr)) => {
                let backoff = endpoint.refuse(addr);
                warn!(peer_addr = %addr, error = error.as_chain(), ?backoff, "giving up connecting to node, refusing its address");
                break;
            }

            Err(error) => {
                attempts += 1;
                if error.is_retryable() {
                    debug!(peer_addr = %addr, attempts, error = error.as_chain(), "cannot connect to node");
                } else {
                    warn!(peer_addr = %addr, attempts, error = error.as_chain(), "cannot connect to member");
                }

                if !backoff_or_give_up(endpoint, addr, attempts).await {
                    break;
                }
            }
        }

        if !endpoint.is_lane_open(addr, generation) && !endpoint.leaving() {
            break;
        }
    }

    // A downed endpoint settles nothing locally!
    if endpoint.remove_lane(addr, generation) && !endpoint.downed() {
        endpoint.pending_replies().fail_addr(addr);
        watch::fail_watchers_at(endpoint, addr);
    }
    for outbound_rx in outbound_rx {
        drain_dead_letters(outbound_rx, addr);
    }
    let _ = done_tx.send(drain);
}

async fn connect<T>(
    transport: &T,
    addr: SocketAddr,
    streams: usize,
    endpoint: &EndpointInner,
) -> Result<Connected<T::Connection>, ConnectError>
where
    T: Transport,
{
    let ConnectedControl {
        connection,
        mut control_tx,
        control_rx: mut frame_receiver,
    } = transport
        .connect(addr, endpoint.config().max_frame_size.get())
        .await?;

    let greeting = exchange_handshakes(
        &mut control_tx,
        &mut frame_receiver,
        handshake(endpoint, HandshakeIntent::Member),
        endpoint.config().heartbeat_interval,
    )
    .await?;

    let mut frame_senders = vec![control_tx];
    frame_senders.extend(open_data_streams(&connection, streams, endpoint).await?);

    let identity = connection.peer_identity();
    Ok(Connected {
        frame_senders,
        frame_receiver,
        greeting,
        identity,
    })
}

/// Bounded, so a peer which connects and never speaks cannot pin this lane's dial forever.
async fn exchange_handshakes<S, R>(
    frame_sender: &mut S,
    frame_receiver: &mut R,
    handshake: HandshakeV2,
    within: Duration,
) -> Result<Greeting, ConnectError>
where
    S: FrameSender,
    R: FrameReceiver,
{
    let exchange = async {
        send_handshake(frame_sender, handshake).await?;
        recv_handshake(frame_receiver).await.inspect_err(|error| {
            if let ConnectError::Handshake(HandshakeError::Incompatible { ours, theirs }) = error {
                warn!(?ours, ?theirs, "cannot connect, no common protocol version");
            }
        })
    };

    match timeout(within, exchange).await {
        Ok(peer) => peer,
        Err(_) => Err(ConnectError::HandshakeTimeout),
    }
}

/// Opened before the lane carries anything, so a peer admitting fewer streams fails here.
async fn open_data_streams<C>(
    connection: &C,
    streams: usize,
    endpoint: &EndpointInner,
) -> Result<Vec<C::Sender>, ConnectError>
where
    C: Connection,
{
    let open = async {
        let mut frame_senders = Vec::with_capacity(streams);
        for _ in 0..streams {
            frame_senders.push(connection.open_data().await?);
        }
        Ok::<_, ConnectError>(frame_senders)
    };

    match timeout(endpoint.config().heartbeat_interval, open).await {
        Ok(frame_senders) => frame_senders,

        Err(_) => Err(ConnectError::DataStreams(streams)),
    }
}

/// Resolves once this node is leaving and no member is Up at `addr` any more.
async fn no_member_up_while_leaving(endpoint: &EndpointInner, addr: SocketAddr) {
    let mut leave_rx = endpoint.leave_rx();
    if leave_rx.wait_for(|leaving| *leaving).await.is_err() {
        return pending().await;
    }
    let mut state_rx = endpoint.state_rx();
    let gone = state_rx.wait_for(|state| !state.up().any(|member| member.addr() == addr));
    if gone.await.is_err() {
        pending::<()>().await;
    }
}

/// Leaving, every data stream is finished first, then the control stream carries this node's
/// departure and the drain marker, and the lane is acknowledged only once the peer answers the
/// marker. `interrupted` ends the writing with its end, once every writer task has finished.
#[expect(clippy::too_many_arguments)]
async fn write_streams<S, I>(
    frame_senders: Vec<S>,
    outbound_rx: &[OutboundRx],
    quota: &Quota,
    addr: SocketAddr,
    max_frame_size: usize,
    version: u16,
    snapshot_rx: tokio::sync::watch::Receiver<Option<Arc<Snapshot>>>,
    leave: LeaveSignals,
    interrupted: I,
) -> WriterEnd
where
    S: FrameSender,
    I: Future<Output = WriterEnd>,
{
    let LeaveSignals {
        node,
        leaving,
        drain_ack_rx,
    } = leave;
    debug_assert_eq!(
        frame_senders.len(),
        outbound_rx.len(),
        "one writer per queue"
    );
    let data_streams = frame_senders.len().saturating_sub(1);

    // Only the control stream carries snapshots, so only its writer drains the slot.
    let mut snapshot_rx = Some(snapshot_rx);
    let mut writers = JoinSet::new();
    for (frame_sender, outbound_rx) in frame_senders.into_iter().zip(outbound_rx) {
        let snapshot_rx = snapshot_rx.take();
        let control = snapshot_rx.is_some();
        let writer = write_frames(
            frame_sender,
            outbound_rx.clone(),
            quota.clone(),
            addr,
            max_frame_size,
            version,
            snapshot_rx,
        );
        writers.spawn(async move {
            let mut frame_sender = writer.await?;
            if control {
                return Ok(Some(frame_sender));
            }
            if leaving.load(Ordering::Relaxed)
                && let Err(error) = frame_sender.finish().await
            {
                warn!(peer_addr = %addr, error = error.as_chain(), "stream not acknowledged before leaving");
                return Err(WriterEnd::Unacknowledged(Some(
                    ConnectionLoss::TransportSendFailed,
                )));
            }
            Ok(None)
        });
    }

    let end = select! {
        end = drain_writers(&mut writers, addr, node, leaving, data_streams, drain_ack_rx) => end,

        end = interrupted => end,
    };
    // A writer still running holds a sender, which keeps the connection open!
    writers.shutdown().await;
    end
}

async fn drain_writers<S>(
    writers: &mut JoinSet<Result<Option<S>, WriterEnd>>,
    addr: SocketAddr,
    node: NodeId,
    leaving: &AtomicBool,
    data_streams: usize,
    drain_ack_rx: oneshot::Receiver<DrainAnswer>,
) -> WriterEnd
where
    S: FrameSender,
{
    let mut written = match writers.join_next().await {
        Some(joined) => writer_result(joined, addr),
        None => Err(WriterEnd::ConnectionLost(None)),
    };
    if !leaving.load(Ordering::Relaxed) || matches!(written, Err(WriterEnd::ConnectionLost(_))) {
        // Await the aborted siblings, else a successor lane starts while a dequeued frame has
        // still not been dead-lettered.
        writers.shutdown().await;
        return written.err().unwrap_or(WriterEnd::LaneClosed);
    }

    let mut control_sender = None;
    let mut finished = true;
    let mut loss = None;
    loop {
        match written {
            Ok(Some(frame_sender)) => control_sender = Some(frame_sender),
            Ok(None) => {}
            Err(
                WriterEnd::Unacknowledged(writer_loss) | WriterEnd::ConnectionLost(writer_loss),
            ) => {
                finished = false;
                loss = loss.or(writer_loss);
            }
            Err(_) => finished = false,
        }
        let Some(joined) = writers.join_next().await else {
            break;
        };
        written = writer_result(joined, addr);
    }
    let Some(mut control_sender) = control_sender.filter(|_| finished) else {
        return WriterEnd::Unacknowledged(loss);
    };

    let data_streams = match u32::try_from(data_streams) {
        Ok(data_streams) => data_streams,

        Err(error) => {
            warn!(peer_addr = %addr, error = error.as_chain(), "cannot announce the drain of every data stream");
            return WriterEnd::Unacknowledged(None);
        }
    };
    // The departure right before the marker, else a peer holding this node Up refuses the marker!
    let departure = Frame::Gossip {
        members: vec![Member::new(node, MemberState::Left)],
        more: false,
    };
    if let Err(error) = send_frame(&mut control_sender, &departure).await {
        warn!(peer_addr = %addr, error = error.as_chain(), "cannot announce the departure in front of the drain marker");
        return WriterEnd::Unacknowledged(Some(ConnectionLoss::TransportSendFailed));
    }
    if let Err(error) = send_frame(&mut control_sender, &Frame::Drained { data_streams }).await {
        warn!(peer_addr = %addr, error = error.as_chain(), "cannot send the drain marker");
        return WriterEnd::Unacknowledged(Some(ConnectionLoss::TransportSendFailed));
    }
    match drain_ack_rx.await {
        Ok(Ok(())) => WriterEnd::Acknowledged,

        Ok(Err(loss)) => {
            warn!(peer_addr = %addr, "connection ended before the drain was acknowledged");
            WriterEnd::Unacknowledged(loss)
        }

        Err(_) => {
            warn!(peer_addr = %addr, "connection ended before the drain was acknowledged");
            WriterEnd::Unacknowledged(None)
        }
    }
}

/// `Ok` once the queue is closed and everything dequeued has reached the transport, handing the
/// sender back. The reservation is released on dequeue, before the send, else an abort leaks a
/// slot.
async fn write_frames<S>(
    mut frame_sender: S,
    outbound_rx: OutboundRx,
    quota: Quota,
    addr: SocketAddr,
    max_frame_size: usize,
    version: u16,
    mut snapshot_rx: Option<tokio::sync::watch::Receiver<Option<Arc<Snapshot>>>>,
) -> Result<S, WriterEnd>
where
    S: FrameSender,
{
    let mut outbound_rx = outbound_rx.lock_owned().await;
    let mut buffer = Vec::new();
    let mut encoded = Vec::<Vec<u8>>::new();
    let mut in_flight_batch = Vec::new();

    // Read the slot through borrow_and_update here and after every change, else a snapshot
    // replaced between the change and the read is written twice.
    let initial = snapshot_rx
        .as_mut()
        .and_then(|snapshot_rx| snapshot_rx.borrow_and_update().clone());
    if let Some(snapshot) = initial {
        buffer = write_snapshot(&mut frame_sender, &snapshot, buffer, addr, max_frame_size).await?;
    }

    loop {
        let frame = select! {
            frame = outbound_rx.recv() => frame,

            snapshot = snapshot_changed(&mut snapshot_rx) => {
                if let Some(snapshot) = snapshot {
                    buffer = write_snapshot(
                        &mut frame_sender,
                        &snapshot,
                        buffer,
                        addr,
                        max_frame_size,
                    )
                    .await?;
                }
                continue;
            }
        };
        let Some(frame) = frame else {
            return Ok(frame_sender);
        };
        let mut next = Some(frame);
        let mut used = 0;
        let mut batched_len = 0;
        while let Some(frame) = next.take() {
            let mut in_flight = InFlightFrame::new(frame, addr);
            if in_flight.frame().is_counted() {
                quota.unreserve();
            }

            if encoded.len() == used {
                encoded.push(Vec::new());
            }
            let slot = used;
            match in_flight.frame().encode_for(
                mem::take(&mut encoded[slot]),
                version,
                max_frame_size,
            ) {
                Ok(bytes) => {
                    // An oversize frame must never reach the transport: the receiver's refusal
                    // kills the connection!
                    if bytes.len() > max_frame_size {
                        in_flight.discard_oversize();
                    } else {
                        batched_len += bytes.len();
                        used += 1;
                        in_flight_batch.push(in_flight);
                    }
                    encoded[slot] = bytes;
                }

                Err(error) => in_flight.discard_unencodable(&error),
            }

            if used < BATCH_FRAMES && batched_len < BATCH_LEN {
                next = outbound_rx.try_recv();
            }
        }
        if used == 0 {
            continue;
        }

        if let Err(error) = frame_sender.send_batch(&encoded[..used]).await {
            warn!(peer_addr = %addr, error = error.as_chain(), "connection lost");
            return Err(WriterEnd::ConnectionLost(Some(
                ConnectionLoss::TransportSendFailed,
            )));
        }
        for mut in_flight in in_flight_batch.drain(..) {
            in_flight.disarm();
        }
    }
}

async fn snapshot_changed(
    snapshot_rx: &mut Option<tokio::sync::watch::Receiver<Option<Arc<Snapshot>>>>,
) -> Option<Arc<Snapshot>> {
    let Some(snapshot_rx) = snapshot_rx else {
        return pending().await;
    };
    if snapshot_rx.changed().await.is_err() {
        return pending().await;
    }
    snapshot_rx.borrow_and_update().clone()
}

/// Every chunk goes out back to back from this one writer, else a snapshot is not contiguous.
async fn write_snapshot<S>(
    frame_sender: &mut S,
    snapshot: &Arc<Snapshot>,
    mut buffer: Vec<u8>,
    addr: SocketAddr,
    max_frame_size: usize,
) -> Result<Vec<u8>, WriterEnd>
where
    S: FrameSender,
{
    let snapshot = receptionist::fit(snapshot, max_frame_size);
    for frame in &snapshot.frames {
        buffer = match frame.encode_into(buffer) {
            Ok(bytes) => bytes,

            Err(error) => {
                warn!(peer_addr = %addr, error = error.as_chain(), "cannot encode registrations chunk");
                buffer = Vec::new();
                continue;
            }
        };
        if buffer.len() > max_frame_size {
            warn!(peer_addr = %addr, len = buffer.len(), max_frame_size, "dropping an oversize registrations chunk");
            continue;
        }
        if let Err(error) = frame_sender.send(&buffer).await {
            warn!(peer_addr = %addr, error = error.as_chain(), "connection lost");
            return Err(WriterEnd::ConnectionLost(Some(
                ConnectionLoss::TransportSendFailed,
            )));
        }
    }
    Ok(buffer)
}

/// A failed writer task counts as a lost connection.
fn writer_result<S>(
    joined: Result<Result<Option<S>, WriterEnd>, JoinError>,
    addr: SocketAddr,
) -> Result<Option<S>, WriterEnd> {
    joined.unwrap_or_else(|error| {
        error!(peer_addr = %addr, error = error.as_chain(), "stream writer failed");
        Err(WriterEnd::ConnectionLost(None))
    })
}

/// A member's address is retried forever: downing, not the attempt count, settles its fate.
async fn backoff_or_give_up(endpoint: &EndpointInner, addr: SocketAddr, attempts: u32) -> bool {
    if !endpoint.membership().has_up_member_at(addr)
        && attempts >= endpoint.config().max_connect_attempts.get()
    {
        warn!(peer_addr = %addr, "giving up connecting to node");
        return false;
    }

    let backoff = sleep(endpoint.reconnect_backoff(attempts));
    if endpoint.leaving() {
        let mut state_rx = endpoint.state_rx();
        select! {
            () = backoff => {}
            _ = state_rx.wait_for(|state| !state.up().any(|member| member.addr() == addr)) => {}
        }
    } else {
        let mut leave_rx = endpoint.leave_rx();
        select! {
            () = backoff => {}
            _ = leave_rx.wait_for(|leaving| *leaving) => {}
        }
    }
    true
}

/// Each delivery holds the peer's gate and rechecks the tombstone, in arrival order.
async fn read_frames<R>(
    mut frame_receiver: R,
    peer: NodeId,
    version: u16,
    liveness: PeerLiveness,
    endpoint: &'static EndpointInner,
) -> ReadEnd
where
    R: FrameReceiver,
{
    let mut assembler = Assembler::default();

    loop {
        let bytes = match frame_receiver.recv().await {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                debug!(%peer, "connection closed by peer");
                return ReadEnd::Closed;
            }
            Err(error @ TransportError::FrameTooLarge { .. }) => {
                warn!(%peer, error = error.as_chain(), "closing connection, oversize frame");
                return ReadEnd::Poisoned(Some(ConnectionLoss::OversizeFrame));
            }
            Err(error) => {
                debug!(%peer, error = error.as_chain(), "connection lost");
                return ReadEnd::Poisoned(Some(ConnectionLoss::StreamFailed));
            }
        };

        let frame = match Frame::decode_for(bytes, version) {
            Ok(frame) => frame,
            Err(error) => {
                warn!(%peer, error = error.as_chain(), "closing connection, cannot decode frame");
                return ReadEnd::Poisoned(Some(ConnectionLoss::DecodeFailure));
            }
        };

        liveness.record_heartbeat();

        // Handle gossip before entering the gate: its merge may run a node death, which
        // write-locks a gate!
        if let Frame::Gossip { members, .. } = &frame {
            membership::on_gossip(endpoint, members);
            if !endpoint.delivers_from(peer) && !endpoint.leaving() {
                debug!(%peer, "closing connection to a dead node incarnation");
                return ReadEnd::Poisoned(None);
            }
            continue;
        }

        // Enter the gate before checking delivers_from, else a node death slips in between!
        let _guard = liveness.enter();
        if !endpoint.delivers_from(peer) {
            // A leaving node still awaits the drain's acknowledgment, but delivers nothing!
            match frame {
                Frame::DrainAck if endpoint.leaving() => return ReadEnd::DrainAcknowledged,

                _ if endpoint.leaving() => {
                    debug!(%peer, "dropping a frame of a dead node incarnation while leaving");
                    continue;
                }

                _ => {
                    debug!(%peer, "closing connection to a dead node incarnation");
                    return ReadEnd::Poisoned(None);
                }
            }
        }

        match frame {
            Frame::Message {
                target,
                reply_tags,
                schema_version,
                payload,
                trace,
            } => {
                if let Err(error) = endpoint.registry().deliver(
                    target,
                    schema_version,
                    &payload,
                    endpoint.codec(),
                    trace,
                ) {
                    warn!(%peer, actor_id = %target, error = error.as_chain(), "dead letter");
                    reply::on_undeliverable(endpoint, peer, &reply_tags);
                }
            }

            Frame::Multicast {
                targets,
                schema_version,
                payload,
                trace,
            } => {
                if targets.is_empty() {
                    warn!(%peer, "skipping a multicast without targets");
                }
                for target in targets {
                    if let Err(error) = endpoint.registry().deliver(
                        target,
                        schema_version,
                        &payload,
                        endpoint.codec(),
                        trace.clone(),
                    ) {
                        warn!(%peer, actor_id = %target, error = error.as_chain(), "dead letter");
                    }
                }
            }

            Frame::Watch { target, watcher } => watch::on_watch(endpoint, peer, target, watcher),

            Frame::Unwatch { target, watcher } => {
                watch::on_unwatch(endpoint, peer, target, watcher)
            }

            Frame::Terminated { target, watcher } => {
                watch::on_terminated(endpoint, peer, target, watcher)
            }

            Frame::Reply {
                asker,
                nonce,
                recipient: _,
                reply_tags,
                schema_version,
                payload,
                trace,
            } => reply::on_reply(
                endpoint,
                peer,
                asker,
                nonce,
                &reply_tags,
                schema_version,
                &payload,
                trace,
            ),

            Frame::ReplyDropped {
                asker,
                nonce,
                recipient: _,
            } => reply::on_reply_dropped(endpoint, peer, asker, nonce),

            Frame::ReplyCanceled { nonce, stream: _ } => {
                reply::on_reply_canceled(endpoint, peer, nonce)
            }

            Frame::Gossip { .. } => unreachable!("gossip is handled before the gate"),

            // Forwarded by the next membership tick, not here.
            Frame::Reachability { observations } => endpoint.merge_reachability(&observations),

            Frame::Registrations {
                version,
                chunk,
                chunks,
                groups,
            } => receptionist::on_registrations(
                endpoint,
                peer,
                &mut assembler,
                version,
                chunk,
                chunks,
                groups,
            ),

            Frame::Drained { data_streams } => return ReadEnd::Drained(data_streams),

            Frame::DrainAck => return ReadEnd::DrainAcknowledged,

            Frame::Handshake(_) | Frame::Refused { .. } => {
                warn!(%peer, "closing connection, unexpected establishment frame");
                return ReadEnd::Poisoned(Some(ConnectionLoss::UnexpectedFrame));
            }
        }
    }
}

/// No Up check on the dial side; whether this node may connect as a member is the responder's
/// decision.
fn admit_outbound(
    greeting: &Greeting,
    dialed: SocketAddr,
    identity: Option<PeerIdentity>,
    endpoint: &EndpointInner,
) -> Result<PeerLiveness, ConnectError> {
    if endpoint.downed() {
        return Err(ConnectError::SelfDowned);
    }
    check_dialed(greeting, dialed, identity, endpoint)?;
    endpoint.record_peer(
        greeting.node,
        greeting.app_version.clone(),
        greeting.max_frame_size,
    );

    Ok(endpoint.track_liveness(greeting.node))
}

fn check_dialed(
    greeting: &Greeting,
    dialed: SocketAddr,
    identity: Option<PeerIdentity>,
    endpoint: &EndpointInner,
) -> Result<(), ConnectError> {
    let peer = greeting.node;
    let cluster = greeting.cluster;
    if peer.addr() != dialed {
        return Err(ConnectError::AddressMismatch {
            advertised: peer.addr(),
            dialed,
        });
    }
    if !identity_binds(peer, identity) {
        return Err(ConnectError::Identity);
    }
    if greeting.codec != endpoint.codec().name() {
        error!(%peer, codec = greeting.codec, this_codec = endpoint.codec().name(), "refusing connection, another payload codec");
        return Err(ConnectError::CodecMismatch {
            ours: endpoint.codec().name(),
            theirs: greeting.codec.clone(),
        });
    }
    if let Some(this_cluster) = endpoint.effective_cluster()
        && let Some(cluster) = cluster
        && cluster != this_cluster
    {
        error!(%peer, %cluster, %this_cluster, "refusing connection, a member of another cluster");
        endpoint.sight_cluster(peer.addr(), Some(cluster));
        return Err(ConnectError::ForeignCluster(cluster));
    }
    if endpoint.membership().is_down(peer) {
        return Err(ConnectError::Dead);
    }
    Ok(())
}

fn identity_binds(peer: NodeId, identity: Option<PeerIdentity>) -> bool {
    identity.is_none_or(|identity| {
        let addrs = identity
            .uris
            .iter()
            .map(String::as_str)
            .filter_map(tellus_uri_addr)
            .collect::<Vec<_>>();
        if addrs.is_empty() {
            identity.ip_addresses.contains(&peer.addr().ip())
        } else {
            addrs.contains(&peer.addr())
        }
    })
}

fn tellus_uri_addr(uri: &str) -> Option<SocketAddr> {
    let (scheme, addr) = uri.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("tellus") {
        return None;
    }

    addr.parse::<SocketAddr>()
        .inspect_err(|error| {
            warn!(
                uri,
                error = error.as_chain(),
                "ignoring tellus URI, not an IP address and port"
            )
        })
        .ok()
}

async fn run_join<T>(
    transport: Arc<T>,
    request: JoinRequest,
    admission_possible: Arc<AtomicBool>,
    endpoint: &'static EndpointInner,
) where
    T: Transport,
{
    let JoinRequest {
        addr,
        mut result_tx,
        mut abandon_rx,
    } = request;
    if result_tx.is_closed() {
        debug!(seed_addr = %addr, "dropping join request, its caller is gone");
        return;
    }
    if abandon_rx
        .as_mut()
        .is_some_and(|abandon_rx| abandon_rx.try_recv() != Err(TryRecvError::Empty))
    {
        debug!(seed_addr = %addr, "dropping join request, its caller abandoned it");
        let _ = result_tx.send(Err(ConnectError::Abandoned));
        return;
    }

    if !endpoint.enter_join() {
        let _ = result_tx.send(Err(ConnectError::SelfDowned));
        return;
    }
    let result = try_join(
        transport.as_ref(),
        addr,
        &mut result_tx,
        abandon_rx,
        &admission_possible,
        endpoint,
    )
    .await;
    let result = endpoint.finish_join(addr, result);
    let _ = result_tx.send(result);
}

/// Cancelable until the Join handshake is sent; afterward the peer may already count this node,
/// so the attempt must finish.
async fn try_join<T>(
    transport: &T,
    addr: SocketAddr,
    result_tx: &mut oneshot::Sender<Result<(), ConnectError>>,
    abandon_rx: Option<oneshot::Receiver<()>>,
    admission_possible: &AtomicBool,
    endpoint: &'static EndpointInner,
) -> Result<(), ConnectError>
where
    T: Transport,
{
    let abandoned = async {
        match abandon_rx {
            Some(abandon_rx) => {
                let _ = abandon_rx.await;
            }

            None => pending().await,
        }
    };
    let connected = select! {
        connected = transport.connect(addr, endpoint.config().max_frame_size.get()) => connected?,

        () = result_tx.closed() => return Err(ConnectError::Abandoned),

        () = abandoned => return Err(ConnectError::Abandoned),
    };

    admission_possible.store(true, Ordering::Release);
    complete_join::<T>(connected, addr, endpoint)
        .await
        .inspect_err(|error| {
            if error.leaves_join_ambiguous() {
                endpoint.record_ambiguous_join(addr);
            }
        })
}

async fn complete_join<T>(
    connected: ConnectedControl<T::Connection>,
    addr: SocketAddr,
    endpoint: &'static EndpointInner,
) -> Result<(), ConnectError>
where
    T: Transport,
{
    let ConnectedControl {
        connection,
        mut control_tx,
        control_rx: mut frame_receiver,
    } = connected;

    let greeting = exchange_handshakes(
        &mut control_tx,
        &mut frame_receiver,
        handshake(endpoint, HandshakeIntent::Join),
        endpoint.config().heartbeat_interval,
    )
    .await?;
    let peer = greeting.node;

    check_dialed(&greeting, addr, connection.peer_identity(), endpoint).inspect_err(|error| {
        if matches!(error, ConnectError::Identity) {
            warn!(%peer, "refusing join, certificate does not cover the advertised address");
        }
    })?;
    let cluster = greeting.cluster.ok_or(ConnectError::NoClusterId)?;
    endpoint.record_peer(peer, greeting.app_version, greeting.max_frame_size);

    // The answer proves a cluster admitted this node, whether or not its snapshot arrives.
    endpoint.pin_cluster(addr, cluster);

    let max_members = MAX_SNAPSHOT_MEMBERS
        .saturating_add(membership::max_fences(endpoint.config().down_watermarks));
    let members = timeout(endpoint.config().heartbeat_interval, async {
        let mut members = Vec::new();
        loop {
            let frame = frame_receiver
                .recv()
                .await?
                .ok_or(ConnectError::Closed)
                .and_then(|bytes| Frame::from_bytes(bytes).map_err(ConnectError::from))?;

            match frame {
                Frame::Gossip {
                    members: page,
                    more,
                } => {
                    members.extend(page);
                    if members.len() > max_members {
                        return Err(ConnectError::SnapshotTooLarge(max_members));
                    }
                    if !more {
                        return Ok(members);
                    }
                }

                Frame::Refused { reason } => return Err(ConnectError::Refused(reason)),

                _ => return Err(ConnectError::NotAHandshake),
            }
        }
    })
    .await
    .map_err(|_| ConnectError::HandshakeTimeout)??;

    // Applied as one snapshot: a connection lost mid stream must leave no fragment behind.
    endpoint.commit_cluster(cluster);
    membership::on_gossip(endpoint, &members);
    Ok(())
}

async fn run_probe<T>(transport: Arc<T>, request: ProbeRequest, endpoint: &'static EndpointInner)
where
    T: Transport,
{
    let ProbeRequest {
        addr,
        mut result_tx,
    } = request;
    let result = probe(transport.as_ref(), addr, &mut result_tx, endpoint).await;
    let _ = result_tx.send(result);
}

/// Returning drops the connection, which is the close the answering side waits for.
async fn probe<T>(
    transport: &T,
    addr: SocketAddr,
    result_tx: &mut oneshot::Sender<Result<Option<ClusterId>, ConnectError>>,
    endpoint: &'static EndpointInner,
) -> Result<Option<ClusterId>, ConnectError>
where
    T: Transport,
{
    let connected = select! {
        connected = transport.connect(addr, endpoint.config().max_frame_size.get()) => connected?,

        () = result_tx.closed() => return Err(ConnectError::Abandoned),
    };
    let ConnectedControl {
        connection,
        mut control_tx,
        control_rx: mut frame_receiver,
    } = connected;

    let Greeting {
        node: peer,
        cluster,
        ..
    } = exchange_handshakes(
        &mut control_tx,
        &mut frame_receiver,
        handshake(endpoint, HandshakeIntent::Probe),
        endpoint.config().heartbeat_interval,
    )
    .await?;
    if peer.addr() != addr {
        return Err(ConnectError::AddressMismatch {
            advertised: peer.addr(),
            dialed: addr,
        });
    }
    if !identity_binds(peer, connection.peer_identity()) {
        return Err(ConnectError::Identity);
    }
    Ok(cluster)
}

/// Carries the effective cluster ID, so a pinned joiner is refused by any other cluster.
fn handshake(endpoint: &EndpointInner, intent: HandshakeIntent) -> HandshakeV2 {
    HandshakeV2 {
        node: endpoint.node(),
        intent,
        cluster: endpoint.effective_cluster(),
        codec: endpoint.codec().name().to_string(),
        app_version: endpoint
            .config()
            .app_version
            .as_ref()
            .map(ToString::to_string),
        max_frame_size: u64::try_from(endpoint.config().max_frame_size.get()).unwrap_or(u64::MAX),
    }
}

async fn send_handshake<S>(
    frame_sender: &mut S,
    handshake: HandshakeV2,
) -> Result<(), TransportError>
where
    S: FrameSender,
{
    send_frame(frame_sender, &Frame::Handshake(Handshake::new(handshake))).await
}

/// Returning drops the connection, which discards the answer before the transport flushed it;
/// the peer's own close proves it read the answer.
async fn answer_and_close<S, R>(
    frame_sender: &mut S,
    frame_receiver: &mut R,
    answer: Result<Vec<u8>, postcard::Error>,
) where
    S: FrameSender,
    R: FrameReceiver,
{
    let sent = match answer {
        Ok(answer) => frame_sender.send(&answer).await,
        Err(error) => Err(TransportError::other(error)),
    };

    match sent {
        Ok(()) => {
            let _ = frame_receiver.recv().await;
        }

        Err(error) => debug!(error = error.as_chain(), "cannot answer before closing"),
    }
}

async fn send_frame<S>(frame_sender: &mut S, frame: &Frame<'_>) -> Result<(), TransportError>
where
    S: FrameSender,
{
    let bytes = frame
        .encode_into(Vec::new())
        .map_err(TransportError::other)?;
    frame_sender.send(&bytes).await
}

/// The envelope is negotiated before the body is read, since only the negotiated version says
/// which schema the body has.
async fn recv_handshake<R>(frame_receiver: &mut R) -> Result<Greeting, ConnectError>
where
    R: FrameReceiver,
{
    let bytes = frame_receiver.recv().await?.ok_or(ConnectError::Closed)?;

    let Some(envelope) = HandshakeEnvelope::decode(bytes)? else {
        return match Frame::from_bytes(bytes)? {
            Frame::Refused { reason } => Err(ConnectError::Refused(reason)),
            _ => Err(ConnectError::NotAHandshake),
        };
    };
    let version = HandshakeEnvelope::this_build().negotiate(envelope)?;
    let body = HandshakeV2::decode(bytes)?;
    body.validate()?;
    let HandshakeV2 {
        node,
        intent,
        cluster,
        codec,
        app_version,
        max_frame_size,
    } = body;
    let app_version = app_version
        .map(|app_version| {
            Version::parse(&app_version).map_err(|_| HandshakeError::AppVersion(app_version))
        })
        .transpose()?;
    Ok(Greeting {
        version,
        node,
        intent,
        cluster,
        codec,
        app_version,
        max_frame_size: usize::try_from(max_frame_size).unwrap_or(usize::MAX),
    })
}

fn drain_dead_letters(outbound_rx: OutboundRx, addr: SocketAddr) {
    let Some(outbound_rx) = Arc::into_inner(outbound_rx) else {
        error!(peer_addr = %addr, "a stream writer outlived its lane");
        debug_assert!(false, "a stream writer outlived its lane");
        return;
    };
    for frame in outbound_rx.into_inner().close_and_drain() {
        dead_letter(frame, addr, FrameDrop::LaneClosed);
    }
}

fn dead_letter(frame: Frame<'static>, addr: SocketAddr, drop: FrameDrop) {
    metric::frame_dropped(drop);
    discard_reply_tags(&frame);

    let reason = match drop {
        FrameDrop::LaneClosed => "node unreachable",
        FrameDrop::InFlight => "frame never reached the transport",
        FrameDrop::Oversize => "frame exceeds the maximum frame size",
        FrameDrop::NotEncodable => "frame cannot be encoded",
    };
    for target in delivered_targets(&frame) {
        #[cfg(test)]
        lock(&DEAD_LETTERS).insert(*target);
        warn!(actor_id = %target, peer_addr = %addr, reason, "dead letter");
    }
}

fn oversize_dead_letter(frame: &Frame<'_>, addr: SocketAddr) {
    metric::frame_dropped(FrameDrop::Oversize);
    let targets = delivered_targets(frame);
    if targets.is_empty() {
        warn!(peer_addr = %addr, "dropping a frame exceeding the maximum frame size");
    }
    for target in targets {
        warn!(actor_id = %target, peer_addr = %addr, "dead letter, frame exceeds the maximum frame size");
    }
}

/// The actors a frame carries a message to, empty for every other frame.
fn delivered_targets<'a>(frame: &'a Frame<'_>) -> &'a [ActorId] {
    match frame {
        Frame::Message { target, .. } => slice::from_ref(target),

        Frame::Multicast { targets, .. } => targets,

        _ => &[],
    }
}

/// A request or reply dropped here never reaches its peer, so the reply destinations it carries
/// are released now, not on timeout.
fn discard_reply_tags(frame: &Frame<'_>) {
    if let Frame::Message { reply_tags, .. } | Frame::Reply { reply_tags, .. } = frame {
        reply::discard_replies(reply_tags);
    }
}

/// Aborting a sibling writer drops this guard, giving locally lost frames the same cleanup as a
/// send error.
struct InFlightFrame {
    frame: Option<Frame<'static>>,
    addr: SocketAddr,
}

impl InFlightFrame {
    fn new(frame: Frame<'static>, addr: SocketAddr) -> Self {
        Self {
            frame: Some(frame),
            addr,
        }
    }

    fn frame(&self) -> &Frame<'static> {
        self.frame.as_ref().expect("in-flight frame is armed")
    }

    fn discard_oversize(&mut self) {
        let frame = self.frame.take().expect("in-flight frame is armed");
        oversize_dead_letter(&frame, self.addr);
        discard_reply_tags(&frame);
    }

    fn discard_unencodable(&mut self, error: &postcard::Error) {
        let frame = self.frame.take().expect("in-flight frame is armed");
        metric::frame_dropped(FrameDrop::NotEncodable);
        warn!(peer_addr = %self.addr, error = error.as_chain(), "dead letter, frame cannot be encoded");
        discard_reply_tags(&frame);
    }

    fn disarm(&mut self) {
        self.frame = None;
    }
}

impl Drop for InFlightFrame {
    fn drop(&mut self) {
        if let Some(frame) = self.frame.take() {
            dead_letter(frame, self.addr, FrameDrop::InFlight);
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "traces")]
    use crate::traces::TRAILER_LEN;
    use crate::{
        ActorId, Backoff, Incoming, MailboxCapacity, ReplyTo, SchemaVersion,
        actor_ref::SelfRef,
        channel,
        cluster::{
            bootstrap::{self, BootstrapConfig, FixedSeeds, SeedDiscovery},
            codec::{Codec, CodecError},
            discovery::{KeyKind, WireKey},
            endpoint::{self, EndpointConfig, EndpointInner, FormError, MemberAdmission},
            formation::JoinOutcome,
            frame::{
                Frame, Handshake, HandshakeEnvelope, HandshakeError, HandshakeIntent, HandshakeV2,
                MIN_FRAME_SIZE, RefusalReason,
                synthetic::{self, Body, HandshakeV4},
            },
            membership::{self, JoinRound, Member, MemberState, Membership},
            node::{ClusterId, NodeId},
            peer::{
                Admission, BATCH_FRAMES, ConnectError, DEAD_LETTERS, DialRequest, DrainAnswer,
                Greeting, JoinRequest, LeaveSignals, MAX_SNAPSHOT_MEMBERS, ReadEnd, WriterEnd,
                admit_inbound, admit_outbound, check_dialed, dead_letter, dial_loop,
                exchange_handshakes, identity_binds, join_loop, probe_loop, read_frames,
                recv_handshake, run_accepted, write_frames, write_streams,
            },
            receptionist::{self, WireGroup},
            reply::{self, Nonce},
            schema::Schema,
            state::ForeignCluster,
            transport::{
                ConnectedControl, Connection, FrameReceiver, FrameSender, PeerIdentity, Transport,
                TransportError,
            },
        },
        mailbox::{Envelope, Mailbox},
        metric::{ConnectionLoss, DeathCause, FrameDrop},
        quota::Quota,
        sync::lock,
        traces::Trace,
        watch::WatcherRegistration,
    };
    #[cfg(feature = "metrics")]
    use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
    use semver::Version;
    use serde::{Deserialize, Serialize};
    #[cfg(feature = "metrics")]
    use std::mem;
    use std::{
        assert_matches,
        borrow::Cow,
        collections::{BTreeSet, HashSet, VecDeque},
        future::pending,
        io, iter,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        num::{NonZeroU32, NonZeroUsize},
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
            mpsc,
        },
        thread,
        time::{self, Duration},
    };
    use tokio::{
        select,
        sync::{
            Notify,
            mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
            oneshot,
        },
        task::{self, JoinHandle},
        time::{sleep, timeout},
    };

    static NOT_LEAVING: AtomicBool = AtomicBool::new(false);
    static LEAVING: AtomicBool = AtomicBool::new(true);
    static DECODE_PANICKED: AtomicBool = AtomicBool::new(false);
    static GATE_DECODE_STARTED: AtomicBool = AtomicBool::new(false);
    static GATE_DECODE_RELEASED: AtomicBool = AtomicBool::new(false);
    #[cfg(feature = "__internal")]
    static TEARDOWN_DECODE_STARTED: [AtomicBool; 2] =
        [AtomicBool::new(false), AtomicBool::new(false)];
    #[cfg(feature = "__internal")]
    static TEARDOWN_DECODE_RELEASED: [AtomicBool; 2] =
        [AtomicBool::new(false), AtomicBool::new(false)];
    #[cfg(feature = "__internal")]
    static HELD_SEND_ARMED: AtomicBool = AtomicBool::new(false);
    #[cfg(feature = "__internal")]
    static HELD_SEND_STARTED: AtomicBool = AtomicBool::new(false);
    #[cfg(feature = "__internal")]
    static HELD_SEND_RELEASED: AtomicBool = AtomicBool::new(false);

    struct FakeReceiver {
        frames: VecDeque<Vec<u8>>,
        current: Vec<u8>,
    }

    impl FakeReceiver {
        fn new(frames: impl IntoIterator<Item = Vec<u8>>) -> Self {
            Self {
                frames: frames.into_iter().collect(),
                current: Vec::new(),
            }
        }
    }

    impl FrameReceiver for FakeReceiver {
        async fn recv(&mut self) -> Result<Option<&[u8]>, TransportError> {
            match self.frames.pop_front() {
                Some(frame) => {
                    self.current = frame;
                    Ok(Some(&self.current))
                }

                None => Ok(None),
            }
        }
    }

    struct FailingReceiver;

    impl FrameReceiver for FailingReceiver {
        async fn recv(&mut self) -> Result<Option<&[u8]>, TransportError> {
            Err(TransportError::FrameTooLarge { len: 2, max: 1 })
        }
    }

    #[tokio::test]
    async fn only_a_finished_stream_ends_quietly() {
        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        let peer = peer();
        let liveness = endpoint.track_liveness(peer);

        let finished =
            read_frames(FakeReceiver::new([]), peer, 3, liveness.clone(), endpoint).await;
        assert!(matches!(finished, ReadEnd::Closed));

        let failed = read_frames(FailingReceiver, peer, 3, liveness, endpoint).await;
        assert!(matches!(failed, ReadEnd::Poisoned(_)));
    }

    /// A multicast is delivered to each target in turn: a target which cannot take it is a dead
    /// letter of its own and spares the targets after it, and one without targets is skipped
    /// rather than closing the connection.
    #[tokio::test]
    async fn a_multicast_is_delivered_to_each_target() {
        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        let peer = peer();
        let (first, first_mailbox) =
            SelfRef::<u64>::new(ActorId::new(), MailboxCapacity::Unbounded);
        let (second, second_mailbox) =
            SelfRef::<u64>::new(ActorId::new(), MailboxCapacity::Unbounded);
        endpoint.registry().bind(first.actor_ref());
        endpoint.registry().bind(second.actor_ref());
        let payload = endpoint.codec().encode(&42_u64).expect("encodes");
        let frames = [
            Frame::Multicast {
                targets: vec![
                    first.actor_ref().actor_id(),
                    ActorId::new(),
                    second.actor_ref().actor_id(),
                ],
                schema_version: SchemaVersion::new(0),
                payload: Cow::Borrowed(&payload),
                trace: Trace::default(),
            },
            Frame::Multicast {
                targets: Vec::new(),
                schema_version: SchemaVersion::new(0),
                payload: Cow::Borrowed(&payload),
                trace: Trace::default(),
            },
            Frame::Multicast {
                targets: vec![second.actor_ref().actor_id()],
                schema_version: SchemaVersion::new(0),
                payload: Cow::Borrowed(&payload),
                trace: Trace::default(),
            },
        ]
        .map(|frame| frame.encode_into(Vec::new()).expect("frame encodes"));

        let end = read_frames(
            FakeReceiver::new(frames),
            peer,
            3,
            endpoint.track_liveness(peer),
            endpoint,
        )
        .await;

        assert!(matches!(end, ReadEnd::Closed));
        let received = |mailbox: Mailbox<u64>| {
            mailbox
                .split()
                .0
                .close_and_drain()
                .map(|envelope| envelope.incoming)
                .filter_map(|incoming| match incoming {
                    Incoming::Message(message) => Some(message),
                    Incoming::Terminated(_) => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(received(first_mailbox), [42]);
        assert_eq!(received(second_mailbox), [42, 42]);
    }

    /// Once a peer's death has closed the delivery gate, a leaving node still takes the peer's
    /// `DrainAck` for its own drain, also behind gossip of the dead incarnation, while every other
    /// frame of that peer is dropped, so nothing arrives behind the synthesized signal. A node
    /// which is not leaving closes the connection.
    #[tokio::test]
    async fn a_leaving_node_takes_a_drain_ack_past_a_closed_gate() {
        for leaving in [true, false] {
            let endpoint = formed(1);
            let peer = NodeId::new(addr(2));
            endpoint.update(|membership, _| membership.add_up(peer));
            let mut recipient = Recipient::watching(endpoint, peer, ActorId::new());
            endpoint.node_death(peer, DeathCause::Manual);
            if leaving {
                endpoint.leave().await.expect("a departure");
            }
            let gossip = Frame::Gossip {
                members: Vec::new(),
                more: false,
            };
            let frames = [
                message(endpoint, recipient.id(), 1),
                gossip,
                Frame::DrainAck,
            ]
            .map(|frame| frame.encode_into(Vec::new()).expect("frame encodes"));

            let end = read_frames(
                FakeReceiver::new(frames),
                peer,
                3,
                endpoint.track_liveness(peer),
                endpoint,
            )
            .await;

            if leaving {
                assert!(matches!(end, ReadEnd::DrainAcknowledged));
            } else {
                assert!(matches!(end, ReadEnd::Poisoned(_)));
            }
            assert_eq!(recipient.received(), [None]);
        }
    }

    /// A message whose decode panics is a dead letter like one which does not decode: the reader
    /// goes on with the next frame.
    #[tokio::test]
    async fn a_panicking_message_decode_does_not_end_the_reader() {
        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        let peer = peer();
        let (first, _first_mailbox) =
            SelfRef::<PanicsWhenDecoded>::new(ActorId::new(), MailboxCapacity::Unbounded);
        let (second, second_mailbox) =
            SelfRef::<u64>::new(ActorId::new(), MailboxCapacity::Unbounded);
        endpoint.registry().bind(first.actor_ref());
        endpoint.registry().bind(second.actor_ref());
        let frames = [first.actor_ref().actor_id(), second.actor_ref().actor_id()]
            .map(|target| message(endpoint, target, 42))
            .map(|frame| frame.encode_into(Vec::new()).expect("frame encodes"));

        let end = read_frames(
            FakeReceiver::new(frames),
            peer,
            3,
            endpoint.track_liveness(peer),
            endpoint,
        )
        .await;

        assert!(matches!(end, ReadEnd::Closed));
        assert!(DECODE_PANICKED.load(Ordering::Relaxed));
        let received = second_mailbox
            .split()
            .0
            .close_and_drain()
            .map(|envelope| envelope.incoming)
            .filter_map(|incoming| match incoming {
                Incoming::Message(message) => Some(message),
                Incoming::Terminated(_) => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(received, [42]);
    }

    #[derive(Serialize, Deserialize)]
    struct PanicsWhenDecoded;

    impl Schema for PanicsWhenDecoded {
        fn decode(_: Codec, _: SchemaVersion, _: &[u8]) -> Result<Self, CodecError> {
            DECODE_PANICKED.store(true, Ordering::Relaxed);
            panic!("message decode bug")
        }
    }

    /// A reply which never reaches the transport releases the reply destinations it carries here,
    /// since the node it was meant for cannot answer them.
    #[test]
    fn a_dead_lettered_reply_releases_its_reply_destinations() {
        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        let reply_to = ReplyTo::<u64>::new(|_, _| ());
        let (payload, reply_tags) = endpoint::with_current(endpoint, || {
            reply::record_minted(|| endpoint.codec().encode(&reply_to))
        });
        assert_eq!(endpoint.pending_replies().len(), 1);

        endpoint::with_current(endpoint, || {
            dead_letter(
                Frame::Reply {
                    asker: NodeId::new("127.0.0.1:2".parse().expect("valid address")),
                    nonce: Nonce::first(),
                    recipient: None,
                    reply_tags,
                    schema_version: SchemaVersion::new(0),
                    payload: Cow::Owned(payload.expect("the destination is serialized")),
                    trace: Trace::default(),
                },
                "127.0.0.1:2".parse().expect("valid address"),
                FrameDrop::LaneClosed,
            );
        });

        assert_eq!(endpoint.pending_replies().len(), 0);
    }

    /// A multicast which never reaches the transport is a dead letter for every target it names,
    /// and one dropped frame.
    #[test]
    fn a_dead_lettered_multicast_names_every_target() {
        #[cfg(feature = "metrics")]
        let recorder = DebuggingRecorder::new();
        #[cfg(feature = "metrics")]
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let targets = [ActorId::new(), ActorId::new()];

        dead_letter(
            Frame::Multicast {
                targets: targets.to_vec(),
                schema_version: SchemaVersion::new(0),
                payload: Cow::Borrowed(&[]),
                trace: Trace::default(),
            },
            "127.0.0.1:1234".parse().expect("valid address"),
            FrameDrop::LaneClosed,
        );

        for target in targets {
            assert!(lock(&DEAD_LETTERS).remove(&target));
        }
        #[cfg(feature = "metrics")]
        {
            let dropped = recorder
                .snapshotter()
                .snapshot()
                .into_vec()
                .into_iter()
                .filter(|(key, ..)| key.key().name() == "tellus_cluster_frames_dropped_total")
                .map(|(key, _, _, value)| (key.key().labels().next().cloned(), value))
                .collect::<Vec<_>>();
            assert_eq!(
                dropped,
                [(
                    Some(metrics::Label::new("reason", "lane_closed")),
                    DebugValue::Counter(1)
                )]
            );
        }
    }

    /// Receives nothing, ever: the wire shape of a peer which connects and stays silent.
    struct SilentReceiver;

    impl FrameReceiver for SilentReceiver {
        async fn recv(&mut self) -> Result<Option<&[u8]>, TransportError> {
            pending().await
        }
    }

    struct RecordingSender(mpsc::Sender<Vec<u8>>);

    impl FrameSender for RecordingSender {
        async fn send(&mut self, frame: &[u8]) -> Result<(), TransportError> {
            let _ = self.0.send(frame.to_vec());
            Ok(())
        }

        async fn send_batch(&mut self, frames: &[Vec<u8>]) -> Result<(), TransportError> {
            for frame in frames {
                self.send(frame).await?;
            }
            Ok(())
        }

        async fn finish(&mut self) -> Result<(), TransportError> {
            let _ = self.0.send(Vec::new());
            Ok(())
        }
    }

    /// Records what it sends, an empty frame for a finished stream, and finishes only if told so,
    /// else fails as a stream the peer stopped.
    struct DrainingSender {
        sent_tx: mpsc::Sender<Vec<u8>>,
        finishes: bool,
    }

    impl DrainingSender {
        fn new(sent_tx: &mpsc::Sender<Vec<u8>>, finishes: bool) -> Self {
            Self {
                sent_tx: sent_tx.clone(),
                finishes,
            }
        }
    }

    impl FrameSender for DrainingSender {
        async fn send(&mut self, frame: &[u8]) -> Result<(), TransportError> {
            let _ = self.sent_tx.send(frame.to_vec());
            Ok(())
        }

        async fn send_batch(&mut self, frames: &[Vec<u8>]) -> Result<(), TransportError> {
            for frame in frames {
                self.send(frame).await?;
            }
            Ok(())
        }

        async fn finish(&mut self) -> Result<(), TransportError> {
            if !self.finishes {
                return Err(TransportError::other("peer stopped the stream"));
            }
            let _ = self.sent_tx.send(Vec::new());
            Ok(())
        }
    }

    enum CoordinatedSender {
        Block(Arc<Notify>),
        FailAfter(Arc<Notify>),
    }

    impl FrameSender for CoordinatedSender {
        async fn send(&mut self, _: &[u8]) -> Result<(), TransportError> {
            match self {
                CoordinatedSender::Block(started) => {
                    started.notify_one();
                    pending().await
                }
                CoordinatedSender::FailAfter(started) => {
                    started.notified().await;
                    Err(TransportError::other("connection lost"))
                }
            }
        }

        async fn send_batch(&mut self, frames: &[Vec<u8>]) -> Result<(), TransportError> {
            for frame in frames {
                self.send(frame).await?;
            }
            Ok(())
        }

        async fn finish(&mut self) -> Result<(), TransportError> {
            Ok(())
        }
    }

    fn peer() -> NodeId {
        NodeId::new("127.0.0.1:1234".parse().expect("valid address"))
    }

    fn leave_signals(
        node: NodeId,
        leaving: &'static AtomicBool,
    ) -> (oneshot::Sender<DrainAnswer>, LeaveSignals) {
        let (drain_ack_tx, drain_ack_rx) = oneshot::channel();
        (
            drain_ack_tx,
            LeaveSignals {
                node,
                leaving,
                drain_ack_rx,
            },
        )
    }

    fn greeting(node: NodeId, cluster: Option<ClusterId>) -> Greeting {
        Greeting {
            version: 2,
            node,
            intent: HandshakeIntent::Member,
            cluster,
            codec: "postcard".to_string(),
            app_version: None,
            max_frame_size: EndpointConfig::DEFAULT_MAX_FRAME_SIZE.get(),
        }
    }

    fn v2(node: NodeId, intent: HandshakeIntent, cluster: Option<ClusterId>) -> HandshakeV2 {
        HandshakeV2 {
            node,
            intent,
            cluster,
            codec: "postcard".to_string(),
            app_version: None,
            max_frame_size: 1_048_576,
        }
    }

    fn member_handshake(node: NodeId) -> HandshakeV2 {
        v2(node, HandshakeIntent::Member, None)
    }

    fn identity(ip_addresses: impl IntoIterator<Item = IpAddr>) -> PeerIdentity {
        uri_identity(ip_addresses, [])
    }

    fn uri_identity<'a>(
        ip_addresses: impl IntoIterator<Item = IpAddr>,
        uris: impl IntoIterator<Item = &'a str>,
    ) -> PeerIdentity {
        PeerIdentity {
            dns_names: Vec::new(),
            ip_addresses: ip_addresses.into_iter().collect(),
            uris: uris.into_iter().map(str::to_string).collect(),
        }
    }

    /// A transport which proves no identity binds nothing: without mutual TLS there is no
    /// certificate to bind the advertised address against, and admission falls to the other
    /// checks.
    #[test]
    fn an_unproven_identity_binds_every_address() {
        assert!(identity_binds(peer(), None));
    }

    /// Without a `tellus://` URI the advertised IP must appear among the certificate's IP
    /// addresses, which stops a peer holding a valid certificate from claiming another host.
    #[test]
    fn an_identity_binds_only_its_own_addresses() {
        let peer = peer();
        let own = peer.addr().ip();
        let other = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

        assert!(identity_binds(peer, Some(identity([own]))));
        assert!(identity_binds(peer, Some(identity([other, own]))));

        assert!(!identity_binds(peer, Some(identity([other]))));
        assert!(!identity_binds(peer, Some(identity([]))));
    }

    /// DNS names never bind: a certificate naming the peer in DNS alone proves nothing about the
    /// address it advertises, since that is what the lane connects back to.
    #[test]
    fn dns_names_do_not_bind_an_address() {
        let identity = PeerIdentity {
            dns_names: vec!["node.example.com".to_string()],
            ip_addresses: Vec::new(),
            uris: Vec::new(),
        };

        assert!(!identity_binds(peer(), Some(identity)));
    }

    /// A `tellus://` URI binds the exact advertised address, IP and port, so it suffices without
    /// any IP address SAN.
    #[test]
    fn a_tellus_uri_binds_its_exact_address() {
        let peer = peer();

        assert!(identity_binds(
            peer,
            Some(uri_identity([], ["tellus://127.0.0.1:1234"]))
        ));
        assert!(identity_binds(
            peer,
            Some(uri_identity(
                [],
                ["tellus://127.0.0.1:4321", "tellus://127.0.0.1:1234"]
            ))
        ));
    }

    /// A `tellus://` URI for another port refuses the peer even if an IP address SAN matches its
    /// IP: the URI binds one address, so a second node on the same host cannot claim it.
    #[test]
    fn a_tellus_uri_for_another_port_does_not_bind() {
        let peer = peer();
        let own = peer.addr().ip();

        assert!(!identity_binds(
            peer,
            Some(uri_identity([own], ["tellus://127.0.0.1:4321"]))
        ));
        assert!(!identity_binds(
            peer,
            Some(uri_identity([], ["tellus://10.0.0.1:1234"]))
        ));
    }

    /// The scheme is matched case-insensitively and an IPv6 address is written in brackets.
    #[test]
    fn a_tellus_uri_binds_an_ipv6_address() {
        let peer = NodeId::new("[::1]:1234".parse().expect("valid address"));

        assert!(identity_binds(
            peer,
            Some(uri_identity([], ["TELLUS://[::1]:1234"]))
        ));
        assert!(!identity_binds(
            peer,
            Some(uri_identity([], ["tellus://[::1]:4321"]))
        ));
    }

    /// URIs of other schemes, e.g. SPIFFE IDs, neither bind nor disable the IP address SANs.
    #[test]
    fn a_non_tellus_uri_is_ignored() {
        let peer = peer();
        let own = peer.addr().ip();
        let spiffe = "spiffe://example.org/ns/default/sa/node";

        assert!(identity_binds(peer, Some(uri_identity([own], [spiffe]))));
        assert!(!identity_binds(peer, Some(uri_identity([], [spiffe]))));
    }

    /// A `tellus://` URI which is not an IP address and port binds nothing and leaves the IP
    /// address SANs in charge.
    #[test]
    fn an_unparsable_tellus_uri_is_ignored() {
        let peer = peer();
        let own = peer.addr().ip();

        assert!(identity_binds(
            peer,
            Some(uri_identity([own], ["tellus://node.example.com:1234"]))
        ));
        assert!(!identity_binds(
            peer,
            Some(uri_identity([], ["tellus://127.0.0.1"]))
        ));
    }

    /// A transport failure, a peer closing early or a peer staying silent is worth another
    /// attempt. So is a refusal as an unknown member (gossip may not have converged yet), a held
    /// join (the unreachable member may be downed or come back) or a dead incarnation (its
    /// successor may come up at that address). A peer which does not speak this protocol never
    /// becomes one, and a Down refusal is final.
    #[test]
    fn only_transient_failures_are_retried() {
        assert!(ConnectError::Transport(TransportError::other("boom")).is_retryable());
        assert!(ConnectError::Closed.is_retryable());
        assert!(ConnectError::DataStreams(1).is_retryable());
        assert!(ConnectError::HandshakeTimeout.is_retryable());
        assert!(ConnectError::Refused(RefusalReason::UnknownMember).is_retryable());
        assert!(ConnectError::Refused(RefusalReason::NoCluster).is_retryable());
        assert!(ConnectError::Refused(RefusalReason::JoinsHeld).is_retryable());
        assert!(ConnectError::Dead.is_retryable());

        assert!(
            !ConnectError::Transport(TransportError::FrameTooLarge { len: 2, max: 1 })
                .is_retryable()
        );

        assert!(!ConnectError::NotAHandshake.is_retryable());
        assert!(!ConnectError::Decode(postcard::Error::DeserializeUnexpectedEnd).is_retryable());
        assert!(!ConnectError::Handshake(HandshakeError::Magic(0)).is_retryable());
        assert!(
            !ConnectError::Handshake(HandshakeError::Incompatible {
                ours: 1..=1,
                theirs: 2..=2,
            })
            .is_retryable()
        );
        assert!(!ConnectError::Refused(RefusalReason::Down).is_retryable());
        assert!(!ConnectError::Refused(RefusalReason::ForeignCluster).is_retryable());
        assert!(!ConnectError::ForeignCluster(ClusterId::new()).is_retryable());
        assert!(!ConnectError::NoClusterId.is_retryable());
    }

    #[test]
    fn a_member_address_is_never_refused() {
        for error in [
            ConnectError::NotAHandshake,
            ConnectError::Identity,
            ConnectError::AddressMismatch {
                advertised: "127.0.0.1:1".parse().expect("valid address"),
                dialed: "127.0.0.1:2".parse().expect("valid address"),
            },
            ConnectError::Handshake(HandshakeError::Magic(0)),
            ConnectError::Transport(TransportError::FrameTooLarge { len: 2, max: 1 }),
        ] {
            assert!(error.refuses_address(false), "{error}");
            assert!(!error.refuses_address(true), "{error}");
        }

        assert!(!ConnectError::Dead.refuses_address(false));
        assert!(!ConnectError::Closed.refuses_address(false));
    }

    /// The dial side's handshake wait is bounded like the accept side's: a peer which connects
    /// and never speaks times out into the retry path instead of pinning the lane's dial forever.
    #[tokio::test(start_paused = true)]
    async fn a_silent_peer_times_out_the_handshake() {
        let (sent_tx, _sent_rx) = mpsc::channel();
        let mut sender = RecordingSender(sent_tx);
        let mut receiver = SilentReceiver;

        let exchanged = exchange_handshakes(
            &mut sender,
            &mut receiver,
            member_handshake(peer()),
            Duration::from_secs(1),
        )
        .await;

        assert!(matches!(exchanged, Err(ConnectError::HandshakeTimeout)));
    }

    /// A peer answering within the deadline is handshaked normally, so the bound costs the happy
    /// path nothing but the timer.
    #[tokio::test]
    async fn handshakes_exchange_within_the_deadline() {
        let announced = peer();
        let bytes = Frame::Handshake(Handshake::new(member_handshake(announced)))
            .encode_into(Vec::new())
            .expect("handshake encodes");
        let (sent_tx, sent_rx) = mpsc::channel();
        let mut sender = RecordingSender(sent_tx);
        let mut receiver = FakeReceiver::new([bytes]);

        let greeting = exchange_handshakes(
            &mut sender,
            &mut receiver,
            member_handshake(peer()),
            Duration::from_secs(1),
        )
        .await
        .expect("handshakes are exchanged");

        assert_eq!(greeting.version, 3);
        assert_eq!(greeting.node, announced);
        assert_eq!(greeting.intent, HandshakeIntent::Member);
        assert_eq!(greeting.cluster, None);
        assert_eq!(sent_rx.try_iter().count(), 1);
    }

    /// An oversize frame slipping past the send-time check dies in the writer, the last check on
    /// the path: it never reaches the transport, whose receiver's refusal would kill the
    /// connection, and the frames behind it still ride the stream.
    #[tokio::test]
    async fn an_oversize_frame_dies_in_the_writer() {
        let (outbound_tx, outbound_rx) = channel::make_channel();
        outbound_tx
            .send(Frame::Message {
                target: ActorId::new(),
                reply_tags: Vec::new(),
                schema_version: SchemaVersion::new(0),
                payload: Cow::Owned(vec![0; 64]),
                trace: Trace::default(),
            })
            .expect("the queue is open");
        outbound_tx
            .send(Frame::Gossip {
                members: Vec::new(),
                more: false,
            })
            .expect("the queue is open");
        drop(outbound_tx);

        let (sent_tx, sent_rx) = mpsc::channel();
        let addr = "127.0.0.1:1234".parse().expect("valid address");
        let end = write_frames(
            RecordingSender(sent_tx),
            Arc::new(tokio::sync::Mutex::new(outbound_rx)),
            Quota::unbounded(),
            addr,
            32,
            3,
            None,
        )
        .await;

        assert!(end.is_ok());
        let sent = sent_rx.try_iter().collect::<Vec<_>>();
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0],
            Frame::Gossip {
                members: Vec::new(),
                more: false,
            }
            .encode_into(Vec::new())
            .expect("gossip encodes")
        );
    }

    /// The writer appends a trace trailer only on a connection of version 3 and only where frame
    /// and trailer fit the frame limit; a frame at the limit is written without its trailer.
    #[cfg(feature = "traces")]
    #[tokio::test]
    async fn the_writer_appends_a_trailer_only_at_version_3_and_where_it_fits() {
        let traced = |len| Frame::Message {
            target: ActorId::new(),
            reply_tags: Vec::new(),
            schema_version: SchemaVersion::new(0),
            payload: Cow::Owned(vec![0; len]),
            trace: Trace::from_trailer(&[1; TRAILER_LEN]),
        };
        let written = async |frame: Frame<'static>, version| {
            let untraced = frame.encode_into(Vec::new()).expect("frame encodes");
            let (outbound_tx, outbound_rx) = channel::make_channel();
            outbound_tx.send(frame).expect("the queue is open");
            drop(outbound_tx);
            let (sent_tx, sent_rx) = mpsc::channel();
            let end = write_frames(
                RecordingSender(sent_tx),
                Arc::new(tokio::sync::Mutex::new(outbound_rx)),
                Quota::unbounded(),
                "127.0.0.1:1234".parse().expect("valid address"),
                64,
                version,
                None,
            )
            .await;
            assert!(end.is_ok());
            let sent = sent_rx.try_iter().collect::<Vec<_>>();
            assert_eq!(sent.len(), 1, "the frame is written");
            sent[0].len() - untraced.len()
        };

        assert_eq!(written(traced(8), 2).await, 0);
        assert_eq!(written(traced(8), 3).await, TRAILER_LEN);
        let at_limit = 64
            - traced(0)
                .encode_into(Vec::new())
                .expect("frame encodes")
                .len();
        assert_eq!(written(traced(at_limit), 3).await, 0);
    }

    /// A frame followed by a malformed trailer closes a version 3 connection as undecodable,
    /// while a version 2 connection reads past what follows a frame, as it always has.
    #[tokio::test]
    async fn a_malformed_trailer_closes_a_version_3_connection() {
        let (endpoint, _dial_requests, _join_requests) = EndpointInner::for_tests(
            EndpointConfig::new("127.0.0.1:1".parse().expect("valid address")),
        );
        let peer = peer();
        let liveness = endpoint.track_liveness(peer);
        let bytes = message(endpoint, ActorId::new(), 42)
            .encode_into(Vec::new())
            .expect("frame encodes");
        let bytes = [bytes.as_slice(), &[1, 2, 3]].concat();

        let end = read_frames(
            FakeReceiver::new([bytes.clone()]),
            peer,
            3,
            liveness.clone(),
            endpoint,
        )
        .await;
        assert!(matches!(end, ReadEnd::Poisoned(_)));

        let end = read_frames(FakeReceiver::new([bytes]), peer, 2, liveness, endpoint).await;
        assert!(matches!(end, ReadEnd::Closed));
    }

    /// Leaving, every data stream is finished before the control stream carries this node's
    /// departure and then the drain marker, its last frame, which names the number of data
    /// streams. Only the peer's answer to the marker makes the lane acknowledged: without one it
    /// is not, and a data stream which cannot be finished means no marker is sent at all. An
    /// unacknowledged lane carries the loss a writer or the reader saw, none for a clean close.
    #[tokio::test]
    async fn a_lane_drained_for_a_leave_is_acknowledged_only_by_the_peer() {
        let gossip = || Frame::Gossip {
            members: Vec::new(),
            more: false,
        };
        let node = NodeId::new(addr(1));
        let departure = encoded(&departure(node));
        let drained = encoded(&Frame::Drained { data_streams: 2 });

        let transport = Some(ConnectionLoss::TransportSendFailed);
        let decode = Some(ConnectionLoss::DecodeFailure);
        for (answer, finishes, unacknowledged) in [
            (Some(Ok(())), true, None),
            (None, true, Some(None)),
            (Some(Ok(())), false, Some(transport)),
            (Some(Err(None)), true, Some(None)),
            (Some(Err(decode)), true, Some(decode)),
        ] {
            let (control_tx, control_rx) = channel::make_channel();
            control_tx.send(gossip()).expect("the queue is open");
            let (data_tx, data_rx) = channel::make_channel::<Frame<'static>>();
            let (other_tx, other_rx) = channel::make_channel::<Frame<'static>>();
            drop((control_tx, data_tx, other_tx));
            let receivers =
                [control_rx, data_rx, other_rx].map(|rx| Arc::new(tokio::sync::Mutex::new(rx)));
            let (drain_ack_tx, leave) = leave_signals(node, &LEAVING);
            match answer {
                Some(answer) => drain_ack_tx
                    .send(answer)
                    .expect("the writers await the answer"),
                None => drop(drain_ack_tx),
            }

            let (sent_tx, sent_rx) = mpsc::channel();
            let end = timeout(
                Duration::from_secs(5),
                write_streams(
                    vec![
                        DrainingSender::new(&sent_tx, true),
                        DrainingSender::new(&sent_tx, true),
                        DrainingSender::new(&sent_tx, finishes),
                    ],
                    &receivers,
                    &Quota::unbounded(),
                    "127.0.0.1:1234".parse().expect("valid address"),
                    1024,
                    3,
                    tokio::sync::watch::channel(None).1,
                    leave,
                    pending(),
                ),
            )
            .await
            .expect("the writers end");

            match (end, unacknowledged) {
                (WriterEnd::Acknowledged, None) => {}
                (WriterEnd::Unacknowledged(loss), Some(expected)) => assert_eq!(loss, expected),
                _ => panic!("the lane ended otherwise than expected"),
            }
            let sent = sent_rx.try_iter().collect::<Vec<_>>();
            let finished = sent.iter().filter(|frame| frame.is_empty()).count();
            if finishes {
                assert_eq!(finished, 2, "only the data streams are finished: {sent:?}");
                assert_eq!(
                    sent[sent.len().saturating_sub(2)..],
                    [departure.clone(), drained.clone()],
                    "the departure directly precedes the marker, which comes last"
                );
                assert_eq!(sent.len(), 5);
            } else {
                assert_eq!(finished, 1);
                assert!(
                    !sent.contains(&departure),
                    "no departure after a failed stream"
                );
                assert!(!sent.contains(&drained), "no marker after a failed stream");
            }
        }
    }

    /// The first failed stream aborts its siblings. A sibling already suspended in transport send
    /// has dequeued its frame, so its in-flight guard must still turn that frame into a dead
    /// letter.
    #[tokio::test]
    async fn aborting_a_sibling_writer_dead_letters_its_in_flight_frame() {
        let target = ActorId::new();
        lock(&DEAD_LETTERS).remove(&target);
        let (blocked_tx, blocked_rx) = channel::make_channel();
        blocked_tx
            .send(Frame::Message {
                target,
                reply_tags: Vec::new(),
                schema_version: SchemaVersion::new(0),
                payload: Cow::Borrowed(&[]),
                trace: Trace::default(),
            })
            .expect("blocked queue is open");
        let (failed_tx, failed_rx) = channel::make_channel();
        failed_tx
            .send(Frame::Gossip {
                members: Vec::new(),
                more: false,
            })
            .expect("failed queue is open");
        let started = Arc::new(Notify::new());
        let receivers = [blocked_rx, failed_rx].map(|rx| Arc::new(tokio::sync::Mutex::new(rx)));

        let end = write_streams(
            vec![
                CoordinatedSender::Block(started.clone()),
                CoordinatedSender::FailAfter(started),
            ],
            &receivers,
            &Quota::unbounded(),
            "127.0.0.1:1234".parse().expect("valid address"),
            1024,
            3,
            tokio::sync::watch::channel(None).1,
            leave_signals(NodeId::new(addr(1)), &NOT_LEAVING).1,
            pending(),
        )
        .await;
        assert!(matches!(end, WriterEnd::ConnectionLost(_)));
        assert!(lock(&DEAD_LETTERS).remove(&target));
    }

    /// The slot holds the newest snapshot only: three offered to a stalled writer are written as
    /// one, contiguously and before the queue, and a written snapshot is not written again.
    #[tokio::test]
    async fn a_slot_coalesces_snapshots_for_a_slow_writer() {
        let (control_tx, control_rx) = channel::make_channel();
        control_tx
            .send(Frame::Gossip {
                members: Vec::new(),
                more: false,
            })
            .expect("queue is open");
        let snapshot_of = |version: u64| {
            let groups = (0..3)
                .map(|index| WireGroup {
                    key: WireKey::new::<u64>(KeyKind::Discovery, format!("name-{version}-{index}")),
                    ids: vec![ActorId::new()],
                })
                .collect();
            Arc::new(receptionist::snapshot(version, groups, 96))
        };
        let (snapshot_tx, snapshot_rx) = tokio::sync::watch::channel(None);
        for version in 1..=3 {
            snapshot_tx.send_replace(Some(snapshot_of(version)));
        }
        let (recorded_tx, mut recorded_rx) = unbounded_channel();

        let writer = task::spawn(write_frames(
            ChannelSender::new(recorded_tx),
            Arc::new(tokio::sync::Mutex::new(control_rx)),
            Quota::unbounded(),
            "127.0.0.1:1234".parse().expect("valid address"),
            1024,
            3,
            Some(snapshot_rx),
        ));
        let latest = snapshot_of(3);
        assert!(latest.frames.len() > 1, "the snapshot must be chunked");
        for expected in &latest.frames {
            let bytes = recorded_rx.recv().await.expect("a chunk is written");
            let written = Frame::from_bytes(&bytes).expect("frame decodes");
            let Frame::Registrations {
                chunk: expected, ..
            } = expected
            else {
                panic!("not a registrations frame");
            };
            assert_matches!(
                written,
                Frame::Registrations { version: 3, chunk, .. } if chunk == *expected
            );
        }
        let bytes = recorded_rx.recv().await.expect("the queued frame follows");
        assert_matches!(
            Frame::from_bytes(&bytes).expect("frame decodes"),
            Frame::Gossip { .. }
        );

        snapshot_tx.send_replace(Some(snapshot_of(4)));
        let bytes = recorded_rx
            .recv()
            .await
            .expect("the next snapshot is written");
        assert_matches!(
            Frame::from_bytes(&bytes).expect("frame decodes"),
            Frame::Registrations {
                version: 4,
                chunk: 0,
                ..
            }
        );
        for _ in 1..snapshot_of(4).frames.len() {
            recorded_rx
                .recv()
                .await
                .expect("the remaining chunks follow");
        }

        drop(control_tx);
        assert!(
            timeout(Duration::from_secs(5), writer)
                .await
                .expect("writer ends")
                .expect("writer does not panic")
                .is_ok()
        );
        assert!(recorded_rx.try_recv().is_err(), "nothing is written twice");
    }

    /// Toward a peer whose frame size is below this node's, the writer cuts a snapshot chunked
    /// for this node's size anew for the peer's, and discards a message between the two sizes
    /// instead of sending it.
    #[tokio::test]
    async fn a_writer_keeps_every_frame_within_the_peers_frame_size() {
        let peer_limit = 256;
        let (control_tx, control_rx) = channel::make_channel();
        control_tx
            .send(Frame::Message {
                target: ActorId::new(),
                reply_tags: Vec::new(),
                schema_version: SchemaVersion::new(0),
                payload: Cow::Owned(vec![0; peer_limit]),
                trace: Trace::default(),
            })
            .expect("queue is open");
        control_tx
            .send(Frame::Gossip {
                members: Vec::new(),
                more: false,
            })
            .expect("queue is open");
        let ids = (0..20).map(|_| ActorId::new()).collect::<BTreeSet<_>>();
        let groups = ids
            .iter()
            .enumerate()
            .map(|(index, id)| WireGroup {
                key: WireKey::new::<u64>(KeyKind::Discovery, format!("name-{index}")),
                ids: vec![*id],
            })
            .collect();
        let snapshot = Arc::new(receptionist::snapshot(1, groups, 4 * peer_limit));
        assert!(
            snapshot
                .frames
                .iter()
                .any(|frame| frame.encoded_len().expect("frame size") > peer_limit),
            "a chunk must exceed the peer's frame size"
        );
        let (_snapshot_tx, snapshot_rx) = tokio::sync::watch::channel(Some(snapshot));
        let (recorded_tx, mut recorded_rx) = unbounded_channel();

        let writer = task::spawn(write_frames(
            ChannelSender::new(recorded_tx),
            Arc::new(tokio::sync::Mutex::new(control_rx)),
            Quota::unbounded(),
            "127.0.0.1:1234".parse().expect("valid address"),
            peer_limit,
            3,
            Some(snapshot_rx),
        ));
        drop(control_tx);
        assert!(
            timeout(Duration::from_secs(5), writer)
                .await
                .expect("writer ends")
                .expect("writer does not panic")
                .is_ok()
        );

        let mut registered = BTreeSet::new();
        let mut written = Vec::new();
        while let Ok(bytes) = recorded_rx.try_recv() {
            assert!(
                bytes.len() <= peer_limit,
                "{} exceeds {peer_limit}",
                bytes.len()
            );
            written.push(bytes);
        }
        let frames = written
            .iter()
            .map(|bytes| Frame::from_bytes(bytes).expect("frame decodes"))
            .collect::<Vec<_>>();
        let Some((Frame::Gossip { .. }, chunks)) = frames.split_last() else {
            panic!("the gossip frame comes last, the message is not written: {frames:?}");
        };
        assert!(chunks.len() > 1, "the snapshot is chunked anew");
        for (index, frame) in chunks.iter().enumerate() {
            let Frame::Registrations {
                version: 1,
                chunk,
                chunks: count,
                groups,
            } = frame
            else {
                panic!("not a registrations chunk: {frame:?}");
            };
            assert_eq!(*chunk as usize, index);
            assert_eq!(*count as usize, chunks.len());
            registered.extend(groups.iter().flat_map(|group| group.ids.iter().copied()));
        }
        assert_eq!(registered, ids);
    }

    #[tokio::test]
    async fn a_closed_connection_is_reported_as_such() {
        let mut receiver = FakeReceiver::new([]);

        assert!(matches!(
            recv_handshake(&mut receiver).await,
            Err(ConnectError::Closed)
        ));
    }

    #[tokio::test]
    async fn a_first_frame_other_than_a_handshake_is_rejected() {
        let bytes = Frame::Gossip {
            members: Vec::new(),
            more: false,
        }
        .encode_into(Vec::new())
        .expect("gossip encodes");
        let mut receiver = FakeReceiver::new([bytes]);

        assert!(matches!(
            recv_handshake(&mut receiver).await,
            Err(ConnectError::NotAHandshake)
        ));
    }

    /// A refusal in place of the reply handshake surfaces as its reason, so the dialer can tell
    /// a not-yet-converged member (retry) from its own death (final).
    #[tokio::test]
    async fn a_refused_handshake_surfaces_its_reason() {
        let bytes = Frame::Refused {
            reason: RefusalReason::Down,
        }
        .encode_into(Vec::new())
        .expect("refusal encodes");
        let mut receiver = FakeReceiver::new([bytes]);

        assert!(matches!(
            recv_handshake(&mut receiver).await,
            Err(ConnectError::Refused(RefusalReason::Down))
        ));
    }

    #[tokio::test]
    async fn an_undecodable_first_frame_is_rejected() {
        let mut receiver = FakeReceiver::new([vec![0xff; 8]]);

        assert!(matches!(
            recv_handshake(&mut receiver).await,
            Err(ConnectError::Decode(_))
        ));
    }

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    }

    /// A transport handing every dial to the test, which answers it with a connection it scripts
    /// or never answers at all.
    struct ScriptedTransport(UnboundedSender<Dial>);

    struct Dial {
        addr: SocketAddr,
        answer: oneshot::Sender<ConnectedControl<ScriptedConnection>>,
    }

    impl Transport for ScriptedTransport {
        type Connection = ScriptedConnection;

        fn data_streams(&self) -> Option<NonZeroUsize> {
            None
        }

        async fn connect(
            &self,
            addr: SocketAddr,
            _: usize,
        ) -> Result<ConnectedControl<ScriptedConnection>, TransportError> {
            let (answer, answer_rx) = oneshot::channel();
            self.0
                .send(Dial { addr, answer })
                .expect("the test holds the dials");
            answer_rx
                .await
                .map_err(|_| TransportError::other(io::Error::other("dial dropped")))
        }

        async fn accept(&self, _: usize) -> Result<ScriptedConnection, TransportError> {
            pending().await
        }
    }

    /// Hands every data stream it opens to the test.
    struct ScriptedConnection(UnboundedSender<ChannelReceiver>);

    impl Connection for ScriptedConnection {
        type Sender = ChannelSender;
        type Receiver = ChannelReceiver;

        async fn accept_control(&self) -> Result<(ChannelSender, ChannelReceiver), TransportError> {
            unreachable!("the dialing side opens the control stream")
        }

        async fn open_data(&self) -> Result<ChannelSender, TransportError> {
            let (frames_tx, frames) = unbounded_channel();
            self.0
                .send(ChannelReceiver {
                    frames,
                    current: Vec::new(),
                })
                .map_err(|_| TransportError::other(io::Error::other("connection closed")))?;
            Ok(ChannelSender::new(frames_tx))
        }

        async fn accept_data(&self) -> Result<Option<ChannelReceiver>, TransportError> {
            pending().await
        }
    }

    struct ChannelSender {
        frames: UnboundedSender<Vec<u8>>,
        failure: WriteFailure,
    }

    impl ChannelSender {
        fn new(frames: UnboundedSender<Vec<u8>>) -> ChannelSender {
            ChannelSender::failing_on(frames, WriteFailure::default())
        }

        fn failing_on(frames: UnboundedSender<Vec<u8>>, failure: WriteFailure) -> ChannelSender {
            ChannelSender { frames, failure }
        }
    }

    impl FrameSender for ChannelSender {
        async fn send(&mut self, frame: &[u8]) -> Result<(), TransportError> {
            self.frames
                .send(frame.to_vec())
                .map_err(|_| TransportError::other(io::Error::other("stream closed")))
        }

        async fn send_batch(&mut self, frames: &[Vec<u8>]) -> Result<(), TransportError> {
            if let Some(release) = self.failure.take() {
                let _ = release.await;
                return Err(TransportError::other(io::Error::other("stream failed")));
            }
            for frame in frames {
                self.send(frame).await?;
            }
            Ok(())
        }

        async fn finish(&mut self) -> Result<(), TransportError> {
            Ok(())
        }
    }

    /// Once armed, the next batch of a sender holding it waits for the release, then fails.
    #[derive(Clone, Default)]
    struct WriteFailure(Arc<Mutex<Option<oneshot::Receiver<()>>>>);

    impl WriteFailure {
        /// Sending on or dropping the returned sender releases the failing batch.
        fn arm(&self) -> oneshot::Sender<()> {
            let (release_tx, release_rx) = oneshot::channel();
            *lock(&self.0) = Some(release_rx);
            release_tx
        }

        fn take(&self) -> Option<oneshot::Receiver<()>> {
            lock(&self.0).take()
        }
    }

    struct ChannelReceiver {
        frames: UnboundedReceiver<Vec<u8>>,
        current: Vec<u8>,
    }

    impl FrameReceiver for ChannelReceiver {
        async fn recv(&mut self) -> Result<Option<&[u8]>, TransportError> {
            match self.frames.recv().await {
                Some(frame) => {
                    self.current = frame;
                    Ok(Some(&self.current))
                }

                None => Ok(None),
            }
        }
    }

    /// The test's end of a scripted connection: what the joiner sent, on the control stream and
    /// on the data streams it opened, and the frames to answer with. Dropping it cuts the
    /// connection.
    struct Acceptor {
        from_joiner: UnboundedReceiver<Vec<u8>>,
        to_joiner: UnboundedSender<Vec<u8>>,
        data_streams: UnboundedReceiver<ChannelReceiver>,
        cluster: ClusterId,
        control_failure: WriteFailure,
    }

    impl Acceptor {
        fn connected() -> (ConnectedControl<ScriptedConnection>, Acceptor) {
            let (to_joiner, joiner_rx) = unbounded_channel();
            let (joiner_tx, from_joiner) = unbounded_channel();
            let (data_streams_tx, data_streams) = unbounded_channel();
            let control_failure = WriteFailure::default();
            let connected = ConnectedControl {
                connection: ScriptedConnection(data_streams_tx),
                control_tx: ChannelSender::failing_on(joiner_tx, control_failure.clone()),
                control_rx: ChannelReceiver {
                    frames: joiner_rx,
                    current: Vec::new(),
                },
            };

            (
                connected,
                Acceptor {
                    from_joiner,
                    to_joiner,
                    data_streams,
                    cluster: ClusterId::new(),
                    control_failure,
                },
            )
        }

        async fn joiner_bytes(&mut self) -> Vec<u8> {
            self.from_joiner
                .recv()
                .await
                .expect("the joiner sends a handshake")
        }

        async fn joiner_handshake(&mut self) -> HandshakeV2 {
            let bytes = self.joiner_bytes().await;
            let envelope = HandshakeEnvelope::decode(&bytes)
                .expect("an envelope")
                .expect("a handshake");
            HandshakeEnvelope::this_build()
                .negotiate(envelope)
                .expect("a version in common");
            HandshakeV2::decode(&bytes).expect("a version 2 body")
        }

        fn admit(&self, addr: SocketAddr) {
            self.send(&Frame::Handshake(Handshake::new(v2(
                NodeId::new(addr),
                HandshakeIntent::Member,
                Some(self.cluster),
            ))));
        }

        fn send_bytes(&self, bytes: Vec<u8>) {
            self.to_joiner.send(bytes).expect("the joiner reads");
        }

        fn gossip(&self, members: Vec<Member>, more: bool) {
            self.send(&Frame::Gossip { members, more });
        }

        fn refuse(&self, reason: RefusalReason) {
            self.send(&Frame::Refused { reason });
        }

        fn send(&self, frame: &Frame<'_>) {
            self.send_bytes(frame.encode_into(Vec::new()).expect("frame encodes"));
        }
    }

    /// A leaked endpoint with its join loop running against a scripted transport. The lane dial
    /// requests must stay receivable, since applying a snapshot opens lanes toward the members.
    struct Joining {
        endpoint: &'static EndpointInner,
        dials: UnboundedReceiver<Dial>,
        _lane_dials: channel::Receiver<DialRequest>,
    }

    fn joining(port: u16) -> Joining {
        joining_with(EndpointConfig::new(addr(port)))
    }

    fn joining_with(config: EndpointConfig) -> Joining {
        let (endpoint, lane_dials, join_requests) = EndpointInner::for_tests(config);
        let (dial_tx, dials) = unbounded_channel();
        task::spawn(join_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            join_requests,
            endpoint,
        ));

        Joining {
            endpoint,
            dials,
            _lane_dials: lane_dials,
        }
    }

    async fn accept_join(joining: &mut Joining, asked: SocketAddr) -> Acceptor {
        accept_join_handshake(joining, asked).await.0
    }

    async fn accept_join_handshake(
        joining: &mut Joining,
        asked: SocketAddr,
    ) -> (Acceptor, HandshakeV2) {
        let dial = timeout(Duration::from_secs(5), joining.dials.recv())
            .await
            .expect("the seed is dialed")
            .expect("a dial");
        assert_eq!(dial.addr, asked);
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        let handshake = acceptor.joiner_handshake().await;
        (acceptor, handshake)
    }

    async fn pin_through(joining: &mut Joining, pinned: SocketAddr) {
        let endpoint = joining.endpoint;
        let round =
            task::spawn(async move { membership::join_round(endpoint, &[pinned], None).await });
        accept_join(joining, pinned).await.admit(pinned);
        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::ClusterSeen(seen, _) if seen == pinned
        ));
    }

    /// The first verdict of forming once no join attempt is in flight anymore.
    async fn form_once_settled(endpoint: &'static EndpointInner) -> Result<(), FormError> {
        timeout(Duration::from_secs(5), async {
            loop {
                match endpoint.form_cluster() {
                    Err(FormError::JoinInFlight) => sleep(Duration::from_millis(1)).await,
                    verdict => return verdict,
                }
            }
        })
        .await
        .expect("the join attempt finishes")
    }

    /// A node which is no cluster admits nobody, so nothing can join it before it has formed or
    /// joined; once formed, it admits.
    #[tokio::test]
    async fn an_unformed_endpoint_refuses_joins_as_no_cluster() {
        let (endpoint, _lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        let joiner = NodeId::new(addr(2));

        assert!(matches!(
            admit_inbound(
                joiner,
                HandshakeIntent::Join,
                None,
                "postcard",
                None,
                endpoint
            ),
            Admission::Refuse(RefusalReason::NoCluster)
        ));

        endpoint.form_cluster().expect("an unformed endpoint forms");
        assert!(matches!(
            admit_inbound(
                joiner,
                HandshakeIntent::Join,
                None,
                "postcard",
                None,
                endpoint
            ),
            Admission::Admit(..)
        ));
    }

    /// A node which a cluster has admitted is no member yet while its snapshot is pending, but it
    /// is not free to be counted as no cluster either: it refuses a join as joining.
    #[tokio::test]
    async fn an_endpoint_admitted_by_a_cluster_refuses_joins_as_joining() {
        let (endpoint, _lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.pin_cluster(addr(3), ClusterId::new());

        assert!(matches!(
            admit_inbound(
                NodeId::new(addr(2)),
                HandshakeIntent::Join,
                None,
                "postcard",
                None,
                endpoint
            ),
            Admission::Refuse(RefusalReason::Joining)
        ));
    }

    /// A join in flight alone proves no admission: every node of a cold start has one while it
    /// asks the others, so it still refuses a join as no cluster.
    #[tokio::test]
    async fn an_endpoint_with_a_join_in_flight_refuses_joins_as_no_cluster() {
        let (endpoint, _lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        assert!(endpoint.enter_join());

        assert!(matches!(
            admit_inbound(
                NodeId::new(addr(2)),
                HandshakeIntent::Join,
                None,
                "postcard",
                None,
                endpoint
            ),
            Admission::Refuse(RefusalReason::NoCluster)
        ));
    }

    /// A seed refusing as joining has been admitted by a cluster, so the round counts it as
    /// unavailable rather than as no cluster.
    #[tokio::test]
    async fn a_round_counts_a_joining_seed_as_unavailable() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (seed, other) = (addr(2), addr(3));

        let round =
            task::spawn(
                async move { membership::join_round(endpoint, &[seed, other], None).await },
            );
        for (asked, reason) in [
            (seed, RefusalReason::Joining),
            (other, RefusalReason::NoCluster),
        ] {
            let dial = timeout(Duration::from_secs(5), joining.dials.recv())
                .await
                .expect("every seed is dialed")
                .expect("a dial");
            assert_eq!(dial.addr, asked);
            let (connected, mut acceptor) = Acceptor::connected();
            assert!(dial.answer.send(connected).is_ok());
            acceptor.joiner_handshake().await;
            acceptor.refuse(reason);
        }

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::NoAdmission(outcomes)
                if outcomes == [(seed, JoinOutcome::Unavailable), (other, JoinOutcome::NoCluster)]
        ));
    }

    /// The advertised address is bound to the certificate in both directions: an inbound peer
    /// whose certificate covers another port of its IP is dropped without an answer, and a dialed
    /// node whose certificate does so fails the dial. A certificate covering the address passes
    /// either way.
    #[tokio::test]
    async fn the_advertised_address_is_bound_to_the_certificate_both_ways() {
        let (endpoint, _lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let peer = NodeId::new(addr(2));
        let proven = || Some(uri_identity([], [format!("tellus://{}", addr(2)).as_str()]));
        let unproven = || Some(uri_identity([], [format!("tellus://{}", addr(3)).as_str()]));

        assert!(matches!(
            admit_inbound(
                peer,
                HandshakeIntent::Join,
                None,
                "postcard",
                unproven(),
                endpoint
            ),
            Admission::Drop
        ));
        assert_matches!(
            check_dialed(&greeting(peer, None), addr(2), unproven(), endpoint),
            Err(ConnectError::Identity)
        );

        assert!(matches!(
            admit_inbound(
                peer,
                HandshakeIntent::Join,
                None,
                "postcard",
                proven(),
                endpoint
            ),
            Admission::Admit(..)
        ));
        assert!(check_dialed(&greeting(peer, None), addr(2), proven(), endpoint).is_ok());
    }

    /// An admitted join proves a tellus node is at its address, so a refusal of that address is
    /// lifted at once rather than after its backoff.
    #[tokio::test(start_paused = true)]
    async fn an_admitted_join_lifts_a_refusal() {
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let joiner = NodeId::new(addr(2));
        endpoint.refuse(joiner.addr());

        assert!(matches!(
            admit_inbound(
                joiner,
                HandshakeIntent::Join,
                None,
                "postcard",
                None,
                endpoint
            ),
            Admission::Admit(..)
        ));

        endpoint
            .send(
                joiner,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("an admitted joiner is dialed at once");
        assert!(!lane_dials.is_empty());
    }

    #[tokio::test]
    async fn a_superseding_join_evicts_the_predecessor_before_showing_the_successor() {
        let (endpoint, _lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let predecessor = NodeId::new(addr(2));
        let successor = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(predecessor));
        let key = WireKey::new::<u64>(KeyKind::Discovery, "pool");
        let (old_actor, new_actor) = (ActorId::new(), ActorId::new());
        assert!(endpoint.receptionist().apply(
            predecessor,
            1,
            vec![WireGroup {
                key: key.clone(),
                ids: vec![old_actor],
            }],
            true,
        ));
        assert!(endpoint.receptionist().apply(
            successor,
            1,
            vec![WireGroup {
                key: key.clone(),
                ids: vec![new_actor],
            }],
            false,
        ));
        let _listing = endpoint.receptionist().subscribe(key);
        let republished = endpoint.receptionist().republished().len();

        assert!(matches!(
            admit_inbound(
                successor,
                HandshakeIntent::Join,
                None,
                "postcard",
                None,
                endpoint
            ),
            Admission::Admit(..)
        ));

        assert_eq!(
            endpoint.receptionist().republished()[republished..],
            [vec![], vec![new_actor]]
        );
    }

    /// A snapshot cut before its last chunk is applied not at all, and the address stays pinned:
    /// the cluster admitted this node, so it may count it already.
    #[tokio::test]
    async fn a_truncated_snapshot_is_cluster_seen_and_applies_nothing() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed = addr(2);

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        assert_eq!(dial.addr, seed);
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        assert_eq!(
            acceptor.joiner_handshake().await.intent,
            HandshakeIntent::Join
        );
        acceptor.admit(seed);
        acceptor.gossip(
            vec![Member::new(NodeId::new(addr(9)), MemberState::Up)],
            true,
        );
        drop(acceptor);

        let round = round.await.expect("the round completes");
        assert!(matches!(round, JoinRound::ClusterSeen(pinned, _) if pinned == seed));
        assert_eq!(endpoint.pinned_cluster(), Some(seed));
        assert!(!endpoint.formed());
        let members = endpoint.membership().members();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].addr(), addr(1));
        assert_eq!(members[0].state(), MemberState::Up);
        assert_matches!(
            endpoint.form_cluster(),
            Err(FormError::ClusterPinned(pinned)) if pinned == seed
        );
    }

    /// A round under a pin asks the pinned address first. Once that address answers `NoCluster`,
    /// the pin is released and the round goes on to the other seeds: the cluster which admitted
    /// this node may live on in them, so the round must not end on that one answer.
    #[tokio::test]
    async fn a_round_goes_on_to_the_other_seeds_once_its_pin_is_released() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (seed, other) = (addr(2), addr(3));

        let round =
            task::spawn(
                async move { membership::join_round(endpoint, &[seed, other], None).await },
            );
        accept_join(&mut joining, seed).await.admit(seed);
        accept_join(&mut joining, other)
            .await
            .refuse(RefusalReason::NoCluster);
        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::ClusterSeen(pinned, _) if pinned == seed
        ));

        let round =
            task::spawn(
                async move { membership::join_round(endpoint, &[seed, other], None).await },
            );
        for asked in [seed, other] {
            let dial = timeout(Duration::from_secs(5), joining.dials.recv())
                .await
                .expect("every seed is dialed")
                .expect("a dial");
            assert_eq!(dial.addr, asked);
            let (connected, mut acceptor) = Acceptor::connected();
            assert!(dial.answer.send(connected).is_ok());
            acceptor.joiner_handshake().await;
            acceptor.refuse(RefusalReason::NoCluster);
        }

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::NoAdmission(outcomes)
                if outcomes == [(seed, JoinOutcome::NoCluster), (other, JoinOutcome::NoCluster)]
        ));
        assert_eq!(endpoint.pinned_cluster(), None);
    }

    #[tokio::test]
    async fn a_pinned_round_joins_through_another_member_of_the_pinned_cluster() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (pinned, foreign, member) = (addr(2), addr(3), addr(4));
        pin_through(&mut joining, pinned).await;
        let cluster = endpoint
            .effective_cluster()
            .expect("the pin holds a provisional cluster");

        let round = task::spawn(async move {
            membership::join_round(endpoint, &[pinned, foreign, member], None).await
        });
        let dial = timeout(Duration::from_secs(5), joining.dials.recv())
            .await
            .expect("the pinned address is dialed")
            .expect("a dial");
        assert_eq!(dial.addr, pinned);
        drop(dial);
        let (acceptor, handshake) = accept_join_handshake(&mut joining, foreign).await;
        assert_eq!(handshake.cluster, Some(cluster));
        acceptor.refuse(RefusalReason::ForeignCluster);
        let (mut acceptor, handshake) = accept_join_handshake(&mut joining, member).await;
        assert_eq!(handshake.cluster, Some(cluster));
        acceptor.cluster = cluster;
        acceptor.admit(member);
        acceptor.gossip(
            vec![
                Member::new(NodeId::new(pinned), MemberState::Up),
                Member::new(NodeId::new(member), MemberState::Up),
            ],
            false,
        );

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::Joined
        ));
        assert_eq!(endpoint.committed_cluster(), Some(cluster));
        assert_eq!(endpoint.pinned_cluster(), None);
    }

    #[tokio::test]
    async fn a_pinned_address_of_another_cluster_is_asked_again_unpinned() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (pinned, other) = (addr(2), addr(3));
        pin_through(&mut joining, pinned).await;
        let cluster = endpoint.effective_cluster();

        let round =
            task::spawn(
                async move { membership::join_round(endpoint, &[pinned, other], None).await },
            );
        let restarted = accept_join(&mut joining, pinned).await;
        restarted.admit(pinned);
        let (acceptor, handshake) = accept_join_handshake(&mut joining, other).await;
        assert_eq!(handshake.cluster, cluster);
        acceptor.refuse(RefusalReason::NoCluster);

        let (mut restarted_again, handshake) = accept_join_handshake(&mut joining, pinned).await;
        assert_eq!(handshake.cluster, None);
        restarted_again.cluster = restarted.cluster;
        restarted_again.admit(pinned);
        restarted_again.gossip(
            vec![Member::new(NodeId::new(pinned), MemberState::Up)],
            false,
        );
        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::Joined
        ));
        assert_eq!(endpoint.committed_cluster(), Some(restarted.cluster));
    }

    #[tokio::test]
    async fn a_pin_released_by_another_caller_repeats_the_pass() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (pinned, foreign, other) = (addr(2), addr(3), addr(4));
        pin_through(&mut joining, pinned).await;
        let cluster = endpoint.effective_cluster();

        let round = task::spawn(async move {
            membership::join_round(endpoint, &[pinned, foreign, other], None).await
        });
        let dial = timeout(Duration::from_secs(5), joining.dials.recv())
            .await
            .expect("the pinned address is dialed")
            .expect("a dial");
        assert_eq!(dial.addr, pinned);
        drop(dial);
        let (acceptor, handshake) = accept_join_handshake(&mut joining, foreign).await;
        assert_eq!(handshake.cluster, cluster);
        let (result_tx, result_rx) = oneshot::channel();
        endpoint.request_join(JoinRequest {
            addr: pinned,
            result_tx,
            abandon_rx: None,
        });
        acceptor.refuse(RefusalReason::ForeignCluster);
        accept_join(&mut joining, pinned)
            .await
            .refuse(RefusalReason::NoCluster);
        assert!(result_rx.await.expect("the attempt finishes").is_err());
        assert_eq!(endpoint.pinned_cluster(), None);
        accept_join(&mut joining, other)
            .await
            .refuse(RefusalReason::NoCluster);

        accept_join(&mut joining, pinned)
            .await
            .refuse(RefusalReason::NoCluster);
        let (acceptor, handshake) = accept_join_handshake(&mut joining, foreign).await;
        assert_eq!(handshake.cluster, None);
        acceptor.admit(foreign);
        acceptor.gossip(
            vec![Member::new(NodeId::new(foreign), MemberState::Up)],
            false,
        );
        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::Joined
        ));
        assert_eq!(endpoint.committed_cluster(), Some(acceptor.cluster));
    }

    #[tokio::test]
    async fn a_round_is_foreign_only_once_every_seed_refused_it_unpinned() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (pinned, other) = (addr(2), addr(3));
        pin_through(&mut joining, pinned).await;
        let cluster = endpoint.effective_cluster();

        let round =
            task::spawn(
                async move { membership::join_round(endpoint, &[pinned, other], None).await },
            );
        for (asked, named) in [
            (pinned, cluster),
            (other, cluster),
            (pinned, None),
            (other, None),
        ] {
            let (acceptor, handshake) = accept_join_handshake(&mut joining, asked).await;
            assert_eq!(handshake.cluster, named);
            acceptor.refuse(RefusalReason::ForeignCluster);
        }
        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::ForeignCluster(outcomes)
                if outcomes == [
                    (pinned, JoinOutcome::Unavailable),
                    (other, JoinOutcome::Unavailable),
                ]
        ));
        assert_eq!(endpoint.pinned_cluster(), None);
    }

    #[tokio::test]
    async fn an_ambiguous_attempt_under_a_pin_outlasts_the_pin() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (pinned, other) = (addr(2), addr(3));
        pin_through(&mut joining, pinned).await;

        let round =
            task::spawn(
                async move { membership::join_round(endpoint, &[pinned, other], None).await },
            );
        let dial = timeout(Duration::from_secs(5), joining.dials.recv())
            .await
            .expect("the pinned address is dialed")
            .expect("a dial");
        assert_eq!(dial.addr, pinned);
        drop(dial);
        drop(accept_join(&mut joining, other).await);
        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::ClusterSeen(seen, _) if seen == pinned
        ));

        let universe = BTreeSet::from([addr(1), other]);
        assert_eq!(endpoint.release_pin_if_gone(&universe), Some(pinned));
        assert_eq!(
            endpoint.release_ambiguous_joins_if_gone(&universe),
            [pinned]
        );
        assert_matches!(
            form_once_settled(endpoint).await,
            Err(FormError::JoinAmbiguous(ambiguous)) if ambiguous == other
        );
    }

    /// The caller going away after the cluster answered cannot discard what the endpoint learned:
    /// the attempt runs on, and the pin it earned stands once it has finished.
    #[tokio::test]
    async fn a_canceled_caller_cannot_discard_earned_evidence() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed = addr(2);
        let (result_tx, result_rx) = oneshot::channel();
        endpoint.request_join(JoinRequest {
            addr: seed,
            result_tx,
            abandon_rx: None,
        });

        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        acceptor.admit(seed);
        drop(result_rx);
        drop(acceptor);

        assert_matches!(
            form_once_settled(endpoint).await,
            Err(FormError::ClusterPinned(pinned)) if pinned == seed
        );
        assert!(!endpoint.formed());
    }

    /// A connect which never resolves is abandoned with its caller, since nothing has been sent
    /// yet, and releases the permit; a connect which is still awaited holds it.
    #[tokio::test]
    async fn a_hung_connect_is_released_with_its_caller() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (result_tx, result_rx) = oneshot::channel();
        endpoint.request_join(JoinRequest {
            addr: addr(2),
            result_tx,
            abandon_rx: None,
        });
        let dial = joining.dials.recv().await.expect("a dial");

        assert_matches!(endpoint.form_cluster(), Err(FormError::JoinInFlight));

        drop(result_rx);
        assert!(form_once_settled(endpoint).await.is_ok());
        drop(dial);
    }

    /// A round abandons an attempt outlasting its timeout and counts it as unavailable. One still
    /// connecting leaves nothing behind. One past its `Join` handshake runs on, and its failure
    /// leaves the join ambiguous, which refuses a formation.
    #[tokio::test]
    async fn a_timed_out_attempt_is_unavailable_and_ambiguous_only_past_its_handshake() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (silent, answering) = (addr(2), addr(3));

        let round = task::spawn(async move {
            membership::join_round(
                endpoint,
                &[silent, answering],
                Some(Duration::from_millis(100)),
            )
            .await
        });
        let silent_dial = joining.dials.recv().await.expect("a dial");
        assert_eq!(silent_dial.addr, silent);
        let dial = joining.dials.recv().await.expect("a dial");
        assert_eq!(dial.addr, answering);
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::NoAdmission(outcomes)
                if outcomes == [
                    (silent, JoinOutcome::Unavailable),
                    (answering, JoinOutcome::Unavailable),
                ]
        ));
        assert_matches!(
            form_once_settled(endpoint).await,
            Err(FormError::JoinAmbiguous(ambiguous)) if ambiguous == answering
        );
        drop((silent_dial, acceptor));
    }

    /// Attempts are exclusive: the second is not even dialed until the first has resolved.
    #[tokio::test]
    async fn a_second_join_waits_for_the_first() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (first_tx, first_rx) = oneshot::channel();
        let (second_tx, _second_rx) = oneshot::channel();
        endpoint.request_join(JoinRequest {
            addr: addr(2),
            result_tx: first_tx,
            abandon_rx: None,
        });
        endpoint.request_join(JoinRequest {
            addr: addr(3),
            result_tx: second_tx,
            abandon_rx: None,
        });

        let first = joining.dials.recv().await.expect("the first dial");
        assert_eq!(first.addr, addr(2));
        assert!(
            timeout(Duration::from_millis(100), joining.dials.recv())
                .await
                .is_err(),
            "the second attempt dialed while the first was in flight"
        );

        let (connected, mut acceptor) = Acceptor::connected();
        assert!(first.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        acceptor.refuse(RefusalReason::NoCluster);
        assert_matches!(
            first_rx.await,
            Ok(Err(ConnectError::Refused(RefusalReason::NoCluster)))
        );

        let second = joining.dials.recv().await.expect("the second dial");
        assert_eq!(second.addr, addr(3));
    }

    struct PanickingTransport;

    impl Transport for PanickingTransport {
        type Connection = ScriptedConnection;

        fn data_streams(&self) -> Option<NonZeroUsize> {
            None
        }

        async fn connect(
            &self,
            _: SocketAddr,
            _: usize,
        ) -> Result<ConnectedControl<ScriptedConnection>, TransportError> {
            panic!("transport bug")
        }

        async fn accept(&self, _: usize) -> Result<ScriptedConnection, TransportError> {
            pending().await
        }
    }

    /// A panic before the `Join` handshake was sent proves the seed did not admit this node, so
    /// the attempt ends without blocking forming.
    #[tokio::test]
    async fn a_panicking_join_attempt_is_finished() {
        let (endpoint, _lane_dials, join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        task::spawn(join_loop(
            Arc::new(PanickingTransport),
            join_requests,
            endpoint,
        ));

        for seed in [addr(2), addr(3)] {
            let (result_tx, result_rx) = oneshot::channel();
            endpoint.request_join(JoinRequest {
                addr: seed,
                result_tx,
                abandon_rx: None,
            });
            assert!(
                timeout(Duration::from_secs(5), result_rx)
                    .await
                    .expect("the attempt ends")
                    .is_err()
            );
        }

        assert!(form_once_settled(endpoint).await.is_ok());
    }

    /// A transport whose control stream reader panics on the first frame the seed sends, and
    /// which hands the seed's ends of the control stream to the test.
    struct PanickingReaderTransport(UnboundedSender<SeedEnds>);

    struct SeedEnds {
        from_joiner: UnboundedReceiver<Vec<u8>>,
        to_joiner: UnboundedSender<Vec<u8>>,
    }

    impl Transport for PanickingReaderTransport {
        type Connection = PanickingReaderConnection;

        fn data_streams(&self) -> Option<NonZeroUsize> {
            None
        }

        async fn connect(
            &self,
            _: SocketAddr,
            _: usize,
        ) -> Result<ConnectedControl<PanickingReaderConnection>, TransportError> {
            let (joiner_tx, from_joiner) = unbounded_channel();
            let (to_joiner, joiner_rx) = unbounded_channel();
            self.0
                .send(SeedEnds {
                    from_joiner,
                    to_joiner,
                })
                .expect("the test holds the seed's ends");
            Ok(ConnectedControl {
                connection: PanickingReaderConnection,
                control_tx: ChannelSender::new(joiner_tx),
                control_rx: PanickingReceiver(joiner_rx),
            })
        }

        async fn accept(&self, _: usize) -> Result<PanickingReaderConnection, TransportError> {
            pending().await
        }
    }

    struct PanickingReaderConnection;

    impl Connection for PanickingReaderConnection {
        type Sender = ChannelSender;
        type Receiver = PanickingReceiver;

        async fn accept_control(
            &self,
        ) -> Result<(ChannelSender, PanickingReceiver), TransportError> {
            unreachable!("the dialing side opens the control stream")
        }

        async fn open_data(&self) -> Result<ChannelSender, TransportError> {
            unreachable!("a join opens no data streams")
        }

        async fn accept_data(&self) -> Result<Option<PanickingReceiver>, TransportError> {
            pending().await
        }
    }

    struct PanickingReceiver(UnboundedReceiver<Vec<u8>>);

    impl FrameReceiver for PanickingReceiver {
        async fn recv(&mut self) -> Result<Option<&[u8]>, TransportError> {
            self.0.recv().await;
            panic!("reader bug")
        }
    }

    /// A panic after the seed received the `Join` handshake proves nothing about admission, so
    /// forming is blocked until `ambiguous_join_bound` has passed.
    #[tokio::test(start_paused = true)]
    async fn a_join_attempt_panicking_after_its_handshake_is_ambiguous() {
        let mut config = EndpointConfig::new(addr(1));
        config.ambiguous_join_bound = Duration::from_secs(30);
        let (endpoint, _lane_dials, join_requests) = EndpointInner::for_tests(config);
        let (seed_ends_tx, mut seed_ends) = unbounded_channel();
        task::spawn(join_loop(
            Arc::new(PanickingReaderTransport(seed_ends_tx)),
            join_requests,
            endpoint,
        ));
        let seed = addr(2);
        let (result_tx, result_rx) = oneshot::channel();
        endpoint.request_join(JoinRequest {
            addr: seed,
            result_tx,
            abandon_rx: None,
        });

        let SeedEnds {
            mut from_joiner,
            to_joiner,
        } = seed_ends.recv().await.expect("a dial");
        from_joiner
            .recv()
            .await
            .expect("the joiner sends a handshake");
        to_joiner
            .send(Vec::new())
            .expect("the joiner reads its control stream");
        assert!(result_rx.await.is_err(), "the attempt panics");

        assert_matches!(
            form_once_settled(endpoint).await,
            Err(FormError::JoinAmbiguous(ambiguous)) if ambiguous == seed
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(endpoint.form_cluster().is_ok());
    }

    #[tokio::test]
    async fn an_oversize_join_snapshot_ends_the_attempt() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed = addr(2);
        let (result_tx, result_rx) = oneshot::channel();
        endpoint.request_join(JoinRequest {
            addr: seed,
            result_tx,
            abandon_rx: None,
        });

        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        acceptor.admit(seed);
        let max = MAX_SNAPSHOT_MEMBERS + membership::max_fences(endpoint.config().down_watermarks);
        let page = (0..=max)
            .map(|index| {
                Member::new(
                    NodeId::new(SocketAddr::from((
                        Ipv4Addr::LOCALHOST,
                        (index % 60_000) as u16,
                    ))),
                    MemberState::Up,
                )
            })
            .collect();
        acceptor.gossip(page, true);

        assert_matches!(
            timeout(Duration::from_secs(5), result_rx).await,
            Ok(Ok(Err(ConnectError::SnapshotTooLarge(limit)))) if limit == max
        );
    }

    /// A seed may hold fences above its cap up to the ceiling, and a joiner with the same cap
    /// accepts such a snapshot and keeps every fence in it.
    #[tokio::test]
    async fn a_join_snapshot_above_the_fence_cap_is_kept_whole() {
        let mut config = EndpointConfig::new(addr(1));
        config.down_watermarks = NonZeroUsize::new(2).expect("2 is not zero");
        let mut joining = joining_with(config);
        let endpoint = joining.endpoint;
        let seed = addr(2);
        let fences = (3..7)
            .map(|port| NodeId::new(addr(port)))
            .collect::<Vec<_>>();
        let snapshot = iter::once(Member::new(NodeId::new(seed), MemberState::Up))
            .chain(
                fences
                    .iter()
                    .map(|node| Member::new(*node, MemberState::Down)),
            )
            .collect();

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        acceptor.admit(seed);
        acceptor.gossip(snapshot, false);

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::Joined
        ));
        assert_eq!(
            endpoint.membership().fences(),
            fences.into_iter().collect::<HashSet<_>>()
        );
    }

    /// A complete snapshot which lists this incarnation as Down downs this node, and the join
    /// reports that rather than success.
    #[tokio::test]
    async fn a_snapshot_downing_this_incarnation_returns_downed() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed = addr(2);

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        acceptor.admit(seed);
        acceptor.gossip(
            vec![
                Member::new(NodeId::new(seed), MemberState::Up),
                Member::new(endpoint.node(), MemberState::Down),
            ],
            false,
        );

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::Downed
        ));
        assert!(endpoint.downed());
        assert_matches!(endpoint.form_cluster(), Err(FormError::Downed));
    }

    /// An accepted connection whose control stream is handed out once.
    struct InboundConnection(Mutex<Option<(ChannelSender, ChannelReceiver)>>);

    impl Connection for InboundConnection {
        type Sender = ChannelSender;
        type Receiver = ChannelReceiver;

        async fn accept_control(&self) -> Result<(ChannelSender, ChannelReceiver), TransportError> {
            Ok(lock(&self.0)
                .take()
                .expect("one control stream per connection"))
        }

        async fn open_data(&self) -> Result<ChannelSender, TransportError> {
            unreachable!("the accepting side opens no data stream")
        }

        async fn accept_data(&self) -> Result<Option<ChannelReceiver>, TransportError> {
            pending().await
        }
    }

    /// The test's end of a connection the endpoint accepted: the frames to send it and what it
    /// answered. Dropping it closes the connection.
    struct Dialer {
        to_acceptor: UnboundedSender<Vec<u8>>,
        from_acceptor: UnboundedReceiver<Vec<u8>>,
        accepted: JoinHandle<()>,
    }

    impl Dialer {
        fn accepted_by(endpoint: &'static EndpointInner) -> Dialer {
            let (to_acceptor, acceptor_rx) = unbounded_channel();
            let (acceptor_tx, from_acceptor) = unbounded_channel();
            let connection = InboundConnection(Mutex::new(Some((
                ChannelSender::new(acceptor_tx),
                ChannelReceiver {
                    frames: acceptor_rx,
                    current: Vec::new(),
                },
            ))));

            Dialer {
                to_acceptor,
                from_acceptor,
                accepted: task::spawn(run_accepted(connection, endpoint)),
            }
        }

        fn send(&self, bytes: Vec<u8>) {
            self.to_acceptor.send(bytes).expect("the acceptor reads");
        }

        fn send_handshake(&self, handshake: HandshakeV2) {
            self.send(
                Frame::Handshake(Handshake::new(handshake))
                    .encode_into(Vec::new())
                    .expect("handshake encodes"),
            );
        }

        async fn recv(&mut self) -> Vec<u8> {
            timeout(Duration::from_secs(5), self.from_acceptor.recv())
                .await
                .expect("the acceptor answers in time")
                .expect("the acceptor answers")
        }

        async fn reply_handshake(&mut self) -> HandshakeV2 {
            let bytes = self.recv().await;
            let envelope = HandshakeEnvelope::decode(&bytes)
                .expect("an envelope")
                .expect("a handshake");
            assert_eq!(envelope, HandshakeEnvelope::this_build());
            HandshakeV2::decode(&bytes).expect("a version 2 body")
        }

        async fn refusal(&mut self) -> RefusalReason {
            match Frame::from_bytes(&self.recv().await).expect("a frame") {
                Frame::Refused { reason } => reason,
                _ => panic!("not a refusal"),
            }
        }

        /// The acceptor answers and closes only once this side closed, proving it read the answer.
        async fn close(self) {
            drop(self.to_acceptor);
            timeout(Duration::from_secs(5), self.accepted)
                .await
                .expect("the acceptor closes in time")
                .expect("the acceptor does not panic");
        }
    }

    fn formed(port: u16) -> &'static EndpointInner {
        let (endpoint, _lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(port)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        endpoint
    }

    /// A version 4 dialer sends its newest body; this build reads its version 3 prefix, admits
    /// the joiner and answers with the body of the version negotiated, which the dialer decodes
    /// with that version's schema.
    #[tokio::test]
    async fn a_newer_dialer_is_answered_in_the_negotiated_version() {
        let endpoint = formed(1);
        let joiner = NodeId::new(addr(2));
        let mut dialer = Dialer::accepted_by(endpoint);

        dialer.send(synthetic::encode(
            synthetic::envelope(2, 4),
            Body::V4(HandshakeV4 {
                node: joiner,
                intent: HandshakeIntent::Join,
                cluster: None,
                codec: "postcard".to_string(),
                app_version: None,
                max_frame_size: 1_048_576,
                appended: 7,
            }),
        ));

        let reply = dialer.recv().await;
        let envelope = HandshakeEnvelope::decode(&reply)
            .expect("an envelope")
            .expect("a handshake");
        assert_eq!(envelope, HandshakeEnvelope::this_build());
        let version = synthetic::envelope(2, 4)
            .negotiate(envelope)
            .expect("a version in common");
        assert_eq!(version, 3);
        let Body::V2(body) = synthetic::decode(&reply, version) else {
            panic!("not a version 3 body");
        };
        assert_eq!(body.node, endpoint.node());
        assert_eq!(body.cluster, endpoint.committed_cluster());
        assert!(endpoint.membership().is_up(joiner));
    }

    /// This build sends its newest body to a version 4 acceptor, which reads it as version 3
    /// and answers in version 3, so the join completes and adopts the acceptor's cluster.
    #[tokio::test]
    async fn a_newer_acceptor_answers_in_the_negotiated_version() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed = addr(2);

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());

        let bytes = acceptor.joiner_bytes().await;
        let envelope = HandshakeEnvelope::decode(&bytes)
            .expect("an envelope")
            .expect("a handshake");
        let version = synthetic::envelope(2, 4)
            .negotiate(envelope)
            .expect("a version in common");
        assert_eq!(version, 3);
        let Body::V2(handshake) = synthetic::decode(&bytes, version) else {
            panic!("not a version 3 body");
        };
        assert_eq!(handshake.node, endpoint.node());
        assert_eq!(handshake.intent, HandshakeIntent::Join);
        assert_eq!(handshake.codec, "postcard");

        acceptor.send_bytes(synthetic::encode(
            synthetic::envelope(2, 4),
            Body::V2(v2(
                NodeId::new(seed),
                HandshakeIntent::Member,
                Some(acceptor.cluster),
            )),
        ));
        acceptor.gossip(vec![Member::new(NodeId::new(seed), MemberState::Up)], false);

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::Joined
        ));
        assert_eq!(endpoint.committed_cluster(), Some(acceptor.cluster));
    }

    /// A version 2 dialer, a node of 0.6, is answered in version 2, so a rolling upgrade from it
    /// keeps working, and the connection never carries a trace trailer.
    #[tokio::test]
    async fn a_version_2_dialer_is_answered_in_version_2() {
        let endpoint = formed(1);
        let joiner = NodeId::new(addr(2));
        let mut dialer = Dialer::accepted_by(endpoint);

        dialer.send(synthetic::encode(
            synthetic::envelope(2, 2),
            Body::V2(v2(joiner, HandshakeIntent::Join, None)),
        ));

        let reply = dialer.recv().await;
        let envelope = HandshakeEnvelope::decode(&reply)
            .expect("an envelope")
            .expect("a handshake");
        let version = synthetic::envelope(2, 2)
            .negotiate(envelope)
            .expect("a version in common");
        assert_eq!(version, 2);
        let Body::V2(body) = synthetic::decode(&reply, version) else {
            panic!("not a version 2 body");
        };
        assert_eq!(body.node, endpoint.node());
        assert!(endpoint.membership().is_up(joiner));
    }

    /// This build joins through a version 2 acceptor, a node of 0.6, which answers in version 2,
    /// so the join completes in the version both speak.
    #[tokio::test]
    async fn a_version_2_acceptor_answers_in_version_2() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed = addr(2);

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());

        let bytes = acceptor.joiner_bytes().await;
        let envelope = HandshakeEnvelope::decode(&bytes)
            .expect("an envelope")
            .expect("a handshake");
        let version = synthetic::envelope(2, 2)
            .negotiate(envelope)
            .expect("a version in common");
        assert_eq!(version, 2);

        acceptor.send_bytes(synthetic::encode(
            synthetic::envelope(2, 2),
            Body::V2(v2(
                NodeId::new(seed),
                HandshakeIntent::Member,
                Some(acceptor.cluster),
            )),
        ));
        acceptor.gossip(vec![Member::new(NodeId::new(seed), MemberState::Up)], false);

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::Joined
        ));
        assert_eq!(endpoint.committed_cluster(), Some(acceptor.cluster));
    }

    /// Without a version in common the acceptor answers with its bare envelope and closes, and
    /// the dialer fails the attempt as incompatible, naming both ranges.
    #[tokio::test]
    async fn disjoint_versions_are_incompatible_in_both_directions() {
        let endpoint = formed(1);
        let joiner = NodeId::new(addr(2));
        let mut dialer = Dialer::accepted_by(endpoint);
        dialer.send(synthetic::encode(
            synthetic::envelope(4, 5),
            Body::V4(HandshakeV4 {
                node: joiner,
                intent: HandshakeIntent::Join,
                cluster: None,
                codec: "postcard".to_string(),
                app_version: None,
                max_frame_size: 1_048_576,
                appended: 7,
            }),
        ));

        let reply = dialer.recv().await;
        assert_eq!(
            reply,
            HandshakeEnvelope::this_build()
                .encode()
                .expect("envelope encodes")
        );
        let envelope = HandshakeEnvelope::decode(&reply)
            .expect("an envelope")
            .expect("a handshake");
        assert_matches!(
            synthetic::envelope(4, 5).negotiate(envelope),
            Err(HandshakeError::Incompatible { .. })
        );
        dialer.close().await;
        assert!(!endpoint.membership().is_up(joiner));

        let mut joining = joining(3);
        let seed = addr(4);
        let (result_tx, result_rx) = oneshot::channel();
        joining.endpoint.request_join(JoinRequest {
            addr: seed,
            result_tx,
            abandon_rx: None,
        });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_bytes().await;
        acceptor.send_bytes(
            synthetic::envelope(4, 5)
                .encode()
                .expect("envelope encodes"),
        );

        let result = timeout(Duration::from_secs(5), result_rx)
            .await
            .expect("the attempt ends")
            .expect("the attempt reports");
        assert_matches!(
            result,
            Err(ConnectError::Handshake(HandshakeError::Incompatible { ours, theirs }))
                if ours == (2..=3) && theirs == (4..=5)
        );
        assert_eq!(joining.endpoint.pinned_cluster(), None);
    }

    /// A member handshake naming another cluster is refused as foreign, in both directions,
    /// while one naming this cluster, or none, is admitted as before.
    #[tokio::test]
    async fn a_member_of_another_cluster_is_refused() {
        let endpoint = formed(1);
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        let this_cluster = endpoint.committed_cluster();
        let other = ClusterId::new();

        let mut dialer = Dialer::accepted_by(endpoint);
        dialer.send_handshake(v2(member, HandshakeIntent::Member, Some(other)));
        assert_eq!(dialer.refusal().await, RefusalReason::ForeignCluster);
        dialer.close().await;

        assert!(matches!(
            admit_inbound(
                member,
                HandshakeIntent::Member,
                this_cluster,
                "postcard",
                None,
                endpoint
            ),
            Admission::Admit(..)
        ));
        assert!(matches!(
            admit_inbound(
                member,
                HandshakeIntent::Member,
                None,
                "postcard",
                None,
                endpoint
            ),
            Admission::Admit(..)
        ));

        assert_matches!(
            check_dialed(&greeting(member, Some(other)), addr(2), None, endpoint),
            Err(ConnectError::ForeignCluster(cluster)) if cluster == other
        );
        assert!(check_dialed(&greeting(member, this_cluster), addr(2), None, endpoint).is_ok());
        assert!(check_dialed(&greeting(member, None), addr(2), None, endpoint).is_ok());
    }

    /// A join naming another cluster is refused as foreign and admits nothing. A formed node's
    /// own join names its cluster, so a seed of another cluster refuses it. A seed answering with
    /// another cluster fails the attempt on the joiner's side too. Both sides record the
    /// other cluster as foreign.
    #[tokio::test]
    async fn a_joiner_of_another_cluster_is_refused() {
        let endpoint = formed(1);
        let joiner = NodeId::new(addr(2));
        let joiner_cluster = ClusterId::new();
        let mut dialer = Dialer::accepted_by(endpoint);
        dialer.send_handshake(v2(joiner, HandshakeIntent::Join, Some(joiner_cluster)));
        assert_eq!(dialer.refusal().await, RefusalReason::ForeignCluster);
        dialer.close().await;
        assert!(!endpoint.membership().is_up(joiner));
        assert_eq!(
            endpoint.state_rx().borrow().foreign_clusters(),
            [ForeignCluster::new(addr(2), joiner_cluster)]
        );

        let mut joining = joining(3);
        let endpoint = joining.endpoint;
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let seed = addr(4);

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        assert_eq!(
            acceptor.joiner_handshake().await.cluster,
            endpoint.committed_cluster()
        );
        acceptor.refuse(RefusalReason::ForeignCluster);
        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::ForeignCluster(_)
        ));

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        acceptor.admit(seed);
        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::ForeignCluster(_)
        ));
        assert_ne!(endpoint.committed_cluster(), Some(acceptor.cluster));
        assert_eq!(
            endpoint.state_rx().borrow().foreign_clusters(),
            [ForeignCluster::new(seed, acceptor.cluster)]
        );
    }

    /// A node of another cluster at the address of a dead incarnation is refused as foreign, not
    /// as down; one naming this cluster, or none, still meets the Down fence.
    #[test]
    fn a_foreign_cluster_refusal_precedes_an_old_down_fence() {
        let old_cluster = formed(1);
        let new_cluster = formed(2);
        let peer = new_cluster.node();
        old_cluster.update(|membership, _| membership.add_up(peer));
        old_cluster.node_death(peer, DeathCause::Manual);

        for intent in [HandshakeIntent::Join, HandshakeIntent::Member] {
            match admit_inbound(
                peer,
                intent,
                new_cluster.effective_cluster(),
                "postcard",
                None,
                old_cluster,
            ) {
                Admission::Refuse(RefusalReason::ForeignCluster) => {}
                Admission::Refuse(reason) => panic!("expected ForeignCluster, got {reason:?}"),
                _ => panic!("expected ForeignCluster refusal"),
            }
            for cluster in [old_cluster.effective_cluster(), None] {
                assert!(matches!(
                    admit_inbound(peer, intent, cluster, "postcard", None, old_cluster),
                    Admission::Refuse(RefusalReason::Down)
                ));
            }
        }
    }

    /// A dialed node of another cluster at the address of a dead incarnation fails as foreign,
    /// not as dead; one naming this cluster, or none, still meets the Down fence.
    #[test]
    fn a_dialed_foreign_cluster_precedes_an_old_down_fence() {
        let old_cluster = formed(1);
        let new_cluster = formed(2);
        let peer = new_cluster.node();
        old_cluster.update(|membership, _| membership.add_up(peer));
        old_cluster.node_death(peer, DeathCause::Manual);
        let foreign = new_cluster.effective_cluster();

        assert_matches!(
            check_dialed(&greeting(peer, foreign), addr(2), None, old_cluster),
            Err(ConnectError::ForeignCluster(cluster)) if Some(cluster) == foreign
        );
        for cluster in [old_cluster.effective_cluster(), None] {
            assert_matches!(
                check_dialed(&greeting(peer, cluster), addr(2), None, old_cluster),
                Err(ConnectError::Dead)
            );
        }
    }

    /// A joiner which is no cluster names none, adopts its seed's cluster once the snapshot is
    /// complete and publishes it.
    #[tokio::test]
    async fn a_joiner_adopts_the_cluster_of_its_seed() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed = addr(2);

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        assert_eq!(acceptor.joiner_handshake().await.cluster, None);
        acceptor.admit(seed);
        acceptor.gossip(vec![Member::new(NodeId::new(seed), MemberState::Up)], false);

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::Joined
        ));
        assert_eq!(endpoint.committed_cluster(), Some(acceptor.cluster));
        assert_eq!(endpoint.effective_cluster(), Some(acceptor.cluster));
        assert_eq!(
            endpoint.state_rx().borrow().cluster(),
            Some(acceptor.cluster)
        );
        assert_eq!(endpoint.pinned_cluster(), None);
    }

    /// While a member is outside this node's component, a join from a new address is answered
    /// `JoinsHeld` and admits nothing, but a younger incarnation at the unreachable member's
    /// address supersedes it. With every member reachable again, the held joiner is admitted.
    #[tokio::test]
    async fn joins_are_held_while_a_member_is_unreachable() {
        let endpoint = formed(1);
        let unreachable = NodeId::new(addr(2));
        endpoint.update(|membership, reachability| {
            membership.add_up(unreachable);
            reachability.observe(unreachable, false);
        });
        let joiner = NodeId::new(addr(3));

        let mut dialer = Dialer::accepted_by(endpoint);
        dialer.send_handshake(v2(joiner, HandshakeIntent::Join, None));
        assert_eq!(dialer.refusal().await, RefusalReason::JoinsHeld);
        dialer.close().await;
        assert!(!endpoint.membership().is_up(joiner));

        let successor = NodeId::new(addr(2));
        let mut dialer = Dialer::accepted_by(endpoint);
        dialer.send_handshake(v2(successor, HandshakeIntent::Join, None));
        assert_eq!(dialer.reply_handshake().await.node, endpoint.node());
        assert!(endpoint.membership().is_up(successor));
        assert!(endpoint.membership().is_down(unreachable));

        let mut dialer = Dialer::accepted_by(endpoint);
        dialer.send_handshake(v2(joiner, HandshakeIntent::Join, None));
        assert_eq!(dialer.reply_handshake().await.node, endpoint.node());
        assert!(endpoint.membership().is_up(joiner));
    }

    /// A leaving node gossips nothing anymore, so no other member would learn of a joiner it
    /// admitted: a join is answered `JoinsHeld` and admits nothing.
    #[tokio::test(start_paused = true)]
    async fn joins_are_held_while_this_node_leaves() {
        let (endpoint, mut lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        endpoint
            .send(
                member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane opens");
        let _unanswered = lane_dials.try_recv().expect("the lane is dialed");
        let departure = task::spawn(endpoint.leave());
        while !endpoint.leaving() {
            task::yield_now().await;
        }
        let joiner = NodeId::new(addr(3));

        let mut dialer = Dialer::accepted_by(endpoint);
        dialer.send_handshake(v2(joiner, HandshakeIntent::Join, None));
        assert_eq!(dialer.refusal().await, RefusalReason::JoinsHeld);
        dialer.close().await;
        assert!(!endpoint.membership().is_up(joiner));
        departure.abort();
    }

    /// A held join ends the round at once as `Held`, without trying further seeds, and pins
    /// nothing, since the seed admitted nobody.
    #[tokio::test]
    async fn a_held_join_ends_the_round_as_held() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let (seed, other) = (addr(2), addr(3));

        let round =
            task::spawn(
                async move { membership::join_round(endpoint, &[seed, other], None).await },
            );
        let dial = joining.dials.recv().await.expect("a dial");
        assert_eq!(dial.addr, seed);
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        acceptor.refuse(RefusalReason::JoinsHeld);

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::Held(held, _) if held == seed
        ));
        assert!(
            joining.dials.try_recv().is_err(),
            "no further seed is dialed"
        );
        assert_eq!(endpoint.pinned_cluster(), None);
        assert_eq!(endpoint.committed_cluster(), None);
    }

    /// A probe gets the reply handshake naming this node's cluster, from another cluster too,
    /// and nothing else: no snapshot follows and nobody is admitted. An unformed node answers it
    /// naming no cluster.
    #[tokio::test]
    async fn a_probe_is_answered_and_never_admitted() {
        let endpoint = formed(1);
        let prober = NodeId::new(addr(2));
        let mut dialer = Dialer::accepted_by(endpoint);
        dialer.send_handshake(v2(prober, HandshakeIntent::Probe, Some(ClusterId::new())));

        let reply = dialer.reply_handshake().await;
        assert_eq!(reply.node, endpoint.node());
        assert_eq!(reply.cluster, endpoint.committed_cluster());
        assert!(
            timeout(Duration::from_millis(100), dialer.from_acceptor.recv())
                .await
                .is_err(),
            "a probe is answered with the handshake alone"
        );
        dialer.close().await;
        assert!(!endpoint.membership().is_up(prober));

        let (unformed, _lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(3)));
        let mut dialer = Dialer::accepted_by(unformed);
        dialer.send_handshake(v2(prober, HandshakeIntent::Probe, None));
        assert_eq!(dialer.reply_handshake().await.cluster, None);
        dialer.close().await;
    }

    /// How a scripted seed fails a join attempt after the `Join` handshake was sent.
    #[derive(Debug, Clone, Copy)]
    enum PostSendFailure {
        Unwritable,
        Closed,
        Undecodable,
        NotAHandshake,
        OtherAddress,
        DeadIncarnation,
        NoClusterId,
    }

    /// Every failure after the `Join` handshake was sent which proves nothing about admission
    /// leaves the attempt ambiguous, which blocks forming at once.
    #[tokio::test]
    async fn a_join_failing_after_its_handshake_is_ambiguous() {
        for failure in [
            PostSendFailure::Unwritable,
            PostSendFailure::Closed,
            PostSendFailure::Undecodable,
            PostSendFailure::NotAHandshake,
            PostSendFailure::OtherAddress,
            PostSendFailure::DeadIncarnation,
            PostSendFailure::NoClusterId,
        ] {
            let mut joining = joining(1);
            let endpoint = joining.endpoint;
            let seed = addr(2);
            let dead = NodeId::new(seed);
            if matches!(failure, PostSendFailure::DeadIncarnation) {
                endpoint.update(|membership, _| membership.add_up(dead));
                endpoint.node_death(dead, DeathCause::Manual);
            }

            let round =
                task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
            let dial = joining.dials.recv().await.expect("a dial");
            let (connected, mut acceptor) = Acceptor::connected();
            if matches!(failure, PostSendFailure::Unwritable) {
                drop(acceptor);
                assert!(dial.answer.send(connected).is_ok());
            } else {
                assert!(dial.answer.send(connected).is_ok());
                acceptor.joiner_handshake().await;
                let reply = |node, cluster| {
                    Frame::Handshake(Handshake::new(v2(node, HandshakeIntent::Member, cluster)))
                };
                match failure {
                    PostSendFailure::Closed => drop(acceptor),
                    PostSendFailure::Undecodable => acceptor.send_bytes(vec![0xff; 8]),
                    PostSendFailure::NotAHandshake => acceptor.gossip(Vec::new(), false),
                    PostSendFailure::OtherAddress => acceptor.admit(addr(9)),
                    PostSendFailure::DeadIncarnation => {
                        acceptor.send(&reply(dead, Some(acceptor.cluster)));
                    }
                    PostSendFailure::NoClusterId => acceptor.send(&reply(NodeId::new(seed), None)),
                    PostSendFailure::Unwritable => unreachable!("handled above"),
                }
            }

            assert!(
                matches!(
                    round.await.expect("the round completes"),
                    JoinRound::NoAdmission(_)
                ),
                "{failure:?}"
            );
            assert_matches!(
                endpoint.form_cluster(),
                Err(FormError::JoinAmbiguous(ambiguous)) if ambiguous == seed,
                "{failure:?}"
            );
            assert_eq!(endpoint.pinned_cluster(), None, "{failure:?}");
        }
    }

    /// A seed which never answers the `Join` handshake leaves the attempt ambiguous; forming is
    /// blocked until `ambiguous_join_bound` has passed.
    #[tokio::test(start_paused = true)]
    async fn a_silent_seed_blocks_forming_for_the_ambiguous_join_bound() {
        let mut config = EndpointConfig::new(addr(1));
        config.ambiguous_join_bound = Duration::from_secs(30);
        let mut joining = joining_with(config);
        let endpoint = joining.endpoint;
        let seed = addr(2);

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::NoAdmission(_)
        ));

        assert_matches!(
            endpoint.form_cluster(),
            Err(FormError::JoinAmbiguous(ambiguous)) if ambiguous == seed
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        assert!(endpoint.form_cluster().is_ok());
    }

    /// A refusal from the address of an ambiguous attempt proving that it has restarted lifts the
    /// ambiguity, so forming proceeds.
    #[tokio::test]
    async fn a_restart_lifts_an_ambiguous_join() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed = addr(2);

        for refuse in [false, true] {
            let round =
                task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
            let dial = joining.dials.recv().await.expect("a dial");
            let (connected, mut acceptor) = Acceptor::connected();
            assert!(dial.answer.send(connected).is_ok());
            acceptor.joiner_handshake().await;
            if refuse {
                acceptor.refuse(RefusalReason::NoCluster);
            } else {
                drop(acceptor);
            }
            round.await.expect("the round completes");
        }

        assert!(endpoint.form_cluster().is_ok());
    }

    /// Which failures leave a join attempt ambiguous once its handshake was sent: everything but
    /// a refusal, a reply of another cluster, an incompatible answer and an end on this side.
    #[test]
    fn only_failures_short_of_an_answer_leave_a_join_ambiguous() {
        let ambiguous = [
            ConnectError::Transport(TransportError::other(io::Error::other("lost"))),
            ConnectError::Closed,
            ConnectError::DataStreams(1),
            ConnectError::HandshakeTimeout,
            ConnectError::NotAHandshake,
            ConnectError::Identity,
            ConnectError::AddressMismatch {
                advertised: addr(1),
                dialed: addr(2),
            },
            ConnectError::Dead,
            ConnectError::SnapshotTooLarge(1),
            ConnectError::NoClusterId,
        ];
        for error in ambiguous {
            assert!(error.leaves_join_ambiguous(), "{error:?}");
            assert!(!error.proves_restart(), "{error:?}");
        }

        for error in [
            ConnectError::Refused(RefusalReason::NoCluster),
            ConnectError::Refused(RefusalReason::Joining),
        ] {
            assert!(!error.leaves_join_ambiguous(), "{error:?}");
            assert!(error.proves_restart(), "{error:?}");
        }

        let definitive = [
            ConnectError::Refused(RefusalReason::UnknownMember),
            ConnectError::Refused(RefusalReason::Down),
            ConnectError::Refused(RefusalReason::JoinsHeld),
            ConnectError::Refused(RefusalReason::ForeignCluster),
            ConnectError::ForeignCluster(ClusterId::new()),
        ];
        for error in definitive {
            assert!(!error.leaves_join_ambiguous(), "{error:?}");
            assert!(!error.proves_restart(), "{error:?}");
        }

        for error in [
            ConnectError::Handshake(HandshakeError::Magic(0)),
            ConnectError::SelfDowned,
            ConnectError::Abandoned,
        ] {
            assert!(!error.leaves_join_ambiguous(), "{error:?}");
        }
    }

    /// A probe sends a `Probe` handshake, answers with the cluster the reply names and closes the
    /// connection right after.
    #[tokio::test]
    async fn a_probe_reads_the_reply_handshake_and_closes() {
        let (endpoint, _lane_dials, _join_requests, probe_requests) =
            EndpointInner::for_tests_with_probes(EndpointConfig::new(addr(1)), 0);
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(probe_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            probe_requests,
            endpoint,
        ));
        let seed = addr(2);

        let probe = endpoint.request_probe(seed);
        let dial = dials.recv().await.expect("a dial");
        assert_eq!(dial.addr, seed);
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        assert_eq!(
            acceptor.joiner_handshake().await.intent,
            HandshakeIntent::Probe
        );
        acceptor.admit(seed);

        assert_eq!(
            probe
                .await
                .expect("the probe is answered")
                .expect("the probe succeeds"),
            Some(acceptor.cluster)
        );
        assert!(
            acceptor.from_joiner.recv().await.is_none(),
            "the prober closes after the reply"
        );
    }

    /// A snapshot cut short leaves the seed's cluster provisional: it is the effective one while
    /// the pin lasts, but neither committed nor published. Once discovery drops the seed the pin
    /// goes with it, so forming mints a cluster of its own.
    #[tokio::test]
    async fn a_truncated_snapshot_keeps_the_cluster_provisional() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed = addr(2);

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        acceptor.admit(seed);
        acceptor.gossip(vec![Member::new(NodeId::new(seed), MemberState::Up)], true);
        let provisional = acceptor.cluster;
        drop(acceptor);

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::ClusterSeen(pinned, _) if pinned == seed
        ));
        assert_eq!(endpoint.committed_cluster(), None);
        assert_eq!(endpoint.effective_cluster(), Some(provisional));
        assert_eq!(endpoint.state_rx().borrow().cluster(), None);

        assert_eq!(
            endpoint.release_pin_if_gone(&BTreeSet::from([addr(1)])),
            Some(seed)
        );
        assert_eq!(
            endpoint.release_ambiguous_joins_if_gone(&BTreeSet::from([addr(1)])),
            [seed]
        );
        assert_eq!(endpoint.effective_cluster(), None);
        endpoint.form_cluster().expect("an unpinned endpoint forms");
        let formed = endpoint.committed_cluster().expect("forming commits an ID");
        assert_ne!(formed, provisional);
        assert_eq!(endpoint.state_rx().borrow().cluster(), Some(formed));
    }

    /// The provisional cluster rides every further join: an independently formed cluster refuses
    /// it as foreign, and the pin stays on the cluster which admitted this node first.
    #[tokio::test]
    async fn a_provisional_cluster_is_refused_by_another_cluster() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed_a = addr(2);

        let round =
            task::spawn(async move { membership::join_round(endpoint, &[seed_a], None).await });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        acceptor.admit(seed_a);
        acceptor.gossip(
            vec![Member::new(NodeId::new(seed_a), MemberState::Up)],
            true,
        );
        let cluster_a = acceptor.cluster;
        drop(acceptor);
        round.await.expect("the round completes");

        let seed_b = formed(3);
        let (result_tx, result_rx) = oneshot::channel();
        endpoint.request_join(JoinRequest {
            addr: seed_b.node().addr(),
            result_tx,
            abandon_rx: None,
        });
        let dial = joining.dials.recv().await.expect("a dial");
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        let handshake = acceptor.joiner_handshake().await;
        assert_eq!(handshake.cluster, Some(cluster_a));
        let Admission::Refuse(reason) = admit_inbound(
            handshake.node,
            handshake.intent,
            handshake.cluster,
            "postcard",
            None,
            seed_b,
        ) else {
            panic!("the other cluster admits the joiner");
        };
        assert_eq!(reason, RefusalReason::ForeignCluster);
        acceptor.refuse(reason);

        assert_matches!(
            timeout(Duration::from_secs(5), result_rx).await,
            Ok(Ok(Err(ConnectError::Refused(
                RefusalReason::ForeignCluster
            ))))
        );
        assert!(!seed_b.membership().is_up(endpoint.node()));
        assert_eq!(endpoint.pinned_cluster(), Some(seed_a));
        assert_eq!(endpoint.effective_cluster(), Some(cluster_a));
        assert_matches!(
            endpoint.form_cluster(),
            Err(FormError::ClusterPinned(pinned)) if pinned == seed_a
        );
    }

    /// A connection its peer closes cleanly is no loss.
    #[cfg(feature = "metrics")]
    #[tokio::test]
    async fn a_clean_close_counts_no_connection_loss() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let endpoint = formed(1);
        let peer = InboundPeer::admitted_by(endpoint, 2).await;
        let node = peer.node;

        drop(peer);
        eventually(|| !endpoint.inbound_open(node)).await;
        assert_eq!(connection_losses(&snapshotter), []);
    }

    /// A frame that cannot be decoded is a protocol violation, counted once with its reason.
    #[cfg(feature = "metrics")]
    #[tokio::test]
    async fn a_protocol_violation_counts_one_connection_loss() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let endpoint = formed(1);
        let peer = InboundPeer::admitted_by(endpoint, 2).await;

        peer.to_acceptor
            .send(vec![0xff; 8])
            .expect("the acceptor reads");
        eventually(|| !endpoint.inbound_open(peer.node)).await;
        assert_eq!(
            connection_losses(&snapshotter),
            [("decode_failure".to_owned(), 1)]
        );
    }

    /// A connection which fails after its streams have ended cleanly is still one connection loss.
    #[cfg(feature = "metrics")]
    #[tokio::test]
    async fn a_failed_connection_counts_one_connection_loss_after_clean_streams() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let endpoint = formed(1);
        let mut peer = InboundPeer::admitted_by(endpoint, 2).await;
        let node = peer.node;

        let (closed_tx, _) = unbounded_channel();
        drop(mem::replace(&mut peer.to_acceptor, closed_tx));
        drop(peer.open_stream());
        peer.fail();
        eventually(|| !endpoint.inbound_open(node)).await;
        assert_eq!(
            connection_losses(&snapshotter),
            [("connection_failed".to_owned(), 1)]
        );
    }

    /// Two streams of one connection failing together are one connection loss.
    #[cfg(feature = "metrics")]
    #[tokio::test]
    async fn concurrent_stream_failures_count_one_connection_loss() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let endpoint = formed(1);
        let peer = InboundPeer::admitted_by(endpoint, 2).await;
        let stream = peer.open_stream();

        stream.0.send(vec![0xff; 8]).expect("the acceptor reads");
        peer.to_acceptor
            .send(vec![0xff; 8])
            .expect("the acceptor reads");
        eventually(|| !endpoint.inbound_open(peer.node)).await;
        let losses = connection_losses(&snapshotter);
        assert_eq!(
            losses.iter().map(|(_, count)| count).sum::<u64>(),
            1,
            "{losses:?}"
        );
    }

    /// Every `tellus_cluster_connections_lost_total` series with a count, by reason.
    #[cfg(feature = "metrics")]
    fn connection_losses(snapshotter: &Snapshotter) -> Vec<(String, u64)> {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| key.key().name() == "tellus_cluster_connections_lost_total")
            .filter_map(|(key, _, _, value)| match value {
                DebugValue::Counter(count) if count > 0 => {
                    let reason = key
                        .key()
                        .labels()
                        .next()
                        .expect("a reason")
                        .value()
                        .to_owned();
                    Some((reason, count))
                }
                _ => None,
            })
            .collect()
    }

    /// An accepted connection whose control stream is handed out once and whose data streams
    /// arrive as the test opens them, until it closes them all.
    struct StreamingConnection {
        control: Mutex<Option<(ChannelSender, ChannelReceiver)>>,
        data: tokio::sync::Mutex<UnboundedReceiver<Result<ChannelReceiver, TransportError>>>,
    }

    impl Connection for StreamingConnection {
        type Sender = ChannelSender;
        type Receiver = ChannelReceiver;

        async fn accept_control(&self) -> Result<(ChannelSender, ChannelReceiver), TransportError> {
            Ok(lock(&self.control)
                .take()
                .expect("one control stream per connection"))
        }

        async fn open_data(&self) -> Result<ChannelSender, TransportError> {
            unreachable!("the accepting side opens no data stream")
        }

        async fn accept_data(&self) -> Result<Option<ChannelReceiver>, TransportError> {
            self.data.lock().await.recv().await.transpose()
        }
    }

    /// The test's end of a member's connection the endpoint accepted, with data streams. Dropping
    /// it, and every stream it opened, closes the connection.
    struct InboundPeer {
        node: NodeId,
        to_acceptor: UnboundedSender<Vec<u8>>,
        streams: UnboundedSender<Result<ChannelReceiver, TransportError>>,
        from_acceptor: UnboundedReceiver<Vec<u8>>,
    }

    impl InboundPeer {
        /// Admitted as a member, once the endpoint reads its connection.
        async fn admitted_by(endpoint: &'static EndpointInner, port: u16) -> InboundPeer {
            let node = NodeId::new(addr(port));
            endpoint.update(|membership, _| membership.add_up(node));
            let peer = InboundPeer::handshaking(endpoint, node, HandshakeIntent::Member)
                .await
                .expect("a member is admitted");
            eventually(|| endpoint.inbound_open(node)).await;
            peer
        }

        /// The connection of a node the endpoint already knows, once it answered the handshake:
        /// admitted, or refused with the reason it gives.
        async fn handshaking(
            endpoint: &'static EndpointInner,
            node: NodeId,
            intent: HandshakeIntent,
        ) -> Result<InboundPeer, RefusalReason> {
            let (to_acceptor, acceptor_rx) = unbounded_channel();
            let (acceptor_tx, mut from_acceptor) = unbounded_channel();
            let (streams, streams_rx) = unbounded_channel();
            let connection = StreamingConnection {
                control: Mutex::new(Some((
                    ChannelSender::new(acceptor_tx),
                    ChannelReceiver {
                        frames: acceptor_rx,
                        current: Vec::new(),
                    },
                ))),
                data: tokio::sync::Mutex::new(streams_rx),
            };
            task::spawn(run_accepted(connection, endpoint));

            to_acceptor
                .send(
                    Frame::Handshake(Handshake::new(v2(node, intent, None)))
                        .encode_into(Vec::new())
                        .expect("handshake encodes"),
                )
                .expect("the acceptor reads");
            let answer = timeout(Duration::from_secs(5), from_acceptor.recv())
                .await
                .expect("the acceptor answers in time")
                .expect("the acceptor answers");
            if let Frame::Refused { reason } = Frame::from_bytes(&answer).expect("frame decodes") {
                return Err(reason);
            }
            Ok(InboundPeer {
                node,
                to_acceptor,
                streams,
                from_acceptor,
            })
        }

        /// A member handshake the dialer gives up right after sending it, so the acceptor's
        /// answer finds the connection gone.
        fn abort_handshake(endpoint: &'static EndpointInner, node: NodeId) {
            let (to_acceptor, acceptor_rx) = unbounded_channel();
            let (acceptor_tx, from_acceptor) = unbounded_channel::<Vec<u8>>();
            let (_streams, streams_rx) = unbounded_channel();
            let connection = StreamingConnection {
                control: Mutex::new(Some((
                    ChannelSender::new(acceptor_tx),
                    ChannelReceiver {
                        frames: acceptor_rx,
                        current: Vec::new(),
                    },
                ))),
                data: tokio::sync::Mutex::new(streams_rx),
            };
            drop(from_acceptor);
            to_acceptor
                .send(
                    Frame::Handshake(Handshake::new(member_handshake(node)))
                        .encode_into(Vec::new())
                        .expect("handshake encodes"),
                )
                .expect("the acceptor reads");
            task::spawn(run_accepted(connection, endpoint));
        }

        fn send(&self, frame: &Frame<'_>) {
            self.to_acceptor
                .send(frame.encode_into(Vec::new()).expect("frame encodes"))
                .expect("the acceptor reads");
        }

        /// Waits for the acceptor's answer to the drain marker, skipping the setup frames.
        async fn drain_ack(&mut self) {
            timeout(Duration::from_secs(5), async {
                loop {
                    let bytes = self
                        .from_acceptor
                        .recv()
                        .await
                        .expect("the acceptor answers the drain");
                    if Frame::from_bytes(&bytes).expect("frame decodes") == Frame::DrainAck {
                        return;
                    }
                }
            })
            .await
            .expect("the drain is acknowledged in time");
        }

        /// Whether the acceptor has answered the drain marker by now.
        fn drain_acked(&mut self) -> bool {
            drain_acked(&mut self.from_acceptor)
        }

        /// Closes the connection, every stream included, keeping what the acceptor sends.
        fn close(self) -> UnboundedReceiver<Vec<u8>> {
            self.from_acceptor
        }

        fn open_stream(&self) -> DataStream {
            let (frames_tx, frames) = unbounded_channel();
            self.streams
                .send(Ok(ChannelReceiver {
                    frames,
                    current: Vec::new(),
                }))
                .expect("the acceptor accepts streams");
            DataStream(frames_tx)
        }

        /// Fails the connection, as a reset or a timeout does, rather than closing it.
        #[cfg(feature = "metrics")]
        fn fail(&self) {
            self.streams
                .send(Err(TransportError::other("connection reset")))
                .expect("the acceptor accepts streams");
        }
    }

    struct DataStream(UnboundedSender<Vec<u8>>);

    impl DataStream {
        fn send(&self, frame: &Frame<'_>) {
            self.0
                .send(frame.encode_into(Vec::new()).expect("frame encodes"))
                .expect("the acceptor reads");
        }
    }

    /// A local actor which a peer's frames are delivered to, watching one of the peer's actors.
    struct Recipient {
        self_ref: SelfRef<u64>,
        incoming_rx: channel::Receiver<Envelope<u64>>,
        _watcher_registration: WatcherRegistration,
        received: Vec<Incoming<u64>>,
    }

    impl Recipient {
        fn watching(endpoint: &'static EndpointInner, peer: NodeId, target: ActorId) -> Self {
            let (self_ref, mailbox) =
                SelfRef::<u64>::new(ActorId::new(), MailboxCapacity::Unbounded);
            endpoint.registry().bind(self_ref.actor_ref());
            endpoint
                .watchers()
                .add(peer, target, self_ref.make_watcher());
            let (incoming_rx, watcher_registration) = mailbox.split();
            Recipient {
                self_ref,
                incoming_rx,
                _watcher_registration: watcher_registration,
                received: Vec::new(),
            }
        }

        fn id(&self) -> ActorId {
            self.self_ref.actor_ref().actor_id()
        }

        fn poll(&mut self) -> usize {
            self.received.extend(
                self.incoming_rx
                    .try_iter()
                    .map(|envelope| envelope.incoming),
            );
            self.received.len()
        }

        async fn receive(&mut self, count: usize) {
            timeout(Duration::from_secs(5), async {
                while self.poll() < count {
                    sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the frames arrive in time");
        }

        /// What arrived, a message as its value and a terminated signal as `None`.
        fn received(&mut self) -> Vec<Option<u64>> {
            self.poll();
            self.received
                .iter()
                .map(|incoming| match incoming {
                    Incoming::Message(message) => Some(*message),
                    Incoming::Terminated(_) => None,
                })
                .collect()
        }
    }

    async fn eventually<F>(condition: F)
    where
        F: Fn() -> bool,
    {
        timeout(Duration::from_secs(5), async {
            while !condition() {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the condition holds in time");
    }

    /// Waits until a reader of the node's inbound connection has started, or until none runs.
    async fn eventually_reading(endpoint: &EndpointInner, node: NodeId, reading: bool) {
        timeout(Duration::from_secs(5), async {
            while endpoint.inbound_reading(node).await != reading {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the reader starts or ends in time");
    }

    fn message(endpoint: &EndpointInner, target: ActorId, value: u64) -> Frame<'static> {
        Frame::Message {
            target,
            reply_tags: Vec::new(),
            schema_version: SchemaVersion::new(0),
            payload: Cow::Owned(endpoint.codec().encode(&value).expect("encodes")),
            trace: Trace::default(),
        }
    }

    fn drain_acked(from_acceptor: &mut UnboundedReceiver<Vec<u8>>) -> bool {
        iter::from_fn(|| from_acceptor.try_recv().ok())
            .any(|bytes| Frame::from_bytes(&bytes).expect("frame decodes") == Frame::DrainAck)
    }

    fn departure(node: NodeId) -> Frame<'static> {
        Frame::Gossip {
            members: vec![Member::new(node, MemberState::Left)],
            more: false,
        }
    }

    fn encoded(frame: &Frame<'_>) -> Vec<u8> {
        frame.encode_into(Vec::new()).expect("frame encodes")
    }

    /// A departure learned from the leaver itself defers its death while its connection is open.
    /// A message and a real terminated signal arriving on a data stream after it are delivered,
    /// and the synthesized signals only follow once the connection is closed.
    #[tokio::test]
    async fn a_departure_delivers_what_its_connection_still_carries_before_the_death() {
        let endpoint = formed(1);
        let leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let (stopped, survivor) = (ActorId::new(), ActorId::new());
        let mut recipient = Recipient::watching(endpoint, leaver.node, stopped);
        let mut bystander = Recipient::watching(endpoint, leaver.node, survivor);
        let stream = leaver.open_stream();

        leaver.send(&departure(leaver.node));
        eventually(|| endpoint.membership().state(leaver.node) == Some(MemberState::Left)).await;
        assert!(endpoint.departure_deferred(leaver.node));

        stream.send(&message(endpoint, recipient.id(), 7));
        stream.send(&Frame::Terminated {
            target: stopped,
            watcher: recipient.id(),
        });
        recipient.receive(2).await;
        assert_eq!(recipient.received(), [Some(7), None]);
        assert!(bystander.received().is_empty());
        assert!(endpoint.departure_deferred(leaver.node));

        let node = leaver.node;
        drop((stream, leaver));
        bystander.receive(1).await;
        assert_eq!(bystander.received(), [None]);
        assert!(!endpoint.departure_deferred(node));
        assert_eq!(recipient.received(), [Some(7), None]);
        assert_eq!(endpoint.membership().state(node), Some(MemberState::Left));
    }

    /// A departure forwarded by a third node can arrive before the leaver's own announcement; it
    /// defers the death all the same, so the leaver's remaining frames are still delivered.
    #[tokio::test]
    async fn a_forwarded_departure_defers_the_death_like_the_leavers_own() {
        let endpoint = formed(1);
        let leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let forwarder = InboundPeer::admitted_by(endpoint, 3).await;
        let survivor = ActorId::new();
        let mut recipient = Recipient::watching(endpoint, leaver.node, survivor);
        let stream = leaver.open_stream();

        forwarder.send(&departure(leaver.node));
        eventually(|| endpoint.departure_deferred(leaver.node)).await;

        stream.send(&message(endpoint, recipient.id(), 1));
        leaver.send(&departure(leaver.node));
        stream.send(&message(endpoint, recipient.id(), 2));
        recipient.receive(2).await;
        assert_eq!(recipient.received(), [Some(1), Some(2)]);
        assert!(endpoint.departure_deferred(leaver.node));

        let node = leaver.node;
        drop((stream, leaver));
        recipient.receive(3).await;
        assert_eq!(recipient.received(), [Some(1), Some(2), None]);
        assert!(!endpoint.departure_deferred(node));
        assert!(endpoint.membership().is_up(forwarder.node));
    }

    /// A stream which never finishes cannot hold the death beyond `leave_timeout`: it runs at the
    /// bound, the drain marker is never acknowledged, and nothing the connection carries
    /// afterward is delivered.
    #[tokio::test(start_paused = true)]
    async fn a_departure_which_never_drains_dies_at_the_leave_timeout() {
        let endpoint = formed(1);
        let mut leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let survivor = ActorId::new();
        let mut recipient = Recipient::watching(endpoint, leaver.node, survivor);
        let stream = leaver.open_stream();
        leaver.send(&departure(leaver.node));
        leaver.send(&Frame::Drained { data_streams: 1 });
        eventually(|| endpoint.departure_deferred(leaver.node)).await;

        endpoint.end_overdue_departures(tokio::time::Instant::now());
        assert!(endpoint.departure_deferred(leaver.node));
        tokio::time::advance(endpoint.config().leave_timeout).await;
        endpoint.end_overdue_departures(tokio::time::Instant::now());

        assert!(!endpoint.departure_deferred(leaver.node));
        assert_eq!(recipient.received(), [None]);
        stream.send(&message(endpoint, recipient.id(), 1));
        eventually(|| !endpoint.inbound_open(leaver.node)).await;
        assert_eq!(recipient.received(), [None]);
        assert!(!leaver.drain_acked());
    }

    /// After the synthesized signal for a downed member, nothing from it is delivered through this
    /// endpoint again, although its connection was open when it was downed.
    #[tokio::test]
    async fn nothing_from_a_downed_member_is_delivered_after_its_signal() {
        let endpoint = formed(1);
        let peer = InboundPeer::admitted_by(endpoint, 2).await;
        let mut recipient = Recipient::watching(endpoint, peer.node, ActorId::new());
        let stream = peer.open_stream();
        stream.send(&message(endpoint, recipient.id(), 1));
        recipient.receive(1).await;

        membership::on_gossip(endpoint, &[Member::new(peer.node, MemberState::Down)]);

        assert_eq!(recipient.received(), [Some(1), None]);
        stream.send(&message(endpoint, recipient.id(), 2));
        eventually(|| !endpoint.inbound_open(peer.node)).await;
        assert_eq!(recipient.received(), [Some(1), None]);
    }

    /// A downing of the leaver ends the deferral at once: the death runs, the member is Down, and
    /// nothing the connection carries afterward is delivered.
    #[tokio::test]
    async fn a_downing_during_a_deferred_departure_ends_it() {
        let endpoint = formed(1);
        let leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let survivor = ActorId::new();
        let mut recipient = Recipient::watching(endpoint, leaver.node, survivor);
        let stream = leaver.open_stream();
        leaver.send(&departure(leaver.node));
        eventually(|| endpoint.departure_deferred(leaver.node)).await;

        membership::on_gossip(endpoint, &[Member::new(leaver.node, MemberState::Down)]);

        assert!(!endpoint.departure_deferred(leaver.node));
        assert_eq!(
            endpoint.membership().state(leaver.node),
            Some(MemberState::Down)
        );
        assert_eq!(recipient.received(), [None]);
        stream.send(&message(endpoint, recipient.id(), 1));
        eventually(|| !endpoint.inbound_open(leaver.node)).await;
        assert_eq!(recipient.received(), [None]);
    }

    /// A node whose detailed entry of the leaver is swept hands out only its fence, and that
    /// fence keeps the departure's state. Arriving in a setup snapshot while the drain is pending,
    /// it neither ends the deferral nor turns the departure into a downing. The drain's completion
    /// leaves the leaver Left.
    #[tokio::test]
    async fn a_swept_departure_in_a_setup_snapshot_keeps_the_deferral_running() {
        let endpoint = formed(1);
        let leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let node = leaver.node;
        let stream = leaver.open_stream();
        leaver.send(&departure(node));
        eventually(|| endpoint.departure_deferred(node)).await;

        let swept = Membership::new(NodeId::new(addr(3)), NonZeroUsize::MAX, Duration::ZERO);
        swept.add_up(node);
        swept.leave(node, time::Instant::now());
        swept.sweep(time::Instant::now());
        let snapshot = swept.handshake_snapshot();
        assert!(snapshot.contains(&Member::new(node, MemberState::Left)));
        assert!(!swept.members().iter().any(|member| member.node() == node));

        membership::on_gossip(endpoint, &snapshot);

        assert!(endpoint.departure_deferred(node));
        drop((stream, leaver));
        eventually(|| !endpoint.departure_deferred(node)).await;
        assert_eq!(endpoint.membership().state(node), Some(MemberState::Left));
        assert!(
            endpoint
                .state_rx()
                .borrow()
                .members()
                .contains(&Member::new(node, MemberState::Left))
        );
    }

    /// A departure gossiped by another member, of a node without a connection here, waits for
    /// one: the leaver's handshake is admitted to drain, its last frames are delivered, and the
    /// death follows its drained connection.
    #[tokio::test]
    async fn a_gossiped_departure_waits_for_the_leavers_connection() {
        let endpoint = formed(1);
        let leaver = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(leaver));
        let mut recipient = Recipient::watching(endpoint, leaver, ActorId::new());

        membership::on_gossip(endpoint, &[Member::new(leaver, MemberState::Left)]);
        assert!(endpoint.departure_deferred(leaver));
        assert!(endpoint.delivers_from(leaver));
        assert!(recipient.received().is_empty());

        let mut connection = InboundPeer::handshaking(endpoint, leaver, HandshakeIntent::Member)
            .await
            .expect("the leaver is admitted to drain");
        let stream = connection.open_stream();
        stream.send(&message(endpoint, recipient.id(), 1));
        connection.send(&Frame::Drained { data_streams: 1 });
        recipient.receive(1).await;
        drop(stream);
        connection.drain_ack().await;
        assert!(endpoint.departure_deferred(leaver));

        drop(connection.close());
        recipient.receive(2).await;
        assert_eq!(recipient.received(), [Some(1), None]);
        assert!(!endpoint.departure_deferred(leaver));
    }

    /// A departed node which never connects dies at the leave timeout, no sooner.
    #[tokio::test(start_paused = true)]
    async fn a_departure_without_a_connection_dies_at_the_leave_timeout() {
        let endpoint = formed(1);
        let leaver = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(leaver));
        let mut recipient = Recipient::watching(endpoint, leaver, ActorId::new());
        membership::on_gossip(endpoint, &[Member::new(leaver, MemberState::Left)]);

        endpoint.end_overdue_departures(tokio::time::Instant::now());
        assert!(endpoint.departure_deferred(leaver));
        assert!(recipient.received().is_empty());
        tokio::time::advance(endpoint.config().leave_timeout).await;
        endpoint.end_overdue_departures(tokio::time::Instant::now());

        assert!(!endpoint.departure_deferred(leaver));
        assert!(!endpoint.delivers_from(leaver));
        assert_eq!(recipient.received(), [None]);
    }

    /// A deferred death awaits a connection of the leaver only where one is to be expected: the
    /// leaver was Up here, or it has connected to drain. A departure this node merely learned of,
    /// as a joiner does from its seed's snapshot, awaits none.
    #[tokio::test]
    async fn a_departure_is_awaited_only_from_a_known_or_connected_leaver() {
        let endpoint = formed(1);
        let (member, visitor, stranger) = (
            NodeId::new(addr(2)),
            NodeId::new(addr(3)),
            NodeId::new(addr(4)),
        );
        endpoint.update(|membership, _| membership.add_up(member));

        membership::on_gossip(
            endpoint,
            &[member, visitor, stranger].map(|node| Member::new(node, MemberState::Left)),
        );
        assert!(endpoint.departure_awaited(member));
        assert!(!endpoint.departure_awaited(visitor));
        assert!(!endpoint.departure_awaited(stranger));

        let _draining = InboundPeer::handshaking(endpoint, visitor, HandshakeIntent::Member)
            .await
            .expect("the leaver is admitted to drain");
        assert!(endpoint.departure_awaited(visitor));
        assert!(!endpoint.departure_awaited(stranger));
        assert!(endpoint.departure_deferred(stranger));
    }

    /// A downing learned while a departure waits for its connection ends the wait.
    #[tokio::test]
    async fn a_downing_while_a_departure_waits_for_its_connection_ends_it() {
        let endpoint = formed(1);
        let leaver = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(leaver));
        let mut recipient = Recipient::watching(endpoint, leaver, ActorId::new());
        membership::on_gossip(endpoint, &[Member::new(leaver, MemberState::Left)]);
        assert!(endpoint.departure_deferred(leaver));

        membership::on_gossip(endpoint, &[Member::new(leaver, MemberState::Down)]);

        assert!(!endpoint.departure_deferred(leaver));
        assert_eq!(recipient.received(), [None]);
    }

    /// A reconnect during a deferred departure supersedes the reader it replaces without ending
    /// the deferral: the replacement delivers the last frames and answers the drain, and the
    /// death runs only once the replacement has ended.
    #[tokio::test]
    async fn a_reconnect_during_a_departure_takes_over_its_drain() {
        let endpoint = formed(1);
        let first = InboundPeer::admitted_by(endpoint, 2).await;
        let node = first.node;
        let mut recipient = Recipient::watching(endpoint, node, ActorId::new());
        first.send(&departure(node));
        eventually(|| endpoint.departure_deferred(node)).await;

        let mut second = InboundPeer::handshaking(endpoint, node, HandshakeIntent::Member)
            .await
            .expect("the reconnect is admitted to drain");
        let stream = second.open_stream();
        stream.send(&message(endpoint, recipient.id(), 1));
        second.send(&Frame::Drained { data_streams: 1 });
        recipient.receive(1).await;
        drop(stream);
        second.drain_ack().await;
        assert!(endpoint.departure_deferred(node));

        drop(second.close());
        recipient.receive(2).await;
        assert_eq!(recipient.received(), [Some(1), None]);
        assert!(!endpoint.departure_deferred(node));
        drop(first);
    }

    /// A handshake admitted to drain but abandoned before its reader starts has drained
    /// nothing: the departure keeps waiting, and a later connection still drains it.
    #[tokio::test]
    async fn an_abandoned_drain_handshake_leaves_the_departure_waiting() {
        let endpoint = formed(1);
        let leaver = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(leaver));
        let mut recipient = Recipient::watching(endpoint, leaver, ActorId::new());
        membership::on_gossip(endpoint, &[Member::new(leaver, MemberState::Left)]);

        InboundPeer::abort_handshake(endpoint, leaver);
        sleep(Duration::from_millis(100)).await;
        assert!(!endpoint.inbound_open(leaver));
        assert!(endpoint.departure_deferred(leaver));
        assert!(recipient.received().is_empty());

        let connection = InboundPeer::handshaking(endpoint, leaver, HandshakeIntent::Member)
            .await
            .expect("a later connection is still admitted to drain");
        drop(connection.close());
        recipient.receive(1).await;
        assert_eq!(recipient.received(), [None]);
    }

    /// A reconnect supersedes the reader of its own incarnation: once the reconnect is read, the
    /// earlier connection is not. The superseded reader's end leaves the reconnect's reader
    /// registered, so the next reconnect supersedes that one in turn.
    #[tokio::test]
    async fn a_reconnect_supersedes_the_reader_of_its_own_incarnation() {
        let endpoint = formed(1);
        let first = InboundPeer::admitted_by(endpoint, 2).await;
        let node = first.node;
        let mut recipient = Recipient::watching(endpoint, node, ActorId::new());
        let first_stream = first.open_stream();

        let second = InboundPeer::handshaking(endpoint, node, HandshakeIntent::Member)
            .await
            .expect("the reconnect is admitted");
        eventually(|| first_stream.0.is_closed()).await;
        let second_stream = second.open_stream();
        second_stream.send(&message(endpoint, recipient.id(), 2));
        recipient.receive(1).await;

        let third = InboundPeer::handshaking(endpoint, node, HandshakeIntent::Member)
            .await
            .expect("the next reconnect is admitted");
        eventually(|| second_stream.0.is_closed()).await;
        let third_stream = third.open_stream();
        third_stream.send(&message(endpoint, recipient.id(), 3));
        recipient.receive(2).await;
        assert_eq!(recipient.received(), [Some(2), Some(3)]);
        assert!(endpoint.inbound_reading(node).await);
        drop(first);
    }

    /// A successor admitted at the address of a Down predecessor, by a join or as a member,
    /// supersedes the predecessor's reader before its own reader starts.
    #[tokio::test]
    async fn a_successor_supersedes_the_reader_of_a_down_predecessor() {
        for intent in [HandshakeIntent::Join, HandshakeIntent::Member] {
            let endpoint = formed(1);
            let predecessor = InboundPeer::admitted_by(endpoint, 2).await;
            let stream = predecessor.open_stream();
            eventually_reading(endpoint, predecessor.node, true).await;

            let successor = NodeId::new(addr(2));
            if intent == HandshakeIntent::Member {
                membership::on_gossip(endpoint, &[Member::new(successor, MemberState::Up)]);
            }
            let _successor = InboundPeer::handshaking(endpoint, successor, intent)
                .await
                .expect("the successor is admitted");
            eventually_reading(endpoint, successor, true).await;

            assert_eq!(
                endpoint.membership().state(predecessor.node),
                Some(MemberState::Down),
                "{intent:?}"
            );
            assert!(
                !endpoint.inbound_reading(predecessor.node).await,
                "{intent:?}: the predecessor's reader has ended"
            );
            assert!(!endpoint.inbound_open(predecessor.node), "{intent:?}");
            assert!(stream.0.is_closed(), "{intent:?}");
        }
    }

    /// A successor admitted at the address of a node whose departure is deferred, by a join or as
    /// a member, leaves the departing node's reader running. What the departing node's connection
    /// carries once the successor is read is still delivered, and the death follows its close.
    #[tokio::test]
    async fn a_successor_at_a_departing_address_leaves_its_reader_running() {
        for intent in [HandshakeIntent::Join, HandshakeIntent::Member] {
            let endpoint = formed(1);
            let leaver = InboundPeer::admitted_by(endpoint, 2).await;
            let node = leaver.node;
            let stopped = ActorId::new();
            let mut recipient = Recipient::watching(endpoint, node, stopped);
            let stream = leaver.open_stream();
            leaver.send(&departure(node));
            eventually(|| endpoint.departure_deferred(node)).await;

            let successor = NodeId::new(addr(2));
            if intent == HandshakeIntent::Member {
                membership::on_gossip(endpoint, &[Member::new(successor, MemberState::Up)]);
            }
            let _successor = InboundPeer::handshaking(endpoint, successor, intent)
                .await
                .expect("the successor is admitted");
            eventually_reading(endpoint, successor, true).await;
            assert!(
                endpoint.departure_deferred(node),
                "{intent:?}: the departure still waits for the leaver's connection"
            );
            assert!(
                endpoint.inbound_reading(node).await,
                "{intent:?}: the leaver's reader still runs"
            );

            stream.send(&message(endpoint, recipient.id(), 7));
            stream.send(&Frame::Terminated {
                target: stopped,
                watcher: recipient.id(),
            });
            drop((stream, leaver));
            eventually(|| !endpoint.departure_deferred(node)).await;
            assert_eq!(recipient.received(), [Some(7), None], "{intent:?}");
            assert!(endpoint.membership().is_up(successor), "{intent:?}");
            assert!(endpoint.inbound_reading(successor).await, "{intent:?}");
        }
    }

    /// A departed node's connection admitted to drain after its successor's reader has started
    /// leaves the successor's reader running: what the successor's connection carries afterward
    /// is still delivered, and the departure drains as usual.
    #[tokio::test]
    async fn a_drain_admitted_after_the_successor_leaves_the_successors_reader_running() {
        let endpoint = formed(1);
        let leaver = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(leaver));
        let mut recipient = Recipient::watching(endpoint, leaver, ActorId::new());
        membership::on_gossip(endpoint, &[Member::new(leaver, MemberState::Left)]);
        assert!(endpoint.departure_deferred(leaver));

        let successor =
            InboundPeer::handshaking(endpoint, NodeId::new(addr(2)), HandshakeIntent::Join)
                .await
                .expect("the successor is admitted");
        eventually_reading(endpoint, successor.node, true).await;
        let successor_stream = successor.open_stream();
        let mut successor_recipient = Recipient::watching(endpoint, successor.node, ActorId::new());

        let mut drain = InboundPeer::handshaking(endpoint, leaver, HandshakeIntent::Member)
            .await
            .expect("the leaver is admitted to drain");
        eventually_reading(endpoint, leaver, true).await;
        assert!(
            endpoint.inbound_reading(successor.node).await,
            "the successor's reader still runs"
        );
        successor_stream.send(&message(endpoint, successor_recipient.id(), 1));
        successor_recipient.receive(1).await;
        assert_eq!(successor_recipient.received(), [Some(1)]);

        let stream = drain.open_stream();
        stream.send(&message(endpoint, recipient.id(), 2));
        drain.send(&Frame::Drained { data_streams: 1 });
        drop(stream);
        drain.drain_ack().await;
        drop(drain.close());
        recipient.receive(2).await;
        assert_eq!(recipient.received(), [Some(2), None]);
        assert!(endpoint.membership().is_up(successor.node));
        assert!(endpoint.inbound_reading(successor.node).await);
        assert_eq!(successor_recipient.received(), [Some(1)]);
    }

    /// A reader is forgotten once it has ended, so the endpoint holds no more readers than it has
    /// connections to read.
    #[tokio::test]
    async fn an_ended_reader_is_forgotten() {
        let endpoint = formed(1);
        let peer = InboundPeer::admitted_by(endpoint, 2).await;
        let node = peer.node;
        eventually_reading(endpoint, node, true).await;

        drop(peer.close());
        eventually_reading(endpoint, node, false).await;
        assert!(!endpoint.inbound_open(node));
    }

    /// A departed incarnation is admitted with a Member handshake only while its departure is
    /// deferred; a join is refused, and so is a Member handshake once the deferral has ended or
    /// the incarnation is Down.
    #[tokio::test(start_paused = true)]
    async fn only_a_deferred_departure_admits_its_member_handshake() {
        let endpoint = formed(1);
        let leaver = NodeId::new(addr(2));
        let downed = NodeId::new(addr(3));
        endpoint.update(|membership, _| {
            membership.add_up(leaver);
            membership.add_up(downed);
        });
        membership::on_gossip(
            endpoint,
            &[
                Member::new(leaver, MemberState::Left),
                Member::new(downed, MemberState::Down),
            ],
        );

        assert_eq!(
            InboundPeer::handshaking(endpoint, leaver, HandshakeIntent::Join)
                .await
                .err(),
            Some(RefusalReason::Down)
        );
        assert_eq!(
            InboundPeer::handshaking(endpoint, downed, HandshakeIntent::Member)
                .await
                .err(),
            Some(RefusalReason::Down)
        );
        assert!(matches!(
            endpoint.admit_member(leaver),
            MemberAdmission::Draining(_)
        ));

        tokio::time::advance(endpoint.config().leave_timeout).await;
        endpoint.end_overdue_departures(tokio::time::Instant::now());
        assert_eq!(
            InboundPeer::handshaking(endpoint, leaver, HandshakeIntent::Member)
                .await
                .err(),
            Some(RefusalReason::Down)
        );
    }

    /// A Member admission and a gossiped departure are serialized by the departures lock, so
    /// either order ends with the connection counted and the death waiting for it. Admitted Up
    /// first, the departure is deferred for the counted connection. Departed first, the admission
    /// is one to drain.
    #[tokio::test]
    async fn a_member_admission_and_a_departure_serialize_either_way() {
        let endpoint = formed(1);
        let admitted_first = NodeId::new(addr(2));
        let departed_first = NodeId::new(addr(3));
        endpoint.update(|membership, _| {
            membership.add_up(admitted_first);
            membership.add_up(departed_first);
        });

        let MemberAdmission::Member(mut slot) = endpoint.admit_member(admitted_first) else {
            panic!("an Up member is admitted as one");
        };
        membership::on_gossip(endpoint, &[Member::new(admitted_first, MemberState::Left)]);
        assert!(endpoint.departure_deferred(admitted_first));
        assert!(endpoint.inbound_open(admitted_first));
        slot.reading();
        drop(slot);
        assert!(!endpoint.departure_deferred(admitted_first));

        membership::on_gossip(endpoint, &[Member::new(departed_first, MemberState::Left)]);
        let MemberAdmission::Draining(mut slot) = endpoint.admit_member(departed_first) else {
            panic!("a deferred departure is admitted to drain");
        };
        assert!(endpoint.departure_deferred(departed_first));
        slot.reading();
        drop(slot);
        assert!(!endpoint.departure_deferred(departed_first));
    }

    /// Frames still buffered on a data stream when the departed peer closes its connection are
    /// delivered before the synthesized terminated signal: the close ends no reader early.
    #[tokio::test]
    async fn a_closed_departure_delivers_its_buffered_frames_before_the_death() {
        let endpoint = formed(1);
        let leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let node = leaver.node;
        let mut recipient = Recipient::watching(endpoint, node, ActorId::new());
        leaver.send(&departure(node));
        eventually(|| endpoint.departure_deferred(node)).await;

        let stream = leaver.open_stream();
        stream.send(&message(endpoint, recipient.id(), 7));
        stream.send(&message(endpoint, recipient.id(), 8));
        drop((stream, leaver));

        eventually(|| !endpoint.inbound_open(node)).await;
        assert_eq!(recipient.received(), [Some(7), Some(8), None]);
    }

    /// The drain marker is acknowledged once exactly as many data streams as it announces have
    /// ended cleanly: one which ended before the marker counts, one still open holds the answer
    /// back, and so does one accepted only after the marker. The acknowledgment keeps the
    /// connection open, and the death follows its close.
    #[tokio::test]
    async fn a_drain_is_acknowledged_once_every_announced_stream_has_ended() {
        let endpoint = formed(1);
        let mut leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let node = leaver.node;
        let mut recipient = Recipient::watching(endpoint, node, ActorId::new());
        leaver.send(&departure(node));
        eventually(|| endpoint.departure_deferred(node)).await;

        let early = leaver.open_stream();
        early.send(&message(endpoint, recipient.id(), 1));
        drop(early);
        let open = leaver.open_stream();
        open.send(&message(endpoint, recipient.id(), 2));
        recipient.receive(2).await;
        leaver.send(&Frame::Drained { data_streams: 3 });
        let late = leaver.open_stream();
        late.send(&message(endpoint, recipient.id(), 3));
        recipient.receive(3).await;
        drop(open);

        sleep(Duration::from_millis(50)).await;
        assert!(!leaver.drain_acked(), "the late stream is still open");
        drop(late);
        leaver.drain_ack().await;
        assert!(endpoint.departure_deferred(node));
        assert!(endpoint.inbound_open(node));
        assert_eq!(recipient.received(), [Some(1), Some(2), Some(3)]);

        drop(leaver.close());
        eventually(|| !endpoint.departure_deferred(node)).await;
        assert_eq!(recipient.received(), [Some(1), Some(2), Some(3), None]);
    }

    /// A departed peer without data streams announces none, and its marker is acknowledged at
    /// once.
    #[tokio::test]
    async fn a_drain_without_data_streams_is_acknowledged_at_once() {
        let endpoint = formed(1);
        let mut leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let node = leaver.node;
        let mut recipient = Recipient::watching(endpoint, node, ActorId::new());
        leaver.send(&departure(node));
        leaver.send(&Frame::Drained { data_streams: 0 });

        leaver.drain_ack().await;
        assert!(endpoint.departure_deferred(node));
        assert!(recipient.received().is_empty());

        drop(leaver.close());
        eventually(|| !endpoint.departure_deferred(node)).await;
        assert_eq!(recipient.received(), [None]);
    }

    /// A departed peer closing its connection before all the data streams its marker announces
    /// have ended is never acknowledged; its death still follows the close, behind what its
    /// streams carried.
    #[tokio::test]
    async fn a_departure_closed_before_its_drain_completes_is_never_acknowledged() {
        let endpoint = formed(1);
        let leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let node = leaver.node;
        let mut recipient = Recipient::watching(endpoint, node, ActorId::new());
        leaver.send(&departure(node));
        let stream = leaver.open_stream();
        stream.send(&message(endpoint, recipient.id(), 7));
        leaver.send(&Frame::Drained { data_streams: 2 });
        drop(stream);

        let mut from_acceptor = leaver.close();
        eventually(|| !endpoint.inbound_open(node)).await;
        assert!(!endpoint.departure_deferred(node));
        assert_eq!(recipient.received(), [Some(7), None]);
        assert!(!drain_acked(&mut from_acceptor));
    }

    /// A drain frame outside a deferred departure breaks the protocol: a marker from a member
    /// which has not departed, or an acknowledgment on an accepted connection, closes the
    /// connection unanswered and leaves the member Up.
    #[tokio::test]
    async fn a_drain_frame_outside_a_departure_closes_the_connection() {
        let endpoint = formed(1);

        for (port, frame) in [
            (2, Frame::Drained { data_streams: 0 }),
            (3, Frame::DrainAck),
        ] {
            let mut member = InboundPeer::admitted_by(endpoint, port).await;
            member.send(&frame);

            eventually(|| !endpoint.inbound_open(member.node)).await;
            assert!(endpoint.membership().is_up(member.node));
            assert!(!member.drain_acked());
        }
    }

    /// A reconnect resets the member list version recorded for the peer, so the next tick sends
    /// the full list even though the lost connection had carried it.
    #[tokio::test]
    async fn a_reconnect_resets_the_gossiped_version() {
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        endpoint
            .send(
                member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane opens");

        let mut acceptor = accepted_lane(endpoint, &mut dials, member).await;
        endpoint.gossip_tick();
        assert!(!next_gossip(&mut acceptor).await.is_empty());
        endpoint.gossip_tick();
        assert!(next_gossip(&mut acceptor).await.is_empty());

        drop(acceptor);
        endpoint.gossip_tick();
        let mut acceptor = accepted_lane(endpoint, &mut dials, member).await;
        endpoint.gossip_tick();
        assert!(!next_gossip(&mut acceptor).await.is_empty());
    }

    /// An acceptor admitting a peer whose frame size is below its own writes the member,
    /// reachability and registrations snapshots of the connection setup complete, in frames
    /// within the peer's size.
    #[tokio::test]
    async fn an_acceptor_writes_its_setup_snapshots_within_the_peers_frame_size() {
        let endpoint = formed(1);
        let peer = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(peer));
        let (members, observations) = crowd(endpoint);
        let registered = (0..40)
            .map(|index| {
                let (self_ref, mailbox) =
                    SelfRef::<u64>::new(ActorId::new(), MailboxCapacity::Unbounded);
                endpoint
                    .registry()
                    .register(
                        WireKey::new::<u64>(KeyKind::Discovery, format!("name-{index}")),
                        self_ref.actor_ref(),
                    )
                    .expect("registers");
                (self_ref, mailbox)
            })
            .collect::<Vec<_>>();
        assert!(
            endpoint
                .registrations_snapshot()
                .frames
                .iter()
                .any(|frame| frame.encoded_len().expect("frame size") > MIN_FRAME_SIZE),
            "a registrations chunk must exceed the peer's frame size"
        );
        let mut dialer = Dialer::accepted_by(endpoint);

        dialer.send_handshake(HandshakeV2 {
            max_frame_size: u64::try_from(MIN_FRAME_SIZE).expect("the minimum fits"),
            ..member_handshake(peer)
        });

        dialer.reply_handshake().await;
        let mut setup = SetupFrames::default();
        while setup.members < members
            || setup.observations < observations
            || !setup.registrations_complete
        {
            setup.record(&dialer.recv().await);
        }
        assert_eq!(
            setup.registered,
            registered
                .iter()
                .map(|(self_ref, _)| self_ref.actor_ref().actor_id())
                .collect::<BTreeSet<_>>()
        );
    }

    /// A lane connected to a peer whose frame size is below this node's queues the member and
    /// reachability snapshots of the connection setup chunked to the peer's size, so its writer
    /// delivers them complete rather than discarding an oversize chunk.
    #[tokio::test]
    async fn a_lane_queues_its_setup_snapshots_within_the_peers_frame_size() {
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        let (members, observations) = crowd(endpoint);
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        endpoint
            .send(
                member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane opens");
        let dial = timeout(Duration::from_secs(5), dials.recv())
            .await
            .expect("the lane dials in time")
            .expect("the lane dials");
        let (connected, mut acceptor) = Acceptor::connected();
        acceptor.cluster = endpoint.committed_cluster().expect("a formed cluster");
        assert!(
            dial.answer.send(connected).is_ok(),
            "the lane awaits the dial"
        );
        acceptor.joiner_handshake().await;

        acceptor.send(&Frame::Handshake(Handshake::new(HandshakeV2 {
            max_frame_size: u64::try_from(MIN_FRAME_SIZE).expect("the minimum fits"),
            ..v2(member, HandshakeIntent::Member, Some(acceptor.cluster))
        })));

        let mut setup = SetupFrames::default();
        timeout(Duration::from_secs(5), async {
            while setup.members < members || setup.observations < observations {
                setup.record(&acceptor.joiner_bytes().await);
            }
        })
        .await
        .expect("the setup snapshots arrive complete in time");
    }

    /// Adds Up members and this node's observations of them as unreachable, and returns how many
    /// members and observations the setup snapshots hold, each too many for one frame of
    /// [MIN_FRAME_SIZE].
    fn crowd(endpoint: &EndpointInner) -> (usize, usize) {
        for port in 10..50 {
            let other = NodeId::new(addr(port));
            endpoint.update(|membership, reachability| {
                membership.add_up(other);
                reachability.observe(other, false);
            });
        }

        let own = endpoint.config().max_frame_size.get();
        let snapshots = [
            membership::snapshot_frames(endpoint.membership().handshake_snapshot(), own),
            endpoint.reachability_snapshot_frames(own),
        ];
        let [members, observations] = snapshots.map(|frames| {
            let [frame] = &frames[..] else {
                panic!("not one frame at this node's size: {frames:?}");
            };
            assert!(frame.encoded_len().expect("frame size") > MIN_FRAME_SIZE);
            match frame {
                Frame::Gossip { members, .. } => members.len(),
                Frame::Reachability { observations } => observations.len(),
                frame => panic!("not a setup snapshot: {frame:?}"),
            }
        });
        (members, observations)
    }

    /// What the frames of a connection setup carried, each frame checked against
    /// [MIN_FRAME_SIZE].
    #[derive(Default)]
    struct SetupFrames {
        members: usize,
        observations: usize,
        registered: BTreeSet<ActorId>,
        registrations_complete: bool,
    }

    impl SetupFrames {
        fn record(&mut self, bytes: &[u8]) {
            assert!(
                bytes.len() <= MIN_FRAME_SIZE,
                "{} exceeds {MIN_FRAME_SIZE}",
                bytes.len()
            );
            match Frame::from_bytes(bytes).expect("frame decodes") {
                Frame::Gossip { members, .. } => self.members += members.len(),

                Frame::Reachability { observations } => self.observations += observations.len(),

                Frame::Registrations {
                    chunk,
                    chunks,
                    groups,
                    ..
                } => {
                    self.registered
                        .extend(groups.iter().flat_map(|group| group.ids.iter().copied()));
                    self.registrations_complete = chunk + 1 == chunks;
                }

                _ => {}
            }
        }
    }

    /// Answers the lane's next dial as `member` and returns once the setup snapshot arrived.
    async fn accepted_lane(
        endpoint: &EndpointInner,
        dials: &mut UnboundedReceiver<Dial>,
        member: NodeId,
    ) -> Acceptor {
        let dial = timeout(Duration::from_secs(5), dials.recv())
            .await
            .expect("the lane dials in time")
            .expect("the lane dials");
        let (connected, mut acceptor) = Acceptor::connected();
        acceptor.cluster = endpoint.committed_cluster().expect("a formed cluster");
        assert!(
            dial.answer.send(connected).is_ok(),
            "the lane awaits the dial"
        );
        acceptor.joiner_handshake().await;
        acceptor.send(&Frame::Handshake(Handshake::new(v2(
            member,
            HandshakeIntent::Member,
            Some(acceptor.cluster),
        ))));
        while next_gossip(&mut acceptor).await.is_empty() {}
        acceptor
    }

    /// The members of the next Gossip frame the lane writes, skipping every other frame.
    async fn next_gossip(acceptor: &mut Acceptor) -> Vec<Member> {
        timeout(Duration::from_secs(5), async {
            loop {
                let bytes = acceptor.joiner_bytes().await;
                if let Frame::Gossip { members, .. } =
                    Frame::from_bytes(&bytes).expect("frame decodes")
                {
                    return members;
                }
            }
        })
        .await
        .expect("a gossip frame in time")
    }

    /// The test's end of a leaving endpoint's lane to one Up member, connected and admitted.
    struct LeavingLane {
        endpoint: &'static EndpointInner,
        member: NodeId,
        acceptor: Acceptor,
        data_streams: Vec<ChannelReceiver>,
    }

    impl LeavingLane {
        async fn connected(data_streams: usize) -> LeavingLane {
            LeavingLane::connected_to(data_streams, true).await.0
        }

        /// The lane goes to a node not known here, opened by an optimistic send.
        async fn connected_to_unknown(data_streams: usize) -> LeavingLane {
            LeavingLane::connected_to(data_streams, false).await.0
        }

        /// Also the lane's later dials, so a test can answer a redial with [LeavingLane::redialed].
        async fn redialing(data_streams: usize) -> (LeavingLane, UnboundedReceiver<Dial>) {
            LeavingLane::connected_to(data_streams, true).await
        }

        async fn connected_to(
            data_streams: usize,
            member_up: bool,
        ) -> (LeavingLane, UnboundedReceiver<Dial>) {
            let (endpoint, lane_dials, _join_requests) = EndpointInner::for_tests_with_data_streams(
                EndpointConfig::new(addr(1)),
                data_streams,
            );
            endpoint.form_cluster().expect("an unformed endpoint forms");
            let member = NodeId::new(addr(2));
            if member_up {
                endpoint.update(|membership, _| membership.add_up(member));
            }
            let (dial_tx, mut dials) = unbounded_channel();
            task::spawn(dial_loop(
                Arc::new(ScriptedTransport(dial_tx)),
                lane_dials,
                endpoint,
            ));

            endpoint
                .send(
                    member,
                    Frame::Gossip {
                        members: Vec::new(),
                        more: false,
                    },
                )
                .expect("the lane opens");
            let (acceptor, opened) =
                LeavingLane::accepted(endpoint, member, &mut dials, data_streams).await;
            eventually(|| endpoint.lane_connected(addr(2)) == Some(true)).await;
            let lane = LeavingLane {
                endpoint,
                member,
                acceptor,
                data_streams: opened,
            };
            (lane, dials)
        }

        /// Answers the lane's redial with a new connection, admitted like the first one.
        async fn redialed(&mut self, dials: &mut UnboundedReceiver<Dial>) {
            let data_streams = self.data_streams.len();
            let (acceptor, opened) =
                LeavingLane::accepted(self.endpoint, self.member, dials, data_streams).await;
            self.acceptor = acceptor;
            self.data_streams = opened;
        }

        async fn accepted(
            endpoint: &EndpointInner,
            member: NodeId,
            dials: &mut UnboundedReceiver<Dial>,
            data_streams: usize,
        ) -> (Acceptor, Vec<ChannelReceiver>) {
            let dial = timeout(Duration::from_secs(5), dials.recv())
                .await
                .expect("the lane dials in time")
                .expect("the lane dials");
            let (connected, mut acceptor) = Acceptor::connected();
            acceptor.cluster = endpoint.committed_cluster().expect("a formed cluster");
            assert!(
                dial.answer.send(connected).is_ok(),
                "the lane awaits the dial"
            );
            acceptor.joiner_handshake().await;
            acceptor.send(&Frame::Handshake(Handshake::new(v2(
                member,
                HandshakeIntent::Member,
                Some(acceptor.cluster),
            ))));

            let mut opened = Vec::new();
            for _ in 0..data_streams {
                opened.push(
                    timeout(Duration::from_secs(5), acceptor.data_streams.recv())
                        .await
                        .expect("the data streams open in time")
                        .expect("the data streams open"),
                );
            }
            (acceptor, opened)
        }

        /// The number of data streams the drain marker announces, skipping the frames before it.
        async fn drained(&mut self) -> u32 {
            timeout(Duration::from_secs(5), async {
                loop {
                    let bytes = self.acceptor.joiner_bytes().await;
                    if let Frame::Drained { data_streams } =
                        Frame::from_bytes(&bytes).expect("frame decodes")
                    {
                        return data_streams;
                    }
                }
            })
            .await
            .expect("the drain marker arrives in time")
        }

        /// The control frames this endpoint writes, encoded, up to and including the drain marker.
        async fn frames_until_drained(&mut self) -> Vec<Vec<u8>> {
            timeout(Duration::from_secs(5), async {
                let mut frames = Vec::new();
                loop {
                    let bytes = self.acceptor.joiner_bytes().await;
                    let drained = matches!(
                        Frame::from_bytes(&bytes).expect("frame decodes"),
                        Frame::Drained { .. }
                    );
                    frames.push(bytes);
                    if drained {
                        return frames;
                    }
                }
            })
            .await
            .expect("the drain marker arrives in time")
        }
    }

    /// A lane toward a member which is Left here, as one is for nodes leaving together, carries
    /// this node's departure directly in front of the drain marker, so the member defers the
    /// departure before it reads the marker.
    #[tokio::test]
    async fn a_drain_toward_a_left_member_is_preceded_by_the_departure() {
        let mut lane = LeavingLane::connected(0).await;
        let endpoint = lane.endpoint;
        let member = endpoint.membership().up_peers()[0];
        membership::on_gossip(endpoint, &[Member::new(member, MemberState::Left)]);
        let leaving = task::spawn(endpoint.leave());

        let frames = lane.frames_until_drained().await;
        assert_eq!(
            frames[frames.len().saturating_sub(2)..],
            [
                encoded(&departure(endpoint.node())),
                encoded(&Frame::Drained { data_streams: 0 })
            ]
        );
        lane.acceptor.send(&Frame::DrainAck);

        let report = timeout(Duration::from_secs(5), leaving)
            .await
            .expect("the departure ends in time")
            .expect("the departure does not panic")
            .expect("a departure");
        assert_eq!(report.acknowledged(), [member.addr()]);
    }

    /// A lane toward a node not known here carries this node's departure directly in front of
    /// the drain marker as well, although no announcement went to that node.
    #[tokio::test]
    async fn a_drain_toward_a_node_not_known_here_is_preceded_by_the_departure() {
        let mut lane = LeavingLane::connected_to_unknown(0).await;
        let endpoint = lane.endpoint;
        let leaving = task::spawn(endpoint.leave());

        let frames = lane.frames_until_drained().await;
        assert_eq!(
            frames[frames.len().saturating_sub(2)..],
            [
                encoded(&departure(endpoint.node())),
                encoded(&Frame::Drained { data_streams: 0 })
            ]
        );
        lane.acceptor.send(&Frame::DrainAck);

        let report = timeout(Duration::from_secs(5), leaving)
            .await
            .expect("the departure ends in time")
            .expect("the departure does not panic")
            .expect("a departure");
        assert_eq!(report.acknowledged(), [addr(2)]);
    }

    /// Two endpoints, the leaver's lane read by the member's own acceptor. The leaver holds the
    /// member as Left while the member still holds the leaver as Up, as for nodes leaving
    /// together. The member delivers what the leaver queued for it before the leave, ahead of the
    /// leaver's death, and acknowledges the drain.
    #[tokio::test]
    async fn a_member_holding_the_leaver_up_acknowledges_its_drain() {
        let (leaver, lane_dials, _join_requests) =
            EndpointInner::for_tests_with_data_streams(EndpointConfig::new(addr(1)), 1);
        leaver.form_cluster().expect("an unformed endpoint forms");
        let (member, _member_lane_dials, _member_join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(2)));
        member.commit_cluster(leaver.committed_cluster().expect("a formed cluster"));
        leaver.update(|membership, _| membership.add_up(member.node()));
        member.update(|membership, _| membership.add_up(leaver.node()));
        let mut recipient = Recipient::watching(member, leaver.node(), ActorId::new());
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            leaver,
        ));

        leaver
            .send(member.node(), message(leaver, recipient.id(), 7))
            .expect("the lane opens");
        let dial = timeout(Duration::from_secs(5), dials.recv())
            .await
            .expect("the lane dials in time")
            .expect("the lane dials");
        let (to_member, from_leaver) = unbounded_channel();
        let (to_leaver, from_member) = unbounded_channel();
        let (opened_tx, mut opened) = unbounded_channel();
        let (accepted_tx, accepted) = unbounded_channel();
        task::spawn(run_accepted(
            StreamingConnection {
                control: Mutex::new(Some((
                    ChannelSender::new(to_leaver),
                    ChannelReceiver {
                        frames: from_leaver,
                        current: Vec::new(),
                    },
                ))),
                data: tokio::sync::Mutex::new(accepted),
            },
            member,
        ));
        let connected = ConnectedControl {
            connection: ScriptedConnection(opened_tx),
            control_tx: ChannelSender::new(to_member),
            control_rx: ChannelReceiver {
                frames: from_member,
                current: Vec::new(),
            },
        };
        assert!(
            dial.answer.send(connected).is_ok(),
            "the lane awaits the dial"
        );
        let mut held = timeout(Duration::from_secs(5), opened.recv())
            .await
            .expect("the data stream opens in time")
            .expect("the data stream opens");
        eventually(|| leaver.lane_connected(member.node().addr()) == Some(true)).await;

        let (release_tx, release_rx) = oneshot::channel::<()>();
        let (forwarded_tx, forwarded) = unbounded_channel();
        accepted_tx
            .send(Ok(ChannelReceiver {
                frames: forwarded,
                current: Vec::new(),
            }))
            .expect("the member accepts streams");
        drop(accepted_tx);
        task::spawn(async move {
            if release_rx.await.is_ok() {
                while let Some(frame) = held.frames.recv().await {
                    if forwarded_tx.send(frame).is_err() {
                        break;
                    }
                }
            }
        });

        membership::on_gossip(leaver, &[Member::new(member.node(), MemberState::Left)]);
        let leaving = task::spawn(leaver.leave());
        eventually(|| leaver.leaving()).await;
        release_tx.send(()).expect("the barrier is held");

        let report = timeout(Duration::from_secs(5), leaving)
            .await
            .expect("the departure ends in time")
            .expect("the departure does not panic")
            .expect("a departure");
        assert_eq!(report.acknowledged(), [member.node().addr()]);
        recipient.receive(2).await;
        assert_eq!(recipient.received(), [Some(7), None]);
    }

    /// A leaving endpoint finishes every data stream, announces their number in the drain marker
    /// and reports the member acknowledged once it answers the marker.
    #[tokio::test]
    async fn a_departure_is_acknowledged_by_the_answer_to_its_drain_marker() {
        let mut lane = LeavingLane::connected(2).await;
        let endpoint = lane.endpoint;
        let departure = task::spawn(endpoint.leave());

        assert_eq!(lane.drained().await, 2);
        for data_stream in &mut lane.data_streams {
            let finished = timeout(Duration::from_secs(5), data_stream.recv())
                .await
                .expect("the data stream ends in time");
            assert_matches!(finished, Ok(None), "every data stream is finished");
        }
        lane.acceptor.send(&Frame::DrainAck);

        let departure = timeout(Duration::from_secs(5), departure)
            .await
            .expect("the departure ends in time")
            .expect("the departure does not panic")
            .expect("a departure");
        assert_eq!(departure.acknowledged(), [addr(2)]);
        assert!(departure.is_acknowledged());
    }

    /// A connection severed while awaiting the answer to the drain marker leaves the peer
    /// unacknowledged, although the redial carries a drain the peer acknowledges.
    #[tokio::test]
    async fn a_drain_severed_before_its_answer_is_unacknowledged_after_a_reconnect() {
        let (mut lane, mut dials) = LeavingLane::redialing(1).await;
        let endpoint = lane.endpoint;
        let departure = task::spawn(endpoint.leave());

        assert_eq!(lane.drained().await, 1);
        endpoint.sever();
        lane.redialed(&mut dials).await;
        assert_eq!(lane.drained().await, 1);
        lane.acceptor.send(&Frame::DrainAck);

        let departure = timeout(Duration::from_secs(5), departure)
            .await
            .expect("the departure ends in time")
            .expect("the departure does not panic")
            .expect("a departure");
        assert_eq!(departure.unacknowledged(), [addr(2)]);
        assert!(departure.acknowledged().is_empty());
        assert!(!departure.is_acknowledged());
    }

    /// A writer failing during the drain leaves the peer unacknowledged, although the redial
    /// carries a drain the peer acknowledges: the failed batch never reached it.
    #[tokio::test]
    async fn a_drain_whose_writer_failed_is_unacknowledged_after_a_reconnect() {
        let (mut lane, mut dials) = LeavingLane::redialing(0).await;
        let endpoint = lane.endpoint;
        let release = lane.acceptor.control_failure.arm();
        endpoint
            .send(
                lane.member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane is open");
        let departure = task::spawn(endpoint.leave());

        eventually(|| endpoint.leaving()).await;
        drop(release);
        lane.redialed(&mut dials).await;
        assert_eq!(lane.drained().await, 0);
        lane.acceptor.send(&Frame::DrainAck);

        let departure = timeout(Duration::from_secs(5), departure)
            .await
            .expect("the departure ends in time")
            .expect("the departure does not panic")
            .expect("a departure");
        assert_eq!(departure.unacknowledged(), [addr(2)]);
        assert!(departure.acknowledged().is_empty());
        assert!(!departure.is_acknowledged());
    }

    /// A connection severed before the departure began does not keep the peer from acknowledging
    /// the drain on the redial: the acknowledgment does not cover the frames lost with that
    /// connection.
    #[tokio::test]
    async fn a_drain_after_a_connection_severed_before_the_departure_is_acknowledged() {
        let (mut lane, mut dials) = LeavingLane::redialing(1).await;
        let endpoint = lane.endpoint;
        endpoint.sever();
        lane.redialed(&mut dials).await;
        let departure = task::spawn(endpoint.leave());

        assert_eq!(lane.drained().await, 1);
        lane.acceptor.send(&Frame::DrainAck);

        let departure = timeout(Duration::from_secs(5), departure)
            .await
            .expect("the departure ends in time")
            .expect("the departure does not panic")
            .expect("a departure");
        assert_eq!(departure.acknowledged(), [addr(2)]);
        assert!(departure.is_acknowledged());
    }

    /// A writer failing before the departure began does not keep the peer from acknowledging the
    /// drain on the redial: the acknowledgment does not cover the batch the writer lost.
    #[tokio::test]
    async fn a_drain_after_a_writer_failed_before_the_departure_is_acknowledged() {
        let (mut lane, mut dials) = LeavingLane::redialing(0).await;
        let endpoint = lane.endpoint;
        let release = lane.acceptor.control_failure.arm();
        endpoint
            .send(
                lane.member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane is open");
        drop(release);
        lane.redialed(&mut dials).await;
        let departure = task::spawn(endpoint.leave());

        assert_eq!(lane.drained().await, 0);
        lane.acceptor.send(&Frame::DrainAck);

        let departure = timeout(Duration::from_secs(5), departure)
            .await
            .expect("the departure ends in time")
            .expect("the departure does not panic")
            .expect("a departure");
        assert_eq!(departure.acknowledged(), [addr(2)]);
        assert!(departure.is_acknowledged());
    }

    /// A member closing the connection after the drain marker without answering it is reported
    /// unacknowledged, and so is a lane without data streams, whose marker announces none.
    #[tokio::test]
    async fn a_departure_closed_before_the_answer_is_unacknowledged() {
        let mut lane = LeavingLane::connected(0).await;
        let endpoint = lane.endpoint;
        let departure = task::spawn(endpoint.leave());

        assert_eq!(lane.drained().await, 0);
        drop(lane.acceptor);

        let departure = timeout(Duration::from_secs(5), departure)
            .await
            .expect("the departure ends in time")
            .expect("the departure does not panic")
            .expect("a departure");
        assert_eq!(departure.unacknowledged(), [addr(2)]);
        assert!(departure.acknowledged().is_empty());
        assert!(!departure.is_acknowledged());
    }

    /// A lane waiting out a reconnect backoff when its endpoint begins to leave dials again at
    /// once, so a backoff longer than the leave timeout cannot leave a healthy member
    /// unacknowledged.
    #[tokio::test(start_paused = true)]
    async fn a_lane_in_backoff_dials_again_when_its_endpoint_leaves() {
        let mut config = EndpointConfig::new(addr(1));
        config.reconnect_backoff =
            Backoff::new(Duration::from_secs(10), Duration::from_secs(10)).expect("ordered bounds");
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests_with_data_streams(config, 0);
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        endpoint
            .send(
                member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane opens");
        let failed = dials.recv().await.expect("the lane dials");
        drop(failed.answer);
        sleep(Duration::from_millis(1)).await;

        let departure = task::spawn(endpoint.leave());
        let dial = timeout(endpoint.config().leave_timeout, dials.recv())
            .await
            .expect("the lane dials again within the leave timeout")
            .expect("the lane dials");
        let (connected, mut acceptor) = Acceptor::connected();
        acceptor.cluster = endpoint.committed_cluster().expect("a formed cluster");
        assert!(
            dial.answer.send(connected).is_ok(),
            "the lane awaits the dial"
        );
        acceptor.joiner_handshake().await;
        acceptor.send(&Frame::Handshake(Handshake::new(v2(
            member,
            HandshakeIntent::Member,
            Some(acceptor.cluster),
        ))));
        timeout(Duration::from_secs(5), async {
            loop {
                let bytes = acceptor.joiner_bytes().await;
                if matches!(
                    Frame::from_bytes(&bytes).expect("frame decodes"),
                    Frame::Drained { .. }
                ) {
                    return;
                }
            }
        })
        .await
        .expect("the drain marker arrives in time");
        acceptor.send(&Frame::DrainAck);

        let departure = timeout(endpoint.config().leave_timeout, departure)
            .await
            .expect("the departure ends in time")
            .expect("the departure does not panic")
            .expect("a departure");
        assert_eq!(departure.acknowledged(), [addr(2)]);
    }

    /// Downed is final for the process, so a lane whose connection the self-down severed ends
    /// instead of dialing a member it still lists Up.
    #[tokio::test(start_paused = true)]
    async fn a_lane_dials_no_more_once_its_endpoint_is_downed() {
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        endpoint
            .send(
                member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane opens");
        let _acceptor = accepted_lane(endpoint, &mut dials, member).await;

        endpoint.self_down();

        let dial = timeout(Duration::from_secs(60), dials.recv()).await;
        assert!(!matches!(dial, Ok(Some(_))), "the lane dialed again");
    }

    /// A downed endpoint settles nothing locally, so a lane which ends on it signals no watcher of
    /// its member's actors and fails no ask awaiting that member.
    #[tokio::test(start_paused = true)]
    async fn a_lane_ending_on_a_downed_endpoint_settles_nothing() {
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        endpoint
            .send(
                member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane opens");
        let _acceptor = accepted_lane(endpoint, &mut dials, member).await;
        let mut recipient = Recipient::watching(endpoint, member, ActorId::new());
        let reply_to = ReplyTo::<u64>::new(|_, _| ());
        let (request, reply_tags) = endpoint::with_current(endpoint, || {
            reply::record_minted(|| endpoint.codec().encode(&reply_to))
        });
        request.expect("the destination is serialized");
        let pending = endpoint.pending_replies();
        pending.stamp(&reply_tags, member, None);
        pending.confirm(&reply_tags);

        endpoint.self_down();
        eventually(|| endpoint.lane_connected(member.addr()).is_none()).await;

        assert!(recipient.received().is_empty());
        assert_eq!(pending.len(), 1);
    }

    /// A lane keeps dialing until the departure has ended, not beyond it: once a leave has timed
    /// out on a member and severed its connection, the lane does not dial that member again.
    #[tokio::test(start_paused = true)]
    async fn a_lane_dials_no_more_once_its_endpoint_has_left() {
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        endpoint
            .send(
                member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane opens");
        let _acceptor = accepted_lane(endpoint, &mut dials, member).await;

        let departure = endpoint.leave().await.expect("a departure");
        assert_eq!(departure.timed_out(), [addr(2)]);

        let dial = timeout(Duration::from_secs(60), dials.recv()).await;
        assert!(!matches!(dial, Ok(Some(_))), "the lane dialed again");
    }

    /// A peer naming another payload codec is refused as such, in both directions, and the
    /// refusal is terminal: retrying cannot change a node's codec.
    #[tokio::test]
    async fn a_peer_of_another_codec_is_refused() {
        let endpoint = formed(1);
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));

        let mut dialer = Dialer::accepted_by(endpoint);
        dialer.send_handshake(HandshakeV2 {
            codec: "cbor".to_string(),
            ..v2(member, HandshakeIntent::Member, None)
        });
        assert_eq!(dialer.refusal().await, RefusalReason::CodecMismatch);
        dialer.close().await;
        assert!(!ConnectError::Refused(RefusalReason::CodecMismatch).is_retryable());

        let reply = Greeting {
            codec: "cbor".to_string(),
            ..greeting(member, None)
        };
        let error =
            check_dialed(&reply, addr(2), None, endpoint).expect_err("another codec is refused");
        assert_matches!(
            &error,
            ConnectError::CodecMismatch { ours: "postcard", theirs } if theirs == "cbor"
        );
        assert!(!error.is_retryable());
    }

    /// An application version which is no semantic version, and a string beyond the cap, fail
    /// the handshake before anything of it is kept.
    #[tokio::test]
    async fn an_invalid_handshake_string_fails_the_exchange() {
        let invalid = HandshakeV2 {
            app_version: Some("latest".to_string()),
            ..member_handshake(peer())
        };
        let oversize = HandshakeV2 {
            codec: "c".repeat(Handshake::MAX_STRING_LEN + 1),
            ..member_handshake(peer())
        };

        for (handshake, expected) in [
            (invalid, HandshakeError::AppVersion("latest".to_string())),
            (
                oversize,
                HandshakeError::StringTooLong {
                    len: Handshake::MAX_STRING_LEN + 1,
                    max: Handshake::MAX_STRING_LEN,
                },
            ),
        ] {
            let bytes = Frame::Handshake(Handshake::new(handshake))
                .encode_into(Vec::new())
                .expect("handshake encodes");
            let (sent_tx, _sent_rx) = mpsc::channel();
            let mut sender = RecordingSender(sent_tx);
            let mut receiver = FakeReceiver::new([bytes]);

            let exchanged = exchange_handshakes(
                &mut sender,
                &mut receiver,
                member_handshake(peer()),
                Duration::from_secs(1),
            )
            .await;

            let Err(ConnectError::Handshake(error)) = exchanged else {
                panic!("not a handshake error");
            };
            assert_eq!(error.to_string(), expected.to_string());
        }
    }

    /// The application version a peer announces is recorded at the handshake, on the dialing and
    /// on the accepting side, and forgotten with the node's death; a record arriving after the
    /// death, from a handshake which raced it, is not kept.
    #[tokio::test]
    async fn the_app_version_is_recorded_at_the_handshake_and_evicted_at_death() {
        let endpoint = formed(1);
        let dialed = NodeId::new(addr(2));
        let accepted = NodeId::new(addr(3));
        endpoint.update(|membership, _| {
            membership.add_up(dialed);
            membership.add_up(accepted);
        });
        assert_eq!(endpoint.peer(dialed).app_version(), None);

        let reply = Greeting {
            app_version: Some(Version::new(1, 4, 0)),
            ..greeting(dialed, None)
        };
        let _liveness = admit_outbound(&reply, addr(2), None, endpoint).expect("admitted");
        assert_eq!(
            endpoint.peer(dialed).app_version(),
            Some(&Version::new(1, 4, 0))
        );

        let mut dialer = Dialer::accepted_by(endpoint);
        dialer.send_handshake(HandshakeV2 {
            app_version: Some("2.0.0".to_string()),
            ..v2(accepted, HandshakeIntent::Member, None)
        });
        dialer.reply_handshake().await;
        assert_eq!(
            endpoint.peer(accepted).app_version(),
            Some(&Version::new(2, 0, 0))
        );
        dialer.close().await;

        endpoint.node_death(dialed, DeathCause::Manual);
        assert_eq!(endpoint.peer(dialed).app_version(), None);
        assert_eq!(
            endpoint.peer(accepted).app_version(),
            Some(&Version::new(2, 0, 0))
        );

        endpoint.record_peer(
            dialed,
            Some(Version::new(1, 4, 0)),
            endpoint.config().max_frame_size.get(),
        );
        assert_eq!(endpoint.peer(dialed).app_version(), None);
    }

    /// docs/cluster.md, Leaving: the wait is bounded by this member's own `leave_timeout`; "past
    /// it, no `DrainAck` is sent", although the drain completes afterward.
    #[tokio::test]
    async fn no_drain_ack_once_the_deferral_has_expired() {
        let endpoint = formed(1);
        let mut leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let node = leaver.node;
        let mut recipient = Recipient::watching(endpoint, node, ActorId::new());
        leaver.send(&departure(node));
        eventually(|| endpoint.departure_deferred(node)).await;

        let open = leaver.open_stream();
        open.send(&message(endpoint, recipient.id(), 1));
        recipient.receive(1).await;
        leaver.send(&Frame::Drained { data_streams: 1 });
        sleep(Duration::from_millis(50)).await;
        assert!(!leaver.drain_acked(), "the announced stream is still open");

        endpoint.end_overdue_departures(tokio::time::Instant::now() + Duration::from_secs(3600));
        assert!(!endpoint.departure_deferred(node));
        drop(open);
        sleep(Duration::from_millis(200)).await;

        assert!(!leaver.drain_acked(), "no DrainAck past the deadline");
    }

    /// A failing stream of a departing peer ends alone: the other streams are still read to their
    /// end, so a frame arriving on one of them afterward is delivered before the death.
    #[tokio::test]
    async fn a_failing_stream_of_a_departing_peer_leaves_the_others_reading() {
        let endpoint = formed(1);
        let leaver = InboundPeer::admitted_by(endpoint, 2).await;
        let node = leaver.node;
        let mut recipient = Recipient::watching(endpoint, node, ActorId::new());
        leaver.send(&departure(node));
        eventually(|| endpoint.departure_deferred(node)).await;

        let failing = leaver.open_stream();
        let other = leaver.open_stream();
        other.send(&message(endpoint, recipient.id(), 1));
        recipient.receive(1).await;
        failing.0.send(vec![0xff; 8]).expect("the acceptor reads");
        sleep(Duration::from_millis(100)).await;
        other.send(&message(endpoint, recipient.id(), 2));
        recipient.receive(2).await;

        assert_eq!(recipient.received()[..2], [Some(1), Some(2)]);
    }

    #[derive(Serialize, Deserialize)]
    struct BlocksWhenDecoded(u64);

    impl Schema for BlocksWhenDecoded {
        fn decode(codec: Codec, _: SchemaVersion, payload: &[u8]) -> Result<Self, CodecError> {
            GATE_DECODE_STARTED.store(true, Ordering::SeqCst);
            while !GATE_DECODE_RELEASED.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            codec.decode(payload).map(BlocksWhenDecoded)
        }
    }

    /// docs/cluster.md: "after the signal, no message
    /// from that actor is ever delivered through this endpoint again". A node death waits out a
    /// delivery already in flight, so the message lands ahead of the synthesized signal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_node_death_waits_out_a_delivery_in_flight() {
        let (endpoint, _dial_requests, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        let peer = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(peer));
        let target = ActorId::new();
        let (watcher, mailbox) =
            SelfRef::<BlocksWhenDecoded>::new(ActorId::new(), MailboxCapacity::Unbounded);
        endpoint.registry().bind(watcher.actor_ref());
        endpoint
            .watchers()
            .add(peer, target, watcher.make_watcher());
        let frame = message(endpoint, watcher.actor_ref().actor_id(), 42)
            .encode_into(Vec::new())
            .expect("frame encodes");
        let reader = task::spawn(read_frames(
            FakeReceiver::new([frame]),
            peer,
            3,
            endpoint.track_liveness(peer),
            endpoint,
        ));
        while !GATE_DECODE_STARTED.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(1)).await;
        }

        let death = thread::spawn(move || endpoint.node_death(peer, DeathCause::Manual));
        sleep(Duration::from_millis(100)).await;
        let returned_during_the_delivery = death.is_finished();
        GATE_DECODE_RELEASED.store(true, Ordering::SeqCst);
        death.join().expect("the death does not panic");
        let _ = reader.await;

        let order = mailbox
            .split()
            .0
            .close_and_drain()
            .map(|envelope| envelope.incoming)
            .map(|incoming| match incoming {
                Incoming::Message(BlocksWhenDecoded(value)) => format!("Message({value})"),
                Incoming::Terminated(_) => "Terminated".to_string(),
            })
            .collect::<Vec<_>>();
        assert!(
            !returned_during_the_delivery,
            "the death waits for the delivery"
        );
        assert_eq!(order, ["Message(42)", "Terminated"]);
    }

    /// A leaving node gives up a connect still pending as soon as the Left of the member at its
    /// address arrives, rather than when the departure's deadline passes.
    #[tokio::test(start_paused = true)]
    async fn a_leaving_node_gives_up_a_pending_connect_once_no_member_is_up_there() {
        let left_after = Duration::from_millis(100);
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        let departing = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(departing));
        endpoint
            .send(
                departing,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("a lane opens");
        let _pending = dials.recv().await.expect("the lane dials");

        let started = tokio::time::Instant::now();
        let leaving = task::spawn(endpoint.leave());
        while !endpoint.leaving() {
            task::yield_now().await;
        }
        sleep(left_after).await;
        endpoint.update(|membership, _| membership.leave(departing, time::Instant::now()));
        let departure = leaving
            .await
            .expect("the departure does not panic")
            .expect("a departure");

        assert_eq!(departure.departed(), [departing.addr()]);
        assert_eq!(started.elapsed(), left_after);
    }

    /// A lane which dials a node not known here is listed as unacknowledged, and the departure
    /// does not wait for it: no member is Up at its address, so the connect is given up at once.
    #[tokio::test(start_paused = true)]
    async fn a_leaving_node_lists_a_dialing_lane_toward_a_node_not_known_here() {
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        let unknown = NodeId::new(addr(2));
        endpoint
            .send(
                unknown,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("a lane opens toward a node not known here");
        let _pending = dials.recv().await.expect("the lane dials");

        let started = tokio::time::Instant::now();
        let departure = endpoint.leave().await.expect("a departure");

        assert_eq!(departure.unacknowledged(), [unknown.addr()]);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    /// A lane which connects only once the departure has begun, to the successor of the
    /// incarnation it was opened for, resolves by that successor: a successor which never
    /// acknowledges leaves the departure incomplete, although the predecessor is Left.
    #[tokio::test(start_paused = true)]
    async fn a_drain_connected_to_a_successor_resolves_by_the_successor() {
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        let predecessor = NodeId::new(addr(2));
        let successor = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(predecessor));
        endpoint
            .send(
                predecessor,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("a lane opens");
        let dial = dials.recv().await.expect("the lane dials");

        let leaving = task::spawn(endpoint.leave());
        while !endpoint.leaving() {
            task::yield_now().await;
        }
        endpoint.update(|membership, _| {
            membership.leave(predecessor, time::Instant::now());
            membership.add_up(successor);
        });
        let (connected, mut acceptor) = Acceptor::connected();
        acceptor.cluster = endpoint.committed_cluster().expect("a formed cluster");
        assert!(
            dial.answer.send(connected).is_ok(),
            "the lane awaits the dial"
        );
        acceptor.joiner_handshake().await;
        acceptor.send(&Frame::Handshake(Handshake::new(v2(
            successor,
            HandshakeIntent::Member,
            Some(acceptor.cluster),
        ))));
        let departure = leaving
            .await
            .expect("the departure does not panic")
            .expect("a departure");
        drop(acceptor);

        assert_eq!(departure.timed_out(), [successor.addr()]);
        assert!(departure.departed().is_empty());
        assert!(!departure.is_complete());
    }

    /// A leaving node gives up a drain which cannot connect as soon as the Left of the member at
    /// its address arrives, but keeps dialing a member which is still Up until the one deadline of
    /// the departure.
    #[tokio::test(start_paused = true)]
    async fn a_leaving_node_gives_up_a_drain_once_no_member_is_up_there() {
        let left_after = Duration::from_millis(100);
        for with_unreachable in [false, true] {
            let (endpoint, lane_dials, _join_requests) =
                EndpointInner::for_tests(EndpointConfig::new(addr(1)));
            endpoint.form_cluster().expect("an unformed endpoint forms");
            let (dial_tx, mut dials) = unbounded_channel();
            task::spawn(dial_loop(
                Arc::new(ScriptedTransport(dial_tx)),
                lane_dials,
                endpoint,
            ));
            let dialed = Arc::new(Mutex::new(Vec::new()));
            task::spawn({
                let dialed = dialed.clone();
                async move {
                    while let Some(dial) = dials.recv().await {
                        lock(&dialed).push((dial.addr, tokio::time::Instant::now()));
                    }
                }
            });
            let departing = NodeId::new(addr(2));
            let unreachable = NodeId::new(addr(3));
            let members = if with_unreachable {
                vec![departing, unreachable]
            } else {
                vec![departing]
            };
            for &member in &members {
                endpoint.update(|membership, _| membership.add_up(member));
                endpoint
                    .send(
                        member,
                        Frame::Gossip {
                            members: Vec::new(),
                            more: false,
                        },
                    )
                    .expect("a lane opens");
            }

            let started = tokio::time::Instant::now();
            let leaving = task::spawn(endpoint.leave());
            while !endpoint.leaving() {
                task::yield_now().await;
            }
            sleep(left_after).await;
            let left_at = tokio::time::Instant::now();
            endpoint.update(|membership, _| membership.leave(departing, time::Instant::now()));
            let departure = leaving
                .await
                .expect("the departure does not panic")
                .expect("a departure");

            assert_eq!(departure.departed(), [departing.addr()]);
            let dialed = lock(&dialed);
            assert!(
                !dialed
                    .iter()
                    .any(|&(dialed, at)| dialed == departing.addr() && at >= left_at)
            );
            if with_unreachable {
                assert_eq!(departure.timed_out(), [unreachable.addr()]);
                assert_eq!(started.elapsed(), endpoint.config().leave_timeout);
                assert!(
                    dialed
                        .iter()
                        .any(|&(dialed, at)| dialed == unreachable.addr() && at > left_at)
                );
            } else {
                assert_eq!(started.elapsed(), left_after);
            }
        }
    }

    /// docs/cluster.md, "A node which never becomes a
    /// member is answered instead when its lane is given up, together with the asks that lane
    /// fails." Every dial toward a stranger fails until the lane gives up.
    #[tokio::test(start_paused = true)]
    async fn a_given_up_lane_settles_its_asks_and_watches() {
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let stranger = NodeId::new(addr(2));
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        let mut recipient = Recipient::watching(endpoint, stranger, ActorId::new());
        endpoint
            .send(
                stranger,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane opens");
        let reply_to = ReplyTo::<u64>::new(|_, _| ());
        let (request, reply_tags) = endpoint::with_current(endpoint, || {
            reply::record_minted(|| endpoint.codec().encode(&reply_to))
        });
        request.expect("the destination is serialized");
        let pending = endpoint.pending_replies();
        pending.stamp(&reply_tags, stranger, None);
        pending.confirm(&reply_tags);

        while let Ok(Some(dial)) = timeout(Duration::from_secs(600), dials.recv()).await {
            drop(dial);
        }
        eventually(|| endpoint.lane_connected(stranger.addr()).is_none()).await;

        assert_eq!(recipient.received(), [None]);
        assert_eq!(pending.len(), 0);
    }

    /// docs/cluster.md, "`Watch` frames are re-sent
    /// after every reconnect", not only by the refresh.
    #[tokio::test]
    async fn a_reconnect_re_sends_the_watches() {
        let mut config = EndpointConfig::new(addr(1));
        config.watch_refresh_interval = Duration::from_secs(3600);
        let (endpoint, lane_dials, _join_requests) = EndpointInner::for_tests(config);
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        endpoint
            .send(
                member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane opens");
        let first = accepted_lane(endpoint, &mut dials, member).await;
        let target = ActorId::new();
        let recipient = Recipient::watching(endpoint, member, target);
        drop(first);
        endpoint.gossip_tick();

        let mut second = accepted_lane(endpoint, &mut dials, member).await;
        let re_sent = timeout(Duration::from_secs(10), async {
            loop {
                let bytes = second.joiner_bytes().await;
                if let Frame::Watch {
                    target: watched,
                    watcher,
                } = Frame::from_bytes(&bytes).expect("frame decodes")
                    && watched == target
                    && watcher == recipient.id()
                {
                    return;
                }
            }
        })
        .await
        .is_ok();
        assert!(re_sent);
    }

    /// A lane whose acceptor ends the control stream cleanly reconnects at once, so a message
    /// sent right after waits in its queue and rides the next connection rather than being
    /// dead-lettered by a send on the closed one.
    #[tokio::test]
    async fn a_lane_reconnects_when_its_acceptor_ends_the_control_stream() {
        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        endpoint
            .send(
                member,
                Frame::Gossip {
                    members: Vec::new(),
                    more: false,
                },
            )
            .expect("the lane opens");
        drop(accepted_lane(endpoint, &mut dials, member).await);
        sleep(Duration::from_millis(100)).await;

        let target = ActorId::new();
        endpoint
            .send(member, message(endpoint, target, 7))
            .expect("the message is queued");
        sleep(Duration::from_millis(100)).await;
        let dead_lettered = lock(&DEAD_LETTERS).remove(&target);

        let dial = timeout(Duration::from_secs(5), dials.recv())
            .await
            .expect("a second dial in time")
            .expect("a second dial");
        let (connected, mut second) = Acceptor::connected();
        second.cluster = endpoint.committed_cluster().expect("a formed cluster");
        assert!(
            dial.answer.send(connected).is_ok(),
            "the lane awaits the dial"
        );
        second.joiner_handshake().await;
        second.send(&Frame::Handshake(Handshake::new(v2(
            member,
            HandshakeIntent::Member,
            Some(second.cluster),
        ))));
        let delivered = timeout(Duration::from_secs(2), async {
            loop {
                let bytes = second.joiner_bytes().await;
                if let Frame::Message { target: sent, .. } =
                    Frame::from_bytes(&bytes).expect("frame decodes")
                    && sent == target
                {
                    return;
                }
            }
        })
        .await
        .is_ok();

        assert!(!dead_lettered, "the message is not dead-lettered");
        assert!(delivered, "the message rides the next connection");
    }

    /// A lane toward an address no Up member advertises is given up after `max_connect_attempts`
    /// failed attempts, turning its queued frames into dead letters.
    #[tokio::test]
    async fn a_lane_given_up_turns_its_queued_frames_into_dead_letters() {
        let mut config = EndpointConfig::new(addr(1));
        config.max_connect_attempts = NonZeroU32::MIN;
        let (endpoint, lane_dials, _join_requests) = EndpointInner::for_tests(config);
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(ScriptedTransport(dial_tx)),
            lane_dials,
            endpoint,
        ));
        let stranger = NodeId::new(addr(2));
        let targets = [ActorId::new(), ActorId::new()];
        for target in targets {
            endpoint
                .send(stranger, message(endpoint, target, 7))
                .expect("the message is queued");
        }

        drop(
            timeout(Duration::from_secs(5), dials.recv())
                .await
                .expect("the lane dials in time")
                .expect("the lane dials"),
        );

        timeout(Duration::from_secs(5), async {
            while !targets
                .iter()
                .all(|target| lock(&DEAD_LETTERS).contains(target))
            {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the queued messages are dead letters");
        assert!(
            targets
                .iter()
                .all(|target| lock(&DEAD_LETTERS).remove(target))
        );
        assert_eq!(endpoint.lane_connected(stranger.addr()), None);
    }

    /// Frames which an aborted writer took from its queue without handing them to the transport
    /// stay queued, so the next writer sends them first and in order. Only the frames in flight
    /// are dead letters.
    #[tokio::test]
    async fn frames_an_aborted_writer_took_but_did_not_send_ride_the_next_writer() {
        let targets = (0..BATCH_FRAMES + 8)
            .map(|_| ActorId::new())
            .collect::<Vec<_>>();
        let (blocked_tx, blocked_rx) = channel::make_channel();
        for target in &targets {
            blocked_tx
                .send(Frame::Message {
                    target: *target,
                    reply_tags: Vec::new(),
                    schema_version: SchemaVersion::new(0),
                    payload: Cow::Borrowed(&[]),
                    trace: Trace::default(),
                })
                .expect("blocked queue is open");
        }
        let (failed_tx, failed_rx) = channel::make_channel();
        failed_tx
            .send(Frame::Gossip {
                members: Vec::new(),
                more: false,
            })
            .expect("failed queue is open");
        let started = Arc::new(Notify::new());
        let [blocked_rx, failed_rx] =
            [blocked_rx, failed_rx].map(|rx| Arc::new(tokio::sync::Mutex::new(rx)));

        let end = write_streams(
            vec![
                CoordinatedSender::Block(started.clone()),
                CoordinatedSender::FailAfter(started),
            ],
            &[blocked_rx.clone(), failed_rx],
            &Quota::unbounded(),
            "127.0.0.1:1234".parse().expect("valid address"),
            1024,
            3,
            tokio::sync::watch::channel(None).1,
            leave_signals(NodeId::new(addr(1)), &NOT_LEAVING).1,
            pending(),
        )
        .await;
        assert!(matches!(end, WriterEnd::ConnectionLost(_)));
        drop(blocked_tx);

        let (sent_tx, sent_rx) = mpsc::channel();
        let end = write_frames(
            RecordingSender(sent_tx),
            blocked_rx,
            Quota::unbounded(),
            "127.0.0.1:1234".parse().expect("valid address"),
            1024,
            3,
            None,
        )
        .await;
        assert!(end.is_ok());
        let sent = sent_rx
            .try_iter()
            .map(
                |bytes| match Frame::from_bytes(&bytes).expect("frame decodes") {
                    Frame::Message { target, .. } => target,
                    frame => panic!("not a message: {frame:?}"),
                },
            )
            .collect::<Vec<_>>();
        assert_eq!(sent, targets[BATCH_FRAMES..]);
        for target in &targets[..BATCH_FRAMES] {
            assert!(lock(&DEAD_LETTERS).remove(target));
        }
    }

    /// A join round towards a silent seed asked last gives the join permit back before the
    /// formation is decided, so an abandoned attempt postpones nothing.
    #[tokio::test(start_paused = true)]
    async fn a_silent_seed_asked_last_does_not_postpone_the_formation() {
        let seeds = FixedSeeds::new(vec![addr(1), addr(2), addr(3)]).expect("seeds");

        let formed = bootstrap_forms_within(seeds, Duration::from_secs(120), |dial| {
            if dial.addr == addr(3) {
                return Some(dial);
            }
            refusing_seed(
                dial,
                Duration::ZERO,
                Duration::ZERO,
                RefusalReason::NoCluster,
            );
            None
        })
        .await;

        assert!(formed, "the lowest address forms beside a silent seed");
    }

    /// A seed holding back joins proves a cluster exists, also when its answer arrives after
    /// `join_attempt_timeout`, so the lowest address forms nothing, whichever seed holds back.
    #[tokio::test(start_paused = true)]
    async fn a_late_joins_held_prevents_the_formation() {
        for held in [addr(2), addr(3)] {
            let seeds = FixedSeeds::new(vec![addr(1), addr(2), addr(3)]).expect("seeds");

            let formed = bootstrap_forms_within(seeds, Duration::from_secs(60), |dial| {
                if dial.addr == held {
                    refusing_seed(
                        dial,
                        Duration::from_millis(4_500),
                        Duration::from_millis(600),
                        RefusalReason::JoinsHeld,
                    );
                } else {
                    refusing_seed(
                        dial,
                        Duration::ZERO,
                        Duration::ZERO,
                        RefusalReason::NoCluster,
                    );
                }
                None
            })
            .await;

            assert!(
                !formed,
                "a cluster holding back joins at {held} forbids forming"
            );
        }
    }

    /// An attempt answered after `join_attempt_timeout` whose snapshot follows more than one
    /// `heartbeat_interval` past it still joins, since the round waits two intervals for it.
    #[tokio::test(start_paused = true)]
    async fn a_snapshot_in_the_second_interval_after_the_bound_still_joins() {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let seed = addr(2);
        let attempt_timeout = Duration::from_secs(1);
        assert_eq!(endpoint.config().heartbeat_interval, attempt_timeout);

        let round = task::spawn(async move {
            membership::join_round(endpoint, &[seed], Some(attempt_timeout)).await
        });
        let dial = joining.dials.recv().await.expect("a dial");
        sleep(Duration::from_millis(500)).await;
        let (connected, mut acceptor) = Acceptor::connected();
        assert!(dial.answer.send(connected).is_ok());
        acceptor.joiner_handshake().await;
        sleep(Duration::from_millis(700)).await;
        acceptor.admit(seed);
        sleep(Duration::from_millis(900)).await;
        acceptor.gossip(vec![Member::new(NodeId::new(seed), MemberState::Up)], false);

        assert!(matches!(
            round.await.expect("the round completes"),
            JoinRound::Joined
        ));
        assert!(endpoint.formed());
    }

    /// Runs bootstrap for addr(1), the lowest of the seeds addr(1) to addr(3), over the real join
    /// loop, handing every dial to `on_dial`; a dial it returns stays unanswered. Answers whether
    /// this node formed within `window`.
    async fn bootstrap_forms_within<D, F>(discovery: D, window: Duration, mut on_dial: F) -> bool
    where
        D: SeedDiscovery + Send + 'static,
        F: FnMut(Dial) -> Option<Dial>,
    {
        let mut joining = joining(1);
        let endpoint = joining.endpoint;
        let config = BootstrapConfig {
            probe_interval: None,
            ..BootstrapConfig::new()
        };
        let bootstrap = task::spawn(bootstrap::run(endpoint, discovery, config));
        let mut unanswered = Vec::new();
        let formed = timeout(window, async {
            while !endpoint.formed() {
                select! {
                    dial = joining.dials.recv() => {
                        unanswered.extend(on_dial(dial.expect("the join loop dials")));
                    }

                    () = sleep(Duration::from_millis(10)) => {}
                }
            }
        })
        .await
        .is_ok();
        bootstrap.abort();
        formed
    }

    /// A seed which connects after `connect_after`, reads the `Join` handshake and refuses with
    /// `reason` after `answer_after`.
    fn refusing_seed(
        dial: Dial,
        connect_after: Duration,
        answer_after: Duration,
        reason: RefusalReason,
    ) {
        task::spawn(async move {
            sleep(connect_after).await;
            let (connected, mut acceptor) = Acceptor::connected();
            if dial.answer.send(connected).is_ok() {
                acceptor.joiner_handshake().await;
                sleep(answer_after).await;
                acceptor.refuse(reason);
            }
        });
    }

    /// A departing peer's frames which reached this node's transport before the peer closed its
    /// connection are all delivered, on streams in use and on streams opened right before the
    /// close. The runtime's workers are blocked while the last frames and the close arrive, so
    /// the transport sees both before any reader runs again.
    #[cfg(feature = "cluster-dev")]
    #[test]
    fn a_departing_connection_closed_with_frames_in_the_transport_loses_none() {
        use crate::cluster::{
            peer::{Admitted, read_streams},
            transport::QuicTransport,
        };
        use std::{sync::Barrier, time::Instant};
        use tokio::{runtime, sync::watch};

        const WORKERS: usize = 4;
        const STREAMS: usize = 16;
        const FRAMES: u64 = 4;
        const ROUNDS: u16 = 3;

        let runtime = runtime::Builder::new_multi_thread()
            .worker_threads(WORKERS)
            .enable_all()
            .build()
            .expect("a runtime builds");
        let (endpoint, _lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let server = runtime
            .block_on(async { QuicTransport::dev(loopback) })
            .expect("server transport");
        let server_addr = server.local_addr().expect("local address");

        for new_streams in [false, true] {
            for round in 0..ROUNDS {
                let leaver = NodeId::new(addr(2_000 + round + if new_streams { 1_000 } else { 0 }));
                let (target, mailbox) =
                    SelfRef::<u64>::new(ActorId::new(), MailboxCapacity::Unbounded);
                endpoint.registry().bind(target.actor_ref());
                let (mut incoming_rx, _registration) = mailbox.split();
                let frames = (0..FRAMES)
                    .map(|value| {
                        message(endpoint, target.actor_ref().actor_id(), value)
                            .encode_into(Vec::new())
                            .expect("the frame encodes")
                    })
                    .collect::<Vec<_>>();
                let sent = STREAMS * frames.len();

                let (go_tx, go_rx) = oneshot::channel::<()>();
                let (closed_tx, closed_rx) = oneshot::channel::<()>();
                let leaving = thread::spawn(move || {
                    let runtime = runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("a runtime builds");
                    runtime.block_on(async move {
                        let client = QuicTransport::dev(loopback).expect("client transport");
                        let ConnectedControl {
                            connection,
                            mut control_tx,
                            control_rx,
                        } = client
                            .connect(server_addr, 1 << 20)
                            .await
                            .expect("connects");
                        control_tx.send(b"hello").await.expect("sends");
                        let mut data = Vec::new();
                        if !new_streams {
                            for _ in 0..STREAMS {
                                let mut stream =
                                    connection.open_data().await.expect("opens a data stream");
                                stream.send(&frames[0]).await.expect("sends");
                                data.push(stream);
                            }
                        }
                        go_rx.await.expect("go");
                        if new_streams {
                            for _ in 0..STREAMS {
                                data.push(
                                    connection.open_data().await.expect("opens a data stream"),
                                );
                            }
                        }
                        let first = usize::from(!new_streams);
                        for stream in &mut data {
                            for frame in &frames[first..] {
                                stream.send(frame).await.expect("sends");
                            }
                        }
                        sleep(Duration::from_millis(100)).await;
                        drop((control_tx, control_rx, data, connection));
                        sleep(Duration::from_millis(100)).await;
                        closed_tx.send(()).expect("the reader waits");
                        drop(client);
                    });
                });

                let (received, deferred_after, finished) = runtime.block_on(async {
                    let connection = server.accept(1 << 20).await.expect("accepts");
                    let (frame_sender, mut control_rx) = connection
                        .accept_control()
                        .await
                        .expect("accepts the control stream");
                    assert_eq!(
                        control_rx.recv().await.expect("receives"),
                        Some(b"hello".as_slice())
                    );
                    endpoint.update(|membership, _| membership.add_up(leaver));
                    let MemberAdmission::Member(inbound) = endpoint.admit_member(leaver) else {
                        panic!("the leaver is admitted as a member");
                    };
                    membership::on_gossip(endpoint, &[Member::new(leaver, MemberState::Left)]);
                    assert!(endpoint.departure_deferred(leaver));
                    let liveness = endpoint.track_liveness(leaver);
                    let (_shutdown_tx, shutdown_rx) = watch::channel(());
                    let reader = task::spawn(read_streams(
                        connection,
                        frame_sender,
                        control_rx,
                        leaver,
                        Admitted {
                            liveness,
                            inbound,
                            version: 3,
                        },
                        endpoint,
                        shutdown_rx,
                    ));

                    let mut received = 0;
                    if !new_streams {
                        let started = Instant::now();
                        while received < STREAMS && started.elapsed() < Duration::from_secs(10) {
                            received += incoming_rx.try_iter().count();
                            sleep(Duration::from_millis(5)).await;
                        }
                        assert_eq!(received, STREAMS, "the first frames arrive while open");
                    }

                    let barrier = Arc::new(Barrier::new(WORKERS + 1));
                    for _ in 0..WORKERS {
                        let barrier = barrier.clone();
                        task::spawn(async move {
                            barrier.wait();
                            thread::sleep(Duration::from_millis(600));
                        });
                    }
                    barrier.wait();
                    go_tx.send(()).expect("the leaver waits");
                    closed_rx.await.expect("the leaver closed");
                    let finished = timeout(Duration::from_secs(10), reader).await.is_ok();
                    received += incoming_rx.try_iter().count();
                    (received, endpoint.departure_deferred(leaver), finished)
                });
                leaving.join().expect("the leaver ran");

                assert!(finished, "read_streams ends, new streams {new_streams}");
                assert!(
                    !deferred_after,
                    "the departure ends, new streams {new_streams}"
                );
                assert_eq!(
                    received, sent,
                    "every frame is delivered, new streams {new_streams}, round {round}"
                );
            }
        }
    }

    /// Blocks its decode until the gate its value names is released, so the reader delivering it
    /// holds its connection's teardown open.
    #[cfg(feature = "__internal")]
    #[derive(Serialize, Deserialize)]
    struct HoldsTeardown(u64);

    #[cfg(feature = "__internal")]
    impl Schema for HoldsTeardown {
        fn decode(codec: Codec, _: SchemaVersion, payload: &[u8]) -> Result<Self, CodecError> {
            let gate = codec.decode::<u64>(payload)?;
            let index = usize::try_from(gate).expect("a gate index");
            TEARDOWN_DECODE_STARTED[index].store(true, Ordering::SeqCst);
            while !TEARDOWN_DECODE_RELEASED[index].load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(HoldsTeardown(gate))
        }
    }

    /// A [ScriptedTransport] whose senders block their send while [HELD_SEND_ARMED] is set,
    /// until [HELD_SEND_RELEASED] is, so a writer task holds its sender.
    #[cfg(feature = "__internal")]
    struct HoldingTransport(ScriptedTransport);

    #[cfg(feature = "__internal")]
    impl Transport for HoldingTransport {
        type Connection = HoldingConnection;

        fn data_streams(&self) -> Option<NonZeroUsize> {
            self.0.data_streams()
        }

        async fn connect(
            &self,
            addr: SocketAddr,
            max_frame_size: usize,
        ) -> Result<ConnectedControl<HoldingConnection>, TransportError> {
            let ConnectedControl {
                connection,
                control_tx,
                control_rx,
            } = self.0.connect(addr, max_frame_size).await?;
            Ok(ConnectedControl {
                connection: HoldingConnection(connection),
                control_tx: HoldingSender(control_tx),
                control_rx,
            })
        }

        async fn accept(&self, _: usize) -> Result<HoldingConnection, TransportError> {
            pending().await
        }
    }

    #[cfg(feature = "__internal")]
    struct HoldingConnection(ScriptedConnection);

    #[cfg(feature = "__internal")]
    impl Connection for HoldingConnection {
        type Sender = HoldingSender;
        type Receiver = ChannelReceiver;

        async fn accept_control(&self) -> Result<(HoldingSender, ChannelReceiver), TransportError> {
            unreachable!("the dialing side opens the control stream")
        }

        async fn open_data(&self) -> Result<HoldingSender, TransportError> {
            self.0.open_data().await.map(HoldingSender)
        }

        async fn accept_data(&self) -> Result<Option<ChannelReceiver>, TransportError> {
            pending().await
        }
    }

    #[cfg(feature = "__internal")]
    struct HoldingSender(ChannelSender);

    #[cfg(feature = "__internal")]
    impl HoldingSender {
        fn hold_while_armed() {
            if HELD_SEND_ARMED.load(Ordering::SeqCst) {
                HELD_SEND_STARTED.store(true, Ordering::SeqCst);
                while !HELD_SEND_RELEASED.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    #[cfg(feature = "__internal")]
    impl FrameSender for HoldingSender {
        async fn send(&mut self, frame: &[u8]) -> Result<(), TransportError> {
            HoldingSender::hold_while_armed();
            self.0.send(frame).await
        }

        async fn send_batch(&mut self, frames: &[Vec<u8>]) -> Result<(), TransportError> {
            HoldingSender::hold_while_armed();
            self.0.send_batch(frames).await
        }

        async fn finish(&mut self) -> Result<(), TransportError> {
            self.0.finish().await
        }
    }

    /// A sever is recorded for an outbound connection only once the lane has torn it down, here
    /// once its reader has finished the delivery it was in and its writer the send it was in.
    #[cfg(feature = "__internal")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_outbound_sever_is_recorded_after_the_teardown() {
        use crate::cluster::endpoint::ConnectionDirection;

        const GATE: u64 = 0;

        let (endpoint, lane_dials, _join_requests) =
            EndpointInner::for_tests(EndpointConfig::new(addr(1)));
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let member = NodeId::new(addr(2));
        endpoint.update(|membership, _| membership.add_up(member));
        let (dial_tx, mut dials) = unbounded_channel();
        task::spawn(dial_loop(
            Arc::new(HoldingTransport(ScriptedTransport(dial_tx))),
            lane_dials,
            endpoint,
        ));
        let gossip = || Frame::Gossip {
            members: Vec::new(),
            more: false,
        };
        endpoint.send(member, gossip()).expect("the lane opens");
        let acceptor = accepted_lane(endpoint, &mut dials, member).await;

        HELD_SEND_ARMED.store(true, Ordering::SeqCst);
        endpoint.send(member, gossip()).expect("the lane is open");
        eventually(|| HELD_SEND_STARTED.load(Ordering::SeqCst)).await;
        let (target, _mailbox) =
            SelfRef::<HoldsTeardown>::new(ActorId::new(), MailboxCapacity::Unbounded);
        endpoint.registry().bind(target.actor_ref());
        acceptor.send(&message(endpoint, target.actor_ref().actor_id(), GATE));
        let gate = usize::try_from(GATE).expect("a gate index");
        eventually(|| TEARDOWN_DECODE_STARTED[gate].load(Ordering::SeqCst)).await;

        let generation = endpoint.sever();
        sleep(Duration::from_millis(100)).await;
        let recorded_during_the_delivery =
            endpoint.severed_since(addr(2), ConnectionDirection::Outbound, generation);
        TEARDOWN_DECODE_RELEASED[gate].store(true, Ordering::SeqCst);
        sleep(Duration::from_millis(100)).await;
        let recorded_during_the_send =
            endpoint.severed_since(addr(2), ConnectionDirection::Outbound, generation);
        HELD_SEND_RELEASED.store(true, Ordering::SeqCst);

        assert!(
            !recorded_during_the_delivery,
            "the reader still holds the teardown open"
        );
        assert!(
            !recorded_during_the_send,
            "the writer still holds the teardown open"
        );
        eventually(|| endpoint.severed_since(addr(2), ConnectionDirection::Outbound, generation))
            .await;
    }

    /// A sever is recorded for an inbound connection only once its reader task has torn it down,
    /// here once a stream reader has finished the delivery it was in.
    #[cfg(feature = "__internal")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_inbound_sever_is_recorded_after_the_teardown() {
        use crate::cluster::endpoint::ConnectionDirection;

        const GATE: u64 = 1;

        let endpoint = formed(1);
        let peer = InboundPeer::admitted_by(endpoint, 2).await;
        let (target, _mailbox) =
            SelfRef::<HoldsTeardown>::new(ActorId::new(), MailboxCapacity::Unbounded);
        endpoint.registry().bind(target.actor_ref());
        peer.send(&message(endpoint, target.actor_ref().actor_id(), GATE));
        let gate = usize::try_from(GATE).expect("a gate index");
        eventually(|| TEARDOWN_DECODE_STARTED[gate].load(Ordering::SeqCst)).await;

        let generation = endpoint.sever();
        sleep(Duration::from_millis(100)).await;
        let recorded_during_the_delivery =
            endpoint.severed_since(addr(2), ConnectionDirection::Inbound, generation);
        TEARDOWN_DECODE_RELEASED[gate].store(true, Ordering::SeqCst);

        assert!(!recorded_during_the_delivery, "the teardown is still open");
        eventually(|| endpoint.severed_since(addr(2), ConnectionDirection::Inbound, generation))
            .await;
    }
}
