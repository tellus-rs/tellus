use crate::{
    ActorConfig, ActorContext, ActorId, ActorRef, ActorSystem, StashMode, TimerMode,
    actor_context::{
        PanicPayload, STATE_FAILED_TO_DROP, catch_panic_and_log, catch_unwind_async, dispose_error,
        drop_containing_panic, drop_panic_payload, new_context, next_incoming, next_incoming_timed,
        should_restart, terminate,
    },
    actor_ref::SelfRef,
    actor_system::watch_root,
    mailbox::Envelope,
    metric::{self, Failure, LiveActor, PersistenceMetrics, PersistenceRecorder, Phase},
    persistence::{
        Persistence,
        codec::{Codec, EncodeError},
        effect::Effect,
        event_sourced::EventSourced,
        persistence_id::PersistenceId,
        seq_no::{SeqNo, SeqNoOverflow},
        store::{
            AppendError, EncodedEvent, EncodedSnapshot, EventStore, SnapshotStore, StoredEvent,
            StoredSnapshot,
        },
        versioned::{DecodeError, Versioned, decode_versioned},
    },
    stash::{self, Stashed, Unstashed},
    timers::{self, Timed, Untimed},
    traces::Trace,
};
#[cfg(feature = "metrics")]
use crate::{
    metric::{Operation, RecoveryOutcome, Stopwatch, StoreOutcome},
    persistence::store::NoSnapshots,
};
use error_ext::StdErrorExt;
#[cfg(feature = "metrics")]
use std::any::TypeId;
use std::{
    any::Any,
    borrow::Cow,
    error::Error,
    num::NonZeroUsize,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;
use tokio::{
    select,
    sync::watch,
    task::{self, consume_budget},
    time::{Instant, error::Elapsed, timeout_at},
};
use tracing::{debug, error, field, warn};

pub(crate) const REPLAY_PAGE: NonZeroUsize = NonZeroUsize::new(512).unwrap();
const FAILED_TO_RECOVER: &str = "actor failed to recover";
const FAILED_TO_APPEND: &str = "actor failed to append events";
const SNAPSHOT_DISCARDED: &str = "snapshot discarded, replaying in full";
const SNAPSHOT_NOT_SAVED: &str = "snapshot not saved";
const VALUES_FAILED_TO_DROP: &str = "actor values failed to drop";

impl<M> ActorSystem<M>
where
    M: Send + 'static,
{
    /// Create an actor system by giving the [EventSourced] actor and [Persistence] for the root
    /// actor, using the default [ActorConfig].
    ///
    /// # Panics
    /// Panics if called outside of a Tokio runtime.
    #[track_caller]
    pub fn event_sourced<A, E, S, C>(actor: A, persistence: Persistence<E, S, C>) -> Self
    where
        A: EventSourced<Command = M> + Send + Sync + 'static,
        A::State: Send + 'static,
        A::Event: Send + 'static,
        A::Snapshot: Send + 'static,
        E: EventStore,
        S: SnapshotStore,
        C: Codec + Send + Sync + 'static,
    {
        Self::event_sourced_with_config(actor, persistence, ActorConfig::default())
    }

    /// Create an actor system by giving the [EventSourced] actor, [Persistence] and [ActorConfig]
    /// for the root actor.
    ///
    /// # Panics
    /// Panics if called outside of a Tokio runtime.
    #[track_caller]
    pub fn event_sourced_with_config<A, E, S, C>(
        actor: A,
        persistence: Persistence<E, S, C>,
        config: ActorConfig,
    ) -> Self
    where
        A: EventSourced<Command = M> + Send + Sync + 'static,
        A::State: Send + 'static,
        A::Event: Send + 'static,
        A::Snapshot: Send + 'static,
        E: EventStore,
        S: SnapshotStore,
        C: Codec + Send + Sync + 'static,
    {
        let (stop_root_tx, stopped_by_parent_rx) = watch::channel(());
        let stop_root_tx = Arc::new(stop_root_tx);

        let root = spawn_event_sourced(stopped_by_parent_rx, actor, persistence, config);
        let terminated_rx = watch_root(&root, stop_root_tx.clone());

        Self::from_parts(root, stop_root_tx, terminated_rx)
    }
}

impl<M, T, St> ActorContext<M, T, St>
where
    T: TimerMode,
    St: StashMode,
{
    /// Spawn an event-sourced child actor with the given [EventSourced] actor and [Persistence],
    /// using the default [ActorConfig].
    ///
    /// # Panics
    /// Panics if called outside of a Tokio runtime.
    #[track_caller]
    pub fn spawn_event_sourced<A, E, S, C>(
        &self,
        actor: A,
        persistence: Persistence<E, S, C>,
    ) -> ActorRef<A::Command>
    where
        A: EventSourced + Send + Sync + 'static,
        A::Command: Send + 'static,
        A::State: Send + 'static,
        A::Event: Send + 'static,
        A::Snapshot: Send + 'static,
        E: EventStore,
        S: SnapshotStore,
        C: Codec + Send + Sync + 'static,
    {
        self.spawn_event_sourced_with_config(actor, persistence, ActorConfig::default())
    }

    /// Spawn an event-sourced child actor with the given [EventSourced] actor, [Persistence] and
    /// [ActorConfig].
    ///
    /// # Panics
    /// Panics if called outside of a Tokio runtime.
    #[track_caller]
    pub fn spawn_event_sourced_with_config<A, E, S, C>(
        &self,
        actor: A,
        persistence: Persistence<E, S, C>,
        config: ActorConfig,
    ) -> ActorRef<A::Command>
    where
        A: EventSourced + Send + Sync + 'static,
        A::Command: Send + 'static,
        A::State: Send + 'static,
        A::Event: Send + 'static,
        A::Snapshot: Send + 'static,
        E: EventStore,
        S: SnapshotStore,
        C: Codec + Send + Sync + 'static,
    {
        spawn_event_sourced(self.stop_children_rx(), actor, persistence, config)
    }
}

macro_rules! run_event_sourced {
    (
        $next_incoming:ident,
        $stash:ident,
        $stopped_by_parent_rx:ident,
        $actor:ident,
        $persistence:ident,
        $config:ident
    ) => {{
        let actor_id = ActorId::new();
        let (self_ref, mut mailbox) = SelfRef::new(actor_id, $config.mailbox_capacity);
        let actor_ref = self_ref.actor_ref().clone();

        task::spawn(async move {
            let mut context = new_context!($stash, self_ref, $config);
            let live_actor = LiveActor::new(&$actor);
            let persistence_metrics = PersistenceMetrics::new(&$actor);
            let persistence_recorder = persistence_metrics.recorder();

            let mut rx = $stopped_by_parent_rx.clone();
            let mut stopped_by_parent = pin!(rx.changed());

            let mut restarts = 0;

            'run: loop {
                #[cfg(feature = "metrics")]
                let recovery_stopwatch = Stopwatch::start();
                let mut recovering =
                    Box::pin(recover_or_log_failure(
                    actor_id,
                    &$actor,
                    persistence_recorder,
                    &$persistence,
                ));
                let recovered = select! {
                    biased;

                    _ = &mut stopped_by_parent => {
                        debug!(
                            actor_id = %actor_id,
                            "stopping, because parent stopped this actor"
                        );
                        drop_containing_panic(actor_id, VALUES_FAILED_TO_DROP, recovering);
                        break 'run;
                    }

                    recovered = &mut recovering => recovered,
                };
                drop(recovering);
                let mut up_since = None;

                let recovered = recovered.inspect_err(|failure| {
                    #[cfg(feature = "metrics")]
                    persistence_recorder.recovery(recovery_stopwatch, RecoveryOutcome::Failed);
                    metric::actor_failed(&$actor, Phase::Recovery, *failure);
                });

                if let Ok(Recovered {
                    id,
                    state,
                    mut next_seq_no,
                }) = recovered
                {
                    if $stopped_by_parent_rx.has_changed().unwrap_or(true) {
                        debug!(
                            actor_id = %actor_id,
                            "stopping, because parent stopped this actor"
                        );
                        drop_containing_panic(actor_id, STATE_FAILED_TO_DROP, state);
                        break 'run;
                    }

                    let log_fields = LogFields::new(actor_id, &id);
                    let state = log_fields.catch_and_log(FAILED_TO_RECOVER, || {
                        $actor.recovered(&context, state)
                    });
                    let state = match state {
                        Ok(state) => {
                            #[cfg(feature = "metrics")]
                            persistence_recorder.recovery(
                                recovery_stopwatch,
                                RecoveryOutcome::Recovered,
                            );
                            Some(state)
                        }

                        Err(failure) => {
                            #[cfg(feature = "metrics")]
                            persistence_recorder.recovery(recovery_stopwatch, RecoveryOutcome::Failed);
                            metric::actor_failed(&$actor, Phase::Recovery, failure);
                            None
                        }
                    };

                    if let Some(mut state) = state {
                        context.settle_stash_at_start();
                        up_since = Some(Instant::now());

                        loop {
                            let envelope = $next_incoming!(
                                $stash,
                                actor_id,
                                mailbox,
                                context,
                                stopped_by_parent
                            );
                            let Some(Envelope { incoming, trace }) = envelope else {
                                drop_containing_panic(actor_id, STATE_FAILED_TO_DROP, state);
                                break 'run;
                            };
                            #[cfg(feature = "traces")]
                            let handle_span = crate::traces::handle_span(
                                actor_id,
                                &$actor,
                                &trace,
                                $config.trace_relation,
                            );
                            context.note_trace(trace);

                            #[cfg(feature = "traces")]
                            let (effect, handle_trace) = handle_span.in_scope(|| {
                                let effect = log_fields.catch_and_log("actor failed", || {
                                    $actor.handle(&context, incoming, &state)
                                });
                                (effect, Trace::current())
                            });
                            #[cfg(feature = "traces")]
                            drop(handle_span);
                            #[cfg(not(feature = "traces"))]
                            let effect = log_fields.catch_and_log("actor failed", || {
                                $actor.handle(&context, incoming, &state)
                            });
                            #[cfg(not(feature = "traces"))]
                            let handle_trace = Trace::current();
                            let effect = match effect {
                                Ok(effect) => effect,

                                Err(failure) => {
                                    metric::actor_failed(&$actor, Phase::Handle, failure);
                                    drop_containing_panic(actor_id, STATE_FAILED_TO_DROP, state);
                                    break;
                                }
                            };

                            let settlement = settle_or_log_failure(
                                actor_id,
                                &$actor,
                                persistence_recorder,
                                &$persistence,
                                &id,
                                state,
                                next_seq_no,
                                effect,
                                handle_trace,
                            )
                            .await;
                            if !matches!(settlement, Settlement::FailedBeforeDurable(_)) {
                                context.settle_stash();
                            }

                            match settlement {
                                Settlement::Settled(settled) => {
                                    state = settled.state;
                                    next_seq_no = settled.next_seq_no;

                                    if settled.stop {
                                        debug!(
                                            actor_id = %actor_id,
                                            "stopping as decided by actor"
                                        );
                                        drop_containing_panic(
                                            actor_id,
                                            STATE_FAILED_TO_DROP,
                                            state,
                                        );
                                        break 'run;
                                    }
                                }

                                Settlement::FailedBeforeDurable(failure)
                                | Settlement::FailedOnceDurable(failure) => {
                                    metric::actor_failed(&$actor, Phase::Settlement, failure);
                                    break;
                                }
                            }
                        }
                    }
                }

                let restart = should_restart(
                    actor_id,
                    $config.supervision_strategy,
                    up_since,
                    &mut restarts,
                    &$stopped_by_parent_rx,
                    &mut stopped_by_parent,
                    &mut context,
                )
                .await;
                if !restart {
                    break;
                }
                metric::actor_restarted(&$actor);
            }

            terminate($actor, context, mailbox, live_actor).await;
        });

        actor_ref
    }};
}

