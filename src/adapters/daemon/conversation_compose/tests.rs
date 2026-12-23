//! The production composition of the paired conversation (Story 26.3, slice 6), reached
//! through the daemon's own listener composition over real QUIC: off by default, on only by
//! the operator's profile, and fail-closed when the host cannot enforce the sender consent
//! the conversation needs.

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use tokio::sync::{Mutex, mpsc};

use super::super::server::AttachServer;
use super::*;
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::adapters::peer_authority::Pairings;
use crate::adapters::rap::{
    SendRequest, VerifiedPeerConsent, VerifiedPeerConsumer, VerifiedPeerFrameHandler,
};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::conversation_delivery::{
    DeliveryIntent, DeliveryMode, DeliveryReceipt, LastConfirmed, LocalAuthor, NotSentReason,
};
use crate::domain::models::profile::{AdapterRef, ProfileSelection};
use crate::domain::models::{
    AgentId, AgentMessage, AppConfig, Conversation, PeerId, PortDimension,
};
use crate::domain::ports::{
    AgentMessageBus, PeerDeliveryRecord, PeerInteractionRecorder, RelationshipDeliveryPolicy,
    TransportRefusalRecord,
};
use crate::domain::services::pairing::{Hex, Proof};
use crate::infrastructure::runtime::event_bus::EventBus;
use crate::infrastructure::subagent::{LocalMessageBus, NodeTree};

const BOUND: Duration = Duration::from_secs(60);

fn key(seed: u8) -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
}

fn peer(seed: u8) -> PeerId {
    PeerId::from_public_key(&key(seed).verifying_key().to_bytes()).expect("peer id")
}

fn pair(dir: &Path, ceremony: Hex<16>, alias: &str, peer_key: [u8; 32]) {
    let journal = Pairings::for_workspace(dir);
    journal
        .begin_pending(ceremony, alias, Hex(peer_key))
        .expect("begin pairing");
    let grant = journal
        .begin_proving(&ceremony)
        .expect("proving")
        .expect("the roster accepts the peer");
    journal
        .promote(&Proof {
            ceremony,
            peer: grant.remote.clone(),
            relay: String::new(),
            generation: grant.generation,
            alias: grant.alias.clone(),
            route_rev: grant.route_new.clone(),
        })
        .expect("promote");
}

/// The operator's profile for one host: conversation on, the other peer allowed.
fn selection(other: Option<&PeerId>) -> ProfileSelection {
    let mut selection = ProfileSelection::default();
    if let Some(other) = other {
        let config: toml::Value = toml::from_str(&format!(
            "[conversation]\nenabled = true\n[conversation.peers.{}]\naccept = \"allow\"\n",
            other.as_str()
        ))
        .expect("toml");
        selection.dimensions.insert(
            PortDimension::Tools,
            AdapterRef {
                adapter: "builtin".to_owned(),
                _config: Some(config),
            },
        );
    }
    selection
}

fn server(dir: &Path) -> (Arc<AttachServer>, EventBus) {
    let core = Arc::new(crate::adapters::daemon::runtime::DaemonCore::new(
        dir.to_path_buf(),
        Arc::new(ArcSwap::from_pointee(AppConfig::default())),
        Arc::new(NoOpMemory),
        Arc::new(NoOpStorage),
        Arc::new(NoOpSecurity),
        Arc::new(NoOpPersona),
        Arc::new(crate::adapters::rap::PeerTopicStore::new()),
        Box::new(|| {
            Err(AdapterCompositionError::UnknownAdapter {
                port: PortDimension::Tools,
                name: "no runtime in a composition test".into(),
                available: vec![],
            })
        }),
    ));
    let (bus, _rx) = EventBus::new(64);
    let server = AttachServer::new(
        core,
        Arc::new(Mutex::new(Conversation::default())),
        bus.domain_tx.clone(),
    );
    (server, bus)
}

