//! Story 26.3, slice 4: the receiving session's scheduler and the model-facing tool.
//!
//! The scheduler runs against LOCAL CONTROLS only: the real mailbox, receiver and
//! request hook, with a scripted session standing in for the daemon's turns. No
//! remote registration or dispatch exists here: nothing composes a conversation by
//! default, the tool is absent from the registry's catalogue until a sender is
//! bound, and no flag binds one. Every await is bounded.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rustain::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
use rustain::adapters::conversation::policy::ConversationPolicy;
use rustain::adapters::conversation::receiver::{
    Admission, ConversationReceiver, SenderConsent, VerifiedArrival,
};
use rustain::adapters::conversation::scheduler::{
    ConversationScheduler, ConversationTurnPort, Ran, RunningTurn,
};
use rustain::adapters::conversation_attempt_store::FileAttemptStore;
use rustain::adapters::daemon::server::{DaemonConversationHost, WorkspaceGrantAuthority};
use rustain::adapters::peer_authority::Pairings;
use rustain::adapters::rap::{
    AgentSigner, Answer, CONVERSATION_TOOL_NAME, ConversationHost, ConversationLink,
    ConversationTool, VerifiedPeerConsent, WIRE_VERSION, WorkspacePeerDirectory,
};
use rustain::domain::models::conversation_delivery::{
    AskAddressee, DecisionOutcome, DeliveryIntent, DeliveryMode, DeliveryReceipt, HeldDecision,
    HeldReason, ItemKey, LocalPrincipal, MessageId, PrincipalKey, QuotaScope, RefusalReason,
    SessionIncarnation, ThreadId, WriterLease,
};
use rustain::domain::models::{
    AgentEnvelope, FrameVerdict, PathObservation, PeerId, ToolInvocation,
};
use rustain::domain::ports::{
    PeerAddress, PeerTransport, PeerTransportError, ToolSetPort,
    conversation_delivery::AttemptStore,
};
use rustain::domain::services::conversation_mailbox::{Boundary, IngestOutcome, Startup};
use rustain::domain::services::pairing::{Hex, Proof};
use rustain::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook;
use tokio::sync::{Mutex, Notify, mpsc};
use tokio_util::sync::CancellationToken;

const BOUND: Duration = Duration::from_secs(20);

fn pid(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).expect("peer id")
}

fn key(n: u8, id: &str) -> ItemKey {
    ItemKey {
        principal: PrincipalKey::Peer(pid(n)),
        message: MessageId::parse(id).unwrap(),
    }
}

fn policy(entries: &[(u8, &str, bool)], extra: &str) -> ConversationPolicy {
    let mut text = format!("[tools.config.conversation]\nenabled = true\n{extra}\n");
    for (n, accept, interrupt) in entries {
        text.push_str(&format!(
            "[tools.config.conversation.peers.{}]\naccept = \"{accept}\"\ncan_interrupt = {interrupt}\n",
            pid(*n).as_str()
        ));
    }
    let value: toml::Value = toml::from_str(&text).unwrap();
    ConversationPolicy::from_tools_config(value.get("tools").and_then(|t| t.get("config")))
        .expect("policy")
}

struct Accept;

#[async_trait]
impl SenderConsent for Accept {
    async fn conversation_consent(
        &self,
        _: &PeerId,
        _: &str,
    ) -> Result<VerifiedPeerConsent, String> {
        Ok(VerifiedPeerConsent::Accept)
    }
}

struct Clock(Arc<AtomicU64>);

impl Clock {
    fn new() -> (Self, Arc<dyn Fn() -> u64 + Send + Sync>) {
        let now = Arc::new(AtomicU64::new(1_000));
        let reader = Arc::clone(&now);
        (Self(now), Arc::new(move || reader.load(Ordering::SeqCst)))
    }

    fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

fn receiver(policy: ConversationPolicy) -> (Arc<ConversationReceiver>, Clock) {
    receiver_with(policy, crate::common::conversation_grants::Grants::new())
}

fn receiver_with(
    policy: ConversationPolicy,
    authority: Arc<dyn rustain::domain::ports::conversation_delivery::GrantAuthority>,
) -> (Arc<ConversationReceiver>, Clock) {
    let (clock, now) = Clock::new();
    let receiver = Arc::new(ConversationReceiver::new(
        LocalPrincipal::parse("srv").unwrap(),
        SessionIncarnation::from_bytes([1; 16]),
        policy,
        Startup::ProvenFresh,
        now,
        authority,
    ));
    receiver.with_mailbox(|mailbox| mailbox.set_writer_epoch(Some(1)));
    (receiver, clock)
}

fn arrival(n: u8, id: &str, mode: DeliveryMode, body: &str) -> VerifiedArrival {
    VerifiedArrival {
        peer: pid(n),
        alias: format!("peer{n}"),
        pair_generation: 1,
        intent: DeliveryIntent::Text,
        thread: ThreadId::parse("main").unwrap(),
        message: MessageId::parse(id).unwrap(),
        mode,
        source_incarnation: SessionIncarnation::from_bytes([10 + n; 16]),
        destination_incarnation: SessionIncarnation::from_bytes([1; 16]),
        grant: crate::common::conversation_grants::grant("g1"),
        body: body.into(),
        valid_for_ms: 600_000,
        arrived: std::time::Instant::now(),
    }
}

async fn admit(rx: &ConversationReceiver, a: VerifiedArrival) -> Admission {
    tokio::time::timeout(BOUND, rx.admit(&Accept, a))
        .await
        .expect("admit is bounded")
}

fn receipt(rx: &ConversationReceiver, k: &ItemKey) -> Option<DeliveryReceipt> {
    rx.with_mailbox(|mailbox| mailbox.receipt_of(k))
}

// ---- local controls: a scripted session ---------------------------------------------------

/// A session whose turns the test drives: it says whether it is idle, holds the
/// running turn's token, and logs, in order, what the scheduler did to it.
struct Session {
    idle: AtomicBool,
    token: Mutex<Option<CancellationToken>>,
    ended: Notify,
    log: parking_lot::Mutex<Vec<&'static str>>,
    starts: AtomicUsize,
    start_ok: AtomicBool,
    /// Whether the cancelled turn ever finishes cleaning up.
    cleans_up: AtomicBool,
    /// The cancelled turn reports that its hook tree could not be proved stopped.
    unproved: AtomicBool,
    /// While set, the cancelled turn's end is not yet reported to the scheduler.
    hold_end: AtomicBool,
    generation: AtomicU64,
}

impl Session {
    fn idle() -> Arc<Self> {
        Arc::new(Self {
            idle: AtomicBool::new(true),
            token: Mutex::new(None),
            ended: Notify::new(),
            log: parking_lot::Mutex::new(Vec::new()),
            starts: AtomicUsize::new(0),
            start_ok: AtomicBool::new(true),
            cleans_up: AtomicBool::new(true),
            unproved: AtomicBool::new(false),
            hold_end: AtomicBool::new(false),
            generation: AtomicU64::new(1),
        })
    }

    /// A turn is running; when its token fires it cleans up (after a yield) and ends.
    async fn running(self: &Arc<Self>) -> CancellationToken {
        let token = CancellationToken::new();
        *self.token.lock().await = Some(token.clone());
        self.idle.store(false, Ordering::SeqCst);
        let session = Arc::clone(self);
        let watched = token.clone();
        tokio::spawn(async move {
            watched.cancelled().await;
            session.log.lock().push("cancelled");
            if session.cleans_up.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
                session.log.lock().push("cleaned");
                session.finish().await;
            }
        });
        token
    }

    async fn finish(&self) {
        *self.token.lock().await = None;
        self.idle.store(true, Ordering::SeqCst);
        self.ended.notify_waiters();
    }

    fn log(&self) -> Vec<&'static str> {
        self.log.lock().clone()
    }
}

#[async_trait]
impl ConversationTurnPort for Session {
    fn idle(&self) -> bool {
        self.idle.load(Ordering::SeqCst)
    }

    async fn running_turn(&self) -> Option<RunningTurn> {
        self.token.lock().await.clone().map(|token| RunningTurn {
            generation: self.generation.load(Ordering::SeqCst),
            token: Some(token),
        })
    }

    async fn turn_ended(&self, _generation: u64) -> bool {
        loop {
            let ended = self.ended.notified();
            tokio::pin!(ended);
            ended.as_mut().enable();
            if self.idle.load(Ordering::SeqCst) && !self.hold_end.load(Ordering::SeqCst) {
                return !self.unproved.load(Ordering::SeqCst);
            }
            ended.await;
        }
    }

