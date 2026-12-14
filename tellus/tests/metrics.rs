//! The metrics recorded through the `metrics` facade, read back from a recorder installed once for
//! this test binary. Every test labels its metrics with an actor or message type of its own, so
//! tests running in parallel do not see each other's values.

mod probe;

use crate::probe::{counter, gauge, gauge_registered, samples};
use serde::{Deserialize, Serialize};
use std::{
    any::type_name,
    borrow::Cow,
    error::Error,
    fmt::{self, Display, Formatter},
    future::pending,
    marker::PhantomData,
    num::{NonZeroU32, NonZeroUsize},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering::SeqCst},
    },
    time::Duration,
};
use tellus::{
    Actor, ActorConfig, ActorContext, ActorSystem, AppendError, Backoff, Control, Effect,
    EncodedEvent, EncodedSnapshot, EventSourced, EventStore, InMemoryStore, Incoming,
    MailboxCapacity, Persistence, PersistenceId, RestartPolicy, SchemaVersion, SeqNo,
    SnapshotStore, StoredEvent, StoredSnapshot, SupervisionStrategy, Unstashed, Untimed, Versioned,
    testing::TestContext,
};
use tokio::{
    runtime::Builder,
    time::{Instant, sleep},
};

const POLL: Duration = Duration::from_millis(5);
const POLL_TIMEOUT: Duration = Duration::from_secs(5);

static GAUGE_IN_DROP: Mutex<Option<f64>> = Mutex::new(None);

/// `tellus_actors` counts an actor from its first poll until its destructor has run, so it reads
/// zero once `terminated` has resolved.
#[tokio::test]
async fn the_live_actor_gauge_returns_to_zero_once_terminated() {
    let labels = [("actor_type", type_name::<Stopping<Gauged>>())];
    probe::install();

    let system = ActorSystem::new(Stopping::<Gauged>::new());
    eventually(|| gauge("tellus_actors", &labels) == 1.0).await;

    system.root().tell(());
    system.terminated().await.expect("the system terminates");
    assert_eq!(gauge("tellus_actors", &labels), 0.0);
}

/// An actor whose task a runtime shutdown drops before it terminates is no longer counted.
#[test]
fn a_runtime_shutdown_uncounts_a_running_actor() {
    let labels = [("actor_type", type_name::<Stopping<ShutDown>>())];
    probe::install();

    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("a runtime can be built");
    let system = runtime.block_on(async {
        let system = ActorSystem::new(Stopping::<ShutDown>::new());
        eventually(|| gauge("tellus_actors", &labels) == 1.0).await;
        system
    });

    drop(runtime);
    assert_eq!(gauge("tellus_actors", &labels), 0.0);
    drop(system);
}

/// `tellus_actors` counts an event-sourced actor too, until it has terminated.
#[tokio::test]
async fn the_live_actor_gauge_counts_an_event_sourced_actor() {
    let labels = [("actor_type", type_name::<Tally<GaugedEventSourced>>())];
    probe::install();

    let store = TestStore::default();
    let system =
        ActorSystem::event_sourced(Tally::<GaugedEventSourced>::new(), store.persistence());
    eventually(|| gauge("tellus_actors", &labels) == 1.0).await;

    system.root().tell(Command::Stop);
    system.terminated().await.expect("the system terminates");
    assert_eq!(gauge("tellus_actors", &labels), 0.0);
}

/// `tellus_actors` still counts an actor while its destructor runs.
#[tokio::test]
async fn the_live_actor_gauge_counts_an_actor_during_its_destructor() {
    probe::install();

    let system = ActorSystem::new(ReadsGaugeOnDrop);
    system.root().tell(());
    system.terminated().await.expect("the system terminates");
    assert_eq!(*GAUGE_IN_DROP.lock().expect("not poisoned"), Some(1.0));
}

