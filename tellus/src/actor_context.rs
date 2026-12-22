#[cfg(feature = "cluster")]
use crate::cluster;
#[cfg(feature = "metrics")]
use crate::metric::Failure;
use crate::{
    Actor, ActorConfig, ActorId, ActorRef, Control, Incoming, MailboxCapacity, SupervisionStrategy,
    actor_ref::{SelfRef, Sink},
    mailbox::{Envelope, Mailbox},
    metric::{self, LiveActor, Phase},
    stash::{self, StashMode, Stashed, Unstashed},
    timers::{self, Delivery, TIMER_FAILED_TO_DROP, Timed, TimerMode, Untimed},
    traces::Trace,
    watch::{Closed, WatcherRegistry},
};
use derive_more::Debug;
use error_ext::StdErrorExt;
use std::{
    any::Any,
    cell::RefCell,
    collections::HashMap,
    error::Error,
    fmt::{self, Display, Formatter},
    future::{Future, poll_fn},
    mem,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::{Pin, pin},
    task::Poll,
    time::Duration,
};
use tokio::{
    select,
    sync::watch,
    task::{self, consume_budget},
    time::{Instant, Sleep, sleep},
};
use tracing::{debug, error, field};

pub(crate) const STATE_FAILED_TO_DROP: &str = "actor state failed to drop";

/// Contextual methods for a given actor, provided to [Actor::init] and [Actor::receive]. `T` is the
/// actor's [TimerMode]: only a [Timed] context has [start_timer](ActorContext::start_timer) and
/// [cancel_timer](ActorContext::cancel_timer). `S` is its [StashMode]: only a [Stashed] context has
/// [stash](ActorContext::stash) and [unstash_all](ActorContext::unstash_all).
#[derive(Debug)]
pub struct ActorContext<M, T = Untimed, S = Unstashed>
where
    T: TimerMode,
    S: StashMode,
{
    self_ref: SelfRef<M>,

    #[debug(skip)]
    stop_children_tx: watch::Sender<()>,

    #[debug(skip)]
    stop_children_rx: watch::Receiver<()>,

    #[debug(skip)]
    watched: RefCell<HashMap<ActorId, Watched>>,

    #[debug(skip)]
    stash: S::Table<M>,

    #[debug(skip)]
    timers: T::Table<(M, Trace)>,
}