    async fn start_turn(&self) -> bool {
        self.log.lock().push("start");
        self.starts.fetch_add(1, Ordering::SeqCst);
        self.start_ok.load(Ordering::SeqCst)
    }
}

fn scheduler(rx: &Arc<ConversationReceiver>, session: &Arc<Session>) -> ConversationScheduler {
    ConversationScheduler::new(
        Arc::clone(rx),
        session.clone() as Arc<dyn ConversationTurnPort>,
    )
    .with_cleanup_bound(Duration::from_millis(300))
}

async fn run(s: &ConversationScheduler, boundary: Boundary) -> Ran {
    tokio::time::timeout(BOUND, s.run(boundary))
        .await
        .expect("a scheduling run is bounded")
}

// ---- Idle, TurnEnd, Queue, Hold ------------------------------------------------------------

#[tokio::test]
async fn idle_work_starts_a_turn_with_no_prompt_and_is_admitted_only_by_provider_evidence() {
    use rustain::adapters::provider::request_evidence::Witness;
    let (rx, _) = receiver(policy(&[(1, "allow", false)], ""));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    admit(
        &rx,
        arrival(1, "m1", DeliveryMode::Steer, "what is the fact?"),
    )
    .await;

    let ran = run(&sched, Boundary::Idle).await;
    assert!(ran.started && !ran.cancelled);
    assert_eq!(session.starts.load(Ordering::SeqCst), 1);
    assert!(
        ConversationRequestHook::staged(rx.as_ref()),
        "the wake is staged for the turn"
    );
    // The wake's text has not reached a model and nothing says it has.
    assert_eq!(receipt(&rx, &key(1, "m1")), Some(DeliveryReceipt::Queued));

    // The started turn's first request takes it; admission needs the adapter's evidence.
    let injection = rx
        .take(true)
        .expect("the staged block rides the first request");
    assert!(injection.block.contains("peer1 (peer, unverified)"));
    assert!(injection.block.contains("what is the fact?"));
    assert!(!ConversationRequestHook::staged(rx.as_ref()));
    rx.witness(injection.id, Witness::Written);
    assert_ne!(receipt(&rx, &key(1, "m1")), Some(DeliveryReceipt::Admitted));
    rx.settled(injection.id, Witness::Accepted);
    assert_eq!(receipt(&rx, &key(1, "m1")), Some(DeliveryReceipt::Admitted));
}

#[tokio::test]
async fn queue_waits_for_the_whole_turn_and_starts_at_its_end_never_inside_it() {
    let (rx, _) = receiver(policy(&[(1, "allow", false)], ""));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    let _running = session.running().await;
    admit(
        &rx,
        arrival(1, "q1", DeliveryMode::Queue, "after you finish"),
    )
    .await;

    // During the turn (an arrival, then a step result): nothing starts, nothing is taken.
    let during = run(&sched, Boundary::Idle).await;
    assert_eq!(during, Ran::default());
    assert!(
        rx.take(true).is_none(),
        "a queue item never joins a busy turn's request"
    );
    assert_eq!(receipt(&rx, &key(1, "q1")), Some(DeliveryReceipt::Queued));

    session.finish().await;
    let after = run(&sched, Boundary::TurnEnd).await;
    assert!(after.started);
    assert_eq!(session.starts.load(Ordering::SeqCst), 1);
    assert!(
        rx.take(true)
            .expect("staged")
            .block
            .contains("after you finish")
    );
}

#[tokio::test]
async fn hold_waits_for_the_writer_even_at_idle_then_starts_once_released() {
    let (rx, _) = receiver(policy(&[(1, "allow", false)], ""));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    admit(
        &rx,
        arrival(1, "h1", DeliveryMode::Hold, "wait for the operator"),
    )
    .await;
    assert!(matches!(
        receipt(&rx, &key(1, "h1")),
        Some(DeliveryReceipt::Held(HeldReason::ExplicitHold))
    ));
    assert_eq!(run(&sched, Boundary::Idle).await, Ran::default());
    assert_eq!(
        session.starts.load(Ordering::SeqCst),
        0,
        "idle never releases a hold"
    );

    let outcome = rx
        .decide_held(
            &key(1, "h1"),
            1,
            HeldDecision::Release,
            &WriterLease::authenticated(1),
        )
        .expect("the writer releases it");
    assert!(matches!(outcome, DecisionOutcome::Released { .. }));
    let ran = run(&sched, Boundary::Idle).await;
    assert!(ran.started, "{ran:?}");
    assert!(
        rx.take(true)
            .expect("staged")
            .block
            .contains("wait for the operator")
    );
}

#[tokio::test]
async fn a_steer_during_a_turn_rides_its_next_request_and_spends_exactly_one_reservation() {
    let (rx, _) = receiver(policy(&[(1, "allow", false)], "peer_wakes = 1"));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    let _running = session.running().await;
    admit(&rx, arrival(1, "s1", DeliveryMode::Steer, "look at this")).await;

    let ran = run(&sched, Boundary::Idle).await;
    assert!(
        !ran.started,
        "the running turn carries it; no second turn is opened"
    );
    assert!(ConversationRequestHook::staged(rx.as_ref()));
    let taken = rx
        .take(true)
        .expect("the next request of the turn takes it");
    assert!(taken.block.contains("look at this"));
    // The one allowed wake is spent: the next arrival is held, before anything starts.
    session.finish().await;
    admit(&rx, arrival(1, "s2", DeliveryMode::Steer, "and this")).await;
    let ran = run(&sched, Boundary::Idle).await;
    assert!(!ran.started);
    assert_eq!(ran.held, 1);
    assert!(matches!(
        receipt(&rx, &key(1, "s2")),
        Some(DeliveryReceipt::Held(HeldReason::WakeLimit { .. }))
    ));
    assert_eq!(session.starts.load(Ordering::SeqCst), 0);
}

// ---- interrupt: the exact step, only when separately permitted ----------------------------

#[tokio::test]
async fn an_authorized_interrupt_cancels_the_exact_step_and_waits_for_cleanup_before_the_replacement()
 {
    let (rx, _) = receiver(policy(&[(1, "allow", true)], ""));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    let token = session.running().await;
    rx.step_began();
    admit(
        &rx,
        arrival(1, "i1", DeliveryMode::Interrupt, "stop and look"),
    )
    .await;

    let ran = run(&sched, Boundary::Idle).await;
    assert!(ran.cancelled && ran.started, "{ran:?}");
    assert!(token.is_cancelled());
    assert_eq!(
        session.log(),
        ["cancelled", "cleaned", "start"],
        "the replacement opens only after the cancelled turn cleaned up"
    );
    assert!(
        rx.take(true)
            .expect("staged")
            .block
            .contains("stop and look")
    );
}

/// Without the receiver's own `can_interrupt` for that peer (unset, or set but the peer is
/// refused, or the peer is not listed) an interrupt is refused at ingest and nothing running
/// is touched: no cancel, no cleanup, no replacement.
#[tokio::test]
async fn a_profile_without_can_interrupt_refuses_an_interrupt_and_cancels_nothing() {
    for (entries, sender) in [
        (vec![(1, "allow", false)], 1),
        (vec![(1, "hold", false)], 1),
        (vec![(1, "refuse", true)], 1),
        (vec![(1, "allow", true)], 2),
    ] {
        let (rx, _) = receiver(policy(&entries, ""));
        let session = Session::idle();
        let sched = scheduler(&rx, &session);
        let token = session.running().await;
        rx.step_began();
        admit(&rx, arrival(sender, "i1", DeliveryMode::Interrupt, "stop")).await;
        let ran = run(&sched, Boundary::Idle).await;
        let case = format!("{entries:?} from {sender}: {ran:?}");
        assert!(!ran.cancelled && !ran.started, "{case}");
        assert!(!token.is_cancelled(), "{case}");
        assert!(session.log().is_empty(), "{case}");
        assert_eq!(session.starts.load(Ordering::SeqCst), 0, "{case}");
        assert!(rx.take(true).is_none(), "{case}");
        assert_ne!(
            receipt(&rx, &key(sender, "i1")),
            Some(DeliveryReceipt::Queued),
            "{case}"
        );
    }
}

