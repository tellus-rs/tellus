mod private {
    use crate::{
        Actor, ActorConfig, ActorId, ActorRef, MailboxCapacity, Timed, Untimed, traces::Trace,
    };
    #[cfg(feature = "persistence")]
    use crate::{Codec, EventSourced, EventStore, Persistence, SnapshotStore};
    use tokio::sync::watch;

    pub trait Sealed
    where
        Self: Sized + 'static,
    {
        type Table<M>;

        fn make_table<M>(token: Token, capacity: MailboxCapacity) -> Self::Table<M>;

        fn settle<M>(token: Token, table: &mut Self::Table<M>);

        fn settle_at_start<M>(token: Token, table: &mut Self::Table<M>);

        fn note_timer_item<M>(token: Token, table: &mut Self::Table<M>);

        fn note_trace<M>(token: Token, table: &mut Self::Table<M>, trace: Trace);

        fn drop_signals_of<M>(token: Token, table: &Self::Table<M>, actor_id: ActorId);

        fn hand_back_stash<M>(token: Token, actor_id: ActorId, table: &mut Self::Table<M>);

        fn drop_stashed_messages<M>(token: Token, actor_id: ActorId, table: &mut Self::Table<M>);

        #[track_caller]
        fn spawn_untimed<A>(
            token: Token,
            stopped_by_parent_rx: watch::Receiver<()>,
            actor: A,
            config: ActorConfig,
        ) -> ActorRef<A::Message>
        where
            A: Actor<Timers = Untimed, Stash = Self> + Send + 'static,
            A::Message: Send + 'static,
            A::State: Send + 'static;

        #[track_caller]
        fn spawn_timed<A>(
            token: Token,
            stopped_by_parent_rx: watch::Receiver<()>,
            actor: A,
            config: ActorConfig,
        ) -> ActorRef<A::Message>
        where
            A: Actor<Timers = Timed, Stash = Self> + Send + 'static,
            A::Message: Send + 'static,
            A::State: Send + 'static;

        #[cfg(feature = "persistence")]
        #[track_caller]
        fn spawn_event_sourced_untimed<A, E, S, C>(
            token: Token,
            stopped_by_parent_rx: watch::Receiver<()>,
            actor: A,
            persistence: Persistence<E, S, C>,
            config: ActorConfig,
        ) -> ActorRef<A::Command>
        where
            A: EventSourced<Timers = Untimed, Stash = Self> + Send + Sync + 'static,
            A::Command: Send + 'static,
            A::State: Send + 'static,
            A::Event: Send + 'static,
            A::Snapshot: Send + 'static,
            E: EventStore,
            S: SnapshotStore,
            C: Codec + Send + Sync + 'static;

        #[cfg(feature = "persistence")]
        #[track_caller]
        fn spawn_event_sourced_timed<A, E, S, C>(
            token: Token,
            stopped_by_parent_rx: watch::Receiver<()>,
            actor: A,
            persistence: Persistence<E, S, C>,
            config: ActorConfig,
        ) -> ActorRef<A::Command>
        where
            A: EventSourced<Timers = Timed, Stash = Self> + Send + Sync + 'static,
            A::Command: Send + 'static,
            A::State: Send + 'static,
            A::Event: Send + 'static,
            A::Snapshot: Send + 'static,
            E: EventStore,
            S: SnapshotStore,
            C: Codec + Send + Sync + 'static;
    }

    pub struct Token(pub(crate) ());
}

pub(crate) use private::{Sealed, Token};

use crate::{
    Actor, ActorConfig, ActorId, ActorRef, Incoming, MailboxCapacity, Timed, Untimed,
    actor_context::{self, drop_containing_panic},
    mailbox::Envelope,
    traces::Trace,
};
#[cfg(feature = "persistence")]
use crate::{Codec, EventSourced, EventStore, Persistence, SnapshotStore, persistence::spawn};
use std::{cell::RefCell, cmp, collections::VecDeque, mem, num::NonZeroUsize};
use tokio::sync::watch;

const STASHED_FAILED_TO_DROP: &str = "stashed message failed to drop";