impl<M, T, S> ActorContext<M, T, S>
where
    T: TimerMode,
    S: StashMode,
{
    /// The reference for the actor itself.
    pub fn self_ref(&self) -> &ActorRef<M> {
        self.self_ref.actor_ref()
    }

    /// Spawn a child actor with the given [Actor], using the default [ActorConfig].
    ///
    /// # Panics
    /// Panics if called outside of a Tokio runtime.
    #[track_caller]
    pub fn spawn<A>(&self, actor: A) -> ActorRef<A::Message>
    where
        A: Actor + Send + 'static,
        A::Message: Send + 'static,
        A::State: Send + 'static,
    {
        self.spawn_with_config(actor, ActorConfig::default())
    }

    /// Spawn a child actor with the given [Actor] and [ActorConfig].
    ///
    /// # Panics
    /// Panics if called outside of a Tokio runtime.
    #[track_caller]
    pub fn spawn_with_config<A>(&self, actor: A, config: ActorConfig) -> ActorRef<A::Message>
    where
        A: Actor + Send + 'static,
        A::Message: Send + 'static,
        A::State: Send + 'static,
    {
        spawn(self.stop_children_rx.clone(), actor, config)
    }

    /// Run the given future on a new Tokio task and deliver its output to this actor as an
    /// ordinary message, converted by the given function, typically an enum variant constructor.
    /// This is how an actor uses async code without awaiting: it keeps handling messages while
    /// the future runs, and the output arrives via [Actor::receive] like any other message.
    ///
    /// The message is enqueued even if this actor's bounded mailbox is full. This actor started the
    /// future itself, so such messages are bounded by the futures it has in flight. The message
    /// still counts against the capacity, so ordinary senders are refused until the mailbox has
    /// drained back under it. It is dropped and logged as a dead letter if this actor has
    /// terminated. The future is not canceled when this actor stops or restarts; after a restart,
    /// its message is received by the new state. A panic in the future or in the conversion is
    /// logged at error level, and no message is delivered. With the `traces` feature, the future
    /// runs in a span named `piped`, a child of the current span.
    ///
    /// # Panics
    /// Panics if called outside of a Tokio runtime.
    #[track_caller]
    pub fn pipe_to_self<F, G>(&self, future: F, into_message: G)
    where
        F: Future + Send + 'static,
        G: FnOnce(F::Output) -> M + Send + 'static,
        M: Send + 'static,
    {
        let actor_ref = self.self_ref().clone();
        let trace = Trace::current();
        #[cfg(feature = "traces")]
        let span = crate::traces::piped_span(actor_ref.actor_id(), &trace);

        let task = async move {
            let actor_id = actor_ref.actor_id();
            let piped = async move { into_message(future.await) };
            if let Some(message) =
                catch_panic_and_log_async(actor_id, "piped future failed", piped).await
            {
                actor_ref.tell_forced(message, trace);
            }
        };
        #[cfg(feature = "traces")]
        let task = tracing::Instrument::instrument(task, span);
        task::spawn(task);
    }

    /// Watch another actor, i.e. receive an [Incoming::Terminated] signal once that actor has
    /// terminated. If it has already terminated, the signal is enqueued at once, behind the items
    /// already queued for this actor. Watching an already watched actor again has no effect: the
    /// signal is delivered once.
    ///
    /// The signal is ordered behind all messages the other actor has delivered to this actor.
    /// Receiving it hence proves that this actor has seen every message from the other one it will
    /// ever see: each arrived before the signal or was dropped as a dead letter.
    ///
    /// With the `cluster` feature the other actor may live on another node. The ordering guarantee
    /// is kept there, too. Yet only a signal coming from that node proves that the other actor has
    /// terminated. A signal synthesized here, after that node was declared dead, does not: the
    /// other actor may still be alive. See docs/cluster.md for the exact contract.
    pub fn watch<N>(&self, other: &ActorRef<N>) {
        match other.sink() {
            Sink::Local(mailbox_handle) => {
                let registry = mailbox_handle.watcher_registry().clone();
                let registration = registry.add(self.self_ref.make_watcher());
                self.watched
                    .borrow_mut()
                    .insert(other.actor_id(), Watched::Local(registry));

                if registration == Err(Closed::Terminated) {
                    self.self_ref.send_terminated(other.actor_id());
                }
            }

            #[cfg(feature = "cluster")]
            Sink::Remote(remote_sink) => {
                let node = remote_sink.node();
                self.watched
                    .borrow_mut()
                    .insert(other.actor_id(), Watched::Remote(node));
                cluster::watch_remote(node, other.actor_id(), self.self_ref.make_watcher());
            }
        }
    }

    /// Stop watching another actor: no terminated signal for it will be received anymore, even if
    /// it has already terminated and the signal is already enqueued or stashed. A signal this actor
    /// stashes after the call is the exception: it is received after unstashing.
    pub fn unwatch<N>(&self, other: &ActorRef<N>) {
        if let Some(watched) = self.watched.borrow_mut().remove(&other.actor_id()) {
            unwatch(self.self_ref().actor_id(), other.actor_id(), watched);
        }
        S::drop_signals_of(stash::Token(()), &self.stash, other.actor_id());
    }

    /// The number of incoming items queued for this actor, messages and terminated signals alike,
    /// which it has not received yet. For the actor itself the value is a lower bound: only the
    /// actor removes items and senders can only add to them, so at least this many are waiting.
    /// The run loop drops the terminated signals of unwatched actors before [Actor::receive] sees
    /// them, so the count can exceed what `receive` will get by that many. Due timers are not
    /// items, so they are not counted.
    ///
    /// This is for an actor's own behavior, e.g. flushing a batch once its mailbox has run empty
    /// or shedding load above a threshold, as part of its protocol. It is no substitute for flow
    /// control, since senders do not see it; for that, see [MailboxCapacity::Bounded].
    ///
    /// [MailboxCapacity::Bounded]: crate::MailboxCapacity::Bounded
    pub fn queued(&self) -> usize {
        self.self_ref().queued()
    }

    #[cfg(feature = "persistence")]
    pub(crate) fn stop_children_rx(&self) -> watch::Receiver<()> {
        self.stop_children_rx.clone()
    }

    pub(crate) fn with_mailbox_capacity(
        self_ref: SelfRef<M>,
        mailbox_capacity: MailboxCapacity,
    ) -> Self {
        Self::with_table(self_ref, S::make_table(stash::Token(()), mailbox_capacity))
    }

    pub(crate) fn take_watched_for(&mut self, other_id: ActorId) -> bool {
        self.watched.get_mut().remove(&other_id).is_some()
    }

    pub(crate) fn note_trace(&mut self, trace: Trace) {
        S::note_trace(stash::Token(()), &mut self.stash, trace);
    }

    pub(crate) fn settle_stash(&mut self) {
        S::settle(stash::Token(()), &mut self.stash);
    }

    pub(crate) fn settle_stash_at_start(&mut self) {
        S::settle_at_start(stash::Token(()), &mut self.stash);
    }

    fn with_table(self_ref: SelfRef<M>, stash: S::Table<M>) -> Self {
        let (stop_children_tx, stop_children_rx) = watch::channel(());

        Self {
            self_ref,
            stop_children_tx,
            stop_children_rx,
            watched: RefCell::new(HashMap::new()),
            stash,
            timers: Default::default(),
        }
    }

    async fn stop_children(&mut self) {
        let (next_stop_children_tx, next_stop_children_rx) = watch::channel(());

        let stop_children_tx = mem::replace(&mut self.stop_children_tx, next_stop_children_tx);
        let _ = stop_children_tx.send(());

        // The assignment also drops the old `stop_children_rx` without which `closed` never
        // resolves.
        self.stop_children_rx = next_stop_children_rx;
        stop_children_tx.closed().await;
    }

    fn take_watched(&mut self) -> HashMap<ActorId, Watched> {
        mem::take(self.watched.get_mut())
    }
}

impl<M, T> ActorContext<M, T, Unstashed>
where
    T: TimerMode,
{
    pub(crate) fn new(self_ref: SelfRef<M>) -> Self {
        Self::with_table(self_ref, ())
    }
}