#[tokio::test]
async fn an_interrupt_that_is_stale_or_unpermitted_cancels_nothing_and_the_successor_survives() {
    // Permitted peer, but its step ended and a successor began before the decision.
    let (rx, _) = receiver(policy(&[(1, "allow", true)], ""));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    let token = session.running().await;
    rx.step_began();
    admit(&rx, arrival(1, "i1", DeliveryMode::Interrupt, "stop")).await;
    rx.step_ended();
    rx.step_began();
    let ran = run(&sched, Boundary::Idle).await;
    assert_eq!(ran.refused, 1);
    assert!(!token.is_cancelled(), "the successor step was not touched");
    assert_eq!(
        receipt(&rx, &key(1, "i1")),
        Some(DeliveryReceipt::Refused(RefusalReason::StaleStep))
    );
    assert_eq!(session.starts.load(Ordering::SeqCst), 0);

    // A peer without the separate permission is refused at ingest; the running turn is untouched.
    let (rx, _) = receiver(policy(&[(2, "allow", false)], ""));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    let token = session.running().await;
    rx.step_began();
    admit(&rx, arrival(2, "i2", DeliveryMode::Interrupt, "stop")).await;
    run(&sched, Boundary::Idle).await;
    assert!(!token.is_cancelled());
    assert_eq!(
        receipt(&rx, &key(2, "i2")),
        Some(DeliveryReceipt::Refused(
            RefusalReason::InterruptNotPermitted
        ))
    );
}

#[tokio::test]
async fn both_wake_allowances_are_reserved_before_anything_is_cancelled_or_started() {
    // Peer allowance: one wake per window.
    let (rx, clock) = receiver(policy(&[(1, "allow", true)], "peer_wakes = 1"));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    admit(&rx, arrival(1, "a1", DeliveryMode::Steer, "one")).await;
    assert!(run(&sched, Boundary::Idle).await.started);
    let first = rx.take(true).expect("first wake");
    rx.settled(
        first.id,
        rustain::adapters::provider::request_evidence::Witness::Accepted,
    );
    let token = session.running().await;
    rx.step_began();
    admit(&rx, arrival(1, "a2", DeliveryMode::Interrupt, "two")).await;
    let ran = run(&sched, Boundary::Idle).await;
    assert!(!ran.cancelled && !ran.started);
    assert_eq!(ran.held, 1);
    assert!(!token.is_cancelled(), "no quota, no cancel");
    assert!(matches!(
        receipt(&rx, &key(1, "a2")),
        Some(DeliveryReceipt::Held(HeldReason::WakeLimit {
            scope: QuotaScope::Peer,
            ..
        }))
    ));
    // At the end of the window new arrivals are eligible again.
    clock.advance(61_000);
    session.finish().await;
    admit(&rx, arrival(1, "a3", DeliveryMode::Steer, "three")).await;
    assert!(run(&sched, Boundary::Idle).await.started);

    // Session allowance: two distinct peers, each with spare peer allowance, one slot.
    let (rx, _) = receiver(policy(
        &[(1, "allow", false), (2, "allow", false)],
        "session_wakes = 1",
    ));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    admit(&rx, arrival(1, "p1", DeliveryMode::Steer, "from one")).await;
    admit(&rx, arrival(2, "p2", DeliveryMode::Steer, "from two")).await;
    assert!(run(&sched, Boundary::Idle).await.started);
    let taken = rx.take(true).expect("the first peer's wake");
    rx.settled(
        taken.id,
        rustain::adapters::provider::request_evidence::Witness::Accepted,
    );
    let ran = run(&sched, Boundary::TurnEnd).await;
    assert_eq!((ran.started, ran.held), (false, 1), "{ran:?}");
    assert!(matches!(
        receipt(&rx, &key(2, "p2")),
        Some(DeliveryReceipt::Held(HeldReason::WakeLimit {
            scope: QuotaScope::Session,
            ..
        }))
    ));
    assert_eq!(
        session.starts.load(Ordering::SeqCst),
        1,
        "exactly one activation"
    );
}

#[tokio::test]
async fn cleanup_that_never_finishes_refuses_the_replacement_and_starts_nothing() {
    let (rx, _) = receiver(policy(&[(1, "allow", true)], ""));
    let session = Session::idle();
    session.cleans_up.store(false, Ordering::SeqCst);
    let sched = scheduler(&rx, &session);
    let token = session.running().await;
    rx.step_began();
    admit(&rx, arrival(1, "i1", DeliveryMode::Interrupt, "stop")).await;
    let ran = run(&sched, Boundary::Idle).await;
    assert!(
        ran.cancelled && ran.cleanup_failed && !ran.started,
        "{ran:?}"
    );
    assert!(token.is_cancelled());
    assert_eq!(session.starts.load(Ordering::SeqCst), 0);
    assert!(!ConversationRequestHook::staged(rx.as_ref()));
    assert_eq!(
        receipt(&rx, &key(1, "i1")),
        Some(DeliveryReceipt::Refused(RefusalReason::NotDispatched))
    );
}

#[tokio::test]
async fn a_turn_that_cannot_start_leaves_the_wake_refused_as_never_dispatched() {
    let (rx, _) = receiver(policy(&[(1, "allow", false)], ""));
    let session = Session::idle();
    session.start_ok.store(false, Ordering::SeqCst);
    let sched = scheduler(&rx, &session);
    admit(&rx, arrival(1, "m1", DeliveryMode::Steer, "hello")).await;
    let ran = run(&sched, Boundary::Idle).await;
    assert!(!ran.started);
    assert!(!ConversationRequestHook::staged(rx.as_ref()));
    assert_eq!(
        receipt(&rx, &key(1, "m1")),
        Some(DeliveryReceipt::Refused(RefusalReason::NotDispatched))
    );
}

// ---- revoke ---------------------------------------------------------------------------------

#[tokio::test]
async fn revoke_drops_pending_and_staged_work_so_no_model_call_can_follow() {
    let (rx, _) = receiver(policy(&[(1, "allow", false)], ""));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    admit(&rx, arrival(1, "m1", DeliveryMode::Steer, "staged")).await;
    admit(&rx, arrival(1, "m2", DeliveryMode::Queue, "pending")).await;
    session.idle.store(false, Ordering::SeqCst);
    let _ = run(&sched, Boundary::Idle).await;
    assert!(ConversationRequestHook::staged(rx.as_ref()));
    rx.revoke(&pid(1), 1);
    assert!(
        !ConversationRequestHook::staged(rx.as_ref()),
        "the staged wake is gone"
    );
    assert!(rx.take(true).is_none(), "no block reaches a request");
    for id in ["m1", "m2"] {
        assert_eq!(
            receipt(&rx, &key(1, id)),
            Some(DeliveryReceipt::Refused(RefusalReason::Revoked)),
            "{id}"
        );
    }
    session.idle.store(true, Ordering::SeqCst);
    assert_eq!(run(&sched, Boundary::TurnEnd).await, Ran::default());
    assert_eq!(session.starts.load(Ordering::SeqCst), 0);
}

// ---- the tool at the real registry ------------------------------------------------------------

/// Answers hello with an offer and content with `queued`; records every frame's op.
struct Scripted {
    ops: parking_lot::Mutex<Vec<String>>,
    contents: parking_lot::Mutex<Vec<serde_json::Value>>,
}

#[async_trait]
impl PeerTransport for Scripted {
    fn local_address(&self) -> Result<PeerAddress, PeerTransportError> {
        PeerAddress::from_bytes(vec![1])
    }
    async fn dial(&self, _: &PeerId) -> Result<(), PeerTransportError> {
        Ok(())
    }
    async fn send_to(
        &self,
        _: &PeerId,
        envelope: AgentEnvelope<serde_json::Value>,
    ) -> Result<FrameVerdict, PeerTransportError> {
        let op = envelope.body["op"].as_str().unwrap_or("?").to_owned();
        self.ops.lock().push(op.clone());
        let answer = match op.as_str() {
            "hello" => serde_json::to_string(&Answer::Offer {
                v: WIRE_VERSION,
                to: envelope.signer.peer_id.as_str().to_owned(),
                incarnation: SessionIncarnation::from_bytes([5; 16]),
                grant: crate::common::conversation_grants::grant("srv-grant"),
            }),
            _ => {
                self.contents.lock().push(envelope.body.clone());
                serde_json::to_string(&Answer::Verdict {
                    v: WIRE_VERSION,
                    receipt: DeliveryReceipt::Queued,
                })
            }
        }
        .unwrap();
        Ok(FrameVerdict::accepted(PathObservation::Direct).with_answer(answer))
    }
    fn inbound(
        &self,
    ) -> Result<mpsc::Receiver<rustain::domain::ports::InboundFrame>, PeerTransportError> {
        Err(PeerTransportError::InboundUnavailable)
    }
    async fn shutdown(&self) -> Result<(), PeerTransportError> {
        Ok(())
    }
}