#[track_caller]
pub(crate) fn spawn_event_sourced_untimed<A, E, S, C>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    persistence: Persistence<E, S, C>,
    config: ActorConfig,
) -> ActorRef<A::Command>
where
    A: EventSourced<Timers = Untimed> + Send + Sync + 'static,
    A::Command: Send + 'static,
    A::State: Send + 'static,
    A::Event: Send + 'static,
    A::Snapshot: Send + 'static,
    E: EventStore,
    S: SnapshotStore,
    C: Codec + Send + Sync + 'static,
{
    <A::Stash as stash::Sealed>::spawn_event_sourced_untimed(
        stash::Token(()),
        stopped_by_parent_rx,
        actor,
        persistence,
        config,
    )
}

#[track_caller]
pub(crate) fn spawn_event_sourced_timed<A, E, S, C>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    persistence: Persistence<E, S, C>,
    config: ActorConfig,
) -> ActorRef<A::Command>
where
    A: EventSourced<Timers = Timed> + Send + Sync + 'static,
    A::Command: Send + 'static,
    A::State: Send + 'static,
    A::Event: Send + 'static,
    A::Snapshot: Send + 'static,
    E: EventStore,
    S: SnapshotStore,
    C: Codec + Send + Sync + 'static,
{
    <A::Stash as stash::Sealed>::spawn_event_sourced_timed(
        stash::Token(()),
        stopped_by_parent_rx,
        actor,
        persistence,
        config,
    )
}

