//! Story 26.2 slice 4: routes are per peer, and a probe is content-free.
//!
//! Real endpoints on loopback (the shipped transport, the shipped accept loop):
//! what a transport can dial is exactly what was staged for that peer, a removed
//! route ends the warm connection, and a probe is answered from the gate alone and
//! never reaches the frame channel the delivery front door reads.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::*;
use crate::domain::models::RelayMode;
use crate::domain::ports::PeerTransport as _;

struct FixedGate(ProbeAdmission);

#[async_trait]
impl ProbeGate for FixedGate {
    async fn admit(&self, _peer: &PeerId) -> ProbeAdmission {
        self.0
    }
}

/// A gate that says when it has been reached, then answers slowly: the test
/// orders itself on that signal, not on a guessed delay.
struct SlowGate(Arc<tokio::sync::Notify>);

#[async_trait]
impl ProbeGate for SlowGate {
    async fn admit(&self, _peer: &PeerId) -> ProbeAdmission {
        self.0.notify_one();
        tokio::time::sleep(Duration::from_millis(600)).await;
        ProbeAdmission::Admit
    }
}

fn secret(seed: u8) -> [u8; 32] {
    [seed; 32]
}

fn identity(seed: u8) -> PeerEndpointIdentity {
    let key = ed25519_dalek::SigningKey::from_bytes(&secret(seed));
    derive_peer_endpoint_identity(&key.verifying_key().to_bytes()).expect("identity")
}

async fn bind(seed: u8) -> Arc<IrohPeerTransport> {
    Arc::new(
        IrohPeerTransport::bind(secret(seed), HashMap::new(), &RelayMode::Disabled)
            .await
            .expect("bind"),
    )
}

/// A direct address for `transport`, as the daemon would publish it.
fn reach(transport: &IrohPeerTransport) -> PeerAddress {
    transport.local_address().expect("address")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_peer_that_was_staged_can_be_dialled_and_removal_ends_the_connection() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let (a, b) = (bind(1).await, bind(2).await);
        let (b_id, c_id) = (identity(2).peer_id, identity(3).peer_id);
        assert!(matches!(
            a.dial(&b_id).await,
            Err(PeerTransportError::Unreachable(_))
        ));
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        assert!(a.has_route(&b_id));
        a.dial(&b_id).await.expect("a staged route dials");
        assert_eq!(a.active_connection_count().await, 1);
        // An unrelated peer gets nothing from the route just staged.
        assert!(!a.has_route(&c_id));
        assert!(matches!(
            a.dial(&c_id).await,
            Err(PeerTransportError::Unreachable(_))
        ));
        // An address that does not derive the peer it is staged for is refused.
        assert!(matches!(
            a.stage_route(&c_id, &reach(&b)).await,
            Err(PeerTransportError::Address(_))
        ));
        assert!(!a.has_route(&c_id));
        a.remove_route(&b_id).await;
        assert!(!a.has_route(&b_id));
        assert_eq!(
            a.active_connection_count().await,
            0,
            "the warm connection went too"
        );
        assert!(matches!(
            a.dial(&b_id).await,
            Err(PeerTransportError::Unreachable(_))
        ));
    })
    .await
    .expect("the test must finish in bounded time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reach_is_reported_only_for_an_authenticated_answer_and_never_touches_the_frame_channel() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = identity(2).peer_id;
        assert!(b.set_probe_gate(Arc::new(FixedGate(ProbeAdmission::Admit))));
        let mut frames = b.inbound().expect("inbound");
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        for _ in 0..3 {
            let outcome = a.probe(&b_id).await.expect("a matched, signed answer");
            assert!(outcome.rtt < Duration::from_secs(2));
            assert!(!matches!(outcome.path, PathObservation::Relayed { .. }));
        }
        assert!(
            frames.try_recv().is_err(),
            "a probe is answered in the accept loop; nothing reached ingress"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_refuses_or_has_no_responder_is_never_reported_reached() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = identity(2).peer_id;
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        // No responder installed: a probe is an unreadable frame, as before probes existed.
        assert_eq!(a.probe(&b_id).await.unwrap_err(), ProbeFailure::NoReply);
        let (a, b) = (bind(1).await, bind(2).await);
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        b.set_probe_gate(Arc::new(FixedGate(ProbeAdmission::NotAdmitted)));
        assert_eq!(a.probe(&b_id).await.unwrap_err(), ProbeFailure::NotAdmitted);
        let (a, b) = (bind(1).await, bind(2).await);
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        b.set_probe_gate(Arc::new(FixedGate(ProbeAdmission::Busy)));
        assert_eq!(a.probe(&b_id).await.unwrap_err(), ProbeFailure::Busy);
        // And with no route there is nothing to probe.
        let c_id = identity(3).peer_id;
        assert!(matches!(
            a.probe(&c_id).await,
            Err(ProbeFailure::Unreachable(_))
        ));
    })
    .await
    .expect("the test must finish in bounded time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_probe_per_peer_is_outstanding_at_a_time() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = identity(2).peer_id;
        let reached = Arc::new(tokio::sync::Notify::new());
        b.set_probe_gate(Arc::new(SlowGate(Arc::clone(&reached))));
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        let first = {
            let (a, b_id) = (a.clone(), b_id.clone());
            tokio::spawn(async move { a.probe(&b_id).await })
        };
        reached.notified().await;
        assert_eq!(a.probe(&b_id).await.unwrap_err(), ProbeFailure::Outstanding);
        assert!(first.await.expect("join").is_ok());
        assert!(a.probe(&b_id).await.is_ok(), "the slot is free again");
    })
    .await
    .expect("the test must finish in bounded time");
}

