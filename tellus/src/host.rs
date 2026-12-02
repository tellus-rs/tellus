use crate::{
    Actor, ActorContext, ActorId, ActorRef, Control, Incoming, Unstashed, Untimed, traces::Trace,
};
#[cfg(feature = "serde")]
use jiff::fmt::serde::unsigned_duration::friendly;
use std::{
    any::type_name,
    cell::Cell,
    collections::{HashMap, VecDeque, hash_map::Entry as MapEntry},
    hash::Hash,
    marker::PhantomData,
    num::NonZeroUsize,
    time::Duration,
};
use thiserror::Error;
use tokio::{
    task::{self, JoinHandle},
    time::{Instant, Sleep, sleep},
};
use tracing::{debug, warn};

/// Hosts entities: actors identified by a key, spawned on the first message for that key and, if
/// configured, passivated once no message has been routed to them through the host for a while.
/// Messages told to an entity's [ActorRef] directly, the replies and piped outputs it receives and
/// its own timers do not count.
///
/// A host is an ordinary actor whose messages are [HostEnvelope]s, so it is spawned like any other
/// and its entities are addressed through [ActorRef::tell] and [ActorRef::ask]. Its entities are
/// its children, hence stopping it stops them first. An entity's messages are [Hosted]: the host
/// wraps every message routed to it in [Hosted::Message] and passivates it with
/// [Hosted::Passivate].
///
/// Passivation frees the memory of entities nobody talks to, which is only safe where their state
/// is recoverable or disposable, e.g. for event-sourced entities. A message routed through the
/// host while it passivates an entity is buffered, up to the configured buffer, and delivered to
/// the entity's next incarnation. A message routed to an entity which stopped on its own is a dead
/// letter until the host sees it terminate.
pub struct Host<K, M, S> {
    idle_timeout: Option<Duration>,
    buffer: NonZeroUsize,
    spawn: S,
    key: PhantomData<fn() -> K>,
    message: PhantomData<fn() -> M>,
}

impl<K, M, S> Host<K, M, S>
where
    K: Clone + Eq + Hash + Send + 'static,
    M: Send + 'static,
    S: Fn(&K, &ActorContext<HostEnvelope<K, M>>) -> ActorRef<Hosted<M>> + Send + 'static,
{
    /// A host spawning its entities with `spawn`.
    ///
    /// `spawn` must spawn a fresh child through the given context on every call, e.g. via
    /// [ActorContext::spawn] or [ActorContext::spawn_event_sourced]; it must not return an actor
    /// it has returned before, nor one from outside the host's subtree. One entity per key,
    /// stopping the entities with the host and the delivery of buffered messages all rest on
    /// that, and the signature cannot enforce it.
    ///
    /// An entity which does not stop on [Hosted::Passivate] keeps the messages routed to it
    /// buffered, up to the configured buffer, until it stops.
    ///
    /// [ActorContext::spawn_event_sourced]: crate::ActorContext::spawn_event_sourced
    pub fn new(config: HostConfig, spawn: S) -> Self {
        let HostConfig {
            idle_timeout,
            buffer,
        } = config;

        Self {
            idle_timeout,
            buffer,
            spawn,
            key: PhantomData,
            message: PhantomData,
        }
    }

    fn route(
        &self,
        context: &ActorContext<HostEnvelope<K, M>>,
        state: &mut State<K, M>,
        key: K,
        message: M,
    ) {
        let State { entries, keys, .. } = state;

        match entries.entry(key) {
            MapEntry::Occupied(mut occupied) => match occupied.get_mut() {
                Entry::Live {
                    actor,
                    last_message,
                } => {
                    actor.tell(Hosted::Message(message));
                    *last_message = Instant::now();
                }

                Entry::Stopping { actor_id, buffered } => {
                    if buffered.len() < self.buffer.get() {
                        buffered.push_back((message, Trace::current()));
                    } else {
                        dead_letter::<M>(*actor_id, "host buffer full");
                    }
                }
            },

            MapEntry::Vacant(vacant) => {
                let actor = self.spawn_entity(context, vacant.key());
                actor.tell(Hosted::Message(message));
                remember(keys, &actor, vacant.key());
                vacant.insert(Entry::live(actor));
            }
        }
    }

    fn terminated(
        &self,
        context: &ActorContext<HostEnvelope<K, M>>,
        state: &mut State<K, M>,
        actor_id: ActorId,
    ) {
        if state.ticker == Some(actor_id) {
            self.passivate_idle(state);
            self.tick_later(context, state);
            return;
        }

        let Some(key) = state.keys.remove(&actor_id) else {
            return;
        };
        let Some(Entry::Stopping { buffered, .. }) = state.entries.remove(&key) else {
            return;
        };
        if buffered.is_empty() {
            return;
        }

        let actor = self.spawn_entity(context, &key);
        for (message, trace) in buffered {
            if actor
                .try_tell_forced(Hosted::Message(message), trace)
                .is_err()
            {
                dead_letter::<M>(actor.actor_id(), "entity terminated");
            }
        }
        remember(&mut state.keys, &actor, &key);
        state.entries.insert(key, Entry::live(actor));
    }

    fn passivate_idle(&self, state: &mut State<K, M>) {
        let Some(idle_timeout) = self.idle_timeout else {
            return;
        };

        for entry in state.entries.values_mut() {
            match entry {
                Entry::Stopping { actor_id, .. } => debug!(%actor_id, "passivation pending"),

                Entry::Live {
                    actor,
                    last_message,
                } => {
                    if last_message.elapsed() < idle_timeout
                        || actor.try_tell(Hosted::Passivate).is_err()
                    {
                        continue;
                    }

                    let actor_id = actor.actor_id();
                    *entry = Entry::Stopping {
                        actor_id,
                        buffered: VecDeque::new(),
                    };
                }
            }
        }
    }

    fn tick_later(&self, context: &ActorContext<HostEnvelope<K, M>>, state: &mut State<K, M>) {
        state.ticker = self.idle_timeout.map(|idle_timeout| {
            let sleep = Cell::new(Some(sleep(idle_timeout)));
            let ticker = context.spawn(Ticker { sleep });
            context.watch(&ticker);
            ticker.actor_id()
        });
    }

    fn spawn_entity(
        &self,
        context: &ActorContext<HostEnvelope<K, M>>,
        key: &K,
    ) -> ActorRef<Hosted<M>> {
        let entity = (self.spawn)(key, context);
        context.watch(&entity);
        entity
    }
}

