#![cfg_attr(not(feature = "metrics"), expect(unused_variables))]

#[cfg(all(feature = "metrics", feature = "cluster"))]
use crate::cluster::{ClusterState, MemberState};
#[cfg(feature = "metrics")]
use metrics::{Counter, Gauge, counter, gauge};
#[cfg(all(feature = "metrics", feature = "persistence"))]
use metrics::{Histogram, histogram};
use std::marker::PhantomData;
#[cfg(all(feature = "metrics", feature = "cluster"))]
use std::sync::Arc;
#[cfg(all(feature = "metrics", feature = "persistence"))]
use std::time::Instant;
#[cfg(feature = "metrics")]
use std::{any::type_name, error::Error, sync::OnceLock};
#[cfg(all(feature = "metrics", feature = "cluster"))]
use tokio::sync::watch;

#[cfg(any(feature = "metrics", feature = "persistence"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    Error,
    Panic,
}

#[cfg(any(feature = "metrics", feature = "persistence"))]
impl Failure {
    #[cfg(feature = "metrics")]
    fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Panic => "panic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    Init,
    Receive,
    #[cfg(feature = "persistence")]
    Recovery,
    #[cfg(feature = "persistence")]
    Handle,
    #[cfg(feature = "persistence")]
    Settlement,
}

impl Phase {
    #[cfg(feature = "metrics")]
    fn as_str(self) -> &'static str {
        match self {
            Self::Init => "init",
            Self::Receive => "receive",
            #[cfg(feature = "persistence")]
            Self::Recovery => "recovery",
            #[cfg(feature = "persistence")]
            Self::Handle => "handle",
            #[cfg(feature = "persistence")]
            Self::Settlement => "settlement",
        }
    }
}

#[cfg(all(feature = "metrics", feature = "persistence"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Append,
    Read,
    SnapshotSave,
    SnapshotLoad,
}

#[cfg(all(feature = "metrics", feature = "persistence"))]
impl Operation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Read => "read",
            Self::SnapshotSave => "snapshot_save",
            Self::SnapshotLoad => "snapshot_load",
        }
    }
}

#[cfg(all(feature = "metrics", feature = "persistence"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreOutcome {
    Succeeded,
    Failed,
    Conflict,
}

#[cfg(all(feature = "metrics", feature = "persistence"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoveryOutcome {
    Recovered,
    Failed,
}

#[cfg(all(feature = "metrics", feature = "persistence"))]
impl RecoveryOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Recovered => "recovered",
            Self::Failed => "failed",
        }
    }
}

#[cfg(all(feature = "metrics", feature = "persistence"))]
#[derive(Clone, Copy)]
pub(crate) struct Stopwatch {
    started: Instant,
}

#[cfg(all(feature = "metrics", feature = "persistence"))]
impl Stopwatch {
    pub(crate) fn start() -> Self {
        Self {
            started: Instant::now(),
        }
    }
}

#[cfg(feature = "cluster")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FrameDrop {
    LaneClosed,
    InFlight,
    Oversize,
    NotEncodable,
}

#[cfg(feature = "cluster")]
impl FrameDrop {
    #[cfg(feature = "metrics")]
    const ALL: [Self; 4] = {
        match Self::LaneClosed {
            Self::LaneClosed | Self::InFlight | Self::Oversize | Self::NotEncodable => {}
        }
        [
            Self::LaneClosed,
            Self::InFlight,
            Self::Oversize,
            Self::NotEncodable,
        ]
    };

    #[cfg(feature = "metrics")]
    fn as_str(self) -> &'static str {
        match self {
            Self::LaneClosed => "lane_closed",
            Self::InFlight => "in_flight",
            Self::Oversize => "oversize",
            Self::NotEncodable => "not_encodable",
        }
    }
}

#[cfg(feature = "cluster")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeathCause {
    DowningProvider,
    Manual,
    Gossip,
    Superseded,
}

#[cfg(feature = "cluster")]
impl DeathCause {
    #[cfg(feature = "metrics")]
    const ALL: [Self; 4] = {
        match Self::DowningProvider {
            Self::DowningProvider | Self::Manual | Self::Gossip | Self::Superseded => {}
        }
        [
            Self::DowningProvider,
            Self::Manual,
            Self::Gossip,
            Self::Superseded,
        ]
    };