/// Whether an actor stashes, chosen per actor type via [Actor::Stash] and [EventSourced::Stash]:
/// [Unstashed] or [Stashed]. Sealed: these two are the only modes.
///
/// An [Unstashed] actor cannot stash; its context has no `stash`:
///
/// ```compile_fail,E0599
/// use tellus::{Actor, ActorContext, Control, Incoming, Unstashed, Untimed};
///
/// struct Eager;
///
/// impl Actor for Eager {
///     type Message = ();
///     type State = ();
///     type Error = !;
///     type Timers = Untimed;
///     type Stash = Unstashed;
///
///     fn init(&self, _: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
///         Ok(())
///     }
///
///     fn receive(
///         &self,
///         context: &ActorContext<Self::Message>,
///         incoming: Incoming<Self::Message>,
///         _: Self::State,
///     ) -> Result<Control<Self::State>, Self::Error> {
///         let _ = context.stash(incoming);
///         Ok(Control::Stop)
///     }
/// }
/// ```
///
/// The run loop an actor gets is chosen by its modes when it is spawned; nothing outside tellus can
/// spawn one another way:
///
/// ```compile_fail,E0277
/// use tellus::{Actor, ActorConfig, ActorRef, StashMode, Unstashed, Untimed};
/// use tokio::sync::watch;
///
/// fn spawn_anyway<A, S>(actor: A, stopped: watch::Receiver<()>) -> ActorRef<A::Message>
/// where
///     A: Actor<Timers = Untimed, Stash = S> + Send + 'static,
///     A::Message: Send + 'static,
///     A::State: Send + 'static,
///     S: StashMode,
/// {
///     S::spawn_untimed(Default::default(), stopped, actor, ActorConfig::default())
/// }
/// ```
///
/// [Actor::Stash]: crate::Actor::Stash
/// [EventSourced::Stash]: crate::EventSourced::Stash
pub trait StashMode
where
    Self: Sealed,
{
}

/// The mode of an actor without a stash: its [ActorContext](crate::ActorContext) has neither
/// `stash` nor `unstash_all`, and its run loop takes no items from a stash.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Unstashed;

impl StashMode for Unstashed {}

impl Sealed for Unstashed {
    type Table<M> = ();

    fn make_table<M>(_: Token, _: MailboxCapacity) -> Self::Table<M> {}

    fn settle<M>(_: Token, _: &mut Self::Table<M>) {}

    fn settle_at_start<M>(_: Token, _: &mut Self::Table<M>) {}

    fn note_timer_item<M>(_: Token, _: &mut Self::Table<M>) {}

    fn note_trace<M>(_: Token, _: &mut Self::Table<M>, _: Trace) {}

    fn drop_signals_of<M>(_: Token, _: &Self::Table<M>, _: ActorId) {}

    fn hand_back_stash<M>(_: Token, _: ActorId, _: &mut Self::Table<M>) {}

    fn drop_stashed_messages<M>(_: Token, _: ActorId, _: &mut Self::Table<M>) {}

    fn spawn_untimed<A>(
        _: Token,
        stopped_by_parent_rx: watch::Receiver<()>,
        actor: A,
        config: ActorConfig,
    ) -> ActorRef<A::Message>
    where
        A: Actor<Timers = Untimed, Stash = Self> + Send + 'static,
        A::Message: Send + 'static,
        A::State: Send + 'static,
    {
        actor_context::spawn_untimed_unstashed(stopped_by_parent_rx, actor, config)
    }

    fn spawn_timed<A>(
        _: Token,
        stopped_by_parent_rx: watch::Receiver<()>,
        actor: A,
        config: ActorConfig,
    ) -> ActorRef<A::Message>
    where
        A: Actor<Timers = Timed, Stash = Self> + Send + 'static,
        A::Message: Send + 'static,
        A::State: Send + 'static,
    {
        actor_context::spawn_timed_unstashed(stopped_by_parent_rx, actor, config)
    }

    #[cfg(feature = "persistence")]
    fn spawn_event_sourced_untimed<A, E, S, C>(
        _: Token,
        stopped_by_parent_rx: watch::Receiver<()>,
        actor: A,
        persistence: Persistence<E, S, C>,
        config: ActorConfig,
    ) -> ActorRef<A::Command>
    where
        A: EventSourced<Timers = Untimed, Stash = Self> + Send + Sync + 'static,
        A::Command: Send + 'static,
        A::State: Send + 'static,
        A::Event: Send + 'static,
        A::Snapshot: Send + 'static,
        E: EventStore,
        S: SnapshotStore,
        C: Codec + Send + Sync + 'static,
    {
        spawn::spawn_event_sourced_untimed_unstashed(
            stopped_by_parent_rx,
            actor,
            persistence,
            config,
        )
    }