/// A test context terminates without having been counted, so it leaves the gauge untouched.
#[tokio::test]
async fn a_test_context_does_not_touch_the_live_actor_gauge() {
    probe::install();

    TestContext::<Uncounted>::new().terminate().await;
    assert!(!gauge_registered("tellus_actors", &[("actor_type", "()")]));
}

#[tokio::test]
async fn init_failures_are_counted_by_kind() {
    probe::install();

    for fault in [Fault::Error, Fault::Panic] {
        let actor = Flaky::<InitFailing>::new(Some(fault));
        let system = ActorSystem::new(actor);
        system.terminated().await.expect("the system terminates");
    }

    let actor_type = type_name::<Flaky<InitFailing>>();
    for kind in ["error", "panic"] {
        let labels = [
            ("actor_type", actor_type),
            ("phase", "init"),
            ("kind", kind),
        ];
        assert_eq!(counter("tellus_actor_failures_total", &labels), 1, "{kind}");
    }
}

/// A receive failure under [SupervisionStrategy::Restart] is counted as a failure and a restart.
#[tokio::test]
async fn receive_failures_and_restarts_are_counted() {
    probe::install();

    let config = ActorConfig::default().with_supervision_strategy(restart());
    let system = ActorSystem::with_config(Flaky::<ReceiveFailing>::new(None), config);
    system.root().tell(Command::Fail(Fault::Error));
    system.root().tell(Command::Fail(Fault::Panic));
    system.root().tell(Command::Stop);
    system.terminated().await.expect("the system terminates");

    let actor_type = type_name::<Flaky<ReceiveFailing>>();
    for kind in ["error", "panic"] {
        let labels = [
            ("actor_type", actor_type),
            ("phase", "receive"),
            ("kind", kind),
        ];
        assert_eq!(counter("tellus_actor_failures_total", &labels), 1, "{kind}");
    }
    let labels = [("actor_type", actor_type)];
    assert_eq!(counter("tellus_actor_restarts_total", &labels), 2);
}

/// A failure of an event-sourced actor under [SupervisionStrategy::Restart] counts a restart.
#[tokio::test]
async fn event_sourced_restarts_are_counted() {
    let labels = [("actor_type", type_name::<Tally<Restarting>>())];
    probe::install();

    let config = ActorConfig::default().with_supervision_strategy(restart());
    let store = TestStore::default();
    let system = ActorSystem::event_sourced_with_config(
        Tally::<Restarting>::new(),
        store.persistence(),
        config,
    );
    system.root().tell(Command::Fail(Fault::Error));
    system.root().tell(Command::Fail(Fault::Panic));
    system.root().tell(Command::Stop);
    system.terminated().await.expect("the system terminates");

    assert_eq!(counter("tellus_actor_restarts_total", &labels), 2);
}

/// A dead letter is labeled by its message type and the reason `tell` dropped it.
#[tokio::test]
async fn dead_letters_are_counted_by_reason() {
    let message_type = type_name::<Letter>();
    probe::install();

    let capacity = MailboxCapacity::Bounded(1.try_into().expect("one is not zero"));
    let config = ActorConfig::default().with_mailbox_capacity(capacity);
    let system = ActorSystem::with_config(Overflowing, config);
    system.root().tell(Letter::Overflow);
    system.terminated().await.expect("the system terminates");

    let labels = [("message_type", message_type), ("reason", "terminated")];
    eventually(|| counter("tellus_dead_letters_total", &labels) == 1).await;
    let labels = [("message_type", message_type), ("reason", "mailbox_full")];
    assert_eq!(counter("tellus_dead_letters_total", &labels), 1);
}

