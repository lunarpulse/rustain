//! Story 26.2, round 7 (R8a, R8c): the live route is one immutable record, copied before
//! the authority accessor is asked, and judged again after every await a frame crosses.
//!
//! Real endpoints on loopback, the real `p2p.json.lock`, and a second process performing
//! the cross-process replacement through the shipped route writer.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::*;
use crate::adapters::peer_authority::raw::p2p_config::P2pConfigWriteLock;
use crate::adapters::peer_authority::PairJournal;
use crate::adapters::peer_authority::raw::pair_journal::round8_tests::{OTHER_RELAY, run_scenario};
use crate::adapters::peer_authority::{self as authority, WorkspaceRouteAuthority};
use crate::domain::models::{PinnedKey, RelayMode};
use crate::domain::ports::PeerTransport as _;
use crate::domain::services::pairing::Hex;

const RELAY_ONE: &str = "https://relay.example/";

fn secret(seed: u8) -> [u8; 32] {
    [seed; 32]
}

fn public(seed: u8) -> [u8; 32] {
    ed25519_dalek::SigningKey::from_bytes(&secret(seed))
        .verifying_key()
        .to_bytes()
}

fn peer_of(seed: u8) -> PeerId {
    derive_peer_endpoint_identity(&public(seed))
        .expect("identity")
        .peer_id
}

fn pinned(seed: u8) -> PinnedKey {
    let x = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        public(seed),
    );
    PinnedKey::parse("EdDSA", x, None).expect("key")
}

async fn bind(seed: u8) -> Arc<IrohPeerTransport> {
    Arc::new(
        IrohPeerTransport::bind(secret(seed), HashMap::new(), &RelayMode::Disabled)
            .await
            .expect("bind"),
    )
}

fn relay(url: &str) -> ::iroh::RelayUrl {
    url.parse().expect("relay url")
}

fn paths(ws: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    (
        crate::infrastructure::paths::workspace_p2p_config_path(ws),
        crate::infrastructure::paths::workspace_p2p_reach_path(ws),
    )
}

/// A committed pairing `srv` with the peer of `seed` through `relay_url`: returns the
/// ceremony's route revision.
fn pair(ws: &std::path::Path, ceremony: u8, seed: u8, relay_url: &str) -> String {
    let journal = PairJournal::for_workspace(ws);
    journal
        .begin_pending_routed(
            Hex([ceremony; 16]),
            "srv",
            Hex(public(seed)),
            Some(relay_url.to_owned()),
        )
        .expect("pending");
    journal.commit(&Hex([ceremony; 16])).expect("commit");
    authority::pairing_route_rev(ws, &peer_of(seed)).expect("a pairing route")
}

fn signed_frame(seed: u8, to_seed: u8, nonce: &str) -> AgentEnvelope<Value> {
    use crate::adapters::rap::AgentSigner;
    use crate::domain::models::{AgentId, CorrelationId, MessageKind};
    let signer =
        AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&secret(seed)));
    let sender = AgentId::from_peer_path(&format!("{}/agent", signer.identity().peer_id.as_str()))
        .expect("sender");
    let recipient = AgentId::from_peer_path(&format!("{}/agent", peer_of(to_seed).as_str()))
        .expect("recipient");
    signer
        .sign(
            sender,
            recipient,
            CorrelationId::new("corr"),
            MessageKind::PeerMessage,
            String::new(),
            1,
            i64::MAX,
            nonce.to_owned(),
            Vec::new(),
            serde_json::json!({"msg": "hello"}),
        )
        .expect("a signed frame")
}

// ── R8c: no old URL with a new revision ─────────────────────────────────────────────

/// Installation of a successor route is paused **between** the predecessor's and the
/// successor's publications, while readers run: the predecessor's relay is never
/// authorized by the successor's revision (it keeps the revision it was staged for, which
/// current authority no longer names), and the successor's relay carries only the
/// successor's revision. After the install the record is the successor's alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_relay_url_is_authorized_by_a_revision_it_was_not_staged_for() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path();
        let a = bind(1).await;
        let peer = peer_of(2);
        a.use_route_authority(Arc::new(WorkspaceRouteAuthority::new(ws)));
        let first = pair(ws, 1, 2, RELAY_ONE);
        let key = public(2);
        a.stage_route_as(
            &peer,
            &relay_only_address(&key, RELAY_ONE).expect("address"),
            &first,
        )
        .await
        .expect("stage the predecessor");
        assert!(
            a.relay_permits(&peer, RELAY_ONE),
            "control: the current pairing's relay is permitted"
        );

        // The successor: the same key on another relay, durably committed (a new revision).
        let second = pair(ws, 2, 2, OTHER_RELAY);
        assert_ne!(first, second);
        let pause = a.pause_at("route-registered");
        let installing = {
            let a = Arc::clone(&a);
            let peer = peer.clone();
            let second = second.clone();
            tokio::spawn(async move {
                a.stage_route_as(
                    &peer,
                    &relay_only_address(&key, OTHER_RELAY).expect("address"),
                    &second,
                )
                .await
            })
        };
        pause.reached.notified().await;
        // Between the two publications:
        assert!(
            !a.relay_permits(&peer, RELAY_ONE),
            "the predecessor's URL was authorized by the successor's revision"
        );
        assert!(
            a.relay_permits(&peer, OTHER_RELAY),
            "control: the successor's URL with the successor's own revision"
        );
        pause.resume.notify_one();
        installing.await.expect("join").expect("installed");
        assert!(!a.relay_permits(&peer, RELAY_ONE));
        assert!(a.relay_permits(&peer, OTHER_RELAY));
    })
    .await
    .expect("the test must finish in bounded time");
}

