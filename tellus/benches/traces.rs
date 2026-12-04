//! Throughput of `tell` and `pipe_to_self` in a `traces` build, from a span of each kind the trace
//! lookup tells apart:
//!
//! - `exported`: a span the OpenTelemetry layer records. Its SDK provider has no exporter, so the
//!   row measures span recording and trace propagation, not an export.
//! - `filtered`: a debug span below an exported one, kept by a log layer at debug and dropped by
//!   the OpenTelemetry layer at info.
//! - `logged`: a child of an info span with only a log layer installed, so no span has a trace.
//!
//! The group `tell` reports messages per second, timing the sends alone. The spans exist before the
//! timed interval, every batch is told from inside its span, and the actor drains the batch outside
//! the timed interval.
//!
//! The group `pipe` reports piped futures per second, for `exported` and `logged`. A batch is one
//! message, told from inside the span, whose `receive` pipes a batch of empty futures; the timed
//! interval runs until the actor has received every output and answered an ask saying so.
//!
//! All of it runs on a current-thread runtime, so sender, actor and piped futures see the same
//! thread-local subscriber.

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
    let rt = runtime();
    let provider = SdkTracerProvider::builder().build();

    let mut group = c.benchmark_group("tell");
    group.throughput(Throughput::Elements(1));

    tracing::dispatcher::with_default(&exporting(&provider), || {
        let span = info_span!("exported");
        group.bench_function("exported", |b| {
            b.iter_custom(|iters| measure_tell(&rt, &span, iters))
        });
    });

    tracing::dispatcher::with_default(&exporting(&provider), || {
        let exported = info_span!("exported");
        let span = exported.in_scope(|| debug_span!("filtered"));
        group.bench_function("filtered", |b| {
            b.iter_custom(|iters| measure_tell(&rt, &span, iters))
        });
    });

    tracing::dispatcher::with_default(&logging(), || {
        let parent = info_span!("parent");
        let span = parent.in_scope(|| info_span!("logged"));
        group.bench_function("logged", |b| {
            b.iter_custom(|iters| measure_tell(&rt, &span, iters))
        });
    });

    group.finish();
}

fn pipe(c: &mut Criterion) {
    let rt = runtime();
    let provider = SdkTracerProvider::builder().build();

    let mut group = c.benchmark_group("pipe");
    group.throughput(Throughput::Elements(1));

    tracing::dispatcher::with_default(&exporting(&provider), || {
        let span = info_span!("exported");
        group.bench_function("exported", |b| {
            b.iter_custom(|iters| measure_pipe(&rt, &span, iters))
        });
    });

    tracing::dispatcher::with_default(&logging(), || {
        let parent = info_span!("parent");
        let span = parent.in_scope(|| info_span!("logged"));
        group.bench_function("logged", |b| {
            b.iter_custom(|iters| measure_pipe(&rt, &span, iters))
        });
    });

    group.finish();
}

fn runtime() -> Runtime {
    Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("the runtime builds")
}

fn exporting(provider: &SdkTracerProvider) -> Dispatch {
    Dispatch::new(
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
            ),
    )
}

fn logging() -> Dispatch {
    Dispatch::new(
        Registry::default().with(
            fmt::layer()
                .with_writer(io::sink)
                .with_filter(LevelFilter::INFO),
        ),
    )
}

fn measure_tell(rt: &Runtime, span: &Span, iters: u64) -> Duration {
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

fn measure_pipe(rt: &Runtime, span: &Span, iters: u64) -> Duration {
    let _runtime = rt.enter();
    let system = ActorSystem::new(Piper);
    let root = system.root();

    let mut elapsed = Duration::ZERO;
    let mut remaining = iters;
    while remaining > 0 {
        let batch = remaining.min(BATCH);
        let start = Instant::now();
        span.in_scope(|| root.tell(PipeMessage::Burst(batch)));
        drained(rt, root);
        elapsed += start.elapsed();
        remaining -= batch;
    }

    root.tell(PipeMessage::Stop);
    rt.block_on(system.terminated())
        .expect("the piper terminates");
    elapsed
}

fn drain(rt: &Runtime, root: &ActorRef<Message>) {
    rt.block_on(root.ask(TIMEOUT, Message::Drained))
        .expect("the sink drains the batch");
}

fn drained(rt: &Runtime, root: &ActorRef<PipeMessage>) {
    rt.block_on(root.ask(TIMEOUT, PipeMessage::Drained))
        .expect("the piper receives every output");
}

struct Sink;

enum Message {
    Tick,
    Drained(ReplyTo<()>),
    Stop,
}

impl Actor for Sink {
    type Message = Message;
    type State = ();
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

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

struct Piper;

enum PipeMessage {
    Burst(u64),
    Piped,
    Drained(ReplyTo<()>),
    Stop,
}

#[derive(Default)]
struct Outputs {
    pending: u64,
    drained: Option<ReplyTo<()>>,
}

impl Actor for Piper {
    type Message = PipeMessage;
    type State = Outputs;
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, _: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        Ok(Outputs::default())
    }

    fn receive(
        &self,
        context: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        mut outputs: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        match incoming {
            Incoming::Message(PipeMessage::Burst(batch)) => {
                outputs.pending += batch;
                for _ in 0..batch {
                    context.pipe_to_self(async {}, |()| PipeMessage::Piped);
                }
            }

            Incoming::Message(PipeMessage::Piped) => {
                outputs.pending -= 1;
                if outputs.pending == 0
                    && let Some(reply_to) = outputs.drained.take()
                {
                    reply_to.reply(());
                }
            }

            Incoming::Message(PipeMessage::Drained(reply_to)) => {
                if outputs.pending == 0 {
                    reply_to.reply(());
                } else {
                    outputs.drained = Some(reply_to);
                }
            }

            Incoming::Message(PipeMessage::Stop) => return Ok(Control::Stop),

            Incoming::Terminated(_) => {}
        }
        Ok(Control::Continue(outputs))
    }
}

criterion_group!(
    name = benches;
    config = Config::default()
        .sample_size(30)
        .noise_threshold(0.05)
        .warm_up_time(Duration::from_secs(3))
        .measurement_time(Duration::from_secs(10));
    targets = tell, pipe
);
criterion_main!(benches);