/// Recovery, a persisted command and its snapshot each time their store call; a successful
/// recovery records one `recovered` sample.
#[tokio::test]
async fn store_calls_and_recovery_are_recorded() {
    let actor_type = type_name::<Tally<Recorded>>();
    probe::install();

    let store = TestStore::default();
    let system = ActorSystem::event_sourced(Tally::<Recorded>::new(), store.persistence());
    system.root().tell(Command::Stop);
    system.terminated().await.expect("the system terminates");

    for operation in ["snapshot_load", "read", "append", "snapshot_save"] {
        let labels = [("actor_type", actor_type), ("operation", operation)];
        assert_eq!(
            samples("tellus_store_operation_duration_seconds", &labels),
            1,
            "{operation}"
        );
        assert_eq!(
            counter("tellus_store_failures_total", &labels),
            0,
            "{operation}"
        );
    }
    let labels = [("actor_type", actor_type), ("outcome", "recovered")];
    assert_eq!(samples("tellus_recovery_duration_seconds", &labels), 1);
}

/// Without a snapshot store, neither a snapshot load nor a snapshot save is recorded.
#[tokio::test]
async fn no_snapshot_store_records_no_snapshot_calls() {
    let actor_type = type_name::<Tally<Unsnapshotted>>();
    probe::install();

    let persistence = Persistence::new(TestStore::default());
    let system = ActorSystem::event_sourced(Tally::<Unsnapshotted>::new(), persistence);
    system.root().tell(Command::Stop);
    system.terminated().await.expect("the system terminates");

    for (operation, recorded) in [
        ("snapshot_load", 0),
        ("read", 1),
        ("append", 1),
        ("snapshot_save", 0),
    ] {
        let labels = [("actor_type", actor_type), ("operation", operation)];
        assert_eq!(
            samples("tellus_store_operation_duration_seconds", &labels),
            recorded,
            "{operation}"
        );
    }
}

/// A failed and a timed out append are store failures and settlement failures, an append conflict
/// is a settlement failure but no store failure.
#[tokio::test]
async fn append_failures_timeouts_and_conflicts_are_told_apart() {
    probe::install();

    let store = TestStore::default();
    store.failing_appends.store(1, SeqCst);
    let system = ActorSystem::event_sourced(Tally::<AppendFailing>::new(), store.persistence());
    system.root().tell(Command::Stop);
    system.terminated().await.expect("the system terminates");

    let store = TestStore::default();
    store.hanging_appends.store(1, SeqCst);
    let persistence = store
        .persistence()
        .with_timeout(Duration::from_millis(50))
        .expect("the timeout is valid");
    let system = ActorSystem::event_sourced(Tally::<AppendTimingOut>::new(), persistence);
    system.root().tell(Command::Stop);
    system.terminated().await.expect("the system terminates");

    let store = TestStore::default();
    let system = ActorSystem::event_sourced(Tally::<AppendConflicting>::new(), store.persistence());
    let recovered = [
        ("actor_type", type_name::<Tally<AppendConflicting>>()),
        ("outcome", "recovered"),
    ];
    eventually(|| samples("tellus_recovery_duration_seconds", &recovered) == 1).await;
    store.seed_event(&Tally::<AppendConflicting>::id()).await;
    system.root().tell(Command::Stop);
    system.terminated().await.expect("the system terminates");

    for (actor_type, failures, conflicts) in [
        (type_name::<Tally<AppendFailing>>(), 1, 0),
        (type_name::<Tally<AppendTimingOut>>(), 1, 0),
        (type_name::<Tally<AppendConflicting>>(), 0, 1),
    ] {
        let labels = [("actor_type", actor_type), ("operation", "append")];
        assert_eq!(
            counter("tellus_store_failures_total", &labels),
            failures,
            "{actor_type}"
        );
        let labels = [("actor_type", actor_type)];
        assert_eq!(
            counter("tellus_append_conflicts_total", &labels),
            conflicts,
            "{actor_type}"
        );
        let labels = [
            ("actor_type", actor_type),
            ("phase", "settlement"),
            ("kind", "error"),
        ];
        assert_eq!(
            counter("tellus_actor_failures_total", &labels),
            1,
            "{actor_type}"
        );
    }
}