impl<M, T> ActorContext<M, T, Stashed>
where
    T: TimerMode,
{
    /// Defer the given incoming until [ActorContext::unstash_all]: it is kept in this actor's
    /// stash, in the order it was stashed, and received again like a queued item once it is
    /// unstashed. Stashing the `Incoming` as [Actor::receive] got it keeps a terminated signal
    /// behind the messages of the stopped actor, so the death watch ordering survives stashing.
    ///
    /// Stashing is a request, like unstashing. It takes effect once the item at hand is settled:
    /// when [Actor::receive] or [Actor::init] has returned successfully, and for an event-sourced
    /// actor when `recovered` has returned or once the events of a command are durable. A failure
    /// before that discards it. An append which fails or exceeds the store timeout discards it too,
    /// even if the store has committed its events. The requests made while handling one item take
    /// effect in the order they were made.
    ///
    /// The stash has the capacity of the mailbox. It counts the unstashed items not received yet
    /// and the requests made so far, so a bounded actor holds at most twice its capacity in mailbox
    /// and stash. A terminated signal skips the capacity and does not count, as in the mailbox. A
    /// stashed item has left the mailbox and frees its capacity, and [ActorContext::queued] does
    /// not count the stash. A restart hands the stash back to the new state, and termination drops
    /// it like the mailbox.
    ///
    /// # Errors
    /// Fails if the stash is full, returning the incoming.
    pub fn stash(&self, incoming: Incoming<M>) -> Result<(), Incoming<M>> {
        let mut stash = self.stash.borrow_mut();
        let trace = stash.trace();
        stash.request_stash(incoming, trace)
    }

    /// Hand every stashed item back to the run loop, which receives them one [Actor::receive] per
    /// item, in the order they were stashed, ahead of a due timer and of the mailbox. Only a stop
    /// by the parent comes first. Like [ActorContext::stash], this is a request which takes effect
    /// once the item at hand is settled, so an item stashed after it stays stashed. Unstashing
    /// nothing has no effect.
    ///
    /// The items handed back form a drain. An `unstash_all` made while receiving one of them is
    /// held until the drain is over. It then takes effect right away if the stash has shrunk since
    /// the drain began, and otherwise once an item from the mailbox has been received. A drain
    /// hence cannot starve the mailbox, and an actor which stashes every item again waits for its
    /// next message instead of draining forever.
    pub fn unstash_all(&self) {
        self.stash.borrow_mut().request_unstash_all();
    }

    pub(crate) fn has_unstashed(&mut self) -> bool {
        self.stash.get_mut().has_unstashed()
    }

    pub(crate) fn take_unstashed(&mut self) -> Option<Envelope<M>> {
        self.stash.get_mut().pop_unstashed()
    }

    #[cfg(feature = "test-util")]
    pub(crate) fn take_stashed(&mut self) -> Vec<Incoming<M>> {
        let stash = self.stash.get_mut();
        stash.settle_at_start();
        stash.take_stashed()
    }
}

impl<M, S> ActorContext<M, Timed, S>
where
    S: StashMode,
{
    /// Start a timer: once the delay has elapsed, the message is delivered to this actor like an
    /// [ActorRef::tell] to itself, behind the items queued for it at that moment. Hence a message
    /// which arrived before the deadline is received before the timer's message. Unlike a told
    /// message, a due timer takes no place in a bounded mailbox and is not counted by
    /// [ActorContext::queued].
    ///
    /// Starting a timer under a key which is in use replaces that timer. A timer which has been
    /// replaced, or canceled via [ActorContext::cancel_timer], is never received, even if it is
    /// due already. A restart of this actor cancels all its timers, and termination drops them.
    ///
    /// A delay the clock cannot represent, e.g. `Duration::MAX`, is capped at about thirty years,
    /// as `tokio::time::sleep` does. The run loop takes a due timer between two items, so a
    /// deadline which passes during a long [Actor::receive] places the timer behind the items
    /// queued once `receive` has returned.
    ///
    /// # Panics
    /// Panics if the Tokio runtime has no time driver; the actor then fails under its supervision
    /// as for any other panic in its own code. `#[tokio::main]` enables the driver.
    pub fn start_timer(&self, key: &'static str, message: M, delay: Duration) {
        let replaced =
            self.timers
                .borrow_mut()
                .start(key, (message, Trace::current()), delay, Instant::now());
        drop_containing_panic(self.self_ref().actor_id(), TIMER_FAILED_TO_DROP, replaced);
    }

    /// Cancel the timer under this key: its message is dropped and never received, even if the
    /// timer is due already. Canceling a key which is unknown, or whose timer has been received
    /// already, has no effect.
    pub fn cancel_timer(&self, key: &'static str) {
        let canceled = self.timers.borrow_mut().cancel(key);
        drop_containing_panic(self.self_ref().actor_id(), TIMER_FAILED_TO_DROP, canceled);
    }

    pub(crate) fn timer_armed(&mut self) -> bool {
        self.timers.get_mut().armed()
    }

    pub(crate) fn timer_deliverable(&mut self) -> bool {
        self.timers.get_mut().deliverable()
    }

    pub(crate) fn timer_sleep(&mut self) -> Option<Pin<&mut Sleep>> {
        self.timers.get_mut().sleep()
    }

    pub(crate) fn fire_due_timers(&mut self) {
        let self_ref = &self.self_ref;
        self.timers
            .get_mut()
            .fire_due_timers(Instant::now, || self_ref.actor_ref().queued());
    }

    pub(crate) fn take_due_timer(&mut self) -> Option<(M, Trace)> {
        match self.timers.get_mut().take_deliverable()? {
            Delivery::Message(timed) => Some(timed),

            Delivery::Stale(id) => {
                debug!(
                    actor_id = %self.self_ref().actor_id(),
                    generation = id.generation(),
                    "dropping stale timer"
                );

                None
            }
        }
    }

    pub(crate) fn note_timer_item(&mut self) {
        S::note_timer_item(stash::Token(()), &mut self.stash);
    }

    pub(crate) fn count_received(&mut self) {
        self.timers.get_mut().count_received();
    }

    #[cfg(feature = "test-util")]
    pub(crate) fn pending_timers(&self) -> Vec<(&'static str, Instant)> {
        self.timers.borrow().pending()
    }

    #[cfg(feature = "test-util")]
    pub(crate) fn fire_timer(&self, key: &'static str) -> bool {
        let queued = self.queued();
        self.timers.borrow_mut().fire(key, queued)
    }
}

