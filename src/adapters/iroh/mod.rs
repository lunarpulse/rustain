mod ingress;
#[cfg(test)]
mod path_rule_cases;
mod probe;
#[cfg(test)]
mod route_probe_cases;
#[cfg(test)]
mod route_publication_cases;

pub use ingress::{
    IrohPeerIngress, MAX_PEER_WORKERS, PAIRED_SLOT_RESERVE, PeerIngressError,
    ROOM_FRAMES_PER_SECOND, WorkspaceProbeGate,
};
pub use probe::{PROBE_TIMEOUT, ProbeAdmission, ProbeFailure, ProbeGate, ProbeOutcome};

/// The decision a probe makes after its stream is open and before it writes the
/// challenge.
struct WriteGate<'a> {
    /// Whether the exact route (and path) the probe started under still holds.
    authorized: &'a (dyn Fn() -> bool + Sync),
    /// The test pause point reached just before the decision.
    #[cfg_attr(not(test), allow(dead_code))]
    pause: &'static str,
    /// What the refusal says.
    refusal: &'static str,
}

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use ::iroh::endpoint::{Connection, presets};
use ::iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode as IrohRelayMode, TransportAddr};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, RwLock, Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::adapters::shared_room::RoomRoute;
use crate::domain::models::{
    AgentEnvelope, FeedPosition, FrameOutcome, FrameRefusal, FrameReply, FrameVerdict,
    PathObservation, PeerId, RelayMode, RelaySet,
};
use crate::domain::ports::{
    FrameResponder, InboundFrame, PeerAddress, PeerTransport, PeerTransportError,
};
use crate::domain::services::pairing::{AuthorityTuple, ClockReading, Deadline};

/// How long a room frame's own dial may take before the send gives up.
const ROOM_DIAL_TIMEOUT: Duration = Duration::from_secs(15);

/// How often a lease watcher re-reads the suspend-inclusive clock. The runtime's own
/// timers do not count suspended time, so a watcher that slept the whole remainder in one
/// call would wake late after a resume; slicing the wait bounds that lateness.
const LEASE_RECHECK: Duration = Duration::from_secs(1);

/// The suspend-inclusive monotonic clock leases expire on (the host's own; a test
/// injects another). The same clock, with the same boot, the pairing journal's grants
/// carry their deadlines on.
pub(crate) trait LeaseClock: Send + Sync + std::fmt::Debug {
    fn now(&self) -> ClockReading;
}

#[derive(Debug)]
struct HostLeaseClock;

impl LeaseClock for HostLeaseClock {
    fn now(&self) -> ClockReading {
        crate::adapters::peer_authority::monotonic_reading()
    }
}

/// A point a test holds a registration at (see `IrohPeerTransport::pause_at`).
#[cfg(test)]
#[derive(Default, Debug)]
pub(crate) struct PausePoint {
    /// Signalled when a registration arrives at the point.
    pub(crate) reached: tokio::sync::Notify,
    /// Signalled by the test to let it go.
    pub(crate) resume: tokio::sync::Notify,
}

/// How the path a connection is on **now** is classified (in production its selected path,
/// or, when none is selected, the set of its open paths: see [`judge_paths`]; a test
/// substitutes the path it wants the accept loop to see).
type PathClassifier = Arc<dyn Fn(&Connection) -> PathObservation + Send + Sync>;

/// A [`PathClassifier`] that can sit in a `Debug` structure.
#[derive(Clone)]
struct Classifier(PathClassifier);

impl std::fmt::Debug for Classifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Classifier")
    }
}

const PEER_ALPN: &[u8] = b"rustain/peer/2";
const INBOUND_CAPACITY: usize = 128;
const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Longest verdict this transport will read or write.
///
/// A verdict is an outcome, a class and a feed position — a few hundred bytes at
/// most. Bounding it is what stops a hostile receiver from answering a ping with
/// a stream it never ends.
const MAX_VERDICT_BYTES: usize = 4 * 1024;

/// How long either side waits for a verdict before calling the outcome unknown.
///
/// ⚠ A silent receiver must not stall the sender indefinitely, and a slow local
/// consumer must not hold a connection's stream queue forever.
const VERDICT_TIMEOUT: Duration = Duration::from_secs(20);

/// How long a connection with a relay path (or none) may have no selected path before the path
/// rules judge it anyway.
///
/// A connection that has a relay path open and no selected path may be about to select one,
/// and [`PathObservation::Other`] is denied, so it is given this long. A connection whose open
/// paths are all IP paths is not waited for: the iroh transport can leave such a connection
/// without a selected path for as long as it lives (a hosted runner's two peers on one host
/// never got one in 5 s), and there is nothing to wait for, since no relay is involved.
const PATH_SELECT_WAIT: Duration = Duration::from_secs(5);

/// Limits unadmitted connections so each may consume at most one frame buffer
/// without allowing remote handshakes to grow tasks and heap without bound.
const MAX_CONCURRENT_INBOUND_CONNECTIONS: usize = 64;
/// Bounds a peer's handshake, stream wait, and frame read while it holds a slot.
const INBOUND_CONNECTION_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// What one endpoint of a `relay pair-local` run is confined to (Story 26.2,
/// ADR-26-2-01 Amendment 1): the run's relay URL, and the run's CA as the only
/// certificate authority its relay client trusts. Public material only.
#[derive(Clone, Debug)]
pub struct RunScope {
    /// The one relay URL the run offers, canonical.
    pub relay_url: String,
    /// Trust exactly the run's CA (built from its public certificate).
    pub ca: ::iroh::tls::CaTlsConfig,
}

/// What the transport asks of the pairing state at every use of a route (R8): the
/// identity of the saved route that is current **now**, from the single current-authority
/// accessor. A route or a pairing-scoped relay staged under another identity (a
/// predecessor's, the same key and equal bytes included) is not used and earns no credit.
/// `None` is "nothing confirmed": unknown, absent or unreadable all deny.
pub trait RouteAuthority: Send + Sync + std::fmt::Debug {
    /// The revision of `peer`'s current saved route, ordinary or a pairing's.
    fn route_rev(&self, peer: &PeerId) -> Option<String>;
    /// The revision of `peer`'s route when a promoted pairing joined to that exact route
    /// stands; `None` otherwise.
    fn pairing_route_rev(&self, peer: &PeerId) -> Option<String>;
    /// Whether `tuple` is, **now**, the durable live probe-only grant it names (the exact
    /// ceremony, generation, alias, peer, relay and route revision). A proof lease is
    /// the volatile shadow of that grant: nothing is written for a lease whose grant is
    /// not this tuple on disk at the moment of the write.
    fn proof_tuple_current(&self, tuple: &AuthorityTuple) -> bool;
}

/// One peer's route: where to dial, the generation it was staged under, and the identity
/// of the saved route it was staged from (when it was staged from one).
#[derive(Clone, Debug)]
struct Route {
    address: EndpointAddr,
    generation: u64,
    /// The write revision of the saved route this came from. A route that carries one is
    /// used only while the current authority names that very revision.
    rev: Option<String>,
}

/// One peer's **proof lease**: where a pairing's liveness probe dials, the relays that
/// route added to the shared endpoint, and when it ends, for one ceremony. It is not a
/// [`Route`]: ordinary send, ping, probe and the dial map never read it, and no
/// connection made through it is cached. The deadline is the grant's own (the
/// original boot deadline, never a fresh window), and a lease ends with its grant: an
/// end names the ceremony, so a late end of one cannot take another's.
#[derive(Clone, Debug)]
struct ProofLease {
    ceremony: [u8; 16],
    /// The authority tuple the lease was staged for (the owner's leases always carry
    /// one): an end for another tuple of the same ceremony is a no-op.
    tuple: Option<AuthorityTuple>,
    address: EndpointAddr,
    relays: Vec<::iroh::RelayUrl>,
    /// The grant's **original** deadline: boot and suspend-inclusive reading, never a
    /// duration converted into a fresh window.
    deadline: Deadline,
    /// Retired by an end or an expiry: dead for every reader while its relays are still
    /// recorded as its own until they are withdrawn.
    retired: bool,
}

/// One relay a peer's route staged, and what scopes it: the relay URL and the exact
/// route revision a pairing named it for (`None` for an ordinary route's relay), as one
/// immutable record. A record is replaced whole and read by copy, so a URL from one
/// observation is never combined with a revision from another (R8c).
#[derive(Clone, Debug, PartialEq, Eq)]
struct StagedRelay {
    url: ::iroh::RelayUrl,
    /// The revision of the saved route a pairing staged this relay for: it carries
    /// traffic only while current authority names a promoted pairing joined to exactly it.
    rev: Option<String>,
}

impl StagedRelay {
    /// A relay of an ordinary route: the peer's own, with no pairing to confirm.
    #[cfg(test)]
    fn ordinary(url: ::iroh::RelayUrl) -> Self {
        Self { url, rev: None }
    }
}

/// The relays this endpoint knows and who may use them.
///
/// The endpoint's relay map is shared by everyone, so a relay that only one
/// peer's pairing route named must not become a path for any other peer, for
/// connections in either direction, nor an address this host advertises for itself.
#[derive(Debug)]
struct RelayScope {
    /// The operator's relays (configured, or the preset's defaults). Never
    /// withdrawn, usable by every peer.
    composed: Vec<::iroh::RelayUrl>,
    /// Relays added by one peer's route, for that peer alone, each with the revision it
    /// was staged for. The one live-route lock (R8c): held only to copy or to replace a
    /// record, never across the authority accessor or any I/O, and never while waiting
    /// for the roster lock.
    staged: parking_lot::Mutex<HashMap<PeerId, Vec<StagedRelay>>>,
    /// Where current authority is read from, once the composition installs it.
    authority: parking_lot::RwLock<Option<Arc<dyn RouteAuthority>>>,
    /// The proof leases (route and relays together, one registry so the two can never
    /// disagree), for that peer's liveness probe alone, until the deadline. Never
    /// consulted for an ordinary frame: see [`Self::allows_proof`].
    proof: parking_lot::Mutex<HashMap<PeerId, ProofLease>>,
    /// The **owner route lock** (R4): every registration, transfer, expiry and
    /// withdrawal of a route or a lease takes it, so none interleaves with another's
    /// check-then-remove. Held across the endpoint's own awaits, never across network
    /// proof I/O, and never while waiting for the roster lock.
    route_lock: tokio::sync::Mutex<()>,
    /// The clock leases expire on.
    clock: parking_lot::RwLock<Arc<dyn LeaseClock>>,
    /// How the accept loop reads the path a connection is on now.
    classify: parking_lot::RwLock<Classifier>,
    /// Named points where a test holds a registration or an expiry still (test builds).
    #[cfg(test)]
    pauses: parking_lot::Mutex<HashMap<&'static str, Arc<PausePoint>>>,
}

/// How a connection's path stands against what its peer may use, **now**.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arrival {
    /// An operator relay, this peer's own ordinary route, a direct path: anything an
    /// ordinary frame may arrive on.
    Ordinary,
    /// A relay only this peer's live proof lease named: a liveness probe may arrive,
    /// no frame.
    ProofOnly,
    /// A relay no route of this peer named: nothing.
    Denied,
}

/// What a request is, once its body is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    /// A content-free liveness probe.
    Probe,
    /// An ordinary signed frame bound for ingress.
    Frame,
}

/// Whether a request that has been **fully read** may be handed on, judged on the
/// path it is on at the handoff, not on a sample taken before its body arrived: a
/// path can migrate while the body is read, and a frame that began on an authorized
/// route must not be admitted by a sample that no longer holds.
fn admit_at_handoff(arrival: Arrival, request: Request) -> bool {
    match (arrival, request) {
        (Arrival::Ordinary, _) | (Arrival::ProofOnly, Request::Probe) => true,
        (Arrival::ProofOnly, Request::Frame) | (Arrival::Denied, _) => false,
    }
}

/// The reply path of a finished exchange: the one path that carried it, or `None`
/// when the selected path changed while the answer was awaited and so no path can be
/// credited with it. A migration is never read as either side of itself.
fn reply_path(before: PathObservation, after: PathObservation) -> Option<PathObservation> {
    (before == after).then_some(after)
}

/// What ends a proof lease, shared by the caller and by the independently scheduled
/// expiry (a task owns its own handles, so no later call is needed to end a lease).
#[derive(Clone)]
struct ProofEnder {
    endpoint: Endpoint,
    relays: Arc<RelayScope>,
    #[cfg(test)]
    ended: Arc<tokio::sync::Notify>,
}

impl ProofEnder {
    /// End `ceremony`'s lease for `peer` (only the lease of `tuple`, when one is named):
    /// under the owner route lock, retire it (dead for every reader, relays still
    /// recorded as its own), withdraw the relays nothing else names, and only then
    /// forget it. Cancelled anywhere in between, every relay on the endpoint still has a
    /// recorded owner. With `only_if_expired` the lease is retired only if its deadline
    /// has **passed on the suspend-inclusive clock as read under the lock**: one that was
    /// re-staged for later, or that a handoff already ended, is left alone. An end never
    /// withdraws a relay an ordinary route, another lease or the operator names.
    async fn end(
        &self,
        peer: &PeerId,
        ceremony: &[u8; 16],
        tuple: Option<&AuthorityTuple>,
        only_if_expired: bool,
    ) -> bool {
        let _routes = self.relays.route_lock.lock().await;
        let owned = {
            let now = self.relays.now();
            let mut proof = self.relays.proof.lock();
            let Some(lease) = proof.get_mut(peer) else {
                return true;
            };
            if lease.ceremony != *ceremony
                || tuple.is_some_and(|tuple| lease.tuple.as_ref() != Some(tuple))
            {
                return true;
            }
            // Declined: the clock read under the lock says the lease is still live (an
            // earlier read failed, or it was re-staged). The caller must keep watching.
            if only_if_expired && !lease.retired && lease.deadline.is_live(&now) {
                return false;
            }
            lease.retired = true;
            lease.relays.clone()
        };
        #[cfg(test)]
        self.relays.pause_point("end-before-withdraw").await;
        for url in &owned {
            if !self.relays.is_operators(url) && !self.relays.named_elsewhere(url, peer, ceremony) {
                self.endpoint.remove_relay(url).await;
            }
        }
        let mut proof = self.relays.proof.lock();
        if proof
            .get(peer)
            .is_some_and(|lease| lease.ceremony == *ceremony && lease.retired)
        {
            proof.remove(peer);
            #[cfg(test)]
            self.ended.notify_one();
        }
        true
    }
}

