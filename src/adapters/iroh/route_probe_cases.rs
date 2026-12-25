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
        .insert(owner.clone(), vec![StagedRelay::ordinary(pairing.clone())]);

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

/// Story 26.7 (M2): a joined run binds with its own relay or not at all.
#[tokio::test]
async fn a_run_binds_with_its_own_relay_only() {
    let scope = RunScope {
        relay_url: "https://127.0.0.1:4433/".to_owned(),
        ca: ::iroh::tls::CaTlsConfig::default(),
    };
    let configured = |urls: &[&str]| RelayMode::Configured {
        urls: urls.iter().map(|url| (*url).to_owned()).collect(),
    };
    let own = scope.relay_url.clone();
    for refused in [
        RelayMode::Disabled,
        RelayMode::N0Default,
        configured(&["https://127.0.0.1:4434/"]),
        configured(&[&own, "https://127.0.0.1:4434/"]),
    ] {
        let bound =
            IrohPeerTransport::bind_in_run(secret(1), HashMap::new(), &refused, &scope).await;
        assert!(
            matches!(bound, Err(PeerTransportError::Address(_))),
            "{refused:?}"
        );
    }
    IrohPeerTransport::bind_in_run(secret(1), HashMap::new(), &configured(&[&own]), &scope)
        .await
        .expect("the run's own relay");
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
        a.stage_proof_route(
            &CEREMONY,
            &b_id,
            &proof,
            a.deadline_in(Duration::from_secs(60)),
        )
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
        assert!(
            a.stage_proof_route(&CEREMONY, &b_id, &proof, a.deadline_in(Duration::ZERO))
                .await
                .is_err(),
            "a window that is already over stages nothing"
        );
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
        a.stage_proof_route(
            &CEREMONY,
            &b_id,
            &lease,
            a.deadline_in(Duration::from_secs(60)),
        )
        .await
        .expect("first grant");
        // The first grant ended and a second one now holds the peer's lease.
        a.stage_proof_route(
            &OTHER_CEREMONY,
            &b_id,
            &lease,
            a.deadline_in(Duration::from_secs(60)),
        )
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
        a.stage_proof_route(
            &CEREMONY,
            &b_id,
            &lease,
            a.deadline_in(Duration::from_millis(50)),
        )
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
        a.stage_proof_route(
            &CEREMONY,
            &b_id,
            &address,
            a.deadline_in(Duration::from_secs(60)),
        )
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
        .insert(peer.clone(), vec![StagedRelay::ordinary(relay(authorized))]);
    scope.proof.lock().insert(
        peer.clone(),
        ProofLease {
            ceremony: CEREMONY,
            tuple: None,
            address: EndpointAddr::new(identity(2).endpoint_id),
            relays: vec![relay(proof_only)],
            deadline: Deadline::after(&scope.now(), Duration::from_secs(60)),
            retired: false,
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
    let boot = scope.now().boot;
    scope.proof.lock().get_mut(&peer).expect("lease").deadline =
        Deadline::after(&ClockReading { boot, nanos: 0 }, Duration::ZERO);
    assert!(!at(relayed(proof_only), Request::Probe));
}

// ── Story 26.2 round 4: owner reconciliation (R4/R5) and the path boundary (R7) ──

use crate::domain::services::pairing::Hex;

/// A lease clock a test moves by hand: a suspend and resume (or any jump of the boot
/// clock) with no runtime timer elapsing.
#[derive(Debug)]
struct ManualClock {
    boot: Hex<16>,
    nanos: std::sync::atomic::AtomicU64,
    /// Readings that fail (the clockless reading) before the clock works again.
    failing: std::sync::atomic::AtomicU32,
}

impl ManualClock {
    fn fail_next_reads(&self, reads: u32) {
        self.failing
            .store(reads, std::sync::atomic::Ordering::SeqCst);
    }

    fn new(boot: u8, secs: u64) -> Arc<Self> {
        Arc::new(Self {
            boot: Hex([boot; 16]),
            nanos: std::sync::atomic::AtomicU64::new(secs * 1_000_000_000),
            failing: std::sync::atomic::AtomicU32::new(0),
        })
    }

    fn advance(&self, secs: u64) {
        self.nanos
            .fetch_add(secs * 1_000_000_000, std::sync::atomic::Ordering::SeqCst);
    }
}

impl LeaseClock for ManualClock {
    fn now(&self) -> ClockReading {
        let failed = self
            .failing
            .fetch_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |left| left.checked_sub(1),
            )
            .is_ok();
        if failed {
            return ClockReading {
                boot: Hex([0; 16]),
                nanos: 0,
            };
        }
        ClockReading {
            boot: self.boot,
            nanos: self.nanos.load(std::sync::atomic::Ordering::SeqCst),
        }
    }
}

/// R3-262-06: an expiry and a registration race for the one relay both name. The expiry
/// holds the owner route lock from its check to its withdrawal, so the registration
/// cannot run inside that window and then lose its relay to a removal that was decided
/// before it existed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expiry_in_flight_cannot_withdraw_the_relay_a_registration_then_names() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let clock = ManualClock::new(5, 1_000);
        a.use_lease_clock(clock.clone());
        let shared = "https://shared.example/";
        let address = relay_only_address(&key_of(2), shared).expect("address");
        a.stage_proof_route(
            &CEREMONY,
            &b_id,
            &address,
            a.deadline_in(Duration::from_secs(60)),
        )
        .await
        .expect("lease");
        let pause = a.pause_at("end-before-withdraw");
        clock.advance(61);
        // The watcher took the lock, found the lease expired and retired it; it has not
        // withdrawn anything yet.
        pause.reached.notified().await;
        let mut registering = {
            let (a, address, b_id) = (Arc::clone(&a), address.clone(), b_id.clone());
            tokio::spawn(async move { a.stage_route(&b_id, &address).await })
        };
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut registering)
                .await
                .is_err(),
            "a registration ran inside an expiry's critical section"
        );
        pause.resume.notify_one();
        registering.await.expect("join").expect("registered");
        assert!(!a.has_proof_route(&b_id), "the expired lease lives");
        assert!(a.has_route(&b_id) && a.relays.allows(&b_id, shared));
        assert!(
            a.relay_registered(shared).await,
            "the expiry withdrew the relay the ordinary route names"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R5: expiry that wins before the handoff retires the proof ownership, and the later
/// registration installs the route afresh: nothing here claims the relay was held without
/// a gap.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expiry_that_wins_leaves_the_later_registration_to_install_afresh() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let clock = ManualClock::new(5, 1_000);
        a.use_lease_clock(clock.clone());
        let shared = "https://shared.example/";
        let address = relay_only_address(&key_of(2), shared).expect("address");
        a.stage_proof_route(
            &CEREMONY,
            &b_id,
            &address,
            a.deadline_in(Duration::from_secs(60)),
        )
        .await
        .expect("lease");
        let ended = a.proof_ended();
        clock.advance(61);
        ended.notified().await;
        assert!(!a.has_proof_route(&b_id));
        assert!(
            !a.relays.allows_proof(&b_id, shared),
            "an expired proof route still admits its relay"
        );
        a.stage_route(&b_id, &address).await.expect("handoff");
        assert!(a.has_route(&b_id));
        assert!(
            a.relay_registered(shared).await,
            "the later registration did not put the relay back"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R5: the expiry of a lease that a later grant replaced is a no-op: it retires only its
/// own lease, never the successor's, nor a relay the successor names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_expiry_of_a_replaced_lease_retires_nothing_of_its_successor() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let clock = ManualClock::new(5, 1_000);
        a.use_lease_clock(clock.clone());
        let relay_url = "https://lease.example/";
        let address = relay_only_address(&key_of(2), relay_url).expect("address");
        a.stage_proof_route(
            &CEREMONY,
            &b_id,
            &address,
            a.deadline_in(Duration::from_secs(10)),
        )
        .await
        .expect("first grant's lease");
        a.stage_proof_route(
            &OTHER_CEREMONY,
            &b_id,
            &address,
            a.deadline_in(Duration::from_secs(60)),
        )
        .await
        .expect("the replacement's lease");
        let ended = a.proof_ended();
        clock.advance(11);
        // The first lease's watcher wakes within its recheck slice and finds the lease
        // is not its own any more.
        assert!(
            tokio::time::timeout(Duration::from_millis(2_500), ended.notified())
                .await
                .is_err(),
            "an expiry retired a lease that a replacement owns"
        );
        assert!(a.has_proof_route(&b_id) && a.relays.allows_proof(&b_id, relay_url));
        assert!(
            a.relay_registered(relay_url).await,
            "the successor's relay was withdrawn"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R5: a lease is staged only inside its grant's window as read **now**, on the grant's
/// own boot: a window that is already over, or belongs to another boot, stages nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_outside_its_window_or_on_another_boot_is_never_staged() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let clock = ManualClock::new(5, 1_000);
        a.use_lease_clock(clock.clone());
        let address = relay_only_address(&key_of(2), "https://lease.example/").expect("address");
        let window = a.deadline_in(Duration::from_secs(60));
        // Control: inside its window on its own boot, it stages.
        a.stage_proof_route(&CEREMONY, &b_id, &address, window)
            .await
            .expect("control");
        a.end_proof_route(&b_id, &CEREMONY).await;
        // The clock passes the deadline between the grant and the staging.
        clock.advance(61);
        assert!(
            a.stage_proof_route(&CEREMONY, &b_id, &address, window)
                .await
                .is_err()
        );
        // Another boot (a different boot id): the deadline is incomparable and dead.
        let rebooted = ManualClock::new(6, 1_000);
        a.use_lease_clock(rebooted);
        assert!(
            a.stage_proof_route(&CEREMONY, &b_id, &address, window)
                .await
                .is_err()
        );
        assert!(!a.has_proof_route(&b_id));
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R7: on a real connection (the shipped exchange) the reply is credited only as an
/// **observed** path: the same selected path when the challenge was sent and when the
/// answer was in. Two different observations credit no path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_exchange_observes_one_stable_path_and_a_moved_path_is_credited_to_none() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = identity(2).peer_id;
        b.set_probe_gate(Arc::new(FixedGate(ProbeAdmission::Admit)));
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        let connection = a.connection(&b_id).await.expect("connection");
        let outcome = a
            .probe_exchange(&connection)
            .await
            .expect("an authenticated answer");
        assert!(outcome.path_stable, "the loopback path did not move");
        assert_eq!(outcome.path, PathObservation::Direct);
        assert!(
            stable_observation(outcome).is_ok(),
            "a stable observation is credited"
        );
        // A path observed as two different paths is credited to neither.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let moved = |_: &Connection| {
            if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                PathObservation::Direct
            } else {
                PathObservation::Relayed {
                    host: "https://relay.example/".to_owned(),
                }
            }
        };
        let outcome = a
            .probe_exchange_observing(&connection, &moved)
            .await
            .expect("an authenticated answer");
        assert!(!outcome.path_stable);
        assert!(
            stable_observation(outcome).is_err(),
            "an unstable observation was credited"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// A signed ordinary frame, as the bytes a sender writes on a stream.
fn frame_bytes() -> Vec<u8> {
    use crate::adapters::rap::AgentSigner;
    use crate::domain::models::{AgentId, CorrelationId, MessageKind};
    let signer = AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&secret(1)));
    let sender = AgentId::from_peer_path(&format!("{}/agent", signer.identity().peer_id.as_str()))
        .expect("sender");
    let envelope = signer
        .sign(
            sender,
            AgentId::parse("recipient").expect("recipient"),
            CorrelationId::new("corr"),
            MessageKind::PeerMessage,
            String::new(),
            1,
            i64::MAX,
            "nonce".to_owned(),
            Vec::new(),
            serde_json::json!({"msg": "hello"}),
        )
        .expect("a signed frame");
    serde_json::to_vec(&envelope).expect("frame")
}

