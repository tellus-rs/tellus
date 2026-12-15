//! How-to example for tracing messages across nodes with the `cluster-dev` and `traces` features.
//! The first node asks a pricer on the second node inside a checkout span. The request carries the
//! checkout's trace over the wire, so the pricer's `receive` span on the second node continues it,
//! its parent marked remote.
//!
//! Each node collects its finished spans and prints them as one line each, the second node before
//! the first, which prints only once the second has exited. Within a node the lines are in the
//! order the spans finished. tellus logs to stderr, configured via `RUST_LOG`, e.g.
//! `RUST_LOG=tellus=debug cargo run --quiet -p tellus --features cluster-dev,traces --example
//! how_to_trace_messages_across_nodes`.

use anyhow::Context;
use opentelemetry::trace::TracerProvider;
use opentelemetry_sdk::{
    error::OTelSdkResult,
    trace::{SdkTracerProvider, SpanData, SpanExporter},
};
use serde::{Deserialize, Serialize};
use std::{
    env, io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{Arc, Mutex},
    time::Duration,
};
use tellus::{
    Actor, ActorContext, ActorRef, ActorSystem, Control, Incoming, ReplyTo, Unstashed, Untimed,
    cluster::{
        self, BootstrapConfig, EndpointConfig, FixedSeeds, Key, Manifest, Schema, receptionist,
        transport::QuicTransport,
    },
};
use tokio::{
    process::{self, Child},
    time::{sleep, timeout},
};
use tracing::{Instrument, info_span, instrument, level_filters::LevelFilter};
use tracing_subscriber::{EnvFilter, Layer, fmt, layer::SubscriberExt, util::SubscriberInitExt};

const SECOND_NODE_ARG: &str = "second-node";
const PRICER_KEY: &str = "pricer";
const BOOTSTRAP_TIMEOUT: Duration = Duration::from_secs(20);
const FIND_TIMEOUT: Duration = Duration::from_secs(10);
const FIND_POLL_INTERVAL: Duration = Duration::from_millis(100);
const ASK_TIMEOUT: Duration = Duration::from_secs(5);
const ASKED_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

// ANCHOR: main
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match env::args().nth(1).as_deref() {
        Some(SECOND_NODE_ARG) => second_node().await,
        _ => first_node().await,
    }
}
// ANCHOR_END: main

// ANCHOR: first-node
async fn first_node() -> anyhow::Result<()> {
    let (provider, span_lines) = init_tracing("first");
    let addrs = free_addrs(2)?;
    let mut second_node = spawn_second_node(addrs[1], &addrs)?;
    start_endpoint(addrs[0])?;
    bootstrap(addrs.clone()).await?;

    let pricer = find_pricer(addrs[1]).await?;
    // An ask sends its request when polled, so the future runs inside the checkout span.
    let total = pricer
        .ask(ASK_TIMEOUT, |reply_to| Price {
            items: vec![3, 4, 5],
            reply_to,
        })
        .instrument(info_span!("checkout"))
        .await
        .context("asking the pricer")?;

    let status = timeout(EXIT_TIMEOUT, second_node.wait())
        .await
        .context("the second node did not exit within the timeout")?
        .context("awaiting the second node's exit")?;
    anyhow::ensure!(status.success(), "the second node failed: {status}");

    provider.shutdown().context("flushing the spans")?;
    print_span_lines(&span_lines);
    println!("Total: {total}");
    Ok(())
}
// ANCHOR_END: first-node

// ANCHOR: second-node
async fn second_node() -> anyhow::Result<()> {
    let (provider, span_lines) = init_tracing("second");
    let (addr, seeds) = node_args()?;
    start_endpoint(addr)?;
    let pricer = ActorSystem::new(Pricer);
    cluster::register(&Key::new(PRICER_KEY), pricer.root()).context("registering the pricer")?;
    bootstrap(seeds).await?;

    let departure = timeout(ASKED_TIMEOUT, cluster::leave_on_terminated(pricer))
        .await
        .context("not asked within the timeout")?
        .context("leaving the cluster")?;
    anyhow::ensure!(
        departure.is_acknowledged(),
        "departure not acknowledged by {:?}, timed out for {:?}, {:?} left as well",
        departure.unacknowledged(),
        departure.timed_out(),
        departure.departed()
    );

    provider.shutdown().context("flushing the spans")?;
    print_span_lines(&span_lines);
    Ok(())
}
// ANCHOR_END: second-node