/// A promoted pairing with `alias` for the peer holding `key`, made the way a ceremony makes it:
/// recorded, proving, then promoted on matching evidence.
fn pair(dir: &std::path::Path, ceremony: Hex<16>, alias: &str, key: [u8; 32]) {
    let journal = Pairings::for_workspace(dir);
    journal
        .begin_pending(ceremony, alias, Hex(key))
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

/// The conversation host answers "paired" from the typed union decision of the pairing
/// authority, never from the journal alone: a pairing whose alias the operator roster now pins
/// to another key is a conflict, unknown for both identities, and is no pairing here; so is
/// one that was revoked. Remote conversation stays refused for both.
#[tokio::test]
async fn the_conversation_host_asks_the_union_decision_and_refuses_a_conflicted_or_revoked_pairing()
{
    use base64::Engine as _;
    let rig = rig(false);
    let remote = PeerId::from_public_key(&[3_u8; 32]).unwrap();
    let ws = rig._dir.path().to_path_buf();
    assert!(
        rig.host.paired(&remote).await.is_some(),
        "control: a promoted pairing is a pairing"
    );
    let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        ed25519_dalek::SigningKey::from_bytes(&[9; 32])
            .verifying_key()
            .to_bytes(),
    );
    std::fs::write(
        ws.join(".rustain/p2p.json"),
        format!(r#"{{"agents":{{"srv":{{"pinnedKey":{{"alg":"EdDSA","x":"{x}"}}}}}}}}"#),
    )
    .unwrap();
    assert!(
        rig.host.paired(&remote).await.is_none(),
        "a pairing the roster contradicts was served as paired"
    );
    // Remove the contradiction by the operator's own revoke of the other key, then revoke
    // the pairing itself.
    std::fs::remove_file(ws.join(".rustain/p2p.json")).unwrap();
    assert!(
        rig.host.paired(&remote).await.is_some(),
        "the conflict healed"
    );
    Pairings::for_workspace(&ws).revoke("srv").unwrap();
    assert!(
        rig.host.paired(&remote).await.is_none(),
        "a revoked pairing was served as paired"
    );
}

struct Rig {
    _dir: tempfile::TempDir,
    _store: tempfile::TempDir,
    transport: Arc<Scripted>,
    receiver: Arc<ConversationReceiver>,
    host: Arc<DaemonConversationHost>,
    tool: Arc<ConversationTool>,
}

fn rig(agent_sends: bool) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let remote_key = [3_u8; 32];
    let remote = PeerId::from_public_key(&remote_key).unwrap();
    pair(dir.path(), Hex([1; 16]), "srv", remote_key);
    let text = format!(
        "[tools.config.conversation]\nenabled = true\n[tools.config.conversation.peers.{}]\n\
         accept = \"allow\"\nagent_sends = {agent_sends}\n",
        remote.as_str()
    );
    let value: toml::Value = toml::from_str(&text).unwrap();
    let policy =
        ConversationPolicy::from_tools_config(value.get("tools").and_then(|t| t.get("config")))
            .unwrap();
    let (rx, _) = receiver_with(
        policy,
        Arc::new(WorkspaceGrantAuthority::new(dir.path().to_path_buf())),
    );
    let host = Arc::new(DaemonConversationHost::new(
        Arc::clone(&rx),
        Arc::new(Accept),
    ));
    let transport = Arc::new(Scripted {
        ops: parking_lot::Mutex::new(Vec::new()),
        contents: parking_lot::Mutex::new(Vec::new()),
    });
    let link = ConversationLink::new(
        transport.clone(),
        AgentSigner::from_signing_key(ed25519_dalek::SigningKey::from_bytes(&[9; 32])),
        host.clone() as Arc<dyn ConversationHost>,
        Arc::new(FileAttemptStore::open(store.path()).unwrap()) as Arc<dyn AttemptStore>,
        || {
            i64::try_from(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis(),
            )
            .unwrap()
        },
    );
    let tool = Arc::new(ConversationTool::new(
        link,
        Arc::new(WorkspacePeerDirectory::new(dir.path())),
    ));
    Rig {
        _dir: dir,
        _store: store,
        transport,
        receiver: rx,
        host,
        tool,
    }
}

fn registry() -> CompositeToolsetAdapter {
    use rustain::adapters::noop::NoOpStorage;
    let workspace = tempfile::tempdir().unwrap().keep();
    let builtin: Arc<dyn ToolSetPort> =
        Arc::new(rustain::adapters::toolset_adapter::ToolSetAdapter::new(
            workspace,
            Arc::new(NoOpStorage),
            Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
                rustain::adapters::sandbox::NoOpSandbox,
            )
                as Arc<dyn rustain::domain::ports::SandboxManager>)),
            Arc::new(tokio::sync::RwLock::new(
                rustain::domain::models::SandboxPolicy::Permissive,
            )),
        ));
    CompositeToolsetAdapter::new(builtin, vec![], vec![], true, None, None, None)
}

async fn call(
    registry: &CompositeToolsetAdapter,
    input: serde_json::Value,
) -> Result<rustain::domain::models::ToolResult, rustain::domain::errors::ToolError> {
    let invocation = ToolInvocation {
        conversation_id: "conv",
        route: None,
        permission_resolution: None,
        agent_restriction: None,
        skill_restriction: None,
        parent_ctx_tokens: 0,
        parent_trace: None,
        parent_effort: rustain::domain::models::reasoning::Reasoning::ModelDefault,
        background: None,
        plan_file: None,
    };
    tokio::time::timeout(
        BOUND,
        registry.execute_invocation(
            CONVERSATION_TOOL_NAME,
            "tu-1",
            input,
            CancellationToken::new(),
            None,
            &invocation,
        ),
    )
    .await
    .expect("a tool call is bounded")
}

#[tokio::test]
async fn the_tool_is_not_in_the_catalogue_and_is_refused_until_a_sender_is_bound() {
    let registry = registry();
    assert!(
        registry
            .available_tools()
            .iter()
            .all(|tool| tool.name != CONVERSATION_TOOL_NAME),
        "by default the model never sees it"
    );
    let refused = call(&registry, serde_json::json!({"peer": "srv", "text": "hi"})).await;
    assert!(
        refused.is_err(),
        "an unbound tool is an unknown tool: {refused:?}"
    );

    let rig = rig(true);
    assert!(registry.set_conversation_tool(rig.tool.clone()));
    assert!(
        !registry.set_conversation_tool(rig.tool.clone()),
        "bound once"
    );
    let definition = registry
        .available_tools()
        .into_iter()
        .find(|tool| tool.name == CONVERSATION_TOOL_NAME)
        .expect("listed once bound");
    assert_eq!(definition.input_schema["additionalProperties"], false);
    assert!(!definition.parallel_safe);
}