/// A failed snapshot load fails the recovery attempt, and so does a panicking `persistence_id`,
/// which runs before the load.
#[tokio::test]
async fn failed_recoveries_are_recorded_with_their_kind() {
    probe::install();

    let store = TestStore::default();
    store.failing_loads.store(1, SeqCst);
    let system = ActorSystem::event_sourced(Tally::<LoadFailing>::new(), store.persistence());
    system.terminated().await.expect("the system terminates");

    let store = TestStore::default();
    let actor = Tally::<IdPanicking> {
        id_panics: true,
        ..Tally::new()
    };
    let system = ActorSystem::event_sourced(actor, store.persistence());
    system.terminated().await.expect("the system terminates");

    for (actor_type, kind) in [
        (type_name::<Tally<LoadFailing>>(), "error"),
        (type_name::<Tally<IdPanicking>>(), "panic"),
    ] {
        let labels = [("actor_type", actor_type), ("outcome", "failed")];
        assert_eq!(
            samples("tellus_recovery_duration_seconds", &labels),
            1,
            "{actor_type}"
        );
        let labels = [
            ("actor_type", actor_type),
            ("phase", "recovery"),
            ("kind", kind),
        ];
        assert_eq!(
            counter("tellus_actor_failures_total", &labels),
            1,
            "{actor_type}"
        );
    }
    let labels = [
        ("actor_type", type_name::<Tally<LoadFailing>>()),
        ("operation", "snapshot_load"),
    ];
    assert_eq!(counter("tellus_store_failures_total", &labels), 1);
}

/// A failing `recovered` fails the recovery attempt: one failed sample and one recovery failure.
#[tokio::test]
async fn a_failing_recovered_fails_the_recovery() {
    let actor_type = type_name::<Tally<RecoveredFailing>>();
    probe::install();

    let actor = Tally::<RecoveredFailing> {
        recovered_fails: true,
        ..Tally::new()
    };
    let system = ActorSystem::event_sourced(actor, TestStore::default().persistence());
    system.terminated().await.expect("the system terminates");

    for (outcome, recorded) in [("failed", 1), ("recovered", 0)] {
        let labels = [("actor_type", actor_type), ("outcome", outcome)];
        assert_eq!(
            samples("tellus_recovery_duration_seconds", &labels),
            recorded,
            "{outcome}"
        );
    }
    let labels = [
        ("actor_type", actor_type),
        ("phase", "recovery"),
        ("kind", "error"),
    ];
    assert_eq!(counter("tellus_actor_failures_total", &labels), 1);
}

/// A snapshot which cannot be decoded is discarded and the recovery replays in full: one attempt,
/// recovered.
#[tokio::test]
async fn a_discarded_snapshot_followed_by_a_full_replay_is_one_recovery() {
    let actor_type = type_name::<Tally<SnapshotDiscarded>>();
    probe::install();

    let store = TestStore::default();
    store
        .seed_undecodable_snapshot(&Tally::<SnapshotDiscarded>::id())
        .await;
    let system = ActorSystem::event_sourced(Tally::<SnapshotDiscarded>::new(), store.persistence());
    system.root().tell(Command::Stop);
    system.terminated().await.expect("the system terminates");

    let labels = [("actor_type", actor_type), ("outcome", "recovered")];
    assert_eq!(samples("tellus_recovery_duration_seconds", &labels), 1);
    let labels = [("actor_type", actor_type), ("outcome", "failed")];
    assert_eq!(samples("tellus_recovery_duration_seconds", &labels), 0);
}

/// A stop which wins over a recovery in progress records no recovery sample.
#[tokio::test]
async fn a_recovery_interrupted_by_a_stop_records_no_sample() {
    let actor_type = type_name::<Tally<RecoveryStopped>>();
    probe::install();

    let store = TestStore::default();
    store.hanging_reads.store(1, SeqCst);
    let system = ActorSystem::event_sourced(Tally::<RecoveryStopped>::new(), store.persistence());
    let labels = [("actor_type", actor_type), ("operation", "snapshot_load")];
    eventually(|| samples("tellus_store_operation_duration_seconds", &labels) == 1).await;
    system.stop();
    system.terminated().await.expect("the system terminates");

    for outcome in ["recovered", "failed"] {
        let labels = [("actor_type", actor_type), ("outcome", outcome)];
        assert_eq!(
            samples("tellus_recovery_duration_seconds", &labels),
            0,
            "{outcome}"
        );
    }
}

