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
use crate::adapters::conversation::policy::ConversationPolicy;
use crate::adapters::conversation::receiver::{
    ConversationReceiver, VerifiedArrival, monotonic_ms,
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
    ItemKey, LocalPrincipal, MessageId, PrincipalKey, ReadHandle, ReadScope, SessionIncarnation,
    ThreadId, UnservedKind, WatchResult,
};
use crate::domain::models::taint::ProvenanceTag;
use crate::domain::models::{AppConfig, PortDimension, TurnOrigin, TurnRoute};
use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
use crate::domain::services::conversation_mailbox::{Boundary, Startup};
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

struct Attached {
    id: u64,
    rx: mpsc::Receiver<DaemonFrame>,
}

async fn attach(server: &AttachServer, id: u64) -> Attached {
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

async fn ask(server: &AttachServer, who: &mut Attached, action: HeldPeerAction) -> HeldPeerOutcome {
    server
        .handle_client_frame_tiered(
            ClientFrame::HeldPeerMessages { action },
            AttachMode::ReadWrite,
            ConnectionTier::TrustedLocal,
            who.id,
        )
        .await;
    match who.rx.try_recv().expect("an answer to its own connection") {
        DaemonFrame::HeldPeerMessages { outcome } => outcome,
        other => panic!("a held-messages answer expected, got {other:?}"),
    }
}

fn items(outcome: HeldPeerOutcome) -> Vec<crate::adapters::daemon::protocol::HeldPeerItem> {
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

fn decide(item: &crate::adapters::daemon::protocol::HeldPeerItem, release: bool) -> HeldPeerAction {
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
        answered_hook(Arc::new(std::sync::OnceLock::new())),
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
        answered_hook(Arc::new(std::sync::OnceLock::new())),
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
    let racers: Vec<_> = (0..16)
        .map(|_| {
            let server = Arc::clone(&server);
            let composed = Arc::clone(&composed);
            std::thread::spawn(move || {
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
    let hook = answered_hook(Arc::clone(&answers));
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
        answered_hook(Arc::new(std::sync::OnceLock::new())),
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
        answered_hook(Arc::new(std::sync::OnceLock::new())),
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
