#[cfg(feature = "serde")]
use crate::cluster::formation::FormationProviderConfig;
use crate::{
    cluster::{
        endpoint::{self, EndpointInner, FormError},
        formation::{
            Decision, Declined, FormationProvider, FormationProviderFactory, FormationView,
            Majority,
        },
        membership::{JoinRound, join_round},
    },
    timers,
};
use derive_more::Debug;
use error_ext::StdErrorExt;
#[cfg(feature = "serde")]
use jiff::fmt::serde::unsigned_duration::friendly;
use std::{
    collections::BTreeSet,
    error::Error,
    net::SocketAddr,
    num::NonZeroUsize,
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error as ThisError;
use tokio::{
    task,
    time::{self as tokio_time, MissedTickBehavior, interval, sleep, timeout_at},
};
use tracing::{debug, warn};

/// A source of seed addresses for [bootstrap], e.g. a static list ([FixedSeeds]), DNS records or
/// Kubernetes pods.
///
/// [bootstrap] counts the resolved addresses, for [min_nodes](BootstrapConfig::min_nodes) and for
/// the majority a [FormationProvider] counts. It admits a peer only at the address the peer
/// advertises. Implementations must hence resolve exactly one address per node, the one it
/// advertises.
#[trait_variant::make(Send)]
pub trait SeedDiscovery
where
    Self: Send + 'static,
{
    /// The type of the discovery's failures.
    type Error: Error + Send + Sync + 'static;

    /// Resolve the current seed addresses, this node's own included when it is discoverable;
    /// order and duplicates are irrelevant. Called repeatedly by [bootstrap], so a failure is
    /// retried, not fatal. A source yielding no address at all must fail rather than return an
    /// empty list. With `min_nodes` of one, an empty list lets this node form a cluster alone.
    ///
    /// Must bound itself, as [Transport::connect](crate::cluster::transport::Transport::connect)
    /// must: [bootstrap] awaits it without a bound of its own, so a resolution which never answers
    /// stalls bootstrap and its probe of foreign clusters.
    ///
    /// # Errors
    /// Implementations fail if the seeds cannot be resolved right now, e.g. the resolver or the
    /// API server does not answer within the implementation's own bound, or if the source yields
    /// no address at all.
    async fn resolve(&mut self) -> Result<Vec<SocketAddr>, Self::Error>;
}

/// The [SeedDiscovery] for a statically configured cluster: resolves to the same fixed
/// addresses every time. Deserializes from a sequence of addresses with the `serde` feature.
///
/// Name every node of the cluster: a partitioned minority holding most of the seeds can otherwise
/// form a second cluster after a restart. A list missing nodes can also form several clusters at a
/// cold start, without any partition.
#[derive(Debug, Clone)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize),
    serde(try_from = "Vec<SocketAddr>")
)]
pub struct FixedSeeds(Vec<SocketAddr>);

impl FixedSeeds {
    /// A discovery resolving to exactly the given addresses.
    ///
    /// # Errors
    /// Fails if `seeds` is empty.
    pub fn new(seeds: Vec<SocketAddr>) -> Result<Self, NoSeeds> {
        if seeds.is_empty() {
            return Err(NoSeeds);
        }
        Ok(Self(seeds))
    }
}

impl TryFrom<Vec<SocketAddr>> for FixedSeeds {
    type Error = NoSeeds;

    fn try_from(seeds: Vec<SocketAddr>) -> Result<Self, Self::Error> {
        Self::new(seeds)
    }
}

impl SeedDiscovery for FixedSeeds {
    type Error = !;

    async fn resolve(&mut self) -> Result<Vec<SocketAddr>, !> {
        Ok(self.0.clone())
    }
}

/// The empty seed list given to [FixedSeeds::new].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ThisError)]
#[error("no seed addresses given")]
pub struct NoSeeds;

/// Configuration for [bootstrap], deserializable with the `serde` feature: every field falls
/// back to its value in [BootstrapConfig::new], and the formation provider is chosen by name, see
/// docs/cluster.md.
///
/// A duration the clock cannot represent, e.g. `Duration::MAX`, is capped at about thirty years.
#[derive(Debug, Clone)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Deserialize),
    serde(try_from = "UncheckedBootstrapConfig")
)]
pub struct BootstrapConfig {
    /// The minimum size of the universe, the resolved addresses united with this node's own,
    /// before a formation decision is taken; one allows a deliberately single-node cluster.
    /// Counting the universe rather than the resolved set keeps the floor meaningful whether or
    /// not discovery happens to resolve this node's own address. Nodes deciding on discovery
    /// views with different lowest addresses can form separate clusters, see [bootstrap]; a
    /// higher minimum shrinks that window.
    ///
    /// Defaults to [BootstrapConfig::DEFAULT_MIN_NODES].
    pub min_nodes: NonZeroUsize,

    /// How long the resolved address set must stay unchanged before the formation decision is
    /// taken; joins are attempted on every resolution regardless. A new set is never settled, so
    /// zero takes the decision on the second resolution seeing the same addresses, not on the
    /// first. Defaults to [BootstrapConfig::DEFAULT_SETTLE].
    pub settle: Duration,

    /// The pause after a join round before the discovery is resolved for the next one. Must not
    /// be zero, which would resolve in a busy loop; defaults to
    /// [BootstrapConfig::DEFAULT_RESOLVE_INTERVAL].
    pub resolve_interval: Duration,

    /// How long a join round waits for one attempt before it goes on to the next address,
    /// counting that one as unavailable. Without a bound, a silent address holds the round until
    /// the transport gives up, 30 s for QUIC. An attempt which has sent its `Join` handshake still
    /// runs to its conclusion, at most two `heartbeat_interval`s longer, and the round counts its
    /// outcome as if it had come in time. Must not be zero, which would abandon every attempt;
    /// defaults to [BootstrapConfig::DEFAULT_JOIN_ATTEMPT_TIMEOUT].
    pub join_attempt_timeout: Duration,

    /// Creates the [FormationProvider] deciding whether this node forms a new cluster when no
    /// discovered address is a member of one; the default is [Majority].
    #[debug(skip)]
    pub formation_provider: FormationProviderFactory,

    /// The interval at which, once this node is a member, the discovery is resolved again and
    /// every resolved address which is neither this node nor an Up member is probed for the
    /// cluster it belongs to. A cluster other than this node's shows up in
    /// [foreign_clusters](crate::cluster::ClusterState::foreign_clusters) and is logged at error
    /// level. `None` disables the probe; `Some` must not be zero. Defaults to
    /// [BootstrapConfig::DEFAULT_PROBE_INTERVAL].
    pub probe_interval: Option<Duration>,
}

impl BootstrapConfig {
    /// The `min_nodes` of [BootstrapConfig::new].
    pub const DEFAULT_MIN_NODES: NonZeroUsize = NonZeroUsize::new(2).expect("2 is not zero");

    /// The `settle` of [BootstrapConfig::new].
    pub const DEFAULT_SETTLE: Duration = Duration::from_secs(3);