impl<K, M, S> Actor for Host<K, M, S>
where
    K: Clone + Eq + Hash + Send + 'static,
    M: Send + 'static,
    S: Fn(&K, &ActorContext<HostEnvelope<K, M>>) -> ActorRef<Hosted<M>> + Send + 'static,
{
    type Message = HostEnvelope<K, M>;
    type State = State<K, M>;
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, context: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        let mut state = State::default();
        self.tick_later(context, &mut state);

        Ok(state)
    }

    fn receive(
        &self,
        context: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        mut state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        match incoming {
            Incoming::Message(HostEnvelope { key, message }) => {
                self.route(context, &mut state, key, message)
            }

            Incoming::Terminated(actor_id) => self.terminated(context, &mut state, actor_id),
        }
        Ok(Control::Continue(state))
    }
}

/// A message for the entity under the given key: the message type of a [Host].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostEnvelope<K, M> {
    /// Which entity.
    pub key: K,

    /// What it is told.
    pub message: M,
}

/// The message type of a hosted entity: a message for the entity, or its [Host] asking it to
/// stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hosted<M> {
    /// A message for the entity.
    Message(M),

    /// The host asks the entity to stop, since no message has been routed to it for the idle
    /// timeout. When the host sent it, an entity which does not stop on it keeps the messages
    /// routed through the host buffered until it stops.
    Passivate,
}

impl<M> From<M> for Hosted<M> {
    fn from(message: M) -> Self {
        Self::Message(message)
    }
}

/// Configuration for a [Host]. The default keeps every entity alive and buffers at most 64
/// messages per entity while the host passivates it. Deserializable with the `serde` feature:
/// an omitted field falls back to its default, and a zero idle timeout is refused as in
/// [HostConfig::with_idle_timeout].
#[derive(Debug, Clone, Copy)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize),
    serde(try_from = "UncheckedHostConfig")
)]
pub struct HostConfig {
    idle_timeout: Option<Duration>,
    buffer: NonZeroUsize,
}

impl HostConfig {
    /// A configuration keeping every entity alive, buffering at most `buffer` messages per entity
    /// while the host passivates it.
    pub fn new(buffer: NonZeroUsize) -> Self {
        Self {
            idle_timeout: None,
            buffer,
        }
    }

    /// This configuration, passivating entities to which no message has been routed through the
    /// host for a while. The host checks for idle entities once per `idle_timeout` and passivates
    /// each entity found idle for at least that long. If an entity's mailbox refuses
    /// [Hosted::Passivate], the host retries at the next check, which can repeat indefinitely.
    /// Scheduling and messages queued for the host can delay a check, too. A zero duration would
    /// have the host checking without pause; leave the idle timeout unset to keep every entity
    /// alive instead. On a runtime without Tokio's time driver, the host fails its `init`.
    ///
    /// # Errors
    /// Fails if `idle_timeout` is zero.
    pub fn with_idle_timeout(self, idle_timeout: Duration) -> Result<Self, InvalidHostConfig> {
        if idle_timeout.is_zero() {
            return Err(InvalidHostConfig::ZeroIdleTimeout);
        }

        Ok(Self {
            idle_timeout: Some(idle_timeout),
            ..self
        })
    }
}

impl Default for HostConfig {
    fn default() -> Self {
        Self::new(NonZeroUsize::new(64).expect("64 is not zero"))
    }
}

/// A [HostConfig] which cannot be used.
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum InvalidHostConfig {
    /// The idle timeout was zero.
    #[error("idle timeout must not be zero")]
    ZeroIdleTimeout,
}

