//! How-to example for tracing messages with the `traces` feature: a checkout asks a cart actor,
//! which forwards the request to a pricer child. tellus handles each message inside a span and
//! carries the sender's trace with it, so the checkout, the cart and the pricer form one trace,
//! which the OpenTelemetry stdout exporter prints. The pricer computes the total in a function with
//! `#[instrument]`, whose span is a child of the pricer's `receive` span.

use anyhow::Context;
use opentelemetry::trace::TracerProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;
use std::time::Duration;
use tellus::{
    Actor, ActorContext, ActorRef, ActorSystem, Control, Incoming, ReplyTo, Unstashed, Untimed,
};
use tracing::{Instrument, info_span, instrument};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

// ANCHOR: main
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // tellus reads the trace through this layer; without it the spans carry nothing.
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(opentelemetry_stdout::SpanExporter::default())
        .build();
    tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("how-to")))
        .init();

    let system = ActorSystem::new(Cart);

    // An ask sends its request when polled, so the future runs inside the checkout span.
    let total = system
        .root()
        .ask(Duration::from_secs(1), |reply_to| Price {
            items: vec![3, 4, 5],
            reply_to,
        })
        .instrument(info_span!("checkout"))
        .await
        .context("asking for the total")?;
    println!("Total: {total}");

    provider.shutdown().context("flushing the spans")?;
    Ok(())
}
// ANCHOR_END: main

// ANCHOR: actors
struct Cart;

impl Actor for Cart {
    type Message = Price;
    type State = ActorRef<Price>;
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, context: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        Ok(context.spawn(Pricer))
    }

    fn receive(
        &self,
        _context: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        pricer: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        // Told from within the cart's span, so the pricer's span becomes its child.
        if let Incoming::Message(price) = incoming {
            pricer.tell(price);
        }
        Ok(Control::Continue(pricer))
    }
}

struct Pricer;

impl Actor for Pricer {
    type Message = Price;
    type State = ();
    type Error = !;
    type Timers = Untimed;
    type Stash = Unstashed;

    fn init(&self, _context: &ActorContext<Self::Message>) -> Result<Self::State, Self::Error> {
        Ok(())
    }

    fn receive(
        &self,
        _context: &ActorContext<Self::Message>,
        incoming: Incoming<Self::Message>,
        state: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        if let Incoming::Message(Price { items, reply_to }) = incoming {
            reply_to.reply(total(&items));
        }
        Ok(Control::Continue(state))
    }
}

#[derive(Debug)]
struct Price {
    items: Vec<u64>,
    reply_to: ReplyTo<u64>,
}

#[instrument]
fn total(items: &[u64]) -> u64 {
    items.iter().sum()
}
// ANCHOR_END: actors