/// `dyn Any` formats as "Any { .. }", hence the payload has to be downcast.
pub(crate) struct PanicPayload<'a>(pub(crate) &'a (dyn Any + Send));

impl Display for PanicPayload<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let payload = self
            .0
            .downcast_ref::<&'static str>()
            .copied()
            .or_else(|| self.0.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic payload>");

        f.write_str(payload)
    }
}

/// The context of a run loop, which captures the capacity only for a loop with a stash.
macro_rules! new_context {
    (unstashed, $self_ref:expr, $config:expr) => {
        ActorContext::new($self_ref)
    };

    (stashed, $self_ref:expr, $config:expr) => {
        ActorContext::with_mailbox_capacity($self_ref, $config.mailbox_capacity)
    };
}

/// The wait for an unstashed item, expanded into the `next_incoming` macros as their `stashed` arm
/// and to nothing as their `unstashed` arm.
macro_rules! next_unstashed {
    (unstashed, $label:lifetime, $actor_id:expr, $context:expr, $stopped_by_parent:expr) => {};

    (stashed, $label:lifetime, $actor_id:expr, $context:expr, $stopped_by_parent:expr) => {
        if $context.has_unstashed() {
            tokio::select! {
                biased;

                _ = &mut $stopped_by_parent => {
                    tracing::debug!(
                        actor_id = %$actor_id,
                        "stopping, because parent stopped this actor"
                    );
                    break $label None;
                }

                // Before a due timer and the mailbox: an unstashed item was received before both.
                _ = std::future::ready(()) => {
                    break $label $context.take_unstashed();
                }
            }
        }
    };
}

macro_rules! next_incoming {
    ($stash:ident, $actor_id:expr, $mailbox:expr, $context:expr, $stopped_by_parent:expr) => {
        'next_incoming: loop {
            // The mailbox's receive future does not consume Tokio's cooperative budget!
            consume_budget().await;

            crate::actor_context::next_unstashed!(
                $stash,
                'next_incoming,
                $actor_id,
                $context,
                $stopped_by_parent
            );

            let envelope = tokio::select! {
                biased;

                _ = &mut $stopped_by_parent => {
                    tracing::debug!(
                        actor_id = %$actor_id,
                        "stopping, because parent stopped this actor"
                    );
                    break 'next_incoming None;
                }

                envelope = $mailbox.recv() => {
                    envelope.expect("self_ref keeps a mailbox handle alive")
                }
            };

            if let crate::Incoming::Terminated(other) = &envelope.incoming
                && !$context.take_watched_for(*other)
            {
                tracing::debug!(
                    actor_id = %$actor_id,
                    other_id = %*other,
                    "dropping terminated signal for an unwatched actor"
                );
                continue 'next_incoming;
            }

            break 'next_incoming Some(envelope);
        }
    };
}

macro_rules! next_incoming_timed {
    ($stash:ident, $actor_id:expr, $mailbox:expr, $context:expr, $stopped_by_parent:expr) => {
        'next_incoming: loop {
            // The mailbox's receive future does not consume Tokio's cooperative budget!
            consume_budget().await;

            crate::actor_context::next_unstashed!(
                $stash,
                'next_incoming,
                $actor_id,
                $context,
                $stopped_by_parent
            );

            let armed = $context.timer_armed();
            let deliverable = $context.timer_deliverable();

            let envelope = tokio::select! {
                biased;

                _ = &mut $stopped_by_parent => {
                    tracing::debug!(
                        actor_id = %$actor_id,
                        "stopping, because parent stopped this actor"
                    );
                    break 'next_incoming None;
                }

                // Before the mailbox, else a mailbox which never runs empty starves a due timer.
                _ = async {
                    $context
                        .timer_sleep()
                        .expect("an armed timer has its sleep")
                        .await
                }, if armed => {
                    $context.fire_due_timers();
                    continue 'next_incoming;
                }

                // Before the mailbox, else a timer would land behind items queued after it.
                _ = std::future::ready(()), if deliverable => {
                    match $context.take_due_timer() {
                        Some((message, trace)) => {
                            $context.note_timer_item();
                            break 'next_incoming Some(crate::mailbox::Envelope::message(message, trace));
                        }

                        None => continue 'next_incoming,
                    }
                }

                envelope = $mailbox.recv() => {
                    $context.count_received();
                    envelope.expect("self_ref keeps a mailbox handle alive")
                }
            };

            if let crate::Incoming::Terminated(other) = &envelope.incoming
                && !$context.take_watched_for(*other)
            {
                tracing::debug!(
                    actor_id = %$actor_id,
                    other_id = %*other,
                    "dropping terminated signal for an unwatched actor"
                );
                continue 'next_incoming;
            }

            break 'next_incoming Some(envelope);
        }
    };
}

#[cfg(feature = "persistence")]
pub(crate) use new_context;
#[cfg(feature = "persistence")]
pub(crate) use next_incoming;
#[cfg(feature = "persistence")]
pub(crate) use next_incoming_timed;
pub(crate) use next_unstashed;