// ANCHOR: tracing-setup
/// The OpenTelemetry layer has a filter of its own, so `RUST_LOG` decides over the log lines only.
fn init_tracing(node: &'static str) -> (SdkTracerProvider, SpanLines) {
    let span_lines = SpanLines::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(SpanLineExporter {
            node,
            span_lines: span_lines.clone(),
        })
        .build();
    let traces_layer = tracing_opentelemetry::layer()
        .with_tracer(provider.tracer("how-to"))
        .with_filter(LevelFilter::INFO);
    tracing_subscriber::registry()
        .with(
            fmt::layer()
                .json()
                .flatten_event(true)
                .with_writer(io::stderr)
                .with_filter(EnvFilter::from_default_env()),
        )
        .with(traces_layer)
        .init();
    (provider, span_lines)
}
// ANCHOR_END: tracing-setup

fn print_span_lines(span_lines: &SpanLines) {
    let span_lines = span_lines
        .lock()
        .expect("no exporter panics holding the lock");
    for line in span_lines.iter() {
        println!("{line}");
    }
}

async fn find_pricer(addr: SocketAddr) -> anyhow::Result<ActorRef<Price>> {
    let find = async {
        loop {
            let pricers = receptionist::lookup_at(&Key::new(PRICER_KEY), addr)
                .context("looking up the pricer")?;
            match pricers.into_iter().next() {
                Some(pricer) => return anyhow::Ok(pricer),
                None => sleep(FIND_POLL_INTERVAL).await,
            }
        }
    };
    timeout(FIND_TIMEOUT, find)
        .await
        .context("no pricer registered within the timeout")?
}

// ANCHOR: pricer
struct Pricer;

impl Actor for Pricer {
    type Message = Price;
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
        _: Self::State,
    ) -> Result<Control<Self::State>, Self::Error> {
        let Incoming::Message(Price { items, reply_to }) = incoming else {
            unreachable!("the pricer watches no actor, hence never gets a terminated signal")
        };

        reply_to.reply(total(&items));
        Ok(Control::Stop)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Price {
    items: Vec<u64>,
    reply_to: ReplyTo<u64>,
}

impl Schema for Price {}

impl Manifest for Price {
    const MANIFEST: &'static str = "price";
}

#[instrument]
fn total(items: &[u64]) -> u64 {
    items.iter().sum()
}
// ANCHOR_END: pricer

// ANCHOR: exporter
type SpanLines = Arc<Mutex<Vec<String>>>;

/// Collects every finished span as one line naming its node, trace, ID and parent.
#[derive(Debug)]
struct SpanLineExporter {
    node: &'static str,
    span_lines: SpanLines,
}

impl SpanExporter for SpanLineExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let mut span_lines = self
            .span_lines
            .lock()
            .expect("no exporter panics holding the lock");
        for span in batch {
            span_lines.push(format!(
                "node={} span={} trace={} id={} parent={} remote={}",
                self.node,
                span.name,
                span.span_context.trace_id(),
                span.span_context.span_id(),
                span.parent_span_id,
                span.parent_span_is_remote,
            ));
        }
        Ok(())
    }
}
// ANCHOR_END: exporter

// ANCHOR: start-endpoint
fn start_endpoint(addr: SocketAddr) -> anyhow::Result<()> {
    let transport = QuicTransport::dev(addr).context("dev QUIC transport")?;
    cluster::start_endpoint(EndpointConfig::new(addr), transport).context("remoting endpoint")
}
// ANCHOR_END: start-endpoint

async fn bootstrap(seeds: Vec<SocketAddr>) -> anyhow::Result<()> {
    timeout(
        BOOTSTRAP_TIMEOUT,
        cluster::bootstrap(FixedSeeds::new(seeds)?, BootstrapConfig::new()),
    )
    .await
    .context("no cluster within the timeout")?
    .context("bootstrapping the cluster")
}

fn node_args() -> anyhow::Result<(SocketAddr, Vec<SocketAddr>)> {
    let addr = env::args()
        .nth(2)
        .context("node address argument")?
        .parse()
        .context("node address")?;
    let seeds = env::args()
        .skip(3)
        .map(|seed| seed.parse().context("seed address"))
        .collect::<anyhow::Result<_>>()?;
    Ok((addr, seeds))
}

fn free_addrs(count: usize) -> anyhow::Result<Vec<SocketAddr>> {
    // Every socket stays bound until the last address is read, else a port could repeat!
    let sockets = (0..count)
        .map(|_| UdpSocket::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))))
        .collect::<Result<Vec<_>, _>>()
        .context("binding free loopback ports")?;
    sockets
        .iter()
        .map(|socket| socket.local_addr().context("free local address"))
        .collect()
}

fn spawn_second_node(addr: SocketAddr, seeds: &[SocketAddr]) -> anyhow::Result<Child> {
    process::Command::new(env::current_exe()?)
        .arg(SECOND_NODE_ARG)
        .arg(addr.to_string())
        .args(seeds.iter().map(SocketAddr::to_string))
        .kill_on_drop(true)
        .spawn()
        .context("spawning the second node process")
}