#[track_caller]
pub(crate) fn spawn_event_sourced_untimed_unstashed<A, E, S, C>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    persistence: Persistence<E, S, C>,
    config: ActorConfig,
) -> ActorRef<A::Command>
where
    A: EventSourced<Timers = Untimed, Stash = Unstashed> + Send + Sync + 'static,
    A::Command: Send + 'static,
    A::State: Send + 'static,
    A::Event: Send + 'static,
    A::Snapshot: Send + 'static,
    E: EventStore,
    S: SnapshotStore,
    C: Codec + Send + Sync + 'static,
{
    run_event_sourced!(
        next_incoming,
        unstashed,
        stopped_by_parent_rx,
        actor,
        persistence,
        config
    )
}

#[track_caller]
pub(crate) fn spawn_event_sourced_untimed_stashed<A, E, S, C>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    persistence: Persistence<E, S, C>,
    config: ActorConfig,
) -> ActorRef<A::Command>
where
    A: EventSourced<Timers = Untimed, Stash = Stashed> + Send + Sync + 'static,
    A::Command: Send + 'static,
    A::State: Send + 'static,
    A::Event: Send + 'static,
    A::Snapshot: Send + 'static,
    E: EventStore,
    S: SnapshotStore,
    C: Codec + Send + Sync + 'static,
{
    run_event_sourced!(
        next_incoming,
        stashed,
        stopped_by_parent_rx,
        actor,
        persistence,
        config
    )
}