/// The task future of a run loop, expanded once per [TimerMode] and [StashMode].
macro_rules! run_actor {
    (
        $next_incoming:ident,
        $stash:ident,
        $stopped_by_parent_rx:ident,
        $actor:ident,
        $config:ident
    ) => {{
        let actor_id = ActorId::new();
        let (self_ref, mut mailbox) = SelfRef::new(actor_id, $config.mailbox_capacity);
        let actor_ref = self_ref.actor_ref().clone();

        task::spawn(async move {
            let mut context = new_context!($stash, self_ref, $config);
            let live_actor = LiveActor::new(&$actor);

            let mut rx = $stopped_by_parent_rx.clone();
            let mut stopped_by_parent = pin!(rx.changed());

            let mut restarts = 0;

            'run: loop {
                if $stopped_by_parent_rx.has_changed().unwrap_or(true) {
                    debug!(actor_id = %actor_id, "stopping, because parent stopped this actor");
                    break;
                }

                let state = catch_and_log(actor_id, "actor failed to initialize", || {
                    $actor.init(&context)
                });
                let state = metric::caught_value(&$actor, Phase::Init, state);
                let mut up_since = None;

                if let Some(mut state) = state {
                    context.settle_stash_at_start();
                    up_since = Some(Instant::now());

                    loop {
                        let envelope =
                            $next_incoming!($stash, actor_id, mailbox, context, stopped_by_parent);
                        let Some(Envelope { incoming, trace }) = envelope else {
                            drop_containing_panic(actor_id, STATE_FAILED_TO_DROP, state);
                            break 'run;
                        };
                        #[cfg(feature = "traces")]
                        let _span = crate::traces::receive_span(
                            actor_id,
                            &$actor,
                            &trace,
                            $config.trace_relation,
                        )
                        .entered();
                        context.note_trace(trace);

                        match receive_incoming(actor_id, &$actor, &context, incoming, state) {
                            Some(Control::Continue(next_state)) => {
                                context.settle_stash();
                                state = next_state;
                            }

                            Some(Control::Stop) => {
                                debug!(actor_id = %actor_id, "stopping as decided by actor");
                                break 'run;
                            }

                            None => break,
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
pub(crate) fn spawn<A>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    config: ActorConfig,
) -> ActorRef<A::Message>
where
    A: Actor + Send + 'static,
    A::Message: Send + 'static,
    A::State: Send + 'static,
{
    <A::Timers as timers::Sealed>::spawn(timers::Token(()), stopped_by_parent_rx, actor, config)
}

#[track_caller]
pub(crate) fn spawn_untimed<A>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    config: ActorConfig,
) -> ActorRef<A::Message>
where
    A: Actor<Timers = Untimed> + Send + 'static,
    A::Message: Send + 'static,
    A::State: Send + 'static,
{
    <A::Stash as stash::Sealed>::spawn_untimed(
        stash::Token(()),
        stopped_by_parent_rx,
        actor,
        config,
    )
}

#[track_caller]
pub(crate) fn spawn_timed<A>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    config: ActorConfig,
) -> ActorRef<A::Message>
where
    A: Actor<Timers = Timed> + Send + 'static,
    A::Message: Send + 'static,
    A::State: Send + 'static,
{
    <A::Stash as stash::Sealed>::spawn_timed(stash::Token(()), stopped_by_parent_rx, actor, config)
}

#[track_caller]
pub(crate) fn spawn_untimed_unstashed<A>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    config: ActorConfig,
) -> ActorRef<A::Message>
where
    A: Actor<Timers = Untimed, Stash = Unstashed> + Send + 'static,
    A::Message: Send + 'static,
    A::State: Send + 'static,
{
    run_actor!(
        next_incoming,
        unstashed,
        stopped_by_parent_rx,
        actor,
        config
    )
}

#[track_caller]
pub(crate) fn spawn_untimed_stashed<A>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    config: ActorConfig,
) -> ActorRef<A::Message>
where
    A: Actor<Timers = Untimed, Stash = Stashed> + Send + 'static,
    A::Message: Send + 'static,
    A::State: Send + 'static,
{
    run_actor!(next_incoming, stashed, stopped_by_parent_rx, actor, config)
}

#[track_caller]
pub(crate) fn spawn_timed_unstashed<A>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    config: ActorConfig,
) -> ActorRef<A::Message>
where
    A: Actor<Timers = Timed, Stash = Unstashed> + Send + 'static,
    A::Message: Send + 'static,
    A::State: Send + 'static,
{
    run_actor!(
        next_incoming_timed,
        unstashed,
        stopped_by_parent_rx,
        actor,
        config
    )
}

#[track_caller]
pub(crate) fn spawn_timed_stashed<A>(
    stopped_by_parent_rx: watch::Receiver<()>,
    actor: A,
    config: ActorConfig,
) -> ActorRef<A::Message>
where
    A: Actor<Timers = Timed, Stash = Stashed> + Send + 'static,
    A::Message: Send + 'static,
    A::State: Send + 'static,
{
    run_actor!(
        next_incoming_timed,
        stashed,
        stopped_by_parent_rx,
        actor,
        config
    )
}

/// Separate unwind boundaries: dropping while unwinding a formatting panic would abort.
pub(crate) fn dispose_error<E, L>(actor_id: ActorId, error: E, log: L)
where
    L: FnOnce(&E),
{
    catch_panic_and_log(actor_id, "error failed to display", || log(&error));
    drop_containing_panic(actor_id, "error failed to drop", error);
}

pub(crate) fn catch_panic_and_log<T, F>(actor_id: ActorId, failure: &str, f: F) -> Option<T>
where
    F: FnOnce() -> T,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => Some(value),

        Err(panic) => {
            error!(%actor_id, panic = %PanicPayload(panic.as_ref()), "{failure}");
            drop_panic_payload(Some(actor_id), panic);
            None
        }
    }
}