impl RelayScope {
    fn new(composed: Vec<::iroh::RelayUrl>) -> Self {
        Self {
            composed,
            staged: parking_lot::Mutex::new(HashMap::new()),
            authority: parking_lot::RwLock::new(None),
            proof: parking_lot::Mutex::new(HashMap::new()),
            route_lock: tokio::sync::Mutex::new(()),
            clock: parking_lot::RwLock::new(Arc::new(HostLeaseClock)),
            classify: parking_lot::RwLock::new(Classifier(Arc::new(observe_path))),
            #[cfg(test)]
            pauses: parking_lot::Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    fn pause_at(&self, name: &'static str) -> Arc<PausePoint> {
        let point = Arc::new(PausePoint::default());
        self.pauses.lock().insert(name, Arc::clone(&point));
        point
    }

    #[cfg(test)]
    async fn pause_point(&self, name: &'static str) {
        let point = self.pauses.lock().remove(name);
        if let Some(point) = point {
            point.reached.notify_one();
            point.resume.notified().await;
        }
    }

    /// Now on the lease clock.
    fn now(&self) -> ClockReading {
        self.clock.read().now()
    }

    /// Whether `lease` is live now: not retired, on its own boot, before its deadline.
    fn lease_live(&self, lease: &ProofLease) -> bool {
        !lease.retired && lease.deadline.is_live(&self.now())
    }

    /// The path `connection` is on now, as the accept loop classifies it.
    fn classify_path(&self, connection: &Connection) -> PathObservation {
        let classify = Arc::clone(&self.classify.read().0);
        classify(connection)
    }

    /// Whether `peer`'s unexpired **proof** route named the relay at `url`. A path
    /// that only this allows carries a liveness probe and nothing else.
    fn allows_proof(&self, peer: &PeerId, url: &str) -> bool {
        self.proof.lock().get(peer).is_some_and(|lease| {
            self.lease_live(lease) && lease.relays.iter().any(|relay| relay.as_str() == url)
        })
    }

    /// Whether any proof lease (live or not yet forgotten) still names `url`.
    fn proof_names(&self, url: &::iroh::RelayUrl) -> bool {
        self.proof
            .lock()
            .values()
            .any(|lease| lease.relays.contains(url))
    }

    /// Whether `url` is named by an ordinary route, or by a proof lease **other than**
    /// `ceremony`'s lease for `peer` (the one that is ending).
    fn named_elsewhere(&self, url: &::iroh::RelayUrl, peer: &PeerId, ceremony: &[u8; 16]) -> bool {
        self.staged
            .lock()
            .values()
            .any(|relays| relays.iter().any(|staged| &staged.url == url))
            || self.proof.lock().iter().any(|(other, lease)| {
                lease.relays.contains(url) && !(other == peer && lease.ceremony == *ceremony)
            })
    }

    fn is_operators(&self, url: &::iroh::RelayUrl) -> bool {
        self.composed.contains(url)
    }

    /// Where `peer` arriving on `path` stands. Only a **positively** classified path
    /// carries anything: a direct path, an operator relay or the relay this peer's own
    /// ordinary route named. A path nobody can name (no selected path while a relay or
    /// unknown path is open, or a transport this build does not know) is indeterminate and
    /// fails closed; a relay only a proof
    /// lease named carries a liveness probe and never a frame.
    fn arrival(&self, peer: &PeerId, path: &PathObservation) -> Arrival {
        match path {
            PathObservation::Direct => Arrival::Ordinary,
            PathObservation::Relayed { host } => {
                if self.allows(peer, host) {
                    Arrival::Ordinary
                } else if self.allows_proof(peer, host) {
                    Arrival::ProofOnly
                } else {
                    Arrival::Denied
                }
            }
            PathObservation::Other => Arrival::Denied,
        }
    }

    /// Whether `peer` may use the relay at `url`: an operator relay, or the relay
    /// this peer's own route named. Anything else is denied (default-deny): a relay
    /// nobody here recorded is not a path any peer is entitled to.
    fn allows(&self, peer: &PeerId, url: &str) -> bool {
        if self.composed.iter().any(|relay| relay.as_str() == url) {
            return true;
        }
        // The whole record is copied and the live-route lock released **before** the
        // authority accessor is asked (R8c): the accessor waits for the roster lock, and
        // the owner publishes a route while holding it.
        let record = self
            .staged
            .lock()
            .get(peer)
            .and_then(|relays| relays.iter().find(|relay| relay.url.as_str() == url))
            .cloned();
        let Some(record) = record else {
            return false;
        };
        // A relay a pairing added is that pairing's, at exactly the revision it was
        // staged for: a successor's (even for the same key), a revoke, or a state that
        // cannot be confirmed leaves it carrying nothing.
        let Some(rev) = record.rev else {
            return true;
        };
        let authority = self.authority.read().clone();
        authority
            .and_then(|authority| authority.pairing_route_rev(peer))
            .as_ref()
            == Some(&rev)
    }

    /// Whether `route` is still what current authority names for `peer`. A route staged
    /// without an identity (a local run, a test fixture) has nothing to compare; one that
    /// carries a revision needs an installed authority that names the same one.
    fn route_authorized(&self, peer: &PeerId, route: &Route) -> bool {
        let Some(rev) = &route.rev else {
            return true;
        };
        self.authority
            .read()
            .as_ref()
            .and_then(|authority| authority.route_rev(peer))
            .as_ref()
            == Some(rev)
    }

    /// `address` with only the operator's relays: what this host may say about
    /// itself to anyone. Every other relay (a pairing's, or one nobody recorded) is
    /// left out.
    fn publishable(&self, mut address: EndpointAddr) -> EndpointAddr {
        address.addrs.retain(|addr| match addr {
            TransportAddr::Relay(url) => self.composed.contains(url),
            _ => true,
        });
        address
    }
}

/// Whether `address` is inside what the joined run allows: only the run's own
/// relay, and only loopback sockets.
fn scope_admits(scope: &RunScope, address: &EndpointAddr) -> bool {
    run_admits(&scope.relay_url, address)
}

fn run_admits(run_relay: &str, address: &EndpointAddr) -> bool {
    let Ok(run_relay) = run_relay.parse::<::iroh::RelayUrl>() else {
        return false;
    };
    address.addrs.iter().all(|addr| match addr {
        TransportAddr::Relay(url) => *url == run_relay,
        TransportAddr::Ip(socket) => socket.ip().is_loopback(),
        _ => false,
    })
}

/// The relays the endpoint is composed with: the operator's own (configured, or
/// the preset's defaults), which no route may withdraw.
fn composed_relays_for(relay: &RelayMode) -> Result<Vec<::iroh::RelayUrl>, PeerTransportError> {
    Ok(match relay {
        RelayMode::Configured { urls } => parse_relay_urls(urls)?,
        RelayMode::N0Default => IrohRelayMode::Default
            .relay_map()
            .urls::<Vec<::iroh::RelayUrl>>(),
        RelayMode::Disabled => Vec::new(),
    })
}

/// The scope of the run this process joined at startup, if it joined one.
fn process_run_scope() -> Option<RunScope> {
    #[cfg(all(target_os = "linux", feature = "relay-server"))]
    {
        crate::adapters::cli::relay::pair_local::process_scope().map(|scope| scope.run_scope())
    }
    #[cfg(not(all(target_os = "linux", feature = "relay-server")))]
    {
        None
    }
}

/// The two identities derived from one Ed25519 public key.
///
/// `peer_id` is the stable domain identity. `endpoint_id` is transport-only
/// reachability data and must never enter room authority or provenance records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerEndpointIdentity {
    pub peer_id: PeerId,
    pub endpoint_id: EndpointId,
}

/// Derive the domain peer identity and iroh endpoint identifier from the same
/// Ed25519 public key.
pub fn derive_peer_endpoint_identity(
    public_key: &[u8],
) -> Result<PeerEndpointIdentity, PeerTransportError> {
    let key_bytes: [u8; 32] = public_key.try_into().map_err(|_| {
        PeerTransportError::Address(format!(
            "Ed25519 public key must be 32 bytes, got {}",
            public_key.len()
        ))
    })?;
    let peer_id = PeerId::from_public_key(&key_bytes)
        .map_err(|error| PeerTransportError::Address(error.to_string()))?;
    let endpoint_id = EndpointId::from_bytes(&key_bytes)
        .map_err(|error| PeerTransportError::Address(error.to_string()))?;
    Ok(PeerEndpointIdentity {
        peer_id,
        endpoint_id,
    })
}

/// iroh 1.0 adapter for the cross-host [`PeerTransport`] port.
///
/// # The composition, and why it starts where it does
///
/// Every endpoint is built from [`presets::Minimal`], which sets **only** the
/// rustls crypto provider — no relay and, decisively, **no address lookup**.
/// The relay is then layered on with `.relay_mode(…)` according to the
/// operator's [`RelayMode`]: `Disabled` adds nothing, `N0Default` adds the n0
/// list, `Configured` adds exactly the relays they named.
///
/// ⛔ Never `presets::N0`, and ⛔ never `presets::N0DisableRelay`: the latter is
/// `N0.apply(builder).relay_mode(Disabled)` — the **full** N0 preset, including
/// all three n0 address-lookup services, with the relay switched off
/// afterwards. Zero-phone-home has two halves, and starting from `Minimal` is
/// what closes the second one for free. ⛔ Never call `.address_lookup(…)`
/// either; that reopens it.
///
/// # What a relay observes (FR159-a)
///
/// A relay is a forward-only conduit for an end-to-end-encrypted session: it
/// carries packets and therefore observes the **social graph** — which endpoint
/// exchanged traffic with which, when, and how much. ⛔ No string in this tree
/// may claim it *cannot* read anything: this cut tests no confidentiality
/// property and may claim none.
pub struct IrohPeerTransport {
    endpoint: Endpoint,
    /// Who this transport can dial, and where. Fixed at bind from the dial map and
    /// grown or shrunk **per peer** by [`Self::stage_route`] / [`Self::remove_route`]:
    /// a peer that was never staged has no entry and cannot be dialled, whatever
    /// relays the endpoint knows.
    peer_addresses: Arc<parking_lot::RwLock<HashMap<PeerId, Route>>>,
    /// Signalled (test builds only) each time a proof lease is forgotten, so a test
    /// waits on the event and not on a delay.
    #[cfg(test)]
    proof_ended: Arc<tokio::sync::Notify>,
    /// Source of route generations: every stage and removal takes a new one, so a
    /// dial that started against an older route can never publish its connection.
    route_generation: std::sync::atomic::AtomicU64,
    /// Which relays are the operator's (composed, or the preset's defaults; never
    /// removed) and which a pairing route added for one peer alone. Shared with the
    /// accept loop so the scope is enforced inbound as well as outbound.
    relays: Arc<RelayScope>,
    /// The run this process joined, if any: it confines **every** route, not only
    /// the relay list the endpoint was composed with.
    scope: Option<RunScope>,
    /// Live outbound connections, each with the generation of the route it was
    /// dialed under: a connection is reused only while that route is current.
    connections: Arc<RwLock<HashMap<PeerId, (Connection, u64)>>>,
    inbound_rx: Mutex<Option<mpsc::Receiver<InboundFrame>>>,
    accept_cancel: CancellationToken,
    accept_task: Mutex<Option<JoinHandle<()>>>,
    /// The receiver-side probe decision, installed by the daemon composition.
    probe_gate: Arc<std::sync::OnceLock<Arc<dyn ProbeGate>>>,
    /// One probe outstanding per peer.
    probing: parking_lot::Mutex<std::collections::HashSet<PeerId>>,
    signing: ed25519_dalek::SigningKey,
}

impl std::fmt::Debug for IrohPeerTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohPeerTransport")
            .field("endpoint_id", &self.endpoint.id())
            .field("peer_count", &self.peer_addresses.read().len())
            .field("closed", &self.endpoint.is_closed())
            .finish_non_exhaustive()
    }
}

impl IrohPeerTransport {
    /// Bind an endpoint whose transport key is the same Ed25519 key used for
    /// signed peer envelopes, composing the operator's relay mode onto
    /// [`presets::Minimal`].
    ///
    /// ⚠ `relay` reaches **both** production binds — the daemon listener and
    /// the `peer ping` client. A mode honoured in one and not the other is a
    /// host whose ping takes a path its own listener would not.
    pub async fn bind(
        secret_key_bytes: [u8; 32],
        peer_addresses: HashMap<PeerId, PeerAddress>,
        relay: &RelayMode,
    ) -> Result<Self, PeerTransportError> {
        Self::compose(
            secret_key_bytes,
            peer_addresses,
            HashMap::new(),
            relay,
            true,
            process_run_scope().as_ref(),
        )
        .await
    }