#[track_caller]
pub(crate) fn spawn_event_sourced_timed_unstashed<A, E, S, C>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    persistence: Persistence<E, S, C>,
    config: ActorConfig,
) -> ActorRef<A::Command>
where
    A: EventSourced<Timers = Timed, Stash = Unstashed> + Send + Sync + 'static,
    A::Command: Send + 'static,
    A::State: Send + 'static,
    A::Event: Send + 'static,
    A::Snapshot: Send + 'static,
    E: EventStore,
    S: SnapshotStore,
    C: Codec + Send + Sync + 'static,
{
    run_event_sourced!(
        next_incoming_timed,
        unstashed,
        stopped_by_parent_rx,
        actor,
        persistence,
        config
    )
}

#[track_caller]
pub(crate) fn spawn_event_sourced_timed_stashed<A, E, S, C>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    persistence: Persistence<E, S, C>,
    config: ActorConfig,
) -> ActorRef<A::Command>
where
    A: EventSourced<Timers = Timed, Stash = Stashed> + Send + Sync + 'static,
    A::Command: Send + 'static,
    A::State: Send + 'static,
    A::Event: Send + 'static,
    A::Snapshot: Send + 'static,
    E: EventStore,
    S: SnapshotStore,
    C: Codec + Send + Sync + 'static,
{
    run_event_sourced!(
        next_incoming_timed,
        stashed,
        stopped_by_parent_rx,
        actor,
        persistence,
        config
    )
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) fn apply_events<A>(actor: &A, state: A::State, events: Vec<A::Event>) -> A::State
where
    A: EventSourced,
{
    events
        .into_iter()
        .fold(state, |state, event| actor.apply(state, event))
}

struct Recovered<S> {
    id: PersistenceId,
    state: S,
    next_seq_no: SeqNo,
}

enum Settlement<S> {
    Settled(Settled<S>),
    FailedBeforeDurable(Failure),
    FailedOnceDurable(Failure),
}

struct Settled<S> {
    state: S,
    next_seq_no: SeqNo,
    stop: bool,
}

#[derive(Debug, Error)]
enum ReplayError {
    #[error("event not decodable")]
    Decode { seq_no: SeqNo, source: DecodeError },

    #[error("event stream gap: sequence number {seq_no}, expected {expected}")]
    Gap { seq_no: SeqNo, expected: SeqNo },

    #[error(transparent)]
    Overflow(#[from] SeqNoOverflow),
}

impl ReplayError {
    fn seq_no(&self) -> SeqNo {
        match self {
            Self::Decode { seq_no, .. } | Self::Gap { seq_no, .. } => *seq_no,
            Self::Overflow(overflow) => overflow.seq_no,
        }
    }
}

#[derive(Debug, Error)]
enum StoreCallError<E>
where
    E: Error,
{
    #[error(transparent)]
    Store(E),

    #[error("store call timed out after {0:?}")]
    TimedOut(Duration),
}

#[derive(Debug, Error)]
enum AppendFailure<E>
where
    E: Error,
{
    #[error(transparent)]
    Append(AppendError<E>),

    #[error("append timed out after {0:?}, whether its events were stored is unknown")]
    TimedOut(Duration),
}

#[derive(Debug, Error)]
enum SnapshotError<E>
where
    E: Error,
{
    #[error(transparent)]
    Actor(E),

    #[error(transparent)]
    Encode(#[from] EncodeError),
}

#[derive(Clone, Copy)]
struct LogFields<'a> {
    actor_id: ActorId,
    persistence_id: &'a PersistenceId,
    seq_no: Option<SeqNo>,
    from_seq_no: Option<SeqNo>,
    next_seq_no: Option<SeqNo>,
}

impl<'a> LogFields<'a> {
    fn new(actor_id: ActorId, persistence_id: &'a PersistenceId) -> Self {
        Self {
            actor_id,
            persistence_id,
            seq_no: None,
            from_seq_no: None,
            next_seq_no: None,
        }
    }

