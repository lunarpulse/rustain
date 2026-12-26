//! Story 26.4 S1: who may ask the link surface, through the real server and its frames.
//!
//! The control is a recorder: what it does (the issuer, the switch) has its own tests. What
//! these prove is that only the current writer reaches it, whatever the action.
//!
//! Child module of `share_surface`, so it reaches the private registry and dispatcher of
//! `server.rs`.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::super::*;
use super::{NOT_WRITER, ShareControl};
use crate::adapters::daemon::protocol::{GuestDecisionRef, ShareAction, ShareOutcome};
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::adapters::share::{Decision, LinkText, PrivateText, Role, SHARING_OFF};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::conversation_delivery::DeliveryMode;
use crate::domain::models::{AppConfig, PortDimension};
use arc_swap::ArcSwap;

/// Counts how many times the surface let an act through.
#[derive(Default)]
struct Recorder {
    reached: AtomicUsize,
}

impl Recorder {
    fn reached(&self) -> usize {
        self.reached.load(Ordering::SeqCst)
    }

    fn pass(&self) -> ShareOutcome {
        self.reached.fetch_add(1, Ordering::SeqCst);
        ShareOutcome::Done
    }
}

#[async_trait::async_trait]
impl ShareControl for Recorder {
    async fn status(&self, _: u64) -> ShareOutcome {
        self.pass()
    }

    async fn enable(&self, _: bool, _: u64) -> ShareOutcome {
        self.pass()
    }

    async fn mint(&self, _: Role, _: bool, _: Option<String>, _: u64) -> ShareOutcome {
        self.pass()
    }

    async fn revoke(&self, _: &str, _: u64) -> ShareOutcome {
        self.pass()
    }

    async fn open(&self, _: &LinkText, _: u64) -> ShareOutcome {
        self.pass()
    }

    async fn resume(&self, _: u64) -> ShareOutcome {
        self.pass()
    }

    async fn retry(&self, _: u64) -> ShareOutcome {
        self.pass()
    }

    async fn close(&self, _: u64) -> ShareOutcome {
        self.pass()
    }

    async fn say(&self, _: &PrivateText, _: DeliveryMode, _: u32, _: u64) -> ShareOutcome {
        self.pass()
    }

    async fn stop(&self, _: u64, _: u64) -> ShareOutcome {
        self.pass()
    }

    async fn on_event(&self, _: &crate::infrastructure::runtime::event_bus::RawEvent) {}

    async fn on_turn(&self, _: Option<u64>) {}
}

fn bare_server(dir: &std::path::Path) -> Arc<AttachServer> {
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
                name: "no runtime in a share test".into(),
                available: vec![],
            })
        }),
    ));
    let (domain_tx, _domain_rx) = mpsc::unbounded_channel();
    AttachServer::new(
        core,
        Arc::new(Mutex::new(crate::domain::models::Conversation::default())),
        domain_tx,
    )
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

async fn act(server: &AttachServer, who: &mut Attached, action: ShareAction) -> ShareOutcome {
    server
        .handle_client_frame_tiered(ClientFrame::ShareAct { action }, who.mode, who.tier, who.id)
        .await;
    match who.rx.try_recv() {
        Ok(DaemonFrame::ShareResult { outcome }) => outcome,
        other => panic!("expected the share answer, got {other:?}"),
    }
}

