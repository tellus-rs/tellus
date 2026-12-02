//! Throughput of `tell` in a `traces` build, reported as messages per second, from a span of each
//! kind the trace lookup tells apart:
//!
//! - `exported`: a span the OpenTelemetry layer exports.
//! - `filtered`: a debug span below an exported one, kept by a log layer at debug and dropped by
//!   the OpenTelemetry layer at info.
//! - `logged`: a child of an info span with only a log layer installed, so no span has a trace.
//!
//! Only the sends are timed. The spans exist before the timed interval, every batch is told from
//! inside its span, and the actor drains the batch outside the timed interval. All of it runs on a
//! current-thread runtime, so sender and actor see the same thread-local subscriber.

use hotpath::criterion::{Config, Criterion, Throughput, criterion_group, criterion_main};
use opentelemetry::trace::TracerProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::{
    io,
    time::{Duration, Instant},
};
use tellus::{
    Actor, ActorContext, ActorRef, ActorSystem, Control, Incoming, ReplyTo, Unstashed, Untimed,
};
use tokio::runtime::{Builder, Runtime};
use tracing::{Dispatch, Span, debug_span, info_span, level_filters::LevelFilter};
use tracing_subscriber::{Layer, Registry, fmt, layer::SubscriberExt};

const BATCH: u64 = 1_000;
const TIMEOUT: Duration = Duration::from_secs(10);

fn tell(c: &mut Criterion) {
    let rt = Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the runtime builds");

    let mut group = c.benchmark_group("tell");
    group.throughput(Throughput::Elements(1));

    let provider = SdkTracerProvider::builder().build();
    let exporting = || {
        Registry::default()
            .with(
                fmt::layer()
                    .with_writer(io::sink)
                    .with_filter(LevelFilter::DEBUG),
            )
            .with(
                tracing_opentelemetry::layer()
                    .with_tracer(provider.tracer("tellus-bench"))
                    .with_filter(LevelFilter::INFO),
            )
    };

    let dispatch = Dispatch::new(exporting());
    tracing::dispatcher::with_default(&dispatch, || {
        let span = info_span!("exported");
        group.bench_function("exported", |b| {
            b.iter_custom(|iters| measure(&rt, &span, iters))
        });
    });

    let dispatch = Dispatch::new(exporting());
    tracing::dispatcher::with_default(&dispatch, || {
        let exported = info_span!("exported");
        let span = exported.in_scope(|| debug_span!("filtered"));
        group.bench_function("filtered", |b| {
            b.iter_custom(|iters| measure(&rt, &span, iters))
        });
    });

    let dispatch = Dispatch::new(
        Registry::default().with(
            fmt::layer()
                .with_writer(io::sink)
                .with_filter(LevelFilter::INFO),
        ),
    );
    tracing::dispatcher::with_default(&dispatch, || {
        let parent = info_span!("parent");
        let span = parent.in_scope(|| info_span!("logged"));
        group.bench_function("logged", |b| {
            b.iter_custom(|iters| measure(&rt, &span, iters))
        });
    });

    group.finish();
}

fn measure(rt: &Runtime, span: &Span, iters: u64) -> Duration {
    let _runtime = rt.enter();
    let system = ActorSystem::new(Sink);
    let root = system.root();

    let mut elapsed = Duration::ZERO;
    let mut remaining = iters;
    while remaining > 0 {
        let batch = remaining.min(BATCH);
        let start = Instant::now();
        span.in_scope(|| {
            for _ in 0..batch {
                root.tell(Message::Tick);
            }
        });
        elapsed += start.elapsed();
        drain(rt, root);
        remaining -= batch;
    }

    root.tell(Message::Stop);
    rt.block_on(system.terminated())
        .expect("the sink terminates");
    elapsed
}

fn drain(rt: &Runtime, root: &ActorRef<Message>) {
    rt.block_on(root.ask(TIMEOUT, Message::Drained))
        .expect("the sink drains the batch");
}

struct Sink;

enum Message {
    Tick,
    Drained(ReplyTo<()>),
    Stop,
}

impl Actor for Sink {
    type Message = Message;
    type Timers = Untimed;
    type Stash = Unstashed;
    type State = ();
    type Error = !;

    fn init(&self, _: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        Ok(())
    }

    fn receive(
        &self,
        _: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        match incoming {
            Incoming::Message(Message::Drained(reply_to)) => reply_to.reply(()),
            Incoming::Message(Message::Stop) => return Ok(Control::Stop),
            Incoming::Message(Message::Tick) | Incoming::Terminated(_) => {}
        }
        Ok(Control::Continue(state))
    }
}

criterion_group!(
    name = benches;
    config = Config::default()
        .sample_size(30)
        .noise_threshold(0.05)
        .warm_up_time(Duration::from_secs(3))
        .measurement_time(Duration::from_secs(10));
    targets = tell
);
criterion_main!(benches);