    #[cfg(feature = "persistence")]
    fn spawn_event_sourced_timed<A, E, S, C>(
        _: Token,
        stopped_by_parent_rx: watch::Receiver<()>,
        actor: A,
        persistence: Persistence<E, S, C>,
        config: ActorConfig,
    ) -> ActorRef<A::Command>
    where
        A: EventSourced<Timers = Timed, Stash = Self> + Send + Sync + 'static,
        A::Command: Send + 'static,
        A::State: Send + 'static,
        A::Event: Send + 'static,
        A::Snapshot: Send + 'static,
        E: EventStore,
        S: SnapshotStore,
        C: Codec + Send + Sync + 'static,
    {
        spawn::spawn_event_sourced_timed_unstashed(stopped_by_parent_rx, actor, persistence, config)
    }
}

/// The mode of an actor with a stash: its [ActorContext](crate::ActorContext) has `stash` and
/// `unstash_all`, and its run loop receives the unstashed items ahead of a due timer and of the
/// mailbox.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stashed;

impl StashMode for Stashed {}

impl Sealed for Stashed {
    type Table<M> = RefCell<Stash<M>>;

    fn make_table<M>(_: Token, capacity: MailboxCapacity) -> Self::Table<M> {
        RefCell::new(Stash::new(capacity))
    }

    fn settle<M>(_: Token, table: &mut Self::Table<M>) {
        table.get_mut().settle();
    }

    fn settle_at_start<M>(_: Token, table: &mut Self::Table<M>) {
        table.get_mut().settle_at_start();
    }

    fn note_timer_item<M>(_: Token, table: &mut Self::Table<M>) {
        table.get_mut().note_timer_item();
    }

    fn note_trace<M>(_: Token, table: &mut Self::Table<M>, trace: Trace) {
        table.get_mut().trace = trace;
    }

    fn drop_signals_of<M>(_: Token, table: &Self::Table<M>, actor_id: ActorId) {
        table.borrow_mut().drop_signals_of(actor_id);
    }

    fn hand_back_stash<M>(_: Token, actor_id: ActorId, table: &mut Self::Table<M>) {
        for envelope in table.get_mut().hand_back_all() {
            drop_containing_panic(actor_id, STASHED_FAILED_TO_DROP, envelope);
        }
    }

    fn drop_stashed_messages<M>(_: Token, actor_id: ActorId, table: &mut Self::Table<M>) {
        for envelope in table.get_mut().take_all() {
            drop_containing_panic(actor_id, STASHED_FAILED_TO_DROP, envelope);
        }
    }

    fn spawn_untimed<A>(
        _: Token,
        stopped_by_parent_rx: watch::Receiver<()>,
        actor: A,
        config: ActorConfig,
    ) -> ActorRef<A::Message>
    where
        A: Actor<Timers = Untimed, Stash = Self> + Send + 'static,
        A::Message: Send + 'static,
        A::State: Send + 'static,
    {
        actor_context::spawn_untimed_stashed(stopped_by_parent_rx, actor, config)
    }

    fn spawn_timed<A>(
        _: Token,
        stopped_by_parent_rx: watch::Receiver<()>,
        actor: A,
        config: ActorConfig,
    ) -> ActorRef<A::Message>
    where
        A: Actor<Timers = Timed, Stash = Self> + Send + 'static,
        A::Message: Send + 'static,
        A::State: Send + 'static,
    {
        actor_context::spawn_timed_stashed(stopped_by_parent_rx, actor, config)
    }

    #[cfg(feature = "persistence")]
    fn spawn_event_sourced_untimed<A, E, S, C>(
        _: Token,
        stopped_by_parent_rx: watch::Receiver<()>,
        actor: A,
        persistence: Persistence<E, S, C>,
        config: ActorConfig,
    ) -> ActorRef<A::Command>
    where
        A: EventSourced<Timers = Untimed, Stash = Self> + Send + Sync + 'static,
        A::Command: Send + 'static,
        A::State: Send + 'static,
        A::Event: Send + 'static,
        A::Snapshot: Send + 'static,
        E: EventStore,
        S: SnapshotStore,
        C: Codec + Send + Sync + 'static,
    {
        spawn::spawn_event_sourced_untimed_stashed(stopped_by_parent_rx, actor, persistence, config)
    }