/// A failing `handle` keeps its error or panic kind.
#[tokio::test]
async fn handle_failures_are_counted_by_kind() {
    let actor_type = type_name::<Tally<HandleFailing>>();
    probe::install();

    let config = ActorConfig::default().with_supervision_strategy(restart());
    let store = TestStore::default();
    let system = ActorSystem::event_sourced_with_config(
        Tally::<HandleFailing>::new(),
        store.persistence(),
        config,
    );
    system.root().tell(Command::Fail(Fault::Error));
    system.root().tell(Command::Fail(Fault::Panic));
    system.root().tell(Command::Stop);
    system.terminated().await.expect("the system terminates");

    for kind in ["error", "panic"] {
        let labels = [
            ("actor_type", actor_type),
            ("phase", "handle"),
            ("kind", kind),
        ];
        assert_eq!(counter("tellus_actor_failures_total", &labels), 1, "{kind}");
    }
    let labels = [("actor_type", actor_type), ("outcome", "recovered")];
    assert_eq!(samples("tellus_recovery_duration_seconds", &labels), 3);
}

struct Gauged;

struct ShutDown;

struct Uncounted;

struct InitFailing;

struct ReceiveFailing;

struct Recorded;

struct AppendFailing;

struct AppendTimingOut;

struct AppendConflicting;

struct LoadFailing;

struct IdPanicking;

struct SnapshotDiscarded;

struct RecoveryStopped;

struct HandleFailing;

struct GaugedEventSourced;

struct Restarting;

struct RecoveredFailing;

struct Unsnapshotted;

/// Stops on its first message.
struct Stopping<T>(PhantomData<fn() -> T>);

impl<T> Stopping<T> {
    fn new() -> Self {
        Self(PhantomData)
    }
}

impl<T> Actor for Stopping<T>
where
    T: 'static,
{
    type Message = ();
    type State = ();
    type Error = Injected;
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

/// Stops on its first message and reads its own `tellus_actors` gauge in its destructor.
struct ReadsGaugeOnDrop;

impl Actor for ReadsGaugeOnDrop {
    type Message = ();
    type State = ();
    type Error = Injected;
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

impl Drop for ReadsGaugeOnDrop {
    fn drop(&mut self) {
        let labels = [("actor_type", type_name::<Self>())];
        *GAUGE_IN_DROP.lock().expect("not poisoned") = Some(gauge("tellus_actors", &labels));
    }
}

#[derive(Debug, Clone, Copy)]
enum Fault {
    Error,
    Panic,
}

impl Fault {
    fn fail<T>(self) -> Result<T, Injected> {
        match self {
            Self::Error => Err(Injected),
            Self::Panic => panic!("injected panic"),
        }
    }
}

enum Command {
    Fail(Fault),
    Stop,
}

/// Fails in `init` with the given fault, else on [Command::Fail].
struct Flaky<T> {
    init_fault: Option<Fault>,
    _tag: PhantomData<fn() -> T>,
}

impl<T> Flaky<T> {
    fn new(init_fault: Option<Fault>) -> Self {
        Self {
            init_fault,
            _tag: PhantomData,
        }
    }
}

impl<T> Actor for Flaky<T>
where
    T: 'static,
{
    type Message = Command;
    type State = ();
    type Error = Injected;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, _: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        self.init_fault.map_or(Ok(()), Fault::fail)
    }

    fn receive(
        &self,
        _: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        _: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        match incoming {
            Incoming::Message(Command::Fail(fault)) => fault.fail(),
            Incoming::Message(Command::Stop) | Incoming::Terminated(_) => Ok(Control::Stop),
        }
    }
}

enum Letter {
    Overflow,
    Extra,
}

/// Fills its own mailbox of capacity one from `receive` and stops: the second message finds the
/// mailbox full, and one sent after the stop finds the actor terminated.
struct Overflowing;

impl Actor for Overflowing {
    type Message = Letter;
    type State = ();
    type Error = Injected;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, _: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        Ok(())
    }

    fn receive(
        &self,
        context: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        _: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        if let Incoming::Message(Letter::Overflow) = incoming {
            context.self_ref().tell(Letter::Extra);
            context.self_ref().tell(Letter::Extra);
            let self_ref = context.self_ref().clone();
            tokio::spawn(async move {
                sleep(Duration::from_millis(50)).await;
                self_ref.tell(Letter::Extra);
            });
        }
        Ok(Control::Stop)
    }
}

