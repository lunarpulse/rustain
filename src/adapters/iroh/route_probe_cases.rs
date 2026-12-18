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

struct SlowGate;

#[async_trait]
impl ProbeGate for SlowGate {
    async fn admit(&self, _peer: &PeerId) -> ProbeAdmission {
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
        b.set_probe_gate(Arc::new(SlowGate));
        a.stage_route(&b_id, &reach(&b)).await.expect("stage");
        let first = {
            let (a, b_id) = (a.clone(), b_id.clone());
            tokio::spawn(async move { a.probe(&b_id).await })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(a.probe(&b_id).await.unwrap_err(), ProbeFailure::Outstanding);
        assert!(first.await.expect("join").is_ok());
        assert!(a.probe(&b_id).await.is_ok(), "the slot is free again");
    })
    .await
    .expect("the test must finish in bounded time");
}