// ── R8c: no lock inversion between the live route and the roster ─────────────────────

/// A real authority read blocks on the roster lock (the owner is mid-handoff and holds it)
/// while the owner **publishes** the route: the publication takes the live-route lock, which
/// the blocked reader must not be holding. Both finish; the reader answers for the whole
/// record it copied, and the next reader sees the publication.
#[test]
fn a_blocked_authority_read_does_not_hold_the_live_route_lock_the_owner_publishes_under() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ws = dir.path().to_path_buf();
    let peer = peer_of(2);
    let first = pair(&ws, 1, 2, RELAY_ONE);
    let scope = Arc::new(RelayScope::new(Vec::new()));
    *scope.authority.write() = Some(Arc::new(WorkspaceRouteAuthority::new(&ws)));
    scope.staged.lock().insert(
        peer.clone(),
        vec![StagedRelay {
            url: relay(RELAY_ONE),
            rev: Some(first.clone()),
        }],
    );

    // The owner, holding the roster lock across its handoff.
    let (config, _) = paths(&ws);
    let roster = P2pConfigWriteLock::acquire(&config).expect("the owner holds the roster");
    let (parked_tx, parked) = std::sync::mpsc::channel();
    authority::trace::before_lock(&ws, move || {
        let _ = parked_tx.send(());
    });
    let reader = {
        let (scope, peer) = (Arc::clone(&scope), peer.clone());
        std::thread::spawn(move || scope.allows(&peer, RELAY_ONE))
    };
    parked
        .recv_timeout(Duration::from_secs(60))
        .expect("the reader reached its authority read");

    // The owner publishes while the reader is blocked on the roster lock.
    let (done_tx, done) = std::sync::mpsc::channel();
    let publisher = {
        let (scope, peer) = (Arc::clone(&scope), peer.clone());
        std::thread::spawn(move || {
            scope.staged.lock().insert(
                peer,
                vec![StagedRelay {
                    url: relay(OTHER_RELAY),
                    rev: Some("successor".to_owned()),
                }],
            );
            let _ = done_tx.send(());
        })
    };
    let published = done.recv_timeout(Duration::from_millis(500));
    drop(roster);
    assert!(
        published.is_ok(),
        "the owner could not publish while a reader waited for the roster: lock inversion"
    );
    publisher.join().expect("publisher");
    assert!(
        reader.join().expect("reader"),
        "the reader answers for the record it copied, which authority still names"
    );
    assert!(
        !scope.allows(&peer, RELAY_ONE),
        "the next reader must see the publication"
    );
}

// ── R8a / R8c: send and gossip judge the route again after the stream is open ────────