// ── review fixes: route generations, relay scope, run scope, probe bounds ────

fn relay(url: &str) -> ::iroh::RelayUrl {
    url.parse().expect("relay url")
}

/// SEC-B-04: a dial that finished after the route was removed or replaced must not
/// bring the connection (and so the route) back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dial_that_finishes_after_the_route_changed_is_closed_not_cached() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = identity(2).peer_id;
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        a.dial(&b_id).await.expect("dial");
        let (stale, generation) = a
            .connections
            .read()
            .await
            .get(&b_id)
            .cloned()
            .expect("a cached connection");

        // Removal: the late result is refused and nothing is cached.
        a.remove_route(&b_id).await;
        assert!(matches!(
            a.publish_connection(&b_id, generation, stale.clone()).await,
            Err(PeerTransportError::Unreachable(_))
        ));
        assert_eq!(a.active_connection_count().await, 0);
        assert!(
            stale.close_reason().is_some(),
            "the stale connection is closed"
        );

        // Replacement: a dial under the old generation cannot publish either.
        a.stage_route(&b_id, &reach(&b)).await.expect("stage again");
        let fresh = a.connection(&b_id).await.expect("a fresh dial works");
        assert!(matches!(
            a.publish_connection(&b_id, generation, fresh.clone()).await,
            Err(PeerTransportError::Unreachable(_))
        ));
        let current = a
            .peer_addresses
            .read()
            .get(&b_id)
            .expect("route")
            .generation;
        assert_ne!(current, generation);
    })
    .await
    .expect("the test must finish in bounded time");
}

/// SEC-B-06: a relay that only one peer's route added is that peer's alone, and is
/// never part of what this host says about itself.
#[test]
fn a_pairing_relay_belongs_to_its_peer_and_never_to_the_self_address() {
    let operators = relay("https://ops.example/");
    let pairing = relay("https://pair.example/");
    let scope = RelayScope::new(vec![operators.clone()]);
    let (owner, other) = (identity(2).peer_id, identity(3).peer_id);
    scope
        .staged
        .lock()
        .insert(owner.clone(), vec![pairing.clone()]);

    assert!(scope.allows(&owner, pairing.as_str()));
    assert!(
        !scope.allows(&other, pairing.as_str()),
        "another peer used it"
    );
    assert!(scope.allows(&other, operators.as_str()));
    assert!(
        !scope.allows(&other, "https://unrelated.example/"),
        "a relay nobody recorded is denied to every peer (default-deny)"
    );
    assert!(!scope.allows(&owner, "https://unrelated.example/"));

    let id = identity(1).endpoint_id;
    let address = EndpointAddr::new(id)
        .with_relay_url(operators.clone())
        .with_relay_url(pairing.clone());
    let advertised = scope.publishable(address);
    let relays = relay_urls_of(&advertised);
    assert_eq!(
        relays,
        vec![operators],
        "the pairing relay leaked into the self address"
    );
    // A relay nobody recorded is not advertised either.
    let unknown = EndpointAddr::new(id).with_relay_url(relay("https://unrecorded.example/"));
    assert!(relay_urls_of(&scope.publishable(unknown)).is_empty());
}

