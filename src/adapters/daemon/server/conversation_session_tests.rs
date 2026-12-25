//! Story 27.5: the daemon session's one conversation receiver serves every kind of
//! principal. A local principal's item is listed with its label, released or discarded by
//! the current writer alone and woken as a tainted turn that is not the operator's; the
//! session composes its receiver once, however many callers race for it; and a consumer
//! that does not serve a kind says so by name.
//!
//! No production caller can create a local item yet (27.1 and 27.2 add the front doors), so
//! these are component tests: the real receiver, writer surface and scheduler, with an item
//! entered through the types that exist.
//!
//! Child module of `server.rs`, so it reaches the private registry and frame dispatcher.

use super::conversation_session::{PairedAnswers, answered_hook};
use super::turn_interrupt::wake_origin;
use super::*;
use crate::adapters::conversation::policy::{Accept, ConversationPolicy};
use crate::adapters::conversation::receiver::{
    Admission, ConversationReceiver, LocalArrival, LocalIntent, VerifiedArrival, monotonic_ms,
};
use crate::adapters::conversation::scheduler::{
    ConversationScheduler, ConversationTurnPort, RunningTurn,
};
use crate::adapters::conversation::test_support::inject_local;
use crate::adapters::daemon::protocol::{HeldPeerAction, HeldPeerOutcome};
use crate::adapters::daemon::server::conversation_surface::ConversationSurface;
use crate::adapters::noop::{NoOpMemory, NoOpPersona, NoOpSecurity, NoOpStorage};
use crate::domain::errors::AdapterCompositionError;
use crate::domain::models::conversation_delivery::{
    ConversationConsumer, DeliveryIntent, DeliveryMode, DeliveryReceipt, EventKind, GrantId,
    ItemKey, LocalPrincipal, MessageId, PrincipalKey, ReadHandle, ReadScope, RefusalReason,
    SessionIncarnation, ThreadId, UnservedKind, WatchResult,
};
use crate::domain::models::taint::ProvenanceTag;
use crate::domain::models::{AppConfig, PortDimension, TurnOrigin, TurnRoute};
use crate::domain::ports::StoragePort;
use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
use crate::domain::services::conversation_mailbox::{Boundary, IngestOutcome, Startup};
use arc_swap::ArcSwap;

const BODY: &str = "LOCAL-SESSION-BODY";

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
                name: "no runtime in a session test".into(),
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

fn receiver(policy: ConversationPolicy) -> Arc<ConversationReceiver> {
    Arc::new(ConversationReceiver::new(
        LocalPrincipal::parse("hq").unwrap(),
        SessionIncarnation::from_bytes([1; 16]),
        policy,
        Startup::ProvenFresh,
        monotonic_ms(),
        Arc::new(Qualified),
    ))
}

pub(super) struct Attached {
    pub(super) id: u64,
    pub(super) rx: mpsc::Receiver<DaemonFrame>,
}

pub(super) async fn attach(server: &AttachServer, id: u64) -> Attached {
    let (tx, rx) = mpsc::channel(16);
    server.registry.lock().await.conns.push(Conn {
        id,
        tx,
        terminal_tx: watch::channel(None).0,
        mode: AttachMode::ReadWrite,
        tier: ConnectionTier::TrustedLocal,
        approval_ready: true,
    });
    Attached { id, rx }
}

pub(super) async fn ask(
    server: &AttachServer,
    who: &mut Attached,
    action: HeldPeerAction,
) -> HeldPeerOutcome {
    server
        .handle_client_frame_tiered(
            ClientFrame::HeldPeerMessages { action },
            AttachMode::ReadWrite,
            ConnectionTier::TrustedLocal,
            who.id,
        )
        .await;
    // Frames that are not the answer (the context state a `/clear` sends) are read past.
    for _ in 0..8 {
        if let DaemonFrame::HeldPeerMessages { outcome } =
            who.rx.try_recv().expect("an answer to its own connection")
        {
            return outcome;
        }
    }
    panic!("no held-messages answer among the first frames");
}

pub(super) fn items(
    outcome: HeldPeerOutcome,
) -> Vec<crate::adapters::daemon::protocol::HeldPeerItem> {
    match outcome {
        HeldPeerOutcome::Items { items } => items,
        other => panic!("items expected, got {other:?}"),
    }
}

/// The session's port in a test that has no provider: the scheduler starts at most one
/// turn, and the origin that turn would have is the one the daemon derives from the wake.
struct RecordingPort {
    receiver: Arc<ConversationReceiver>,
    idle: std::sync::atomic::AtomicBool,
    started: parking_lot::Mutex<Vec<TurnOrigin>>,
}

#[async_trait::async_trait]
impl ConversationTurnPort for RecordingPort {
    fn idle(&self) -> bool {
        self.idle.load(Ordering::SeqCst)
    }
    async fn running_turn(&self) -> Option<RunningTurn> {
        None
    }
    async fn turn_ended(&self, _: u64) -> bool {
        true
    }
    async fn start_turn(&self) -> bool {
        let Some((principal, _)) = self.receiver.staged_wake() else {
            return false;
        };
        self.started.lock().push(wake_origin(&principal));
        self.idle.store(false, Ordering::SeqCst);
        true
    }
}

fn receipt(receiver: &ConversationReceiver, principal: &str, message: &str) -> DeliveryReceipt {
    let key = ItemKey {
        principal: PrincipalKey::parse(principal).unwrap(),
        message: MessageId::parse(message).unwrap(),
    };
    receiver
        .with_mailbox(|mailbox| mailbox.receipt_of(&key))
        .expect("the item is known")
}

pub(super) fn decide(
    item: &crate::adapters::daemon::protocol::HeldPeerItem,
    release: bool,
) -> HeldPeerAction {
    HeldPeerAction::Decide {
        peer: item.peer.clone(),
        message: item.message.clone(),
        incarnation: item.incarnation,
        generation: item.generation,
        release,
    }
}

