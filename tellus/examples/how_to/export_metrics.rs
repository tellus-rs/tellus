//! How-to example for exporting metrics with the `metrics` feature: a Prometheus recorder records
//! what tellus measures while a counter fails once and restarts, and a tell to the stopped counter
//! becomes a dead letter. The recorded samples are printed to stdout in the Prometheus text format,
//! without the exporter's `# HELP` and `# TYPE` lines.
//!
//! tellus logs the failure and the dead letter to stderr; the log level is configured via
//! `RUST_LOG`, e.g. `RUST_LOG=tellus=debug cargo run --quiet -p tellus --features metrics
//! --example how_to_export_metrics`.

use anyhow::Context;
use metrics_exporter_prometheus::PrometheusBuilder;
use std::{io, num::NonZeroU32, time::Duration};
use tellus::{
    Actor, ActorConfig, ActorContext, ActorSystem, Control, Incoming, ReplyTo, RestartPolicy,
    SupervisionStrategy, Unstashed, Untimed,
};
use thiserror::Error;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

const MAX_RESTARTS: NonZeroU32 = NonZeroU32::new(3).expect("3 is not zero");

// ANCHOR: main
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();

    // A metric registered before the recorder is installed stays bound to the no-op recorder!
    let recorder = PrometheusBuilder::new()
        .install_recorder()
        .context("installing the Prometheus recorder")?;

    let config = ActorConfig::default().with_supervision_strategy(SupervisionStrategy::Restart(
        RestartPolicy::new(MAX_RESTARTS),
    ));
    let system = ActorSystem::with_config(Counter, config);
    let counter = system.root().clone();

    counter.tell(CounterMessage::Increment);
    counter.tell(CounterMessage::Fail);
    counter.tell(CounterMessage::Increment);
    let count = counter
        .ask(Duration::from_secs(5), CounterMessage::Get)
        .await
        .context("asking for the count")?;
    println!("Count after the restart: {count}");

    system.stop();
    system
        .terminated()
        .await
        .context("awaiting the counter's termination")?;
    counter.tell(CounterMessage::Increment);

    let rendered = recorder.render();
    let mut samples = rendered
        .lines()
        .filter(|line| line.starts_with("tellus_"))
        .collect::<Vec<_>>();
    samples.sort();
    for sample in samples {
        println!("{sample}");
    }
    Ok(())
}
// ANCHOR_END: main

fn init_tracing() {
    tracing_subscriber::registry()
        .with(EnvFilter::from_default_env())
        .with(fmt::layer().with_writer(io::stderr))
        .init();
}

// ANCHOR: counter
struct Counter;

impl Actor for Counter {
    type Message = CounterMessage;
    type State = u64;
    type Error = CounterError;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, _: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        Ok(0)
    }

    fn receive(
        &self,
        _: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        count: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        let Incoming::Message(message) = incoming else {
            unreachable!("the counter watches no actor, hence never gets a terminated signal")
        };

        match message {
            CounterMessage::Increment => Ok(Control::Continue(count + 1)),
            CounterMessage::Fail => Err(CounterError),
            CounterMessage::Get(reply_to) => {
                reply_to.reply(count);
                Ok(Control::Continue(count))
            }
        }
    }
}

enum CounterMessage {
    Increment,
    Fail,
    Get(ReplyTo<u64>),
}

#[derive(Debug, Error)]
#[error("asked to fail")]
struct CounterError;
// ANCHOR_END: counter