fn reason(outcome: &ShareOutcome) -> &str {
    match outcome {
        ShareOutcome::Refused { reason } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// Every act that reaches a control.
fn served() -> Vec<ShareAction> {
    vec![
        ShareAction::Status,
        ShareAction::Enable(true),
        ShareAction::Mint {
            role: Role::View,
            dialogs: false,
            audience: None,
        },
        ShareAction::Revoke {
            link_id: "abcdefgh".into(),
        },
        ShareAction::Open {
            link: LinkText::from_pasted("rustain://watch/v1.x.y.z".into()),
        },
        ShareAction::Resume,
        ShareAction::Retry,
        ShareAction::Close,
        ShareAction::Send {
            text: PrivateText::new("hello"),
            mode: DeliveryMode::Steer,
            say: 1,
        },
        ShareAction::Stop { turn: 1 },
    ]
}

/// Every act no end of a link serves in this slice: deciding.
fn not_served() -> Vec<ShareAction> {
    vec![ShareAction::Decide {
        decision: GuestDecisionRef {
            request_id: "r".into(),
            offer_id: "o".into(),
        },
        outcome: Decision::AllowOnce,
    }]
}

/// The tier is judged on its own, ahead of the lease: a peer-tier connection that happens to
/// hold the writer lease is refused for its tier, and nothing reaches the control.
#[tokio::test]
async fn a_peer_tier_connection_holding_the_lease_is_refused_for_its_tier() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let control = Arc::new(Recorder::default());
    assert!(server.bind_share(control.clone()));
    let mut peer = attach(&server, 3, AttachMode::ReadWrite, ConnectionTier::Peer).await;
    server.hold_writer_lease_for_test(3);
    for action in served() {
        match act(&server, &mut peer, action).await {
            ShareOutcome::Refused { reason } => assert_eq!(reason, super::PEER_TIER),
            other => panic!("a peer tier was served: {other:?}"),
        }
    }
    assert_eq!(control.reached(), 0);
}

#[tokio::test]
async fn a_read_only_attach_a_peer_tier_and_a_guest_cannot_mint_or_list() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let control = Arc::new(Recorder::default());
    assert!(server.bind_share(control.clone()));

    let mut writer = attach(
        &server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.hold_writer_lease_for_test(1);
    let mut read_only = attach(
        &server,
        2,
        AttachMode::ReadOnly,
        ConnectionTier::TrustedLocal,
    )
    .await;
    let mut peer = attach(&server, 3, AttachMode::ReadWrite, ConnectionTier::Peer).await;
    let mut not_current = attach(
        &server,
        4,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;

    for who in [&mut read_only, &mut peer, &mut not_current] {
        for action in served() {
            let outcome = act(&server, who, action).await;
            assert!(
                matches!(outcome, ShareOutcome::Refused { .. }),
                "connection {} got {outcome:?}",
                who.id
            );
        }
    }
    assert_eq!(control.reached(), 0, "no refused act reached the control");

    // The control: the current writer is served every one.
    for action in served() {
        let outcome = act(&server, &mut writer, action).await;
        assert_eq!(outcome, ShareOutcome::Done);
    }
    assert_eq!(control.reached(), 10);

    // A writer that left is nobody, even on the same connection.
    server.lose_writer_lease_for_test(1);
    for action in served() {
        let outcome = act(&server, &mut writer, action).await;
        assert_eq!(reason(&outcome), NOT_WRITER);
    }
    assert_eq!(control.reached(), 10);
}

#[tokio::test]
async fn deciding_is_refused_for_the_writer_too() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let control = Arc::new(Recorder::default());
    assert!(server.bind_share(control.clone()));
    let mut writer = attach(
        &server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.hold_writer_lease_for_test(1);
    for action in not_served() {
        let outcome = act(&server, &mut writer, action).await;
        assert_eq!(reason(&outcome), SHARING_OFF);
    }
    assert_eq!(control.reached(), 0);
}

#[tokio::test]
async fn share_off_serves_no_frame_and_changes_no_attach_or_conversation_behaviour() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let mut writer = attach(
        &server,
        1,
        AttachMode::ReadWrite,
        ConnectionTier::TrustedLocal,
    )
    .await;
    server.hold_writer_lease_for_test(1);

    // No control bound: the writer reads that sharing is off and has nothing to list.
    let status = act(&server, &mut writer, ShareAction::Status).await;
    assert_eq!(
        status,
        ShareOutcome::Status {
            enabled: false,
            roles: Vec::new(),
            grants: Vec::new(),
            reader: None,
        }
    );
    let mint = ShareAction::Mint {
        role: Role::View,
        dialogs: false,
        audience: None,
    };
    assert_eq!(reason(&act(&server, &mut writer, mint).await), SHARING_OFF);
    let revoke = ShareAction::Revoke {
        link_id: "abcdefgh".into(),
    };
    assert_eq!(
        reason(&act(&server, &mut writer, revoke).await),
        SHARING_OFF
    );
    for action in [
        ShareAction::Open {
            link: LinkText::from_pasted("rustain://watch/v1.x.y.z".into()),
        },
        ShareAction::Resume,
        ShareAction::Retry,
    ] {
        assert_eq!(
            reason(&act(&server, &mut writer, action).await),
            SHARING_OFF
        );
    }
    assert_eq!(
        act(&server, &mut writer, ShareAction::Close).await,
        ShareOutcome::Done,
        "closing what was never open changes nothing"
    );
    assert!(
        reason(&act(&server, &mut writer, ShareAction::Enable(true)).await).contains("paired"),
        "turning it on says what it needs"
    );
    for action in not_served() {
        assert_eq!(
            reason(&act(&server, &mut writer, action).await),
            SHARING_OFF
        );
    }
    assert!(
        server.conversation_receiver().is_none(),
        "no receiver was made"
    );
}

/// Whoever is bound as told-of-retirement sees the session's first step of replacement: the
/// incarnation it is told in is still the old one, because no successor exists yet.
#[tokio::test]
async fn a_clear_tells_the_links_before_the_successor_exists() {
    use crate::adapters::conversation::policy::ConversationPolicy;
    use crate::adapters::conversation::receiver::{ConversationReceiver, monotonic_ms};
    use crate::domain::models::conversation_delivery::{
        GrantId, LocalPrincipal, SessionIncarnation,
    };
    use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
    use crate::domain::services::conversation_mailbox::Startup;

    struct Paired;
    impl GrantAuthority for Paired {
        fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
            Some(QualifiedGrant {
                alias: "srv".into(),
                generation: 1,
                grant: GrantId::parse("g1").unwrap(),
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    assert!(
        !server.bind_share_retired(Arc::new(|| {})),
        "no session exists to tell of"
    );
    let (receiver, _) = server.conversation_session(|| {
        ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(Paired),
        )
    });
    let told: Arc<parking_lot::Mutex<Vec<SessionIncarnation>>> = Arc::default();
    let listener = {
        let (told, receiver) = (told.clone(), receiver.clone());
        Arc::new(move || told.lock().push(receiver.incarnation()))
    };
    assert!(server.bind_share_retired(listener.clone()));
    assert!(
        !server.bind_share_retired(listener),
        "one listener, bound once"
    );

    server.clear_conversation_for_test().await;

    assert_eq!(*told.lock(), vec![SessionIncarnation::from_bytes([1; 16])]);
    assert_ne!(
        receiver.incarnation(),
        SessionIncarnation::from_bytes([1; 16]),
        "control: the session was replaced"
    );
}
