//! Story 27.2, slice 2 (unit 2D): component proof that a complete group of owned-child
//! results is admitted, held, released, discarded, expired and woken as ONE unit.
//!
//! No network, no provider, no sleeps: the real receiver, mailbox and scheduler on an injected
//! clock, driven through public entries only (`submit_owned`, `schedule`, `take`,
//! `decide_held`, `close_session`/`open_session`, the staged-wake claim). The owning tab is a
//! scripted port (`Tab`) that does exactly what the turn port promises the scheduler: it
//! snapshots the staged claim, re-checks it under its own fence, lets typed input win, and
//! answers `true` only when it installed the wake's producer. The real `OwnedTabTurns` (2C)
//! has its own in-crate proof; this file proves the receiver side of that contract.
//!
//! The existing consumer contract
//! `conformance_26_3_delivery_seam::consumer_27_2_two_owned_child_queue_results_share_one_wake_and_one_charge`
//! is unchanged and stays in the `core` binary beside this file.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rustain::adapters::conversation::policy::{Accept, ConversationPolicy};
use rustain::adapters::conversation::receiver::{
    Admission, ConversationReceiver, LocalArrival, LocalIntent, SenderConsent, VerifiedArrival,
};
use rustain::adapters::conversation::scheduler::{
    ConversationScheduler, ConversationTurnPort, Ran, RunningTurn, StartOutcome,
};
use rustain::adapters::provider::request_evidence::Witness;
use rustain::adapters::rap::VerifiedPeerConsent;
use rustain::domain::models::PeerId;
use rustain::domain::models::conversation_delivery::{
    ConversationItem, DecisionError, DecisionOutcome, DeliveryIntent, DeliveryMode,
    DeliveryReceipt, DestinationBinding, GroupId, GroupMember, GroupOutcome, GroupSubmission,
    HeldDecision, HeldReason, ItemKey, ItemParts, LocalAuthor, LocalPrincipal, MessageId, Origin,
    OwnedGroup, Principal, PrincipalKey, QuotaScope, ReadHandle, ReadScope, RefusalReason,
    SendHandle, SessionIncarnation, SupervisorFact, ThreadId, VerifiedItem, WatchResult,
    WriterLease,
};
use rustain::domain::services::conversation_mailbox::{Boundary, Startup};
use rustain::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook;

const BOUND: Duration = Duration::from_secs(20);
/// The parent session this receiver serves, and the one principal of its owned children.
const HQ: &str = "hq";
/// The principal the receiver's session is bound to: what an owned group is addressed to.
const SESSION: &str = "session-aaaa";
const OWNED: &str = "owned-tab1";
const START_MS: u64 = 1_000;
const FAR_MS: u64 = 600_000;

fn inc(n: u8) -> SessionIncarnation {
    SessionIncarnation::from_bytes([n; 16])
}
fn local(name: &str) -> LocalPrincipal {
    LocalPrincipal::parse(name).expect("local principal")
}
fn m(id: &str) -> MessageId {
    MessageId::parse(id).expect("message id")
}
fn pid(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).expect("peer id")
}
fn owned_key(id: &str) -> ItemKey {
    ItemKey {
        principal: PrincipalKey::Local(local(OWNED)),
        message: m(id),
    }
}

fn destination(incarnation: SessionIncarnation) -> DestinationBinding {
    DestinationBinding {
        principal: Principal::Local(local(SESSION)),
        incarnation,
        grant: None,
    }
}

fn policy(extra: &str, allowed_peers: &[u8]) -> ConversationPolicy {
    let mut text = format!("[tools.config.conversation]\nenabled = true\n{extra}\n");
    for n in allowed_peers {
        text.push_str(&format!(
            "[tools.config.conversation.peers.{}]\naccept = \"allow\"\n",
            pid(*n).as_str()
        ));
    }
    let value: toml::Value = toml::from_str(&text).expect("policy toml");
    ConversationPolicy::from_tools_config(value.get("tools").and_then(|t| t.get("config")))
        .expect("policy")
}

struct Allow;

#[async_trait]
impl SenderConsent for Allow {
    async fn conversation_consent(
        &self,
        _: &PeerId,
        _: &str,
    ) -> Result<VerifiedPeerConsent, String> {
        Ok(VerifiedPeerConsent::Accept)
    }
}

// ---- the clock, the owning tab and the receiver ---------------------------------------------

#[derive(Clone)]
struct Clock(Arc<AtomicU64>);