#[tokio::test]
async fn the_agent_sends_only_where_the_operator_allowed_it_and_the_answer_is_ids_only() {
    // The operator accepts this peer's messages but did not let the AGENT send to it.
    let denied = rig(false);
    let registry_denied = registry();
    registry_denied.set_conversation_tool(denied.tool.clone());
    let result = call(
        &registry_denied,
        serde_json::json!({"peer": "srv", "text": "secret plan"}),
    )
    .await
    .expect("a refusal is a result, not a crash");
    assert!(result.is_error);
    assert!(
        result.content.contains("not enabled for that peer"),
        "{}",
        result.content
    );
    assert!(
        denied.transport.ops.lock().is_empty(),
        "not even a hello was written"
    );

    let rig = rig(true);
    let registry = registry();
    registry.set_conversation_tool(rig.tool.clone());
    let result = call(
        &registry,
        serde_json::json!({"peer": "srv", "text": "the secret plan", "intent": "ask_agent"}),
    )
    .await
    .expect("sent");
    assert!(!result.is_error, "{}", result.content);
    assert!(
        result.content.contains("This is not delivery"),
        "{}",
        result.content
    );
    assert!(
        !result.content.contains("the secret plan"),
        "the answer is body-free"
    );
    // The tool answers once the attempt is recorded; the single write follows.
    tokio::time::timeout(BOUND, async {
        while rig.transport.contents.lock().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the content frame was written");
    assert_eq!(rig.transport.ops.lock().clone(), ["hello", "content"]);
    let content = rig.transport.contents.lock()[0].clone();
    assert_eq!(content["intent"]["kind"], "ask");
    assert_eq!(content["body"], "the secret plan");
    assert_eq!(
        rig.host.reply_wanted().len(),
        0,
        "an outbound ask is not an inbound one"
    );

    // Strict input: unknown fields, a sender claim, and a reply to nothing.
    for (input, name) in [
        (
            serde_json::json!({"peer": "srv", "text": "x", "from": "you"}),
            "unknown field",
        ),
        (
            serde_json::json!({"peer": "srv", "text": "x", "intent": "command"}),
            "unknown intent",
        ),
        (
            serde_json::json!({"peer": "srv", "text": "x", "mode": "now"}),
            "unknown mode",
        ),
        (
            serde_json::json!({"peer": "srv", "text": "x", "reply_to": "t/m"}),
            "reply_to without reply",
        ),
        (
            serde_json::json!({"peer": "srv", "text": "   "}),
            "empty text",
        ),
    ] {
        assert!(call(&registry, input).await.is_err(), "{name}");
    }
    let unknown = call(
        &registry,
        serde_json::json!({"peer": "nobody", "text": "x"}),
    )
    .await
    .unwrap();
    assert!(unknown.is_error && unknown.content.contains("not a configured peer"));
    let none = call(
        &registry,
        serde_json::json!({"peer": "srv", "text": "x", "intent": "reply", "reply_to": "t/m"}),
    )
    .await
    .unwrap();
    assert!(
        none.is_error && none.content.contains("no open ask"),
        "{}",
        none.content
    );
    assert_eq!(
        rig.transport.ops.lock().len(),
        2,
        "none of the refusals wrote a frame"
    );
}

#[tokio::test]
async fn host_revoke_retires_what_that_peer_left_pending_and_the_pairing_generation_is_fenced() {
    let rig = rig(true);
    let remote = PeerId::from_public_key(&[3_u8; 32]).unwrap();
    // The pairing as this daemon's authority decides it now: the exact grant the wire
    // would have verified the sender signed for.
    let paired = rig.host.paired(&remote).await.expect("a confirmed pairing");
    // A held item from the paired peer, as the wire would deliver it.
    let verdict = rig
        .host
        .arrival(rustain::adapters::rap::ContentArrival {
            peer: remote.clone(),
            paired: paired.clone(),
            intent: DeliveryIntent::Ask(AskAddressee::Operator),
            thread: ThreadId::parse("t1").unwrap(),
            message: MessageId::parse("m1").unwrap(),
            mode: DeliveryMode::Queue,
            source_incarnation: SessionIncarnation::from_bytes([7; 16]),
            destination_incarnation: SessionIncarnation::from_bytes([1; 16]),
            grant: paired.grant.clone(),
            body: "please look".into(),
            valid_for_ms: 600_000,
            arrived: std::time::Instant::now(),
        })
        .await;
    assert!(matches!(
        verdict,
        rustain::adapters::rap::ArrivalVerdict::Decided { .. }
    ));
    let item = ItemKey {
        principal: PrincipalKey::Peer(remote.clone()),
        message: MessageId::parse("m1").unwrap(),
    };
    assert_eq!(receipt(&rig.receiver, &item), Some(DeliveryReceipt::Queued));
    assert_eq!(rig.host.reply_wanted().len(), 1);

    // The revoke event of a pairing that is *not* revoked retires nothing: the event
    // names no grant, the authority's fresh decision does.
    rig.host.peer_revoked(&remote).await;
    assert_eq!(receipt(&rig.receiver, &item), Some(DeliveryReceipt::Queued));
    // The operator's revoke, then the event.
    let workspace = rig._dir.path().to_path_buf();
    Pairings::for_workspace(&workspace).revoke("srv").unwrap();
    rig.host.peer_revoked(&remote).await;
    assert_eq!(
        receipt(&rig.receiver, &item),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
    assert!(rig.host.reply_wanted().is_empty(), "its asks are forgotten");
    // A late frame signed for that grant is refused before any prompt.
    let late = rig
        .host
        .arrival(rustain::adapters::rap::ContentArrival {
            peer: remote,
            paired: paired.clone(),
            intent: DeliveryIntent::Text,
            thread: ThreadId::parse("t1").unwrap(),
            message: MessageId::parse("m2").unwrap(),
            mode: DeliveryMode::Steer,
            source_incarnation: SessionIncarnation::from_bytes([7; 16]),
            destination_incarnation: SessionIncarnation::from_bytes([1; 16]),
            grant: paired.grant,
            body: "still here?".into(),
            valid_for_ms: 600_000,
            arrived: std::time::Instant::now(),
        })
        .await;
    assert_eq!(
        late,
        rustain::adapters::rap::ArrivalVerdict::Refused(RefusalReason::Revoked)
    );
}

// ---- CE-263-04 / SEC-263-04: unlock is not proof the cancelled turn cleaned up ---------------

#[tokio::test]
async fn a_cancelled_turn_that_reports_unproved_cleanup_keeps_the_replacement_from_starting() {
    let (rx, _) = receiver(policy(&[(1, "allow", true)], ""));
    let session = Session::idle();
    // The turn does end (the lock frees) but says its hook tree was not proved stopped.
    session.unproved.store(true, Ordering::SeqCst);
    let sched = scheduler(&rx, &session);
    let token = session.running().await;
    rx.step_began();
    admit(&rx, arrival(1, "i1", DeliveryMode::Interrupt, "stop")).await;
    let ran = run(&sched, Boundary::Idle).await;
    assert!(token.is_cancelled());
    assert!(
        ran.cancelled && ran.cleanup_failed && !ran.started,
        "{ran:?}"
    );
    assert_eq!(session.starts.load(Ordering::SeqCst), 0);
    assert!(!ConversationRequestHook::staged(rx.as_ref()));
    assert_eq!(
        receipt(&rx, &key(1, "i1")),
        Some(DeliveryReceipt::Refused(RefusalReason::NotDispatched))
    );
}

#[tokio::test]
async fn a_turn_end_nudge_cannot_start_the_replacement_before_the_cleanup_is_proved() {
    let (rx, _) = receiver(policy(&[(1, "allow", true)], ""));
    let session = Session::idle();
    session.hold_end.store(true, Ordering::SeqCst);
    // The cleanup bound must outlast the whole choreography: this test releases the
    // cleanup itself, structurally, rather than racing a timer.
    let sched = Arc::new(
        ConversationScheduler::new(
            Arc::clone(&rx),
            session.clone() as Arc<dyn ConversationTurnPort>,
        )
        .with_cleanup_bound(BOUND),
    );
    let token = session.running().await;
    rx.step_began();
    admit(&rx, arrival(1, "i1", DeliveryMode::Interrupt, "stop")).await;

    let interrupting = {
        let sched = Arc::clone(&sched);
        tokio::spawn(async move { sched.run(Boundary::Idle).await })
    };
    tokio::time::timeout(BOUND, token.cancelled())
        .await
        .expect("the interrupt fires the cancel");
    // The turn's lock is free and the session reports idle, but its cleanup has not
    // been judged: the turn-end nudge must neither start the staged replacement nor
    // lose it.
    session.idle.store(true, Ordering::SeqCst);
    let nudge = run(&sched, Boundary::TurnEnd).await;
    assert!(!nudge.started, "{nudge:?}");
    assert_eq!(session.starts.load(Ordering::SeqCst), 0);
    assert!(
        ConversationRequestHook::staged(rx.as_ref()),
        "the replacement waits for proof"
    );

    // Proof arrives: exactly one start, by the run that fired the cancel.
    session.hold_end.store(false, Ordering::SeqCst);
    session.ended.notify_waiters();
    let ran = tokio::time::timeout(BOUND, interrupting)
        .await
        .expect("bounded")
        .expect("joined");
    assert!(
        ran.cancelled && ran.started && !ran.cleanup_failed,
        "{ran:?}"
    );
    assert_eq!(session.starts.load(Ordering::SeqCst), 1);
}

// ---- CE-263-07 / SEC-263-08 / SEC-263-03: a consent card pins nothing it waited through ------

struct Gate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        })
    }
}

#[async_trait]
impl SenderConsent for Gate {
    async fn conversation_consent(
        &self,
        _: &PeerId,
        _: &str,
    ) -> Result<VerifiedPeerConsent, String> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(VerifiedPeerConsent::Accept)
    }
}