    fn with_seq_no(self, seq_no: SeqNo) -> Self {
        Self {
            seq_no: Some(seq_no),
            ..self
        }
    }

    fn with_from_seq_no(self, from_seq_no: SeqNo) -> Self {
        Self {
            from_seq_no: Some(from_seq_no),
            ..self
        }
    }

    fn with_next_seq_no(self, next_seq_no: SeqNo) -> Self {
        Self {
            next_seq_no: Some(next_seq_no),
            ..self
        }
    }

    fn catch_and_log<T, E, F>(self, failure: &str, f: F) -> Result<T, Failure>
    where
        E: Error,
        F: FnOnce() -> Result<T, E>,
    {
        self.log_failure(failure, self.catch_panic_and_log(failure, f))
    }

    fn catch_panic_and_log<T, F>(self, failure: &str, f: F) -> Result<T, Failure>
    where
        F: FnOnce() -> T,
    {
        catch_unwind(AssertUnwindSafe(f)).map_err(|panic| {
            self.log_panic(failure, panic);
            Failure::Panic
        })
    }

    async fn catch_panic_and_log_async<T, Fut>(self, failure: &str, fut: Fut) -> Result<T, Failure>
    where
        Fut: Future<Output = T>,
    {
        catch_unwind_async(fut).await.map_err(|panic| {
            self.log_panic(failure, panic);
            Failure::Panic
        })
    }

    fn log_failure<T, E>(
        self,
        failure: &str,
        result: Result<Result<T, E>, Failure>,
    ) -> Result<T, Failure>
    where
        E: Error,
    {
        result?.map_err(|error| {
            self.log_error(failure, error);
            Failure::Error
        })
    }

    fn warn_failure<T, E>(
        self,
        warning: &str,
        result: Result<Result<T, E>, Box<dyn Any + Send>>,
    ) -> Option<T>
    where
        E: Error,
    {
        match result {
            Ok(Ok(value)) => Some(value),

            Ok(Err(error)) => {
                dispose_error(self.actor_id, error, |error| {
                    warn!(
                        actor_id = %self.actor_id,
                        persistence_id = %self.persistence_id,
                        seq_no = self.seq_no.map(field::display),
                        from_seq_no = self.from_seq_no.map(field::display),
                        next_seq_no = self.next_seq_no.map(field::display),
                        error = error.as_chain(),
                        "{warning}"
                    );
                });
                None
            }

            Err(panic) => {
                warn!(
                    actor_id = %self.actor_id,
                    persistence_id = %self.persistence_id,
                    seq_no = self.seq_no.map(field::display),
                    from_seq_no = self.from_seq_no.map(field::display),
                    next_seq_no = self.next_seq_no.map(field::display),
                    panic = %PanicPayload(panic.as_ref()),
                    "{warning}"
                );
                drop_panic_payload(Some(self.actor_id), panic);
                None
            }
        }
    }

    fn log_panic(self, failure: &str, panic: Box<dyn Any + Send>) {
        error!(
            actor_id = %self.actor_id,
            persistence_id = %self.persistence_id,
            seq_no = self.seq_no.map(field::display),
            from_seq_no = self.from_seq_no.map(field::display),
            next_seq_no = self.next_seq_no.map(field::display),
            panic = %PanicPayload(panic.as_ref()),
            "{failure}"
        );
        drop_panic_payload(Some(self.actor_id), panic);
    }