/// The state of a [Host].
pub struct State<K, M> {
    entries: HashMap<K, Entry<M>>,
    keys: HashMap<ActorId, K>,
    ticker: Option<ActorId>,
}

// A derived `Default` would needlessly require `K: Default`/`M: Default`.
impl<K, M> Default for State<K, M> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            keys: HashMap::new(),
            ticker: None,
        }
    }
}

enum Entry<M> {
    Live {
        actor: ActorRef<Hosted<M>>,
        last_message: Instant,
    },

    Stopping {
        actor_id: ActorId,
        buffered: VecDeque<(M, Trace)>,
    },
}

impl<M> Entry<M> {
    fn live(actor: ActorRef<Hosted<M>>) -> Self {
        Self::Live {
            actor,
            last_message: Instant::now(),
        }
    }
}

struct Ticker {
    // Created by the host: a missing time driver must fail the host, never count as a sweep!
    sleep: Cell<Option<Sleep>>,
}

impl Actor for Ticker {
    type Message = Tick;
    type State = AbortSleeping;
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, context: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        let ticker = context.self_ref().clone();
        let sleep = self.sleep.take().expect("a ticker is initialized once");

        let sleeping = task::spawn(async move {
            sleep.await;
            ticker.tell(Tick);
        });
        Ok(AbortSleeping(sleeping))
    }

    fn receive(
        &self,
        _context: &ActorContext<Self::Message>,
        _incoming: Incoming<Self::Message>,
        _state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        Ok(Control::Stop)
    }
}

struct Tick;

struct AbortSleeping(JoinHandle<()>);

impl Drop for AbortSleeping {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UncheckedHostConfig {
    #[serde(default, with = "friendly::compact::optional")]
    idle_timeout: Option<Duration>,

    #[serde(default)]
    buffer: Option<NonZeroUsize>,
}

#[cfg(feature = "serde")]
impl TryFrom<UncheckedHostConfig> for HostConfig {
    type Error = InvalidHostConfig;

    fn try_from(unchecked: UncheckedHostConfig) -> Result<Self, Self::Error> {
        let config = unchecked.buffer.map_or_else(Self::default, Self::new);

        match unchecked.idle_timeout {
            Some(idle_timeout) => config.with_idle_timeout(idle_timeout),
            None => Ok(config),
        }
    }
}

fn remember<K, M>(keys: &mut HashMap<ActorId, K>, entity: &ActorRef<M>, key: &K)
where
    K: Clone + Eq + Hash,
{
    let known = keys.insert(entity.actor_id(), key.clone());
    debug_assert!(
        known.is_none(),
        "the spawn function returned an already hosted actor; it must spawn a fresh child per call"
    );
}

fn dead_letter<M>(actor_id: ActorId, error: &'static str) {
    warn!(
        %actor_id,
        message_type = type_name::<M>(),
        error,
        "dead letter"
    );
}

#[cfg(all(test, feature = "serde"))]
mod tests {
    use crate::HostConfig;
    use std::time::Duration;

    /// The field names, the per-field defaults and the friendly duration format are what a config
    /// file relies on; this pins them down.
    #[test]
    fn a_config_deserializes_from_its_documented_form() {
        let config =
            serde_json::from_str::<HostConfig>(r#"{ "idle_timeout": "5m", "buffer": 128 }"#)
                .expect("the documented config form deserializes");

        assert_eq!(config.idle_timeout, Some(Duration::from_secs(300)));
        assert_eq!(config.buffer.get(), 128);
    }

    /// An omitted field takes the value of [HostConfig::default].
    #[test]
    fn an_omitted_field_takes_the_default() {
        let defaults = HostConfig::default();

        let config = serde_json::from_str::<HostConfig>("{}").expect("every field defaults");
        assert_eq!(config.idle_timeout, None);
        assert_eq!(config.buffer, defaults.buffer);

        let config = serde_json::from_str::<HostConfig>(r#"{ "idle_timeout": "1s" }"#)
            .expect("buffer is optional");
        assert_eq!(config.idle_timeout, Some(Duration::from_secs(1)));
        assert_eq!(config.buffer, defaults.buffer);

        let config = serde_json::from_str::<HostConfig>(r#"{ "buffer": 8 }"#)
            .expect("idle_timeout is optional");
        assert_eq!(config.idle_timeout, None);
        assert_eq!(config.buffer.get(), 8);
    }

    /// A zero idle timeout is refused as [HostConfig::with_idle_timeout] refuses it, and so are a
    /// zero buffer and a misspelled key.
    #[test]
    fn deserializing_rejects_an_invalid_config() {
        let error = serde_json::from_str::<HostConfig>(r#"{ "idle_timeout": "0s" }"#)
            .expect_err("a zero idle timeout is refused");
        assert!(error.to_string().contains("idle timeout must not be zero"));

        assert!(serde_json::from_str::<HostConfig>(r#"{ "buffer": 0 }"#).is_err());
        assert!(serde_json::from_str::<HostConfig>(r#"{ "idle_timout": "1s" }"#).is_err());
    }
}