/// SEC-B-04 / B-06: replacing a route withdraws the registration it no longer needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_route_withdraws_the_relay_it_no_longer_names() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let key = ed25519_dalek::SigningKey::from_bytes(&secret(2))
            .verifying_key()
            .to_bytes();
        let first = relay_only_address(&key, "https://one.example/").expect("address");
        let second = relay_only_address(&key, "https://two.example/").expect("address");
        a.stage_route(&b_id, &first).await.expect("stage");
        a.stage_route(&b_id, &second).await.expect("replace");
        // `remove_relay` reports what it held: the replaced registration is gone,
        // the current one is still there.
        assert!(
            a.endpoint
                .remove_relay(&relay("https://one.example/"))
                .await
                .is_none(),
            "the replaced registration stayed on the shared endpoint"
        );
        assert!(
            a.endpoint
                .remove_relay(&relay("https://two.example/"))
                .await
                .is_some()
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// SEC-B-08: the preset's own relays are the operator's; no route may withdraw them.
#[test]
fn the_default_relay_map_is_part_of_the_protected_set() {
    assert!(
        composed_relays_for(&RelayMode::Disabled)
            .unwrap()
            .is_empty()
    );
    let defaults = composed_relays_for(&RelayMode::N0Default).unwrap();
    assert!(!defaults.is_empty());
    let scope = RelayScope::new(defaults.clone());
    assert!(defaults.iter().all(|url| scope.is_operators(url)));
    let configured = composed_relays_for(&RelayMode::Configured {
        urls: vec!["https://ops.example/".to_owned()],
    })
    .unwrap();
    assert_eq!(configured, vec![relay("https://ops.example/")]);
}

/// SEC-B-07: a joined run reaches its own relay and loopback sockets only, on every
/// route, including a persisted or staged one that names anything else.
#[test]
fn a_run_admits_only_its_own_relay_and_loopback_sockets() {
    let id = identity(2).endpoint_id;
    let run = "https://127.0.0.1:4433/";
    let own = EndpointAddr::new(id).with_relay_url(relay(run));
    let other_relay = EndpointAddr::new(id).with_relay_url(relay("https://elsewhere.example/"));
    let loopback = EndpointAddr::new(id).with_ip_addr("127.0.0.1:9".parse().unwrap());
    let public = EndpointAddr::new(id).with_ip_addr("203.0.113.9:9".parse().unwrap());
    let mixed = EndpointAddr::new(id)
        .with_relay_url(relay(run))
        .with_ip_addr("203.0.113.9:9".parse().unwrap());
    assert!(run_admits(run, &own) && run_admits(run, &loopback));
    for refused in [other_relay, public, mixed] {
        assert!(!run_admits(run, &refused), "{refused:?}");
    }
}

/// SEC-B-10: probe work is bounded before the roster is read.
#[tokio::test]
async fn a_responder_over_its_budget_sheds_before_reading_the_roster() {
    use super::ingress::WorkspaceProbeGate;
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        // The workspace does not exist: an evaluated probe would answer
        // `NotAdmitted`; a shed one never got that far.
        let gate = WorkspaceProbeGate::new(std::path::PathBuf::from("/nonexistent/rustain-ws"));
        let stranger = identity(9).peer_id;
        let mut budget = probe::Budget::default();
        let start = std::time::Instant::now();
        assert!(
            (0..probe::PROBES_GLOBAL_PER_SECOND)
                .all(|_| budget.charge(start, probe::PROBES_GLOBAL_PER_SECOND))
        );
        assert!(!budget.charge(start, probe::PROBES_GLOBAL_PER_SECOND));
        assert!(
            budget.charge(
                start + Duration::from_millis(1001),
                probe::PROBES_GLOBAL_PER_SECOND
            ),
            "a new second starts a new budget"
        );
        let mut shed = 0;
        for _ in 0..(probe::PROBES_GLOBAL_PER_SECOND + 40) {
            if gate.admit(&stranger).await == ProbeAdmission::Shed {
                shed += 1;
            }
        }
        assert!(shed >= 1, "nothing was shed past the global budget");
    })
    .await
    .expect("the test must finish in bounded time");
}

