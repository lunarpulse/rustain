//! Story 26.3, review point 2 (round 1): the authority decisions of the receiving session.
//!
//! Every case drives the real receiver, mailbox and scheduler against a scripted pairing
//! authority that can change its answer, or run an act of its own, *during* the blocking
//! read: the moment the review's races live in. Nothing here composes a conversation by
//! default; every await is bounded.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rustain::adapters::conversation::policy::ConversationPolicy;
use rustain::adapters::conversation::receiver::{
    Admission, ConversationReceiver, SenderConsent, VerifiedArrival,
};
use rustain::adapters::conversation::scheduler::{
    ConversationScheduler, ConversationTurnPort, RunningTurn,
};
use rustain::adapters::rap::VerifiedPeerConsent;
use rustain::domain::models::PeerId;
use rustain::domain::models::conversation_delivery::{
    AskAddressee, DecisionError, DecisionOutcome, DeliveryIntent, DeliveryMode, DeliveryReceipt,
    GrantId, HeldDecision, ItemKey, LocalPrincipal, MessageId, PrincipalKey, ReadHandle, ReadScope,
    RefusalReason, SessionIncarnation, ThreadId, WatchResult, WriterLease,
};
use rustain::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
use rustain::domain::services::conversation_mailbox::{Boundary, IngestOutcome, Startup};
use rustain::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook;
use tokio_util::sync::CancellationToken;

const BOUND: Duration = Duration::from_secs(20);

fn pid(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).expect("peer id")
}

fn grant(name: &str) -> GrantId {
    GrantId::parse(name).expect("grant id")
}

fn key(n: u8, id: &str) -> ItemKey {
    ItemKey {
        principal: PrincipalKey::Peer(pid(n)),
        message: MessageId::parse(id).unwrap(),
    }
}

fn policy(entries: &[(u8, &str, bool)]) -> ConversationPolicy {
    let mut text = String::from("[tools.config.conversation]\nenabled = true\n");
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

/// An act that runs inside one blocking authority read.
type Hook = Box<dyn FnOnce() + Send>;

/// A pairing authority whose every blocking read can be scripted: what the read answers,
/// and an act that runs *inside* the read (after the answer was fixed, before the caller
/// has it), which is where a fence's race lives.
struct Authority {
    standing: parking_lot::Mutex<HashMap<PeerId, Option<GrantId>>>,
    /// Answers for the next reads, in order, ahead of the standing state.
    script: parking_lot::Mutex<VecDeque<Option<GrantId>>>,
    /// Acts for the next reads, in order (`None`: nothing for that read).
    hooks: parking_lot::Mutex<VecDeque<Option<Hook>>>,
}

impl Authority {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            standing: parking_lot::Mutex::new(HashMap::new()),
            script: parking_lot::Mutex::new(VecDeque::new()),
            hooks: parking_lot::Mutex::new(VecDeque::new()),
        })
    }

    fn set(&self, peer: &PeerId, grant: Option<GrantId>) {
        self.standing.lock().insert(peer.clone(), grant);
    }

    fn answers(&self, answers: Vec<Option<GrantId>>) {
        *self.script.lock() = answers.into();
    }

    fn on_reads(&self, hooks: Vec<Option<Hook>>) {
        *self.hooks.lock() = hooks.into();
    }
}

impl GrantAuthority for Authority {
    fn qualified(&self, peer: &PeerId) -> Option<QualifiedGrant> {
        let scripted = self.script.lock().pop_front();
        let answer = scripted.unwrap_or_else(|| {
            self.standing
                .lock()
                .get(peer)
                .cloned()
                .unwrap_or_else(|| Some(grant("g1")))
        });
        let hook = self.hooks.lock().pop_front().flatten();
        if let Some(hook) = hook {
            hook();
        }
        answer.map(|grant| QualifiedGrant {
            alias: "peer".to_owned(),
            generation: 1,
            grant,
        })
    }
}

struct Clock(Arc<AtomicU64>);