/// "Local item": held, listed with its label; a stale writer decides nothing; release
/// starts one tainted turn that is not the operator's and touches that item only; discard
/// refuses it and starts nothing.
#[tokio::test]
async fn a_held_local_item_is_listed_released_into_one_tainted_turn_and_discarded_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let policy = ConversationPolicy::disabled();
    let receiver = receiver(policy);
    // The surface as the session binds it, but with no nudge: this test drives the
    // scheduler itself, against a port that records the turn the daemon would start.
    assert!(server.bind_held_surface(Arc::new(ConversationSurface::new(
        Arc::clone(&receiver),
        answered_hook(
            Arc::new(std::sync::OnceLock::new()),
            Arc::new(std::sync::OnceLock::new()),
        ),
        Arc::new(|| {}),
        Arc::new({
            let server = Arc::downgrade(&server);
            move |epoch| {
                server
                    .upgrade()
                    .is_some_and(|server| server.writer_lease_live(epoch))
            }
        }),
    ))));
    let port = Arc::new(RecordingPort {
        receiver: Arc::clone(&receiver),
        idle: std::sync::atomic::AtomicBool::new(true),
        started: parking_lot::Mutex::new(Vec::new()),
    });
    let scheduler = ConversationScheduler::new(Arc::clone(&receiver), port.clone());
    let mut writer = attach(&server, 1).await;
    let mut stale = attach(&server, 2).await;
    server.last_writer_conn_id.store(1, Ordering::SeqCst);

    // Two local items, held by default (hold is the writer's policy until they say otherwise).
    for id in ["m1", "m2"] {
        assert!(matches!(
            inject_local(&receiver, "laptop", "laptop-a", id, BODY, false),
            crate::domain::services::conversation_mailbox::IngestOutcome::Accepted { .. }
        ));
    }

    // Listed, with the origin's own label and the opaque principal key.
    let listed = items(ask(&server, &mut writer, HeldPeerAction::List).await);
    assert_eq!(listed.len(), 2);
    let first = listed.iter().find(|i| i.message == "m1").expect("m1");
    let second = listed.iter().find(|i| i.message == "m2").expect("m2");
    assert_eq!(first.peer, "local:laptop-a");
    assert_eq!(first.alias, "laptop");
    assert_eq!(first.label, "local laptop (peer, unverified)");
    assert_eq!(first.body.clone().into_inner(), BODY);

    // A writer whose lease is not the current one decides nothing.
    let refused = ask(&server, &mut stale, decide(first, true)).await;
    assert!(
        matches!(refused, HeldPeerOutcome::Refused { .. }),
        "{refused:?}"
    );
    assert!(matches!(
        receipt(&receiver, "local:laptop-a", "m1"),
        DeliveryReceipt::Held(_)
    ));
    assert!(!scheduler.run(Boundary::Idle).await.started);

    // Release applies to that item only: one turn starts for it, and the other item stays held.
    let outcome = ask(&server, &mut writer, decide(first, true)).await;
    assert!(matches!(outcome, HeldPeerOutcome::Released), "{outcome:?}");
    assert!(matches!(
        receipt(&receiver, "local:laptop-a", "m2"),
        DeliveryReceipt::Held(_)
    ));
    let ran = scheduler.run(Boundary::Idle).await;
    assert!(ran.started, "{ran:?}");
    let started = port.started.lock().clone();
    assert_eq!(started.len(), 1, "one turn");
    let origin = &started[0];
    assert_eq!(
        origin,
        &TurnOrigin::LocalSession {
            principal: LocalPrincipal::parse("laptop-a").unwrap()
        }
    );
    assert_eq!(
        origin.provenance(),
        ProvenanceTag::SelfOriginated,
        "a local wake taints its turn"
    );
    assert_ne!(
        origin.route(),
        TurnRoute::Interactive,
        "never the operator's"
    );

    // Discard refuses the other item and starts nothing.
    let outcome = ask(&server, &mut writer, decide(second, false)).await;
    assert!(matches!(outcome, HeldPeerOutcome::Discarded), "{outcome:?}");
    assert!(matches!(
        receipt(&receiver, "local:laptop-a", "m2"),
        DeliveryReceipt::Refused(_)
    ));
    assert!(!scheduler.run(Boundary::Idle).await.started);
    assert_eq!(port.started.lock().len(), 1, "no second turn");
}

/// The thread of a paired alias holds that peer's items. A local item that carries the same
/// alias is not in it: not as an item, and not as an event.
#[tokio::test]
async fn a_paired_aliass_thread_never_returns_a_local_item_that_has_the_same_alias() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let peer = PeerId::from_public_key(&[4; 32]).unwrap();
    let policy: toml::Value = toml::from_str(&format!(
        "[conversation]\nenabled = true\n[conversation.peers.{}]\naccept = \"hold\"\n",
        peer.as_str()
    ))
    .unwrap();
    let receiver = receiver(ConversationPolicy::from_tools_config(Some(&policy)).unwrap());
    assert!(server.bind_held_surface(Arc::new(ConversationSurface::new(
        Arc::clone(&receiver),
        answered_hook(
            Arc::new(std::sync::OnceLock::new()),
            Arc::new(std::sync::OnceLock::new()),
        ),
        Arc::new(|| {}),
        Arc::new(|_| true),
    ))));
    let mut writer = attach(&server, 1).await;
    server.last_writer_conn_id.store(1, Ordering::SeqCst);
    receiver
        .admit(
            &Allow,
            VerifiedArrival {
                peer: peer.clone(),
                alias: "srv".into(),
                pair_generation: 1,
                intent: DeliveryIntent::Text,
                thread: ThreadId::parse("t").unwrap(),
                message: MessageId::parse("paired").unwrap(),
                mode: DeliveryMode::Steer,
                source_incarnation: SessionIncarnation::from_bytes([2; 16]),
                destination_incarnation: SessionIncarnation::from_bytes([1; 16]),
                grant: GrantId::parse("g1").unwrap(),
                body: "from the paired peer".into(),
                valid_for_ms: 600_000,
                arrived: std::time::Instant::now(),
            },
        )
        .await;
    // The same alias, from a local session.
    inject_local(&receiver, "srv", "laptop-a", "local", BODY, false);

    // A first read (a reset snapshot) holds the paired item alone.
    let HeldPeerOutcome::Thread { watch, .. } = ask(
        &server,
        &mut writer,
        HeldPeerAction::Thread {
            alias: "srv".into(),
            cursor: None,
        },
    )
    .await
    else {
        panic!("a thread expected");
    };
    let shown = serde_json::to_string(&watch).unwrap();
    assert!(shown.contains("from the paired peer"), "control: {shown}");
    assert!(!shown.contains(BODY), "a local item leaked: {shown}");

    // A reader that keeps its cursor sees neither the local item's arrival nor its receipts.
    let handle = ReadHandle::authorize(ReadScope::Session, receiver.incarnation());
    let WatchResult::Reset { next, .. } =
        receiver.with_mailbox(|mailbox| mailbox.watch(&handle, None))
    else {
        panic!("a reset expected");
    };
    inject_local(&receiver, "srv", "laptop-a", "local2", BODY, true);
    let HeldPeerOutcome::Thread { watch, .. } = ask(
        &server,
        &mut writer,
        HeldPeerAction::Thread {
            alias: "srv".into(),
            cursor: Some(next),
        },
    )
    .await
    else {
        panic!("a thread expected");
    };
    match watch {
        WatchResult::Events { events, .. } => {
            assert!(
                events.iter().all(|event| match &event.kind {
                    EventKind::Arrived(item) => {
                        item.origin().principal().key()
                            != PrincipalKey::parse("local:laptop-a").unwrap()
                    }
                    EventKind::Item { key, .. } => matches!(key.principal, PrincipalKey::Peer(_)),
                    EventKind::Attempt { .. } => false,
                }),
                "{events:?}"
            );
        }
        other => panic!("events expected, got {other:?}"),
    }
}

/// The session composes its receiver once, however many callers ask at once and whichever
/// comes first; its writer surface exists then and not before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_session_composes_one_receiver_under_a_race_and_its_surface_exists_only_then() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let mut writer = attach(&server, 1).await;
    server.last_writer_conn_id.store(1, Ordering::SeqCst);

    // Before any composition: nobody composed a receiver, so the frames are refused as ever.
    let before = ask(&server, &mut writer, HeldPeerAction::List).await;
    assert!(
        matches!(&before, HeldPeerOutcome::Refused { reason } if reason == "This daemon holds no peer conversation."),
        "{before:?}"
    );
    assert!(!server.claim_paired_conversation(), "nothing to claim yet");

    let composed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let runtime = tokio::runtime::Handle::current();
    let racers: Vec<_> = (0..16)
        .map(|_| {
            let server = Arc::clone(&server);
            let composed = Arc::clone(&composed);
            let runtime = runtime.clone();
            std::thread::spawn(move || {
                // The daemon composes inside its runtime; the racers do the same.
                let _inside = runtime.enter();
                server
                    .conversation_session(|| {
                        composed.fetch_add(1, Ordering::SeqCst);
                        // Give the other racers time to arrive while this one composes.
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        ConversationReceiver::new(
                            LocalPrincipal::parse("hq").unwrap(),
                            SessionIncarnation::from_bytes([1; 16]),
                            ConversationPolicy::disabled(),
                            Startup::ProvenFresh,
                            monotonic_ms(),
                            Arc::new(Qualified),
                        )
                    })
                    .0
            })
        })
        .collect();
    let receivers: Vec<_> = racers.into_iter().map(|r| r.join().unwrap()).collect();
    assert_eq!(composed.load(Ordering::SeqCst), 1, "composed exactly once");
    assert!(receivers.windows(2).all(|w| Arc::ptr_eq(&w[0], &w[1])));

    // After it: the surface answers (an empty list), and the paired parts are claimed once.
    let after = items(ask(&server, &mut writer, HeldPeerAction::List).await);
    assert!(after.is_empty());
    assert!(server.claim_paired_conversation());
    assert!(!server.claim_paired_conversation());
}