/// Raw probe on an existing connection, returning the reply bytes if one came.
async fn raw_probe(connection: &Connection, nonce: [u8; 16]) -> Option<Vec<u8>> {
    let (mut send, mut recv) = connection.open_bi().await.ok()?;
    send.write_all(&probe::challenge_bytes(&nonce)).await.ok()?;
    send.finish().ok()?;
    tokio::time::timeout(
        Duration::from_secs(5),
        recv.read_to_end(probe::MAX_PROBE_BYTES),
    )
    .await
    .ok()?
    .ok()
}

/// SEC-B-10 / CE-08: one connection may not spend the responder's reads, and a
/// challenge it already had answered is not answered again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_connection_is_limited_and_a_repeated_challenge_is_refused() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = identity(2).peer_id;
        b.set_probe_gate(Arc::new(FixedGate(ProbeAdmission::Admit)));
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        let connection = a.connection(&b_id).await.expect("connection");
        assert!(
            raw_probe(&connection, [7; 16])
                .await
                .is_some_and(|reply| !reply.is_empty())
        );
        // The same challenge again: the connection is closed, nothing answered.
        assert!(
            raw_probe(&connection, [7; 16])
                .await
                .is_none_or(|reply| reply.is_empty()),
            "a repeated challenge was answered"
        );
        assert!(connection.close_reason().is_some());

        // A flood on one fresh connection runs out of budget and is closed.
        let connection = a.connection(&b_id).await.expect("a new connection");
        let mut answered = 0_u8;
        for index in 0..(probe::PROBES_PER_CONNECTION_PER_SECOND + 4) {
            let nonce = [u8::try_from(index).unwrap_or(0) + 20; 16];
            if raw_probe(&connection, nonce)
                .await
                .is_some_and(|reply| !reply.is_empty())
            {
                answered += 1;
            }
        }
        assert!(
            u32::from(answered) <= probe::PROBES_PER_CONNECTION_PER_SECOND,
            "{answered} probes answered on one connection in one second"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// SEC-B-12: a responder that never answers cannot hold the per-peer slot past the
/// one end-to-end deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_that_never_gets_an_answer_ends_at_its_deadline_and_frees_the_slot() {
    struct HangGate;
    #[async_trait]
    impl ProbeGate for HangGate {
        async fn admit(&self, _peer: &PeerId) -> ProbeAdmission {
            tokio::time::sleep(Duration::from_secs(60)).await;
            ProbeAdmission::Admit
        }
    }
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = identity(2).peer_id;
        b.set_probe_gate(Arc::new(HangGate));
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        let started = std::time::Instant::now();
        assert_eq!(a.probe(&b_id).await.unwrap_err(), ProbeFailure::NoReply);
        assert!(started.elapsed() < PROBE_TIMEOUT + Duration::from_secs(10));
        assert_ne!(
            a.probe(&b_id).await.unwrap_err(),
            ProbeFailure::Outstanding,
            "the per-peer slot was still held"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// RR-262-32: a probe-only grant's route lives apart from every ordinary route. Nothing
/// that sends, pings, probes or dials for the roster can read it, its relay is a path
/// for that peer's probe alone, and it is removable whether or not the peer is
/// independently pinned (an ordinary route of the same peer is untouched).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_proof_route_is_never_an_ordinary_route() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let key = ed25519_dalek::SigningKey::from_bytes(&secret(2))
            .verifying_key()
            .to_bytes();
        let proof_relay = "https://proof.example/";
        let proof = relay_only_address(&key, proof_relay).expect("address");
        a.stage_proof_route(&CEREMONY, &b_id, &proof, Duration::from_secs(60))
            .await
            .expect("stage proof");
        assert!(a.has_proof_route(&b_id));
        assert!(
            !a.has_route(&b_id) && a.route_relays(&b_id).is_empty(),
            "the proof route became an ordinary route"
        );
        assert!(
            !a.relays.allows(&b_id, proof_relay),
            "ordinary traffic may use the proving relay"
        );
        assert!(a.relays.allows_proof(&b_id, proof_relay));
        // An ordinary probe has no route: it dials nothing.
        assert!(matches!(
            a.probe(&b_id).await,
            Err(ProbeFailure::Unreachable(_))
        ));
        // The same peer is independently pinned and routed elsewhere.
        let ordinary = relay_only_address(&key, "https://ordinary.example/").expect("address");
        a.stage_route(&b_id, &ordinary).await.expect("ordinary");
        a.end_proof_route(&b_id, &CEREMONY).await;
        assert!(!a.has_proof_route(&b_id), "removed despite the pin");
        assert!(
            a.has_route(&b_id) && a.relays.allows(&b_id, "https://ordinary.example/"),
            "the ordinary route was disturbed"
        );
        assert!(
            a.endpoint.remove_relay(&relay(proof_relay)).await.is_none(),
            "the proof relay stayed on the shared endpoint"
        );
        // A route whose window ended is gone.
        a.stage_proof_route(&CEREMONY, &b_id, &proof, Duration::ZERO)
            .await
            .expect("stage");
        assert!(!a.has_proof_route(&b_id), "an expired proof route is live");
        assert!(!a.relays.allows_proof(&b_id, proof_relay));
    })
    .await
    .expect("the test must finish in bounded time");
}