/// Only polls are caught: `fut` must be a local async fn or async block, whose construction cannot
/// run the code it guards.
pub(crate) async fn catch_unwind_async<T, Fut>(fut: Fut) -> Result<T, Box<dyn Any + Send>>
where
    Fut: Future<Output = T>,
{
    let mut fut = pin!(fut);

    poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| fut.as_mut().poll(cx))) {
            Ok(poll) => poll.map(Ok),
            Err(panic) => Poll::Ready(Err(panic)),
        },
    )
    .await
}

/// A panic escaping the destructor must not unwind the task.
pub(crate) fn drop_containing_panic<T>(actor_id: ActorId, failure: &str, value: T) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(|| drop(value))) {
        error!(%actor_id, panic = %PanicPayload(panic.as_ref()), "{failure}");
        drop_panic_payload(Some(actor_id), panic);
    }
}

/// A panic escaping the payload's destructor must not unwind the task: its own payload is leaked.
pub(crate) fn drop_panic_payload(actor_id: Option<ActorId>, panic: Box<dyn Any + Send>) {
    if let Err(panic) = catch_unwind(AssertUnwindSafe(|| drop(panic))) {
        error!(
            actor_id = actor_id.map(field::display),
            panic = %PanicPayload(panic.as_ref()),
            "panic payload failed to drop"
        );
        mem::forget(panic);
    }
}

pub(crate) async fn should_restart<F, M, T, S>(
    actor_id: ActorId,
    supervision_strategy: SupervisionStrategy,
    up_since: Option<Instant>,
    restarts: &mut u32,
    stopped_by_parent_rx: &watch::Receiver<()>,
    stopped_by_parent: &mut Pin<&mut F>,
    context: &mut ActorContext<M, T, S>,
) -> bool
where
    F: Future,
    T: TimerMode,
    S: StashMode,
{
    let delay = match next_restart(supervision_strategy, up_since, restarts) {
        Restart::After(delay) => delay,

        Restart::LimitExceeded => {
            error!(%actor_id, "stopping, because the restart limit is exceeded");
            return false;
        }

        Restart::NotConfigured => return false,
    };

    if stopped_by_parent_rx.has_changed().unwrap_or(true) {
        debug!(%actor_id, "stopping, because parent stopped this actor");
        return false;
    }
    debug!(%actor_id, restarts = *restarts, ?delay, "restarting");

    T::drop_timer_messages(timers::Token(()), actor_id, &mut context.timers);
    S::hand_back_stash(stash::Token(()), actor_id, &mut context.stash);
    context.stop_children().await;

    let Some(backoff) = catch_panic_and_log(
        actor_id,
        "stopping, because the restart backoff failed",
        || sleep(delay),
    ) else {
        return false;
    };
    match await_backoff(backoff, stopped_by_parent.as_mut()).await {
        Interrupted::No => true,

        Interrupted::StoppedByParent => {
            debug!(%actor_id, "stopping, because parent stopped this actor");
            false
        }
    }
}

/// The caller must have dropped the state. The watchers are signaled last: a terminated signal
/// must prove that the actor's destructors have run.
#[cfg_attr(feature = "hotpath", hotpath::measure)]
pub(crate) async fn terminate<A, M, T, S>(
    actor: A,
    mut context: ActorContext<M, T, S>,
    mailbox: Mailbox<M>,
    live_actor: LiveActor<A>,
) where
    T: TimerMode,
    S: StashMode,
{
    let actor_id = context.self_ref().actor_id();

    let (incoming_rx, watcher_registration) = mailbox.split();
    let drained = incoming_rx.close_and_drain();
    for incoming in drained {
        drop_containing_panic(actor_id, "queued message failed to drop", incoming);
    }
    S::drop_stashed_messages(stash::Token(()), actor_id, &mut context.stash);
    T::drop_timer_messages(timers::Token(()), actor_id, &mut context.timers);

    for (other_id, watched) in context.take_watched() {
        unwatch(actor_id, other_id, watched);
    }

    context.stop_children().await;
    debug!(%actor_id, "all child actors terminated");
    drop(context);

    drop_containing_panic(actor_id, "actor failed to drop", actor);
    drop_containing_panic(actor_id, "actor gauge failed to decrement", live_actor);

    for watcher in watcher_registration.close() {
        if let Err(error) = watcher.handle_terminated(actor_id) {
            debug!(
                %actor_id,
                watcher_id = %watcher.watcher_id(),
                error = error.as_chain(),
                "cannot send terminated signal"
            );
        }
    }

    debug!(%actor_id, "terminated");
}

enum Watched {
    Local(WatcherRegistry),

    #[cfg(feature = "cluster")]
    Remote(cluster::NodeId),
}

#[derive(Debug, PartialEq, Eq)]
enum Restart {
    After(Duration),
    LimitExceeded,
    NotConfigured,
}

#[derive(Debug, PartialEq, Eq)]
enum Interrupted {
    No,
    StoppedByParent,
}

async fn catch_panic_and_log_async<T, Fut>(actor_id: ActorId, failure: &str, fut: Fut) -> Option<T>
where
    Fut: Future<Output = T>,
{
    match catch_unwind_async(fut).await {
        Ok(value) => Some(value),

        Err(panic) => {
            error!(%actor_id, panic = %PanicPayload(panic.as_ref()), "{failure}");
            drop_panic_payload(Some(actor_id), panic);
            None
        }
    }
}

fn unwatch(watcher_id: ActorId, other_id: ActorId, watched: Watched) {
    match (watched, other_id) {
        (Watched::Local(registry), _) => registry.remove(watcher_id),

        #[cfg(feature = "cluster")]
        (Watched::Remote(node), other_id) => cluster::unwatch_remote(node, other_id, watcher_id),
    }
}