/// "Unknown kind", answered hook: a principal the hook has no record for is an error that
/// names the hook, never a silent no-op; a paired peer's record is told through its route.
#[test]
fn the_answered_hook_names_itself_for_a_kind_it_has_no_record_for() {
    let answers: Arc<std::sync::OnceLock<PairedAnswers>> = Arc::new(std::sync::OnceLock::new());
    let hook = answered_hook(Arc::clone(&answers), Arc::new(std::sync::OnceLock::new()));
    let thread = ThreadId::parse("t").unwrap();
    let (ask, reply) = (
        MessageId::parse("a").unwrap(),
        MessageId::parse("r").unwrap(),
    );
    let local = PrincipalKey::parse("local:laptop-a").unwrap();
    let peer = PrincipalKey::Peer(PeerId::from_public_key(&[4; 32]).unwrap());

    let error = hook(&local, &thread, &ask, &reply).expect_err("a local principal has no record");
    assert_eq!(
        error,
        UnservedKind {
            consumer: ConversationConsumer::AnsweredHook,
            kind: "local"
        }
    );
    assert!(error.to_string().contains("answered hook"), "{error}");
    // No paired route yet: a peer is no more served than a local one.
    assert_eq!(
        hook(&peer, &thread, &ask, &reply).unwrap_err().consumer,
        ConversationConsumer::AnsweredHook
    );

    let told = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let sink = Arc::clone(&told);
    assert!(
        answers
            .set(Arc::new(move |peer, _, ask, reply| sink.lock().push((
                peer.clone(),
                ask.clone(),
                reply.clone()
            ))))
            .is_ok()
    );
    assert!(hook(&peer, &thread, &ask, &reply).is_ok());
    assert_eq!(told.lock().len(), 1, "the paired peer's record was told");
    assert!(
        hook(&local, &thread, &ask, &reply).is_err(),
        "a route for peers serves no local principal"
    );
    assert_eq!(told.lock().len(), 1);
}

/// "Local wake": a local principal's wake gets its own origin, never the operator's and
/// never a paired peer's; every restriction of a remote peer's wake holds for it.
#[test]
fn a_local_wake_is_started_as_a_local_session_never_as_the_operator_or_a_peer() {
    let local = PrincipalKey::parse("local:laptop-a").unwrap();
    let peer = PrincipalKey::Peer(PeerId::from_public_key(&[4; 32]).unwrap());
    let local_origin = wake_origin(&local);
    let peer_origin = wake_origin(&peer);
    assert!(matches!(local_origin, TurnOrigin::LocalSession { .. }));
    assert!(matches!(peer_origin, TurnOrigin::RemotePeer { .. }));
    assert_ne!(local_origin.route(), peer_origin.route());
    assert_eq!(local_origin.provenance(), peer_origin.provenance());
    assert_eq!(local_origin.provenance(), ProvenanceTag::SelfOriginated);
    let source = local_origin.approval_source("conversation");
    assert!(source.from_other_party());
    assert!(source.policy_principal().is_none(), "no peer trust applies");
}

/// A provider that can prove acceptance, records each request it is given, asks for one
/// tool call that needs approval and then finishes.
struct RecordingProvider {
    calls: std::sync::atomic::AtomicUsize,
    requests: parking_lot::Mutex<Vec<Vec<crate::domain::models::Message>>>,
}

#[async_trait::async_trait]
impl crate::domain::ports::StreamingProvider for RecordingProvider {
    async fn stream_completion(
        &self,
        messages: Vec<crate::domain::models::Message>,
        _options: crate::domain::models::CompletionOptions,
    ) -> Result<
        futures::stream::BoxStream<'static, crate::domain::models::StreamChunk>,
        crate::domain::errors::ProviderError,
    > {
        use crate::domain::models::{StopReason, StreamChunk};
        use futures::StreamExt;
        // What a real adapter does: bind the serialized request, say it was written and
        // that the provider accepted it.
        let last = messages.last().expect("a request has a message");
        let body = serde_json::json!({"messages": [{
            "role": "user",
            "content": format!("{}{}", last.context_prefix.clone().unwrap_or_default(), last.content),
        }]});
        if let Some(exchange) = crate::adapters::provider::request_evidence::bind_current(
            &serde_json::to_vec(&body).unwrap(),
        ) {
            exchange.sent(true);
            exchange.accepted();
        }
        self.requests.lock().push(messages);
        let chunks = if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            vec![
                StreamChunk::ToolUse {
                    id: "local-wake-tool".to_owned(),
                    name: "Bash".to_owned(),
                    input: serde_json::json!({"command": "echo local"}),
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::ToolUse,
                    explicit_terminal: true,
                },
            ]
        } else {
            vec![
                StreamChunk::Text {
                    content: "done".to_owned(),
                    parent_tool_use_id: None,
                },
                StreamChunk::TurnComplete {
                    stop_reason: StopReason::EndTurn,
                    explicit_terminal: true,
                },
            ]
        };
        Ok(futures::stream::iter(chunks).boxed())
    }
    fn supports_request_evidence(&self) -> bool {
        true
    }
    async fn abort(&self) -> Result<(), crate::domain::errors::ProviderError> {
        Ok(())
    }
    fn provider_id(&self) -> String {
        "recording".to_owned()
    }
    fn list_models(&self) -> Vec<crate::domain::models::ModelDescriptor> {
        vec![]
    }
    async fn health_check(&self) -> Result<(), crate::domain::errors::ProviderError> {
        Ok(())
    }
    async fn connectivity_probe(
        &self,
    ) -> Result<crate::domain::ports::ProbeOutcome, crate::domain::errors::ProviderError> {
        Ok(crate::domain::ports::ProbeOutcome {
            latency: std::time::Duration::ZERO,
        })
    }
}