/// The ceremony the proof-lease cases below stage under.
const CEREMONY: [u8; 16] = [7; 16];
const OTHER_CEREMONY: [u8; 16] = [8; 16];

fn key_of(seed: u8) -> [u8; 32] {
    ed25519_dalek::SigningKey::from_bytes(&secret(seed))
        .verifying_key()
        .to_bytes()
}

/// R3-262-06: a lease ends with **its** grant. A late end for another ceremony (an
/// earlier grant's, retried) cannot take a later grant's lease or its relay, and an
/// ordinary route of the same peer is never what an end touches.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_end_of_another_ceremony_cannot_take_a_later_grants_lease() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let lease_relay = "https://lease.example/";
        let lease = relay_only_address(&key_of(2), lease_relay).expect("address");
        let ordinary = relay_only_address(&key_of(2), "https://ordinary.example/").expect("a");
        a.stage_route(&b_id, &ordinary)
            .await
            .expect("ordinary route");
        a.stage_proof_route(&CEREMONY, &b_id, &lease, Duration::from_secs(60))
            .await
            .expect("first grant");
        // The first grant ended and a second one now holds the peer's lease.
        a.stage_proof_route(&OTHER_CEREMONY, &b_id, &lease, Duration::from_secs(60))
            .await
            .expect("second grant");
        a.end_proof_route(&b_id, &CEREMONY).await;
        assert!(
            a.has_proof_route(&b_id) && a.relays.allows_proof(&b_id, lease_relay),
            "a late end of the first ceremony took the second's lease"
        );
        assert!(
            a.has_route(&b_id) && a.relays.allows(&b_id, "https://ordinary.example/"),
            "an end touched the ordinary route"
        );
        a.end_proof_route(&b_id, &OTHER_CEREMONY).await;
        assert!(!a.has_proof_route(&b_id), "control: its own end ends it");
        assert!(
            a.endpoint.remove_relay(&relay(lease_relay)).await.is_none(),
            "the ended lease's relay stayed on the shared endpoint"
        );
        assert!(a.has_route(&b_id), "the ordinary route stands");
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R3-262-06: with no further call of any kind, a lease whose deadline passed is gone
/// and its relay is withdrawn (an independently scheduled end), and what an ordinary
/// route of the same peer holds is untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_ends_at_its_deadline_without_any_further_call() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let lease_relay = "https://lease.example/";
        let ordinary_relay = "https://ordinary.example/";
        let lease = relay_only_address(&key_of(2), lease_relay).expect("address");
        let ordinary = relay_only_address(&key_of(2), ordinary_relay).expect("address");
        a.stage_route(&b_id, &ordinary)
            .await
            .expect("ordinary route");
        let ended = Arc::clone(&a.proof_ended);
        a.stage_proof_route(&CEREMONY, &b_id, &lease, Duration::from_millis(50))
            .await
            .expect("lease");
        // The event, not a delay: the end signals when it has forgotten the lease.
        ended.notified().await;
        assert!(
            a.relays.proof.lock().get(&b_id).is_none(),
            "the lease lingers"
        );
        assert!(
            a.endpoint.remove_relay(&relay(lease_relay)).await.is_none(),
            "an expired lease left its relay on the shared endpoint"
        );
        assert!(
            a.has_route(&b_id)
                && a.endpoint
                    .remove_relay(&relay(ordinary_relay))
                    .await
                    .is_some(),
            "the ordinary route lost what it holds"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R3-262-01: ending a lease whose relay an ordinary route of the same peer also
/// names (the handoff after a promotion) keeps that relay on the endpoint: the one
/// relay this host receives through is never withdrawn between the two.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ending_a_lease_keeps_a_relay_the_ordinary_route_names() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let shared = "https://shared.example/";
        let address = relay_only_address(&key_of(2), shared).expect("address");
        a.stage_proof_route(&CEREMONY, &b_id, &address, Duration::from_secs(60))
            .await
            .expect("lease");
        a.stage_route(&b_id, &address)
            .await
            .expect("ordinary route");
        a.end_proof_route(&b_id, &CEREMONY).await;
        assert!(!a.has_proof_route(&b_id));
        assert!(
            a.relays.allows(&b_id, shared) && a.has_route(&b_id),
            "the ordinary route is gone"
        );
        assert!(
            a.endpoint.remove_relay(&relay(shared)).await.is_some(),
            "the relay the ordinary route names was withdrawn with the lease"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R3-262-02: a reply is credited to the path observed **for it**. A path that changed
/// while the answer was awaited is not credited to either path, and the path reported
/// is the one seen after the answer, never the sample from before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reply_is_credited_to_the_path_observed_after_it_not_before() {
    tokio::time::timeout(std::time::Duration::from_secs(120), async {
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = identity(2).peer_id;
        b.set_probe_gate(Arc::new(FixedGate(ProbeAdmission::Admit)));
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        let connection = a.connection(&b_id).await.expect("connection");
        let relayed = |host: &str| PathObservation::Relayed {
            host: host.to_owned(),
        };
        // The path migrates from one relay to another while the answer is awaited.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let migrating = |_: &Connection| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                relayed("https://first.example/")
            } else {
                relayed("https://second.example/")
            }
        };
        let outcome = a
            .probe_exchange_observing(&connection, &migrating)
            .await
            .expect("an authenticated answer");
        assert!(!outcome.path_stable, "a migration was read as one path");
        assert_eq!(
            outcome.path,
            relayed("https://second.example/"),
            "the path reported is the one observed after the answer"
        );
        // Control: a path that does not move is stable and is the path reported.
        let steady = |_: &Connection| relayed("https://first.example/");
        let outcome = a
            .probe_exchange_observing(&connection, &steady)
            .await
            .expect("an authenticated answer");
        assert!(outcome.path_stable);
        assert_eq!(outcome.path, relayed("https://first.example/"));
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R3-262-02: what admits a request is the path at the handoff, after its body was
/// read. A frame that began on an authorized route is refused when the path it is on
/// now is only a proof path or no route of this peer; a probe may still arrive on a
/// proof path.
#[test]
fn a_frame_is_admitted_on_the_path_at_the_handoff_not_the_sample_before_its_body() {
    let scope = RelayScope::new(vec![relay("https://ops.example/")]);
    let peer = identity(2).peer_id;
    let (authorized, proof_only) = ("https://auth.example/", "https://proof.example/");
    scope
        .staged
        .lock()
        .insert(peer.clone(), vec![relay(authorized)]);
    scope.proof.lock().insert(
        peer.clone(),
        ProofLease {
            ceremony: CEREMONY,
            address: EndpointAddr::new(identity(2).endpoint_id),
            relays: vec![relay(proof_only)],
            deadline: std::time::Instant::now() + Duration::from_secs(60),
        },
    );
    let relayed = |host: &str| PathObservation::Relayed {
        host: host.to_owned(),
    };
    let at =
        |path: PathObservation, request| admit_at_handoff(scope.arrival(&peer, &path), request);
    // The authorized route, and a direct path, carry frames and probes.
    assert!(at(relayed(authorized), Request::Frame), "control");
    assert!(at(PathObservation::Direct, Request::Frame), "control");
    // The path the frame is on at the handoff is only the proof path: no frame.
    assert!(!at(relayed(proof_only), Request::Frame));
    assert!(
        at(relayed(proof_only), Request::Probe),
        "a probe still arrives"
    );
    // A relay no route of this peer named carries nothing.
    assert!(!at(relayed("https://nobody.example/"), Request::Frame));
    assert!(!at(relayed("https://nobody.example/"), Request::Probe));
    // An expired lease is no path.
    scope.proof.lock().get_mut(&peer).expect("lease").deadline = std::time::Instant::now();
    assert!(!at(relayed(proof_only), Request::Probe));
}