    #[cfg(feature = "metrics")]
    fn as_str(self) -> &'static str {
        match self {
            Self::DowningProvider => "downing_provider",
            Self::Manual => "manual",
            Self::Gossip => "gossip",
            Self::Superseded => "superseded",
        }
    }
}

#[cfg(feature = "cluster")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionLoss {
    StreamFailed,
    DecodeFailure,
    OversizeFrame,
    UnexpectedFrame,
    ConnectionFailed,
    TransportSendFailed,
}

#[cfg(feature = "cluster")]
impl ConnectionLoss {
    #[cfg(feature = "metrics")]
    const ALL: [Self; 6] = {
        match Self::StreamFailed {
            Self::StreamFailed
            | Self::DecodeFailure
            | Self::OversizeFrame
            | Self::UnexpectedFrame
            | Self::ConnectionFailed
            | Self::TransportSendFailed => {}
        }
        [
            Self::StreamFailed,
            Self::DecodeFailure,
            Self::OversizeFrame,
            Self::UnexpectedFrame,
            Self::ConnectionFailed,
            Self::TransportSendFailed,
        ]
    };

    #[cfg(feature = "metrics")]
    fn as_str(self) -> &'static str {
        match self {
            Self::StreamFailed => "stream_failed",
            Self::DecodeFailure => "decode_failure",
            Self::OversizeFrame => "oversize_frame",
            Self::UnexpectedFrame => "unexpected_frame",
            Self::ConnectionFailed => "connection_failed",
            Self::TransportSendFailed => "transport_send_failed",
        }
    }
}

pub(crate) struct LiveActor<A> {
    #[cfg(feature = "metrics")]
    gauge: Option<Gauge>,
    _actor: PhantomData<fn() -> A>,
}

impl<A> LiveActor<A> {
    pub(crate) fn new(_actor: &A) -> Self {
        #[cfg(feature = "metrics")]
        let gauge = gauge!("tellus_actors", "actor_type" => type_name::<A>());
        #[cfg(feature = "metrics")]
        gauge.increment(1);
        Self {
            #[cfg(feature = "metrics")]
            gauge: Some(gauge),
            _actor: PhantomData,
        }
    }

    #[cfg(feature = "test-util")]
    pub(crate) fn untracked() -> Self {
        Self {
            #[cfg(feature = "metrics")]
            gauge: None,
            _actor: PhantomData,
        }
    }
}

#[cfg(feature = "metrics")]
impl<A> Drop for LiveActor<A> {
    fn drop(&mut self) {
        if let Some(gauge) = &self.gauge {
            gauge.decrement(1);
        }
    }
}

#[cfg(feature = "metrics")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeadLetter {
    MailboxFull,
    Terminated,
    #[cfg(feature = "cluster")]
    OutboundQueueFull,
    #[cfg(feature = "cluster")]
    NodeUnreachable,
    #[cfg(feature = "cluster")]
    NotEncodable,
    #[cfg(feature = "cluster")]
    FrameTooLarge,
    #[cfg(feature = "cluster")]
    EndpointNotStarted,
}

#[cfg(feature = "metrics")]
impl DeadLetter {
    fn as_str(self) -> &'static str {
        match self {
            Self::MailboxFull => "mailbox_full",
            Self::Terminated => "terminated",
            #[cfg(feature = "cluster")]
            Self::OutboundQueueFull => "outbound_queue_full",
            #[cfg(feature = "cluster")]
            Self::NodeUnreachable => "node_unreachable",
            #[cfg(feature = "cluster")]
            Self::NotEncodable => "not_encodable",
            #[cfg(feature = "cluster")]
            Self::FrameTooLarge => "frame_too_large",
            #[cfg(feature = "cluster")]
            Self::EndpointNotStarted => "endpoint_not_started",
        }
    }
}

#[cfg(feature = "metrics")]
pub(crate) trait DeadLetterReason
where
    Self: Error,
{
    fn dead_letter_reason(&self) -> DeadLetter;
}