/// "Local wake", end to end through the daemon's own turn: a held local item, the writer's
/// release over the real surface, the session's own scheduler and `DaemonSessionTurns`. The
/// provider records its request and proves acceptance, and asks for one tool call that needs
/// approval. Exactly one turn runs; its request holds the labelled body; the tool call is
/// judged as a local session's (tainted: it needs approval, and the approval names the local
/// session, never the operator's foreground turn).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_released_local_item_wakes_one_turn_whose_tool_call_is_judged_as_a_local_sessions() {
    use crate::adapters::daemon::server::tests::mock_core_with_provider;
    use crate::domain::models::ApprovalOutcome;
    use crate::domain::models::tool_call::ApprovalSource;
    use crate::domain::services::approval_runtime::ApprovalRuntimeEvent;

    let dir = tempfile::tempdir().unwrap();
    let provider = Arc::new(RecordingProvider {
        calls: std::sync::atomic::AtomicUsize::new(0),
        requests: parking_lot::Mutex::new(Vec::new()),
    });
    let (core, _) = mock_core_with_provider(dir.path(), provider.clone());
    let runtime = core.ensure_runtime().await.unwrap();
    let mut approvals = runtime.approval.subscribe();
    let (domain_tx, domain_rx) = mpsc::unbounded_channel();
    let server = AttachServer::new(
        core,
        Arc::new(Mutex::new(crate::domain::models::Conversation {
            id: "local-wake".into(),
            ..Default::default()
        })),
        domain_tx,
    );
    let listener = tokio::net::UnixListener::bind(dir.path().join("wake.sock")).unwrap();
    let shutdown = tokio_util::sync::CancellationToken::new();
    let service = {
        let server = server.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move {
            server.run(listener, domain_rx, None, None, shutdown).await;
        })
    };

    // The session composes its receiver, scheduler, `DaemonSessionTurns` and surface.
    let (receiver, _scheduler) = server.conversation_session(|| {
        ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(Qualified),
        )
    });
    let mut writer = attach(&server, 1).await;
    server.last_writer_conn_id.store(1, Ordering::SeqCst);
    assert!(matches!(
        inject_local(&receiver, "laptop", "laptop-a", "m1", BODY, false),
        crate::domain::services::conversation_mailbox::IngestOutcome::Accepted { .. }
    ));
    let listed = items(ask(&server, &mut writer, HeldPeerAction::List).await);
    assert_eq!(listed.len(), 1);
    // The writer releases it; the surface nudges the session's own scheduler.
    server
        .handle_client_frame_tiered(
            ClientFrame::HeldPeerMessages {
                action: decide(&listed[0], true),
            },
            AttachMode::ReadWrite,
            ConnectionTier::TrustedLocal,
            1,
        )
        .await;

    let bound = std::time::Duration::from_secs(20);
    let (id, source, tool) = loop {
        let event = tokio::time::timeout(bound, approvals.recv())
            .await
            .expect("the woken turn asks for approval")
            .unwrap();
        if let ApprovalRuntimeEvent::Requested {
            id, source, tool, ..
        } = event
        {
            break (id, source, tool);
        }
    };
    assert_eq!(tool, "Bash");
    assert!(
        matches!(&source, ApprovalSource::LocalSession { principal, .. }
            if principal.as_str() == "laptop-a"),
        "judged as a local session's call, not the operator's: {source:?}"
    );
    assert!(source.policy_principal().is_none());
    runtime
        .approval
        .resolve(
            &id,
            ApprovalOutcome::Reject { feedback: None },
            crate::domain::models::PermissionResolution::Operator,
        )
        .await;
    // The turn ends; its lock is free again.
    drop(
        tokio::time::timeout(bound, server.turn_serial.lock())
            .await
            .expect("the turn settles"),
    );

    // One turn, one request that held the labelled body and a tool-result continuation.
    let requests = provider.requests.lock().clone();
    assert_eq!(requests.len(), 2, "one turn: the call and its continuation");
    let first = requests[0].last().unwrap();
    let text = format!(
        "{}{}",
        first.context_prefix.clone().unwrap_or_default(),
        first.content
    );
    assert!(text.contains(BODY), "{text}");
    assert!(text.contains("local laptop (peer, unverified)"), "{text}");
    assert!(
        receipt_of_local(&receiver, "m1") == DeliveryReceipt::Admitted,
        "the provider's acceptance admitted it"
    );
    assert!(receiver.staged_wake().is_none());
    shutdown.cancel();
    service.await.unwrap();
}

fn receipt_of_local(receiver: &ConversationReceiver, message: &str) -> DeliveryReceipt {
    receipt(receiver, "local:laptop-a", message)
}

/// "Unknown kind", thread view: a thread asked for by an encoded local principal is refused
/// by name, not answered empty; a paired alias keeps its answer.
#[tokio::test]
async fn a_thread_asked_for_by_a_local_principal_is_refused_by_the_thread_view() {
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let receiver = receiver(ConversationPolicy::disabled());
    assert!(server.bind_held_surface(Arc::new(ConversationSurface::new(
        Arc::clone(&receiver),
        answered_hook(
            Arc::new(std::sync::OnceLock::new()),
            Arc::new(std::sync::OnceLock::new()),
        ),
        Arc::new(|| {}),
        Arc::new(|_| true),
    ))));
    let mut writer = attach(&server, 1).await;
    server.last_writer_conn_id.store(1, Ordering::SeqCst);
    inject_local(&receiver, "laptop", "laptop-a", "m1", BODY, false);

    let outcome = ask(
        &server,
        &mut writer,
        HeldPeerAction::Thread {
            alias: "local:laptop-a".into(),
            cursor: None,
        },
    )
    .await;
    let HeldPeerOutcome::Refused { reason } = outcome else {
        panic!("a refusal expected, got {outcome:?}");
    };
    assert_eq!(
        reason,
        UnservedKind {
            consumer: ConversationConsumer::ThreadView,
            kind: "local"
        }
        .to_string()
    );
    assert!(reason.contains("thread view") && !reason.contains(BODY));
    // A paired alias is answered as ever (here: a thread with nothing in it).
    let paired = ask(
        &server,
        &mut writer,
        HeldPeerAction::Thread {
            alias: "srv".into(),
            cursor: None,
        },
    )
    .await;
    assert!(
        matches!(paired, HeldPeerOutcome::Thread { .. }),
        "{paired:?}"
    );
}