    /// The `resolve_interval` of [BootstrapConfig::new].
    pub const DEFAULT_RESOLVE_INTERVAL: Duration = Duration::from_secs(1);

    /// The `join_attempt_timeout` of [BootstrapConfig::new].
    pub const DEFAULT_JOIN_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);

    /// The `probe_interval` of [BootstrapConfig::new].
    pub const DEFAULT_PROBE_INTERVAL: Duration = Duration::from_secs(30);

    /// A configuration with every field taken from its `DEFAULT_*` constant, forming by
    /// [Majority].
    pub fn new() -> Self {
        Self {
            min_nodes: Self::DEFAULT_MIN_NODES,
            settle: Self::DEFAULT_SETTLE,
            resolve_interval: Self::DEFAULT_RESOLVE_INTERVAL,
            join_attempt_timeout: Self::DEFAULT_JOIN_ATTEMPT_TIMEOUT,
            formation_provider: Arc::new(|| Box::new(Majority)),
            probe_interval: Some(Self::DEFAULT_PROBE_INTERVAL),
        }
    }
}

impl Default for BootstrapConfig {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "serde")]
impl TryFrom<UncheckedBootstrapConfig> for BootstrapConfig {
    type Error = InvalidBootstrapConfig;

    fn try_from(unchecked: UncheckedBootstrapConfig) -> Result<Self, Self::Error> {
        let defaults = Self::new();

        let config = Self {
            min_nodes: unchecked.min_nodes.unwrap_or(defaults.min_nodes),
            settle: unchecked.settle.unwrap_or(defaults.settle),
            resolve_interval: unchecked
                .resolve_interval
                .unwrap_or(defaults.resolve_interval),
            join_attempt_timeout: unchecked
                .join_attempt_timeout
                .unwrap_or(defaults.join_attempt_timeout),
            formation_provider: unchecked.formation_provider.map_or(
                defaults.formation_provider,
                FormationProviderConfig::factory,
            ),
            probe_interval: unchecked.probe_interval.unwrap_or(defaults.probe_interval),
        };
        validate(&config)?;

        Ok(config)
    }
}

/// The [BootstrapConfig] given to [bootstrap] is invalid.
#[derive(Debug, ThisError)]
pub enum InvalidBootstrapConfig {
    /// The configured `resolve_interval` is zero.
    #[error("resolve_interval is zero")]
    ZeroResolveInterval,

    /// The configured `join_attempt_timeout` is zero.
    #[error("join_attempt_timeout is zero")]
    ZeroJoinAttemptTimeout,

    /// The configured `probe_interval` is zero.
    #[error("probe_interval is zero")]
    ZeroProbeInterval,
}