    fn log_error<E>(self, failure: &str, error: E)
    where
        E: Error,
    {
        dispose_error(self.actor_id, error, |error| {
            error!(
                actor_id = %self.actor_id,
                persistence_id = %self.persistence_id,
                seq_no = self.seq_no.map(field::display),
                from_seq_no = self.from_seq_no.map(field::display),
                next_seq_no = self.next_seq_no.map(field::display),
                error = error.as_chain(),
                "{failure}"
            );
        });
    }
}

#[track_caller]
fn spawn_event_sourced<A, E, S, C>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    persistence: Persistence<E, S, C>,
    config: ActorConfig,
) -> ActorRef<A::Command>
where
    A: EventSourced + Send + Sync + 'static,
    A::Command: Send + 'static,
    A::State: Send + 'static,
    A::Event: Send + 'static,
    A::Snapshot: Send + 'static,
    E: EventStore,
    S: SnapshotStore,
    C: Codec + Send + Sync + 'static,
{
    <A::Timers as timers::Sealed>::spawn_event_sourced(
        timers::Token(()),
        stopped_by_parent_rx,
        actor,
        persistence,
        config,
    )
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
#[cfg_attr(not(feature = "metrics"), expect(unused_variables))]
async fn recover_or_log_failure<A, E, S, C>(
    actor_id: ActorId,
    actor: &A,
    metrics: PersistenceRecorder<'_, A>,
    persistence: &Persistence<E, S, C>,
) -> Result<Recovered<A::State>, Failure>
where
    A: EventSourced,
    E: EventStore,
    S: SnapshotStore,
    C: Codec,
{
    let id = catch_panic_and_log(actor_id, FAILED_TO_RECOVER, || actor.persistence_id())
        .ok_or(Failure::Panic)?;
    let log_fields = LogFields::new(actor_id, &id);

    #[cfg(feature = "metrics")]
    let stopwatch = Stopwatch::start();
    let loaded = log_fields
        .catch_panic_and_log_async(
            FAILED_TO_RECOVER,
            load_snapshot(&persistence.snapshot_store, &id, persistence.timeout),
        )
        .await;
    #[cfg(feature = "metrics")]
    if has_snapshot_store::<S>() {
        metrics.store_call(Operation::SnapshotLoad, stopwatch, store_outcome(&loaded));
    }
    let snapshot = log_fields.log_failure(FAILED_TO_RECOVER, loaded)?;

    let decoded = snapshot.and_then(|stored| {
        let StoredSnapshot {
            next_seq_no,
            snapshot,
        } = stored;

        let decoded = catch_unwind(AssertUnwindSafe(|| {
            decode_versioned::<A::Snapshot, C>(
                &persistence.codec,
                &snapshot.manifest,
                snapshot.schema_version,
                &snapshot.payload,
            )
        }));
        log_fields
            .with_next_seq_no(next_seq_no)
            .warn_failure(SNAPSHOT_DISCARDED, decoded)
            .map(|snapshot| (snapshot, next_seq_no))
    });

    let (mut state, mut next_seq_no) = match decoded {
        Some((snapshot, next_seq_no)) => {
            let state = log_fields
                .with_next_seq_no(next_seq_no)
                .catch_and_log(FAILED_TO_RECOVER, || actor.init_from_snapshot(snapshot))?;

            (state, next_seq_no)
        }

        None => {
            let state = log_fields.catch_and_log(FAILED_TO_RECOVER, || actor.init())?;

            (state, SeqNo::ZERO)
        }
    };

    loop {
        let page_fields = log_fields.with_from_seq_no(next_seq_no);
        #[cfg(feature = "metrics")]
        let stopwatch = Stopwatch::start();
        let page = page_fields
            .catch_panic_and_log_async(
                FAILED_TO_RECOVER,
                read_page(
                    &persistence.event_store,
                    &id,
                    next_seq_no,
                    persistence.timeout,
                ),
            )
            .await;
        #[cfg(feature = "metrics")]
        metrics.store_call(Operation::Read, stopwatch, store_outcome(&page));
        let page = match page_fields.log_failure(FAILED_TO_RECOVER, page) {
            Ok(page) => page,

            Err(failure) => {
                drop_containing_panic(actor_id, STATE_FAILED_TO_DROP, state);
                return Err(failure);
            }
        };
        let page_len = page.len();

        let replayed = page_fields.catch_panic_and_log(FAILED_TO_RECOVER, || {
            replay_page(actor, &persistence.codec, state, next_seq_no, page)
        })?;
        (state, next_seq_no) = match replayed {
            Ok(replayed) => replayed,

            Err(error) => {
                log_fields
                    .with_seq_no(error.seq_no())
                    .log_error(FAILED_TO_RECOVER, error);
                return Err(Failure::Error);
            }
        };

        if page_len < REPLAY_PAGE.get() {
            break;
        }
    }

    Ok(Recovered {
        id,
        state,
        next_seq_no,
    })
}

#[expect(clippy::too_many_arguments)]
#[cfg_attr(feature = "hotpath", hotpath::measure)]
#[cfg_attr(not(feature = "metrics"), expect(unused_variables))]
async fn settle_or_log_failure<A, E, S, C>(
    actor_id: ActorId,
    actor: &A,
    metrics: PersistenceRecorder<'_, A>,
    persistence: &Persistence<E, S, C>,
    id: &PersistenceId,
    mut state: A::State,
    mut next_seq_no: SeqNo,
    effect: Effect<A>,
    handle_trace: Trace,
) -> Settlement<A::State>
where
    A: EventSourced,
    E: EventStore,
    S: SnapshotStore,
    C: Codec,
{
    let log_fields = LogFields::new(actor_id, id);
    let Effect {
        events,
        stop,
        thens,
    } = effect;
    let appended = !events.is_empty();

    if appended {
        let append_fields = log_fields.with_next_seq_no(next_seq_no);
        let count = events.len();
        let head = next_seq_no.advanced_by(count).ok_or(SeqNoOverflow {
            seq_no: next_seq_no,
            count,
        });
        let head = match append_fields.log_failure(FAILED_TO_APPEND, Ok(head)) {
            Ok(head) => head,

            Err(failure) => {
                drop_containing_panic(actor_id, VALUES_FAILED_TO_DROP, (state, events, thens));
                return Settlement::FailedBeforeDurable(failure);
            }
        };

        let encoded = append_fields.catch_and_log("actor failed to encode events", || {
            encode_events::<A, C>(&persistence.codec, &events)
        });
        let encoded = match encoded {
            Ok(encoded) => encoded,

            Err(failure) => {
                drop_containing_panic(actor_id, VALUES_FAILED_TO_DROP, (state, events, thens));
                return Settlement::FailedBeforeDurable(failure);
            }
        };

        #[cfg(feature = "metrics")]
        let stopwatch = Stopwatch::start();
        let appended_events = append_fields
            .catch_panic_and_log_async(
                FAILED_TO_APPEND,
                append_events(
                    &persistence.event_store,
                    id,
                    next_seq_no,
                    encoded,
                    persistence.timeout,
                ),
            )
            .await;
        #[cfg(feature = "metrics")]
        metrics.store_call(
            Operation::Append,
            stopwatch,
            append_outcome(&appended_events),
        );
        if let Err(failure) = append_fields.log_failure(FAILED_TO_APPEND, appended_events) {
            drop_containing_panic(actor_id, VALUES_FAILED_TO_DROP, (state, events, thens));
            return Settlement::FailedBeforeDurable(failure);
        }

        let applied = append_fields.catch_panic_and_log("actor failed to apply events", || {
            apply_events(actor, state, events)
        });
        let applied = match applied {
            Ok(applied) => applied,

            Err(failure) => {
                drop_containing_panic(actor_id, VALUES_FAILED_TO_DROP, thens);
                return Settlement::FailedOnceDurable(failure);
            }
        };
        state = applied;
        next_seq_no = head;
    }

    #[cfg(feature = "traces")]
    let ran = {
        let has_thens = !thens.is_empty();
        let run_thens = || {
            log_fields.catch_panic_and_log("actor continuation failed", || {
                for then in thens {
                    then(&state);
                }
            })
        };
        if has_thens {
            crate::traces::then_span(actor_id, actor, handle_trace).in_scope(run_thens)
        } else {
            Ok(())
        }
    };
    #[cfg(not(feature = "traces"))]
    let _ = handle_trace;
    #[cfg(not(feature = "traces"))]
    let ran = log_fields.catch_panic_and_log("actor continuation failed", || {
        for then in thens {
            then(&state);
        }
    });
    if let Err(failure) = ran {
        drop_containing_panic(actor_id, STATE_FAILED_TO_DROP, state);
        return Settlement::FailedOnceDurable(failure);
    }

    if appended {
        let snapshot_fields = log_fields.with_next_seq_no(next_seq_no);
        let encoded = catch_unwind(AssertUnwindSafe(|| {
            encode_snapshot(actor, &persistence.codec, &state)
        }));

        if let Some(Some(snapshot)) = snapshot_fields.warn_failure(SNAPSHOT_NOT_SAVED, encoded) {
            #[cfg(feature = "metrics")]
            let stopwatch = Stopwatch::start();
            let saved = catch_unwind_async(save_snapshot(
                &persistence.snapshot_store,
                id,
                next_seq_no,
                snapshot,
                persistence.timeout,
            ))
            .await;
            #[cfg(feature = "metrics")]
            if has_snapshot_store::<S>() {
                let outcome = match saved {
                    Ok(Ok(())) => StoreOutcome::Succeeded,
                    Ok(Err(_)) | Err(_) => StoreOutcome::Failed,
                };
                metrics.store_call(Operation::SnapshotSave, stopwatch, outcome);
            }
            snapshot_fields.warn_failure(SNAPSHOT_NOT_SAVED, saved);
        }
    }

    Settlement::Settled(Settled {
        state,
        next_seq_no,
        stop,
    })
}

#[cfg(feature = "metrics")]
fn has_snapshot_store<S>() -> bool
where
    S: SnapshotStore,
{
    TypeId::of::<S>() != TypeId::of::<NoSnapshots>()
}

#[cfg(feature = "metrics")]
fn store_outcome<T, E>(result: &Result<Result<T, E>, Failure>) -> StoreOutcome {
    match result {
        Ok(Ok(_)) => StoreOutcome::Succeeded,
        Ok(Err(_)) | Err(_) => StoreOutcome::Failed,
    }
}

#[cfg(feature = "metrics")]
fn append_outcome<E>(result: &Result<Result<(), AppendFailure<E>>, Failure>) -> StoreOutcome
where
    E: Error,
{
    match result {
        Ok(Ok(())) => StoreOutcome::Succeeded,
        Ok(Err(AppendFailure::Append(AppendError::Conflict))) => StoreOutcome::Conflict,
        Ok(Err(_)) | Err(_) => StoreOutcome::Failed,
    }
}

async fn load_snapshot<S>(
    snapshot_store: &S,
    id: &PersistenceId,
    timeout: Duration,
) -> Result<Option<StoredSnapshot>, StoreCallError<S::Error>>
where
    S: SnapshotStore,
{
    within(timeout, snapshot_store.load(id))
        .await
        .map_err(|_| StoreCallError::TimedOut(timeout))?
        .map_err(StoreCallError::Store)
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
async fn read_page<E>(
    event_store: &E,
    id: &PersistenceId,
    from_seq_no: SeqNo,
    timeout: Duration,
) -> Result<Vec<StoredEvent>, StoreCallError<E::Error>>
where
    E: EventStore,
{
    within(timeout, event_store.read(id, from_seq_no, REPLAY_PAGE))
        .await
        .map_err(|_| StoreCallError::TimedOut(timeout))?
        .map_err(StoreCallError::Store)
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn replay_page<A, C>(
    actor: &A,
    codec: &C,
    state: A::State,
    next_seq_no: SeqNo,
    page: Vec<StoredEvent>,
) -> Result<(A::State, SeqNo), ReplayError>
where
    A: EventSourced,
    C: Codec,
{
    page.into_iter()
        .try_fold((state, next_seq_no), |(state, next_seq_no), stored| {
            if stored.seq_no != next_seq_no {
                return Err(ReplayError::Gap {
                    seq_no: stored.seq_no,
                    expected: next_seq_no,
                });
            }

            let event = decode_versioned::<A::Event, C>(
                codec,
                &stored.event.manifest,
                stored.event.schema_version,
                &stored.event.payload,
            )
            .map_err(|source| ReplayError::Decode {
                seq_no: stored.seq_no,
                source,
            })?;

            let succ = next_seq_no.succ().ok_or(SeqNoOverflow {
                seq_no: next_seq_no,
                count: 1,
            })?;
            Ok((actor.apply(state, event), succ))
        })
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn encode_events<A, C>(codec: &C, events: &[A::Event]) -> Result<Vec<EncodedEvent>, EncodeError>
where
    A: EventSourced,
    C: Codec,
{
    // Not collect(): collecting into a Result cannot reserve events.len()!
    let mut encoded = Vec::with_capacity(events.len());
    for event in events {
        encoded.push(EncodedEvent {
            manifest: Cow::Borrowed(A::Event::MANIFEST),
            schema_version: A::Event::VERSION,
            payload: codec.encode(event)?,
        });
    }
    Ok(encoded)
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
async fn append_events<E>(
    event_store: &E,
    id: &PersistenceId,
    next_seq_no: SeqNo,
    events: Vec<EncodedEvent>,
    timeout: Duration,
) -> Result<(), AppendFailure<E::Error>>
where
    E: EventStore,
{
    within(timeout, event_store.append(id, next_seq_no, events))
        .await
        .map_err(|_| AppendFailure::TimedOut(timeout))?
        .map_err(AppendFailure::Append)
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn encode_snapshot<A, C>(
    actor: &A,
    codec: &C,
    state: &A::State,
) -> Result<Option<EncodedSnapshot>, SnapshotError<A::Error>>
where
    A: EventSourced,
    C: Codec,
{
    let Some(snapshot) = actor.snapshot(state).map_err(SnapshotError::Actor)? else {
        return Ok(None);
    };
    let payload = codec.encode(&snapshot)?;

    Ok(Some(EncodedSnapshot {
        manifest: Cow::Borrowed(A::Snapshot::MANIFEST),
        schema_version: A::Snapshot::VERSION,
        payload,
    }))
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
async fn save_snapshot<S>(
    snapshot_store: &S,
    id: &PersistenceId,
    next_seq_no: SeqNo,
    snapshot: EncodedSnapshot,
    timeout: Duration,
) -> Result<(), StoreCallError<S::Error>>
where
    S: SnapshotStore,
{
    within(timeout, snapshot_store.save(id, next_seq_no, snapshot))
        .await
        .map_err(|_| StoreCallError::TimedOut(timeout))?
        .map_err(StoreCallError::Store)
}

async fn within<F>(timeout: Duration, call: F) -> Result<F::Output, Elapsed>
where
    F: Future,
{
    timeout_at(timers::deadline(Instant::now(), timeout), call).await
}