fn front_door() -> Arc<VerifiedPeerFrameHandler> {
    struct Refuses;
    #[async_trait]
    impl VerifiedPeerConsumer for Refuses {
        async fn consent(
            &self,
            _: &AgentId,
            _: &AgentMessage,
            _: &PeerId,
        ) -> Result<VerifiedPeerConsent, String> {
            Ok(VerifiedPeerConsent::Decline)
        }
        async fn ingest(&self, _: &AgentId, _: AgentMessage, _: &PeerId) -> Result<(), String> {
            Err("the one-way message front door must not be reached".to_owned())
        }
    }
    struct Recorder;
    #[async_trait]
    impl PeerInteractionRecorder for Recorder {
        async fn record_peer_delivery(&self, _: PeerDeliveryRecord) -> Result<(), String> {
            Ok(())
        }
        async fn record_transport_refusal(&self, _: TransportRefusalRecord) -> Result<(), String> {
            Ok(())
        }
    }
    let (domain_tx, rx) = mpsc::unbounded_channel();
    std::mem::forget(rx);
    let node_tree = NodeTree::new();
    let bus = Arc::new(LocalMessageBus::new(
        node_tree.clone(),
        Arc::new(RelationshipDeliveryPolicy),
    )) as Arc<dyn AgentMessageBus>;
    Arc::new(VerifiedPeerFrameHandler::new(
        node_tree,
        Arc::new(ArcSwap::from_pointee(bus)),
        domain_tx,
        Arc::new(Refuses),
        Arc::new(Recorder),
    ))
}