#[derive(Serialize, Deserialize)]
struct Increased;

impl Versioned for Increased {
    const MANIFEST: &'static str = "increased";
    const VERSION: SchemaVersion = SchemaVersion::new(1);
}

#[derive(Serialize, Deserialize)]
struct Count(u64);

impl Versioned for Count {
    const MANIFEST: &'static str = "count";
    const VERSION: SchemaVersion = SchemaVersion::new(1);
}

/// Persists one event per [Command::Stop], then stops, offering a snapshot of every count; fails
/// on [Command::Fail], in `persistence_id` if `id_panics` and in `recovered` if `recovered_fails`.
struct Tally<T> {
    id_panics: bool,
    recovered_fails: bool,
    _tag: PhantomData<fn() -> T>,
}

impl<T> Tally<T> {
    fn new() -> Self {
        Self {
            id_panics: false,
            recovered_fails: false,
            _tag: PhantomData,
        }
    }

    fn id() -> PersistenceId {
        let entity = type_name::<T>().rsplit("::").next().expect("a type name");
        PersistenceId::new("counter", entity).expect("the segments are valid")
    }
}

impl<T> EventSourced for Tally<T>
where
    T: 'static,
{
    type Command = Command;
    type Event = Increased;
    type State = u64;
    type Snapshot = Count;
    type Error = Injected;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn persistence_id(&self) -> PersistenceId {
        assert!(!self.id_panics, "persistence_id panics on purpose");
        Self::id()
    }

    fn init(&self) -> Result<Self::State, Self::Error> {
        Ok(0)
    }

    fn init_from_snapshot(&self, Count(count): Self::Snapshot) -> Result<Self::State, Self::Error> {
        Ok(count)
    }

    fn recovered(
        &self,
        _: &ActorContext<Self::Command>,
        count: Self::State,
    ) -> Result<Self::State, Self::Error> {
        if self.recovered_fails {
            Err(Injected)
        } else {
            Ok(count)
        }
    }

    fn handle(
        &self,
        _: &ActorContext<Self::Command>,
        incoming: Incoming<Self::Command>,
        _: &Self::State,
    ) -> Result<Effect<Self>, Self::Error> {
        match incoming {
            Incoming::Message(Command::Fail(fault)) => fault.fail(),
            Incoming::Message(Command::Stop) => Ok(Effect::persist(Increased).and_stop()),
            Incoming::Terminated(_) => Ok(Effect::none()),
        }
    }

    fn apply(&self, count: Self::State, Increased: Self::Event) -> Self::State {
        count + 1
    }

    fn snapshot(&self, count: &Self::State) -> Result<Option<Self::Snapshot>, Self::Error> {
        Ok(Some(Count(*count)))
    }
}

#[derive(Debug)]
struct Injected;

impl Display for Injected {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str("injected failure")
    }
}

impl Error for Injected {}