#[tokio::test]
async fn consent_that_outlasts_the_signed_validity_admits_nothing() {
    let (rx, clock) = receiver(policy(&[(1, "allow", false)], ""));
    let gate = Gate::new();
    let mut late = arrival(1, "late", DeliveryMode::Steer, "too late");
    late.valid_for_ms = 1_000;
    let decision = {
        let (rx, gate) = (Arc::clone(&rx), Arc::clone(&gate));
        tokio::spawn(async move { rx.admit(gate.as_ref(), late).await })
    };
    tokio::time::timeout(BOUND, gate.entered.notified())
        .await
        .expect("the card opens");
    // The writer decides after the signed deadline: the wait did not renew it.
    clock.advance(5_000);
    gate.release.notify_one();
    let admission = tokio::time::timeout(BOUND, decision)
        .await
        .expect("bounded")
        .expect("joined");
    assert_eq!(
        admission,
        Admission::Decided(IngestOutcome::Refused(RefusalReason::Expired))
    );
    assert_eq!(
        receipt(&rx, &key(1, "late")),
        Some(DeliveryReceipt::Refused(RefusalReason::Expired)),
        "its id is fenced as decided"
    );
    assert!(rx.with_mailbox(|mailbox| {
        mailbox
            .activate(Boundary::Idle, 6_000, false)
            .wake
            .is_none()
    }));

    // Decided inside the horizon it is admitted as before.
    let gate = Gate::new();
    let mut fresh = arrival(1, "fresh", DeliveryMode::Steer, "in time");
    fresh.valid_for_ms = 10_000;
    let decision = {
        let (rx, gate) = (Arc::clone(&rx), Arc::clone(&gate));
        tokio::spawn(async move { rx.admit(gate.as_ref(), fresh).await })
    };
    tokio::time::timeout(BOUND, gate.entered.notified())
        .await
        .expect("the card opens");
    clock.advance(5_000);
    gate.release.notify_one();
    let admission = tokio::time::timeout(BOUND, decision)
        .await
        .expect("bounded")
        .expect("joined");
    assert!(matches!(
        admission,
        Admission::Decided(IngestOutcome::Accepted { .. })
    ));
}

#[tokio::test]
async fn an_interrupt_that_waited_on_consent_binds_to_the_step_it_arrived_in() {
    let (rx, _) = receiver(policy(&[(1, "allow", true)], ""));
    let gate = Gate::new();
    rx.step_began(); // step A is running when the interrupt arrives
    let decision = {
        let (rx, gate) = (Arc::clone(&rx), Arc::clone(&gate));
        tokio::spawn(async move {
            rx.admit(
                gate.as_ref(),
                arrival(1, "i1", DeliveryMode::Interrupt, "stop the step"),
            )
            .await
        })
    };
    tokio::time::timeout(BOUND, gate.entered.notified())
        .await
        .expect("the card opens");
    // While the card is open step A ends and step B begins; the writer then allows.
    rx.step_ended();
    rx.step_began();
    gate.release.notify_one();
    let admission = tokio::time::timeout(BOUND, decision)
        .await
        .expect("bounded")
        .expect("joined");
    assert_eq!(
        admission,
        Admission::Decided(IngestOutcome::Refused(RefusalReason::StaleStep))
    );
    assert_eq!(
        receipt(&rx, &key(1, "i1")),
        Some(DeliveryReceipt::Refused(RefusalReason::StaleStep)),
        "step B is never named by the interrupt"
    );
}

// ---- CE-263-07: a staged wake expires like any pending item --------------------------------

#[tokio::test]
async fn a_staged_wake_whose_item_outlived_its_signed_validity_is_refused_not_started_or_taken() {
    let (rx, clock) = receiver(policy(&[(1, "allow", false)], ""));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    let mut short = arrival(1, "old", DeliveryMode::Steer, "stale by now");
    short.valid_for_ms = 2_000;
    admit(&rx, short).await;
    // Activated and staged, but the turn that would carry it has not started.
    session.start_ok.store(false, Ordering::SeqCst);
    assert!(rx.schedule(Boundary::Idle, None).staged);
    assert!(rx.wake_staged());
    clock.advance(5_000);
    assert!(!rx.wake_staged(), "an expired wake is not started");
    assert!(rx.take(true).is_none(), "nor carried by a request");
    assert_eq!(
        receipt(&rx, &key(1, "old")),
        Some(DeliveryReceipt::Refused(RefusalReason::Expired))
    );
    assert_eq!(run(&sched, Boundary::TurnEnd).await, Ran::default());
    assert_eq!(session.starts.load(Ordering::SeqCst), 0);
}

// ---- CE-263-03 / CE-263-07 / CE-263-02: the last decisions before an effect ------------------

use crate::common::conversation_grants::{Grants, grant};
use rustain::adapters::conversation::receiver::TurnScope;

struct RevokingConsent {
    grants: Arc<Grants>,
    peer: PeerId,
    to: Option<rustain::domain::models::conversation_delivery::GrantId>,
}

#[async_trait]
impl SenderConsent for RevokingConsent {
    async fn conversation_consent(
        &self,
        _: &PeerId,
        _: &str,
    ) -> Result<VerifiedPeerConsent, String> {
        // The writer is looking at the card; the pairing is revoked (or replaced)
        // meanwhile, and then the writer allows.
        self.grants.set(&self.peer, self.to.clone());
        Ok(VerifiedPeerConsent::Accept)
    }
}

#[tokio::test]
async fn a_delayed_turn_end_nudge_cannot_put_queued_work_into_a_successor_turn() {
    let (rx, _) = receiver(policy(&[(1, "allow", false)], ""));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    admit(
        &rx,
        arrival(1, "q1", DeliveryMode::Queue, "after the whole turn"),
    )
    .await;
    // The turn that ended already has a successor by the time its nudge samples the
    // session.
    let _successor = session.running().await;
    rx.step_began();
    assert_eq!(run(&sched, Boundary::TurnEnd).await, Ran::default());
    assert!(!ConversationRequestHook::staged(rx.as_ref()));
    assert!(
        rx.take(true).is_none(),
        "the successor's tool-result request carries nothing"
    );
    assert_eq!(receipt(&rx, &key(1, "q1")), Some(DeliveryReceipt::Queued));
    assert_eq!(session.starts.load(Ordering::SeqCst), 0);
    // The successor's own end is the boundary that runs it.
    rx.step_ended();
    session.finish().await;
    assert!(run(&sched, Boundary::TurnEnd).await.started);
}

#[tokio::test]
async fn a_wake_that_expires_between_the_first_request_check_and_the_take_serves_nothing_else() {
    let (rx, clock) = receiver(policy(&[(1, "allow", false), (2, "allow", false)], ""));
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    let mut short = arrival(1, "w1", DeliveryMode::Steer, "the wake");
    short.valid_for_ms = 5_000;
    admit(&rx, short).await;
    assert!(run(&sched, Boundary::Idle).await.started);
    let (principal, id) = rx.staged_wake().expect("the wake is staged");
    let hook = rx.scoped(TurnScope {
        generation: 7,
        wake_for: Some(principal),
        wake_id: Some(id),
    });
    assert!(
        hook.staged(),
        "the turn's first-request check sees its wake"
    );
    // Another peer's steer is waiting, eligible at any request boundary.
    admit(&rx, arrival(2, "s1", DeliveryMode::Steer, "unrelated")).await;
    clock.advance(6_000);
    assert!(
        hook.take(true).is_none(),
        "an expired wake is not replaced by whatever else is waiting"
    );
    assert_eq!(
        receipt(&rx, &key(1, "w1")),
        Some(DeliveryReceipt::Refused(RefusalReason::Expired))
    );
    assert_eq!(receipt(&rx, &key(2, "s1")), Some(DeliveryReceipt::Queued));
}