/// Aliases have no grammar beyond "not blank", so a paired peer may be named like a local
/// key. Its thread is answered as ever, with its open ask; the same request with no such
/// peer is refused by the thread view.
#[tokio::test]
async fn a_paired_peer_named_like_a_local_key_keeps_its_thread_and_open_ask() {
    use crate::adapters::peer_authority::Pairings;
    use crate::domain::models::conversation_delivery::AskAddressee;
    use crate::domain::services::pairing::{Hex, Proof};

    struct Named;
    impl GrantAuthority for Named {
        fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
            Some(QualifiedGrant {
                alias: "local:lab".into(),
                generation: 1,
                grant: GrantId::parse("g1").unwrap(),
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let peer_key = [4_u8; 32];
    let journal = Pairings::for_workspace(dir.path());
    let ceremony = Hex([7; 16]);
    journal
        .begin_pending(ceremony, "local:lab", Hex(peer_key))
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

    let server = bare_server(dir.path());
    let peer = PeerId::from_public_key(&peer_key).unwrap();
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
        Arc::new(Named),
    ));
    assert!(server.bind_held_surface(Arc::new(ConversationSurface::new(
        Arc::clone(&receiver),
        answered_hook(
            Arc::new(std::sync::OnceLock::new()),
            Arc::new(std::sync::OnceLock::new()),
        ),
        Arc::new(|| {}),
        Arc::new(|_| true),
    ))));
    let mut writer = attach(&server, 1).await;
    server.last_writer_conn_id.store(1, Ordering::SeqCst);
    receiver
        .admit(
            &Allow,
            VerifiedArrival {
                peer,
                alias: "local:lab".into(),
                pair_generation: 1,
                intent: DeliveryIntent::Ask(AskAddressee::Operator),
                thread: ThreadId::parse("t").unwrap(),
                message: MessageId::parse("ask1").unwrap(),
                mode: DeliveryMode::Steer,
                source_incarnation: SessionIncarnation::from_bytes([2; 16]),
                destination_incarnation: SessionIncarnation::from_bytes([1; 16]),
                grant: GrantId::parse("g1").unwrap(),
                body: "a question from the paired peer".into(),
                valid_for_ms: 600_000,
                arrived: std::time::Instant::now(),
            },
        )
        .await;

    let HeldPeerOutcome::Thread {
        alias,
        watch,
        open_asks,
        ..
    } = ask(
        &server,
        &mut writer,
        HeldPeerAction::Thread {
            alias: "local:lab".into(),
            cursor: None,
        },
    )
    .await
    else {
        panic!("a paired alias gets its thread, whatever it looks like");
    };
    assert_eq!(alias, "local:lab");
    // (Its items are listed under the label's sanitized form, as before this story.)
    let _ = watch;
    assert_eq!(open_asks.len(), 1, "its open ask is there");

    // No peer is named `local:other`: that one is a local key's, and refused by name.
    let refused = ask(
        &server,
        &mut writer,
        HeldPeerAction::Thread {
            alias: "local:other".into(),
            cursor: None,
        },
    )
    .await;
    assert!(
        matches!(&refused, HeldPeerOutcome::Refused { reason } if reason.contains("thread view")),
        "{refused:?}"
    );
}

// ---- /clear replaces the session (Story 27.1 slice 2, part 2c; ADR-27-1-02 section 4) ----

/// A server with no runtime to build (each attempt is a turn that started, and is counted)
/// and the given storage.
fn replacing_server(
    dir: &std::path::Path,
    storage: Arc<dyn StoragePort>,
) -> (Arc<AttachServer>, Arc<std::sync::atomic::AtomicUsize>) {
    let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = Arc::clone(&turns);
    let core = Arc::new(crate::adapters::daemon::runtime::DaemonCore::new(
        dir.to_path_buf(),
        Arc::new(ArcSwap::from_pointee(AppConfig::default())),
        Arc::new(NoOpMemory),
        storage,
        Arc::new(NoOpSecurity),
        Arc::new(NoOpPersona),
        Arc::new(crate::adapters::rap::PeerTopicStore::new()),
        Box::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            Err(AdapterCompositionError::UnknownAdapter {
                port: PortDimension::Tools,
                name: "no runtime in a replacement test".into(),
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
    (server, turns)
}

const SESSION: &str = "session-aaaa";
const SENDER: &str = "session-bbbb";

/// The session's receiver, composed the way the daemon composes it, bound as a session.
fn composed(server: &Arc<AttachServer>, policy: ConversationPolicy) -> Arc<ConversationReceiver> {
    let (receiver, _scheduler) = server.conversation_session(|| {
        ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            policy,
            Startup::ProvenFresh,
            monotonic_ms(),
            Arc::new(Qualified),
        )
    });
    assert!(receiver.bind_session(LocalPrincipal::parse(SESSION).unwrap()));
    receiver
}

fn local_arrival(receiver: &ConversationReceiver, id: &str) -> LocalArrival {
    LocalArrival {
        source: LocalPrincipal::parse(SENDER).unwrap(),
        display_id: "b1b2c3d4".into(),
        thread: ThreadId::parse("t").unwrap(),
        message: MessageId::parse(id).unwrap(),
        mode: DeliveryMode::Steer,
        source_incarnation: SessionIncarnation::from_bytes([2; 16]),
        destination_incarnation: receiver.incarnation(),
        body: BODY.into(),
        lifetime_ms: 60_000,
        arrived: std::time::Instant::now(),
        intent: LocalIntent::Text,
    }
}

fn told_of(server: &AttachServer) -> Arc<parking_lot::Mutex<Vec<SessionIncarnation>>> {
    let told = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let sink = Arc::clone(&told);
    assert!(
        server.bind_session_replaced(Arc::new(move |incarnation| sink.lock().push(incarnation)))
    );
    assert!(
        !server.bind_session_replaced(Arc::new(|_| {})),
        "the listener is bound once"
    );
    told
}

#[tokio::test]
async fn clear_while_a_wake_waits_for_the_turn_lock_starts_no_turn_and_leaves_nothing_in_the_successor()
 {
    let dir = tempfile::tempdir().unwrap();
    let (server, turns) = replacing_server(dir.path(), Arc::new(NoOpStorage));
    let receiver = composed(&server, ConversationPolicy::disabled());
    let told = told_of(&server);
    let old = receiver.incarnation();
    receiver.set_session_policy(Accept::Allow);
    assert!(matches!(
        receiver.admit_local(local_arrival(&receiver, "m1")),
        Admission::Decided(IngestOutcome::Accepted { .. })
    ));
    assert!(receiver.schedule(Boundary::Idle, None).staged);

    // A running turn holds the lock. The `/clear` queues first and the wake claims what is
    // staged, then queues behind it: the wake's turn gets the lock after the replacement.
    let running = server.turn_serial.lock().await;
    let clear = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            server
                .drive_user_turn_from("/clear".to_owned(), None, None)
                .await;
        }
    });
    tokio::task::yield_now().await;
    let wake = tokio::spawn({
        let server = Arc::clone(&server);
        async move { server.drive_wake_turn().await }
    });
    tokio::task::yield_now().await;
    assert!(
        receiver.wake_staged(),
        "both are waiting and the wake is still staged"
    );
    drop(running);
    clear.await.unwrap();
    wake.await.unwrap();

    assert_eq!(turns.load(Ordering::SeqCst), 0, "no turn was started");
    assert_ne!(receiver.incarnation(), old);
    assert_eq!(*told.lock(), [receiver.incarnation()]);
    assert!(receiver.staged_wake_claim().is_none());
    assert!(receiver.with_mailbox(|mailbox| mailbox.principals().is_empty()));
    assert_eq!(receiver.session_policy(), Accept::Hold);
    let retired = receiver.take_retired();
    assert_eq!(retired.len(), 1);
    assert_eq!(
        retired[0].receipt,
        DeliveryReceipt::Refused(RefusalReason::StaleIncarnation)
    );
    assert_eq!(retired[0].destination_incarnation, old);
}

#[tokio::test]
async fn a_failed_clearing_still_leaves_a_fresh_incarnation_and_nothing_held_from_before() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("not-a-directory");
    std::fs::write(&file, b"x").unwrap();
    let storage = Arc::new(crate::adapters::filesystem::FileSystemStorage::new(file));
    assert!(
        storage
            .save_conversation(&crate::domain::models::Conversation::default())
            .await
            .is_err(),
        "this storage cannot clear"
    );
    let (server, _) = replacing_server(dir.path(), storage);
    let receiver = composed(&server, ConversationPolicy::disabled());
    let told = told_of(&server);
    let old = receiver.incarnation();
    let stale = local_arrival(&receiver, "before");
    assert!(matches!(
        receiver.admit_local(stale.clone()),
        Admission::Decided(IngestOutcome::Accepted { .. })
    ));
    receiver.allow_target(LocalPrincipal::parse(SENDER).unwrap(), old);

    server
        .drive_user_turn_from("/clear".to_owned(), None, None)
        .await;

    assert_ne!(
        receiver.incarnation(),
        old,
        "the old incarnation stays dead"
    );
    assert_eq!(*told.lock(), [receiver.incarnation()]);
    assert!(receiver.with_mailbox(|mailbox| mailbox.principals().is_empty()));
    assert!(!receiver.target_allowed(&LocalPrincipal::parse(SENDER).unwrap(), old));
    assert_eq!(
        receiver.admit_local(stale),
        Admission::Decided(IngestOutcome::Refused(RefusalReason::StaleIncarnation))
    );
    assert!(matches!(
        receiver.admit_local(local_arrival(&receiver, "after")),
        Admission::Decided(IngestOutcome::Accepted { .. })
    ));
}

