#[cfg(feature = "metrics")]
use crate::metric::{DeadLetter, DeadLetterCounters, DeadLetterReason};
use crate::{
    ActorId, Incoming, MailboxCapacity,
    channel::{self, Receiver, Sender},
    quota::{CountedSendError, CountedSender, Full, Quota},
    traces::Trace,
    watch::{ActorTerminated, TerminatedHandler, WatcherRegistration, WatcherRegistry},
};
use std::sync::Arc;
use thiserror::Error;

/// Sending mailbox half.
pub(crate) struct MailboxHandle<M> {
    incoming_tx: CountedSender<Envelope<M>, Sender<Envelope<M>>>,
    watcher_registry: WatcherRegistry,
    #[cfg(feature = "metrics")]
    dead_letter_counters: Arc<DeadLetterCounters>,
}

impl<M> MailboxHandle<M> {
    pub(crate) fn try_send_message(&self, message: M, trace: Trace) -> Result<(), SendError> {
        self.incoming_tx
            .try_send_counted(Envelope::message(message, trace))?;

        Ok(())
    }

    pub(crate) fn try_send_forced_message(
        &self,
        message: M,
        trace: Trace,
    ) -> Result<(), SendError> {
        self.incoming_tx
            .try_send_forced(Envelope::message(message, trace))
            .map_err(|_| ActorTerminated)?;

        Ok(())
    }

    pub(crate) fn watcher_registry(&self) -> &WatcherRegistry {
        &self.watcher_registry
    }

    pub(crate) fn queued(&self) -> usize {
        self.incoming_tx.len()
    }

    #[cfg(feature = "metrics")]
    pub(crate) fn count_dead_letter(&self, reason: DeadLetter) {
        self.dead_letter_counters.count::<M>(reason);
    }

    pub(crate) fn terminated_handler(&self) -> Arc<dyn TerminatedHandler>
    where
        M: Send + 'static,
    {
        Arc::new(self.incoming_tx.clone())
    }
}

// A derived `Clone` would needlessly require `M: Clone`.
impl<M> Clone for MailboxHandle<M> {
    fn clone(&self) -> Self {
        Self {
            incoming_tx: self.incoming_tx.clone(),
            watcher_registry: self.watcher_registry.clone(),
            #[cfg(feature = "metrics")]
            dead_letter_counters: self.dead_letter_counters.clone(),
        }
    }
}

/// Receiving mailbox half.
pub(crate) struct Mailbox<M> {
    incoming_rx: Receiver<Envelope<M>>,
    watcher_registration: WatcherRegistration,
    quota: Quota,
}

impl<M> Mailbox<M> {
    /// `&mut self` to enforce one consumer per mailbox.
    #[cfg_attr(feature = "hotpath", hotpath::measure)]
    #[inline(always)]
    pub(crate) async fn recv(&mut self) -> Option<Envelope<M>> {
        let envelope = self.incoming_rx.recv().await?;
        if matches!(envelope.incoming, Incoming::Message(_)) {
            self.quota.unreserve();
        }
        Some(envelope)
    }

    #[cfg(feature = "test-util")]
    pub(crate) fn try_recv(&mut self) -> Option<Envelope<M>> {
        let envelope = self.incoming_rx.try_recv()?;
        if matches!(envelope.incoming, Incoming::Message(_)) {
            self.quota.unreserve();
        }
        Some(envelope)
    }

    pub(crate) fn split(self) -> (Receiver<Envelope<M>>, WatcherRegistration) {
        (self.incoming_rx, self.watcher_registration)
    }
}

#[derive(Debug)]
pub(crate) struct Envelope<M> {
    pub(crate) incoming: Incoming<M>,
    pub(crate) trace: Trace,
}

impl<M> Envelope<M> {
    pub(crate) fn message(message: M, trace: Trace) -> Self {
        Self {
            incoming: Incoming::Message(message),
            trace,
        }
    }

    pub(crate) fn terminated(actor_id: ActorId) -> Self {
        Self {
            incoming: Incoming::Terminated(actor_id),
            trace: Trace::default(),
        }
    }
}