impl Clock {
    fn advance(&self, ms: u64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
}

type Hook = Box<dyn Fn() + Send + Sync>;

/// The owning tab as the scheduler sees it. It never starts a turn on its own authority:
/// it follows the contract of `OwnedTabTurns::start_turn`.
struct Tab {
    rx: Arc<ConversationReceiver>,
    /// A turn is running in the tab (typed or wake).
    busy: AtomicBool,
    /// The operator has typed input waiting: it wins, the wake is not started.
    typed: AtomicBool,
    starts: AtomicUsize,
    /// Every claim the port snapshotted, in order.
    claims: parking_lot::Mutex<Vec<(PrincipalKey, u64, SessionIncarnation)>>,
    /// Runs between the claim snapshot and the fenced re-check: the window in which the
    /// session can be replaced or the staged wake withdrawn.
    in_window: parking_lot::Mutex<Option<Hook>>,
}

impl Tab {
    fn finish(&self) {
        self.busy.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl ConversationTurnPort for Tab {
    fn idle(&self) -> bool {
        !self.busy.load(Ordering::SeqCst)
    }

    async fn running_turn(&self) -> Option<RunningTurn> {
        self.busy.load(Ordering::SeqCst).then(|| RunningTurn {
            generation: 1,
            token: None,
        })
    }

    async fn turn_ended(&self, _generation: u64) -> bool {
        true
    }

    async fn start_turn(&self) -> bool {
        self.start_turn_outcome().await == StartOutcome::Started
    }

    async fn start_turn_outcome(&self) -> StartOutcome {
        // The claim is read once, atomically: principal, wake id and incarnation together.
        let Some((principal, wake, incarnation)) = self.rx.staged_wake_claim() else {
            return StartOutcome::Gone;
        };
        self.claims
            .lock()
            .push((principal.clone(), wake, incarnation));
        if let Some(hook) = self.in_window.lock().as_ref() {
            hook();
        }
        // Typed input wins; nothing else is debited for losing.
        if self.typed.load(Ordering::SeqCst) {
            return StartOutcome::Busy;
        }
        // The fenced re-check: only the very claim that was snapshotted may start.
        if !self.rx.staged_wake_for(&principal, wake, incarnation) {
            return StartOutcome::Gone;
        }
        self.busy.store(true, Ordering::SeqCst);
        self.starts.fetch_add(1, Ordering::SeqCst);
        StartOutcome::Started
    }
}

struct Rig {
    rx: Arc<ConversationReceiver>,
    clock: Clock,
    tab: Arc<Tab>,
    scheduler: ConversationScheduler,
}

impl Rig {
    fn new(extra: &str, allowed_peers: &[u8]) -> Self {
        let now = Arc::new(AtomicU64::new(START_MS));
        let reader = Arc::clone(&now);
        let rx = Arc::new(ConversationReceiver::new(
            local(HQ),
            inc(1),
            policy(extra, allowed_peers),
            Startup::ProvenFresh,
            Arc::new(move || reader.load(Ordering::SeqCst)),
            crate::common::conversation_grants::Grants::new(),
        ));
        rx.with_mailbox(|mailbox| mailbox.set_writer_epoch(Some(1)));
        assert!(rx.bind_session(local(SESSION)));
        let tab = Arc::new(Tab {
            rx: Arc::clone(&rx),
            busy: AtomicBool::new(false),
            typed: AtomicBool::new(false),
            starts: AtomicUsize::new(0),
            claims: parking_lot::Mutex::new(Vec::new()),
            in_window: parking_lot::Mutex::new(None),
        });
        let scheduler = ConversationScheduler::new(
            Arc::clone(&rx),
            tab.clone() as Arc<dyn ConversationTurnPort>,
        )
        .with_cleanup_bound(Duration::from_millis(300));
        Self {
            rx,
            clock: Clock(now),
            tab,
            scheduler,
        }
    }

    async fn run(&self, boundary: Boundary) -> Ran {
        tokio::time::timeout(BOUND, self.scheduler.run(boundary))
            .await
            .expect("a scheduling run is bounded")
    }

    fn handle(&self) -> SendHandle {
        SendHandle::authorize(destination(self.rx.incarnation()))
    }

    fn receipt(&self, id: &str) -> Option<DeliveryReceipt> {
        self.rx
            .with_mailbox(|mailbox| mailbox.receipt_of(&owned_key(id)))
    }

    fn generation(&self, id: &str) -> u64 {
        self.rx.with_mailbox(|mailbox| {
            let handle = ReadHandle::authorize(ReadScope::Session, mailbox.incarnation());
            let WatchResult::Reset { snapshot, .. } = mailbox.watch(&handle, None) else {
                panic!("no cursor resets");
            };
            snapshot
                .items
                .iter()
                .find(|item| item.item.message() == &m(id))
                .map(|item| item.generation)
                .expect("item retained")
        })
    }

    fn submit(&self, group: OwnedGroup) -> GroupSubmission {
        self.rx
            .submit_owned(&self.handle(), group)
            .expect("the group reached the receiver")
    }

    /// Start the wake for whatever is eligible, ride its one request and finish the turn:
    /// the block the model read, or `None` when no turn started.
    async fn wake(&self, boundary: Boundary) -> Option<String> {
        let ran = self.run(boundary).await;
        if !ran.started {
            return None;
        }
        let injection = self
            .rx
            .take(true)
            .expect("the staged block rides the first request");
        self.rx.witness(injection.id, Witness::Written);
        self.rx.settled(injection.id, Witness::Accepted);
        self.tab.finish();
        Some(injection.block)
    }

    fn decide(
        &self,
        id: &str,
        generation: u64,
        decision: HeldDecision,
    ) -> Result<DecisionOutcome, DecisionError> {
        self.rx.decide_held(
            &owned_key(id),
            generation,
            decision,
            &WriterLease::authenticated(1),
        )
    }
}

// ---- builders ---------------------------------------------------------------------------------

struct Member<'a> {
    child: &'a str,
    id: &'a str,
    horizon_ms: u64,
}

fn m_at<'a>(child: &'a str, id: &'a str) -> Member<'a> {
    Member {
        child,
        id,
        horizon_ms: START_MS + FAR_MS,
    }
}

fn result_item(dest: &DestinationBinding, member: &Member<'_>) -> GroupMember {
    let item = ConversationItem::new(ItemParts {
        intent: DeliveryIntent::Text,
        thread: ThreadId::parse("main").expect("thread"),
        message: m(member.id),
        mode: DeliveryMode::Queue,
        origin: Origin::local(
            LocalAuthor::OwnedChild(member.child.to_owned()),
            local(OWNED),
        ),
        source_incarnation: dest.incarnation,
        destination: dest.clone(),
        body: format!("result of {} ({})", member.child, member.id),
    })
    .expect("item");
    GroupMember::Item(VerifiedItem {
        item,
        valid_until_ms: member.horizon_ms,
    })
}

fn group_for(incarnation: SessionIncarnation, id: &str, members: &[Member<'_>]) -> OwnedGroup {
    let dest = destination(incarnation);
    OwnedGroup::new(
        GroupId::parse(id).expect("group id"),
        dest.clone(),
        local(OWNED),
        "lineage-1".to_owned(),
        members
            .iter()
            .map(|member| result_item(&dest, member))
            .collect(),
    )
    .expect("a well-formed group")
}

fn group(rig: &Rig, id: &str, members: &[Member<'_>]) -> OwnedGroup {
    group_for(rig.rx.incarnation(), id, members)
}

fn ids<'a>(members: &'a [Member<'_>]) -> Vec<&'a str> {
    members.iter().map(|member| member.id).collect()
}

fn queued(rig: &Rig, members: &[Member<'_>]) -> bool {
    members
        .iter()
        .all(|member| rig.receipt(member.id) == Some(DeliveryReceipt::Queued))
}

fn held_reason(rig: &Rig, id: &str) -> Option<HeldReason> {
    match rig.receipt(id) {
        Some(DeliveryReceipt::Held(reason)) => Some(reason),
        _ => None,
    }
}

/// The wake limit that holds every member of a group, or a failure naming the members that
/// were not held beside the others.
fn held_by_wake_limit(rig: &Rig, members: &[Member<'_>]) -> (QuotaScope, u32) {
    let mut seen = Vec::new();
    for member in members {
        let Some(HeldReason::WakeLimit { scope, limit, .. }) = held_reason(rig, member.id) else {
            panic!(
                "{} is not held by a wake limit: {:?}",
                member.id,
                rig.receipt(member.id)
            );
        };
        seen.push((scope, limit));
    }
    assert!(
        seen.windows(2).all(|pair| pair[0] == pair[1]),
        "one scope for the group: {seen:?}"
    );
    seen[0]
}

fn position(block: &str, needle: &str) -> usize {
    block
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} is in the block:\n{block}"))
}

// ---- atomic submit ----------------------------------------------------------------------------

#[tokio::test]
async fn a_group_is_admitted_or_refused_whole_never_in_part() {
    let rig = Rig::new("", &[]);
    let fine = [
        m_at("child-a", "a1"),
        m_at("child-b", "a2"),
        m_at("child-c", "a3"),
    ];

    // One member already past its horizon: the whole group is refused, none is queued.
    let expired = [
        m_at("child-a", "e1"),
        Member {
            child: "child-b",
            id: "e2",
            horizon_ms: START_MS,
        },
        m_at("child-c", "e3"),
    ];
    let refused = rig.submit(group(&rig, "g-expired", &expired));
    assert_eq!(
        refused.outcome,
        GroupOutcome::Refused(RefusalReason::Expired)
    );
    assert!(
        refused
            .items
            .iter()
            .all(|(_, r)| matches!(r, DeliveryReceipt::Refused(_)))
    );
    assert_eq!(
        refused.items.len(),
        3,
        "every item of the group has its own answer"
    );
    for id in ids(&expired) {
        assert_ne!(
            rig.receipt(id),
            Some(DeliveryReceipt::Queued),
            "{id} must not be queued beside a refused sibling"
        );
    }
    assert!(
        rig.wake(Boundary::Idle).await.is_none(),
        "a refused group wakes nothing"
    );

    // The same group addressed to an incarnation that is gone: refused whole.
    let stale = SendHandle::authorize(destination(inc(9)));
    if let Ok(submission) = rig
        .rx
        .submit_owned(&stale, group_for(inc(9), "g-stale", &fine))
    {
        assert_eq!(
            submission.outcome,
            GroupOutcome::Refused(RefusalReason::StaleIncarnation)
        );
    }
    assert!(!queued(&rig, &fine), "no member of a stale group is queued");

    // More items than one wake can carry: refused whole, not split across two wakes.
    let names: Vec<String> = (0..9).map(|n| format!("big{n}")).collect();
    let too_many: Vec<Member<'_>> = names.iter().map(|name| m_at("child-a", name)).collect();
    let big = rig.submit(group(&rig, "g-big", &too_many));
    assert_eq!(
        big.outcome,
        GroupOutcome::Refused(RefusalReason::MailboxFull)
    );
    assert!(
        too_many
            .iter()
            .all(|member| rig.receipt(member.id) != Some(DeliveryReceipt::Queued))
    );

    // Positive control: the intact group is queued, every item alike.
    let ok = rig.submit(group(&rig, "g-ok", &fine));
    assert_eq!(ok.outcome, GroupOutcome::Queued);
    assert_eq!(
        ok.items
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ids(&fine),
        "answered in declared order"
    );
    assert!(queued(&rig, &fine));
}

#[tokio::test]
async fn a_resubmitted_group_is_a_duplicate_and_a_reused_id_with_other_content_is_a_conflict() {
    let rig = Rig::new("", &[]);
    let members = [m_at("child-a", "d1"), m_at("child-b", "d2")];
    let first = rig.submit(group(&rig, "g-dup", &members));
    assert_eq!(first.outcome, GroupOutcome::Queued);

    // The same signed group again: nothing is scheduled or charged twice, the receipts stand.
    let again = rig.submit(group(&rig, "g-dup", &members));
    assert_eq!(again.items, first.items);

    // Same id, different content: refused whole, the original untouched.
    let other = [m_at("child-a", "d1"), m_at("child-z", "d9")];
    let conflict = rig.submit(group(&rig, "g-dup", &other));
    assert_eq!(
        conflict.outcome,
        GroupOutcome::Refused(RefusalReason::ConflictingReuse)
    );
    assert_eq!(
        rig.receipt("d9"),
        None,
        "no member of the conflicting group exists"
    );
    assert!(queued(&rig, &members), "the original group is untouched");

    let block = rig.wake(Boundary::Idle).await.expect("one wake");
    assert_eq!(block.matches("result of child-a").count(), 1);
    assert!(!block.contains("child-z"));
    assert!(
        rig.wake(Boundary::TurnEnd).await.is_none(),
        "the duplicate and the conflict queued nothing a second wake could carry"
    );
}

// ---- one wake, both meters charged once --------------------------------------------------------

#[tokio::test]
async fn a_group_wakes_once_in_declared_order_and_charges_the_principal_meter_once() {
    // Three wakes allowed per principal: a group of three results is ONE of them.
    let rig = Rig::new("peer_wakes = 3", &[]);
    let first = [
        m_at("child-a", "p1"),
        m_at("child-b", "p2"),
        m_at("child-c", "p3"),
    ];
    assert_eq!(
        rig.submit(group(&rig, "g1", &first)).outcome,
        GroupOutcome::Queued
    );

    let block = rig.wake(Boundary::Idle).await.expect("the group's wake");
    assert!(position(&block, "child-a (owned child)") < position(&block, "child-b (owned child)"));
    assert!(position(&block, "child-b (owned child)") < position(&block, "child-c (owned child)"));
    for id in ids(&first) {
        assert_eq!(rig.receipt(id), Some(DeliveryReceipt::Admitted), "{id}");
    }

    // Two more whole groups fit the allowance of three; a member count is not a charge.
    for (group_id, prefix) in [("g2", "q"), ("g3", "r")] {
        let names = [
            format!("{prefix}1"),
            format!("{prefix}2"),
            format!("{prefix}3"),
        ];
        let members = [
            m_at("child-a", &names[0]),
            m_at("child-b", &names[1]),
            m_at("child-c", &names[2]),
        ];
        rig.submit(group(&rig, group_id, &members));
        assert!(
            rig.wake(Boundary::TurnEnd).await.is_some(),
            "{group_id} woke"
        );
    }
    // The fourth is held whole, naming the principal's limit, and starts no turn.
    let over = [m_at("child-a", "s1"), m_at("child-b", "s2")];
    rig.submit(group(&rig, "g4", &over));
    let ran = rig.run(Boundary::TurnEnd).await;
    assert!(!ran.started);
    assert_eq!(
        ran.held,
        over.len(),
        "the whole group is held, not a part of it"
    );
    assert_eq!(held_by_wake_limit(&rig, &over), (QuotaScope::Peer, 3));
}

#[tokio::test]
async fn a_group_also_spends_one_session_wake_beside_a_peers_wake() {
    // The session allows two automatic wakes in all: the group takes one, a paired peer's
    // item the other, so the next group is held by the SESSION scope, not the principal's.
    let rig = Rig::new("session_wakes = 2", &[1]);
    let first = [
        m_at("child-a", "k1"),
        m_at("child-b", "k2"),
        m_at("child-c", "k3"),
    ];
    rig.submit(group(&rig, "g1", &first));
    assert!(rig.wake(Boundary::Idle).await.is_some());

    let peer = peer_arrival(1, "peer-1", "hello from the peer");
    assert!(matches!(
        tokio::time::timeout(BOUND, rig.rx.admit(&Allow, peer))
            .await
            .expect("bounded"),
        Admission::Decided(_)
    ));
    let peer_block = rig.wake(Boundary::TurnEnd).await.expect("the peer's wake");
    assert!(peer_block.contains("peer1 (peer, unverified)"));

    let second = [m_at("child-a", "k4"), m_at("child-b", "k5")];
    rig.submit(group(&rig, "g2", &second));
    let ran = rig.run(Boundary::TurnEnd).await;
    assert!(!ran.started);
    assert_eq!(ran.held, second.len());
    assert_eq!(held_by_wake_limit(&rig, &second), (QuotaScope::Session, 2));
}

fn peer_arrival(n: u8, id: &str, body: &str) -> VerifiedArrival {
    VerifiedArrival {
        peer: pid(n),
        alias: format!("peer{n}"),
        pair_generation: 1,
        intent: DeliveryIntent::Text,
        thread: ThreadId::parse("main").expect("thread"),
        message: m(id),
        mode: DeliveryMode::Queue,
        source_incarnation: inc(10 + n),
        destination_incarnation: inc(1),
        grant: crate::common::conversation_grants::grant("g1"),
        body: body.to_owned(),
        valid_for_ms: FAR_MS,
        arrived: std::time::Instant::now(),
    }
}

fn session_arrival(id: &str, body: &str) -> LocalArrival {
    LocalArrival {
        source: local("session-bbbb"),
        display_id: "other-session".to_owned(),
        thread: ThreadId::parse("main").expect("thread"),
        message: m(id),
        mode: DeliveryMode::Queue,
        source_incarnation: inc(30),
        destination_incarnation: inc(1),
        body: body.to_owned(),
        lifetime_ms: FAR_MS,
        arrived: std::time::Instant::now(),
        intent: LocalIntent::Text,
    }
}

// ---- two groups never share a call ------------------------------------------------------------

#[tokio::test]
async fn two_groups_never_ride_one_wake_and_a_group_never_absorbs_a_loose_result() {
    let rig = Rig::new("", &[]);
    let one = [m_at("child-a", "w1"), m_at("child-b", "w2")];
    let two = [m_at("child-c", "w3"), m_at("child-d", "w4")];
    assert_eq!(
        rig.submit(group(&rig, "g1", &one)).outcome,
        GroupOutcome::Queued
    );
    assert_eq!(
        rig.submit(group(&rig, "g2", &two)).outcome,
        GroupOutcome::Queued
    );

    let first = rig
        .wake(Boundary::Idle)
        .await
        .expect("the first group's wake");
    assert!(first.contains("child-a") && first.contains("child-b"));
    assert!(
        !first.contains("child-c") && !first.contains("child-d"),
        "the second group is not in the first group's request:\n{first}"
    );
    assert!(queued(&rig, &two), "the second group still waits, whole");

    let second = rig
        .wake(Boundary::TurnEnd)
        .await
        .expect("the second group's own wake");
    assert!(second.contains("child-c") && second.contains("child-d"));
    assert!(!second.contains("child-a") && !second.contains("child-b"));
}

#[tokio::test]
async fn a_group_beside_a_peers_and_a_sessions_item_keeps_its_own_author_label() {
    let rig = Rig::new("", &[1]);
    let _ = rig.rx.set_session_policy(Accept::Allow);
    assert!(matches!(
        tokio::time::timeout(
            BOUND,
            rig.rx
                .admit(&Allow, peer_arrival(1, "peer-1", "from the peer"))
        )
        .await
        .expect("bounded"),
        Admission::Decided(_)
    ));
    assert!(matches!(
        rig.rx
            .admit_local(session_arrival("sess-1", "from the other session")),
        Admission::Decided(_)
    ));
    let members = [m_at("child-a", "l1"), m_at("child-b", "l2")];
    assert_eq!(
        rig.submit(group(&rig, "g1", &members)).outcome,
        GroupOutcome::Queued
    );

    // Three authors, three separate wakes in arrival order: each request names only its own.
    let mut blocks = Vec::new();
    let mut boundary = Boundary::Idle;
    while let Some(block) = rig.wake(boundary).await {
        blocks.push(block);
        boundary = Boundary::TurnEnd;
    }
    assert_eq!(
        blocks.len(),
        3,
        "peer, session and group are separate calls: {blocks:?}"
    );
    let group_block = blocks
        .iter()
        .find(|block| block.contains("child-a"))
        .expect("the group's block");
    assert!(group_block.contains("child-a (owned child)"));
    assert!(group_block.contains("child-b (owned child)"));
    assert!(!group_block.contains("peer1 (peer, unverified)"));
    assert!(!group_block.contains("other-session"));
    for block in blocks.iter().filter(|block| !block.contains("child-a")) {
        assert!(
            !block.contains("(owned child)"),
            "no owned-child label on another author:\n{block}"
        );
    }
    let peer_block = blocks
        .iter()
        .find(|b| b.contains("from the peer"))
        .expect("peer block");
    assert!(peer_block.contains("peer1 (peer, unverified)"));
    let session_block = blocks
        .iter()
        .find(|b| b.contains("from the other session"))
        .expect("session block");
    assert!(session_block.contains("other-session"));
}

// ---- hold, release, discard ---------------------------------------------------------------------

/// A rig whose one principal has no automatic wake left, with `members` held as one group.
async fn held_group(rig: &Rig, members: &[Member<'_>]) {
    let used = [m_at("child-x", "u1")];
    rig.submit(group(rig, "g-used", &used));
    assert!(
        rig.wake(Boundary::Idle).await.is_some(),
        "the principal's one wake is spent"
    );
    rig.submit(group(rig, "g-held", members));
    let ran = rig.run(Boundary::TurnEnd).await;
    assert!(!ran.started, "{ran:?}");
    assert_eq!(ran.held, members.len(), "the whole group is held");
    held_by_wake_limit(rig, members);
}

#[tokio::test]
async fn a_held_group_starts_only_when_every_member_is_released_and_then_without_a_charge() {
    let rig = Rig::new("peer_wakes = 1", &[]);
    let members = [
        m_at("child-a", "h1"),
        m_at("child-b", "h2"),
        m_at("child-c", "h3"),
    ];
    held_group(&rig, &members).await;

    // A release of part of a group starts nothing and leaves every member held.
    for id in ["h2", "h1"] {
        let outcome = rig.decide(id, rig.generation(id), HeldDecision::Release);
        assert!(
            matches!(outcome, Ok(DecisionOutcome::Released { .. })),
            "{outcome:?}"
        );
        assert!(
            rig.wake(Boundary::TurnEnd).await.is_none(),
            "{id} alone does not start the group"
        );
        assert!(
            held_reason(&rig, id).is_some(),
            "{id} stays held until its group is complete"
        );
    }
    assert!(
        held_reason(&rig, "h3").is_some(),
        "the unreleased member is still held"
    );

    // The last release starts the whole group although the principal's meter is spent.
    let last = rig.decide("h3", rig.generation("h3"), HeldDecision::Release);
    assert!(
        matches!(last, Ok(DecisionOutcome::Released { .. })),
        "{last:?}"
    );
    let block = rig
        .wake(Boundary::TurnEnd)
        .await
        .expect("a human release is not an automatic wake: no allowance is needed");
    assert!(position(&block, "child-a") < position(&block, "child-b"));
    assert!(position(&block, "child-b") < position(&block, "child-c"));
    for id in ids(&members) {
        assert_eq!(
            rig.receipt(id),
            Some(DeliveryReceipt::Admitted),
            "{id} was released with its group"
        );
    }
}

#[tokio::test]
async fn discarding_one_member_retires_the_whole_held_group_and_never_wakes_a_sibling_later() {
    let rig = Rig::new("peer_wakes = 1", &[]);
    let members = [
        m_at("child-a", "x1"),
        m_at("child-b", "x2"),
        m_at("child-c", "x3"),
    ];
    held_group(&rig, &members).await;
    let generation = rig.generation("x2");

    assert!(matches!(
        rig.decide("x2", generation, HeldDecision::Discard),
        Ok(DecisionOutcome::Discarded)
    ));
    assert_eq!(
        rig.receipt("x2"),
        Some(DeliveryReceipt::Refused(RefusalReason::WriterDiscarded)),
        "the selected member is the writer's discard"
    );
    for id in ["x1", "x3"] {
        assert_eq!(
            rig.receipt(id),
            Some(DeliveryReceipt::Refused(RefusalReason::GroupRetired)),
            "{id} is retired before admission, a distinct reason from a discard"
        );
    }
    // No turn, now or after the window: the siblings can never wake.
    assert!(rig.wake(Boundary::Idle).await.is_none());
    rig.clock.advance(61_000);
    assert!(rig.wake(Boundary::TurnEnd).await.is_none(), "no late wake");

    // A decision prepared against the discarded state is stale, and so is a second release.
    assert!(
        rig.decide("x1", generation, HeldDecision::Release).is_err(),
        "a stale release fails"
    );
}

#[tokio::test]
async fn a_release_decided_against_a_changed_group_is_refused_as_stale() {
    let rig = Rig::new("peer_wakes = 1", &[]);
    let members = [m_at("child-a", "y1"), m_at("child-b", "y2")];
    held_group(&rig, &members).await;
    let generation = rig.generation("y1");
    assert!(rig.decide("y1", generation, HeldDecision::Release).is_ok());
    assert_eq!(
        rig.decide("y1", generation, HeldDecision::Release),
        Err(DecisionError::StaleGeneration),
        "the same generation cannot decide twice"
    );
    assert_eq!(
        rig.rx.decide_held(
            &owned_key("y2"),
            rig.generation("y2"),
            HeldDecision::Release,
            &WriterLease::authenticated(99),
        ),
        Err(DecisionError::WriterLeaseStale),
        "only the current writer decides"
    );
}

// ---- expiry, replacement --------------------------------------------------------------------------

#[tokio::test]
async fn a_group_expires_as_a_whole_when_its_first_member_runs_out() {
    let rig = Rig::new("peer_wakes = 1", &[]);
    let members = [
        Member {
            child: "child-a",
            id: "z1",
            horizon_ms: START_MS + 10_000,
        },
        m_at("child-b", "z2"),
        m_at("child-c", "z3"),
    ];
    held_group(&rig, &members).await;
    assert_eq!(
        rig.rx.next_deadline_ms(),
        Some(START_MS + 10_000),
        "the group's horizon is its earliest member's"
    );

    rig.clock.advance(11_000);
    assert!(
        rig.wake(Boundary::Idle).await.is_none(),
        "an expired group wakes nothing"
    );
    assert_eq!(
        rig.receipt("z1"),
        Some(DeliveryReceipt::Refused(RefusalReason::Expired))
    );
    for id in ["z2", "z3"] {
        assert_eq!(
            rig.receipt(id),
            Some(DeliveryReceipt::Refused(RefusalReason::GroupRetired)),
            "{id} is retired with its expired sibling, not left holding and not called expired"
        );
    }
}

#[tokio::test]
async fn replacing_the_session_retires_every_member_and_a_claim_staged_before_is_stale() {
    let rig = Rig::new("", &[]);
    let members = [m_at("child-a", "r1"), m_at("child-b", "r2")];
    assert_eq!(
        rig.submit(group(&rig, "g1", &members)).outcome,
        GroupOutcome::Queued
    );

    // Stage the wake and read its claim, exactly as the port does.
    let _ = rig.rx.schedule(Boundary::Idle, None);
    let (principal, wake, incarnation) = rig.rx.staged_wake_claim().expect("a staged wake");
    assert_eq!(principal, PrincipalKey::Local(local(OWNED)));
    assert!(rig.rx.staged_wake_for(&principal, wake, incarnation));

    // The session is replaced (/clear): both members go together, as stale.
    rig.rx.close_session();
    rig.rx
        .open_session(inc(2))
        .expect("a new incarnation opens");
    assert!(
        !rig.rx.staged_wake_for(&principal, wake, incarnation),
        "the claim is stale"
    );
    assert_eq!(rig.rx.staged_wake_claim(), None);
    for id in ids(&members) {
        assert!(
            matches!(
                rig.receipt(id),
                None | Some(DeliveryReceipt::Refused(RefusalReason::StaleIncarnation))
            ),
            "{id}: {:?}",
            rig.receipt(id)
        );
    }
    let retired = rig.rx.take_retired();
    assert_eq!(
        retired.len(),
        2,
        "the publisher learns of both members: {retired:?}"
    );

    // The old handle and the old incarnation can neither submit nor wake anything.
    let late = rig.rx.submit_owned(
        &SendHandle::authorize(destination(inc(1))),
        group_for(inc(1), "g-late", &members),
    );
    if let Ok(submission) = late {
        assert_eq!(
            submission.outcome,
            GroupOutcome::Refused(RefusalReason::StaleIncarnation)
        );
    }
    assert!(rig.wake(Boundary::Idle).await.is_none());
}

// ---- the port: acknowledgement, stale claim, typed input ------------------------------------------

#[tokio::test]
async fn the_scheduler_reports_a_started_turn_only_when_the_port_installed_it() {
    let rig = Rig::new("", &[]);
    let members = [m_at("child-a", "t1"), m_at("child-b", "t2")];
    assert_eq!(
        rig.submit(group(&rig, "g1", &members)).outcome,
        GroupOutcome::Queued
    );

    let ran = rig.run(Boundary::Idle).await;
    assert!(ran.started, "the port acknowledged: {ran:?}");
    assert_eq!(rig.tab.starts.load(Ordering::SeqCst), 1);
    let claims = rig.tab.claims.lock().clone();
    assert_eq!(claims.len(), 1, "one claim snapshot for one start");
    assert_eq!(claims[0].0, PrincipalKey::Local(local(OWNED)));
    assert_eq!(claims[0].2, rig.rx.incarnation());
    // Nothing is admitted by the start itself: only the request's evidence admits.
    for id in ids(&members) {
        assert_ne!(rig.receipt(id), Some(DeliveryReceipt::Admitted), "{id}");
    }
    let injection = rig
        .rx
        .take(true)
        .expect("the started turn's first request carries the group");
    assert!(injection.block.contains("child-a") && injection.block.contains("child-b"));
    rig.rx.witness(injection.id, Witness::Written);
    rig.rx.settled(injection.id, Witness::Accepted);
    for id in ids(&members) {
        assert_eq!(rig.receipt(id), Some(DeliveryReceipt::Admitted), "{id}");
    }
}

#[tokio::test]
async fn a_claim_that_went_stale_before_installation_starts_nothing_and_retires_the_group_whole() {
    let rig = Rig::new("", &[]);
    let members = [m_at("child-a", "c1"), m_at("child-b", "c2")];
    assert_eq!(
        rig.submit(group(&rig, "g1", &members)).outcome,
        GroupOutcome::Queued
    );

    // Between the claim and the fenced check the session is replaced.
    let replaced = Arc::clone(&rig.rx);
    *rig.tab.in_window.lock() = Some(Box::new(move || {
        replaced.close_session();
        replaced.open_session(inc(2)).expect("a new incarnation");
    }));
    let ran = rig.run(Boundary::Idle).await;
    assert!(!ran.started, "a stale claim is not started: {ran:?}");
    assert_eq!(rig.tab.starts.load(Ordering::SeqCst), 0);
    assert!(
        rig.rx.take(true).is_none(),
        "nothing of the old group is left to take"
    );
    for id in ids(&members) {
        assert!(
            matches!(rig.receipt(id), None | Some(DeliveryReceipt::Refused(_))),
            "{id} is retired with its group: {:?}",
            rig.receipt(id)
        );
        assert_ne!(rig.receipt(id), Some(DeliveryReceipt::Admitted));
    }

    // A group of the new incarnation starts normally: the replacement is not wedged.
    *rig.tab.in_window.lock() = None;
    let fresh = [m_at("child-a", "c3"), m_at("child-b", "c4")];
    let submission = rig.submit(group(&rig, "g2", &fresh));
    assert_eq!(submission.outcome, GroupOutcome::Queued);
    assert!(rig.wake(Boundary::Idle).await.is_some());
}

#[tokio::test]
async fn a_group_arriving_during_a_typed_turn_waits_uncharged_and_wakes_once_after_it() {
    let rig = Rig::new("peer_wakes = 2", &[]);
    let members = [
        m_at("child-a", "ty1"),
        m_at("child-b", "ty2"),
        m_at("child-c", "ty3"),
    ];
    rig.submit(group(&rig, "g1", &members));

    // A typed turn is running: the group never rides its steps and costs nothing waiting.
    rig.tab.busy.store(true, Ordering::SeqCst);
    assert!(
        !rig.run(Boundary::Idle).await.started,
        "no start inside the typed turn"
    );
    assert!(
        rig.rx.take(true).is_none(),
        "a queued group never joins a busy turn's request"
    );
    assert!(queued(&rig, &members), "waiting, whole");

    // At the turn's end it starts once. Had the wait been charged, the allowance of two
    // would be spent before the second group below, which then could not wake.
    rig.tab.finish();
    assert!(rig.wake(Boundary::TurnEnd).await.is_some());
    rig.submit(group(
        &rig,
        "g2",
        &[m_at("child-a", "ty4"), m_at("child-b", "ty5")],
    ));
    assert!(
        rig.wake(Boundary::TurnEnd).await.is_some(),
        "the second of two allowed wakes"
    );
    let third = [m_at("child-a", "ty6")];
    rig.submit(group(&rig, "g3", &third));
    assert!(
        !rig.run(Boundary::TurnEnd).await.started,
        "exactly two charges were taken"
    );
    held_by_wake_limit(&rig, &third);
}

#[tokio::test]
async fn a_group_that_loses_the_start_to_typed_input_keeps_its_place_and_its_one_charge() {
    // Two automatic wakes per principal. If losing the race were charged, or the restart
    // charged again, the second group below could not wake; if the group were dropped
    // or refused there would be nothing to restart.
    let rig = Rig::new("peer_wakes = 2", &[]);
    let lost = [
        m_at("child-a", "ty7"),
        m_at("child-b", "ty8"),
        m_at("child-c", "ty9"),
    ];
    rig.submit(group(&rig, "g1", &lost));
    rig.tab.typed.store(true, Ordering::SeqCst);

    let ran = rig.run(Boundary::Idle).await;
    assert!(
        !ran.started && ran.requeued,
        "the port said busy, the group went back: {ran:?}"
    );
    assert_eq!(rig.tab.starts.load(Ordering::SeqCst), 0);
    assert_eq!(rig.rx.staged_wake_claim(), None, "its claim is withdrawn");
    assert!(
        rig.rx.take(true).is_none(),
        "nothing stays staged for a turn that never started"
    );
    assert!(
        queued(&rig, &lost),
        "the group is neither refused nor lost: every member is queued, whole: {:?}",
        ids(&lost)
            .iter()
            .map(|id| rig.receipt(id))
            .collect::<Vec<_>>()
    );

    // The typed turn runs and ends; the group starts at the next eligible new turn.
    rig.tab.typed.store(false, Ordering::SeqCst);
    rig.tab.busy.store(true, Ordering::SeqCst);
    assert!(
        !rig.run(Boundary::StepResult).await.started,
        "never inside the typed turn"
    );
    rig.tab.finish();
    let block = rig
        .wake(Boundary::TurnEnd)
        .await
        .expect("the restarted group");
    assert!(position(&block, "child-a") < position(&block, "child-b"));
    assert!(position(&block, "child-b") < position(&block, "child-c"));
    for id in ids(&lost) {
        assert_eq!(rig.receipt(id), Some(DeliveryReceipt::Admitted), "{id}");
    }

    // Exactly one charge was taken for it: the second of two wakes still fits, the third
    // is held.
    rig.submit(group(&rig, "g2", &[m_at("child-a", "ty10")]));
    assert!(
        rig.wake(Boundary::TurnEnd).await.is_some(),
        "the second allowed wake"
    );
    let third = [m_at("child-a", "ty11")];
    rig.submit(group(&rig, "g3", &third));
    assert!(!rig.run(Boundary::TurnEnd).await.started);
    held_by_wake_limit(&rig, &third);
}

#[tokio::test]
async fn a_group_waiting_after_a_lost_start_still_runs_out_with_its_horizon() {
    let rig = Rig::new("", &[]);
    let members = [
        Member {
            child: "child-a",
            id: "lh1",
            horizon_ms: START_MS + 10_000,
        },
        m_at("child-b", "lh2"),
    ];
    rig.submit(group(&rig, "g1", &members));
    rig.tab.typed.store(true, Ordering::SeqCst);
    assert!(!rig.run(Boundary::Idle).await.started);
    assert!(queued(&rig, &members));

    rig.clock.advance(11_000);
    rig.tab.typed.store(false, Ordering::SeqCst);
    assert!(
        rig.wake(Boundary::TurnEnd).await.is_none(),
        "an expired group does not start"
    );
    assert_eq!(
        rig.receipt("lh1"),
        Some(DeliveryReceipt::Refused(RefusalReason::Expired))
    );
    assert_eq!(
        rig.receipt("lh2"),
        Some(DeliveryReceipt::Refused(RefusalReason::GroupRetired))
    );
}

// ---- capacity -------------------------------------------------------------------------------------

#[tokio::test]
async fn a_group_that_does_not_fit_is_refused_whole_and_no_waiting_group_is_evicted() {
    let rig = Rig::new("", &[]);
    // Four groups of eight fill the principal's 32 pending slots.
    let mut all = Vec::new();
    for g in 0..4 {
        let names: Vec<String> = (0..8).map(|n| format!("f{g}-{n}")).collect();
        let members: Vec<Member<'_>> = names.iter().map(|name| m_at("child-a", name)).collect();
        let submission = rig.submit(group(&rig, &format!("g{g}"), &members));
        assert_eq!(submission.outcome, GroupOutcome::Queued, "group {g}");
        all.extend(names);
    }
    let overflow = [m_at("child-b", "over1"), m_at("child-b", "over2")];
    let refused = rig.submit(group(&rig, "g-over", &overflow));
    assert_eq!(
        refused.outcome,
        GroupOutcome::Refused(RefusalReason::MailboxFull)
    );
    assert!(
        refused
            .items
            .iter()
            .all(|(_, r)| matches!(r, DeliveryReceipt::Refused(RefusalReason::MailboxFull)))
    );
    for name in &all {
        assert_eq!(
            rig.receipt(name),
            Some(DeliveryReceipt::Queued),
            "{name}: a waiting group is never evicted to make room"
        );
    }
    // Waking the first group frees its slots: the same overflow group now fits.
    assert!(rig.wake(Boundary::Idle).await.is_some());
    assert_eq!(
        rig.submit(group(&rig, "g-over2", &overflow)).outcome,
        GroupOutcome::Queued
    );
}

// ---- claims ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_claim_for_another_wake_or_incarnation_withdraws_nothing_and_the_group_is_read_only_under_the_exact_claim()
 {
    let rig = Rig::new("", &[]);
    let first = [m_at("child-a", "cl1"), m_at("child-b", "cl2")];
    rig.submit(group(&rig, "g1", &first));
    let _ = rig.rx.schedule(Boundary::Idle, None);
    let (principal, wake, incarnation) = rig.rx.staged_wake_claim().expect("a staged wake");
    let owned = rig
        .rx
        .staged_owned(&principal, wake, incarnation)
        .expect("the group is read under exactly its claim");
    assert_eq!(owned.group, GroupId::parse("g1").expect("group id"));
    assert_eq!(owned.lineage_ref, "lineage-1");
    assert_eq!(
        owned.children,
        ["child-a", "child-b"],
        "the children in declared order"
    );
    assert!(
        owned.block.contains("child-a (owned child)")
            && owned.block.contains("child-b (owned child)"),
        "the marked block as it will ride the request:\n{}",
        owned.block
    );
    assert_eq!(rig.rx.staged_owned(&principal, wake + 1, incarnation), None);
    assert_eq!(rig.rx.staged_owned(&principal, wake, inc(9)), None);

    // A claim for another wake id or another incarnation withdraws nothing.
    assert_eq!(rig.rx.unstage_claim(&principal, wake + 1, incarnation), 0);
    assert_eq!(rig.rx.unstage_claim(&principal, wake, inc(9)), 0);
    assert!(rig.rx.staged_wake_for(&principal, wake, incarnation));
}

// ---- host facts ride the group, outside every child block -------------------------------------------

#[tokio::test]
async fn a_supervisor_fact_rides_the_group_outside_every_child_block_and_has_no_receipt() {
    let rig = Rig::new("", &[]);
    let dest = destination(rig.rx.incarnation());
    let mut members = vec![result_item(&dest, &m_at("child-a", "f1"))];
    members.push(GroupMember::Fact(SupervisorFact::LaunchRefused {
        member: m("f2"),
        reason: "no capacity".to_owned(),
    }));
    let submission = rig.submit(
        OwnedGroup::new(
            GroupId::parse("g-fact").expect("group id"),
            dest,
            local(OWNED),
            "lineage-1".to_owned(),
            members,
        )
        .expect("a group with a fact"),
    );
    assert_eq!(submission.outcome, GroupOutcome::Queued);
    assert_eq!(
        submission
            .items
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["f1"],
        "the fact is no item: it has no receipt"
    );
    assert_eq!(rig.receipt("f2"), None);

    let block = rig.wake(Boundary::Idle).await.expect("the wake");
    assert!(block.contains("child-a (owned child)"));
    let line = block
        .lines()
        .find(|line| line.contains("[parent supervisor | member f2"))
        .unwrap_or_else(|| panic!("the host's line names the declared member:\n{block}"));
    assert!(line.contains("launch refused") && line.contains("written by the host"));
    assert!(
        !line.contains("(owned child)") && !line.contains("result of child-a"),
        "the host's line is not inside a child's own block: {line}"
    );
    assert_eq!(block.matches("child-a (owned child)").count(), 1);
}