#[tokio::test]
async fn a_paired_senders_next_frame_after_clear_meets_the_stale_incarnation_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _) = replacing_server(dir.path(), Arc::new(NoOpStorage));
    let peer = PeerId::from_public_key(&[4; 32]).unwrap();
    let policy: toml::Value = toml::from_str(&format!(
        "[conversation]\nenabled = true\n[conversation.peers.{}]\naccept = \"hold\"\n",
        peer.as_str()
    ))
    .unwrap();
    let receiver = composed(
        &server,
        ConversationPolicy::from_tools_config(Some(&policy)).unwrap(),
    );
    let old = receiver.incarnation();
    let frame = |id: &str, destination: SessionIncarnation| VerifiedArrival {
        peer: peer.clone(),
        alias: "srv".into(),
        pair_generation: 1,
        intent: DeliveryIntent::Text,
        thread: ThreadId::parse("t").unwrap(),
        message: MessageId::parse(id).unwrap(),
        mode: DeliveryMode::Steer,
        source_incarnation: SessionIncarnation::from_bytes([2; 16]),
        destination_incarnation: destination,
        grant: GrantId::parse("g1").unwrap(),
        body: "from the paired peer".into(),
        valid_for_ms: 600_000,
        arrived: std::time::Instant::now(),
    };
    assert!(matches!(
        receiver.admit(&Allow, frame("first", old)).await,
        Admission::Decided(IngestOutcome::Accepted { .. })
    ));

    server
        .drive_user_turn_from("/clear".to_owned(), None, None)
        .await;

    assert_eq!(
        receiver.admit(&Allow, frame("second", old)).await,
        Admission::Decided(IngestOutcome::Refused(RefusalReason::StaleIncarnation)),
        "the sender signed for the incarnation that ended"
    );
    assert!(matches!(
        receiver
            .admit(&Allow, frame("second", receiver.incarnation()))
            .await,
        Admission::Decided(IngestOutcome::Accepted { .. })
    ));
    let retired = receiver.take_retired();
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].grant, Some(GrantId::parse("g1").unwrap()));
    assert_eq!(retired[0].destination_incarnation, old);
}

#[tokio::test]
async fn a_daemon_without_a_receiver_clears_as_before_and_binds_no_listener() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _) = replacing_server(dir.path(), Arc::new(NoOpStorage));
    assert!(!server.bind_session_replaced(Arc::new(|_| {})));
    server
        .drive_user_turn_from("/clear".to_owned(), None, None)
        .await;
}

/// Story 27.1 slice 2: two (and three) complete daemons of one account, each with its own
/// scope, receiver, sender record and receipt publisher, exchanging messages over real
/// sockets through the production listener, link and publisher. Held by default and
/// released by the writer's own held-message act; the receipts come back to the sender that
/// sent each message; `/clear` at a receiver tells its senders and publishes a new selector.
#[cfg(target_os = "linux")]
pub(super) mod two_daemons {
    use super::*;
    use crate::adapters::conversation::attempts::Observed;
    use crate::adapters::conversation::scope::SessionScope;
    use crate::adapters::daemon::local_sessions::{LocalSessions, Plan};
    use crate::adapters::local_sessions::link::{LocalLink, LocalSend, LocalSubmitted};
    use crate::adapters::local_sessions::{SessionsBinding, lister};
    use crate::domain::models::conversation_delivery::{AskAddressee, LocalAuthor};
    use crate::domain::models::profile::ProfileSelection;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    const BOUND: Duration = Duration::from_secs(60);