/// Write `bytes` on a new stream of `connection` and report whether any reply arrived
/// before the connection ended.
async fn raw_frame(connection: &Connection, bytes: &[u8]) -> bool {
    let Ok((mut send, mut recv)) = connection.open_bi().await else {
        return false;
    };
    if send.write_all(bytes).await.is_err() || send.finish().is_err() {
        return false;
    }
    tokio::time::timeout(Duration::from_secs(5), recv.read_to_end(MAX_VERDICT_BYTES))
        .await
        .is_ok_and(|reply| reply.is_ok())
}

/// The path classifier a test gives the accept loop: the `n`th classification (0, 1, 2
/// are a frame's pre-body, post-body and dispatch samples) is `answers[n]`, and the last
/// one repeats.
fn script(answers: Vec<PathObservation>) -> PathClassifier {
    let calls = std::sync::atomic::AtomicUsize::new(0);
    Arc::new(move |_: &Connection| {
        let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        answers[n.min(answers.len() - 1)].clone()
    })
}

/// R4-262-02 / R7: a frame is judged on the path it is on **at dispatch**, after the
/// queue capacity it waited for. A path that was ordinary when its body was read and is
/// proof-only when it is dispatched delivers nothing; an indeterminate path delivers
/// nothing; a positively authorized ordinary path delivers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frame_is_dispatched_only_on_a_positively_authorized_path_at_dispatch() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let proof_host = "https://proof.example/";
        let ordinary_host = "https://ordinary.example/";
        let relayed = |host: &str| PathObservation::Relayed {
            host: host.to_owned(),
        };
        let a_id = identity(1).peer_id;
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let run = |classifier: PathClassifier| {
            let a = Arc::clone(&a);
            let b_id = b_id.clone();
            let a_id = a_id.clone();
            async move {
                let b = bind(2).await;
                // b: a proof lease names one relay for a, an ordinary route another.
                b.stage_proof_route(
                    &CEREMONY,
                    &a_id,
                    &relay_only_address(&key_of(1), proof_host).expect("address"),
                    b.deadline_in(Duration::from_secs(60)),
                )
                .await
                .expect("proof lease");
                b.stage_route(
                    &a_id,
                    &relay_only_address(&key_of(1), ordinary_host).expect("address"),
                )
                .await
                .expect("ordinary route");
                b.use_path_classifier(classifier);
                let mut frames = b.inbound().expect("inbound");
                a.stage_route(&b_id, &reach(&b)).await.expect("stage");
                let connection = a.connection(&b_id).await.expect("connection");
                let _ = raw_frame(&connection, &frame_bytes()).await;
                let delivered = tokio::time::timeout(Duration::from_secs(3), frames.recv())
                    .await
                    .is_ok_and(|frame| frame.is_some());
                a.remove_route(&b_id).await;
                delivered
            }
        };
        // Control: an authorized ordinary relay at every sample.
        assert!(
            run(script(vec![relayed(ordinary_host)])).await,
            "control: a positively authorized ordinary path delivers"
        );
        // Ordinary when the body was read, proof-only when it is dispatched.
        assert!(
            !run(script(vec![
                relayed(ordinary_host),
                relayed(ordinary_host),
                relayed(proof_host),
            ]))
            .await,
            "a proof-only path delivered an ordinary frame after the gate"
        );
        // A relay no route of the peer named.
        assert!(!run(script(vec![relayed("https://nobody.example/")])).await);
        // An indeterminate path, at the dispatch sample only.
        assert!(
            !run(script(vec![
                relayed(ordinary_host),
                relayed(ordinary_host),
                PathObservation::Other,
            ]))
            .await,
            "an unknown path delivered a frame"
        );
        assert!(
            !run(script(vec![PathObservation::Other])).await,
            "an unknown path delivered a frame"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R7 (W7): a frame that is waiting for the inbound queue is judged on the path it is on
/// when it is released, never on the path it began on. Held at the real wait after the
/// queue reservation, the selected path is changed to another peer's pairing-only relay,
/// an unconfigured relay, a proof-only relay or an unknown path: nothing is delivered. The
/// controls (a direct path, this peer's own relay, a path that did not change) deliver.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frame_waiting_for_the_queue_is_dispatched_only_on_a_path_allowed_when_released() {
    tokio::time::timeout(Duration::from_secs(180), async {
        let own = "https://own.example/";
        let proof_only = "https://proof.example/";
        let another_peers = "https://another-peers.example/";
        let unconfigured = "https://nobody.example/";
        let relayed = |host: &str| PathObservation::Relayed {
            host: host.to_owned(),
        };
        let a_id = identity(1).peer_id;
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let cases = [
            ("direct", PathObservation::Direct, true),
            ("the peer's own relay", relayed(own), true),
            (
                "another peer's pairing-only relay",
                relayed(another_peers),
                false,
            ),
            ("an unconfigured relay", relayed(unconfigured), false),
            ("a proof-only relay", relayed(proof_only), false),
            ("an unknown path", PathObservation::Other, false),
        ];
        for (label, when_released, expect) in cases {
            let b = bind(2).await;
            b.stage_route(
                &a_id,
                &relay_only_address(&key_of(1), own).expect("address"),
            )
            .await
            .expect("ordinary route");
            b.relays.staged.lock().insert(
                identity(3).peer_id,
                vec![StagedRelay::ordinary(relay(another_peers))],
            );
            b.stage_proof_route(
                &CEREMONY,
                &a_id,
                &relay_only_address(&key_of(1), proof_only).expect("address"),
                b.deadline_in(Duration::from_secs(60)),
            )
            .await
            .expect("proof lease");
            // The path is the peer's own relay while the frame is read and queued.
            let current = Arc::new(parking_lot::Mutex::new(relayed(own)));
            let seen = Arc::clone(&current);
            b.use_path_classifier(Arc::new(move |_: &Connection| seen.lock().clone()));
            let mut frames = b.inbound().expect("inbound");
            let pause = b.pause_at("ingress-after-reserve");
            a.stage_route(&b_id, &reach(&b)).await.expect("stage");
            let connection = a.connection(&b_id).await.expect("connection");
            let sender = tokio::spawn(async move {
                let _ = raw_frame(&connection, &frame_bytes()).await;
                connection
            });
            pause.reached.notified().await;
            *current.lock() = when_released;
            pause.resume.notify_one();
            let delivered = if expect {
                let frame = tokio::time::timeout(Duration::from_secs(60), frames.recv()).await;
                let _ = sender.await;
                frame.is_ok_and(|frame| frame.is_some())
            } else {
                // A refused frame ends the connection: once the sender has seen that, the
                // queue holds what it will ever hold.
                let _ = sender.await;
                frames.try_recv().is_ok()
            };
            a.remove_route(&b_id).await;
            assert_eq!(
                delivered,
                expect,
                "{label}: a frame released onto this path must {}be delivered",
                if expect { "" } else { "not " }
            );
        }
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R7: a probe is answered only on a path classified **after** the gate it waited on. A
/// path that stops being authorized while the gate is awaited is not answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_probe_is_answered_on_the_path_after_its_gate_not_before() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let host = "https://ordinary.example/";
        let a_id = identity(1).peer_id;
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = identity(2).peer_id;
        b.stage_route(
            &a_id,
            &relay_only_address(&key_of(1), host).expect("address"),
        )
        .await
        .expect("ordinary route");
        let authorized = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let flag = Arc::clone(&authorized);
        b.use_path_classifier(Arc::new(move |_: &Connection| {
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                PathObservation::Relayed {
                    host: host.to_owned(),
                }
            } else {
                PathObservation::Other
            }
        }));
        // The gate says when it is reached; the test moves the path then.
        let reached = Arc::new(tokio::sync::Notify::new());
        b.set_probe_gate(Arc::new(SlowGate(Arc::clone(&reached))));
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        let connection = a.connection(&b_id).await.expect("connection");
        let (answered, ()) = tokio::join!(raw_probe(&connection, [4; 16]), async {
            reached.notified().await;
            authorized.store(false, std::sync::atomic::Ordering::SeqCst);
        });
        assert!(
            answered.is_none_or(|reply| reply.is_empty()),
            "a probe was answered on a path that stopped being authorized during its gate"
        );
        // Control: a path that stays authorized is answered.
        authorized.store(true, std::sync::atomic::Ordering::SeqCst);
        let connection = a.connection(&b_id).await.expect("connection");
        assert!(
            raw_probe(&connection, [5; 16])
                .await
                .is_some_and(|reply| !reply.is_empty())
        );
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R5-262-05: a lease whose boot deadline passes **while the dial is awaited** opens and
/// writes no challenge. The probe re-checks the exact live lease after the connect, right
/// before the exchange; the peer's gate is never asked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_that_expires_during_the_dial_writes_no_challenge() {
    tokio::time::timeout(Duration::from_secs(120), async {
        for expire in [true, false] {
            let (a, b) = (bind(1).await, bind(2).await);
            let b_id = identity(2).peer_id;
            let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            struct CountingGate(Arc<std::sync::atomic::AtomicUsize>);
            #[async_trait::async_trait]
            impl ProbeGate for CountingGate {
                async fn admit(&self, _peer: &PeerId) -> ProbeAdmission {
                    self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ProbeAdmission::Admit
                }
            }
            b.set_probe_gate(Arc::new(CountingGate(Arc::clone(&asked))));
            let clock = ManualClock::new(5, 1_000);
            a.use_lease_clock(clock.clone());
            a.stage_proof_route(
                &CEREMONY,
                &b_id,
                &reach(&b),
                a.deadline_in(Duration::from_secs(60)),
            )
            .await
            .expect("lease");
            let pause = a.pause_at("proof-after-connect");
            let probing = {
                let (a, b_id) = (Arc::clone(&a), b_id.clone());
                tokio::spawn(async move { a.proof_probe(&CEREMONY, &b_id).await })
            };
            pause.reached.notified().await;
            if expire {
                clock.advance(61);
            }
            pause.resume.notify_one();
            let outcome = probing.await.expect("join");
            if expire {
                assert!(
                    matches!(&outcome, Err(ProbeFailure::Unreachable(why)) if why.contains("ended while connecting")),
                    "{outcome:?}"
                );
                assert_eq!(
                    asked.load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "a challenge reached the peer after the deadline"
                );
            } else {
                // Control: the same probe inside its window reaches the peer's gate.
                assert!(
                    asked.load(std::sync::atomic::Ordering::SeqCst) >= 1,
                    "control: a live lease probes ({outcome:?})"
                );
            }
        }
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R6-262-05: the challenge is written only while the lease's **exact durable tuple** is
/// still the live probe-only grant, judged again after the stream is open: a grant ended,
/// replaced or revoked during that await (the volatile lease still looking live) writes
/// nothing. Control: the same probe with the grant standing reaches the peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_that_ends_while_the_stream_opens_writes_no_challenge() {
    #[derive(Debug)]
    struct Durable(std::sync::atomic::AtomicBool);
    impl RouteAuthority for Durable {
        fn route_rev(&self, _peer: &PeerId) -> Option<String> {
            None
        }
        fn pairing_route_rev(&self, _peer: &PeerId) -> Option<String> {
            None
        }
        fn proof_tuple_current(&self, _tuple: &AuthorityTuple) -> bool {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }
    tokio::time::timeout(Duration::from_secs(120), async {
        for ends in [true, false] {
            let (a, b) = (bind(1).await, bind(2).await);
            let b_id = identity(2).peer_id;
            let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            struct CountingGate(Arc<std::sync::atomic::AtomicUsize>);
            #[async_trait::async_trait]
            impl ProbeGate for CountingGate {
                async fn admit(&self, _peer: &PeerId) -> ProbeAdmission {
                    self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    ProbeAdmission::Admit
                }
            }
            b.set_probe_gate(Arc::new(CountingGate(Arc::clone(&asked))));
            let durable = Arc::new(Durable(std::sync::atomic::AtomicBool::new(true)));
            a.use_route_authority(durable.clone());
            let tuple = AuthorityTuple {
                ceremony: Hex(CEREMONY),
                generation: 1,
                alias: "b".to_owned(),
                peer: b_id.as_str().to_owned(),
                relay: String::new(),
                route_rev: "r".to_owned(),
            };
            a.stage_proof_lease(
                &tuple,
                &b_id,
                &reach(&b),
                a.deadline_in(Duration::from_secs(60)),
            )
            .await
            .expect("lease");
            let pause = a.pause_at("proof-before-write");
            let probing = {
                let (a, b_id) = (Arc::clone(&a), b_id.clone());
                tokio::spawn(async move { a.proof_probe(&CEREMONY, &b_id).await })
            };
            pause.reached.notified().await;
            if ends {
                durable.0.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            pause.resume.notify_one();
            let outcome = probing.await.expect("join");
            if ends {
                assert!(
                    matches!(&outcome, Err(ProbeFailure::Unreachable(why)) if why.contains("before the challenge was written")),
                    "{outcome:?}"
                );
                assert_eq!(
                    asked.load(std::sync::atomic::Ordering::SeqCst),
                    0,
                    "a challenge was written for a grant that no longer stands"
                );
            } else {
                assert!(
                    asked.load(std::sync::atomic::Ordering::SeqCst) >= 1,
                    "control: a standing grant probes ({outcome:?})"
                );
            }
        }
    })
    .await
    .expect("the test must finish in bounded time");
}

/// R5-262-05: a clock that fails once (reads "not live") must not abandon the watch. The
/// locked reread under the route lock finds the lease live and declines; the watcher keeps
/// watching and retires the lease at its real deadline with no later request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transient_clock_failure_does_not_abandon_the_expiry_watch() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let a = bind(1).await;
        let b_id = identity(2).peer_id;
        let clock = ManualClock::new(5, 1_000);
        a.use_lease_clock(clock.clone());
        let address = relay_only_address(&key_of(2), "https://shared.example/").expect("address");
        let ended = a.proof_ended();
        a.stage_proof_route(
            &CEREMONY,
            &b_id,
            &address,
            a.deadline_in(Duration::from_secs(60)),
        )
        .await
        .expect("lease");
        // One reading the watcher takes fails (no boot); the lease is live.
        clock.fail_next_reads(1);
        // Give the watcher its (failed) first read and its retry.
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert!(
            a.has_proof_route(&b_id),
            "a live lease was retired by a clock failure"
        );
        clock.advance(61);
        ended.notified().await;
        assert!(
            !a.has_proof_route(&b_id),
            "the abandoned watch left the lease alive"
        );
    })
    .await
    .expect("the test must finish in bounded time");
}
