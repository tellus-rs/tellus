//! Records the metrics of a test binary into one global registry which, unlike a draining
//! snapshot, keeps every value, so tests running in parallel or one after another can read their
//! own series at any time. A test finds its series by labels of its own, or compares a value before
//! and after.

use metrics::{
    Counter, Gauge, Histogram, Key, KeyName, Label, Metadata, Recorder, SharedString, Unit,
};
use metrics_util::registry::{AtomicStorage, Registry};
use std::sync::{Arc, OnceLock, atomic::Ordering::SeqCst};

/// Installs the global recorder, unless it is installed already. Every test calls it before it
/// spawns an actor or starts an endpoint, since a handle registered before stays a no-op.
pub fn install() {
    registry();
}

pub fn counter(name: &'static str, labels: &[(&'static str, &'static str)]) -> u64 {
    registry()
        .get_counter(&key(name, labels))
        .map_or(0, |counter| counter.load(SeqCst))
}

/// The value of the counter `name` with these labels, `None` unless it has been registered.
#[allow(dead_code)]
pub fn registered_counter(
    name: &'static str,
    labels: &[(&'static str, &'static str)],
) -> Option<u64> {
    registry()
        .get_counter(&key(name, labels))
        .map(|counter| counter.load(SeqCst))
}

/// The sum of every series of the counter `name`, whatever its labels.
#[allow(dead_code)]
pub fn counter_total(name: &'static str) -> u64 {
    registry()
        .get_counter_handles()
        .into_iter()
        .filter(|(key, _)| key.name() == name)
        .map(|(_, counter)| counter.load(SeqCst))
        .sum()
}

pub fn gauge(name: &'static str, labels: &[(&'static str, &'static str)]) -> f64 {
    registry()
        .get_gauge(&key(name, labels))
        .map_or(0.0, |gauge| f64::from_bits(gauge.load(SeqCst)))
}

/// Whether the gauge `name` has ever been registered with these labels.
#[allow(dead_code)]
pub fn gauge_registered(name: &'static str, labels: &[(&'static str, &'static str)]) -> bool {
    registry().get_gauge(&key(name, labels)).is_some()
}

#[allow(dead_code)]
pub fn samples(name: &'static str, labels: &[(&'static str, &'static str)]) -> usize {
    registry()
        .get_histogram(&key(name, labels))
        .map_or(0, |histogram| histogram.data().len())
}

struct Probe(Arc<Registry<Key, AtomicStorage>>);

impl Recorder for Probe {
    fn describe_counter(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn describe_gauge(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn describe_histogram(&self, _: KeyName, _: Option<Unit>, _: SharedString) {}

    fn register_counter(&self, key: &Key, _: &Metadata<'_>) -> Counter {
        self.0
            .get_or_create_counter(key, |counter| Counter::from_arc(counter.clone()))
    }

    fn register_gauge(&self, key: &Key, _: &Metadata<'_>) -> Gauge {
        self.0
            .get_or_create_gauge(key, |gauge| Gauge::from_arc(gauge.clone()))
    }

    fn register_histogram(&self, key: &Key, _: &Metadata<'_>) -> Histogram {
        self.0
            .get_or_create_histogram(key, |histogram| Histogram::from_arc(histogram.clone()))
    }
}

fn registry() -> &'static Registry<Key, AtomicStorage> {
    static REGISTRY: OnceLock<Arc<Registry<Key, AtomicStorage>>> = OnceLock::new();

    REGISTRY.get_or_init(|| {
        let registry = Arc::new(Registry::atomic());
        metrics::set_global_recorder(Probe(registry.clone()))
            .expect("no other recorder is installed");
        registry
    })
}

fn key(name: &'static str, labels: &[(&'static str, &'static str)]) -> Key {
    let labels = labels
        .iter()
        .map(|(key, value)| Label::new(*key, *value))
        .collect::<Vec<_>>();
    Key::from_parts(name, labels)
}