#[cfg(feature = "metrics")]
#[derive(Default)]
pub(crate) struct DeadLetterCounters {
    mailbox_full: OnceLock<Counter>,
    terminated: OnceLock<Counter>,
}

#[cfg(feature = "metrics")]
impl DeadLetterCounters {
    pub(crate) fn count<M>(&self, reason: DeadLetter) {
        let slot = match reason {
            DeadLetter::MailboxFull => &self.mailbox_full,
            DeadLetter::Terminated => &self.terminated,
            #[cfg(feature = "cluster")]
            _ => return dead_letter::<M>(reason),
        };
        slot.get_or_init(|| dead_letter_counter::<M>(reason))
            .increment(1);
    }
}

#[cfg(not(feature = "metrics"))]
pub(crate) fn caught_value<A, T>(_actor: &A, phase: Phase, caught: Option<T>) -> Option<T> {
    caught
}

#[cfg(feature = "metrics")]
pub(crate) fn caught_value<A, T>(actor: &A, phase: Phase, caught: Result<T, Failure>) -> Option<T> {
    match caught {
        Ok(value) => Some(value),

        Err(failure) => {
            actor_failed(actor, phase, failure);
            None
        }
    }
}

#[cfg(any(feature = "metrics", feature = "persistence"))]
pub(crate) fn actor_failed<A>(_actor: &A, phase: Phase, failure: Failure) {
    #[cfg(feature = "metrics")]
    counter!(
        "tellus_actor_failures_total",
        "actor_type" => type_name::<A>(),
        "phase" => phase.as_str(),
        "kind" => failure.as_str()
    )
    .increment(1);
}

pub(crate) fn actor_restarted<A>(_actor: &A) {
    #[cfg(feature = "metrics")]
    counter!("tellus_actor_restarts_total", "actor_type" => type_name::<A>()).increment(1);
}

#[cfg(all(feature = "metrics", feature = "cluster"))]
pub(crate) fn dead_letter<M>(reason: DeadLetter) {
    dead_letter_counter::<M>(reason).increment(1);
}

#[cfg(feature = "metrics")]
fn dead_letter_counter<M>(reason: DeadLetter) -> Counter {
    counter!(
        "tellus_dead_letters_total",
        "message_type" => type_name::<M>(),
        "reason" => reason.as_str()
    )
}

#[cfg(feature = "persistence")]
pub(crate) struct PersistenceMetrics<A> {
    #[cfg(feature = "metrics")]
    durations: [OnceLock<Histogram>; 4],
    #[cfg(feature = "metrics")]
    failures: [OnceLock<Counter>; 4],
    #[cfg(feature = "metrics")]
    conflicts: OnceLock<Counter>,
    #[cfg(feature = "metrics")]
    recoveries: [OnceLock<Histogram>; 2],
    _actor: PhantomData<fn() -> A>,
}

#[cfg(feature = "persistence")]
impl<A> PersistenceMetrics<A> {
    pub(crate) fn new(_actor: &A) -> Self {
        Self {
            #[cfg(feature = "metrics")]
            durations: Default::default(),
            #[cfg(feature = "metrics")]
            failures: Default::default(),
            #[cfg(feature = "metrics")]
            conflicts: OnceLock::new(),
            #[cfg(feature = "metrics")]
            recoveries: Default::default(),
            _actor: PhantomData,
        }
    }

    pub(crate) fn recorder(&self) -> PersistenceRecorder<'_, A> {
        PersistenceRecorder {
            #[cfg(feature = "metrics")]
            metrics: self,
            _metrics: PhantomData,
        }
    }
}

#[cfg(feature = "persistence")]
pub(crate) struct PersistenceRecorder<'a, A> {
    #[cfg(feature = "metrics")]
    metrics: &'a PersistenceMetrics<A>,
    _metrics: PhantomData<&'a PersistenceMetrics<A>>,
}

#[cfg(feature = "persistence")]
impl<A> Clone for PersistenceRecorder<'_, A> {
    fn clone(&self) -> Self {
        *self
    }
}

#[cfg(feature = "persistence")]
impl<A> Copy for PersistenceRecorder<'_, A> {}