    /// [`Self::bind`] for routes that come from saved routes: `revisions` names, per
    /// peer, the write revision of the saved route its address came from, so each initial
    /// route (and the relay a pairing named for it) is used only while that revision is
    /// still the current one.
    pub async fn bind_with_revisions(
        secret_key_bytes: [u8; 32],
        peer_addresses: HashMap<PeerId, PeerAddress>,
        revisions: HashMap<PeerId, String>,
        relay: &RelayMode,
    ) -> Result<Self, PeerTransportError> {
        Self::compose(
            secret_key_bytes,
            peer_addresses,
            revisions,
            relay,
            true,
            process_run_scope().as_ref(),
        )
        .await
    }

    /// Install where current authority is read from. Once the composition has paired
    /// state to consult, every route and pairing-scoped relay that carries a revision is
    /// compared with it at each use.
    pub fn use_route_authority(&self, authority: Arc<dyn RouteAuthority>) {
        *self.relays.authority.write() = Some(authority);
    }

    /// Bind inside one local pairing run (Story 26.2): the endpoint talks to that
    /// run's relay only and trusts exactly that run's CA for it.
    pub async fn bind_in_run(
        secret_key_bytes: [u8; 32],
        peer_addresses: HashMap<PeerId, PeerAddress>,
        relay: &RelayMode,
        scope: &RunScope,
    ) -> Result<Self, PeerTransportError> {
        Self::compose(
            secret_key_bytes,
            peer_addresses,
            HashMap::new(),
            relay,
            true,
            Some(scope),
        )
        .await
    }

    /// Bind with the direct (IP) transport removed, so the only way out is the
    /// relay the operator configured.
    ///
    /// ⚠ **Test builds only.** The gate is `p2p-test-utils` **and**
    /// `debug_assertions`, so no binary a release profile could ship — not even
    /// an `--all-features` one — has a path to this call (Story 18.4c review).
    ///
    /// It exists because *"with the direct path disabled (relay-only)"* is
    /// NFR72(a)'s literal wording, and on a single host loopback hole-punching
    /// otherwise wins inside the first round trip: measured, the same exchange
    /// observed `Relayed` once and `Direct` once. Asserting a relayed path
    /// without removing the direct transport would therefore be asserting a
    /// **race**, which is exactly what a deterministic control has to replace.
    ///
    /// ⛔ It is not a second composition. It enters the same [`Self::compose`],
    /// with the same preset and the same relay mode, and differs by one builder
    /// call — so it cannot drift into a double more forgiving than production.
    #[cfg(all(feature = "p2p-test-utils", debug_assertions))]
    pub async fn bind_without_direct_paths(
        secret_key_bytes: [u8; 32],
        peer_addresses: HashMap<PeerId, PeerAddress>,
        relay: &RelayMode,
    ) -> Result<Self, PeerTransportError> {
        Self::compose(
            secret_key_bytes,
            peer_addresses,
            HashMap::new(),
            relay,
            false,
            None,
        )
        .await
    }

    /// The one endpoint composition. `direct_paths` is `true` on every
    /// production path; only the test-gated entry above passes `false`.
    async fn compose(
        secret_key_bytes: [u8; 32],
        peer_addresses: HashMap<PeerId, PeerAddress>,
        revisions: HashMap<PeerId, String>,
        relay: &RelayMode,
        direct_paths: bool,
        scope: Option<&RunScope>,
    ) -> Result<Self, PeerTransportError> {
        let mut decoded = HashMap::with_capacity(peer_addresses.len());
        for (peer_id, address) in peer_addresses {
            // A stored entry this build cannot read — or one whose endpoint
            // does not derive the pinned key — must not take the listener
            // down: reach degrades ("dial nobody for that peer"), exactly as
            // an absent or malformed reach store does. Only an operator edit
            // or disk damage can produce this; every write path filters.
            let endpoint_addr = match decode_address(&address) {
                Ok(endpoint_addr) => endpoint_addr,
                Err(error) => {
                    tracing::warn!(%peer_id, %error, "ignoring an unreadable reach entry");
                    continue;
                }
            };
            match derive_peer_endpoint_identity(endpoint_addr.id.as_bytes()) {
                Ok(derived) if derived.peer_id == peer_id => {}
                Ok(_) => {
                    tracing::warn!(
                        %peer_id,
                        "ignoring a reach entry whose endpoint derives a different peer"
                    );
                    continue;
                }
                Err(error) => {
                    tracing::warn!(%peer_id, %error, "ignoring an unreadable reach entry");
                    continue;
                }
            }
            // A joined run reaches its own relay and loopback and nothing else, whatever
            // an earlier pairing left in the reach store.
            if scope.is_some_and(|scope| !scope_admits(scope, &endpoint_addr)) {
                tracing::warn!(%peer_id, "ignoring a reach entry outside this local run");
                continue;
            }
            decoded.insert(peer_id, endpoint_addr);
        }

        let mut builder = Endpoint::builder(presets::Minimal)
            .secret_key(::iroh::SecretKey::from_bytes(&secret_key_bytes))
            .alpns(vec![PEER_ALPN.to_vec()]);
        // The operator's relays include the preset's own: a route naming one of those
        // is the operator's relay, and withdrawing it later would cut everyone off.
        let composed_relays = composed_relays_for(relay)?;
        builder = match relay {
            // The shipped composition, byte-identical: adding nothing is what
            // `disabled` means, and it is what an install with no `relay.json`
            // has always had.
            RelayMode::Disabled => builder,
            RelayMode::N0Default => builder.relay_mode(IrohRelayMode::Default),
            RelayMode::Configured { urls } => {
                let parsed = parse_relay_urls(urls)?;
                builder.relay_mode(IrohRelayMode::custom(parsed))
            }
        };
        // Story 26.2 (ADR-26-2-01 Amendment 1): a process that joined a live
        // `relay pair-local` run talks to that run's relay and nothing else, trusts
        // exactly that run's CA for it (handed to this builder alone, no process
        // default), and binds loopback only. Every other process is untouched.
        let mut builder = match scope {
            None => builder,
            Some(scope) => {
                let outside = |what: &str| {
                    PeerTransportError::Address(format!(
                        "{what} is not part of this local run; a local run talks only to its own \
                         loopback relay"
                    ))
                };
                match relay {
                    RelayMode::Configured { urls }
                        if !urls.is_empty() && urls.iter().all(|url| *url == scope.relay_url) => {}
                    _ => return Err(outside("that relay configuration")),
                }
                // Relay only: a joined run has no IP socket at all, so every path is
                // the run's own relay (the one-host witness cannot quietly become a
                // direct loopback path and still claim a relayed round trip).
                // The captive-portal check would send `GET http://127.0.0.1/generate_204`
                // to whatever listens on port 80 of this host: a joined endpoint makes no
                // request outside its run (story 26.7, F267C-5).
                let mut net_report = ::iroh::endpoint::NetReportConfig::minimal();
                net_report.https_probes = true;
                builder
                    .ca_tls_config(scope.ca.clone())
                    .clear_ip_transports()
                    .net_report_config(net_report)
            }
        };
        if !direct_paths {
            // ⚠ Reachable only from the test-gated entry: every production
            // caller passes `true`. Removing the IP transport is what makes
            // *"the direct path disabled"* a fact rather than a hope.
            builder = builder.clear_ip_transports();
        }
        // ⚠ TEST BUILDS ONLY, and it is compiled out of every binary a profile
        // could ever ship: the gate is `p2p-test-utils` **and**
        // `debug_assertions`, so a `--all-features` release build does not
        // carry it either — a non-default feature alone is a convention, and
        // conventions drift (Story 18.4c review). The hermetic relay fixture
        // serves a self-signed certificate, and without this the handshake
        // fails in a way that reads exactly like a relay bug.
        #[cfg(all(feature = "p2p-test-utils", debug_assertions))]
        let builder = if scope.is_some() {
            // A local pairing run keeps its own verified trust even in a test build:
            // the relay's certificate is checked against the run CA, never skipped.
            builder
        } else {
            builder.ca_tls_config(::iroh::tls::CaTlsConfig::insecure_skip_verify())
        };
        let endpoint = builder
            .bind()
            .await
            .map_err(|error| PeerTransportError::Address(error.to_string()))?;
        // A route that names a relay the endpoint was not composed with (only a
        // confirmed pairing can put one in the dial map) gets that relay for its own
        // peer. An unpaired reach never does: the dial map filtered it to the
        // operator's set, so for every legacy host this loop adds nothing.
        let relays = Arc::new(RelayScope::new(composed_relays));
        let mut staged_relays = HashMap::new();
        for (peer, address) in &decoded {
            let extra: Vec<::iroh::RelayUrl> = relay_urls_of(address)
                .into_iter()
                .filter(|url| !relays.is_operators(url))
                .collect();
            for url in &extra {
                endpoint
                    .insert_relay(
                        url.clone(),
                        Arc::new(::iroh::RelayConfig::from(url.clone())),
                    )
                    .await;
            }
            if !extra.is_empty() {
                let rev = revisions.get(peer).cloned();
                staged_relays.insert(
                    peer.clone(),
                    extra
                        .into_iter()
                        .map(|url| StagedRelay {
                            url,
                            rev: rev.clone(),
                        })
                        .collect::<Vec<_>>(),
                );
            }
        }
        *relays.staged.lock() = staged_relays;
        let (inbound_tx, inbound_rx) = mpsc::channel(INBOUND_CAPACITY);
        let accept_cancel = CancellationToken::new();
        let signing = ed25519_dalek::SigningKey::from_bytes(&secret_key_bytes);
        let probe_gate = Arc::new(std::sync::OnceLock::new());
        let accept_task = tokio::spawn(accept_frames(
            endpoint.clone(),
            inbound_tx,
            accept_cancel.clone(),
            Arc::clone(&probe_gate),
            signing.clone(),
            Arc::clone(&relays),
        ));
        let route_generation = std::sync::atomic::AtomicU64::new(1);
        let initial = decoded
            .into_iter()
            .map(|(peer, address)| {
                let generation = route_generation.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                let rev = revisions.get(&peer).cloned();
                (
                    peer,
                    Route {
                        address,
                        generation,
                        rev,
                    },
                )
            })
            .collect();

        Ok(Self {
            endpoint,
            peer_addresses: Arc::new(parking_lot::RwLock::new(initial)),
            #[cfg(test)]
            proof_ended: Arc::new(tokio::sync::Notify::new()),
            route_generation,
            relays,
            scope: scope.cloned(),
            connections: Arc::new(RwLock::new(HashMap::new())),
            inbound_rx: Mutex::new(Some(inbound_rx)),
            accept_cancel,
            accept_task: Mutex::new(Some(accept_task)),
            probe_gate,
            probing: parking_lot::Mutex::new(std::collections::HashSet::new()),
            signing,
        })
    }

