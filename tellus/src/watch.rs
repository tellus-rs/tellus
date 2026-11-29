use crate::{ActorId, actor_context::drop_containing_panic, sync::lock};
use std::{
    collections::HashMap,
    mem,
    sync::{Arc, Mutex},
    thread,
};
use thiserror::Error;
use tracing::{debug, error};

/// Shared by the watched actor and by every watcher, which keeps a clone to deregister itself at
/// termination, with no reference to the watched actor left.
#[derive(Clone)]
pub(crate) struct WatcherRegistry(Arc<Mutex<Registrations>>);

impl WatcherRegistry {
    pub(crate) fn new(actor_id: ActorId) -> (Self, WatcherRegistration) {
        let registry = Self(Arc::new(Mutex::new(Registrations::Open(HashMap::new()))));

        let registration = WatcherRegistration {
            registry: Some(registry.clone()),
            actor_id,
        };
        (registry, registration)
    }

    pub(crate) fn add(&self, watcher: Watcher) -> Result<(), Closed> {
        match &mut *lock(&self.0) {
            Registrations::Open(watchers) => {
                watchers.entry(watcher.watcher_id()).or_insert(watcher);
                Ok(())
            }

            Registrations::Terminated => Err(Closed::Terminated),

            Registrations::Abandoned => Err(Closed::Abandoned),
        }
    }

    #[cfg(feature = "cluster")]
    pub(crate) fn is_closed(&self) -> bool {
        !matches!(*lock(&self.0), Registrations::Open(_))
    }

    pub(crate) fn remove(&self, watcher_id: ActorId) {
        if let Registrations::Open(watchers) = &mut *lock(&self.0) {
            watchers.remove(&watcher_id);
        }
    }

    fn close(&self, closed: Registrations) -> Option<Vec<Watcher>> {
        let mut registrations = lock(&self.0);
        match *registrations {
            Registrations::Open(_) => match mem::replace(&mut *registrations, closed) {
                Registrations::Open(watchers) => Some(watchers.into_values().collect()),
                Registrations::Terminated | Registrations::Abandoned => None,
            },

            Registrations::Terminated | Registrations::Abandoned => None,
        }
    }
}

pub(crate) struct WatcherRegistration {
    registry: Option<WatcherRegistry>,
    actor_id: ActorId,
}

impl WatcherRegistration {
    pub(crate) fn close(mut self) -> Vec<Watcher> {
        self.registry
            .take()
            .and_then(|registry| registry.close(Registrations::Terminated))
            .unwrap_or_default()
    }
}