    #[cfg(feature = "persistence")]
    fn spawn_event_sourced_timed<A, E, S, C>(
        _: Token,
        stopped_by_parent_rx: watch::Receiver<()>,
        actor: A,
        persistence: Persistence<E, S, C>,
        config: ActorConfig,
    ) -> ActorRef<A::Command>
    where
        A: EventSourced<Timers = Timed, Stash = Self> + Send + Sync + 'static,
        A::Command: Send + 'static,
        A::State: Send + 'static,
        A::Event: Send + 'static,
        A::Snapshot: Send + 'static,
        E: EventStore,
        S: SnapshotStore,
        C: Codec + Send + Sync + 'static,
    {
        spawn::spawn_event_sourced_timed_stashed(stopped_by_parent_rx, actor, persistence, config)
    }
}

// Named by `Sealed::Table` of a `pub` trait, so `pub`; the module is private.
/// The items an actor has deferred, those it has handed back to its run loop, and the requests of
/// the item it is handling, which take effect once that item is settled.
pub struct Stash<M> {
    capacity: Option<NonZeroUsize>,

    // The unstashed items first, `unstashed` of them, then the stashed ones.
    items: VecDeque<Envelope<M>>,
    unstashed: usize,

    // The messages in `items` and `requested`: terminated signals skip the capacity.
    messages: usize,

    requested: Vec<Envelope<M>>,

    // How many of `requested` precede the last `unstash_all` request.
    release: Option<usize>,

    // How many leading stashed items an `unstash_all` made during the drain hands back.
    held: usize,

    // The length of `items` when the drain began.
    drain_len: usize,

    // Where the item in hand came from.
    source: Source,

    // Whether `settle` has anything to do.
    pending: bool,

    // The trace of the item in hand.
    trace: Trace,
}

impl<M> Stash<M> {
    pub(crate) fn request_stash(
        &mut self,
        incoming: Incoming<M>,
        trace: Trace,
    ) -> Result<(), Incoming<M>> {
        if matches!(incoming, Incoming::Message(_)) {
            if self
                .capacity
                .is_some_and(|capacity| self.messages >= capacity.get())
            {
                return Err(incoming);
            }
            self.messages += 1;
        }

        self.requested.push(Envelope { incoming, trace });
        self.pending = true;
        Ok(())
    }

    pub(crate) fn trace(&self) -> Trace {
        self.trace.clone()
    }

    pub(crate) fn request_unstash_all(&mut self) {
        self.release = Some(self.requested.len());
        self.pending = true;
    }

    pub(crate) fn has_unstashed(&self) -> bool {
        self.unstashed > 0
    }

    pub(crate) fn pop_unstashed(&mut self) -> Option<Envelope<M>> {
        if self.unstashed == 0 {
            return None;
        }

        self.unstashed -= 1;
        self.source = Source::Stash;
        self.pending = true;
        let envelope = self
            .items
            .pop_front()
            .expect("every unstashed item is in the stash");
        if matches!(envelope.incoming, Incoming::Message(_)) {
            self.messages -= 1;
        }
        Some(envelope)
    }

