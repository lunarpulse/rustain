//! Story 26.3 (AC4, SEC audience): held peer text is the current trusted-local writer's
//! alone. A read-only mirror, a Peer-tier attachment (read-only or not) and a stale writer
//! are refused before the mailbox is touched, and what the writer is answered is sent to
//! its own connection only: no other attachment ever receives a `HeldPeerMessages` frame
//! or the held body.
//!
//! Child module of `server.rs` (declared with `#[cfg(test)] mod held_audience_tests;`), so
//! it reaches the private registry and frame dispatcher.

use super::*;
use crate::adapters::conversation::policy::ConversationPolicy;
use crate::adapters::conversation::receiver::{
    ConversationReceiver, VerifiedArrival, monotonic_ms,
};
use crate::adapters::daemon::protocol::{HeldPeerAction, HeldPeerOutcome};
use crate::adapters::daemon::server::conversation_surface::ConversationSurface;
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::conversation_delivery::{
    DeliveryIntent, DeliveryMode, GrantId, LocalPrincipal, MessageId, SessionIncarnation, ThreadId,
};
use crate::domain::models::{AppConfig, PortDimension};
use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
use crate::domain::services::conversation_mailbox::Startup;
use arc_swap::ArcSwap;

const SECRET: &str = "HELD-PEER-SECRET-BODY";

struct Qualified;
impl GrantAuthority for Qualified {
    fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
        Some(QualifiedGrant {
            alias: "srv".into(),
            generation: 1,
            grant: GrantId::parse("g1").unwrap(),
        })
    }
}

struct Allow;
#[async_trait::async_trait]
impl SenderConsent for Allow {
    async fn conversation_consent(
        &self,
        _: &PeerId,
        _: &str,
    ) -> Result<crate::adapters::rap::VerifiedPeerConsent, String> {
        Ok(crate::adapters::rap::VerifiedPeerConsent::Accept)
    }
}

async fn server_with_a_held_message(
    dir: &std::path::Path,
) -> (Arc<AttachServer>, Arc<ConversationReceiver>, PeerId) {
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
                name: "no runtime in an audience test".into(),
                available: vec![],
            })
        }),
    ));
    let (domain_tx, _domain_rx) = mpsc::unbounded_channel();
    let server = AttachServer::new(
        core,
        Arc::new(Mutex::new(crate::domain::models::Conversation::default())),
        domain_tx,
    );
    let peer = PeerId::from_public_key(&[4; 32]).unwrap();
    let policy: toml::Value = toml::from_str(&format!(
        "[conversation]\nenabled = true\n[conversation.peers.{}]\naccept = \"hold\"\n",
        peer.as_str()
    ))
    .unwrap();
    let receiver = Arc::new(ConversationReceiver::new(
        LocalPrincipal::parse("hq").unwrap(),
        SessionIncarnation::from_bytes([1; 16]),
        ConversationPolicy::from_tools_config(Some(&policy)).unwrap(),
        Startup::ProvenFresh,
        monotonic_ms(),
        Arc::new(Qualified),
    ));
    receiver
        .admit(
            &Allow,
            VerifiedArrival {
                peer: peer.clone(),
                alias: "srv".into(),
                pair_generation: 1,
                intent: DeliveryIntent::Text,
                thread: ThreadId::parse("t").unwrap(),
                message: MessageId::parse("m1").unwrap(),
                mode: DeliveryMode::Steer,
                source_incarnation: SessionIncarnation::from_bytes([2; 16]),
                destination_incarnation: SessionIncarnation::from_bytes([1; 16]),
                grant: GrantId::parse("g1").unwrap(),
                body: SECRET.into(),
                valid_for_ms: 600_000,
                arrived: std::time::Instant::now(),
            },
        )
        .await;
    assert!(server.bind_held_surface(Arc::new(ConversationSurface::new(
        Arc::clone(&receiver),
        Arc::new(|_, _, _, _| Ok(())),
        Arc::new(|| {}),
        // As the composition binds it: the daemon's own answer, asked at the commit.
        Arc::new({
            let server = Arc::downgrade(&server);
            move |epoch| {
                server
                    .upgrade()
                    .is_some_and(|server| server.writer_lease_live(epoch))
            }
        }),
    ))));
    (server, receiver, peer)
}

struct Attached {
    id: u64,
    mode: AttachMode,
    tier: ConnectionTier,
    rx: mpsc::Receiver<DaemonFrame>,
}

async fn attach(
    server: &AttachServer,
    id: u64,
    mode: AttachMode,
    tier: ConnectionTier,
) -> Attached {
    let (tx, rx) = mpsc::channel(16);
    server.registry.lock().await.conns.push(Conn {
        id,
        tx,
        terminal_tx: watch::channel(None).0,
        mode,
        tier,
        approval_ready: true,
    });
    Attached { id, mode, tier, rx }
}

fn actions(peer: &PeerId) -> Vec<HeldPeerAction> {
    vec![
        HeldPeerAction::List,
        HeldPeerAction::Thread {
            alias: "srv".into(),
            cursor: None,
        },
        HeldPeerAction::Decide {
            peer: peer.as_str().to_owned(),
            message: "m1".into(),
            incarnation: SessionIncarnation::from_bytes([1; 16]),
            generation: 1,
            release: true,
        },
    ]
}

fn text_of(frame: &DaemonFrame) -> String {
    serde_json::to_string(frame).expect("frame encodes")
}