    /// Signalled each time a proof lease is forgotten (test builds).
    #[cfg(test)]
    pub(crate) fn proof_ended(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.proof_ended)
    }

    /// Hold the next registration that reaches `name` until the test lets it go (test
    /// builds): the way a test cancels, races or inspects a registration between its
    /// registry mutation and its endpoint work.
    #[cfg(test)]
    pub(crate) fn pause_at(&self, name: &'static str) -> Arc<PausePoint> {
        self.relays.pause_at(name)
    }

    #[cfg(test)]
    async fn pause_point(&self, name: &'static str) {
        self.relays.pause_point(name).await;
    }

    /// Install the receiver-side probe decision. Once, by the daemon composition;
    /// without it a probe is just another unreadable frame and the connection is
    /// closed, exactly as before probes existed.
    pub fn set_probe_gate(&self, gate: Arc<dyn ProbeGate>) -> bool {
        self.probe_gate.set(gate).is_ok()
    }

    /// Give this transport a route to one peer: where to dial them, and (for a
    /// relay-only address) the one relay that route needs.
    ///
    /// The route is **that peer's alone**. Nothing is added to any other peer's
    /// address, and a peer with no staged route still has no entry here, so
    /// knowing a relay never makes it dialable. The address must derive the peer
    /// it is staged for; one that does not is refused.
    pub async fn stage_route(
        &self,
        peer: &PeerId,
        address: &PeerAddress,
    ) -> Result<(), PeerTransportError> {
        self.stage_route_with(peer, address, None).await
    }

    /// [`Self::stage_route`] for a route that comes from a saved route: `rev` is the
    /// write revision of that entry. The route, and any relay a pairing named for it, is
    /// used only while the current authority names that same revision; a successor's
    /// (same key, even equal bytes) retires it, and so does anything unconfirmed.
    pub async fn stage_route_as(
        &self,
        peer: &PeerId,
        address: &PeerAddress,
        rev: &str,
    ) -> Result<(), PeerTransportError> {
        self.stage_route_with(peer, address, Some(rev)).await
    }

    async fn stage_route_with(
        &self,
        peer: &PeerId,
        address: &PeerAddress,
        rev: Option<&str>,
    ) -> Result<(), PeerTransportError> {
        let endpoint_addr = decode_address(address)?;
        match derive_peer_endpoint_identity(endpoint_addr.id.as_bytes()) {
            Ok(derived) if derived.peer_id == *peer => {}
            _ => {
                return Err(PeerTransportError::Address(
                    "the route's endpoint does not derive the peer it was staged for".to_owned(),
                ));
            }
        }
        if self
            .scope
            .as_ref()
            .is_some_and(|scope| !scope_admits(scope, &endpoint_addr))
        {
            return Err(PeerTransportError::Address(
                "that route is not part of this local run; a local run talks only to its own \
                 loopback relay"
                    .to_owned(),
            ));
        }
        let wanted: Vec<::iroh::RelayUrl> = relay_urls_of(&endpoint_addr)
            .into_iter()
            .filter(|url| !self.relays.is_operators(url))
            .collect();
        // Registration, like every transfer and withdrawal, runs under the owner route
        // lock: an expiry or an end of a lease cannot interleave with it.
        let _routes = self.relays.route_lock.lock().await;
        // Ownership is recorded BEFORE the relay is added to the shared endpoint, and
        // what the replaced route held stays recorded until it is withdrawn: a
        // request cancelled anywhere in here leaves every relay on the endpoint with
        // a recorded owner (and so denied to everyone else), never an unowned one.
        // Each relay is one whole record (URL and the revision it is staged for), replaced
        // by a single insert: what the predecessor held keeps its own revision until
        // withdrawn, what the successor adds carries the successor's, and no URL is ever
        // combined with a revision it was not staged for (R8c).
        let successor: Vec<StagedRelay> = wanted
            .iter()
            .map(|url| StagedRelay {
                url: url.clone(),
                rev: rev.map(str::to_owned),
            })
            .collect();
        let previous: Vec<::iroh::RelayUrl> = {
            let mut staged = self.relays.staged.lock();
            let held = staged.get(peer).cloned().unwrap_or_default();
            let mut owned: Vec<StagedRelay> = held
                .iter()
                .filter(|old| !wanted.contains(&old.url))
                .cloned()
                .collect();
            owned.extend(successor.iter().cloned());
            staged.insert(peer.clone(), owned);
            held.into_iter().map(|old| old.url).collect()
        };
        #[cfg(test)]
        self.pause_point("route-registered").await;
        for url in &wanted {
            self.endpoint
                .insert_relay(
                    url.clone(),
                    Arc::new(::iroh::RelayConfig::from(url.clone())),
                )
                .await;
        }
        // The new route is current first; the old connection goes after. A dial that
        // started under the old route can then no longer publish, and one that
        // published before the swap is removed here.
        let generation = self
            .route_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.peer_addresses.write().insert(
            peer.clone(),
            Route {
                address: endpoint_addr,
                generation,
                rev: rev.map(str::to_owned),
            },
        );
        if let Some((connection, _)) = self.connections.write().await.remove(peer) {
            connection.close(0u32.into(), b"route replaced");
        }
        // Withdraw what the replaced registration added and the new one does not
        // need, then (only then) forget that this peer owned it.
        let stale: Vec<::iroh::RelayUrl> = previous
            .into_iter()
            .filter(|url| !wanted.contains(url))
            .collect();
        self.withdraw_relays(peer, &stale).await;
        self.relays.staged.lock().insert(peer.clone(), successor);
        Ok(())
    }

    /// Take a peer's route back: forget where to dial them, close any connection
    /// to them, and withdraw the relays only their route had added.
    pub async fn remove_route(&self, peer: &PeerId) {
        let _routes = self.relays.route_lock.lock().await;
        self.peer_addresses.write().remove(peer);
        if let Some((connection, _)) = self.connections.write().await.remove(peer) {
            connection.close(0u32.into(), b"route removed");
        }
        let owned: Vec<::iroh::RelayUrl> = self
            .relays
            .staged
            .lock()
            .get(peer)
            .map(|relays| relays.iter().map(|relay| relay.url.clone()).collect())
            .unwrap_or_default();
        // Withdrawn first, forgotten after: cancelled in between, the relay is still
        // recorded as this peer's (denied to everyone else), never unowned.
        self.withdraw_relays(peer, &owned).await;
        self.relays.staged.lock().remove(peer);
    }

    /// Give this transport a **proof lease** to one peer for one ceremony: where a
    /// pairing's liveness probe dials, for `remaining` at most. `remaining` is what the
    /// grant itself has left on its original deadline, so asking again (a retry) never
    /// opens a fresh window. It is kept apart from every ordinary route: no ordinary
    /// send, ping, probe or dial map reads it, a connection made through it is never
    /// cached, and its relay is a path for that peer's probe alone. An independent pin
    /// of the same peer changes none of this.
    ///
    /// The lease ends by itself at its deadline whether or not anything else calls in
    /// (an independently scheduled task), and by [`Self::end_proof_route`] when its
    /// grant ends or is promoted.
    pub async fn stage_proof_route(
        &self,
        ceremony: &[u8; 16],
        peer: &PeerId,
        address: &PeerAddress,
        deadline: Deadline,
    ) -> Result<(), PeerTransportError> {
        self.stage_proof_inner(ceremony, None, peer, address, deadline)
            .await
    }

    /// [`Self::stage_proof_route`] for the lease of one authority tuple: the lease
    /// carries the whole tuple, and an end that names another tuple is a no-op.
    pub async fn stage_proof_lease(
        &self,
        tuple: &AuthorityTuple,
        peer: &PeerId,
        address: &PeerAddress,
        deadline: Deadline,
    ) -> Result<(), PeerTransportError> {
        self.stage_proof_inner(
            &tuple.ceremony.0,
            Some(tuple.clone()),
            peer,
            address,
            deadline,
        )
        .await
    }

    async fn stage_proof_inner(
        &self,
        ceremony: &[u8; 16],
        tuple: Option<AuthorityTuple>,
        peer: &PeerId,
        address: &PeerAddress,
        deadline: Deadline,
    ) -> Result<(), PeerTransportError> {
        let endpoint_addr = decode_address(address)?;
        match derive_peer_endpoint_identity(endpoint_addr.id.as_bytes()) {
            Ok(derived) if derived.peer_id == *peer => {}
            _ => {
                return Err(PeerTransportError::Address(
                    "the route's endpoint does not derive the peer it was staged for".to_owned(),
                ));
            }
        }
        if self
            .scope
            .as_ref()
            .is_some_and(|scope| !scope_admits(scope, &endpoint_addr))
        {
            return Err(PeerTransportError::Address(
                "that route is not part of this local run; a local run talks only to its own \
                 loopback relay"
                    .to_owned(),
            ));
        }
        let wanted: Vec<::iroh::RelayUrl> = relay_urls_of(&endpoint_addr)
            .into_iter()
            .filter(|url| !self.relays.is_operators(url))
            .collect();
        let _routes = self.relays.route_lock.lock().await;
        // The window is the grant's own and may have closed while this request waited
        // for the lock (or for anything before it): a lease is staged only inside it,
        // judged on the clock as read **now**, under the lock.
        if !deadline.is_live(&self.relays.now()) {
            return Err(PeerTransportError::Address(
                "the pairing's window is over; no proof route was staged".to_owned(),
            ));
        }
        // Ownership first, then the relay: a cancelled request leaves every relay on
        // the endpoint with a recorded owner.
        let previous = self
            .relays
            .proof
            .lock()
            .insert(
                peer.clone(),
                ProofLease {
                    ceremony: *ceremony,
                    tuple,
                    address: endpoint_addr,
                    relays: wanted.clone(),
                    deadline,
                    retired: false,
                },
            )
            .map(|lease| lease.relays)
            .unwrap_or_default();
        // The watcher is armed **before** the lease is exposed to anything that can be
        // cancelled or can wait: whatever interrupts the endpoint work below, the lease
        // has an owner that will retire it at its deadline.
        self.arm_proof_expiry(peer.clone(), *ceremony, deadline);
        #[cfg(test)]
        self.pause_point("after-lease-registered").await;
        for url in &wanted {
            self.endpoint
                .insert_relay(
                    url.clone(),
                    Arc::new(::iroh::RelayConfig::from(url.clone())),
                )
                .await;
        }
        let stale: Vec<_> = previous
            .into_iter()
            .filter(|url| !wanted.contains(url))
            .collect();
        self.withdraw_unused(&stale).await;
        Ok(())
    }

    /// End `ceremony`'s proof lease for `peer` now (its grant ended or was promoted),
    /// whether or not the peer is independently pinned. A lease of another ceremony is
    /// left alone, and so is every ordinary route. The work runs on a task of its own,
    /// so a caller that goes away halfway leaves nothing half done.
    pub async fn end_proof_route(&self, peer: &PeerId, ceremony: &[u8; 16]) {
        let ender = self.proof_ender();
        let (peer, ceremony) = (peer.clone(), *ceremony);
        let _ = tokio::spawn(async move { ender.end(&peer, &ceremony, None, false).await }).await;
    }

    /// [`Self::end_proof_route`] for exactly `tuple`'s lease: another tuple's lease (a
    /// replacement's, a retry's) is left alone.
    pub async fn end_proof_lease(&self, tuple: &AuthorityTuple) {
        let Ok(peer) = PeerId::parse(&tuple.peer) else {
            return;
        };
        let ender = self.proof_ender();
        let tuple = tuple.clone();
        let _ = tokio::spawn(async move {
            ender
                .end(&peer, &tuple.ceremony.0, Some(&tuple), false)
                .await;
        })
        .await;
    }

    fn proof_ender(&self) -> ProofEnder {
        ProofEnder {
            endpoint: self.endpoint.clone(),
            relays: Arc::clone(&self.relays),
            #[cfg(test)]
            ended: Arc::clone(&self.proof_ended),
        }
    }

    /// Arm the end of a lease at its deadline, independent of any later call. The
    /// watcher owns the lease's lifetime from this moment: it re-reads the
    /// suspend-inclusive boot clock in short slices (so a resume wakes it promptly, which
    /// a single runtime timer would not), and at the deadline takes the owner route lock,
    /// reads the clock and the lease again and retires **only** that lease: one that was
    /// ended meanwhile, re-staged for later or replaced is left alone, and no relay an
    /// ordinary route, another lease or the operator names is withdrawn.
    fn arm_proof_expiry(&self, peer: PeerId, ceremony: [u8; 16], deadline: Deadline) {
        let ender = self.proof_ender();
        let cancel = self.accept_cancel.clone();
        tokio::spawn(async move {
            // The watch ends only when the lease is retired (or no longer this one): a
            // transient clock failure that reads "not live" must not abandon it when the
            // locked reread in `end` finds the lease live after all.
            loop {
                loop {
                    let now = ender.relays.now();
                    let Some(left) = deadline.remaining(&now) else {
                        break;
                    };
                    tokio::select! {
                        () = cancel.cancelled() => return,
                        () = tokio::time::sleep(left.min(LEASE_RECHECK)) => {}
                    }
                }
                if ender.end(&peer, &ceremony, None, true).await {
                    return;
                }
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(LEASE_RECHECK) => {}
                }
            }
        });
    }

    /// Judge leases on `clock`: the owner passes the pairing journal's own clock, so a
    /// grant's deadline and the reading it is compared with are the same boot.
    pub(crate) fn use_lease_clock(&self, clock: Arc<dyn LeaseClock>) {
        *self.relays.clock.write() = clock;
    }

    /// Classify an accepted connection's path with `classify` instead of its selected
    /// path (test builds).
    #[cfg(test)]
    pub(crate) fn use_path_classifier(&self, classify: PathClassifier) {
        *self.relays.classify.write() = Classifier(classify);
    }

    /// A deadline `after` from now on the lease clock (test builds).
    #[cfg(test)]
    pub(crate) fn deadline_in(&self, after: Duration) -> Deadline {
        Deadline::after(&self.relays.now(), after)
    }

    /// The deadline of `peer`'s proof lease, if one is staged (test builds).
    #[cfg(test)]
    pub(crate) fn proof_lease_deadline(&self, peer: &PeerId) -> Option<Deadline> {
        self.relays
            .proof
            .lock()
            .get(peer)
            .map(|lease| lease.deadline)
    }

    /// The tuple of `peer`'s proof lease, if one is staged.
    #[must_use]
    pub fn proof_lease_tuple(&self, peer: &PeerId) -> Option<AuthorityTuple> {
        self.relays
            .proof
            .lock()
            .get(peer)
            .and_then(|lease| lease.tuple.clone())
    }

    /// Whether the shared endpoint holds the relay at `url`; **removes it** as it asks,
    /// so a test asks once, last (test builds).
    #[cfg(test)]
    pub(crate) async fn relay_registered(&self, url: &str) -> bool {
        self.endpoint
            .remove_relay(&url.parse::<::iroh::RelayUrl>().expect("relay url"))
            .await
            .is_some()
    }

    /// Whether `peer` may use the relay at `url` right now, by the scope's own rule
    /// (test builds).
    #[cfg(test)]
    pub(crate) fn relay_permits(&self, peer: &PeerId, url: &str) -> bool {
        self.relays.allows(peer, url)
    }

    /// Whether a frame from `peer` arriving over the relay `host` is an ordinary arrival
    /// (test builds).
    #[cfg(test)]
    pub(crate) fn relayed_arrival_is_ordinary(&self, peer: &PeerId, host: &str) -> bool {
        self.relays.arrival(
            peer,
            &PathObservation::Relayed {
                host: host.to_owned(),
            },
        ) == Arrival::Ordinary
    }

    /// Whether a live proof lease exists for `peer`.
    #[must_use]
    pub fn has_proof_route(&self, peer: &PeerId) -> bool {
        self.relays
            .proof
            .lock()
            .get(peer)
            .is_some_and(|lease| self.relays.lease_live(lease))
    }

    /// The relay URLs `peer`'s proof lease names.
    #[must_use]
    pub fn proof_route_relays(&self, peer: &PeerId) -> Vec<String> {
        self.relays
            .proof
            .lock()
            .get(peer)
            .map(|lease| {
                relay_urls_of(&lease.address)
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Withdraw relays no route (ordinary or proof) still names.
    async fn withdraw_unused(&self, urls: &[::iroh::RelayUrl]) {
        for url in urls {
            let used = self
                .relays
                .staged
                .lock()
                .values()
                .any(|relays| relays.iter().any(|staged| &staged.url == url))
                || self.relays.proof_names(url);
            if !used && !self.relays.is_operators(url) {
                self.endpoint.remove_relay(url).await;
            }
        }
    }

    /// Whether `ceremony`'s proof lease for `peer` is the live one **and** its exact tuple
    /// is the durable live probe-only grant now. The volatile lease is judged first and
    /// copied out, so no lease lock is held while the authority reads files. A lease that
    /// carries a tuple needs an installed authority that confirms it; a lease with none
    /// (a bare transport) has only the volatile check.
    fn proof_lease_authorized(&self, peer: &PeerId, ceremony: &[u8; 16]) -> bool {
        let tuple = {
            let proof = self.relays.proof.lock();
            let Some(lease) = proof
                .get(peer)
                .filter(|lease| lease.ceremony == *ceremony && self.relays.lease_live(lease))
            else {
                return false;
            };
            lease.tuple.clone()
        };
        let Some(tuple) = tuple else {
            return true;
        };
        let authority = self.relays.authority.read().clone();
        authority.is_some_and(|authority| authority.proof_tuple_current(&tuple))
    }

    /// One liveness probe of `peer` through `ceremony`'s **proof lease**, on a
    /// connection made for it alone and closed afterwards: nothing is cached or shared
    /// with ordinary traffic. The answer must verify against `peer`'s key; a path
    /// through a relay no route of this peer named is refused, and so is an exchange
    /// during which the selected path changed (no path can then be credited with the
    /// reply).
    pub async fn proof_probe(
        &self,
        ceremony: &[u8; 16],
        peer: &PeerId,
    ) -> Result<ProbeOutcome, ProbeFailure> {
        let route = {
            let proof = self.relays.proof.lock();
            proof
                .get(peer)
                // Live on the grant's own boot clock **at the moment of the probe**,
                // judged now and not when the lease was staged.
                .filter(|lease| lease.ceremony == *ceremony && self.relays.lease_live(lease))
                .map(|lease| lease.address.clone())
                .ok_or_else(|| {
                    ProbeFailure::Unreachable("no proof route for that pairing".to_owned())
                })?
        };
        if !self.probing.lock().insert(peer.clone()) {
            return Err(ProbeFailure::Outstanding);
        }
        struct Slot<'a>(
            &'a parking_lot::Mutex<std::collections::HashSet<PeerId>>,
            PeerId,
        );
        impl Drop for Slot<'_> {
            fn drop(&mut self) {
                self.0.lock().remove(&self.1);
            }
        }
        let _slot = Slot(&self.probing, peer.clone());
        let connection = tokio::time::timeout(
            Duration::from_secs(15),
            self.endpoint.connect(route, PEER_ALPN),
        )
        .await
        .map_err(|_| ProbeFailure::Unreachable("the dial timed out".to_owned()))?
        .map_err(|error| ProbeFailure::Unreachable(error.to_string()))?;
        let remote = derive_peer_endpoint_identity(connection.remote_id().as_bytes())
            .map_err(|error| ProbeFailure::Unreachable(error.to_string()))?;
        if remote.peer_id != *peer {
            connection.close(0u32.into(), b"peer identity mismatch");
            return Err(ProbeFailure::Mismatch);
        }
        // The dial awaited: the lease may have expired, been replaced or ended since the
        // check above. Nothing (no challenge) is opened or written for a lease that is
        // not this live one now.
        #[cfg(test)]
        self.relays.pause_point("proof-after-connect").await;
        if !self.proof_lease_authorized(peer, ceremony) {
            connection.close(0u32.into(), b"proof lease ended");
            return Err(ProbeFailure::Unreachable(
                "the proof lease ended while connecting".to_owned(),
            ));
        }
        // The challenge is written only while the lease is still this exact durable
        // tuple, judged again after the stream is opened (that await can outlast it).
        let authorized = || self.proof_lease_authorized(peer, ceremony);
        let outcome = self
            .probe_exchange_core(
                &connection,
                &observe_path,
                Some(WriteGate {
                    authorized: &authorized,
                    pause: "proof-before-write",
                    refusal: "the proof lease ended before the challenge was written",
                }),
            )
            .await;
        connection.close(0u32.into(), b"proof probe done");
        let outcome = outcome?;
        stable_observation(outcome)
    }

    /// Withdraw pairing relays that `owner`'s route no longer needs, unless another
    /// peer's route still names them. An operator relay is never withdrawn.
    async fn withdraw_relays(&self, owner: &PeerId, urls: &[::iroh::RelayUrl]) {
        for url in urls {
            let used_elsewhere = self.relays.staged.lock().iter().any(|(other, relays)| {
                other != owner && relays.iter().any(|staged| &staged.url == url)
            });
            if !used_elsewhere && !self.relays.proof_names(url) && !self.relays.is_operators(url) {
                self.endpoint.remove_relay(url).await;
            }
        }
    }

    /// The relay URLs `peer`'s staged route names, so a caller can judge whether a
    /// path really is the one the pairing agreed.
    #[must_use]
    pub fn route_relays(&self, peer: &PeerId) -> Vec<String> {
        // A route that is not the current authority's names no relay to credit.
        let route = self.peer_addresses.read().get(peer).cloned();
        route
            .filter(|route| self.relays.route_authorized(peer, route))
            .map(|route| {
                relay_urls_of(&route.address)
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The revision of the saved route `peer`'s live route was staged from, if it was
    /// staged from one: what a caller compares with the current saved route to know the
    /// live route is not a predecessor's.
    #[must_use]
    pub fn route_rev(&self, peer: &PeerId) -> Option<String> {
        self.peer_addresses
            .read()
            .get(peer)
            .and_then(|route| route.rev.clone())
    }

    /// The relay this endpoint holds a **connected** session with right now, if any:
    /// the observation that the relay's TLS handshake verified and its admission
    /// check admitted this key.
    #[must_use]
    pub fn connected_home_relay(&self) -> Option<String> {
        use ::iroh::Watcher as _;

        self.endpoint
            .home_relay_status()
            .get()
            .into_iter()
            .find(|status| status.is_connected())
            .map(|status| status.url().to_string())
    }

    /// The generation of `peer`'s current route, if it has one. It changes whenever
    /// the route is staged again and disappears when the route is removed.
    #[must_use]
    pub fn route_generation(&self, peer: &PeerId) -> Option<u64> {
        self.peer_addresses
            .read()
            .get(peer)
            .map(|route| route.generation)
    }

    /// Whether this transport holds a route to `peer`.
    #[must_use]
    pub fn has_route(&self, peer: &PeerId) -> bool {
        self.peer_addresses.read().contains_key(peer)
    }

    /// Probe `peer`: one fixed, content-free challenge and its authenticated,
    /// correlated answer.
    ///
    /// Reach is reported **only** for an answer that echoes this challenge's nonce
    /// and carries the peer's own signature over it, and the path comes from the
    /// connection that carried the challenge. One probe per peer at a time, and
    /// two seconds for the answer once the challenge is written.
    pub async fn probe(&self, peer: &PeerId) -> Result<ProbeOutcome, ProbeFailure> {
        struct Slot<'a>(
            &'a parking_lot::Mutex<std::collections::HashSet<PeerId>>,
            PeerId,
        );
        impl Drop for Slot<'_> {
            fn drop(&mut self) {
                self.0.lock().remove(&self.1);
            }
        }
        if !self.probing.lock().insert(peer.clone()) {
            return Err(ProbeFailure::Outstanding);
        }
        let _slot = Slot(&self.probing, peer.clone());
        let (connection, generation) =
            tokio::time::timeout(Duration::from_secs(15), self.connection_at(peer))
                .await
                .map_err(|_| ProbeFailure::Unreachable("the dial timed out".to_owned()))?
                .map_err(|error| ProbeFailure::Unreachable(error.to_string()))?;
        // The challenge is written only while the route this connection was made under is
        // still the peer's current authorized one and the path is still permitted, judged
        // again after the stream is open (R3a, R3b, R7); and the answer is credited only
        // if that is still so when it is in (a successor under the same key is another
        // route).
        let authorized =
            || self.route_is_current(peer, generation) && self.path_permitted(peer, &connection);
        let outcome = self
            .probe_exchange_core(
                &connection,
                &observe_path,
                Some(WriteGate {
                    authorized: &authorized,
                    pause: "probe-before-write",
                    refusal: "the route changed before the challenge was written",
                }),
            )
            .await?;
        #[cfg(test)]
        self.pause_point("probe-before-credit").await;
        if !authorized() {
            return Err(ProbeFailure::Unreachable(
                "the route changed while the probe was in flight".to_owned(),
            ));
        }
        Ok(outcome)
    }

    /// The probe itself, over `connection`: one fixed challenge and its answer.
    #[cfg(test)]
    async fn probe_exchange(&self, connection: &Connection) -> Result<ProbeOutcome, ProbeFailure> {
        self.probe_exchange_observing(connection, &observe_path)
            .await
    }

    /// [`Self::probe_exchange`] with the path observer named: the path is observed
    /// once as the challenge is sent and **again after the answer is in**, and the
    /// outcome carries the later one, with whether the two agreed. A reply is credited
    /// to the path observed for it, never to one sampled before it.
    #[cfg(test)]
    async fn probe_exchange_observing(
        &self,
        connection: &Connection,
        observe: &(dyn Fn(&Connection) -> PathObservation + Sync),
    ) -> Result<ProbeOutcome, ProbeFailure> {
        self.probe_exchange_core(connection, observe, None).await
    }

    /// [`Self::probe_exchange_observing`] with an optional gate on the **write**: after
    /// the stream is open and before the challenge is written, the gate must still
    /// hold, or nothing is written.
    async fn probe_exchange_core(
        &self,
        connection: &Connection,
        observe: &(dyn Fn(&Connection) -> PathObservation + Sync),
        gate: Option<WriteGate<'_>>,
    ) -> Result<ProbeOutcome, ProbeFailure> {
        let mut nonce = [0_u8; 16];
        rand_core::RngCore::try_fill_bytes(&mut rand_core::OsRng, &mut nonce)
            .map_err(|error| ProbeFailure::Unreachable(error.to_string()))?;
        let started = std::time::Instant::now();
        // One deadline for the whole exchange: acquiring the stream, writing the
        // challenge and reading the answer. A peer that withholds stream credit or
        // never answers cannot hold the per-peer slot (or an owner permit) past it.
        let exchange = async {
            let (mut send, mut recv) = connection
                .open_bi()
                .await
                .map_err(|error| ProbeFailure::Unreachable(error.to_string()))?;
            #[cfg(test)]
            if let Some(gate) = &gate {
                self.pause_point(gate.pause).await;
            }
            if let Some(gate) = &gate {
                if !(gate.authorized)() {
                    return Err(ProbeFailure::Unreachable(gate.refusal.to_owned()));
                }
            }
            send.write_all(&probe::challenge_bytes(&nonce))
                .await
                .map_err(|error| ProbeFailure::Unreachable(error.to_string()))?;
            send.finish()
                .map_err(|error| ProbeFailure::Unreachable(error.to_string()))?;
            let sent_on = observe(connection);
            let bytes = recv
                .read_to_end(probe::MAX_PROBE_BYTES)
                .await
                .map_err(|_| ProbeFailure::NoReply)?;
            let answered_on = observe(connection);
            Ok::<_, ProbeFailure>((bytes, sent_on, answered_on))
        };
        let (bytes, sent_on, answered_on) =
            match tokio::time::timeout(PROBE_TIMEOUT, exchange).await {
                Ok(outcome) => outcome?,
                Err(_) => return Err(ProbeFailure::NoReply),
            };
        let rtt = started.elapsed();
        let challenger = self.signing.verifying_key().to_bytes();
        let responder: [u8; 32] = *connection.remote_id().as_bytes();
        probe::judge_answer(&bytes, &nonce, &challenger, &responder)?;
        let (path, path_stable) = match reply_path(sent_on, answered_on.clone()) {
            Some(path) => (path, true),
            None => (answered_on, false),
        };
        Ok(ProbeOutcome {
            rtt,
            path,
            path_stable,
        })
    }

    async fn connection(&self, peer: &PeerId) -> Result<Connection, PeerTransportError> {
        self.connection_at(peer)
            .await
            .map(|(connection, _generation)| connection)
    }

    /// Wait for the cached connection to `peer`, if there is one, to have a selected path, so
    /// that the reuse check below judges its path and not the moment before it was named. The
    /// connection map is not held while waiting.
    async fn cached_path_selected(&self, peer: &PeerId) {
        let cached = self
            .connections
            .read()
            .await
            .get(peer)
            .map(|(connection, _)| connection.clone());
        if let Some(connection) = cached {
            selected_path(&connection).await;
        }
    }

    /// A connection to `peer` and the generation of the route it was made under.
    async fn connection_at(&self, peer: &PeerId) -> Result<(Connection, u64), PeerTransportError> {
        self.cached_path_selected(peer).await;
        {
            let mut connections = self.connections.write().await;
            if let Some((connection, generation)) = connections.get(peer) {
                if connection.close_reason().is_none()
                    && self.route_is_current(peer, *generation)
                    && self.path_permitted(peer, connection)
                {
                    return Ok((connection.clone(), *generation));
                }
                connection.close(0u32.into(), b"path not permitted");
            }
            connections.remove(peer);
        }
        self.dial(peer).await?;
        let connections = self.connections.read().await;
        match connections.get(peer) {
            Some((connection, generation)) if self.route_is_current(peer, *generation) => {
                Ok((connection.clone(), *generation))
            }
            _ => Err(PeerTransportError::Unreachable(peer.clone())),
        }
    }

    /// Open the stream a frame travels on, and decide **after** that await whether this
    /// peer's route is still the one authority names (R8a, R8c): the whole live route
    /// (the route's revision and the relay path's record) is copied and compared with a
    /// fresh decision at the moment before the first byte. A route replaced, revoked or
    /// no longer confirmed while the stream was being opened writes nothing.
    async fn open_authorized(
        &self,
        peer: &PeerId,
    ) -> Result<
        (
            Connection,
            ::iroh::endpoint::SendStream,
            ::iroh::endpoint::RecvStream,
        ),
        PeerTransportError,
    > {
        let (connection, generation) = self.connection_at(peer).await?;
        let (send, recv) = connection
            .open_bi()
            .await
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        selected_path(&connection).await;
        #[cfg(test)]
        self.relays.pause_point("send-stream-open").await;
        if !self.route_is_current(peer, generation) || !self.path_permitted(peer, &connection) {
            connection.close(0u32.into(), b"route changed");
            return Err(PeerTransportError::Unreachable(peer.clone()));
        }
        Ok((connection, send, recv))
    }

    /// Whether the path `connection` is on right now is one `peer` may use for an
    /// ordinary frame (R7): a direct path, an operator relay, or the relay this peer's own
    /// current authorized route named. A relay scoped only to another peer, a relay no
    /// route named, a proof-only relay and a path nobody can name (`Other`: no selected
    /// path while a relay, unknown or no path is open, or a transport this build does not
    /// know) are denied; `Other` is never treated as direct. A connection with no selected
    /// path whose open paths are all IP paths is direct (see [`judge_paths`]). Judged at every reuse and again at the actual dispatch, not only
    /// when the connection was dialed: a path can migrate afterwards. This is the path
    /// **observed** at that moment; a path that appears only between two observations is
    /// the accepted residual.
    fn path_permitted(&self, peer: &PeerId, connection: &Connection) -> bool {
        match self.relays.classify_path(connection) {
            PathObservation::Direct => true,
            PathObservation::Relayed { host } => self.relays.allows(peer, &host),
            PathObservation::Other => false,
        }
    }

    /// Whether `generation` is still `peer`'s current route.
    fn route_is_current(&self, peer: &PeerId, generation: u64) -> bool {
        // The route is copied out first: the authority may read files, and no route lock
        // is held across that.
        let route = self.peer_addresses.read().get(peer).cloned();
        route.is_some_and(|route| {
            route.generation == generation && self.relays.route_authorized(peer, &route)
        })
    }

    /// Cache a freshly dialed connection, **only** if the route it was dialed under
    /// is still the peer's current one and its path stays inside the relays this
    /// peer may use. Otherwise it is closed: a dial that raced a removal or a
    /// replacement must not bring the route back.
    async fn publish_connection(
        &self,
        peer: &PeerId,
        generation: u64,
        connection: Connection,
    ) -> Result<(), PeerTransportError> {
        let mut connections = self.connections.write().await;
        if self.endpoint.is_closed() {
            connection.close(0u32.into(), b"transport closed");
            return Err(PeerTransportError::Closed);
        }
        if !self.route_is_current(peer, generation) {
            connection.close(0u32.into(), b"route changed");
            return Err(PeerTransportError::Unreachable(peer.clone()));
        }
        if let PathObservation::Relayed { host } = observe_path(&connection) {
            if !self.relays.allows(peer, &host) {
                connection.close(0u32.into(), b"relay not permitted for this peer");
                return Err(PeerTransportError::Address(
                    "the connection took a relay that belongs to another peer's route".to_owned(),
                ));
            }
        }
        if let Some((existing, existing_generation)) = connections.get(peer) {
            if existing.close_reason().is_none() && *existing_generation == generation {
                connection.close(0u32.into(), b"duplicate connection");
                return Ok(());
            }
        }
        connections.insert(peer.clone(), (connection, generation));
        Ok(())
    }

    /// Number of cached live connections, exposed for lifecycle conformance.
    pub async fn active_connection_count(&self) -> usize {
        let mut connections = self.connections.write().await;
        connections.retain(|_, (connection, _)| connection.close_reason().is_none());
        connections.len()
    }

    /// Run `sink` whenever this endpoint has a **publishable** own address —
    /// now, and each time it or its relay session changes (Story 18.4c, AC3).
    ///
    /// # Why a watcher and ⛔ never `Endpoint::online()`
    ///
    /// `Endpoint::addr()` returns whatever is known *now*, and its own doc
    /// directs callers to await `online()` first — but `online()` **pends
    /// forever when no relay is configured**, which is exactly the `disabled`
    /// host. So the bind-time publish stays as it is (a relay-less record on a
    /// relay-enabled host is the honest fact at that instant), and this loop
    /// corrects it the moment a home relay is actually established.
    ///
    /// # The current value is emitted first (Story 18.4c review)
    ///
    /// ⚑ `updated()` completes only on a value **newer** than the watcher's
    /// creation snapshot. A relay established between the bind-time publish and
    /// this watcher's creation is therefore the *initial* value and would never
    /// be reported — leaving the self reach record and every later ticket
    /// relay-less until the next network change. Emitting the current value
    /// first closes that window, and `publish_self_reach_on_change` already
    /// suppresses the unchanged case.
    ///
    /// # An address naming a relay is published only once its session is up
    ///
    /// ⛔ iroh publishes a relay into the address the moment it is **selected**
    /// — `RelayConnectionState::Connecting`, before the dial — and the address
    /// watcher carries no state. Publishing that would advertise (and mint into
    /// tickets) a relay this host has no session with (Story 18.4c review,
    /// owner ruling). So a relay-bearing address is sunk only when
    /// [`Endpoint::home_relay_status`] reports that relay `Connected`; a
    /// relay-less address is always publishable.
    ///
    /// ⛔ No sleep, ⛔ no unbounded await, ⛔ no polling: it returns when the
    /// token is cancelled or the endpoint's last clone is dropped.
    pub async fn republish_address_on_change(
        &self,
        cancel: CancellationToken,
        mut sink: impl FnMut(PeerAddress),
    ) {
        use ::iroh::Watcher as _;

        let mut addresses = self.endpoint.watch_addr();
        let mut relay_status = self.endpoint.home_relay_status();
        let mut current = addresses.get();
        loop {
            // What this host says about itself never names a relay that exists
            // only for one peer's pairing route.
            let advertised = self.relays.publishable(current.clone());
            let ready = relay_sessions_ready(&advertised, &relay_status.get());
            if ready {
                match serde_json::to_vec(&advertised) {
                    Ok(bytes) => match PeerAddress::from_bytes(bytes) {
                        Ok(address) => sink(address),
                        Err(error) => {
                            tracing::warn!(%error, "this host's changed address did not encode");
                        }
                    },
                    Err(error) => {
                        tracing::warn!(%error, "this host's changed address did not encode");
                    }
                }
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                updated = addresses.updated() => {
                    let Ok(addr) = updated else {
                        // The last `Endpoint` clone is gone; there is nothing
                        // left to observe and nothing to report.
                        return;
                    };
                    current = addr;
                }
                changed = relay_status.updated() => {
                    // The address did not move; the relay's *session* did.
                    // Re-evaluate readiness against the fresh status — this is
                    // the arm that publishes a selected relay once it connects.
                    if changed.is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// The home relays this endpoint **holds sessions with**, as `(url,
    /// connected)` (Story 18.4c, AC1's positive control).
    ///
    /// ⚠ Test builds only: the gate is `p2p-test-utils` **and**
    /// `debug_assertions`, so no release profile can carry it. This is the
    /// observation AC1 named — the *composed endpoint's* own report of which
    /// relay it uses, ⛔ not a pre-composition domain value a mutant beside the
    /// composition could satisfy.
    #[cfg(all(feature = "p2p-test-utils", debug_assertions))]
    #[must_use]
    pub fn home_relay_sessions(&self) -> Vec<(String, bool)> {
        use ::iroh::Watcher as _;

        self.endpoint
            .home_relay_status()
            .get()
            .into_iter()
            .map(|status| (status.url().to_string(), status.is_connected()))
            .collect()
    }

    /// Await the first home relay this endpoint **holds a session with**, and
    /// return its URL (Story 18.4c, AC1's positive control).
    ///
    /// ⚠ Test builds only, same gate as [`Self::home_relay_sessions`]. Event-
    /// driven ⛔ not polled: the current value is checked first (a relay
    /// connected before this watcher existed must not be missed), then each
    /// subsequent status change.
    #[cfg(all(feature = "p2p-test-utils", debug_assertions))]
    pub async fn await_connected_home_relay(&self) -> String {
        use ::iroh::Watcher as _;

        let mut watcher = self.endpoint.home_relay_status();
        loop {
            if let Some(status) = watcher.get().iter().find(|status| status.is_connected()) {
                return status.url().to_string();
            }
            if watcher.updated().await.is_err() {
                // The last `Endpoint` clone is gone; there is nothing to await.
                return String::new();
            }
        }
    }

    /// The endpoint's net-report and portmap counters, as `(reports,
    /// portmap_attempts)` (Story 18.4c, test gate 15).
    ///
    /// ⚠ Compiled **only** into the test build. `p2p-test-utils` is a
    /// non-default cargo key, so the shipped binary gains no accessor and no
    /// caller — an observability surface whose only caller is a test is the
    /// mechanism-without-a-trigger class this epic keeps paying for, and
    /// keeping it out of the release build is how this one avoids joining it.
    ///
    /// Under [`presets::Minimal`] both must stay at zero whatever the
    /// destination, which is the one **host-blind-proof** leg of the
    /// zero-phone-home claim: the counters name no host, so a claim about
    /// *which* host was contacted cannot rest on them alone.
    #[cfg(feature = "p2p-test-utils")]
    #[must_use]
    pub fn net_report_counters(&self) -> (u64, u64) {
        let metrics = self.endpoint.metrics();
        (
            metrics.net_report.reports.get(),
            metrics.net_report.portmap_attempts.get(),
        )
    }

    /// Bytes this endpoint has sent to **a** relay — ⛔ not to a named one.
    ///
    /// Useful only as a positive control: paired with a structurally
    /// single-entry relay map, "bytes to a relay" can mean bytes to just one
    /// relay. ⚠ With `iroh-metrics/metrics` off this returns a hardcoded `0`
    /// rather than failing to compile, which is exactly why the assertion that
    /// uses it is a `> 0` control.
    #[cfg(feature = "p2p-test-utils")]
    #[must_use]
    pub fn relay_bytes_sent(&self) -> u64 {
        self.endpoint.metrics().socket.send_relay.get()
    }
}

impl IrohPeerTransport {
    /// Send one room link frame over a route that exists for this call alone (AD-2803).
    ///
    /// An introduced member has no pairing, so no route of its own is staged anywhere. The
    /// caller names the member's key and home relay in a [`RoomRoute`]; this dials a
    /// relay-only address for exactly that, checks the far end is the key it named, writes the
    /// frame on one bidirectional stream, reads the receiver's verdict as [`Self::send_to`]
    /// does, and closes. ⛔ It writes nothing back: not `peer_addresses`, not the connection
    /// cache, not a staged relay, not the pin list. The relay must be one this host may already
    /// use for that peer (an operator relay or the peer's own staged route); a relay named only
    /// by a room descriptor is not.
    ///
    /// # Errors
    ///
    /// The transport is closed, the route's key does not belong to its peer, its relay is not
    /// allowed, the frame is above the frame cap, or the dial, the identity check or the write
    /// failed. A verdict that cannot be read is not an error: it is an unanswered frame.
    pub async fn send_room_frame(
        &self,
        route: &RoomRoute,
        envelope: AgentEnvelope<Value>,
    ) -> Result<FrameVerdict, PeerTransportError> {
        if self.endpoint.is_closed() {
            return Err(PeerTransportError::Closed);
        }
        let peer = route.peer();
        if !peer.matches_public_key(route.public_key()) {
            return Err(PeerTransportError::Address(
                "the room route's key does not belong to its peer".to_owned(),
            ));
        }
        if !self.relays.allows(peer, route.relay()) {
            return Err(PeerTransportError::Address(
                "the relay of this room route is not one this host may use for the peer".to_owned(),
            ));
        }
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(PeerTransportError::Send(format!(
                "frame exceeds {MAX_FRAME_BYTES} bytes"
            )));
        }
        let address = decode_address(&relay_only_address(route.public_key(), route.relay())?)?;
        let connection =
            tokio::time::timeout(ROOM_DIAL_TIMEOUT, self.endpoint.connect(address, PEER_ALPN))
                .await
                .map_err(|_| {
                    PeerTransportError::Dial("the room route did not answer in time".to_owned())
                })?
                .map_err(|error| PeerTransportError::Dial(error.to_string()))?;
        let remote = derive_peer_endpoint_identity(connection.remote_id().as_bytes())?;
        if remote.peer_id != *peer {
            connection.close(0u32.into(), b"peer identity mismatch");
            return Err(PeerTransportError::SignatureInvalid(
                "transport endpoint identifier does not match PeerId".to_owned(),
            ));
        }
        selected_path(&connection).await;
        if !self.path_permitted(peer, &connection) {
            connection.close(0u32.into(), b"route not permitted");
            return Err(PeerTransportError::Unreachable(peer.clone()));
        }
        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        send.write_all(&bytes)
            .await
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        send.finish()
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        let path = observe_path(&connection);
        // Past the write a failure is an unknown outcome, never a send failure.
        let reply =
            tokio::time::timeout(VERDICT_TIMEOUT, recv.read_to_end(MAX_VERDICT_BYTES)).await;
        connection.close(0u32.into(), b"room frame sent");
        Ok(match reply {
            Ok(Ok(reply)) => decode_verdict(&reply, path).unwrap_or_else(FrameVerdict::unanswered),
            Ok(Err(_)) | Err(_) => FrameVerdict::unanswered(),
        })
    }
}

impl Drop for IrohPeerTransport {
    fn drop(&mut self) {
        self.accept_cancel.cancel();
    }
}

#[async_trait]
impl PeerTransport for IrohPeerTransport {
    fn local_address(&self) -> Result<PeerAddress, PeerTransportError> {
        if self.endpoint.is_closed() {
            return Err(PeerTransportError::Closed);
        }
        // Never a relay that exists only for one peer's pairing route.
        let bytes = serde_json::to_vec(&self.relays.publishable(self.endpoint.addr()))
            .map_err(|error| PeerTransportError::Address(error.to_string()))?;
        PeerAddress::from_bytes(bytes)
    }

    async fn dial(&self, peer: &PeerId) -> Result<(), PeerTransportError> {
        if self.endpoint.is_closed() {
            return Err(PeerTransportError::Closed);
        }
        self.cached_path_selected(peer).await;
        {
            let mut connections = self.connections.write().await;
            if let Some((connection, generation)) = connections.get(peer) {
                if connection.close_reason().is_none()
                    && self.route_is_current(peer, *generation)
                    && self.path_permitted(peer, connection)
                {
                    return Ok(());
                }
            }
            connections.remove(peer);
        }
        let route = self
            .peer_addresses
            .read()
            .get(peer)
            .cloned()
            .ok_or_else(|| PeerTransportError::Unreachable(peer.clone()))?;
        // Nothing is dialed over a route the current authority no longer names (a
        // predecessor's revision, or state that cannot be confirmed).
        if !self.relays.route_authorized(peer, &route) {
            return Err(PeerTransportError::Address(
                "the saved route this transport holds is no longer the current one".to_owned(),
            ));
        }
        let connection = self
            .endpoint
            .connect(route.address, PEER_ALPN)
            .await
            .map_err(|error| {
                if self.endpoint.is_closed() {
                    PeerTransportError::Closed
                } else {
                    PeerTransportError::Dial(error.to_string())
                }
            })?;
        let remote = derive_peer_endpoint_identity(connection.remote_id().as_bytes())?;
        if remote.peer_id != *peer {
            connection.close(0u32.into(), b"peer identity mismatch");
            return Err(PeerTransportError::SignatureInvalid(
                "transport endpoint identifier does not match PeerId".to_owned(),
            ));
        }
        self.publish_connection(peer, route.generation, connection)
            .await
    }

    async fn send_to(
        &self,
        peer: &PeerId,
        envelope: AgentEnvelope<Value>,
    ) -> Result<FrameVerdict, PeerTransportError> {
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(PeerTransportError::Send(format!(
                "frame exceeds {MAX_FRAME_BYTES} bytes"
            )));
        }
        // A frame is a request, so it travels on a bidirectional stream: the
        // receiver answers on the same authenticated connection, which is what
        // lets a short-lived sender learn the feed position it must chain to. The
        // route is judged again after that stream is open, just before the write.
        let (connection, mut send, mut recv) = self.open_authorized(peer).await?;
        send.write_all(&bytes)
            .await
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        send.finish()
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;

        // ⚑ The path is read HERE — immediately after the write — as the path
        // **observed** when this frame was written (not a proof that every byte took
        // it: a path that appears and disappears between observations is not seen),
        // and it is minted **with** the verdict rather than fetched by an accessor
        // afterwards (Story 18.4c review). Reading it after the reply would
        // misreport: iroh holepunches *after* connecting, so the connection
        // can migrate relay→direct while the answer is in flight, and the first
        // frame — the one most likely still on the relay — would be reported
        // under the path its answer arrived on. One read, at the moment of the
        // write: still no second read of a moving thing, and an
        // unanswered frame still drops the path entirely (`unanswered()` takes
        // none), so a receiver that drops its responder can never get
        // `Carried directly.` printed beneath *"the peer did not answer"*.
        let path = observe_path(&connection);

        // ⛔ Past this point a failure is NOT a send failure and must never be
        // reported as one: the frame is on the wire and the receiver may well
        // have taken it. An unreadable answer is an unknown outcome, which is
        // the only honest thing to say — and is never acceptance.
        let reply =
            tokio::time::timeout(VERDICT_TIMEOUT, recv.read_to_end(MAX_VERDICT_BYTES)).await;
        Ok(match reply {
            Ok(Ok(reply)) => decode_verdict(&reply, path).unwrap_or_else(FrameVerdict::unanswered),
            // ⛔ No path here, and there is no way to attach one: `unanswered`
            // takes none.
            Ok(Err(_)) | Err(_) => FrameVerdict::unanswered(),
        })
    }

    /// Write one topic advertisement and return only the receiver's expected
    /// feed position (Story 18.4a).
    ///
    /// # Why this overrides the default rather than inheriting it
    ///
    /// The port's default is `Err(Unsupported)` on purpose — a defaulted method
    /// that silently succeeds is a mechanism whose absence is
    /// indistinguishable from its presence. This is the one real transport, so
    /// it is the one implementation that must opt in.
    ///
    /// # Why it reuses the same bidirectional stream
    ///
    /// The receiver chains **every** frame from one sender by `prev_hash`,
    /// gossip included, so a sender that could not learn the position it must
    /// chain to would fork the feed on the first restart of either side —
    /// 18.4d's D9, exactly. The reply is read for that one fact and for nothing
    /// else: ⛔ no outcome, no path, no acceptance is returned to the caller,
    /// because an advertisement has none to give.
    async fn gossip_topic(
        &self,
        peer: &PeerId,
        envelope: AgentEnvelope<Value>,
    ) -> Result<Option<crate::domain::models::FeedPosition>, PeerTransportError> {
        let bytes = serde_json::to_vec(&envelope)
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        if bytes.len() > MAX_FRAME_BYTES {
            return Err(PeerTransportError::Send(format!(
                "frame exceeds {MAX_FRAME_BYTES} bytes"
            )));
        }
        let (_connection, mut send, mut recv) = self.open_authorized(peer).await?;
        send.write_all(&bytes)
            .await
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;
        send.finish()
            .map_err(|error| PeerTransportError::Send(error.to_string()))?;

        // ⛔ Past this point a failure is not a send failure: the frame is on
        // the wire. An unreadable answer simply means no guidance was offered.
        let reply =
            tokio::time::timeout(VERDICT_TIMEOUT, recv.read_to_end(MAX_VERDICT_BYTES)).await;
        Ok(match reply {
            // ⛔ The path is discarded: a fire-and-forget advertisement makes
            // no path claim, so the placeholder is the never-direct arm and
            // nothing reads it.
            Ok(Ok(reply)) => decode_verdict(&reply, PathObservation::Other)
                .and_then(|verdict| verdict.expected.clone()),
            Ok(Err(_)) | Err(_) => None,
        })
    }

    fn inbound(&self) -> Result<mpsc::Receiver<InboundFrame>, PeerTransportError> {
        self.inbound_rx
            .try_lock()
            .map_err(|_| PeerTransportError::InboundUnavailable)?
            .take()
            .ok_or(PeerTransportError::InboundUnavailable)
    }

    async fn shutdown(&self) -> Result<(), PeerTransportError> {
        self.accept_cancel.cancel();
        self.endpoint.close().await;
        if let Some(task) = self.accept_task.lock().await.take() {
            task.await
                .map_err(|error| PeerTransportError::Shutdown(error.to_string()))?;
        }
        self.connections.write().await.clear();
        Ok(())
    }
}

/// The address of a peer reached **only** through one relay: its endpoint key and
/// that relay, nothing else. This is the route a confirmed pairing stages; it names
/// no direct socket, so staging it can never aim this host at an IP the peer did
/// not choose.
pub fn relay_only_address(
    key: &[u8; 32],
    relay_url: &str,
) -> Result<PeerAddress, PeerTransportError> {
    let id = EndpointId::from_bytes(key)
        .map_err(|error| PeerTransportError::Address(error.to_string()))?;
    let url = relay_url
        .parse::<::iroh::RelayUrl>()
        .map_err(|error| PeerTransportError::Address(error.to_string()))?;
    let bytes = serde_json::to_vec(&EndpointAddr::new(id).with_relay_url(url))
        .map_err(|error| PeerTransportError::Address(error.to_string()))?;
    PeerAddress::from_bytes(bytes)
}

fn relay_urls_of(address: &EndpointAddr) -> Vec<::iroh::RelayUrl> {
    address
        .addrs
        .iter()
        .filter_map(|addr| match addr {
            TransportAddr::Relay(url) => Some(url.clone()),
            _ => None,
        })
        .collect()
}

fn decode_address(address: &PeerAddress) -> Result<EndpointAddr, PeerTransportError> {
    serde_json::from_slice(address.as_bytes())
        .map_err(|error| PeerTransportError::Address(error.to_string()))
}

// ── The relay composition ───────────────────────────────────────────────────

/// Parse the operator's canonical relay URLs into iroh's own type.
///
/// ⚠ Both sides of the membership rule go through the **same** WHATWG parser:
/// `RelayUrl` is `Arc<url::Url>` whose `FromStr` delegates to `Url::from_str`,
/// and the canonical text this receives came out of that same parser. So
/// "configured" and "offered" are compared as one relation, not two.
fn parse_relay_urls(urls: &[String]) -> Result<Vec<::iroh::RelayUrl>, PeerTransportError> {
    urls.iter()
        .map(|url| {
            url.parse::<::iroh::RelayUrl>().map_err(|error| {
                PeerTransportError::Address(format!("relay URL {url:?} did not parse: {error}"))
            })
        })
        .collect()
}

/// The relay hosts the n0 default mode resolves to.
///
/// Resolved through iroh's own `RelayMode::relay_map()` rather than copied, so
/// a list that moves upstream moves here too — the membership rule must be
/// checked against the relays this endpoint would actually dial, ⛔ never
/// against a snapshot that has drifted from them.
#[must_use]
pub fn n0_default_relay_set() -> RelaySet {
    IrohRelayMode::Default
        .relay_map()
        .urls::<Vec<::iroh::RelayUrl>>()
        .into_iter()
        .map(|url| url.as_str().to_owned())
        .collect()
}

/// Whether an address may be published as this host's reach: every relay it
/// names must have a **connected session** (Story 18.4c review, owner ruling).
///
/// iroh publishes a relay into the endpoint address the moment the relay is
/// *selected* — `RelayConnectionState::Connecting`, before the dial — and the
/// address watcher carries no connection state. Sinking such an address would
/// advertise (and mint into freshly signed tickets) a relay this host has no
/// session with. A relay-less address names only direct sockets, which need no
/// session to be a fact.
fn relay_sessions_ready(address: &EndpointAddr, status: &[::iroh::endpoint::RelayStatus]) -> bool {
    address.addrs.iter().all(|addr| match addr {
        TransportAddr::Relay(url) => status
            .iter()
            .any(|status| status.url() == url && status.is_connected()),
        // Direct sockets and any transport a newer iroh adds name no relay,
        // so no session is required for them to be a publishable fact.
        _ => true,
    })
}

/// The reply is credited to a relay only as an **observed** path: the selected path was the
/// same when the challenge was sent and when the answer was in. That is evidence of what
/// was observed at those two moments, not proof of the path of every byte; the caller
/// compares it with the agreed relays. A path that moved is credited to no path at all.
fn stable_observation(outcome: ProbeOutcome) -> Result<ProbeOutcome, ProbeFailure> {
    if outcome.path_stable {
        Ok(outcome)
    } else {
        Err(ProbeFailure::Unreachable(
            "the path changed while the answer was awaited, so no path is credited with it"
                .to_owned(),
        ))
    }
}

/// How the frame that just got an answer was last observed to travel.
///
/// ⚠ `for path in connection.paths()` does **not** compile — `IntoIterator` is
/// implemented on `&PathList`, not `PathList` — so the snapshot is bound first.
/// And the match is on `remote_addr()` rather than on `is_ip()`/`is_relay()`:
/// those are two bools with no `is_custom()` companion, so a custom-transport
/// path answers **false to both** and code that assumes `!is_relay() ⇒ direct`
/// renders it as direct. Matching the address makes the unknown case its own
/// arm — and hands over the relay host the disclosure has to name.
///
/// The decision is [`judge_paths`], over the kinds of the open paths.
fn observe_path(connection: &Connection) -> PathObservation {
    let paths = connection.paths();
    let (selected, open) = path_kinds(&paths);
    judge_paths(selected.as_ref(), &open)
}

/// What kind of address an open path has, with a relay's canonical URL.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PathKind {
    Ip,
    Relay(String),
    /// Any other address kind, including one this build does not know.
    Other,
}

fn path_kind(address: &TransportAddr) -> PathKind {
    match address {
        TransportAddr::Ip(_) => PathKind::Ip,
        TransportAddr::Relay(url) => PathKind::Relay(url.to_string()),
        _ => PathKind::Other,
    }
}

/// The selected path's kind (if any) and the kinds of all open paths.
fn path_kinds(paths: &::iroh::endpoint::PathList<'_>) -> (Option<PathKind>, Vec<PathKind>) {
    let mut selected = None;
    let mut open = Vec::new();
    for path in paths {
        let kind = path_kind(path.remote_addr());
        if path.is_selected() {
            selected = Some(kind.clone());
        }
        open.push(kind);
    }
    (selected, open)
}

/// Whether every open path is an IP path (and there is one).
fn only_ip(open: &[PathKind]) -> bool {
    !open.is_empty() && open.iter().all(|kind| *kind == PathKind::Ip)
}

/// How a connection with this selected path and these open paths travels.
///
/// The transport may leave a live connection without a selected path (a single IP path that is
/// never named, or the moment after the selected path closed). With a selected path, that
/// path decides. Without one, when every open path is an IP path the traffic can only be
/// direct, so that is what it is; with any other open path, or none, it is `Other`, which is
/// never admitted.
fn judge_paths(selected: Option<&PathKind>, open: &[PathKind]) -> PathObservation {
    match selected {
        Some(PathKind::Ip) => PathObservation::Direct,
        Some(PathKind::Relay(host)) => PathObservation::Relayed { host: host.clone() },
        Some(PathKind::Other) => PathObservation::Other,
        None if only_ip(open) => PathObservation::Direct,
        None => PathObservation::Other,
    }
}

/// How `peer` arrived on `connection` now: judged once its path can be told (see
/// [`selected_path`]), so a frame is not refused for the moment its path was being chosen.
async fn arrival_of(relays: &RelayScope, peer: &PeerId, connection: &Connection) -> Arrival {
    selected_path(connection).await;
    relays.arrival(peer, &relays.classify_path(connection))
}

/// Whether the path of a connection can be told: it has a selected path, or every open path is
/// an IP path.
fn path_known(paths: &::iroh::endpoint::PathList<'_>) -> bool {
    let (selected, open) = path_kinds(paths);
    selected.is_some() || only_ip(&open)
}

/// Wait, for at most [`PATH_SELECT_WAIT`], until the path of `connection` can be told (see
/// [`path_known`]). Returns at once when it can, and when the connection closes. What the path
/// then is, is judged by the caller.
async fn selected_path(connection: &Connection) {
    use futures::StreamExt as _;
    if path_known(&connection.paths()) {
        return;
    }
    let mut changes = connection.paths_stream();
    let _ = tokio::time::timeout(PATH_SELECT_WAIT, async {
        while let Some(paths) = changes.next().await {
            if path_known(&paths) {
                return;
            }
        }
    })
    .await;
}

// ── The verdict wire codec ──────────────────────────────────────────────────
//
// One codec, in the one adapter that owns the stream. The domain's
// [`FrameVerdict`] deliberately derives no `Serialize`: a domain-level derive
// would quietly become a second wire contract that nothing keeps in step with
// this one.
//
// Forward compatibility is explicit rather than accidental. The outcome tag and
// the refusal class each carry their own `#[serde(other)]` fallback, and every
// field is `default`, so a newer receiver's answer degrades to "refused, class
// unknown" or "unknown outcome" instead of failing the decode and being reported
// as *no answer at all*. ⛔ A decode failure must never round up to acceptance.

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WireOutcome {
    Accepted,
    Refused,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct WireVerdict {
    outcome: WireOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    refusal: Option<FrameRefusal>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_sequence: Option<u64>,
    /// The expected predecessor hash, base64url. Absent and empty are the same
    /// claim — "chain to nothing" — and both decode to an empty `prev_hash`.
    #[serde(skip_serializing_if = "Option::is_none")]
    prev_hash: Option<String>,
    /// The receiver's application answer (Story 26.3). Opaque here; bounded.
    #[serde(skip_serializing_if = "Option::is_none")]
    answer: Option<String>,
}

fn encode_verdict(reply: &FrameReply) -> Vec<u8> {
    let (outcome, refusal) = match reply.outcome {
        FrameOutcome::Accepted => (WireOutcome::Accepted, None),
        FrameOutcome::Refused(refusal) => (WireOutcome::Refused, Some(refusal)),
        // ⛔ Never written: "no answer" is what an absent reply means, and
        // answering with it would claim the receiver reached a decision it did
        // not reach.
        FrameOutcome::Unanswered => (WireOutcome::Unknown, None),
    };
    let wire = WireVerdict {
        outcome,
        refusal,
        next_sequence: reply.expected.as_ref().map(|at| at.next_sequence),
        prev_hash: reply
            .expected
            .as_ref()
            .map(|at| URL_SAFE_NO_PAD.encode(&at.prev_hash)),
        // An oversize answer is dropped whole: the sender then holds no proof,
        // which it reads as "unknown", never as a truncated one.
        answer: reply
            .answer
            .clone()
            .filter(|answer| answer.len() <= crate::domain::models::MAX_FRAME_ANSWER_BYTES),
    };
    serde_json::to_vec(&wire).unwrap_or_default()
}

/// Decode one answer, and attach the path this host watched the frame take.
///
/// ⚑ `path` is consumed by the two answered arms and **dropped** on the unknown
/// arm. There is no way to keep it there: [`FrameVerdict::unanswered`] takes no
/// argument, which is why the mutant *"print a path on `Unanswered`"* is not a
/// rule to remember but a line that does not compile.
fn decode_verdict(bytes: &[u8], path: PathObservation) -> Option<FrameVerdict> {
    if bytes.is_empty() {
        return None;
    }
    let wire: WireVerdict = serde_json::from_slice(bytes).ok()?;
    // The position is shape-checked here, at the boundary, so no caller can
    // reach the local signing path with a hostile sequence or a truncated hash.
    let expected = wire.next_sequence.and_then(|next_sequence| {
        let prev_hash = match wire.prev_hash.as_deref() {
            Some(encoded) => URL_SAFE_NO_PAD.decode(encoded).ok()?,
            None => Vec::new(),
        };
        let at = FeedPosition {
            next_sequence,
            prev_hash,
        };
        at.is_wellformed().then_some(at)
    });
    let verdict = match wire.outcome {
        WireOutcome::Accepted => FrameVerdict::accepted(path),
        WireOutcome::Refused => {
            FrameVerdict::refused(wire.refusal.unwrap_or(FrameRefusal::Unclassified), path)
        }
        WireOutcome::Unknown => FrameVerdict::unanswered(),
    };
    let verdict = match expected {
        Some(expected) => verdict.with_expected(expected),
        None => verdict,
    };
    Some(
        match wire
            .answer
            .filter(|answer| answer.len() <= crate::domain::models::MAX_FRAME_ANSWER_BYTES)
        {
            Some(answer) => verdict.with_answer(answer),
            None => verdict,
        },
    )
}

/// Read one request stream. The first [`probe::MAX_PROBE_BYTES`] + 1 bytes are read
/// on their own: a probe is a small, fixed message and is judged before the large
/// frame buffer is committed; anything longer is an ordinary frame, read on to the
/// frame cap.
async fn read_request(recv: &mut ::iroh::endpoint::RecvStream) -> Result<Vec<u8>, ()> {
    let mut bytes = vec![0_u8; probe::MAX_PROBE_BYTES + 1];
    let mut filled = 0;
    while filled < bytes.len() {
        match recv.read(&mut bytes[filled..]).await {
            Ok(Some(read)) => filled += read,
            Ok(None) => {
                bytes.truncate(filled);
                return Ok(bytes);
            }
            Err(_) => return Err(()),
        }
    }
    let rest = recv
        .read_to_end(MAX_FRAME_BYTES - bytes.len())
        .await
        .map_err(|_| ())?;
    bytes.extend_from_slice(&rest);
    Ok(bytes)
}

async fn accept_frames(
    endpoint: Endpoint,
    inbound_tx: mpsc::Sender<InboundFrame>,
    accept_cancel: CancellationToken,
    probe_gate: Arc<std::sync::OnceLock<Arc<dyn ProbeGate>>>,
    signing: ed25519_dalek::SigningKey,
    relays: Arc<RelayScope>,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_INBOUND_CONNECTIONS));
    loop {
        let incoming = tokio::select! {
            _ = accept_cancel.cancelled() => return,
            incoming = endpoint.accept() => incoming,
        };
        let Some(incoming) = incoming else {
            return;
        };
        let Ok(permit) = permits.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let inbound_tx = inbound_tx.clone();
        let accept_cancel = accept_cancel.clone();
        let probe_gate = Arc::clone(&probe_gate);
        let signing = signing.clone();
        let relays = Arc::clone(&relays);
        tokio::spawn(async move {
            let _permit = permit;
            let connection = tokio::select! {
                _ = accept_cancel.cancelled() => return,
                connection = tokio::time::timeout(
                    INBOUND_CONNECTION_IDLE_TIMEOUT,
                    incoming,
                ) => match connection {
                    Ok(Ok(connection)) => connection,
                    Ok(Err(_)) | Err(_) => return,
                },
            };
            let Ok(identity) = derive_peer_endpoint_identity(connection.remote_id().as_bytes())
            else {
                connection.close(0u32.into(), b"invalid peer identity");
                return;
            };

            // Probe bookkeeping for THIS connection: a small rolling budget and the
            // challenges already answered, both before any roster is read.
            let mut probe_budget = probe::Budget::default();
            let mut answered_nonces: std::collections::VecDeque<[u8; 16]> =
                std::collections::VecDeque::new();

            // One stream at a time, and the verdict is written before the next
            // stream is accepted. That is not a simplification: a sender chains
            // frame N+1 to the position frame N's verdict names, so answering in
            // order is what makes `--count` on one connection meaningful.
            loop {
                let (mut send, mut recv) = tokio::select! {
                    _ = accept_cancel.cancelled() => return,
                    stream = tokio::time::timeout(
                        INBOUND_CONNECTION_IDLE_TIMEOUT,
                        connection.accept_bi(),
                    ) => match stream {
                        Ok(Ok(stream)) => stream,
                        Ok(Err(_)) => return,
                        Err(_) => {
                            connection.close(0u32.into(), b"idle connection");
                            return;
                        }
                    },
                };
                // A relay that exists only for another peer's pairing route is not a
                // path this peer may arrive on: refused before the body is read, on the
                // path in use now. That sample is only an early refusal; what admits a
                // request is the path at the handoff, below.
                if arrival_of(&relays, &identity.peer_id, &connection).await == Arrival::Denied {
                    connection.close(0u32.into(), b"relay not permitted for this peer");
                    return;
                }
                let bytes = tokio::select! {
                    _ = accept_cancel.cancelled() => return,
                    bytes = tokio::time::timeout(
                        INBOUND_CONNECTION_IDLE_TIMEOUT,
                        read_request(&mut recv),
                    ) => match bytes {
                        Ok(Ok(bytes)) => bytes,
                        Ok(Err(_)) => {
                            connection.close(0u32.into(), b"invalid peer frame");
                            return;
                        }
                        Err(_) => {
                            connection.close(0u32.into(), b"idle connection");
                            return;
                        }
                    },
                };
                // The path **now**, after the body has arrived: a path can migrate while
                // a body is read, and a sample from before it must not admit a frame
                // that a path no route of this peer named just carried. A path that
                // only this peer's *proof* lease named carries a liveness probe and
                // nothing else.
                let arrival = arrival_of(&relays, &identity.peer_id, &connection).await;
                let Ok(envelope) = serde_json::from_slice(&bytes) else {
                    // A probe is answered here, from the gate's verdict alone: it is
                    // never queued to the frame channel, so nothing it carries can
                    // reach ingress, consent, the conversation or the model.
                    if let (Some(nonce), Some(gate)) =
                        (probe::parse_challenge(&bytes), probe_gate.get())
                    {
                        if !admit_at_handoff(arrival, Request::Probe) {
                            connection.close(0u32.into(), b"relay not permitted for this peer");
                            return;
                        }
                        // Over this connection's budget, or a challenge this
                        // connection already had answered: no roster read, no
                        // answer, the connection is closed.
                        if !probe_budget.charge(
                            std::time::Instant::now(),
                            probe::PROBES_PER_CONNECTION_PER_SECOND,
                        ) || answered_nonces.contains(&nonce)
                        {
                            connection.close(0u32.into(), b"probe refused");
                            return;
                        }
                        if answered_nonces.len() >= probe::REMEMBERED_NONCES {
                            answered_nonces.pop_front();
                        }
                        answered_nonces.push_back(nonce);
                        let admission = gate.admit(&identity.peer_id).await;
                        if admission == ProbeAdmission::Shed {
                            connection.close(0u32.into(), b"probe load shed");
                            return;
                        }
                        // The gate was awaited: the path is classified again where the
                        // answer is actually written, and an indeterminate or
                        // no-longer-authorized path is not answered.
                        let at_answer = arrival_of(&relays, &identity.peer_id, &connection).await;
                        if !admit_at_handoff(at_answer, Request::Probe) {
                            connection.close(0u32.into(), b"relay not permitted for this peer");
                            return;
                        }
                        let challenger: [u8; 32] = *connection.remote_id().as_bytes();
                        let answer = probe::answer_bytes(admission, &nonce, &challenger, &signing);
                        let _ = send.write_all(&answer).await;
                        let _ = send.finish();
                        continue;
                    }
                    connection.close(0u32.into(), b"invalid peer frame");
                    return;
                };
                if !admit_at_handoff(arrival, Request::Frame) {
                    connection.close(0u32.into(), b"relay not permitted for this peer");
                    return;
                }
                let (responder, verdict) = FrameResponder::channel();
                // Queue capacity is awaited **first**, and the path is classified and
                // authorization rechecked only after it: a frame that waited behind a
                // full queue is judged on the path it is on at the moment it is
                // actually dispatched, never on the sample taken before it waited.
                let permit = tokio::select! {
                    _ = accept_cancel.cancelled() => return,
                    permit = inbound_tx.reserve() => match permit {
                        Ok(permit) => permit,
                        Err(_) => return,
                    },
                };
                #[cfg(test)]
                relays.pause_point("ingress-after-reserve").await;
                let at_dispatch = arrival_of(&relays, &identity.peer_id, &connection).await;
                if !admit_at_handoff(at_dispatch, Request::Frame) {
                    connection.close(0u32.into(), b"relay not permitted for this peer");
                    return;
                }
                permit.send(InboundFrame {
                    envelope,
                    peer_id: identity.peer_id.clone(),
                    responder: Some(responder),
                });
                // A local consumer that never answers must not hold this
                // connection open forever; the sender then reads an empty reply
                // and reports an unknown outcome.
                let answered = tokio::select! {
                    _ = accept_cancel.cancelled() => return,
                    answered = tokio::time::timeout(VERDICT_TIMEOUT, verdict) => match answered {
                        Ok(Ok(verdict)) => Some(verdict),
                        Ok(Err(_)) | Err(_) => None,
                    },
                };
                if let Some(verdict) = answered {
                    let _ = send.write_all(&encode_verdict(&verdict)).await;
                }
                let _ = send.finish();
            }
        });
    }
}