/// Send and gossip are paused after the stream is open; **another process** replaces the
/// saved route; resumed, each writes nothing (the receiver sees no frame) and reports the
/// route unreachable. Re-staged under the new revision, each succeeds: the receiver gets
/// the frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_and_gossip_paused_after_stream_open_deny_a_route_replaced_by_another_process() {
    tokio::time::timeout(Duration::from_secs(180), async {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path().to_path_buf();
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = peer_of(2);
        let mut inbound = b.inbound().expect("inbound");
        let (config, reach) = paths(&ws);
        authority::pin(&config, "srv", &pinned(2)).expect("pin");
        let address = b.local_address().expect("address");
        authority::record_route(&reach, &config, "srv", &b_id, &address, 1).expect("route");
        a.use_route_authority(Arc::new(WorkspaceRouteAuthority::new(&ws)));
        let mut rev = authority::current_route(&ws, &b_id).expect("route").rev;
        a.stage_route_as(&b_id, &address, &rev)
            .await
            .expect("stage");

        for (round, gossip) in [false, true].into_iter().enumerate() {
            let nonce = format!("n-{round}");
            let op = |a: Arc<IrohPeerTransport>, nonce: String| {
                let b_id = b_id.clone();
                tokio::spawn(async move {
                    let envelope = signed_frame(1, 2, &nonce);
                    if gossip {
                        a.gossip_topic(&b_id, envelope).await.map(|_| ())
                    } else {
                        // Named as the port's method: this file is a test, not a second
                        // production caller of `send_to` for the one-caller ratchet.
                        crate::domain::ports::PeerTransport::send_to(&*a, &b_id, envelope)
                            .await
                            .map(|_| ())
                    }
                })
            };
            let pause = a.pause_at("send-stream-open");
            let denied = op(Arc::clone(&a), nonce.clone());
            pause.reached.notified().await;
            let ws_child = ws.clone();
            tokio::task::spawn_blocking(move || {
                run_scenario(&ws_child, "rewrite-route");
            })
            .await
            .expect("the other process");
            let replaced = authority::current_route(&ws, &b_id).expect("route").rev;
            assert_ne!(
                replaced, rev,
                "premise: the other process replaced the route"
            );
            pause.resume.notify_one();
            let outcome = denied.await.expect("join");
            assert!(
                outcome.is_err(),
                "round {round}: a frame was written on a route replaced while its stream opened"
            );
            assert!(
                inbound.try_recv().is_err(),
                "round {round}: the receiver saw a frame the sender must not have written"
            );

            // The current whole record: re-staged under the new revision, it succeeds.
            rev = replaced;
            a.stage_route_as(&b_id, &address, &rev)
                .await
                .expect("restage");
            let delivered = op(Arc::clone(&a), format!("p-{round}"));
            let frame = tokio::time::timeout(Duration::from_secs(60), inbound.recv())
                .await
                .expect("the receiver was reached")
                .expect("a frame");
            drop(frame);
            assert!(
                tokio::time::timeout(Duration::from_secs(60), delivered)
                    .await
                    .expect("the sender finished")
                    .expect("join")
                    .is_ok(),
                "round {round}: control: the current route delivers"
            );
        }
    })
    .await
    .expect("the test must finish in bounded time");
}

// ── R7 (W7): outbound dispatch judges the path observed when the frame is released ───

/// Send and gossip are paused after the stream is open (the real wait before the first
/// byte); the path observed meanwhile is changed to another peer's pairing-only relay, an
/// unconfigured relay, a proof-only relay or an unknown path (`Other`, never treated as
/// direct): nothing is written. A direct path and this peer's own relay deliver.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn send_and_gossip_released_onto_a_path_this_peer_may_not_use_write_nothing() {
    tokio::time::timeout(Duration::from_secs(180), async {
        let own = "https://own.example/";
        let proof_only = "https://proof.example/";
        let another_peers = "https://another-peers.example/";
        let unconfigured = "https://nobody.example/";
        let relayed = |host: &str| PathObservation::Relayed {
            host: host.to_owned(),
        };
        let (a, b) = (bind(1).await, bind(2).await);
        let b_id = peer_of(2);
        let mut inbound = b.inbound().expect("inbound");
        a.stage_route(&b_id, &b.local_address().expect("address"))
            .await
            .expect("stage");
        {
            let mut staged = a.relays.staged.lock();
            staged.insert(b_id.clone(), vec![StagedRelay::ordinary(relay(own))]);
            staged.insert(
                peer_of(3),
                vec![StagedRelay::ordinary(relay(another_peers))],
            );
        }
        a.stage_proof_route(
            &[7; 16],
            &b_id,
            &relay_only_address(&public(2), proof_only).expect("address"),
            a.deadline_in(Duration::from_secs(600)),
        )
        .await
        .expect("proof lease");
        let current = Arc::new(parking_lot::Mutex::new(PathObservation::Direct));
        let seen = Arc::clone(&current);
        a.use_path_classifier(Arc::new(move |_: &Connection| seen.lock().clone()));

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
        let mut round = 0;
        for gossip in [false, true] {
            for (label, when_released, expect) in &cases {
                round += 1;
                *current.lock() = PathObservation::Direct;
                let pause = a.pause_at("send-stream-open");
                let (a, b_id) = (Arc::clone(&a), b_id.clone());
                let envelope = signed_frame(1, 2, &format!("w7-{round}"));
                let task = tokio::spawn(async move {
                    if gossip {
                        a.gossip_topic(&b_id, envelope).await.map(|_| ())
                    } else {
                        crate::domain::ports::PeerTransport::send_to(&*a, &b_id, envelope)
                            .await
                            .map(|_| ())
                    }
                });
                pause.reached.notified().await;
                *current.lock() = when_released.clone();
                pause.resume.notify_one();
                let outcome = task.await.expect("join");
                if *expect {
                    let frame = tokio::time::timeout(Duration::from_secs(60), inbound.recv())
                        .await
                        .expect("the receiver was reached");
                    assert!(frame.is_some(), "{label}: control: no frame arrived");
                } else {
                    assert!(
                        outcome.is_err(),
                        "{label} (gossip: {gossip}): a frame was written onto a path this peer \
                         may not use"
                    );
                    assert!(
                        inbound.try_recv().is_err(),
                        "{label} (gossip: {gossip}): the receiver saw a frame"
                    );
                }
            }
        }
    })
    .await
    .expect("the test must finish in bounded time");
}