/// The cluster cannot be bootstrapped.
#[derive(Debug, ThisError)]
pub enum BootstrapError {
    /// The given configuration is invalid.
    #[error(transparent)]
    Config(#[from] InvalidBootstrapConfig),

    /// The remoting endpoint has not been started, see
    /// [start_endpoint](crate::cluster::start_endpoint).
    #[error("remoting endpoint not started")]
    EndpointNotStarted,

    /// This node's incarnation has been downed or has left; only a restarted process, with a
    /// fresh incarnation, can join again, so the caller should exit.
    #[error("this node has been downed")]
    Downed,
}

/// Discover the cluster and become a member of it, once: resolve seed addresses with the given
/// discovery and attempt to join through every resolved address but this node's own, lowest
/// first, in one round per resolution. Each attempt is bounded by
/// [join_attempt_timeout](BootstrapConfig::join_attempt_timeout), and every round is followed by
/// a pause of [resolve_interval](BootstrapConfig::resolve_interval). A started endpoint is no
/// cluster and refuses joins, so nodes starting together admit each other nowhere. Only the
/// formation decision waits for the view to settle: the resolved set, this node's own address
/// included, must have held at least [min_nodes](BootstrapConfig::min_nodes) addresses unchanged
/// for [settle](BootstrapConfig::settle). A round can take a while, so the discovery is resolved
/// again after it, and the decision is taken only if that resolution shows the same settled set.
/// When no address of a settled view is a member of a cluster, the [FormationProvider] decides
/// whether this node forms one. By default it forms at the lowest address of the universe once a
/// majority of it is known to be no cluster. Requiring a majority keeps a partitioned node from
/// coming back as a cluster of its own, as long as the discovery yields every node. With
/// `min_nodes` of one, a resolved set holding nothing but this node's own address forms a cluster
/// of one under [Majority]. A provider's decline is logged at warn level when it or the universe
/// differs from the previous decline, at debug level otherwise. A formation the endpoint refuses
/// since a join attempt ended ambiguously is logged the same way, see [FormError::JoinAmbiguous].
///
/// Returns at once when this node is already a member, e.g. through [form](crate::cluster::form),
/// and otherwise once this node is a member. Membership owns failure detection and downing from
/// then on. With a [probe_interval](BootstrapConfig::probe_interval), a task keeps the discovery
/// and probes every resolved address which is neither this node nor an Up member for the cluster
/// it belongs to, until this node is downed. [BootstrapError::Downed] means the caller should
/// exit so a restart mints the fresh incarnation. A resolve failure is logged and retried, like a
/// seed which is not a member yet, and restarts the settle window, since nothing was observed
/// during it. A settled view holding fewer than `min_nodes` addresses is logged at warn level on
/// every resolution, since it blocks the formation decision and would otherwise be silent. There
/// is no overall timeout, so wrap the call in [timeout](tokio::time::timeout) to bound
/// bootstrap. Nodes deciding on discovery views with different lowest addresses can still form
/// separate clusters, which never merge on their own; the settle window and the `min_nodes` floor
/// are the guard, so size `min_nodes` to the deployment when possible.
///
/// # Errors
/// Fails if the configuration is invalid, if the endpoint is not started, or if this node has
/// been downed or has left.
pub async fn bootstrap<D>(discovery: D, config: BootstrapConfig) -> Result<(), BootstrapError>
where
    D: SeedDiscovery,
{
    validate(&config)?;

    let endpoint = endpoint::get().ok_or(BootstrapError::EndpointNotStarted)?;
    run(endpoint, discovery, config).await
}

pub(crate) async fn run<D>(
    endpoint: &'static EndpointInner,
    mut discovery: D,
    config: BootstrapConfig,
) -> Result<(), BootstrapError>
where
    D: SeedDiscovery,
{
    become_member(endpoint, &mut discovery, &config).await?;

    if let Some(probe_interval) = config.probe_interval {
        task::spawn(probe_foreign_clusters(endpoint, discovery, probe_interval));
    }
    Ok(())
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct UncheckedBootstrapConfig {
    #[serde(default)]
    min_nodes: Option<NonZeroUsize>,

    #[serde(default, with = "friendly::compact::optional")]
    settle: Option<Duration>,

    #[serde(default, with = "friendly::compact::optional")]
    resolve_interval: Option<Duration>,

    #[serde(default, with = "friendly::compact::optional")]
    join_attempt_timeout: Option<Duration>,

    #[serde(default)]
    formation_provider: Option<FormationProviderConfig>,

    #[serde(default, deserialize_with = "deserialize_probe_interval")]
    probe_interval: Option<Option<Duration>>,
}

fn validate(config: &BootstrapConfig) -> Result<(), InvalidBootstrapConfig> {
    if config.resolve_interval.is_zero() {
        return Err(InvalidBootstrapConfig::ZeroResolveInterval);
    }
    if config.join_attempt_timeout.is_zero() {
        return Err(InvalidBootstrapConfig::ZeroJoinAttemptTimeout);
    }
    if config
        .probe_interval
        .is_some_and(|interval| interval.is_zero())
    {
        return Err(InvalidBootstrapConfig::ZeroProbeInterval);
    }
    Ok(())
}

async fn become_member<D>(
    endpoint: &'static EndpointInner,
    discovery: &mut D,
    config: &BootstrapConfig,
) -> Result<(), BootstrapError>
where
    D: SeedDiscovery,
{
    let self_addr = endpoint.node().addr();
    let mut settle = Settle::new(config.settle);
    let mut formation_provider = (config.formation_provider)();
    let mut declines = Declines::default();
    loop {
        if endpoint.downed() {
            return Err(BootstrapError::Downed);
        }
        if endpoint.formed() {
            return Ok(());
        }

        match discovery.resolve().await {
            Ok(resolved) => {
                let universe = universe(resolved, self_addr);
                let settled = settle.settled(&universe, now());
                let enough_nodes = universe.len() >= config.min_nodes.get();

                if settled && !enough_nodes {
                    warn!(
                        universe = universe.len(),
                        min_nodes = config.min_nodes.get(),
                        "waiting for discovery to resolve more addresses"
                    );
                }
                let decides = settled && enough_nodes;
                if decides {
                    release_gone(endpoint, &universe);
                }

                let seeds = universe.iter().copied().collect::<Vec<_>>();
                let round = join_round(endpoint, &seeds, Some(config.join_attempt_timeout)).await;
                match step(round, universe, self_addr, now()) {
                    Step::Joined => return Ok(()),

                    Step::Downed => return Err(BootstrapError::Downed),

                    Step::Observe(observed) => formation_provider.observe(&observed),

                    Step::Decide(decision) => {
                        formation_provider.observe(&decision);
                        if decides
                            && still_settled(discovery, &mut settle, &decision.universe, self_addr)
                                .await
                            && decide(
                                endpoint,
                                formation_provider.as_mut(),
                                decision,
                                &mut declines,
                            )?
                        {
                            return Ok(());
                        }
                    }
                }
            }

            Err(error) => {
                settle.reset();
                warn!(error = error.as_chain(), "cannot resolve seed addresses");
            }
        }
        sleep(config.resolve_interval).await;
    }
}

fn universe(resolved: Vec<SocketAddr>, self_addr: SocketAddr) -> BTreeSet<SocketAddr> {
    let mut universe = BTreeSet::from_iter(resolved);
    universe.insert(self_addr);
    universe
}

struct Settle {
    settle: Duration,
    current: Option<(BTreeSet<SocketAddr>, Instant)>,
}

impl Settle {
    fn new(settle: Duration) -> Self {
        Self {
            settle,
            current: None,
        }
    }

    fn settled(&mut self, resolved: &BTreeSet<SocketAddr>, at: Instant) -> bool {
        match &self.current {
            Some((current, unchanged_since)) if current == resolved => {
                at.duration_since(*unchanged_since) >= self.settle
            }

            _ => {
                self.current = Some((resolved.clone(), at));
                false
            }
        }
    }

    fn reset(&mut self) {
        self.current = None;
    }
}

/// Tokio's clock, so paused time drives the settle window and the provider's `now` alike.
fn now() -> Instant {
    tokio_time::Instant::now().into_std()
}

fn release_gone(endpoint: &'static EndpointInner, universe: &BTreeSet<SocketAddr>) {
    if let Some(released) = endpoint.release_pin_if_gone(universe) {
        debug!(cluster_addr = %released, "released the pinned cluster, discovery dropped it");
    }
    for released in endpoint.release_ambiguous_joins_if_gone(universe) {
        debug!(seed_addr = %released, "released an ambiguous join attempt, discovery dropped it");
    }
}

/// What a join round leaves to bootstrap: every round which admitted nowhere is observed, but
/// only a round no seed admitted is a formation decision.
enum Step {
    Joined,
    Downed,
    Observe(FormationView),
    Decide(FormationView),
}

fn step(
    round: JoinRound,
    universe: BTreeSet<SocketAddr>,
    self_addr: SocketAddr,
    now: Instant,
) -> Step {
    let formation = |outcomes| FormationView {
        universe,
        self_addr,
        outcomes,
        now,
    };

    match round {
        JoinRound::Joined => {
            debug!("bootstrap decided: joined an existing cluster");
            Step::Joined
        }

        JoinRound::Downed => Step::Downed,

        JoinRound::ClusterSeen(addr, outcomes) => {
            debug!(cluster_addr = %addr, "a cluster admitted this node, retrying it");
            Step::Observe(formation(outcomes))
        }

        JoinRound::Held(addr, outcomes) => {
            debug!(cluster_addr = %addr, "a cluster holds back joins, retrying it");
            Step::Observe(formation(outcomes))
        }

        JoinRound::ForeignCluster(outcomes) => {
            debug!("every seed is a member of another cluster than this node's");
            Step::Observe(formation(outcomes))
        }

        JoinRound::NoAdmission(outcomes) => Step::Decide(formation(outcomes)),
    }
}

/// `true` if discovery still resolves the universe a round was taken over and that universe is
/// still settled; a changed one starts the settle window over.
async fn still_settled<D>(
    discovery: &mut D,
    settle: &mut Settle,
    round_universe: &BTreeSet<SocketAddr>,
    self_addr: SocketAddr,
) -> bool
where
    D: SeedDiscovery,
{
    match discovery.resolve().await {
        Ok(resolved) => {
            let current = universe(resolved, self_addr);
            let settled = settle.settled(&current, now());
            if current != *round_universe {
                debug!("discovery changed during the join round, not deciding on it");
                return false;
            }
            settled
        }

        Err(error) => {
            settle.reset();
            warn!(error = error.as_chain(), "cannot resolve seed addresses");
            false
        }
    }
}

/// `true` once this node is a member; `false` while the provider declines or a join attempt
/// could be making this node a member of another cluster, so the decision has to be retaken.
fn decide(
    endpoint: &'static EndpointInner,
    provider: &mut dyn FormationProvider,
    formation: FormationView,
    declines: &mut Declines,
) -> Result<bool, BootstrapError> {
    let declined = match provider.form(&formation) {
        Decision::Form => match endpoint.form_cluster() {
            Ok(()) => {
                debug!("bootstrap decided: formed a cluster");
                return Ok(true);
            }

            Err(FormError::AlreadyFormed) => return Ok(true),

            Err(FormError::Downed) => return Err(BootstrapError::Downed),

            Err(FormError::JoinInFlight | FormError::ClusterPinned(_)) => {
                debug!("formation postponed, a join attempt is unresolved");
                return Ok(false);
            }

            Err(FormError::JoinAmbiguous(addr)) => Declined::Ambiguous { addr },

            Err(FormError::EndpointNotStarted) => unreachable!("the endpoint is started"),
        },

        Decision::Decline(declined) => declined,
    };

    declines.report(declined, formation.universe);
    Ok(false)
}

#[derive(Default)]
struct Declines {
    last: Option<(Declined, BTreeSet<SocketAddr>)>,
}

impl Declines {
    /// `true` if the decline was logged at warn level.
    fn report(&mut self, declined: Declined, universe: BTreeSet<SocketAddr>) -> bool {
        if self
            .last
            .as_ref()
            .is_some_and(|last| last.0 == declined && last.1 == universe)
        {
            debug!(%declined, "not forming a cluster");
            return false;
        }

        warn!(%declined, universe = universe.len(), "not forming a cluster");
        self.last = Some((declined, universe));
        true
    }
}

async fn probe_foreign_clusters<D>(
    endpoint: &'static EndpointInner,
    mut discovery: D,
    probe_interval: Duration,
) where
    D: SeedDiscovery,
{
    endpoint.retain_foreign_clusters_for(probe_interval.saturating_mul(3));
    let mut ticks = interval(probe_interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        let deadline = timers::deadline(ticks.tick().await, probe_interval);
        if endpoint.downed() {
            debug!("foreign cluster probe stopped, this node is downed");
            return;
        }

        let resolved = match discovery.resolve().await {
            Ok(resolved) => resolved,

            Err(error) => {
                warn!(
                    error = error.as_chain(),
                    "cannot resolve seed addresses to probe"
                );
                continue;
            }
        };
        let up = endpoint
            .membership()
            .up_nodes()
            .iter()
            .map(|node| node.addr())
            .collect::<BTreeSet<_>>();
        let probes = BTreeSet::from_iter(resolved)
            .into_iter()
            .filter(|addr| *addr != endpoint.node().addr() && !up.contains(addr))
            .map(|addr| (addr, endpoint.request_probe(addr)))
            .collect::<Vec<_>>();

        for (addr, probe) in probes {
            match timeout_at(deadline, probe).await {
                Ok(Ok(Ok(cluster))) => endpoint.sight_cluster(addr, cluster),

                Ok(Ok(Err(error))) => {
                    debug!(probe_addr = %addr, error = error.as_chain(), "cannot probe address")
                }

                Ok(Err(_)) => warn!(probe_addr = %addr, "probe dropped unanswered"),

                Err(_) => debug!(probe_addr = %addr, "probe timed out"),
            }
        }
    }
}

#[cfg(feature = "serde")]
fn deserialize_probe_interval<'de, D>(deserializer: D) -> Result<Option<Option<Duration>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    friendly::compact::optional::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "serde")]
    use crate::cluster::formation::{Decision, FormationView};
    use crate::{
        channel,
        cluster::{
            bootstrap::{
                BootstrapConfig, Declines, FixedSeeds, InvalidBootstrapConfig, NoSeeds,
                SeedDiscovery, Settle, Step, bootstrap, probe_foreign_clusters, run, step,
                universe, validate,
            },
            endpoint::{EndpointConfig, EndpointInner},
            formation::{Declined, JoinOutcome, MajorityWithFallback},
            frame::RefusalReason,
            membership::JoinRound,
            node::{ClusterId, NodeId},
            peer::{ConnectError, DialRequest, JoinRequest},
            state::ForeignCluster,
        },
    };
    use std::{
        assert_matches,
        collections::BTreeSet,
        io, mem,
        net::SocketAddr,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };
    use tokio::{
        task::{self, JoinHandle},
        time::{self as tokio_time, sleep, timeout},
    };

    const SETTLE: Duration = Duration::from_secs(10);
    const RESOLVE_INTERVAL: Duration = Duration::from_secs(1);

    /// A discovery omitting this node's own address still yields the full universe, so a
    /// `min_nodes` sized to the deployment is met either way.
    #[test]
    fn the_universe_adds_this_node_whether_or_not_discovery_resolved_it() {
        let one = addr(1);
        let two = addr(2);
        let three = addr(3);

        assert_eq!(
            universe(vec![two, three], one),
            BTreeSet::from([one, two, three])
        );
        assert_eq!(
            universe(vec![one, two, three], one),
            BTreeSet::from([one, two, three])
        );
        assert_eq!(universe(vec![], one), BTreeSet::from([one]));
    }

    #[test]
    fn test_settle() {
        let settle_duration = Duration::from_secs(3);
        let mut settle = Settle::new(settle_duration);
        let now = Instant::now();
        let one = BTreeSet::from_iter([addr(1)]);
        let one_two = BTreeSet::from_iter([addr(1), addr(2)]);

        assert!(!settle.settled(&one, now));
        assert!(!settle.settled(&one, now + Duration::from_secs(1)));
        assert!(settle.settled(&one, now + settle_duration));

        assert!(!settle.settled(&one_two, now + settle_duration));
        assert!(!settle.settled(&one_two, now + Duration::from_secs(5)));
        assert!(settle.settled(&one_two, now + settle_duration + settle_duration));

        settle.reset();
        let observed = now + settle_duration + settle_duration + Duration::from_secs(1);
        assert!(!settle.settled(&one_two, observed));
        assert!(!settle.settled(&one_two, now + settle_duration * 3));
        assert!(settle.settled(&one_two, observed + settle_duration));
    }

    /// A held round proves a cluster exists at the seed, so it is only observed and never a
    /// formation decision. The same holds for a round which saw a cluster or nothing but foreign
    /// ones. Only a round no seed admitted is a formation decision.
    #[test]
    fn only_a_round_without_admission_is_a_formation_decision() {
        let universe = BTreeSet::from([addr(1), addr(2), addr(3)]);
        let now = Instant::now();
        let held = vec![
            (addr(2), JoinOutcome::Unavailable),
            (addr(3), JoinOutcome::Held),
        ];
        let unavailable = vec![(addr(2), JoinOutcome::Unavailable)];

        assert!(matches!(
            step(JoinRound::Held(addr(3), held.clone()), universe.clone(), addr(1), now),
            Step::Observe(observed) if observed.outcomes == held && observed.now == now
        ));
        assert!(matches!(
            step(
                JoinRound::ClusterSeen(addr(2), unavailable.clone()),
                universe.clone(),
                addr(1),
                now
            ),
            Step::Observe(observed) if observed.outcomes == unavailable
        ));
        assert!(matches!(
            step(
                JoinRound::ForeignCluster(unavailable.clone()),
                universe.clone(),
                addr(1),
                now
            ),
            Step::Observe(observed) if observed.outcomes == unavailable
        ));
        assert!(matches!(
            step(
                JoinRound::NoAdmission(vec![(addr(2), JoinOutcome::NoCluster)]),
                universe,
                addr(1),
                now
            ),
            Step::Decide(decision)
                if decision.outcomes == [(addr(2), JoinOutcome::NoCluster)] && decision.now == now
        ));
    }

    /// A decline is warned about once; repeating it for the same universe is not, while another
    /// reason or another universe is.
    #[test]
    fn a_decline_is_warned_once_per_reason_and_universe() {
        let mut declines = Declines::default();
        let universe = BTreeSet::from([addr(1), addr(2)]);
        let not_lowest = Declined::NotLowest { lowest: addr(1) };

        assert!(declines.report(not_lowest.clone(), universe.clone()));
        assert!(!declines.report(not_lowest.clone(), universe.clone()));
        assert!(!declines.report(not_lowest.clone(), universe.clone()));

        let larger = BTreeSet::from([addr(1), addr(2), addr(3)]);
        assert!(declines.report(not_lowest.clone(), larger.clone()));
        assert!(declines.report(Declined::Explicit, larger.clone()));
        assert!(!declines.report(Declined::Explicit, larger));
    }

    /// A resolve failure is logged with the whole source chain of the discovery's error in the
    /// field `error`, in text and in JSON, and without a field `source`.
    #[tokio::test(start_paused = true)]
    async fn a_resolve_failure_is_logged_with_its_sources() {
        #[derive(Debug, thiserror::Error)]
        #[error("ServiceError: client error (Connect)")]
        struct ServiceError(#[source] ClientError);

        #[derive(Debug, thiserror::Error)]
        #[error("client error (Connect)")]
        struct ClientError(#[source] io::Error);

        struct FailingOnce(bool);

        impl SeedDiscovery for FailingOnce {
            type Error = ServiceError;

            async fn resolve(&mut self) -> Result<Vec<SocketAddr>, ServiceError> {
                if mem::replace(&mut self.0, true) {
                    Ok(vec![addr(1), addr(2)])
                } else {
                    let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
                    Err(ServiceError(ClientError(refused)))
                }
            }
        }

        #[derive(Clone, Default)]
        struct Buffer(Arc<Mutex<Vec<u8>>>);

        impl io::Write for Buffer {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0
                    .lock()
                    .expect("not poisoned")
                    .extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        const CHAIN: &str =
            "ServiceError: client error (Connect): client error (Connect): connection refused";

        for json in [false, true] {
            let buffer = Buffer::default();
            let writer = buffer.clone();
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(move || writer.clone());
            let _subscriber = if json {
                tracing::subscriber::set_default(subscriber.json().finish())
            } else {
                tracing::subscriber::set_default(subscriber.finish())
            };

            let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(2), EndpointConfig::new);
            let bootstrap = spawn_run_with(endpoint, FailingOnce(false), config());
            let request = next_join(&mut join_requests).await;
            assert!(request.result_tx.send(Ok(())).is_ok());
            finished(bootstrap).await;

            let logs = buffer.0.lock().expect("not poisoned").clone();
            let logs = String::from_utf8(logs).expect("logs are UTF-8");
            let warning = logs
                .lines()
                .find(|line| line.contains("cannot resolve seed addresses"))
                .expect("the resolve failure is logged");
            if json {
                let event =
                    serde_json::from_str::<serde_json::Value>(warning).expect("the event is JSON");
                assert_eq!(event["fields"]["error"], CHAIN, "{warning}");
                assert!(event["fields"].get("source").is_none(), "{warning}");
            } else {
                assert!(warning.contains(CHAIN), "{warning}");
                assert!(!warning.contains("source="), "{warning}");
            }
        }
    }

    /// Joining does not wait for the view to settle: a seed which is a member admits this node on
    /// the first resolution.
    #[tokio::test(start_paused = true)]
    async fn bootstrap_joins_before_the_view_has_settled() {
        let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(2), EndpointConfig::new);
        let start = tokio_time::Instant::now();
        let mut config = config();
        config.settle = Duration::from_secs(3_600);
        let bootstrap = spawn_run(endpoint, vec![addr(1), addr(2)], config);

        let request = next_join(&mut join_requests).await;
        assert_eq!(request.addr, addr(1));
        assert!(request.result_tx.send(Ok(())).is_ok());

        finished(bootstrap).await;
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    /// Rounds run from the first resolution, but the formation decision waits until the view has
    /// settled, however clearly the rounds before allow it.
    #[tokio::test(start_paused = true)]
    async fn bootstrap_forms_only_once_the_view_has_settled() {
        let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(1), EndpointConfig::new);
        let start = tokio_time::Instant::now();
        let bootstrap = spawn_run(endpoint, vec![addr(1), addr(2)], config());

        let mut rounds = 0;
        while !bootstrap.is_finished() {
            let Ok(request) = timeout(SETTLE * 2, join_requests.recv()).await else {
                break;
            };
            let request = request.expect("bootstrap requests joins");
            assert!(!endpoint.formed());
            rounds += 1;
            assert!(
                request
                    .result_tx
                    .send(Err(ConnectError::Refused(RefusalReason::NoCluster)))
                    .is_ok()
            );
        }

        finished(bootstrap).await;
        assert!(endpoint.formed());
        assert!(start.elapsed() >= SETTLE);
        assert!(
            rounds > 1,
            "joins ran before the view settled, {rounds} rounds"
        );
    }

    /// A held round proves that a cluster exists at the seed, so it never reaches the formation
    /// provider, settled view or not.
    #[tokio::test(start_paused = true)]
    async fn a_held_round_postpones_formation() {
        let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(1), EndpointConfig::new);
        let mut config = config();
        config.settle = Duration::ZERO;
        let bootstrap = spawn_run(endpoint, vec![addr(1), addr(2)], config);

        for _ in 0..5 {
            let request = next_join(&mut join_requests).await;
            assert!(
                request
                    .result_tx
                    .send(Err(ConnectError::Refused(RefusalReason::JoinsHeld)))
                    .is_ok()
            );
        }
        let request = next_join(&mut join_requests).await;
        assert!(!endpoint.formed(), "a held round formed a cluster");
        assert!(
            request
                .result_tx
                .send(Err(ConnectError::Refused(RefusalReason::NoCluster)))
                .is_ok()
        );

        finished(bootstrap).await;
        assert!(endpoint.formed());
    }

    /// A held round never forms, but its answer resets the fallback timer of the address which
    /// gave it: the lowest address unavailable again after a minute of holding back joins is
    /// passed over only after a fresh `after`.
    #[tokio::test(start_paused = true)]
    async fn a_held_answer_resets_the_fallback_timer() {
        const AFTER: Duration = Duration::from_secs(60);
        const HELD_FROM: Duration = Duration::from_secs(2);
        const HELD_UNTIL: Duration = Duration::from_secs(63);

        let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(2), EndpointConfig::new);
        let start = tokio_time::Instant::now();
        let mut config = config();
        config.settle = Duration::ZERO;
        config.formation_provider = Arc::new(|| Box::new(MajorityWithFallback::new(AFTER)));
        let bootstrap = spawn_run(endpoint, vec![addr(1), addr(2), addr(3)], config);

        let mut unavailable_again = None;
        let mut last_answer = Duration::ZERO;
        while !bootstrap.is_finished() {
            let Ok(request) = timeout(RESOLVE_INTERVAL * 5, join_requests.recv()).await else {
                break;
            };
            let request = request.expect("bootstrap requests joins");
            assert!(!endpoint.formed());
            last_answer = start.elapsed();

            let held = (HELD_FROM..HELD_UNTIL).contains(&last_answer);
            if !held && last_answer >= HELD_UNTIL {
                unavailable_again.get_or_insert(last_answer);
            }
            let answer = match (request.addr == addr(1), held) {
                (true, true) => Err(ConnectError::Refused(RefusalReason::JoinsHeld)),
                (true, false) => Err(ConnectError::Closed),
                (false, _) => Err(ConnectError::Refused(RefusalReason::NoCluster)),
            };
            assert!(request.result_tx.send(answer).is_ok());
        }

        finished(bootstrap).await;
        assert!(endpoint.formed());
        let unavailable_again =
            unavailable_again.expect("the lowest address was unavailable again");
        assert!(
            last_answer >= unavailable_again + AFTER,
            "formed {:?} after the lowest address was unavailable again",
            last_answer - unavailable_again
        );
        assert!(last_answer <= unavailable_again + AFTER + RESOLVE_INTERVAL * 2);
    }