impl Clock {
    fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

fn receiver(
    policy: ConversationPolicy,
    authority: Arc<Authority>,
) -> (Arc<ConversationReceiver>, Arc<Clock>) {
    let now = Arc::new(AtomicU64::new(1_000));
    let reader = Arc::clone(&now);
    let receiver = Arc::new(ConversationReceiver::new(
        LocalPrincipal::parse("srv").unwrap(),
        SessionIncarnation::from_bytes([1; 16]),
        policy,
        Startup::ProvenFresh,
        Arc::new(move || reader.load(Ordering::SeqCst)),
        authority,
    ));
    (receiver, Arc::new(Clock(now)))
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
        grant: grant("g1"),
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

fn accepted(admission: &Admission) -> bool {
    matches!(
        admission,
        Admission::Decided(IngestOutcome::Accepted { .. })
    )
}

/// A session the test scripts: one running turn (or none) and a count of the turns it was
/// asked to start.
struct Port {
    running: Option<RunningTurn>,
    starts: AtomicUsize,
}

#[async_trait]
impl ConversationTurnPort for Port {
    fn idle(&self) -> bool {
        self.running.is_none()
    }

    async fn running_turn(&self) -> Option<RunningTurn> {
        self.running.clone()
    }

    async fn turn_ended(&self, _: u64) -> bool {
        true
    }

    async fn start_turn(&self) -> bool {
        self.starts.fetch_add(1, Ordering::SeqCst);
        true
    }
}

fn scheduler(rx: &Arc<ConversationReceiver>, port: &Arc<Port>) -> ConversationScheduler {
    ConversationScheduler::new(
        Arc::clone(rx),
        port.clone() as Arc<dyn ConversationTurnPort>,
    )
    .with_cleanup_bound(Duration::from_millis(300))
}

fn idle_port() -> Arc<Port> {
    Arc::new(Port {
        running: None,
        starts: AtomicUsize::new(0),
    })
}

// ---- CE2-263-03: a stale fence retires only what its decision covered --------------------

fn successor_during_the_read(
    authority: &Arc<Authority>,
    rx: &Arc<ConversationReceiver>,
    handle: tokio::runtime::Handle,
) -> Hook {
    let authority = Arc::clone(authority);
    let rx = Arc::clone(rx);
    Box::new(move || {
        // The operator re-pairs the same key, and the successor's first frames (a message
        // and an ask) are admitted, all before the fence that read "revoked" reaches the
        // mailbox lock.
        authority.set(&pid(1), Some(grant("g2")));
        let mut message = arrival(1, "new", DeliveryMode::Queue, "from the successor");
        message.grant = grant("g2");
        let mut ask = arrival(1, "a-new", DeliveryMode::Queue, "a question");
        ask.grant = grant("g2");
        ask.intent = DeliveryIntent::Ask(AskAddressee::Operator);
        for arrival in [message, ask] {
            assert!(accepted(&handle.block_on(admit(&rx, arrival))));
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fence_that_read_a_revoked_pairing_retires_only_what_that_read_covered() {
    let authority = Authority::new();
    let (rx, _) = receiver(policy(&[(1, "allow", false)]), Arc::clone(&authority));
    assert!(accepted(
        &admit(&rx, arrival(1, "old", DeliveryMode::Queue, "first pairing")).await
    ));
    let mut old_ask = arrival(1, "a-old", DeliveryMode::Queue, "an older question");
    old_ask.intent = DeliveryIntent::Ask(AskAddressee::Operator);
    assert!(accepted(&admit(&rx, old_ask).await));

    // The revoke returned: the fence reads "no pairing", and during that very read the
    // pairing is restored under a successor grant with its first work.
    authority.set(&pid(1), None);
    authority.on_reads(vec![Some(successor_during_the_read(
        &authority,
        &rx,
        tokio::runtime::Handle::current(),
    ))]);
    let blocking = Arc::clone(&rx);
    let retired = tokio::task::spawn_blocking(move || blocking.revoke_stale(&pid(1)))
        .await
        .unwrap();

    assert_eq!(retired, vec![key(1, "old"), key(1, "a-old")]);
    assert_eq!(
        receipt(&rx, &key(1, "old")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
    assert_eq!(
        receipt(&rx, &key(1, "new")),
        Some(DeliveryReceipt::Queued),
        "the successor's work was retired by a decision that never saw it"
    );
    assert_eq!(
        receipt(&rx, &key(1, "a-new")),
        Some(DeliveryReceipt::Queued)
    );
    let asks: Vec<String> = rx.with_mailbox(|mailbox| {
        mailbox
            .reply_wanted(rx.now_ms())
            .into_iter()
            .map(|(handle, _)| handle.message.as_str().to_owned())
            .collect()
    });
    assert_eq!(
        asks,
        ["a-new"],
        "the successor's ask was erased with the old pairing's"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_scheduling_run_activates_nothing_that_arrived_after_its_fence_read() {
    let authority = Authority::new();
    let (rx, _) = receiver(
        policy(&[(1, "allow", false), (2, "allow", false)]),
        Arc::clone(&authority),
    );
    let port = idle_port();
    let sched = scheduler(&rx, &port);
    // Peer 1 has work waiting, so the fence reads peer 1's pairing. While it does, peer 2's
    // wake arrives and is admitted: the fence's decision never covered it.
    assert!(accepted(
        &admit(&rx, arrival(1, "p1", DeliveryMode::Hold, "waits")).await
    ));
    let late = {
        let rx = Arc::clone(&rx);
        let handle = tokio::runtime::Handle::current();
        Box::new(move || {
            assert!(accepted(&handle.block_on(admit(
                &rx,
                arrival(2, "late", DeliveryMode::Steer, "wake")
            ))));
        }) as Hook
    };
    authority.on_reads(vec![Some(late)]);
    let ran = tokio::time::timeout(BOUND, sched.run(Boundary::Idle))
        .await
        .expect("bounded");
    assert!(!ran.started, "{ran:?}");
    assert_eq!(port.starts.load(Ordering::SeqCst), 0);
    assert_eq!(
        receipt(&rx, &key(2, "late")),
        Some(DeliveryReceipt::Queued),
        "work the decision did not cover was activated on its word"
    );
    // Control: the next decision covers it, and it starts.
    let ran = tokio::time::timeout(BOUND, sched.run(Boundary::Idle))
        .await
        .expect("bounded");
    assert!(ran.started, "{ran:?}");
}

// ---- SEC-263-1: confirmation at dispatch needs a positive match and a live deadline -------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_taken_block_whose_recorded_grant_a_revoke_removed_is_never_confirmed() {
    let authority = Authority::new();
    let (rx, _) = receiver(policy(&[(1, "allow", false)]), Arc::clone(&authority));
    rx.step_began();
    assert!(accepted(
        &admit(&rx, arrival(1, "m1", DeliveryMode::Steer, "hello")).await
    ));
    let injection = rx.take(true).expect("taken at a step result");
    // The revoke lands after the take: it drops the recorded grant but cannot retire an
    // item that is already being delivered. Absent on the record, absent at the authority.
    authority.set(&pid(1), None);
    let blocking = Arc::clone(&rx);
    tokio::task::spawn_blocking(move || blocking.revoke_stale(&pid(1)))
        .await
        .unwrap();
    let blocking = Arc::clone(&rx);
    let confirmed = tokio::task::spawn_blocking(move || blocking.confirm(injection.id))
        .await
        .unwrap();
    assert!(!confirmed, "revoked text was confirmed for the provider");
    assert_eq!(
        receipt(&rx, &key(1, "m1")),
        Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_whose_signed_validity_runs_out_during_the_blocking_check_is_not_sent() {
    for (expires, expected) in [(false, true), (true, false)] {
        let authority = Authority::new();
        let (rx, clock) = receiver(policy(&[(1, "allow", false)]), Arc::clone(&authority));
        rx.step_began();
        let mut message = arrival(1, "m1", DeliveryMode::Steer, "hello");
        message.valid_for_ms = 5_000;
        assert!(accepted(&admit(&rx, message).await));
        let injection = rx.take(true).expect("taken at a step result");
        if expires {
            // The pairing still qualifies; the deadline passes while the decision is made.
            authority.on_reads(vec![Some(Box::new({
                let clock = Arc::clone(&clock);
                move || clock.advance(10_000)
            }))]);
        }
        let blocking = Arc::clone(&rx);
        let confirmed = tokio::task::spawn_blocking(move || blocking.confirm(injection.id))
            .await
            .unwrap();
        assert_eq!(confirmed, expected, "expires during the check: {expires}");
        if expires {
            assert_eq!(
                receipt(&rx, &key(1, "m1")),
                Some(DeliveryReceipt::Refused(RefusalReason::Expired))
            );
        }
    }
}

// ---- SEC-263-6: the cancellation is bound to the exact item selected --------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_revoke_that_completes_after_the_selection_fires_no_cancellation() {
    for (revoked, fired) in [(false, true), (true, false)] {
        let authority = Authority::new();
        let (rx, _) = receiver(policy(&[(1, "allow", true)]), Arc::clone(&authority));
        let token = CancellationToken::new();
        let port = Arc::new(Port {
            running: Some(RunningTurn {
                generation: 1,
                token: Some(token.clone()),
            }),
            starts: AtomicUsize::new(0),
        });
        let sched = scheduler(&rx, &port);
        rx.step_began();
        assert!(accepted(
            &admit(&rx, arrival(1, "i1", DeliveryMode::Interrupt, "stop")).await
        ));
        // The run's reads, in order: the fence (still qualified), then the decision about
        // the very item it selected for the cancellation, which a revoke has since beaten.
        authority.answers(vec![
            Some(grant("g1")),
            if revoked { None } else { Some(grant("g1")) },
        ]);
        let ran = tokio::time::timeout(BOUND, sched.run(Boundary::StepResult))
            .await
            .expect("bounded");
        assert_eq!(token.is_cancelled(), fired, "{ran:?}");
        assert_eq!(ran.cancelled, fired, "{ran:?}");
        if revoked {
            assert_eq!(
                receipt(&rx, &key(1, "i1")),
                Some(DeliveryReceipt::Refused(RefusalReason::Revoked))
            );
            assert!(!ConversationRequestHook::staged(rx.as_ref()));
            assert_eq!(port.starts.load(Ordering::SeqCst), 0);
        }
    }
}

// ---- RR-263-36, expiry half: the cancellation re-reads the item's validity ---------------

/// The item is taken at the selection with time left; its signed validity runs out while the
/// commit's pairing read is made. The commit retires it as expired and fires nothing: no
/// cancellation, no replacement, and the sender is told `expired`. The control, whose
/// validity holds, fires.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expiry_that_passes_after_the_selection_fires_no_cancellation_and_the_sender_hears_expired()
 {
    for (expires, fired) in [(false, true), (true, false)] {
        let authority = Authority::new();
        let (rx, clock) = receiver(policy(&[(1, "allow", true)]), Arc::clone(&authority));
        let token = CancellationToken::new();
        let port = Arc::new(Port {
            running: Some(RunningTurn {
                generation: 1,
                token: Some(token.clone()),
            }),
            starts: AtomicUsize::new(0),
        });
        let sched = scheduler(&rx, &port);
        rx.step_began();
        let mut message = arrival(1, "i1", DeliveryMode::Interrupt, "stop");
        message.valid_for_ms = 5_000;
        assert!(accepted(&admit(&rx, message).await));
        // The run's reads, in order: the fence (nothing has expired), then the decision
        // about the very item it selected for the cancellation, during which time passes.
        authority.on_reads(vec![
            None,
            expires.then(|| -> Hook {
                let clock = Arc::clone(&clock);
                Box::new(move || clock.advance(10_000))
            }),
        ]);
        let ran = tokio::time::timeout(BOUND, sched.run(Boundary::StepResult))
            .await
            .expect("bounded");
        assert_eq!(token.is_cancelled(), fired, "{ran:?}");
        assert_eq!(ran.cancelled, fired, "{ran:?}");
        if expires {
            assert_eq!(
                receipt(&rx, &key(1, "i1")),
                Some(DeliveryReceipt::Refused(RefusalReason::Expired)),
                "the sender hears that it expired"
            );
            assert!(!ConversationRequestHook::staged(rx.as_ref()));
            assert_eq!(port.starts.load(Ordering::SeqCst), 0);
        }
    }
}

/// Cancelling the step and then losing the message helps nobody: an interrupt whose validity
/// does not outlast the cleanup the cancellation must wait for (the scheduler's bound) is
/// refused as expired at the commit, and the step is left running. The control, whose validity
/// outlasts the bound, fires.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_interrupt_whose_validity_does_not_outlast_the_cleanup_bound_cancels_nothing() {
    // The scheduler of these tests waits at most 300 ms for a cleanup.
    for (valid_for_ms, fired) in [(5_000, true), (200, false)] {
        let authority = Authority::new();
        let (rx, _) = receiver(policy(&[(1, "allow", true)]), Arc::clone(&authority));
        let token = CancellationToken::new();
        let port = Arc::new(Port {
            running: Some(RunningTurn {
                generation: 1,
                token: Some(token.clone()),
            }),
            starts: AtomicUsize::new(0),
        });
        let sched = scheduler(&rx, &port);
        rx.step_began();
        let mut message = arrival(1, "i1", DeliveryMode::Interrupt, "stop");
        message.valid_for_ms = valid_for_ms;
        assert!(accepted(&admit(&rx, message).await));
        let ran = tokio::time::timeout(BOUND, sched.run(Boundary::StepResult))
            .await
            .expect("bounded");
        assert_eq!(token.is_cancelled(), fired, "{valid_for_ms} ms: {ran:?}");
        assert_eq!(ran.cancelled, fired, "{ran:?}");
        if !fired {
            assert_eq!(
                receipt(&rx, &key(1, "i1")),
                Some(DeliveryReceipt::Refused(RefusalReason::Expired)),
                "the sender hears that it expired, and the step runs on"
            );
            assert!(!ConversationRequestHook::staged(rx.as_ref()));
            assert_eq!(port.starts.load(Ordering::SeqCst), 0);
        }
    }
}

// ---- SEC-263-3: the writer lease is judged at the commit --------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_writer_evicted_while_its_release_waits_on_the_pairing_releases_nothing() {
    for (evicted, released) in [(false, true), (true, false)] {
        let authority = Authority::new();
        let (rx, _) = receiver(policy(&[(1, "allow", false)]), Arc::clone(&authority));
        assert!(accepted(
            &admit(&rx, arrival(1, "h1", DeliveryMode::Hold, "wait for me")).await
        ));
        let live = Arc::new(AtomicBool::new(true));
        if evicted {
            // The registry drops this writer (or a successor takes the lease) while the
            // release is inside its blocking pairing decision.
            authority.on_reads(vec![Some(Box::new({
                let live = Arc::clone(&live);
                move || live.store(false, Ordering::SeqCst)
            }))]);
        }
        let blocking = Arc::clone(&rx);
        let flag = Arc::clone(&live);
        let outcome = tokio::task::spawn_blocking(move || {
            blocking.decide_held_live(
                &key(1, "h1"),
                1,
                HeldDecision::Release,
                &WriterLease::authenticated(7),
                &|| flag.load(Ordering::SeqCst),
            )
        })
        .await
        .unwrap();
        if released {
            assert!(matches!(outcome, Ok(DecisionOutcome::Released { .. })));
        } else {
            assert_eq!(outcome, Err(DecisionError::WriterLeaseStale));
            assert!(matches!(
                receipt(&rx, &key(1, "h1")),
                Some(DeliveryReceipt::Held(_))
            ));
        }
    }
}

// ---- SEC-263-5: a card names a version that is never issued twice ------------------------

fn snapshot_generation(rx: &ConversationReceiver, k: &ItemKey) -> u64 {
    let handle = ReadHandle::authorize(ReadScope::Session, rx.incarnation());
    match rx.with_mailbox(|mailbox| mailbox.watch(&handle, None)) {
        WatchResult::Reset { snapshot, .. } => {
            snapshot
                .items
                .into_iter()
                .find(|held| {
                    held.item.message() == &k.message
                        && held.item.origin().principal().key() == k.principal
                })
                .expect("the item is held")
                .generation
        }
        other => panic!("a reset snapshot, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_card_cannot_release_the_text_that_took_its_message_id() {
    let authority = Authority::new();
    let (rx, clock) = receiver(policy(&[(1, "allow", false)]), authority);
    rx.with_mailbox(|mailbox| mailbox.set_writer_epoch(Some(1)));
    let mut first = arrival(1, "m1", DeliveryMode::Hold, "the original");
    first.valid_for_ms = 5_000;
    assert!(accepted(&admit(&rx, first).await));
    let card = snapshot_generation(&rx, &key(1, "m1"));

    // The held message expires unseen; its id becomes reusable and the same peer sends
    // fresh, different text under it.
    clock.advance(10_000);
    let now = rx.now_ms();
    rx.with_mailbox(|mailbox| mailbox.activate(Boundary::Idle, now, false));
    assert!(matches!(
        receipt(&rx, &key(1, "m1")),
        Some(DeliveryReceipt::Refused(RefusalReason::Expired))
    ));
    // A decided id stays fenced for twice the frame validity; past that it is reusable.
    clock.advance(130_000);
    assert!(accepted(
        &admit(&rx, arrival(1, "m1", DeliveryMode::Hold, "the replacement")).await
    ));
    let fresh = snapshot_generation(&rx, &key(1, "m1"));
    assert_ne!(card, fresh, "a version was issued twice");

    // The decision prepared against the original text refuses and releases nothing.
    let stale = rx.decide_held(
        &key(1, "m1"),
        card,
        HeldDecision::Release,
        &WriterLease::authenticated(1),
    );
    assert_eq!(
        stale,
        Err(DecisionError::StaleGeneration),
        "the replacement was decided by a card for the original"
    );
    assert!(matches!(
        receipt(&rx, &key(1, "m1")),
        Some(DeliveryReceipt::Held(_))
    ));
}