struct Host {
    _dir: tempfile::TempDir,
    _attempts: tempfile::TempDir,
    _bus: EventBus,
    server: Arc<AttachServer>,
    listener: super::super::P2pListener,
    peer: PeerId,
    shutdown: tokio_util::sync::CancellationToken,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn host(seed: u8, other: u8, alias: &str, profile: ProfileSelection) -> Host {
    let dir = tempfile::tempdir().expect("workspace");
    let attempts = tempfile::tempdir().expect("attempts");
    pair(
        dir.path(),
        Hex([other; 16]),
        alias,
        key(other).verifying_key().to_bytes(),
    );
    let (server, bus) = server(dir.path());
    let shutdown = tokio_util::sync::CancellationToken::new();
    let deps = ConversationDeps {
        server: server.clone(),
        selection: profile,
        attempts_dir: Some(attempts.path().to_path_buf()),
    };
    let listener = super::super::compose_p2p_listener(
        dir.path(),
        front_door(),
        key(seed).to_bytes(),
        shutdown.child_token(),
        Some(&deps),
    )
    .await
    .expect("the production listener composes");
    Host {
        _dir: dir,
        _attempts: attempts,
        _bus: bus,
        server,
        listener,
        peer: peer(seed),
        shutdown,
    }
}

async fn join(hq: &Host, srv: &Host) {
    hq.listener
        .transport
        .stage_route(&srv.peer, &srv.listener.transport.local_address().unwrap())
        .await
        .expect("route to srv");
    srv.listener
        .transport
        .stage_route(&hq.peer, &hq.listener.transport.local_address().unwrap())
        .await
        .expect("route to hq");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_daemon_whose_operator_did_not_enable_conversation_composes_none_of_it() {
    tokio::time::timeout(BOUND, async {
        let hq = host(1, 2, "srv", selection(Some(&peer(2)))).await;
        let srv = host(2, 1, "hq", selection(None)).await;
        join(&hq, &srv).await;
        assert!(
            srv.listener.conversation.is_none(),
            "no link without a policy"
        );
        // The off side has no front door on its ingress: the sender cannot even obtain an
        // incarnation, so nothing is ever written.
        let link = hq.listener.conversation.clone().expect("hq composed");
        assert_eq!(
            link.negotiate(&srv.peer).await.err(),
            Some(NotSentReason::Preflight)
        );
        // And nothing of it is bound on the off daemon: its one conversation slot and its
        // tool are still free (a composition would have taken them).
        let receiver = Arc::new(ConversationReceiver::new(
            LocalPrincipal::parse("probe").unwrap(),
            SessionIncarnation::from_bytes([9; 16]),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(WorkspaceGrantAuthority::new(srv._dir.path().to_path_buf())),
        ));
        assert!(srv.server.bind_conversation(receiver).is_some());
    })
    .await
    .expect("bounded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_operators_policy_binds_the_wire_scheduler_link_and_tool_and_fails_closed_without_consent()
 {
    tokio::time::timeout(BOUND, async {
        let hq = host(1, 2, "srv", selection(Some(&peer(2)))).await;
        let srv = host(2, 1, "hq", selection(Some(&peer(1)))).await;
        join(&hq, &srv).await;
        let link = hq.listener.conversation.clone().expect("hq composed");
        assert!(srv.listener.conversation.is_some(), "srv composed");
        // The wire is bound on srv's ingress: hello gets the receiver's offer.
        let destination = link.negotiate(&srv.peer).await.expect("an offer");
        assert!(destination.grant.is_some(), "the offer names srv's grant");
        // The scheduler and the tool are taken on both daemons.
        let receiver = Arc::new(ConversationReceiver::new(
            LocalPrincipal::parse("probe").unwrap(),
            SessionIncarnation::from_bytes([9; 16]),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(WorkspaceGrantAuthority::new(srv._dir.path().to_path_buf())),
        ));
        assert!(
            srv.server.bind_conversation(receiver).is_none(),
            "scheduler already bound"
        );
        let tool = Arc::new(ConversationTool::new(
            Arc::clone(&link),
            Arc::new(WorkspacePeerDirectory::new(hq._dir.path())),
        ));
        assert!(
            !hq.server.bind_conversation_tool(tool),
            "tool already bound"
        );

        // Content to a daemon whose consent cannot be enforced (this test server has no
        // consent manager) is neither admitted nor shown as refused or not sent: it is
        // unknown, never a success.
        let sent = link
            .submit_request(SendRequest {
                peer: srv.peer.clone(),
                author: LocalAuthor::Writer,
                thread: None,
                intent: DeliveryIntent::Text,
                mode: DeliveryMode::Steer,
                body: "are you there?".to_owned(),
            })
            .await
            .expect("handed to the link");
        let seen = link
            .observe(&sent.attempt, 0, Duration::from_secs(30))
            .await
            .expect("tracked");
        let last = seen.events.last().expect("a receipt").receipt.clone();
        assert!(
            matches!(last, DeliveryReceipt::Unknown(LastConfirmed::Nothing)),
            "{last:?}"
        );
    })
    .await
    .expect("bounded");
}

/// CE-263-01, the unconfirmed-barrier negative at the production ingress: while the durability
/// barrier of the receiver's pairing state cannot be confirmed (a failed directory sync), the
/// decision is unknown and the real listener gives the hello no offer; the barrier taken again
/// restores the one qualified pairing. (The content path asks the same decision; its refusal of
/// every unqualified state is `conformance_26_3_slice3_wire`'s matrix.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pairing_whose_durability_barrier_cannot_be_confirmed_opens_no_conversation_until_it_can() {
    use crate::adapters::peer_authority::raw::p2p_config::dir_sync_fault;
    tokio::time::timeout(BOUND, async {
        let hq = host(1, 2, "srv", selection(Some(&peer(2)))).await;
        let srv = host(2, 1, "hq", selection(Some(&peer(1)))).await;
        join(&hq, &srv).await;
        let link = hq.listener.conversation.clone().expect("hq composed");
        assert!(
            link.negotiate(&srv.peer).await.is_ok(),
            "control: the qualified pairing is offered a conversation"
        );
        let rustain = srv._dir.path().join(".rustain");
        dir_sync_fault::inject(&rustain, None);
        assert_eq!(
            link.negotiate(&srv.peer).await.err(),
            Some(NotSentReason::Preflight),
            "no offer while the barrier is down"
        );
        dir_sync_fault::heal(&rustain);
        assert!(
            link.negotiate(&srv.peer).await.is_ok(),
            "the barrier taken again restores the qualified pairing"
        );
    })
    .await
    .expect("bounded");
}