#[cfg(all(feature = "metrics", feature = "persistence"))]
impl<A> PersistenceRecorder<'_, A> {
    pub(crate) fn store_call(
        self,
        operation: Operation,
        stopwatch: Stopwatch,
        outcome: StoreOutcome,
    ) {
        let index = operation as usize;
        self.metrics.durations[index]
            .get_or_init(|| {
                histogram!(
                    "tellus_store_operation_duration_seconds",
                    "actor_type" => type_name::<A>(),
                    "operation" => operation.as_str()
                )
            })
            .record(stopwatch.started.elapsed());
        match outcome {
            StoreOutcome::Succeeded => {}

            StoreOutcome::Failed => self.metrics.failures[index]
                .get_or_init(|| {
                    counter!(
                        "tellus_store_failures_total",
                        "actor_type" => type_name::<A>(),
                        "operation" => operation.as_str()
                    )
                })
                .increment(1),

            StoreOutcome::Conflict => self
                .metrics
                .conflicts
                .get_or_init(
                    || counter!("tellus_append_conflicts_total", "actor_type" => type_name::<A>()),
                )
                .increment(1),
        }
    }

    pub(crate) fn recovery(self, stopwatch: Stopwatch, outcome: RecoveryOutcome) {
        self.metrics.recoveries[outcome as usize]
            .get_or_init(|| {
                histogram!(
                    "tellus_recovery_duration_seconds",
                    "actor_type" => type_name::<A>(),
                    "outcome" => outcome.as_str()
                )
            })
            .record(stopwatch.started.elapsed());
    }
}

#[cfg(all(feature = "metrics", feature = "cluster"))]
pub(crate) fn register_cluster_counters() {
    for cause in DeathCause::ALL {
        counter!("tellus_cluster_node_deaths_total", "cause" => cause.as_str()).increment(0);
    }
    for loss in ConnectionLoss::ALL {
        counter!("tellus_cluster_connections_lost_total", "reason" => loss.as_str()).increment(0);
    }
    for drop in FrameDrop::ALL {
        counter!("tellus_cluster_frames_dropped_total", "reason" => drop.as_str()).increment(0);
    }
}

#[cfg(feature = "cluster")]
pub(crate) fn frame_dropped(drop: FrameDrop) {
    #[cfg(feature = "metrics")]
    counter!("tellus_cluster_frames_dropped_total", "reason" => drop.as_str()).increment(1);
}

#[cfg(feature = "cluster")]
pub(crate) fn node_death(cause: DeathCause) {
    #[cfg(feature = "metrics")]
    counter!("tellus_cluster_node_deaths_total", "cause" => cause.as_str()).increment(1);
}

#[cfg(feature = "cluster")]
pub(crate) fn connection_lost(loss: ConnectionLoss) {
    #[cfg(feature = "metrics")]
    counter!("tellus_cluster_connections_lost_total", "reason" => loss.as_str()).increment(1);
}

#[cfg(all(feature = "metrics", feature = "cluster"))]
pub(crate) async fn membership_gauges(mut state_rx: watch::Receiver<Arc<ClusterState>>) {
    loop {
        let state = state_rx.borrow_and_update().clone();
        for (member_state, label) in [
            (MemberState::Up, "up"),
            (MemberState::Left, "left"),
            (MemberState::Down, "down"),
        ] {
            let count = state
                .members()
                .iter()
                .filter(|member| member.state() == member_state)
                .count();
            gauge!("tellus_cluster_members", "state" => label).set(count as f64);
        }
        gauge!("tellus_cluster_unreachable_members").set(state.unreachable().len() as f64);

        if state_rx.changed().await.is_err() {
            break;
        }
    }
}

#[cfg(all(test, feature = "metrics"))]
mod tests {
    use crate::{Actor, ActorContext, ActorSystem, Control, Incoming, Unstashed, Untimed};
    #[cfg(feature = "cluster")]
    use crate::{
        cluster::{ClusterState, Member, MemberState, NodeId},
        metric::membership_gauges,
    };
    #[cfg(feature = "cluster")]
    use metrics::Label;
    use metrics::{
        Counter, Gauge, GaugeFn, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit,
    };
    #[cfg(feature = "cluster")]
    use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
    use std::{sync::Arc, time::Duration};
    use tokio::time;
    #[cfg(feature = "cluster")]
    use tokio::{sync::watch, task};

