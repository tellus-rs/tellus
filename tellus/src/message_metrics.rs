use metrics::{Counter, Histogram, counter, histogram};
use std::{any, time::Instant};

pub(crate) struct MessageMetrics {
    received: Counter,
    duration: Histogram,
}

impl MessageMetrics {
    pub(crate) fn new<A>(_actor: &A) -> Self {
        let actor = any::type_name::<A>();
        Self {
            received: counter!("tellus_messages_received", "actor" => actor),
            duration: histogram!("tellus_message_duration_seconds", "actor" => actor),
        }
    }

    pub(crate) fn measure<F, T>(&self, f: F) -> T
    where
        F: FnOnce() -> T,
    {
        let start = Instant::now();
        let output = f();
        self.duration.record(start.elapsed());
        self.received.increment(1);
        output
    }
}