    pub(crate) fn settle_at_start(&mut self) {
        self.source = Source::Start;
        self.apply_requests();
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn take_stashed(&mut self) -> Vec<Incoming<M>> {
        let stashed = self.items.drain(self.unstashed..).collect::<Vec<_>>();
        self.messages -= message_count(&stashed);
        self.held = 0;
        stashed
            .into_iter()
            .map(|envelope| envelope.incoming)
            .collect()
    }

    fn new(capacity: MailboxCapacity) -> Self {
        let capacity = match capacity {
            MailboxCapacity::Unbounded => None,
            MailboxCapacity::Bounded(capacity) => Some(capacity),
        };

        Self {
            capacity,
            items: VecDeque::new(),
            unstashed: 0,
            messages: 0,
            requested: Vec::new(),
            release: None,
            held: 0,
            drain_len: 0,
            source: Source::Mailbox,
            pending: false,
            trace: Trace::default(),
        }
    }

    fn settle(&mut self) {
        if self.pending {
            self.apply_requests();
        }
    }

    fn note_timer_item(&mut self) {
        self.source = Source::Timer;
        self.pending = true;
    }

    #[cold]
    fn apply_requests(&mut self) {
        let source = mem::replace(&mut self.source, Source::Mailbox);
        let release = self
            .release
            .take()
            .map(|requested| self.items.len() - self.unstashed + requested);
        self.items.extend(self.requested.drain(..));

        match source {
            Source::Stash => {
                if let Some(release) = release {
                    self.held = cmp::max(self.held, release);
                }

                if self.unstashed == 0 && self.held > 0 && self.items.len() < self.drain_len {
                    let held = mem::take(&mut self.held);
                    self.hand_back(held);
                }
            }

            Source::Mailbox => {
                let held = mem::take(&mut self.held);
                self.hand_back(cmp::max(held, release.unwrap_or_default()));
            }

            Source::Timer | Source::Start => {
                if let Some(release) = release {
                    self.hand_back(release);
                }
            }
        }
        self.pending = self.held > 0;
    }

    fn drop_signals_of(&mut self, actor_id: ActorId) {
        if self.items.len() + self.requested.len() == self.messages {
            return;
        }

        let is_signal = |envelope: &Envelope<M>| matches!(envelope.incoming, Incoming::Terminated(id) if id == actor_id);

        let (unstashed, held) = (self.unstashed, self.held);
        let (mut dropped_unstashed, mut dropped_held) = (0, 0);
        let mut position = 0;
        self.items.retain(|envelope| {
            let index = position;
            position += 1;
            if !is_signal(envelope) {
                return true;
            }

            if index < unstashed {
                dropped_unstashed += 1;
            } else if index - unstashed < held {
                dropped_held += 1;
            }
            false
        });
        self.unstashed -= dropped_unstashed;
        self.held -= dropped_held;

        let release = self.release;
        let mut dropped_released = 0;
        let mut position = 0;
        self.requested.retain(|envelope| {
            let index = position;
            position += 1;
            if !is_signal(envelope) {
                return true;
            }

            if release.is_some_and(|release| index < release) {
                dropped_released += 1;
            }
            false
        });
        if let Some(release) = &mut self.release {
            *release -= dropped_released;
        }
    }

    fn hand_back_all(&mut self) -> Vec<Envelope<M>> {
        let discarded = mem::take(&mut self.requested);
        self.trace = Trace::default();
        self.messages -= message_count(&discarded);
        self.release = None;
        self.held = 0;
        self.source = Source::Mailbox;
        self.pending = false;
        self.unstashed = self.items.len();
        self.drain_len = self.items.len();
        discarded
    }

    fn take_all(&mut self) -> Vec<Envelope<M>> {
        self.unstashed = 0;
        self.messages = 0;
        self.release = None;
        self.held = 0;
        self.source = Source::Mailbox;
        self.pending = false;
        self.items
            .drain(..)
            .chain(self.requested.drain(..))
            .collect()
    }

    fn hand_back(&mut self, stashed: usize) {
        if stashed == 0 {
            return;
        }

        self.unstashed += stashed;
        self.held = self.held.saturating_sub(stashed);
        self.drain_len = self.items.len();
    }
}

/// Where the item an actor has just handled came from. `Start` is the actor's start, before its
/// first item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Stash,
    Mailbox,
    Timer,
    Start,
}

fn message_count<M>(envelopes: &[Envelope<M>]) -> usize {
    envelopes
        .iter()
        .filter(|envelope| matches!(envelope.incoming, Incoming::Message(_)))
        .count()
}

#[cfg(test)]
mod tests {
    use crate::{ActorId, Incoming, MailboxCapacity, stash::Stash, traces::Trace};
    use std::num::NonZeroUsize;