impl Drop for WatcherRegistration {
    fn drop(&mut self) {
        // The registry's lock must be released before the watchers drop, which may panic!
        let Some(watchers) = self
            .registry
            .take()
            .and_then(|registry| registry.close(Registrations::Abandoned))
        else {
            return;
        };

        let actor_id = self.actor_id;
        if thread::panicking() {
            error!(%actor_id, "actor task unwound without terminating, watchers not signaled");
        } else {
            debug!(%actor_id, "actor task dropped without terminating, watchers not signaled");
        }
        for watcher in watchers {
            drop_containing_panic(actor_id, "watcher failed to drop", watcher);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Closed {
    Terminated,
    Abandoned,
}

pub(crate) struct Watcher {
    watcher_id: ActorId,
    terminated_handler: Arc<dyn TerminatedHandler>,
}

impl Watcher {
    pub(crate) fn new(watcher_id: ActorId, terminated_handler: Arc<dyn TerminatedHandler>) -> Self {
        Self {
            watcher_id,
            terminated_handler,
        }
    }

    pub(crate) fn watcher_id(&self) -> ActorId {
        self.watcher_id
    }

    pub(crate) fn handle_terminated(&self, actor_id: ActorId) -> Result<(), ActorTerminated> {
        self.terminated_handler.handle_terminated(actor_id)
    }
}

pub(crate) trait TerminatedHandler
where
    Self: Send + Sync,
{
    fn handle_terminated(&self, actor_id: ActorId) -> Result<(), ActorTerminated>;
}

#[derive(Debug, Error)]
#[error("actor terminated")]
pub(crate) struct ActorTerminated;

enum Registrations {
    Open(HashMap<ActorId, Watcher>),
    Terminated,
    Abandoned,
}

#[cfg(test)]
mod tests {
    use crate::{
        ActorId,
        watch::{ActorTerminated, Closed, TerminatedHandler, Watcher, WatcherRegistry},
    };
    use std::{
        panic::{AssertUnwindSafe, catch_unwind},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering::SeqCst},
        },
    };

    /// Registering the same watcher twice signals once: a terminated signal only names the
    /// terminated actor, hence a second one would carry nothing.
    #[test]
    fn adding_a_watcher_twice_registers_once() {
        let (registry, watchers) = WatcherRegistry::new(ActorId::new());

        let watcher_id = ActorId::new();
        for _ in 0..3 {
            assert!(registry.add(watcher(watcher_id)).is_ok());
        }

        assert_eq!(watchers.close().len(), 1);
    }

    /// Removing a watcher deregisters it, so no terminated signal is sent to it and no reference
    /// to it is held anymore.
    #[test]
    fn removing_a_watcher_deregisters_it() {
        let (registry, watchers) = WatcherRegistry::new(ActorId::new());

        let watcher_id = ActorId::new();
        assert!(registry.add(watcher(watcher_id)).is_ok());
        registry.remove(watcher_id);

        assert!(watchers.close().is_empty());
    }

    /// Removing after registration has been closed has no effect, in particular it must not
    /// reopen registration.
    #[test]
    fn removing_after_take_is_a_noop() {
        let (registry, watchers) = WatcherRegistry::new(ActorId::new());

        let watcher_id = ActorId::new();
        assert!(registry.add(watcher(watcher_id)).is_ok());
        assert_eq!(watchers.close().len(), 1);

        registry.remove(watcher_id);

        assert_eq!(registry.add(watcher(watcher_id)), Err(Closed::Terminated));
    }

    /// A registration dropped without being closed abandons the registry: a later watcher is
    /// refused as abandoned, not as terminated, so it gets no terminated signal.
    #[test]
    fn a_dropped_registration_abandons_the_registry() {
        let (registry, watchers) = WatcherRegistry::new(ActorId::new());

        drop(watchers);

        assert_eq!(
            registry.add(watcher(ActorId::new())),
            Err(Closed::Abandoned)
        );
    }

    /// Abandoning drops the registered watchers without signaling them.
    #[test]
    fn abandoning_drops_the_watchers_unsignaled() {
        let (registry, watchers) = WatcherRegistry::new(ActorId::new());
        let probe = Arc::new(Probe::default());
        assert!(
            registry
                .add(Watcher::new(ActorId::new(), probe.clone()))
                .is_ok()
        );

        drop(watchers);

        assert!(
            !probe.signaled.load(SeqCst),
            "an abandoned watcher was signaled"
        );
        assert_eq!(Arc::strong_count(&probe), 1, "the watcher was not dropped");
    }

    /// Closing marks the registry terminated for good: dropping the closed registration
    /// afterwards does not turn it into an abandoned one.
    #[test]
    fn a_closed_registration_stays_terminated_when_dropped() {
        let (registry, watchers) = WatcherRegistry::new(ActorId::new());
        assert!(registry.add(watcher(ActorId::new())).is_ok());

        assert_eq!(watchers.close().len(), 1);

        assert_eq!(
            registry.add(watcher(ActorId::new())),
            Err(Closed::Terminated)
        );
    }

    /// A watcher whose destructor panics while the registry is abandoned does not keep the other
    /// watchers from being dropped.
    #[test]
    fn a_panicking_watcher_destructor_does_not_stop_abandoning() {
        let (registry, watchers) = WatcherRegistry::new(ActorId::new());
        let probes = [Arc::new(Probe::default()), Arc::new(Probe::default())];
        assert!(
            registry
                .add(Watcher::new(ActorId::new(), probes[0].clone()))
                .is_ok()
        );
        assert!(
            registry
                .add(Watcher::new(ActorId::new(), Arc::new(PanicOnDrop)))
                .is_ok()
        );
        assert!(
            registry
                .add(Watcher::new(ActorId::new(), probes[1].clone()))
                .is_ok()
        );

        drop(watchers);

        for probe in probes {
            assert_eq!(Arc::strong_count(&probe), 1, "a watcher was not dropped");
        }
    }

    /// A panic while the registry's lock is held, here in the destructor of a removed watcher's
    /// handler, poisons the lock but does not disable the registry: adding and closing still work.
    #[test]
    fn a_panic_under_the_lock_does_not_disable_the_registry() {
        let (registry, watchers) = WatcherRegistry::new(ActorId::new());

        let panicking_id = ActorId::new();
        assert!(
            registry
                .add(Watcher::new(panicking_id, Arc::new(PanicOnDrop)))
                .is_ok()
        );
        assert!(catch_unwind(AssertUnwindSafe(|| registry.remove(panicking_id))).is_err());

        let watcher_id = ActorId::new();
        assert!(registry.add(watcher(watcher_id)).is_ok());
        assert_eq!(watchers.close().len(), 1);
    }

    fn watcher(watcher_id: ActorId) -> Watcher {
        Watcher::new(watcher_id, Arc::new(Discard))
    }

    struct Discard;

    impl TerminatedHandler for Discard {
        fn handle_terminated(&self, _actor_id: ActorId) -> Result<(), ActorTerminated> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct Probe {
        signaled: AtomicBool,
    }

    impl TerminatedHandler for Probe {
        fn handle_terminated(&self, _actor_id: ActorId) -> Result<(), ActorTerminated> {
            self.signaled.store(true, SeqCst);
            Ok(())
        }
    }

    struct PanicOnDrop;

    impl TerminatedHandler for PanicOnDrop {
        fn handle_terminated(&self, _actor_id: ActorId) -> Result<(), ActorTerminated> {
            Ok(())
        }
    }

    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("the handler's destructor panics on purpose");
        }
    }
}