async fn ask(server: &AttachServer, who: &Attached, action: HeldPeerAction) {
    server
        .handle_client_frame_tiered(
            ClientFrame::HeldPeerMessages { action },
            who.mode,
            who.tier,
            who.id,
        )
        .await;
}

#[tokio::test]
async fn held_peer_messages_reach_only_the_current_writer_never_a_mirror_a_peer_or_a_stale_writer()
{
    let dir = tempfile::tempdir().unwrap();
    let (server, _receiver, peer) = server_with_a_held_message(dir.path()).await;
    let mut writer = attach(
        &server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    let mut mirror = attach(
        &server,
        2,
        AttachMode::ReadOnly,
        ConnectionTier::TrustedLocal,
    )
    .await;
    let mut peer_ro = attach(&server, 3, AttachMode::ReadOnly, ConnectionTier::Peer).await;
    let mut peer_rw = attach(&server, 4, AttachMode::ReadWrite, ConnectionTier::Peer).await;
    let mut stale = attach(
        &server,
        5,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.last_writer_conn_id.store(1, Ordering::SeqCst);

    // Everyone who is not the current trusted-local writer asks: each is refused to itself,
    // and the held text appears in no frame any of them receives.
    for who in [&mut mirror, &mut peer_ro, &mut peer_rw, &mut stale] {
        for action in actions(&peer) {
            ask(&server, who, action).await;
            let frame = who.rx.try_recv().expect("an answer to its own connection");
            assert!(
                matches!(
                    frame,
                    DaemonFrame::HeldPeerMessages {
                        outcome: HeldPeerOutcome::Refused { .. }
                    }
                ),
                "conn {}: {frame:?}",
                who.id
            );
            assert!(!text_of(&frame).contains(SECRET), "conn {}", who.id);
            assert!(who.rx.try_recv().is_err(), "exactly one answer");
        }
    }
    assert!(
        writer.rx.try_recv().is_err(),
        "the writer heard nothing of them"
    );

    // The writer is answered with the text, to its own connection alone.
    ask(&server, &writer, HeldPeerAction::List).await;
    let frame = writer.rx.try_recv().expect("the writer's answer");
    assert!(
        matches!(
            frame,
            DaemonFrame::HeldPeerMessages {
                outcome: HeldPeerOutcome::Items { .. }
            }
        ),
        "{frame:?}"
    );
    assert!(
        text_of(&frame).contains(SECRET),
        "control: the writer reads it"
    );
    ask(
        &server,
        &writer,
        HeldPeerAction::Thread {
            alias: "srv".into(),
            cursor: None,
        },
    )
    .await;
    let frame = writer.rx.try_recv().expect("the writer's thread");
    assert!(
        text_of(&frame).contains(SECRET),
        "control: the thread carries it"
    );
    for other in [&mut mirror, &mut peer_ro, &mut peer_rw, &mut stale] {
        assert!(
            other.rx.try_recv().is_err(),
            "conn {}: a frame meant for the writer reached it",
            other.id
        );
    }
}

/// The tier gate stands on its own: a Peer-tier read-write connection that the daemon even
/// names as the last writer is refused, and gets no text.
#[tokio::test]
async fn a_peer_tier_connection_is_refused_even_if_it_were_the_last_writer() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _receiver, peer) = server_with_a_held_message(dir.path()).await;
    let mut peer_rw = attach(&server, 4, AttachMode::ReadWrite, ConnectionTier::Peer).await;
    server.last_writer_conn_id.store(4, Ordering::SeqCst);
    for action in actions(&peer) {
        ask(&server, &peer_rw, action).await;
        let frame = peer_rw.rx.try_recv().expect("its own answer");
        assert!(
            matches!(
                frame,
                DaemonFrame::HeldPeerMessages {
                    outcome: HeldPeerOutcome::Refused { .. }
                }
            ),
            "{frame:?}"
        );
        assert!(!text_of(&frame).contains(SECRET));
    }
}

/// The writer lease is a live fact: a connection that left the registry, or that a later
/// writer replaced, holds none, whatever the "last writer" record still says.
#[tokio::test]
async fn a_writer_that_left_or_was_replaced_holds_no_live_lease() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _receiver, _peer) = server_with_a_held_message(dir.path()).await;
    let _first = attach(
        &server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.last_writer_conn_id.store(1, Ordering::SeqCst);
    assert!(server.writer_lease_live(1), "control: the writer's lease");
    // The registry drops it (evicted, or it detached): nothing replaced it, and it still
    // is the last writer on record.
    server.registry.lock().await.remove(1);
    assert_eq!(server.last_writer_conn_id.load(Ordering::SeqCst), 1);
    assert!(!server.writer_lease_live(1), "an evicted writer's lease");
    // A successor takes the lease; the old connection never has it back.
    let _second = attach(
        &server,
        2,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.last_writer_conn_id.store(2, Ordering::SeqCst);
    assert!(server.writer_lease_live(2) && !server.writer_lease_live(1));
    // Replaced while still attached.
    let _third = attach(
        &server,
        3,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.last_writer_conn_id.store(3, Ordering::SeqCst);
    assert!(server.writer_lease_live(3) && !server.writer_lease_live(2));
    // An older writer leaving later does not take the current one's lease with it.
    server.registry.lock().await.remove(2);
    assert!(server.writer_lease_live(3));
}