    /// A daemon with no runtime and a sandbox that confines nothing (the test directories
    /// live under `/tmp`).
    fn quiet_server(dir: &std::path::Path) -> Arc<AttachServer> {
        let core = Arc::new(crate::adapters::daemon::runtime::DaemonCore::new(
            dir.to_path_buf(),
            Arc::new(ArcSwap::from_pointee(AppConfig {
                sandbox: crate::domain::models::SandboxConfig {
                    adapter: "noop".to_owned(),
                    ..Default::default()
                },
                ..AppConfig::default()
            })),
            Arc::new(NoOpMemory),
            Arc::new(NoOpStorage),
            Arc::new(NoOpSecurity),
            Arc::new(NoOpPersona),
            Arc::new(crate::adapters::rap::PeerTopicStore::new()),
            Box::new(|| {
                Err(AdapterCompositionError::UnknownAdapter {
                    port: PortDimension::Tools,
                    name: "no runtime in a two-daemon test".into(),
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

    pub(in super::super) struct Daemon {
        _workspace: tempfile::TempDir,
        _root: tempfile::TempDir,
        pub(in super::super) server: Arc<AttachServer>,
        pub(in super::super) sessions: LocalSessions,
        pub(in super::super) link: Arc<LocalLink>,
        pub(in super::super) receiver: Arc<ConversationReceiver>,
        pub(in super::super) binding: SessionsBinding,
        pub(in super::super) writer: Attached,
        record_dir: std::path::PathBuf,
        scope: LocalPrincipal,
    }

    impl Daemon {
        pub(in super::super) async fn start(registry: &std::path::Path) -> Self {
            let workspace = tempfile::tempdir().unwrap();
            let root = tempfile::tempdir().unwrap();
            let server = quiet_server(workspace.path());
            let plan = Plan::new(registry.to_path_buf());
            let binding = plan.binding();
            let bound = plan
                .bind(
                    &server,
                    &ProfileSelection::default(),
                    workspace.path(),
                    Some(root.path().to_path_buf()),
                )
                .expect("the scope opens and the receiver composes");
            let opened = SessionScope::open(root.path(), workspace.path()).unwrap();
            let record_dir = opened.record_dir(root.path()).unwrap();
            let scope = opened.principal();
            // The daemon's own way to the shared tracker.
            let tracker = bound
                .attempts(&server)
                .expect("the sender record opens")
                .expect("a session has a receiver");
            let (sessions, link) = bound
                .start(Arc::clone(&server), Some(tracker))
                .expect("the daemon publishes");
            let (receiver, _) = server.conversation_receiver().expect("composed");
            let writer = attach(&server, 1).await;
            server.last_writer_conn_id.store(1, Ordering::SeqCst);
            Self {
                _workspace: workspace,
                _root: root,
                server,
                sessions,
                link: link.expect("a link"),
                receiver,
                binding,
                writer,
                record_dir,
                scope,
            }
        }

        /// The tool set this daemon's agent has: its own tools (none here) behind the
        /// session wrapper the daemon composes.
        fn tools(&self) -> Arc<dyn crate::domain::ports::ToolSetPort> {
            crate::adapters::local_sessions::tool::SessionTools::wrap(
                Arc::new(crate::adapters::noop::NoOpToolSet),
                self.binding.clone(),
            )
        }

        /// This daemon's writer selects `other` as a send target for its agent.
        fn allow_send_to(&self, other: &Daemon) {
            self.receiver
                .allow_target(other.scope.clone(), other.receiver.incarnation());
        }

        /// The attempts of the sender record on disk, oldest first.
        fn recorded(&self) -> Vec<crate::domain::models::conversation_delivery::AttemptRecord> {
            let path = self.record_dir.join("conversation-attempts.json");
            match std::fs::read_to_string(path) {
                Ok(text) => serde_json::from_str(&text).expect("the record is well formed"),
                Err(_) => Vec::new(),
            }
        }

        /// The model's own `send_session_message` call at this daemon's tool set.
        async fn model_sends(&self, to: &Daemon, text: &str) -> crate::domain::models::ToolResult {
            self.tools()
                .execute_with_id(
                    crate::domain::models::SEND_SESSION_MESSAGE_TOOL_NAME,
                    "call-1",
                    serde_json::json!({ "session": to.selector(), "text": text }),
                    CancellationToken::new(),
                    None,
                )
                .await
                .expect("the tool answers")
        }

        /// What the record says about the newest attempt, as something to observe.
        fn newest_attempt(&self) -> LocalSubmitted {
            let record = self.recorded().pop().expect("an attempt was recorded");
            LocalSubmitted {
                attempt: record.id,
                thread: record.thread,
                message: record.message,
            }
        }

        /// No wake turn starts here: an operator turn is "active". What is released stays
        /// queued, and the test reads the receipts of the release itself.
        pub(in super::super) fn no_wakes(&self) {
            self.server
                .operator_turn_active
                .store(true, Ordering::Release);
        }

        pub(in super::super) fn selector(&self) -> String {
            hex::encode(self.receiver.incarnation().as_bytes())
        }

        pub(in super::super) async fn send(
            &self,
            to: &Daemon,
            intent: DeliveryIntent,
            body: &str,
        ) -> LocalSubmitted {
            self.link
                .submit(LocalSend {
                    target: to.selector(),
                    author: LocalAuthor::Writer,
                    thread: None,
                    intent,
                    mode: DeliveryMode::Queue,
                    body: body.to_owned(),
                })
                .await
                .expect("sent")
        }

        /// This daemon's writer lists what is held and releases (or discards) the item
        /// `message` through the real held-message act.
        pub(in super::super) async fn decide(&mut self, message: &str, release: bool) {
            let held = items(ask(&self.server, &mut self.writer, HeldPeerAction::List).await);
            let item = held
                .iter()
                .find(|item| item.message == message)
                .unwrap_or_else(|| panic!("{message} is held: {held:?}"));
            let outcome = ask(&self.server, &mut self.writer, decide(item, release)).await;
            assert!(
                matches!(
                    outcome,
                    HeldPeerOutcome::Released | HeldPeerOutcome::Discarded
                ),
                "{outcome:?}"
            );
        }

        pub(in super::super) async fn events(
            &self,
            sent: &LocalSubmitted,
            count: usize,
        ) -> Vec<Observed> {
            let mut seen = Vec::new();
            let mut after = 0;
            tokio::time::timeout(BOUND, async {
                while seen.len() < count {
                    let observation = self
                        .link
                        .observe(&sent.attempt, after, Duration::from_secs(5))
                        .await
                        .expect("tracked");
                    after = observation.next;
                    seen.extend(observation.events);
                }
            })
            .await
            .expect("the receipts arrive");
            seen
        }
    }

    pub(in super::super) fn receipts(seen: &[Observed]) -> Vec<DeliveryReceipt> {
        seen.iter().map(|event| event.receipt.clone()).collect()
    }

    pub(in super::super) fn registry() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("rustain").join("sessions");
        (tmp, base)
    }

    /// Held by default, then released by the receiving writer: the sender hears `held` at
    /// once and `queued` when the release happens. A reply under the same hold is held at
    /// the asker, is released by the asker's writer, and then settles the asker's own
    /// record as answered (RR-275-5) while the replier hears `queued`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_held_ask_and_its_reply_are_released_by_each_writer_and_the_receipts_come_back() {
        tokio::time::timeout(BOUND, async {
            let (_tmp, base) = registry();
            let mut a = Daemon::start(&base).await;
            let mut b = Daemon::start(&base).await;
            a.no_wakes();
            b.no_wakes();

            let ask = a
                .send(&b, DeliveryIntent::Ask(AskAddressee::Agent), "what is 6*7?")
                .await;
            assert!(matches!(
                receipts(&a.events(&ask, 1).await).as_slice(),
                [DeliveryReceipt::Held(_)]
            ));
            b.decide(ask.message.as_str(), true).await;
            let seen = a.events(&ask, 2).await;
            assert_eq!(receipts(&seen)[1], DeliveryReceipt::Queued);

            // B's reply: A holds an expected reply too, with its ask reserved.
            let wanted = b.link.open_asks_from(&a.selector());
            assert_eq!(wanted.len(), 1, "{wanted:?}");
            let reply = b
                .send(&a, DeliveryIntent::Reply(wanted[0].0.clone()), "42")
                .await;
            assert!(matches!(
                receipts(&b.events(&reply, 1).await).as_slice(),
                [DeliveryReceipt::Held(_)]
            ));
            a.decide(reply.message.as_str(), true).await;

            // The replier hears queued, from A's publisher, at B's selector; the asker's
            // record of its ask says answered by that reply.
            assert_eq!(
                receipts(&b.events(&reply, 2).await)[1],
                DeliveryReceipt::Queued
            );
            let answered = a.events(&ask, 3).await;
            assert_eq!(
                receipts(&answered)[2],
                DeliveryReceipt::Answered(reply.message.clone())
            );
            drop((a.sessions, b.sessions));
        })
        .await
        .expect("bounded");
    }

    /// A refusal by the writer reaches exactly the sender of that message, and nobody
    /// else: of two senders with the same message text, only one is told.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_discarded_message_is_refused_to_its_own_sender_only() {
        tokio::time::timeout(BOUND, async {
            let (_tmp, base) = registry();
            let a = Daemon::start(&base).await;
            let c = Daemon::start(&base).await;
            let mut b = Daemon::start(&base).await;
            b.no_wakes();

            let from_a = a.send(&b, DeliveryIntent::Text, "same words").await;
            let from_c = c.send(&b, DeliveryIntent::Text, "same words").await;
            assert!(matches!(
                receipts(&a.events(&from_a, 1).await).as_slice(),
                [DeliveryReceipt::Held(_)]
            ));
            assert!(matches!(
                receipts(&c.events(&from_c, 1).await).as_slice(),
                [DeliveryReceipt::Held(_)]
            ));
            b.decide(from_a.message.as_str(), false).await;
            assert_eq!(
                receipts(&a.events(&from_a, 2).await)[1],
                DeliveryReceipt::Refused(RefusalReason::WriterDiscarded)
            );
            // C's message, with the very same body, is still held and C was told nothing.
            let observation = c
                .link
                .observe(&from_c.attempt, 1, Duration::from_millis(1))
                .await
                .expect("tracked");
            assert!(observation.events.is_empty(), "{observation:?}");
            drop((a.sessions, b.sessions, c.sessions));
        })
        .await
        .expect("bounded");
    }

    /// The model's tool at the actual tool set of two daemons that are on: it is offered, a
    /// message travels in both directions through the receiving writer's hold and release,
    /// and each sender hears `held` and then `queued`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_model_tool_sends_between_two_real_daemons_in_both_directions_with_receipts() {
        use crate::domain::models::SEND_SESSION_MESSAGE_TOOL_NAME;
        tokio::time::timeout(BOUND, async {
            let (_tmp, base) = registry();
            let mut a = Daemon::start(&base).await;
            let mut b = Daemon::start(&base).await;
            a.no_wakes();
            b.no_wakes();
            for daemon in [&a, &b] {
                let offered = daemon.tools().available_tools();
                assert!(
                    offered
                        .iter()
                        .any(|tool| tool.name == SEND_SESSION_MESSAGE_TOOL_NAME),
                    "a daemon with local sessions on offers the tool"
                );
            }
            a.allow_send_to(&b);
            b.allow_send_to(&a);

            model_message_travels(&a, &mut b, "ping from a").await;
            model_message_travels(&b, &mut a, "pong from b").await;
            drop((a.sessions, b.sessions));
        })
        .await
        .expect("bounded");
    }

    /// `from`'s model sends `text` to `to`: it is held for `to`'s writer, who releases it,
    /// and `from` hears both.
    async fn model_message_travels(from: &Daemon, to: &mut Daemon, text: &str) {
        let handed = from.model_sends(to, text).await;
        assert!(!handed.is_error, "{}", handed.content);
        assert!(handed.content.contains("Handed over"), "{}", handed.content);
        let sent = from.newest_attempt();
        assert!(matches!(
            receipts(&from.events(&sent, 1).await).as_slice(),
            [DeliveryReceipt::Held(_)]
        ));
        to.decide(sent.message.as_str(), true).await;
        assert_eq!(
            receipts(&from.events(&sent, 2).await)[1],
            DeliveryReceipt::Queued
        );
    }

    /// A target the writer has not allowed is refused by the tool before anything is
    /// recorded or written: the recipient holds nothing and hears nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_tool_refuses_a_target_the_writer_has_not_allowed_and_writes_nothing() {
        tokio::time::timeout(BOUND, async {
            let (_tmp, base) = registry();
            let a = Daemon::start(&base).await;
            let mut b = Daemon::start(&base).await;
            b.no_wakes();

            let refused = a.model_sends(&b, "may I?").await;
            assert!(refused.is_error);
            assert!(
                refused.content.contains("Nothing was sent")
                    && refused.content.contains("operator has not allowed"),
                "{}",
                refused.content
            );
            assert!(a.recorded().is_empty(), "no attempt was recorded");
            let held = items(ask(&b.server, &mut b.writer, HeldPeerAction::List).await);
            assert!(held.is_empty(), "{held:?}");

            // The same target, allowed for another incarnation only, is no more allowed.
            a.receiver
                .allow_target(b.scope.clone(), SessionIncarnation::from_bytes([9; 16]));
            assert!(a.model_sends(&b, "still no").await.is_error);
            assert!(a.recorded().is_empty());
            drop((a.sessions, b.sessions));
        })
        .await
        .expect("bounded");
    }

    /// Where no sender was bound (a daemon that started no mesh) the tool is not offered
    /// and a forced call is an unknown tool, so nothing can reach a session by it.
    #[tokio::test]
    async fn a_session_that_bound_no_sender_neither_offers_nor_runs_the_tool() {
        use crate::domain::models::{LIST_SESSIONS_TOOL_NAME, SEND_SESSION_MESSAGE_TOOL_NAME};
        let (_tmp, base) = registry();
        let plan = Plan::new(base);
        let tools = crate::adapters::local_sessions::tool::SessionTools::wrap(
            Arc::new(crate::adapters::noop::NoOpToolSet),
            plan.binding(),
        );
        let names: Vec<String> = tools
            .available_tools()
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert!(names.iter().any(|name| name == LIST_SESSIONS_TOOL_NAME));
        assert!(
            !names
                .iter()
                .any(|name| name == SEND_SESSION_MESSAGE_TOOL_NAME)
        );
        let forced = tools
            .execute(
                SEND_SESSION_MESSAGE_TOOL_NAME,
                serde_json::json!({ "session": "0".repeat(32), "text": "hi" }),
                CancellationToken::new(),
            )
            .await;
        assert!(forced.is_err(), "{forced:?}");
    }

    /// `/clear` at the receiver: its senders are told `refused` with the old incarnation,
    /// its listed selector changes and `list_sessions` marks the new row as its own, the
    /// old selector reaches nobody and the new one is reachable again from hold.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn clearing_the_receiver_tells_its_senders_and_republishes_under_a_new_selector() {
        tokio::time::timeout(BOUND, async {
            let (_tmp, base) = registry();
            let a = Daemon::start(&base).await;
            let b = Daemon::start(&base).await;
            let old = b.selector();
            assert_eq!(b.binding.selector.get(), Some(old.clone()));

            let held = a.send(&b, DeliveryIntent::Text, "before the clear").await;
            assert!(matches!(
                receipts(&a.events(&held, 1).await).as_slice(),
                [DeliveryReceipt::Held(_)]
            ));

            // The real /clear of the daemon, which replaces the session.
            b.server
                .drive_user_turn_from("/clear".to_owned(), None, None)
                .await;
            b.sessions.retirements_settled().await;

            let new = b.selector();
            assert_ne!(new, old, "a replacement is a new selector");
            assert_eq!(b.binding.selector.get(), Some(new.clone()));
            assert_eq!(
                receipts(&a.events(&held, 2).await)[1],
                DeliveryReceipt::Refused(RefusalReason::StaleIncarnation),
                "told, with the incarnation that ended"
            );

            // Listed once, under the new selector, which is the row marked as b's own.
            let listing = lister::list(
                &base,
                b.binding.selector.get().as_deref(),
                &CancellationToken::new(),
            )
            .await
            .expect("lists");
            let selectors: Vec<_> = listing
                .rows
                .iter()
                .map(|row| row.selector.clone())
                .collect();
            assert!(selectors.contains(&new), "{selectors:?}");
            assert!(!selectors.contains(&old), "{selectors:?}");
            assert_eq!(
                listing
                    .rows
                    .iter()
                    .filter(|row| row.is_self)
                    .map(|row| row.selector.clone())
                    .collect::<Vec<_>>(),
                vec![new.clone()]
            );

            // The old selector reaches nobody; the new one is held until the writer says.
            let to_old = a
                .link
                .submit(LocalSend {
                    target: old,
                    author: LocalAuthor::Writer,
                    thread: None,
                    intent: DeliveryIntent::Text,
                    mode: DeliveryMode::Queue,
                    body: "to nobody".to_owned(),
                })
                .await;
            assert_eq!(
                to_old,
                Err(
                    crate::domain::ports::conversation_delivery::SubmitError::NotSent(
                        crate::domain::models::conversation_delivery::NotSentReason::Preflight
                    )
                )
            );
            let to_new = a.send(&b, DeliveryIntent::Text, "after the clear").await;
            assert!(matches!(
                receipts(&a.events(&to_new, 1).await).as_slice(),
                [DeliveryReceipt::Held(_)]
            ));
            drop((a.sessions, b.sessions));
        })
        .await
        .expect("bounded");
    }
}

/// The scheduler waits for the cancelled generation itself. Another turn already queued on the
/// turn lock (here: held by the test) is irrelevant to whether the cleanup was clean, and its
/// running whole first must not make the bound pass.
#[tokio::test]
async fn the_cleanup_proof_waits_for_the_cancelled_generation_not_for_the_turn_lock() {
    use super::rap_inbound::DaemonSessionTurns;
    let dir = tempfile::tempdir().unwrap();
    let server = bare_server(dir.path());
    let turns = DaemonSessionTurns::new(Arc::downgrade(&server));
    // Another turn took the lock the moment the cancelled one released it.
    let other_turn = server.turn_serial.lock().await;

    let waiting = {
        let turns = DaemonSessionTurns::new(Arc::downgrade(&server));
        tokio::spawn(async move { turns.turn_ended(5).await })
    };
    tokio::task::yield_now().await;
    assert!(!waiting.is_finished(), "generation 5 has not ended yet");
    server.note_generation_ended(5);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("it does not wait for the turn lock")
            .unwrap(),
        "a clean end of the generation is proof"
    );
    drop(other_turn);

    // An unproved cleanup of that very generation is still read, and only that one.
    server.note_unproved_cleanup(7);
    server.note_generation_ended(7);
    assert!(!turns.turn_ended(7).await);
    server.note_generation_ended(8);
    assert!(turns.turn_ended(8).await);
}