    /// A recorder which panics while terminating an actor still signals the actor's watchers.
    #[tokio::test]
    async fn a_panicking_gauge_decrement_still_signals_the_watchers() {
        let _recorder = metrics::set_default_local_recorder(&PanickingGauges);

        let system = ActorSystem::new(Stopping);
        system.root().tell(());
        let terminated = time::timeout(Duration::from_secs(5), system.terminated())
            .await
            .expect("the system terminates in time");
        assert!(terminated.is_ok(), "the root's watcher was signaled");
    }

    /// The gauges follow every published state: members per state and the unreachable ones.
    #[cfg(feature = "cluster")]
    #[tokio::test]
    async fn the_membership_gauges_follow_the_published_state() {
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let _recorder = metrics::set_default_local_recorder(&recorder);
        let [this, peer, gone] = [1, 2, 3].map(|port| NodeId::new(([127, 0, 0, 1], port).into()));
        let up = |node| Member::new(node, MemberState::Up);
        let state = |version, unreachable| {
            Arc::new(ClusterState::new(
                version,
                this,
                None,
                vec![up(this), up(peer), Member::new(gone, MemberState::Down)],
                unreachable,
                Vec::new(),
                Vec::new(),
            ))
        };

        let (state_tx, state_rx) = watch::channel(state(1, vec![up(peer)]));
        task::spawn(membership_gauges(state_rx));
        settle().await;
        assert_eq!(
            gauges(&snapshotter),
            [
                (Some("up"), 2.0),
                (Some("left"), 0.0),
                (Some("down"), 1.0),
                (None, 1.0)
            ]
        );

        state_tx.send_replace(state(2, Vec::new()));
        settle().await;
        assert_eq!(
            gauges(&snapshotter),
            [
                (Some("up"), 2.0),
                (Some("left"), 0.0),
                (Some("down"), 1.0),
                (None, 0.0)
            ]
        );
    }

    #[cfg(feature = "cluster")]
    async fn settle() {
        for _ in 0..16 {
            task::yield_now().await;
        }
    }

    /// The member gauges by state, then the unreachable gauge, without a state label.
    #[cfg(feature = "cluster")]
    fn gauges(snapshotter: &Snapshotter) -> Vec<(Option<&'static str>, f64)> {
        let snapshot = snapshotter.snapshot().into_vec();
        let value = |name: &str, state: Option<&str>| {
            snapshot
                .iter()
                .find(|(key, ..)| {
                    key.key().name() == name && key.key().labels().next().map(Label::value) == state
                })
                .map(|(.., value)| match value {
                    DebugValue::Gauge(value) => value.into_inner(),
                    other => panic!("not a gauge: {other:?}"),
                })
                .expect("the gauge is set")
        };
        let mut gauges = ["up", "left", "down"]
            .map(|state| (Some(state), value("tellus_cluster_members", Some(state))))
            .to_vec();
        gauges.push((None, value("tellus_cluster_unreachable_members", None)));
        gauges
    }

    /// Stops on its first message.
    struct Stopping;

    impl Actor for Stopping {
        type Message = ();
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
            _: Incoming<Self::Message>,
            _: Self::State,
        ) -> Result<Control<Self::State>, Self::Error> {
            Ok(Control::Stop)
        }
    }

    /// Hands out no-op counters and histograms and gauges which panic on a decrement.
    struct PanickingGauges;

    impl Recorder for PanickingGauges {
        fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

        fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

        fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

        fn register_counter(&self, _: &Key, _: &Metadata<'_>) -> Counter {
            Counter::noop()
        }

        fn register_gauge(&self, _: &Key, _: &Metadata<'_>) -> Gauge {
            Gauge::from_arc(Arc::new(PanickingGauge))
        }

        fn register_histogram(&self, _: &Key, _: &Metadata<'_>) -> Histogram {
            Histogram::noop()
        }
    }

    struct PanickingGauge;

    impl GaugeFn for PanickingGauge {
        fn increment(&self, _: f64) {}

        fn decrement(&self, _: f64) {
            panic!("gauge decrement panics on purpose");
        }

        fn set(&self, _: f64) {}
    }
}