#[tokio::test]
async fn work_of_a_revoked_peer_is_refused_before_it_can_start_a_turn() {
    let grants = Grants::new();
    let (rx, _) = receiver_with(policy(&[(1, "allow", false)], ""), grants.clone());
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    admit(&rx, arrival(1, "m1", DeliveryMode::Steer, "hello")).await;
    // The revoke returned; no event has reached the receiver yet.
    grants.set(&pid(1), None);
    let ran = run(&sched, Boundary::Idle).await;
    assert!(!ran.started && ran.refused == 1, "{ran:?}");
    assert_eq!(session.starts.load(Ordering::SeqCst), 0);
    assert_eq!(
        receipt(&rx, &key(1, "m1")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
}

#[tokio::test]
async fn an_interrupt_of_a_revoked_peer_cancels_nothing() {
    let grants = Grants::new();
    let (rx, _) = receiver_with(policy(&[(1, "allow", true)], ""), grants.clone());
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    let token = session.running().await;
    rx.step_began();
    admit(&rx, arrival(1, "i1", DeliveryMode::Interrupt, "stop")).await;
    grants.set(&pid(1), None);
    let ran = run(&sched, Boundary::StepResult).await;
    assert!(!ran.cancelled && !ran.started, "{ran:?}");
    assert!(!token.is_cancelled(), "the protected step survives");
    assert_eq!(
        receipt(&rx, &key(1, "i1")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
}

#[tokio::test]
async fn a_pairing_revoked_while_the_consent_card_is_open_admits_nothing() {
    let grants = Grants::new();
    let (rx, _) = receiver_with(policy(&[(1, "allow", false)], ""), grants.clone());
    let consent = RevokingConsent {
        grants: grants.clone(),
        peer: pid(1),
        to: None,
    };
    let outcome = tokio::time::timeout(
        BOUND,
        rx.admit(&consent, arrival(1, "m1", DeliveryMode::Steer, "hi")),
    )
    .await
    .expect("bounded");
    assert_eq!(outcome, Admission::Revoked);
    assert_eq!(
        receipt(&rx, &key(1, "m1")),
        None,
        "nothing reached the mailbox"
    );
}

#[tokio::test]
async fn a_re_pairing_during_consent_refuses_the_old_grant_and_admits_the_successor() {
    let grants = Grants::new();
    let (rx, _) = receiver_with(policy(&[(1, "allow", false)], ""), grants.clone());
    let replaced = RevokingConsent {
        grants: grants.clone(),
        peer: pid(1),
        to: Some(grant("g2")),
    };
    // Signed for the grant that was current when the sender negotiated.
    let stale = tokio::time::timeout(
        BOUND,
        rx.admit(&replaced, arrival(1, "old", DeliveryMode::Steer, "old")),
    )
    .await
    .expect("bounded");
    assert_eq!(stale, Admission::Revoked);
    // A frame signed for the successor is a different grant and is not refused for it.
    let mut fresh = arrival(1, "new", DeliveryMode::Steer, "new");
    fresh.grant = grant("g2");
    assert!(matches!(
        admit(&rx, fresh).await,
        Admission::Decided(IngestOutcome::Accepted { .. })
    ));
}

#[tokio::test]
async fn a_revoke_retires_only_the_grants_it_covers_and_never_a_successors_work() {
    let grants = Grants::new();
    let (rx, _) = receiver_with(policy(&[(1, "allow", false)], ""), grants.clone());
    admit(&rx, arrival(1, "old", DeliveryMode::Queue, "bound to g1")).await;
    // Revoked and re-paired before the receiver heard of the revoke: the peer stands at
    // a successor grant now, and its first frame is already in.
    grants.set(&pid(1), Some(grant("g2")));
    let mut next = arrival(1, "new", DeliveryMode::Queue, "bound to g2");
    next.grant = grant("g2");
    admit(&rx, next).await;
    // The late event names no generation and no grant; the authority's fresh decision
    // decides what it covers.
    let retired = rx.revoke_stale(&pid(1));
    assert_eq!(retired, vec![key(1, "old")]);
    assert_eq!(
        receipt(&rx, &key(1, "old")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
    assert_eq!(receipt(&rx, &key(1, "new")), Some(DeliveryReceipt::Queued));
}

#[tokio::test]
async fn a_writer_release_after_the_revoke_is_refused_and_releases_nothing() {
    let grants = Grants::new();
    let (rx, _) = receiver_with(policy(&[(1, "allow", false)], ""), grants.clone());
    let session = Session::idle();
    let sched = scheduler(&rx, &session);
    admit(&rx, arrival(1, "h1", DeliveryMode::Hold, "wait")).await;
    grants.set(&pid(1), None);
    let outcome = rx
        .decide_held(
            &key(1, "h1"),
            1,
            HeldDecision::Release,
            &WriterLease::authenticated(1),
        )
        .expect("a decision, not an error");
    assert_eq!(
        outcome,
        DecisionOutcome::RefusedOnRelease(RefusalReason::Revoked)
    );
    assert!(!run(&sched, Boundary::Idle).await.started);
    assert_eq!(
        receipt(&rx, &key(1, "h1")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
}

#[tokio::test]
async fn a_block_taken_before_the_revoke_is_stopped_at_the_provider_boundary() {
    let grants = Grants::new();
    let (rx, _) = receiver_with(policy(&[(1, "allow", false)], ""), grants.clone());
    rx.step_began();
    admit(&rx, arrival(1, "m1", DeliveryMode::Steer, "hello")).await;
    let injection = rx.take(true).expect("taken at a step result");
    // The revoke returns after the take and before the request is assembled.
    grants.set(&pid(1), None);
    assert!(
        !rx.confirm(injection.id),
        "the last decision before the provider open refuses the block"
    );
    assert_eq!(
        receipt(&rx, &key(1, "m1")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
}

// ---- CE-263-02, SEC-05: the same decisions against the real pairing workspace ----------------
//
// No scripted authority: the receiver's `WorkspaceGrantAuthority` reads a real pairing ledger,
// roster and saved route under the stable lock, and each race below is the operator's real
// `Pairings::revoke` landing at the named point. Nothing tells the receiver about the revoke
// (no `peer_revoked` event): every later decision is the authority's own fresh one.

use rustain::domain::models::conversation_delivery::GrantId;
use rustain::domain::ports::conversation_delivery::GrantAuthority;

struct Real {
    dir: tempfile::TempDir,
    rx: Arc<ConversationReceiver>,
    grant: GrantId,
}

impl Real {
    fn new(allow_interrupt: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        pair(dir.path(), Hex([1; 16]), "peer1", [1; 32]);
        let authority = Arc::new(WorkspaceGrantAuthority::new(dir.path().to_path_buf()));
        let grant = authority
            .qualified(&pid(1))
            .expect("the promoted pairing is qualified")
            .grant;
        let (rx, _) = receiver_with(policy(&[(1, "allow", allow_interrupt)], ""), authority);
        Self { dir, rx, grant }
    }

    fn arrival(&self, id: &str, mode: DeliveryMode, body: &str) -> VerifiedArrival {
        let mut arrival = arrival(1, id, mode, body);
        arrival.grant = self.grant.clone();
        arrival
    }

    fn revoke(&self) {
        Pairings::for_workspace(self.dir.path())
            .revoke("peer1")
            .expect("the operator revokes");
    }

    /// The operator re-pairs the same key: a different ceremony, so a different grant.
    fn repair(&self) -> GrantId {
        pair(self.dir.path(), Hex([2; 16]), "peer1", [1; 32]);
        WorkspaceGrantAuthority::new(self.dir.path().to_path_buf())
            .qualified(&pid(1))
            .expect("the re-pairing is qualified")
            .grant
    }
}

/// The operator revokes (and optionally re-pairs the same key) while the card is open, then
/// allows.
struct RealRevokingConsent {
    dir: std::path::PathBuf,
    repair: bool,
}

#[async_trait]
impl SenderConsent for RealRevokingConsent {
    async fn conversation_consent(
        &self,
        _: &PeerId,
        _: &str,
    ) -> Result<VerifiedPeerConsent, String> {
        let journal = Pairings::for_workspace(&self.dir);
        journal.revoke("peer1").map_err(|e| e.to_string())?;
        if self.repair {
            pair(&self.dir, Hex([2; 16]), "peer1", [1; 32]);
        }
        Ok(VerifiedPeerConsent::Accept)
    }
}

#[tokio::test]
async fn a_real_revoke_that_returned_before_the_receiver_heard_of_it_refuses_work_it_already_holds()
{
    let real = Real::new(true);
    let session = Session::idle();
    let sched = scheduler(&real.rx, &session);
    // Control: the one qualified pairing is admitted and its work starts.
    assert!(matches!(
        admit(&real.rx, real.arrival("ok", DeliveryMode::Queue, "fine")).await,
        Admission::Decided(IngestOutcome::Accepted { .. })
    ));
    assert_eq!(
        receipt(&real.rx, &key(1, "ok")),
        Some(DeliveryReceipt::Queued)
    );
    admit(&real.rx, real.arrival("w1", DeliveryMode::Steer, "wake")).await;
    // The revoke returns; the receiver has been told nothing.
    real.revoke();
    let ran = run(&sched, Boundary::Idle).await;
    assert!(!ran.started, "{ran:?}");
    assert_eq!(session.starts.load(Ordering::SeqCst), 0, "no turn began");
    assert_eq!(
        receipt(&real.rx, &key(1, "w1")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
    assert_eq!(
        receipt(&real.rx, &key(1, "ok")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked)),
        "everything the grant covered goes with it"
    );
    // A frame signed for the revoked grant, arriving after the revoke, is refused too.
    assert_eq!(
        admit(&real.rx, real.arrival("late", DeliveryMode::Steer, "late")).await,
        Admission::Revoked
    );
    assert_eq!(receipt(&real.rx, &key(1, "late")), None);
}

#[tokio::test]
async fn a_real_interrupt_of_a_revoked_pairing_cancels_nothing() {
    let real = Real::new(true);
    let session = Session::idle();
    let sched = scheduler(&real.rx, &session);
    let token = session.running().await;
    real.rx.step_began();
    admit(
        &real.rx,
        real.arrival("i1", DeliveryMode::Interrupt, "stop"),
    )
    .await;
    real.revoke();
    let ran = run(&sched, Boundary::StepResult).await;
    assert!(!ran.cancelled && !ran.started, "{ran:?}");
    assert!(!token.is_cancelled(), "the protected step survives");
    assert_eq!(
        receipt(&real.rx, &key(1, "i1")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
}

/// The real pairing authority, with the operator's revoke landing between the selection of
/// the cancellation and the commit's own pairing read: `skip` reads pass untouched, the next
/// one is preceded by the revoke. Nothing tells the receiver about it.
struct RevokesAtRead {
    inner: WorkspaceGrantAuthority,
    dir: std::path::PathBuf,
    skip: AtomicUsize,
    armed: AtomicBool,
}

impl rustain::domain::ports::conversation_delivery::GrantAuthority for RevokesAtRead {
    fn qualified(
        &self,
        peer: &PeerId,
    ) -> Option<rustain::domain::ports::conversation_delivery::QualifiedGrant> {
        if self.armed.load(Ordering::SeqCst) {
            if self.skip.load(Ordering::SeqCst) == 0 {
                self.armed.store(false, Ordering::SeqCst);
                Pairings::for_workspace(&self.dir)
                    .revoke("peer1")
                    .expect("the operator revokes");
            } else {
                self.skip.fetch_sub(1, Ordering::SeqCst);
            }
        }
        self.inner.qualified(peer)
    }
}

#[tokio::test]
async fn a_real_revoke_between_the_selection_and_the_pairing_read_cancels_nothing() {
    for (revoked, fired) in [(false, true), (true, false)] {
        let dir = tempfile::tempdir().unwrap();
        pair(dir.path(), Hex([1; 16]), "peer1", [1; 32]);
        let authority = Arc::new(RevokesAtRead {
            inner: WorkspaceGrantAuthority::new(dir.path().to_path_buf()),
            dir: dir.path().to_path_buf(),
            skip: AtomicUsize::new(0),
            armed: AtomicBool::new(false),
        });
        let grant = authority.inner.qualified(&pid(1)).expect("qualified").grant;
        let (rx, _) = receiver_with(policy(&[(1, "allow", true)], ""), authority.clone());
        let session = Session::idle();
        let sched = scheduler(&rx, &session);
        let token = session.running().await;
        rx.step_began();
        let mut stop = arrival(1, "i1", DeliveryMode::Interrupt, "stop");
        stop.grant = grant;
        assert!(matches!(
            admit(&rx, stop).await,
            Admission::Decided(IngestOutcome::Accepted { .. })
        ));
        if revoked {
            // The run's own reads: the fence passes untouched, the commit's is beaten.
            authority.skip.store(1, Ordering::SeqCst);
            authority.armed.store(true, Ordering::SeqCst);
        }
        let ran = run(&sched, Boundary::StepResult).await;
        assert_eq!(token.is_cancelled(), fired, "revoked: {revoked}: {ran:?}");
        assert_eq!(ran.cancelled, fired, "{ran:?}");
        if revoked {
            assert_eq!(
                receipt(&rx, &key(1, "i1")),
                Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
            );
            assert_eq!(session.starts.load(Ordering::SeqCst), 0, "no replacement");
        }
    }
}

#[tokio::test]
async fn a_real_revoke_during_consent_admits_nothing_and_a_repairing_admits_only_the_successor() {
    // Revoked while the card is open: the writer's allow lands on nothing.
    let real = Real::new(false);
    let consent = RealRevokingConsent {
        dir: real.dir.path().to_path_buf(),
        repair: false,
    };
    let outcome = tokio::time::timeout(
        BOUND,
        real.rx
            .admit(&consent, real.arrival("m1", DeliveryMode::Steer, "hi")),
    )
    .await
    .expect("bounded");
    assert_eq!(outcome, Admission::Revoked);
    assert_eq!(receipt(&real.rx, &key(1, "m1")), None);

    // Revoked and re-paired (the same key) while the card is open: the frame signed for the
    // old grant is refused, and the successor's own frame is admitted.
    let real = Real::new(false);
    let consent = RealRevokingConsent {
        dir: real.dir.path().to_path_buf(),
        repair: true,
    };
    let stale = tokio::time::timeout(
        BOUND,
        real.rx
            .admit(&consent, real.arrival("old", DeliveryMode::Steer, "old")),
    )
    .await
    .expect("bounded");
    assert_eq!(stale, Admission::Revoked);
    assert_eq!(receipt(&real.rx, &key(1, "old")), None);
    let mut fresh = arrival(1, "new", DeliveryMode::Steer, "new");
    fresh.grant = WorkspaceGrantAuthority::new(real.dir.path().to_path_buf())
        .qualified(&pid(1))
        .expect("the successor is qualified")
        .grant;
    assert_ne!(fresh.grant, real.grant, "a re-pairing is a different grant");
    assert!(matches!(
        admit(&real.rx, fresh).await,
        Admission::Decided(IngestOutcome::Accepted { .. })
    ));
}

#[tokio::test]
async fn a_block_taken_before_a_real_revoke_is_stopped_before_the_provider_opens() {
    // Control: no revoke, the same take is confirmed and reaches the provider.
    let real = Real::new(false);
    real.rx.step_began();
    admit(&real.rx, real.arrival("c1", DeliveryMode::Steer, "hello")).await;
    let injection = real.rx.take(true).expect("taken at a step result");
    assert!(real.rx.confirm(injection.id), "control: still qualified");

    let real = Real::new(false);
    real.rx.step_began();
    admit(&real.rx, real.arrival("m1", DeliveryMode::Steer, "hello")).await;
    let injection = real.rx.take(true).expect("taken at a step result");
    // The revoke returns after the take and before the request is assembled.
    real.revoke();
    assert!(
        !real.rx.confirm(injection.id),
        "the last decision before the provider open refuses the block"
    );
    assert_eq!(
        receipt(&real.rx, &key(1, "m1")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
}

#[tokio::test]
async fn a_writer_release_after_a_real_revoke_releases_nothing() {
    let real = Real::new(false);
    let session = Session::idle();
    let sched = scheduler(&real.rx, &session);
    admit(&real.rx, real.arrival("h1", DeliveryMode::Hold, "wait")).await;
    real.revoke();
    let outcome = real
        .rx
        .decide_held(
            &key(1, "h1"),
            1,
            HeldDecision::Release,
            &WriterLease::authenticated(1),
        )
        .expect("a decision, not an error");
    assert_eq!(
        outcome,
        DecisionOutcome::RefusedOnRelease(RefusalReason::Revoked)
    );
    assert!(!run(&sched, Boundary::Idle).await.started);
}

#[tokio::test]
async fn a_real_revoke_then_repairing_retires_only_the_grants_it_covers() {
    let real = Real::new(false);
    admit(
        &real.rx,
        real.arrival("old", DeliveryMode::Queue, "bound to the first"),
    )
    .await;
    // Revoked and re-paired before the receiver heard of the revoke; the successor's first
    // frame is already in.
    real.revoke();
    let successor = real.repair();
    let mut next = arrival(1, "new", DeliveryMode::Queue, "bound to the second");
    next.grant = successor;
    admit(&real.rx, next).await;
    let retired = real.rx.revoke_stale(&pid(1));
    assert_eq!(retired, vec![key(1, "old")]);
    assert_eq!(
        receipt(&real.rx, &key(1, "old")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
    assert_eq!(
        receipt(&real.rx, &key(1, "new")),
        Some(DeliveryReceipt::Queued)
    );
}