/// An [InMemoryStore] which fails, hangs or panics on demand, each fault counted down per call.
#[derive(Debug, Clone, Default)]
struct TestStore {
    inner: InMemoryStore,
    failing_appends: Arc<AtomicU32>,
    hanging_appends: Arc<AtomicU32>,
    hanging_reads: Arc<AtomicU32>,
    failing_loads: Arc<AtomicU32>,
}

impl TestStore {
    fn persistence(&self) -> Persistence<Self, Self> {
        Persistence::new(self.clone()).with_snapshot_store(self.clone())
    }

    /// Appends an event behind the actor's back, so its next append conflicts.
    async fn seed_event(&self, id: &PersistenceId) {
        let events = self
            .inner
            .read(id, SeqNo::ZERO, 1_000.try_into().expect("not zero"))
            .await
            .expect("the in-memory store reads");
        let next_seq_no = SeqNo::ZERO.advanced_by(events.len()).expect("no overflow");
        let event = EncodedEvent {
            manifest: Cow::Borrowed(Increased::MANIFEST),
            schema_version: Increased::VERSION,
            payload: vec![],
        };
        self.inner
            .append(id, next_seq_no, vec![event])
            .await
            .expect("the in-memory store appends");
    }

    async fn seed_undecodable_snapshot(&self, id: &PersistenceId) {
        let snapshot = EncodedSnapshot {
            manifest: Cow::Borrowed(Count::MANIFEST),
            schema_version: Count::VERSION,
            payload: vec![0xff, 0xff, 0xff],
        };
        self.inner
            .save(id, SeqNo::ZERO, snapshot)
            .await
            .expect("the in-memory store saves");
    }
}

impl EventStore for TestStore {
    type Error = Injected;

    async fn append(
        &self,
        id: &PersistenceId,
        next_seq_no: SeqNo,
        events: Vec<EncodedEvent>,
    ) -> Result<(), AppendError<Self::Error>> {
        if take(&self.hanging_appends) {
            pending::<()>().await;
        }
        if take(&self.failing_appends) {
            return Err(AppendError::Store(Injected));
        }
        self.inner
            .append(id, next_seq_no, events)
            .await
            .map_err(|error| match error {
                AppendError::Conflict => AppendError::Conflict,
                AppendError::Store(error) => {
                    panic!("the in-memory store failed an append: {error}")
                }
            })
    }

    async fn read(
        &self,
        id: &PersistenceId,
        from_seq_no: SeqNo,
        limit: NonZeroUsize,
    ) -> Result<Vec<StoredEvent>, Self::Error> {
        if take(&self.hanging_reads) {
            pending::<()>().await;
        }
        self.inner
            .read(id, from_seq_no, limit)
            .await
            .map_err(|error| panic!("the in-memory store failed a read: {error}"))
    }
}

impl SnapshotStore for TestStore {
    type Error = Injected;

    async fn save(
        &self,
        id: &PersistenceId,
        next_seq_no: SeqNo,
        snapshot: EncodedSnapshot,
    ) -> Result<(), Self::Error> {
        self.inner
            .save(id, next_seq_no, snapshot)
            .await
            .map_err(|error| match error {})
    }

    async fn load(&self, id: &PersistenceId) -> Result<Option<StoredSnapshot>, Self::Error> {
        if take(&self.failing_loads) {
            return Err(Injected);
        }
        self.inner.load(id).await.map_err(|error| match error {})
    }
}

fn take(faults: &AtomicU32) -> bool {
    faults
        .try_update(SeqCst, SeqCst, |faults| faults.checked_sub(1))
        .is_ok()
}

fn restart() -> SupervisionStrategy {
    let backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(1))
        .expect("the backoff is valid");
    SupervisionStrategy::Restart(
        RestartPolicy::new(NonZeroU32::new(10).expect("ten is not zero")).with_backoff(backoff),
    )
}

async fn eventually<F>(condition: F)
where
    F: Fn() -> bool,
{
    let deadline = Instant::now() + POLL_TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "the condition never held");
        sleep(POLL).await;
    }
}