#[cfg_attr(feature = "hotpath", hotpath::measure)]
fn receive_incoming<A>(
    actor_id: ActorId,
    actor: &A,
    context: &ActorContext<A::Message, A::Timers, A::Stash>,
    incoming: Incoming<A::Message>,
    state: A::State,
) -> Option<Control<A::State>>
where
    A: Actor,
{
    let caught = catch_and_log(actor_id, "actor failed", || {
        actor.receive(context, incoming, state)
    });
    metric::caught_value(actor, Phase::Receive, caught)
}

#[cfg(not(feature = "metrics"))]
fn catch_and_log<T, E, F>(actor_id: ActorId, failure: &str, f: F) -> Option<T>
where
    E: Error,
    F: FnOnce() -> Result<T, E>,
{
    log_failure(actor_id, failure, catch_panic_and_log(actor_id, failure, f))
}

#[cfg(not(feature = "metrics"))]
fn log_failure<T, E>(actor_id: ActorId, failure: &str, result: Option<Result<T, E>>) -> Option<T>
where
    E: Error,
{
    match result? {
        Ok(value) => Some(value),

        Err(error) => {
            dispose_error(actor_id, error, |error| {
                error!(%actor_id, error = error.as_chain(), "{failure}");
            });
            None
        }
    }
}

#[cfg(feature = "metrics")]
fn catch_and_log<T, E, F>(actor_id: ActorId, failure: &str, f: F) -> Result<T, Failure>
where
    E: Error,
    F: FnOnce() -> Result<T, E>,
{
    let result = catch_panic_and_log(actor_id, failure, f).ok_or(Failure::Panic)?;
    log_failure(actor_id, failure, result)
}

#[cfg(feature = "metrics")]
fn log_failure<T, E>(actor_id: ActorId, failure: &str, result: Result<T, E>) -> Result<T, Failure>
where
    E: Error,
{
    result.map_err(|error| {
        dispose_error(actor_id, error, |error| {
            error!(%actor_id, error = error.as_chain(), "{failure}");
        });
        Failure::Error
    })
}

fn next_restart(
    supervision_strategy: SupervisionStrategy,
    up_since: Option<Instant>,
    restarts: &mut u32,
) -> Restart {
    let SupervisionStrategy::Restart(policy) = supervision_strategy else {
        return Restart::NotConfigured;
    };

    if up_since.is_some_and(|up_since| up_since.elapsed() >= policy.reset_after) {
        *restarts = 0;
    }
    if *restarts >= policy.max_restarts.get() {
        return Restart::LimitExceeded;
    }

    let delay = policy.backoff.duration(*restarts);
    *restarts += 1;

    Restart::After(delay)
}