#[derive(Debug, Error)]
pub(crate) enum SendError {
    #[error("mailbox full")]
    MailboxFull(#[from] Full),

    #[error(transparent)]
    ActorTerminated(#[from] ActorTerminated),
}

#[cfg(feature = "metrics")]
impl DeadLetterReason for SendError {
    fn dead_letter_reason(&self) -> DeadLetter {
        match self {
            Self::MailboxFull(_) => DeadLetter::MailboxFull,
            Self::ActorTerminated(_) => DeadLetter::Terminated,
        }
    }
}

impl From<CountedSendError> for SendError {
    fn from(error: CountedSendError) -> Self {
        match error {
            CountedSendError::Full(full) => Self::MailboxFull(full),
            CountedSendError::Disconnected(_) => Self::ActorTerminated(ActorTerminated),
        }
    }
}

pub(crate) fn make_mailbox<M>(
    actor_id: ActorId,
    mailbox_capacity: MailboxCapacity,
) -> (MailboxHandle<M>, Mailbox<M>) {
    let (incoming_tx, incoming_rx) = channel::make_channel();

    let quota = match mailbox_capacity {
        MailboxCapacity::Unbounded => Quota::unbounded(),
        MailboxCapacity::Bounded(capacity) => Quota::bounded(capacity),
    };
    let (watcher_registry, watcher_registration) = WatcherRegistry::new(actor_id);

    let mailbox_handle = MailboxHandle {
        incoming_tx: CountedSender::new(incoming_tx, quota.clone()),
        watcher_registry,
        #[cfg(feature = "metrics")]
        dead_letter_counters: Arc::default(),
    };
    let mailbox = Mailbox {
        incoming_rx,
        watcher_registration,
        quota,
    };

    (mailbox_handle, mailbox)
}

#[cfg(test)]
mod tests {
    use crate::{
        ActorId, Incoming, MailboxCapacity,
        mailbox::{SendError, make_mailbox},
        traces::Trace,
        watch::Watcher,
    };
    use std::{assert_matches, num::NonZeroUsize, time::Duration};
    use tokio::time::timeout;

    #[test]
    fn bounded_rejects_beyond_capacity() {
        let (mailbox_handle, _mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Bounded(NonZeroUsize::MIN));

        assert!(
            mailbox_handle
                .try_send_message((), Trace::default())
                .is_ok()
        );
        assert_matches!(
            mailbox_handle.try_send_message((), Trace::default()),
            Err(SendError::MailboxFull(_))
        );
    }

    /// A bounded mailbox which is full when the actor terminates reports the termination, not the
    /// full mailbox, as the reason for a rejected send.
    #[test]
    fn terminated_overrides_full() {
        let (mailbox_handle, mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Bounded(NonZeroUsize::MIN));

        assert!(
            mailbox_handle
                .try_send_message((), Trace::default())
                .is_ok()
        );
        drop(mailbox);

        assert_matches!(
            mailbox_handle.try_send_message((), Trace::default()),
            Err(SendError::ActorTerminated(_))
        );
    }

    /// Splitting the mailbox already fails sends as terminated while registration stays open, so
    /// termination can reject senders early yet signal its watchers last.
    #[test]
    fn splitting_disconnects_senders_but_keeps_registration_open() {
        let (mailbox_handle, mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Bounded(NonZeroUsize::MIN));
        assert!(
            mailbox_handle
                .try_send_message((), Trace::default())
                .is_ok()
        );

        let (incoming_rx, watcher_registration) = mailbox.split();
        drop(incoming_rx);

        assert_matches!(
            mailbox_handle.try_send_message((), Trace::default()),
            Err(SendError::ActorTerminated(_))
        );

        let watcher = Watcher::new(ActorId::new(), mailbox_handle.terminated_handler());
        assert!(mailbox_handle.watcher_registry().add(watcher).is_ok());
        assert_eq!(watcher_registration.close().len(), 1);
    }

    #[tokio::test]
    async fn receiving_a_message_frees_capacity() {
        let (mailbox_handle, mut mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Bounded(NonZeroUsize::MIN));

        assert!(
            mailbox_handle
                .try_send_message((), Trace::default())
                .is_ok()
        );
        assert!(mailbox.recv().await.is_some());
        assert!(
            mailbox_handle
                .try_send_message((), Trace::default())
                .is_ok()
        );
    }

    #[test]
    fn watching_ignores_capacity() {
        let (mailbox_handle, _mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Bounded(NonZeroUsize::MIN));

        assert!(
            mailbox_handle
                .try_send_message((), Trace::default())
                .is_ok()
        );

        let watcher = Watcher::new(ActorId::new(), mailbox_handle.terminated_handler());
        assert!(mailbox_handle.watcher_registry().add(watcher).is_ok());
    }

    #[tokio::test]
    async fn recv_drains_queued_messages_before_ending() {
        let (mailbox_handle, mut mailbox) =
            make_mailbox::<u32>(ActorId::new(), MailboxCapacity::Unbounded);

        assert!(mailbox_handle.try_send_message(1, Trace::default()).is_ok());
        assert!(mailbox_handle.try_send_message(2, Trace::default()).is_ok());
        drop(mailbox_handle);

        assert_matches!(
            mailbox.recv().await.map(|envelope| envelope.incoming),
            Some(Incoming::Message(1))
        );
        assert_matches!(
            mailbox.recv().await.map(|envelope| envelope.incoming),
            Some(Incoming::Message(2))
        );
        assert!(mailbox.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn recv_ends_only_once_every_handle_is_dropped() {
        let (mailbox_handle, mut mailbox) =
            make_mailbox::<u32>(ActorId::new(), MailboxCapacity::Unbounded);
        let clone = mailbox_handle.clone();
        drop(mailbox_handle);

        assert!(
            timeout(Duration::from_secs(5), mailbox.recv())
                .await
                .is_err()
        );

        drop(clone);
        assert!(mailbox.recv().await.is_none());
    }

    #[test]
    fn clones_share_one_capacity() {
        let (mailbox_handle, _mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Bounded(NonZeroUsize::MIN));
        let clone = mailbox_handle.clone();

        assert!(
            mailbox_handle
                .try_send_message((), Trace::default())
                .is_ok()
        );
        assert_matches!(
            clone.try_send_message((), Trace::default()),
            Err(SendError::MailboxFull(_))
        );
    }

    /// Cloning a handle shares the watcher registration as well as the capacity: a watcher
    /// registered through a clone is taken by the receiving half, hence signaled at termination.
    #[test]
    fn clones_share_one_watcher_registry() {
        let (mailbox_handle, mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Unbounded);
        let clone = mailbox_handle.clone();

        let watcher = Watcher::new(ActorId::new(), mailbox_handle.terminated_handler());
        assert!(clone.watcher_registry().add(watcher).is_ok());

        assert_eq!(mailbox.split().1.close().len(), 1);
    }

    /// A send to a terminated actor reports the termination rather than a full mailbox, also when
    /// capacity is still available: that is the reserve-then-send path, whereas
    /// `terminated_overrides_full` covers the one where the quota is already exhausted.
    #[test]
    fn terminated_with_spare_capacity() {
        let capacity = NonZeroUsize::new(2).expect("2 is not zero");
        let (mailbox_handle, mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Bounded(capacity));

        drop(mailbox);

        for _ in 0..2 * capacity.get() {
            assert_matches!(
                mailbox_handle.try_send_message((), Trace::default()),
                Err(SendError::ActorTerminated(_))
            );
        }
    }

    #[tokio::test]
    async fn terminated_signals_ignore_capacity() {
        let (mailbox_handle, mut mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Bounded(NonZeroUsize::MIN));
        let terminated_handler = mailbox_handle.terminated_handler();

        assert!(
            mailbox_handle
                .try_send_message((), Trace::default())
                .is_ok()
        );
        assert!(terminated_handler.handle_terminated(ActorId::new()).is_ok());

        assert_matches!(
            mailbox.recv().await.map(|envelope| envelope.incoming),
            Some(Incoming::Message(_))
        );
        assert_matches!(
            mailbox.recv().await.map(|envelope| envelope.incoming),
            Some(Incoming::Terminated(_))
        );

        assert!(
            mailbox_handle
                .try_send_message((), Trace::default())
                .is_ok()
        );
        assert_matches!(
            mailbox_handle.try_send_message((), Trace::default()),
            Err(SendError::MailboxFull(_))
        );
    }

    /// A watcher delivers the terminated signal into the watching actor's mailbox and reports an
    /// error once that mailbox is gone, i.e. the watching actor itself has terminated.
    #[tokio::test]
    async fn watcher_sends_terminated_into_watching_mailbox() {
        let (mailbox_handle, mut mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Unbounded);
        let watcher = Watcher::new(ActorId::new(), mailbox_handle.terminated_handler());

        let actor_id = ActorId::new();
        assert!(watcher.handle_terminated(actor_id).is_ok());
        assert_matches!(
            mailbox.recv().await.map(|envelope| envelope.incoming),
            Some(Incoming::Terminated(other)) if other == actor_id
        );

        drop(mailbox);
        assert!(watcher.handle_terminated(actor_id).is_err());
    }

    /// The depth counts every item still in the queue, a forced message and a terminated signal
    /// like a counted message, and goes down as items are received.
    #[tokio::test]
    async fn queued_is_the_number_of_items_in_the_queue() {
        let (mailbox_handle, mut mailbox) =
            make_mailbox::<()>(ActorId::new(), MailboxCapacity::Unbounded);
        assert_eq!(mailbox_handle.queued(), 0);

        assert!(
            mailbox_handle
                .try_send_message((), Trace::default())
                .is_ok()
        );
        assert!(
            mailbox_handle
                .try_send_forced_message((), Trace::default())
                .is_ok()
        );
        assert!(
            mailbox_handle
                .terminated_handler()
                .handle_terminated(ActorId::new())
                .is_ok()
        );
        assert_eq!(mailbox_handle.queued(), 3);

        assert!(mailbox.recv().await.is_some());
        assert_eq!(mailbox_handle.queued(), 2);

        assert!(mailbox.recv().await.is_some());
        assert!(mailbox.recv().await.is_some());
        assert_eq!(mailbox_handle.queued(), 0);
    }
}