    /// A full stash hands a message back, counting the unstashed items and the requests, while a
    /// terminated signal skips the capacity.
    #[test]
    fn a_full_stash_hands_a_message_back() {
        let mut stash = Stash::new(MailboxCapacity::Bounded(
            NonZeroUsize::new(2).expect("two is non-zero"),
        ));

        assert!(
            stash
                .request_stash(Incoming::Message(1), Trace::default())
                .is_ok()
        );
        assert!(
            stash
                .request_stash(Incoming::Message(2), Trace::default())
                .is_ok()
        );
        assert_eq!(
            stash.request_stash(Incoming::Message(3), Trace::default()),
            Err(Incoming::Message(3))
        );
        assert!(
            stash
                .request_stash(Incoming::Terminated(ActorId::new()), Trace::default())
                .is_ok()
        );

        stash.request_unstash_all();
        stash.settle();
        assert_eq!(
            stash.request_stash(Incoming::Message(3), Trace::default()),
            Err(Incoming::Message(3))
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(1))
        );
        assert!(
            stash
                .request_stash(Incoming::Message(3), Trace::default())
                .is_ok()
        );
    }

    /// The requests of one item take effect in the order they were made: an `unstash_all` hands
    /// back what was stashed before it, and an item stashed after it stays stashed.
    #[test]
    fn requests_take_effect_in_call_order() {
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        assert!(
            stash
                .request_stash(Incoming::Message(1), Trace::default())
                .is_ok()
        );
        stash.settle();
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            None
        );

        assert!(
            stash
                .request_stash(Incoming::Message(2), Trace::default())
                .is_ok()
        );
        stash.request_unstash_all();
        assert!(
            stash
                .request_stash(Incoming::Message(3), Trace::default())
                .is_ok()
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            None
        );

        stash.settle();
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(1))
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(2))
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            None
        );
        assert_eq!(stash.take_stashed(), [Incoming::Message(3)]);
    }

    /// A release made during a drain which stashes every item again waits for an item from the
    /// mailbox; a due timer does not count.
    #[test]
    fn a_release_during_a_drain_waits_for_the_mailbox() {
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        assert!(
            stash
                .request_stash(Incoming::Message(1), Trace::default())
                .is_ok()
        );
        assert!(
            stash
                .request_stash(Incoming::Message(2), Trace::default())
                .is_ok()
        );
        stash.request_unstash_all();
        stash.settle();

        for n in [1, 2] {
            assert_eq!(
                stash.pop_unstashed().map(|envelope| envelope.incoming),
                Some(Incoming::Message(n))
            );
            assert!(
                stash
                    .request_stash(Incoming::Message(n), Trace::default())
                    .is_ok()
            );
            stash.request_unstash_all();
            stash.settle();
        }
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            None
        );

        stash.note_timer_item();
        stash.settle();
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            None
        );

        stash.settle();
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(1))
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(2))
        );
    }

    /// A release made while receiving a due timer takes effect at once, a held one included, since
    /// a timer is no part of a drain.
    #[test]
    fn a_release_during_a_timer_takes_effect_at_once() {
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        assert!(
            stash
                .request_stash(Incoming::Message(1), Trace::default())
                .is_ok()
        );
        stash.request_unstash_all();
        stash.settle();

        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(1))
        );
        assert!(
            stash
                .request_stash(Incoming::Message(1), Trace::default())
                .is_ok()
        );
        stash.request_unstash_all();
        stash.settle();
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            None
        );

        assert!(
            stash
                .request_stash(Incoming::Message(2), Trace::default())
                .is_ok()
        );
        stash.request_unstash_all();
        stash.note_timer_item();
        stash.settle();
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(1))
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(2))
        );
    }

    /// A release made during a drain which has shrunk the stash takes effect once the drain is
    /// over: of 3 waiting for 2 and 2 waiting for 1, 3 is handed back once 2 is handled.
    #[test]
    fn a_release_during_a_shrinking_drain_takes_effect_at_its_end() {
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        assert!(
            stash
                .request_stash(Incoming::Message(3), Trace::default())
                .is_ok()
        );
        assert!(
            stash
                .request_stash(Incoming::Message(2), Trace::default())
                .is_ok()
        );
        stash.settle();
        stash.request_unstash_all();
        stash.settle();

        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(3))
        );
        assert!(
            stash
                .request_stash(Incoming::Message(3), Trace::default())
                .is_ok()
        );
        stash.request_unstash_all();
        stash.settle();

        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(2))
        );
        stash.request_unstash_all();
        stash.settle();

        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(3))
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            None
        );
    }

    /// A restart hands every item back and discards the requests of the failed item.
    #[test]
    fn a_restart_hands_everything_back() {
        let mut stash = Stash::new(MailboxCapacity::Bounded(NonZeroUsize::MIN));
        assert!(
            stash
                .request_stash(Incoming::Message(1), Trace::default())
                .is_ok()
        );
        stash.settle();
        assert!(
            stash
                .request_stash(Incoming::Message(2), Trace::default())
                .is_err()
        );

        stash.request_unstash_all();
        assert!(stash.hand_back_all().is_empty());
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(1))
        );

        assert!(
            stash
                .request_stash(Incoming::Message(2), Trace::default())
                .is_ok()
        );
        assert_eq!(
            stash
                .hand_back_all()
                .into_iter()
                .map(|envelope| envelope.incoming)
                .collect::<Vec<_>>(),
            [Incoming::Message(2)]
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            None
        );
        assert!(
            stash
                .request_stash(Incoming::Message(3), Trace::default())
                .is_ok()
        );
    }

    /// A restart in a drain hands an item which the drain stashed again back after the rest of the
    /// drain. Of 1, 2 and 3 the drain stashes 1 again and fails on 2. The new state receives 3
    /// ahead of 1.
    #[test]
    fn a_restart_in_a_drain_hands_an_item_stashed_again_back_after_the_rest() {
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        for item in [1, 2, 3] {
            stash_settled(&mut stash, Incoming::Message(item));
        }
        stash.request_unstash_all();
        stash.settle();

        assert_eq!(unstashed(&mut stash), Incoming::Message(1));
        stash_settled(&mut stash, Incoming::Message(1));
        assert_eq!(unstashed(&mut stash), Incoming::Message(2));
        assert!(stash.hand_back_all().is_empty());

        assert_eq!(
            handed_back(&mut stash),
            [Incoming::Message(3), Incoming::Message(1)]
        );
    }

    /// A restart in a drain hands an item stashed behind the `unstash_all` which began the drain
    /// back after the rest of the drain. With 2 and 1 stashed, one item calls `unstash_all` and
    /// then stashes 9, and the drain fails on 2. The new state receives 1 ahead of 9.
    #[test]
    fn a_restart_in_a_drain_hands_an_item_stashed_behind_unstash_all_back_after_the_rest() {
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        for item in [2, 1] {
            stash_settled(&mut stash, Incoming::Message(item));
        }
        stash.request_unstash_all();
        stash_settled(&mut stash, Incoming::Message(9));

        assert_eq!(unstashed(&mut stash), Incoming::Message(2));
        assert!(stash.hand_back_all().is_empty());

        assert_eq!(
            handed_back(&mut stash),
            [Incoming::Message(1), Incoming::Message(9)]
        );
    }

    /// A restart in a drain hands a message which the drain stashed again back after a terminated
    /// signal in the rest of the drain. Of the message 1, 2 and the signal the drain stashes 1
    /// again and fails on 2. The new state receives the signal ahead of 1.
    #[test]
    fn a_restart_in_a_drain_hands_a_message_stashed_again_back_after_a_signal() {
        let actor_id = ActorId::new();
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        for incoming in [
            Incoming::Message(1),
            Incoming::Message(2),
            Incoming::Terminated(actor_id),
        ] {
            stash_settled(&mut stash, incoming);
        }
        stash.request_unstash_all();
        stash.settle();

        assert_eq!(unstashed(&mut stash), Incoming::Message(1));
        stash_settled(&mut stash, Incoming::Message(1));
        assert_eq!(unstashed(&mut stash), Incoming::Message(2));
        assert!(stash.hand_back_all().is_empty());

        assert_eq!(
            handed_back(&mut stash),
            [Incoming::Terminated(actor_id), Incoming::Message(1)]
        );
    }

    /// A restart in a drain hands a terminated signal stashed behind the `unstash_all` which began
    /// the drain back after the rest of the drain. With 2 and the message 1 stashed, the signal's
    /// `receive` calls `unstash_all` and then stashes the signal, and the drain fails on 2. The new
    /// state receives 1 ahead of the signal.
    #[test]
    fn a_restart_in_a_drain_hands_a_signal_stashed_behind_unstash_all_back_after_the_rest() {
        let actor_id = ActorId::new();
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        for item in [2, 1] {
            stash_settled(&mut stash, Incoming::Message(item));
        }
        stash.request_unstash_all();
        stash_settled(&mut stash, Incoming::Terminated(actor_id));

        assert_eq!(unstashed(&mut stash), Incoming::Message(2));
        assert!(stash.hand_back_all().is_empty());

        assert_eq!(
            handed_back(&mut stash),
            [Incoming::Message(1), Incoming::Terminated(actor_id)]
        );
    }

    /// A restart in a second drain, begun by an `unstash_all` made during the first, hands the
    /// stash back in the order of each item's last `stash`. With 0 and the message 1 stashed, the
    /// signal's `receive` calls `unstash_all` and then stashes the signal. The first drain stashes
    /// 0 again, and 1 calls `unstash_all` and stashes itself again. The second drain stashes the
    /// signal again and fails on 0. The new state receives 1 ahead of the signal.
    #[test]
    fn a_restart_in_a_second_drain_hands_a_signal_back_after_a_message_stashed_before_it() {
        let actor_id = ActorId::new();
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        for item in [0, 1] {
            stash_settled(&mut stash, Incoming::Message(item));
        }
        stash.request_unstash_all();
        stash_settled(&mut stash, Incoming::Terminated(actor_id));

        assert_eq!(unstashed(&mut stash), Incoming::Message(0));
        stash_settled(&mut stash, Incoming::Message(0));
        assert_eq!(unstashed(&mut stash), Incoming::Message(1));
        stash.request_unstash_all();
        stash_settled(&mut stash, Incoming::Message(1));
        assert!(!stash.has_unstashed());
        stash.settle();

        assert_eq!(unstashed(&mut stash), Incoming::Terminated(actor_id));
        stash_settled(&mut stash, Incoming::Terminated(actor_id));
        assert_eq!(unstashed(&mut stash), Incoming::Message(0));
        assert!(stash.hand_back_all().is_empty());

        assert_eq!(
            handed_back(&mut stash),
            [Incoming::Message(1), Incoming::Terminated(actor_id)]
        );
    }

    /// An item which `init` stashed after a restart sits in the stash ahead of what the drain
    /// stashes again, and a restart in that drain hands it back there. With 1, 2 and 3 handed back
    /// by a restart, `init` stashes 9, and the drain stashes 1 again and fails on 2. The new state
    /// receives 3, 9 and 1 in that order.
    #[test]
    fn a_restart_in_a_drain_hands_an_item_stashed_by_init_back_ahead_of_one_stashed_again() {
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        for item in [1, 2, 3] {
            stash_settled(&mut stash, Incoming::Message(item));
        }
        assert!(stash.hand_back_all().is_empty());
        assert!(
            stash
                .request_stash(Incoming::Message(9), Trace::default())
                .is_ok()
        );
        stash.settle_at_start();

        assert_eq!(unstashed(&mut stash), Incoming::Message(1));
        stash_settled(&mut stash, Incoming::Message(1));
        assert_eq!(unstashed(&mut stash), Incoming::Message(2));
        assert!(stash.hand_back_all().is_empty());

        assert_eq!(
            handed_back(&mut stash),
            [
                Incoming::Message(3),
                Incoming::Message(9),
                Incoming::Message(1)
            ]
        );
    }

    /// Dropping the signals of an actor removes them from the unstashed and stashed items and from
    /// the requests, and a pending release still hands back the rest.
    #[test]
    fn dropping_the_signals_of_an_actor_keeps_everything_else() {
        let (dropped, kept) = (ActorId::new(), ActorId::new());
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        for incoming in [
            Incoming::Terminated(dropped),
            Incoming::Message(1),
            Incoming::Terminated(kept),
        ] {
            assert!(stash.request_stash(incoming, Trace::default()).is_ok());
        }
        stash.request_unstash_all();
        stash.settle();
        for incoming in [Incoming::Terminated(dropped), Incoming::Message(2)] {
            assert!(stash.request_stash(incoming, Trace::default()).is_ok());
        }
        stash.settle();
        for incoming in [Incoming::Message(3), Incoming::Terminated(dropped)] {
            assert!(stash.request_stash(incoming, Trace::default()).is_ok());
        }
        stash.request_unstash_all();

        stash.drop_signals_of(dropped);
        stash.settle();

        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(1))
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Terminated(kept))
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(2))
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            Some(Incoming::Message(3))
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            None
        );
    }

    /// Taking everything yields the unstashed items, then the stashed ones, then the requests.
    #[test]
    fn take_all_yields_unstashed_then_stashed_then_requested() {
        let mut stash = Stash::new(MailboxCapacity::Unbounded);
        assert!(
            stash
                .request_stash(Incoming::Message(1), Trace::default())
                .is_ok()
        );
        stash.request_unstash_all();
        stash.settle();
        assert!(
            stash
                .request_stash(Incoming::Message(2), Trace::default())
                .is_ok()
        );
        stash.settle();
        assert!(
            stash
                .request_stash(Incoming::Message(3), Trace::default())
                .is_ok()
        );

        assert_eq!(
            stash
                .take_all()
                .into_iter()
                .map(|envelope| envelope.incoming)
                .collect::<Vec<_>>(),
            [
                Incoming::Message(1),
                Incoming::Message(2),
                Incoming::Message(3)
            ]
        );
        assert_eq!(
            stash.pop_unstashed().map(|envelope| envelope.incoming),
            None
        );
    }

    fn stash_settled(stash: &mut Stash<u32>, incoming: Incoming<u32>) {
        assert!(stash.request_stash(incoming, Trace::default()).is_ok());
        stash.settle();
    }

    fn unstashed(stash: &mut Stash<u32>) -> Incoming<u32> {
        stash
            .pop_unstashed()
            .expect("an item is unstashed")
            .incoming
    }

    fn handed_back(stash: &mut Stash<u32>) -> Vec<Incoming<u32>> {
        let mut incomings = Vec::new();
        while let Some(envelope) = stash.pop_unstashed() {
            incomings.push(envelope.incoming);
        }
        incomings
    }
}