async fn await_backoff<F>(backoff: Sleep, stopped_by_parent: Pin<&mut F>) -> Interrupted
where
    F: Future,
{
    select! {
        biased;
        _ = stopped_by_parent => Interrupted::StoppedByParent,
        _ = backoff => Interrupted::No,
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        ActorContext, ActorId, Backoff, Incoming, MailboxCapacity, RestartPolicy, Stashed,
        SupervisionStrategy, Untimed,
        actor_context::{
            Interrupted, PanicPayload, Restart, Watched, await_backoff, drop_panic_payload,
            next_restart,
        },
        actor_ref::SelfRef,
        stash::Stash,
    };
    use std::{
        assert_matches,
        cell::RefCell,
        collections::HashMap,
        future,
        num::NonZeroU32,
        panic,
        pin::pin,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering::SeqCst},
        },
        time::Duration,
    };
    use tokio::{
        sync::watch,
        time::{Instant, sleep},
    };

    const MIN: Duration = Duration::from_millis(250);
    const MAX: Duration = Duration::from_secs(1);
    const NO_RESET: Duration = Duration::from_secs(3600);

    /// The untimed mode adds no bytes to the context: its timer table is `()`.
    #[test]
    fn an_untimed_context_has_no_timer_state() {
        assert_eq!(
            size_of::<ActorContext<u32, Untimed>>(),
            size_of::<SelfRef<u32>>()
                + size_of::<watch::Sender<()>>()
                + size_of::<watch::Receiver<()>>()
                + size_of::<RefCell<HashMap<ActorId, Watched>>>()
        );
    }

    /// The unstashed mode adds no bytes to the context: its stash table is `()`, and the stashed
    /// mode adds the stash.
    #[test]
    fn an_unstashed_context_has_no_stash_state() {
        assert_eq!(
            size_of::<ActorContext<u32, Untimed, Stashed>>(),
            (size_of::<ActorContext<u32>>() + size_of::<RefCell<Stash<u32>>>())
                .next_multiple_of(align_of::<ActorContext<u32, Untimed, Stashed>>())
        );
    }

    /// Watching an abandoned actor enqueues no terminated signal, while watching a terminated one
    /// enqueues it at once.
    #[test]
    fn watching_an_abandoned_actor_enqueues_no_signal() {
        let (self_ref, mailbox) = SelfRef::<u32>::new(ActorId::new(), MailboxCapacity::Unbounded);
        let context = ActorContext::<u32, Untimed>::new(self_ref);
        let (abandoned, abandoned_mailbox) =
            SelfRef::<u32>::new(ActorId::new(), MailboxCapacity::Unbounded);
        drop(abandoned_mailbox);
        let (terminated, terminated_mailbox) =
            SelfRef::<u32>::new(ActorId::new(), MailboxCapacity::Unbounded);
        assert!(terminated_mailbox.split().1.close().is_empty());

        context.watch(abandoned.actor_ref());
        context.watch(terminated.actor_ref());

        let (mut incoming_rx, _watcher_registration) = mailbox.split();
        let terminated_id = terminated.actor_ref().actor_id();
        assert_matches!(
            incoming_rx.try_recv().map(|envelope| envelope.incoming),
            Some(Incoming::Terminated(id)) if id == terminated_id,
            "the first signal is not the terminated actor's"
        );
        assert!(
            incoming_rx.try_recv().is_none(),
            "the abandoned actor was signaled"
        );
    }

    /// A context formats as `Debug`, skipping its stash like its other bookkeeping.
    #[test]
    fn a_context_is_debug() {
        let (self_ref, _mailbox) = SelfRef::<u32>::new(ActorId::new(), MailboxCapacity::Unbounded);
        let context = ActorContext::<u32, Untimed>::new(self_ref);
        assert!(format!("{context:?}").starts_with("ActorContext"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_backoff_elapses_uninterrupted() {
        let interrupted =
            await_backoff(sleep(Duration::from_secs(1)), pin!(future::pending::<()>())).await;

        assert_eq!(interrupted, Interrupted::No);
    }

    #[tokio::test(start_paused = true)]
    async fn a_parent_stop_beats_the_backoff() {
        let interrupted =
            await_backoff(sleep(Duration::from_secs(1)), pin!(future::ready(()))).await;

        assert_eq!(interrupted, Interrupted::StoppedByParent);
    }

    /// A panic payload is a `&'static str` for a literal panic and a `String` for a formatted one,
    /// so both must format as the message itself; anything else is named as such rather than
    /// silently swallowed.
    #[test]
    fn panic_payload_displays_both_string_shapes() {
        assert_eq!(PanicPayload(&"boom").to_string(), "boom");
        assert_eq!(PanicPayload(&"boom".to_string()).to_string(), "boom");
        assert_eq!(PanicPayload(&42).to_string(), "<non-string panic payload>");
    }

    /// A payload whose destructor panics is dropped without unwinding, and the payload of that
    /// second panic is leaked rather than dropped, so no third destructor can run.
    #[test]
    fn a_panicking_payload_destructor_leaks_the_second_payload() {
        let dropped = Arc::new(AtomicBool::new(false));

        drop_panic_payload(None, Box::new(PanicsWithSecondPayload(dropped.clone())));

        assert!(
            !dropped.load(SeqCst),
            "the second payload was dropped instead of leaked"
        );
        assert_eq!(
            Arc::strong_count(&dropped),
            2,
            "the second payload was never created"
        );
    }

    /// Under `Stop` a failure is never retried, whatever the restart count.
    #[test]
    fn stop_never_restarts() {
        let mut restarts = 0;

        assert_eq!(
            next_restart(SupervisionStrategy::Stop, None, &mut restarts),
            Restart::NotConfigured
        );
        assert_eq!(restarts, 0);
    }

    /// The n-th counted restart is delayed by the backoff's `min * 2^(n-1)`, capped at its `max`,
    /// and each one increments the restart count by exactly one.
    #[test]
    fn the_delay_doubles_and_increments_the_count() {
        let strategy = restart(NonZeroU32::MAX, Duration::ZERO);
        let mut restarts = 0;

        for expected in [MIN, MIN * 2, MIN * 4, MAX, MAX] {
            assert_eq!(
                next_restart(strategy, None, &mut restarts),
                Restart::After(expected)
            );
        }
        assert_eq!(restarts, 5);
    }

    /// A failure after `max_restarts` counted restarts stops the actor rather than restarting it
    /// again.
    #[test]
    fn exceeding_the_limit_stops() {
        let strategy = restart(NonZeroU32::new(2).expect("2 is not zero"), Duration::ZERO);
        let mut restarts = 0;

        assert_eq!(
            next_restart(strategy, None, &mut restarts),
            Restart::After(MIN)
        );
        assert_eq!(
            next_restart(strategy, None, &mut restarts),
            Restart::After(MIN * 2)
        );
        assert_eq!(
            next_restart(strategy, None, &mut restarts),
            Restart::LimitExceeded
        );
    }

    /// Running for at least `reset_after` resets the restart count, so an actor which keeps
    /// recovering is restarted indefinitely instead of exhausting its limit.
    #[tokio::test]
    async fn running_long_enough_resets_the_count() {
        let strategy = restart(NonZeroU32::MIN, Duration::ZERO);
        let mut restarts = 7;

        assert_eq!(
            next_restart(strategy, Some(Instant::now()), &mut restarts),
            Restart::After(MIN)
        );
        assert_eq!(restarts, 1);
    }

    /// Running for less than `reset_after` keeps the restart count, so an actor which fails again
    /// right after coming up still escalates to a stop instead of restarting forever.
    #[tokio::test]
    async fn running_briefly_keeps_the_count() {
        let strategy = restart(NonZeroU32::MIN, NO_RESET);
        let mut restarts = 1;

        assert_eq!(
            next_restart(strategy, Some(Instant::now()), &mut restarts),
            Restart::LimitExceeded
        );
        assert_eq!(restarts, 1);
    }

    fn restart(max_restarts: NonZeroU32, reset_after: Duration) -> SupervisionStrategy {
        SupervisionStrategy::Restart(RestartPolicy {
            max_restarts,
            backoff: Backoff::new(MIN, MAX).expect("the bounds are valid"),
            reset_after,
        })
    }

    struct PanicsWithSecondPayload(Arc<AtomicBool>);

    impl Drop for PanicsWithSecondPayload {
        fn drop(&mut self) {
            panic::panic_any(SecondPayload(self.0.clone()));
        }
    }

    struct SecondPayload(Arc<AtomicBool>);

    impl Drop for SecondPayload {
        fn drop(&mut self) {
            self.0.store(true, SeqCst);
        }
    }
}