    /// An ambiguous join attempt postpones the formation the provider decided, until its bound
    /// has passed.
    #[tokio::test(start_paused = true)]
    async fn an_ambiguous_join_postpones_formation() {
        let bound = Duration::from_secs(5);
        let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(1), |addr| {
            let mut config = EndpointConfig::new(addr);
            config.ambiguous_join_bound = bound;
            config
        });
        assert!(endpoint.enter_join());
        endpoint.record_ambiguous_join(addr(2));
        assert!(
            endpoint
                .finish_join(addr(2), Err(ConnectError::Closed))
                .is_err()
        );
        let start = tokio_time::Instant::now();
        let mut config = config();
        config.settle = Duration::ZERO;
        let bootstrap = spawn_run(endpoint, vec![addr(1), addr(2)], config);

        while !bootstrap.is_finished() {
            let Ok(request) = timeout(bound * 2, join_requests.recv()).await else {
                break;
            };
            let request = request.expect("bootstrap requests joins");
            assert!(!endpoint.formed());
            assert!(
                request
                    .result_tx
                    .send(Err(ConnectError::Refused(RefusalReason::NoCluster)))
                    .is_ok()
            );
        }

        finished(bootstrap).await;
        assert!(endpoint.formed());
        assert!(start.elapsed() >= bound);
    }

    #[tokio::test(start_paused = true)]
    async fn a_repeatedly_ambiguous_address_postpones_formation_for_one_bound() {
        const AFTER: Duration = Duration::from_secs(5);
        let bound = Duration::from_secs(30);
        let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(2), |addr| {
            let mut config = EndpointConfig::new(addr);
            config.ambiguous_join_bound = bound;
            config
        });
        let start = tokio_time::Instant::now();
        let mut config = config();
        config.settle = Duration::ZERO;
        config.formation_provider = Arc::new(|| Box::new(MajorityWithFallback::new(AFTER)));
        let bootstrap = spawn_run(endpoint, vec![addr(1), addr(2), addr(3)], config);

        let mut first_ambiguous = None;
        let mut ambiguous_attempts = 0;
        let mut last_answer = Duration::ZERO;
        while !bootstrap.is_finished() && start.elapsed() < bound * 3 {
            let Ok(request) = timeout(RESOLVE_INTERVAL * 5, join_requests.recv()).await else {
                break;
            };
            let request = request.expect("bootstrap requests joins");
            assert!(!endpoint.formed());
            last_answer = start.elapsed();
            let answer = if request.addr == addr(1) {
                endpoint.record_ambiguous_join(addr(1));
                first_ambiguous.get_or_insert(tokio_time::Instant::now());
                ambiguous_attempts += 1;
                Err(ConnectError::Closed)
            } else {
                Err(ConnectError::Refused(RefusalReason::NoCluster))
            };
            assert!(request.result_tx.send(answer).is_ok());
        }

        assert!(endpoint.formed());
        finished(bootstrap).await;
        let first_ambiguous = first_ambiguous.expect("the lowest address was asked");
        assert!(last_answer >= first_ambiguous - start + bound - RESOLVE_INTERVAL);
        assert!(last_answer <= first_ambiguous - start + bound + RESOLVE_INTERVAL * 2);
        assert!(ambiguous_attempts > bound.as_secs() / 2);
    }

    /// A pinned address answering `NoCluster` releases the pin, but its answer alone decides no
    /// formation: the other seeds are asked in the same round, and one of them admits this node.
    #[tokio::test(start_paused = true)]
    async fn formation_waits_for_the_other_seeds_once_a_pin_is_released() {
        let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(1), EndpointConfig::new);
        assert!(endpoint.enter_join());
        endpoint.pin_cluster(addr(2), ClusterId::new());
        assert!(
            endpoint
                .finish_join(addr(2), Err(ConnectError::Closed))
                .is_err()
        );
        let mut config = config();
        config.settle = Duration::ZERO;
        let bootstrap = spawn_run(endpoint, vec![addr(1), addr(2), addr(3)], config);

        // A view settles on its second resolution at the earliest: the first round cannot decide.
        for (asked, answer) in [
            (addr(2), ConnectError::Closed),
            (addr(3), ConnectError::Refused(RefusalReason::NoCluster)),
            (addr(2), ConnectError::Refused(RefusalReason::NoCluster)),
        ] {
            let request = next_join(&mut join_requests).await;
            assert_eq!(request.addr, asked);
            assert!(endpoint.enter_join());
            let result = endpoint.finish_join(asked, Err(answer));
            assert!(request.result_tx.send(result).is_ok());
        }
        let released_at = tokio_time::Instant::now();

        let asked = timeout(SETTLE, join_requests.recv()).await;
        assert!(!endpoint.formed(), "formed without asking addr(3)");
        let request = asked
            .expect("a join request within the timeout")
            .expect("bootstrap requests joins");
        assert_eq!(request.addr, addr(3));
        assert!(released_at.elapsed() < RESOLVE_INTERVAL);
        assert!(request.result_tx.send(Ok(())).is_ok());

        finished(bootstrap).await;
    }

    /// Every join attempt of a round is bounded, so seeds which never answer delay a round by one
    /// `join_attempt_timeout` each, and a live seed behind two of them admits this node well
    /// within the minute a caller typically allows bootstrap.
    #[tokio::test(start_paused = true)]
    async fn a_round_over_silent_seeds_reaches_a_live_one() {
        let attempt_timeout = BootstrapConfig::DEFAULT_JOIN_ATTEMPT_TIMEOUT;
        let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(4), EndpointConfig::new);
        let start = tokio_time::Instant::now();
        let bootstrap = spawn_run(endpoint, vec![addr(1), addr(2), addr(3), addr(4)], config());

        let mut silent = Vec::new();
        for silent_addr in [addr(1), addr(2)] {
            let request = next_join(&mut join_requests).await;
            assert_eq!(request.addr, silent_addr);
            silent.push(request);
        }
        let request = next_join(&mut join_requests).await;
        assert_eq!(request.addr, addr(3));
        assert!(start.elapsed() >= attempt_timeout * 2);
        assert!(request.result_tx.send(Ok(())).is_ok());

        finished(bootstrap).await;
        assert!(start.elapsed() < attempt_timeout * 3);
        assert!(start.elapsed() < Duration::from_secs(60));
        drop(silent);
    }

    /// A lower address appearing while a round runs makes that round's universe stale: no
    /// formation is decided on it, and the next round over the new universe declines, since this
    /// node is no longer the lowest address.
    #[tokio::test(start_paused = true)]
    async fn no_formation_is_decided_on_a_universe_which_changed_during_the_round() {
        let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(2), EndpointConfig::new);
        let seeds = SharedSeeds::default();
        seeds.set(vec![addr(2), addr(3)]);
        let mut config = config();
        config.settle = Duration::ZERO;
        let bootstrap = spawn_run_with(endpoint, seeds.clone(), config);

        for registers_lower in [false, true] {
            let request = next_join(&mut join_requests).await;
            assert_eq!(request.addr, addr(3));
            if registers_lower {
                seeds.set(vec![addr(1), addr(2), addr(3)]);
            }
            assert!(
                request
                    .result_tx
                    .send(Err(ConnectError::Refused(RefusalReason::NoCluster)))
                    .is_ok()
            );
        }

        for _ in 0..3 {
            for asked in [addr(1), addr(3)] {
                let request = next_join(&mut join_requests).await;
                assert!(!endpoint.formed(), "formed on a stale universe");
                assert_eq!(request.addr, asked);
                assert!(
                    request
                        .result_tx
                        .send(Err(ConnectError::Refused(RefusalReason::NoCluster)))
                        .is_ok()
                );
            }
        }

        let request = next_join(&mut join_requests).await;
        assert!(!endpoint.formed(), "formed although addr(1) is the lowest");
        assert_eq!(request.addr, addr(1));
        assert!(request.result_tx.send(Ok(())).is_ok());
        finished(bootstrap).await;
    }

    /// A join attempt timeout the clock cannot represent is capped rather than panicking, and the
    /// round still joins through a seed which answers.
    #[tokio::test(start_paused = true)]
    async fn a_join_attempt_timeout_of_duration_max_is_capped() {
        let (endpoint, _lane_dials, mut join_requests) = endpoint(addr(2), EndpointConfig::new);
        let mut config = config();
        config.join_attempt_timeout = Duration::MAX;
        assert!(validate(&config).is_ok());
        let bootstrap = spawn_run(endpoint, vec![addr(1), addr(2)], config);

        let request = next_join(&mut join_requests).await;
        assert!(request.result_tx.send(Ok(())).is_ok());
        finished(bootstrap).await;
    }

    /// The probe asks every resolved address which is neither this node nor an Up member, and
    /// one answering with another cluster is published as a foreign cluster.
    #[tokio::test(start_paused = true)]
    async fn the_probe_records_a_foreign_cluster() {
        let (endpoint, _lane_dials, _join_requests, mut probe_requests) =
            EndpointInner::for_tests_with_probes(EndpointConfig::new(addr(1)), 0);
        endpoint.form_cluster().expect("an unformed endpoint forms");
        endpoint.update(|membership, _| membership.add_up(NodeId::new(addr(3))));
        let other = ClusterId::new();
        let seeds = FixedSeeds::new(vec![addr(1), addr(2), addr(3)]).expect("seeds");
        let probe = task::spawn(probe_foreign_clusters(endpoint, seeds, RESOLVE_INTERVAL));

        for _ in 0..3 {
            let request = timeout(RESOLVE_INTERVAL * 2, probe_requests.recv())
                .await
                .expect("a probe per interval")
                .expect("the probe task requests probes");
            assert_eq!(request.addr, addr(2));
            assert!(request.result_tx.send(Ok(Some(other))).is_ok());
            assert!(
                probe_requests.is_empty(),
                "this node and an Up member are not probed"
            );
        }
        assert_eq!(
            endpoint.state_rx().borrow().foreign_clusters(),
            [ForeignCluster::new(addr(2), other)]
        );

        endpoint.self_down();
        timeout(RESOLVE_INTERVAL * 2, probe)
            .await
            .expect("the probe stops once this node is downed")
            .expect("the probe does not panic");
    }

    /// A probe interval of `Duration::MAX` probes once and waits for the next round rather than
    /// ending the probe task.
    #[tokio::test(start_paused = true)]
    async fn a_probe_interval_of_duration_max_probes_once_and_keeps_running() {
        let (endpoint, _lane_dials, _join_requests, mut probe_requests) =
            EndpointInner::for_tests_with_probes(EndpointConfig::new(addr(1)), 0);
        endpoint.form_cluster().expect("an unformed endpoint forms");
        let other = ClusterId::new();
        let seeds = FixedSeeds::new(vec![addr(1), addr(2)]).expect("seeds");
        let probe = task::spawn(probe_foreign_clusters(endpoint, seeds, Duration::MAX));

        let request = timeout(RESOLVE_INTERVAL, probe_requests.recv())
            .await
            .expect("a first probe at once")
            .expect("the probe task requests probes");
        assert_eq!(request.addr, addr(2));
        assert!(request.result_tx.send(Ok(Some(other))).is_ok());
        sleep(RESOLVE_INTERVAL).await;

        assert_eq!(
            endpoint.state_rx().borrow().foreign_clusters(),
            [ForeignCluster::new(addr(2), other)]
        );
        assert!(!probe.is_finished());
        probe.abort();
    }

    /// A zero resolve interval would poll discovery in a busy loop, and a zero probe interval
    /// would probe in one, so both are refused before anything is resolved. A zero join attempt
    /// timeout would abandon every attempt, so it is refused as well.
    #[tokio::test]
    async fn a_zero_interval_is_refused() {
        let mut config = BootstrapConfig::new();
        config.resolve_interval = Duration::ZERO;

        assert_matches!(
            validate(&config),
            Err(InvalidBootstrapConfig::ZeroResolveInterval)
        );

        let seeds = FixedSeeds::new(vec![addr(1), addr(2)]).expect("seeds");
        assert!(
            bootstrap(seeds, config).await.is_err(),
            "bootstrap must refuse the config before it resolves anything"
        );

        let mut config = BootstrapConfig::new();
        config.join_attempt_timeout = Duration::ZERO;
        assert_matches!(
            validate(&config),
            Err(InvalidBootstrapConfig::ZeroJoinAttemptTimeout)
        );

        let mut config = BootstrapConfig::new();
        config.probe_interval = Some(Duration::ZERO);
        assert_matches!(
            validate(&config),
            Err(InvalidBootstrapConfig::ZeroProbeInterval)
        );
        config.probe_interval = None;
        assert!(validate(&config).is_ok());
    }

    /// The documented config form, which a config file provides: every field is optional, the
    /// formation provider is chosen by name and told apart by what it decides, and a `null`
    /// probe interval disables the probe.
    #[cfg(feature = "serde")]
    #[test]
    fn a_config_deserializes_from_its_documented_form() {
        let config = serde_json::from_str::<BootstrapConfig>(
            r#"{
                "min_nodes": 5,
                "settle": "500ms",
                "resolve_interval": "100ms",
                "join_attempt_timeout": "2s",
                "formation_provider": "explicit",
                "probe_interval": "10s"
            }"#,
        )
        .expect("the documented config form deserializes");

        assert_eq!(config.min_nodes.get(), 5);
        assert_eq!(config.settle, Duration::from_millis(500));
        assert_eq!(config.resolve_interval, Duration::from_millis(100));
        assert_eq!(config.join_attempt_timeout, Duration::from_secs(2));
        assert_eq!(config.probe_interval, Some(Duration::from_secs(10)));

        let alone = FormationView {
            universe: BTreeSet::from([addr(1)]),
            self_addr: addr(1),
            outcomes: vec![(addr(2), JoinOutcome::NoCluster)],
            now: Instant::now(),
        };
        assert_eq!(
            (config.formation_provider)().form(&alone),
            Decision::Decline(Declined::Explicit),
            "the explicit provider never forms"
        );

        let defaults = serde_json::from_str::<BootstrapConfig>("{}").expect("every field defaults");
        assert_eq!(defaults.min_nodes, BootstrapConfig::DEFAULT_MIN_NODES);
        assert_eq!(defaults.settle, BootstrapConfig::DEFAULT_SETTLE);
        assert_eq!(
            defaults.resolve_interval,
            BootstrapConfig::DEFAULT_RESOLVE_INTERVAL
        );
        assert_eq!(
            defaults.join_attempt_timeout,
            BootstrapConfig::DEFAULT_JOIN_ATTEMPT_TIMEOUT
        );
        assert_eq!(
            defaults.probe_interval,
            Some(BootstrapConfig::DEFAULT_PROBE_INTERVAL)
        );
        assert_eq!(
            (defaults.formation_provider)().form(&alone),
            Decision::Form,
            "the default majority provider forms at the lowest address of the universe"
        );

        let without_probe =
            serde_json::from_str::<BootstrapConfig>(r#"{ "probe_interval": null }"#)
                .expect("a null probe interval disables the probe");
        assert_eq!(without_probe.probe_interval, None);

        assert!(
            serde_json::from_str::<BootstrapConfig>(r#"{ "min_pears": 5 }"#).is_err(),
            "a misspelled key must not be a silent default"
        );
        assert!(
            serde_json::from_str::<BootstrapConfig>(r#"{ "resolve_interval": "0s" }"#).is_err()
        );
        assert!(serde_json::from_str::<BootstrapConfig>(r#"{ "probe_interval": "0s" }"#).is_err());
        assert!(
            serde_json::from_str::<BootstrapConfig>(r#"{ "join_attempt_timeout": "0s" }"#).is_err()
        );
    }

    /// A fixed seed list is a plain sequence of addresses in a config file.
    #[cfg(feature = "serde")]
    #[tokio::test]
    async fn fixed_seeds_deserialize_from_a_sequence() {
        let mut seeds =
            serde_json::from_str::<FixedSeeds>(r#"["127.0.0.1:4242", "127.0.0.2:4242"]"#)
                .expect("a sequence of addresses deserializes");

        assert_eq!(seeds.resolve().await, Ok(vec![addr(1), addr(2)]));
    }

    /// An empty seed list is refused, since resolving it would let this node form a cluster
    /// alone.
    #[test]
    fn fixed_seeds_refuse_an_empty_list() {
        assert_eq!(FixedSeeds::new(vec![]).map(|_| ()), Err(NoSeeds));
        #[cfg(feature = "serde")]
        assert!(serde_json::from_str::<FixedSeeds>("[]").is_err());
    }

    /// A discovery resolving to whatever the test last set.
    #[derive(Clone, Default)]
    struct SharedSeeds(Arc<Mutex<Vec<SocketAddr>>>);

    impl SharedSeeds {
        fn set(&self, seeds: Vec<SocketAddr>) {
            *self.0.lock().expect("not poisoned") = seeds;
        }
    }

    impl SeedDiscovery for SharedSeeds {
        type Error = !;

        async fn resolve(&mut self) -> Result<Vec<SocketAddr>, !> {
            Ok(self.0.lock().expect("not poisoned").clone())
        }
    }

    fn addr(n: u8) -> SocketAddr {
        format!("127.0.0.{n}:4242").parse().expect("valid address")
    }

    fn endpoint<F>(
        self_addr: SocketAddr,
        config: F,
    ) -> (
        &'static EndpointInner,
        channel::Receiver<DialRequest>,
        channel::Receiver<JoinRequest>,
    )
    where
        F: FnOnce(SocketAddr) -> EndpointConfig,
    {
        EndpointInner::for_tests(config(self_addr))
    }

    fn config() -> BootstrapConfig {
        BootstrapConfig {
            settle: SETTLE,
            resolve_interval: RESOLVE_INTERVAL,
            probe_interval: None,
            ..BootstrapConfig::new()
        }
    }

    fn spawn_run(
        endpoint: &'static EndpointInner,
        seeds: Vec<SocketAddr>,
        config: BootstrapConfig,
    ) -> JoinHandle<()> {
        spawn_run_with(endpoint, FixedSeeds::new(seeds).expect("seeds"), config)
    }

    fn spawn_run_with<D>(
        endpoint: &'static EndpointInner,
        discovery: D,
        config: BootstrapConfig,
    ) -> JoinHandle<()>
    where
        D: SeedDiscovery,
    {
        task::spawn(async move {
            run(endpoint, discovery, config)
                .await
                .expect("bootstrap succeeds");
        })
    }

    async fn next_join(join_requests: &mut channel::Receiver<JoinRequest>) -> JoinRequest {
        timeout(SETTLE, join_requests.recv())
            .await
            .expect("a join request within the timeout")
            .expect("bootstrap requests joins")
    }

    async fn finished(bootstrap: JoinHandle<()>) {
        timeout(SETTLE, async {
            while !bootstrap.is_finished() {
                sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("bootstrap finishes");
        bootstrap.await.expect("bootstrap does not panic");
    }
}
