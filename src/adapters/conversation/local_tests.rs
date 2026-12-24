//! Story 27.1, slice 2 part 2b: the receiver's rules for a local session's content.
//!
//! Everything here drives the real [`ConversationReceiver`] and its mailbox on an injected
//! clock. The authenticating adapter that will call `admit_local` does not exist yet, so
//! each test plays it: it hands over what that adapter would have verified.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use futures::FutureExt;

use super::policy::{Accept, ConversationPolicy};
use super::receiver::{
    Admission, ConversationReceiver, LOCAL_ITEM_LIFETIME_MS, LocalArrival, LocalIntent, Scheduled,
};
use super::test_support::inject_local;
use crate::adapters::provider::request_evidence::Witness;
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    AnswerSettled, AskAddressee, AskHandle, ConversationItem, DecisionError, DecisionOutcome,
    DeliveryIntent, DeliveryMode, DeliveryReceipt, DestinationBinding, HeldDecision, HeldReason,
    ItemKey, ItemParts, LocalPrincipal, MessageId, Origin, Principal, PrincipalKey, QuotaScope,
    ReadHandle, ReadScope, RefusalReason, SESSION_PRINCIPAL_PREFIX, SessionIncarnation, ThreadId,
    VerifiedItem, WatchResult, WriterLease,
};
use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
use crate::domain::services::conversation_mailbox::{
    AskState, Boundary, IngestOutcome, IngestPolicy, Startup,
};
use crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook;

const ME: &str = "session-aaaa";
const B: &str = "session-bbbb";
const C: &str = "session-cccc";
const START_MS: u64 = 1_000;
const WINDOW_MS: u64 = 60_000;
const HOUR_MS: u64 = 3_600_000;

/// No pairing exists in these tests: asking the authority is itself a defect.
struct NoPairing;

impl GrantAuthority for NoPairing {
    fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
        None
    }
}

fn principal(name: &str) -> LocalPrincipal {
    LocalPrincipal::parse(name).unwrap()
}

fn message(id: &str) -> MessageId {
    MessageId::parse(id).unwrap()
}

fn thread() -> ThreadId {
    ThreadId::parse("t").unwrap()
}

fn incarnation(byte: u8) -> SessionIncarnation {
    SessionIncarnation::from_bytes([byte; 16])
}

fn key(source: &str, id: &str) -> ItemKey {
    ItemKey {
        principal: PrincipalKey::Local(principal(source)),
        message: message(id),
    }
}

fn accepted_receipt(admission: Admission) -> DeliveryReceipt {
    match admission {
        Admission::Decided(IngestOutcome::Accepted { receipt, .. }) => receipt,
        other => panic!("expected an accepted item, got {other:?}"),
    }
}

fn refused(reason: RefusalReason) -> Admission {
    Admission::Decided(IngestOutcome::Refused(reason))
}

struct Harness {
    receiver: Arc<ConversationReceiver>,
    clock: Arc<AtomicU64>,
}

impl Harness {
    fn build(bound: bool) -> Self {
        let clock = Arc::new(AtomicU64::new(START_MS));
        let ticking = Arc::clone(&clock);
        let receiver = Arc::new(ConversationReceiver::new(
            principal("hq"),
            incarnation(1),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            Arc::new(move || ticking.load(Ordering::SeqCst)),
            Arc::new(NoPairing),
        ));
        if bound {
            assert!(receiver.bind_session(principal(ME)));
        }
        Self { receiver, clock }
    }

    fn new() -> Self {
        Self::build(true)
    }

    fn now(&self) -> u64 {
        self.clock.load(Ordering::SeqCst)
    }

    fn advance(&self, ms: u64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    fn arrival(&self, source: &str, id: &str, intent: LocalIntent) -> LocalArrival {
        LocalArrival {
            source: principal(source),
            display_id: "b1b2c3d4".to_owned(),
            thread: thread(),
            message: message(id),
            mode: DeliveryMode::Steer,
            source_incarnation: incarnation(2),
            destination_incarnation: self.receiver.incarnation(),
            body: "hello".to_owned(),
            lifetime_ms: 60_000,
            arrived: Instant::now(),
            intent,
        }
    }

    fn text(&self, source: &str, id: &str) -> LocalArrival {
        self.arrival(source, id, LocalIntent::Text)
    }

    fn admit(&self, arrival: LocalArrival) -> Admission {
        self.receiver.admit_local(arrival)
    }

    fn receipt(&self, key: &ItemKey) -> Option<DeliveryReceipt> {
        self.receiver
            .with_mailbox(|mailbox| mailbox.receipt_of(key))
    }

    fn holds_nothing(&self) -> bool {
        self.receiver
            .with_mailbox(|mailbox| mailbox.principals().is_empty())
    }

    fn generation_of(&self, key: &ItemKey) -> u64 {
        self.receiver.with_mailbox(|mailbox| {
            let handle = ReadHandle::authorize(ReadScope::Session, mailbox.incarnation());
            let WatchResult::Reset { snapshot, .. } = mailbox.watch(&handle, None) else {
                panic!("a read without a cursor starts from a snapshot");
            };
            snapshot
                .items
                .iter()
                .find(|held| {
                    held.item.origin().principal().key() == key.principal
                        && *held.item.message() == key.message
                })
                .map(|held| held.generation)
                .expect("the item is in the mailbox")
        })
    }

    /// The receiving writer's release of one held item, as the writer surface issues it.
    fn release(&self, key: &ItemKey) -> Result<DecisionOutcome, DecisionError> {
        self.receiver
            .with_mailbox(|mailbox| mailbox.set_writer_epoch(Some(7)));
        self.receiver.decide_held(
            key,
            self.generation_of(key),
            HeldDecision::Release,
            &WriterLease::authenticated(7),
        )
    }

    fn register_ask(&self, ask: &AskHandle) {
        let now = self.now();
        self.receiver
            .with_mailbox(|mailbox| {
                mailbox.register_outbound_ask(ask.clone(), now + LOCAL_ITEM_LIFETIME_MS, now)
            })
            .expect("the ask is registered");
    }

    /// An ask this session sent to `target`, as the sender's own record names it.
    fn ask_to(&self, target: &str, target_incarnation: SessionIncarnation, id: &str) -> AskHandle {
        AskHandle {
            asker: Principal::Local(principal(ME)),
            asker_incarnation: self.receiver.incarnation(),
            addressee: Principal::Local(principal(target)),
            addressee_incarnation: target_incarnation,
            thread: thread(),
            message: message(id),
        }
    }

    fn reply(&self, source: &str, id: &str, parent: &AskHandle) -> LocalArrival {
        self.arrival(
            source,
            id,
            LocalIntent::Reply {
                thread: parent.thread.clone(),
                message: parent.message.clone(),
                asker_incarnation: parent.asker_incarnation,
                addressee_incarnation: parent.addressee_incarnation,
            },
        )
    }

    /// One scheduling decision at idle; a wake it stages rides a request that the
    /// provider accepted, so the next decision starts clean.
    fn wake(&self) -> Scheduled {
        let scheduled = self.receiver.schedule(Boundary::Idle, None);
        if scheduled.staged {
            let injection = self.receiver.take(true).expect("the staged block");
            self.receiver.settled(injection.id, Witness::Accepted);
        }
        scheduled
    }

    fn inject_paired(
        &self,
        peer: u8,
        id: &str,
        intent: DeliveryIntent,
        allow: bool,
    ) -> IngestOutcome {
        let item = ConversationItem::new(ItemParts {
            intent,
            thread: thread(),
            message: message(id),
            mode: DeliveryMode::Steer,
            origin: Origin::peer(
                "srv",
                Principal::Paired {
                    peer: PeerId::from_public_key(&[peer; 32]).unwrap(),
                    pair_generation: 1,
                },
            ),
            source_incarnation: incarnation(9),
            destination: DestinationBinding {
                principal: Principal::Local(self.receiver.local().clone()),
                incarnation: self.receiver.incarnation(),
                grant: None,
            },
            body: "from a paired peer".to_owned(),
        })
        .unwrap();
        let now = self.now();
        let verified = VerifiedItem {
            item,
            valid_until_ms: now + 60_000,
        };
        self.receiver.with_mailbox(|mailbox| {
            mailbox.ingest(
                verified,
                &IngestPolicy {
                    allow_unsolicited: allow,
                    deny: false,
                    can_interrupt: false,
                },
                now,
            )
        })
    }
}

fn paired_key(peer: u8, id: &str) -> ItemKey {
    ItemKey {
        principal: PrincipalKey::Peer(PeerId::from_public_key(&[peer; 32]).unwrap()),
        message: message(id),
    }
}

#[test]
fn a_session_message_is_held_by_default_with_its_reason_and_allowing_only_queues_later_ones() {
    let h = Harness::new();
    assert_eq!(h.receiver.session_policy(), Accept::Hold);
    assert_eq!(
        h.admit(h.text(B, "m1")),
        Admission::Decided(IngestOutcome::Accepted {
            receipt: DeliveryReceipt::Held(HeldReason::UnsolicitedDefault),
            dropped: Vec::new(),
            answered: None,
        })
    );

    assert!(h.receiver.set_session_policy(Accept::Allow).is_empty());
    assert_eq!(h.receiver.session_policy(), Accept::Allow);
    assert_eq!(
        h.receipt(&key(B, "m1")),
        Some(DeliveryReceipt::Held(HeldReason::UnsolicitedDefault)),
        "a change to allow releases nothing that was held"
    );
    assert_eq!(
        accepted_receipt(h.admit(h.text(B, "m2"))),
        DeliveryReceipt::Queued
    );
}

#[test]
fn refusing_retires_every_local_item_and_wake_and_a_change_back_revives_none_of_them() {
    let h = Harness::new();
    let held = key(B, "s-held");
    let queued = key(B, "s-queued");
    let staged = key(C, "s-staged");
    let late = key(B, "s-late");
    h.admit(h.text(B, "s-held"));
    h.receiver.set_session_policy(Accept::Allow);
    h.admit(h.text(C, "s-staged"));
    assert!(h.receiver.schedule(Boundary::Idle, None).staged);
    assert!(h.receiver.wake_staged());
    h.admit(h.text(B, "s-queued"));
    h.admit(h.text(B, "s-late"));
    // Paired work waits beside the session work, held and queued.
    h.inject_paired(1, "p-held", DeliveryIntent::Text, false);
    h.inject_paired(2, "p-queued", DeliveryIntent::Text, true);
    let paired = [paired_key(1, "p-held"), paired_key(2, "p-queued")];
    assert_eq!(
        h.receipt(&paired[0]),
        Some(DeliveryReceipt::Held(HeldReason::UnsolicitedDefault))
    );
    assert_eq!(h.receipt(&paired[1]), Some(DeliveryReceipt::Queued));

    let notifier = h.receiver.change_notifier();
    let _ = notifier.notified().now_or_never();
    let mut retired = h.receiver.set_session_policy(Accept::Refuse);
    retired.sort_by(|a, b| a.message.cmp(&b.message));
    assert_eq!(
        retired,
        [held.clone(), late.clone(), queued.clone(), staged.clone()]
    );
    assert!(
        notifier.notified().now_or_never().is_some(),
        "whoever follows the mailbox is woken by the change"
    );
    for item in [&held, &queued, &staged, &late] {
        assert_eq!(
            h.receipt(item),
            Some(DeliveryReceipt::Refused(RefusalReason::ConsentDeclined)),
            "{item:?}"
        );
    }
    assert!(
        !h.receiver.wake_staged(),
        "a wake that never reached a request goes no further"
    );
    assert_eq!(
        h.receipt(&paired[0]),
        Some(DeliveryReceipt::Held(HeldReason::UnsolicitedDefault)),
        "paired items are untouched"
    );
    assert_eq!(h.receipt(&paired[1]), Some(DeliveryReceipt::Queued));

    assert_eq!(h.admit(h.text(B, "after")), Admission::NotAccepted);
    assert!(h.receiver.set_session_policy(Accept::Allow).is_empty());
    assert_eq!(
        h.admit(h.text(B, "s-held")),
        Admission::Decided(IngestOutcome::Duplicate(DeliveryReceipt::Refused(
            RefusalReason::ConsentDeclined
        ))),
        "the same message is still the refused one"
    );
    let waiting = h.receiver.with_mailbox(|mailbox| {
        [B, C]
            .iter()
            .map(|source| {
                mailbox
                    .items_of(&PrincipalKey::Local(principal(source)))
                    .len()
            })
            .sum::<usize>()
    });
    assert_eq!(waiting, 0, "nothing came back");
}

#[test]
fn an_arrival_that_may_not_enter_leaves_no_mailbox_entry() {
    let h = Harness::new();
    h.receiver.set_session_policy(Accept::Allow);

    let mut wrong_incarnation = h.text(B, "w1");
    wrong_incarnation.destination_incarnation = incarnation(99);
    assert_eq!(
        h.admit(wrong_incarnation),
        refused(RefusalReason::StaleIncarnation)
    );
    assert_eq!(h.admit(h.text(ME, "own")), Admission::NotAccepted);
    assert_eq!(
        h.admit(h.text("laptop-a", "paired-looking")),
        Admission::NotAccepted
    );
    assert_eq!(
        h.admit(h.text("child-1", "owned-child")),
        Admission::NotAccepted,
        "an owned child's principal is no session's"
    );
    let mut expired = h.text(B, "e1");
    expired.lifetime_ms = 0;
    assert_eq!(h.admit(expired), refused(RefusalReason::Expired));
    assert!(h.holds_nothing());
    for id in ["w1", "own", "paired-looking", "owned-child", "e1"] {
        for source in [ME, B, "laptop-a", "child-1"] {
            assert_eq!(h.receipt(&key(source, id)), None, "{source} {id}");
        }
    }

    let mut interrupt = h.text(B, "i1");
    interrupt.mode = DeliveryMode::Interrupt;
    assert_eq!(
        h.admit(interrupt),
        refused(RefusalReason::InterruptNotPermitted),
        "interrupts stay behind the existing gate"
    );
    assert!(h.holds_nothing());

    let unbound = Harness::build(false);
    unbound.receiver.set_session_policy(Accept::Allow);
    assert_eq!(unbound.admit(unbound.text(B, "m1")), Admission::NotAccepted);
    assert!(unbound.holds_nothing());
    assert!(unbound.receiver.bind_session(principal(ME)));
    assert!(
        !unbound.receiver.bind_session(principal(C)),
        "the session is bound once"
    );
    assert_eq!(
        accepted_receipt(unbound.admit(unbound.text(C, "m2"))),
        DeliveryReceipt::Queued,
        "the first binding stands: C is a source, ME is this session"
    );
    assert_eq!(
        unbound.admit(unbound.text(ME, "m3")),
        Admission::NotAccepted
    );
}

#[test]
fn a_local_session_reads_as_local_and_no_remote_alias_can_read_the_same() {
    let h = Harness::new();
    h.admit(h.text(B, "m1"));
    let item = h
        .receiver
        .with_mailbox(|mailbox| {
            let handle = ReadHandle::authorize(ReadScope::Session, mailbox.incarnation());
            match mailbox.watch(&handle, None) {
                WatchResult::Reset { snapshot, .. } => snapshot.items,
                other => panic!("{other:?}"),
            }
        })
        .remove(0)
        .item;
    assert_eq!(item.origin().label(), "local b1b2c3d4 (peer, unverified)");
    assert!(
        item.model_block()
            .starts_with("[peer message from local b1b2c3d4 (peer, unverified) |")
    );

    let remote = Origin::peer(
        "local b1b2c3d4",
        Principal::Paired {
            peer: PeerId::from_public_key(&[1; 32]).unwrap(),
            pair_generation: 1,
        },
    );
    assert_eq!(remote.label(), "local_b1b2c3d4 (peer, unverified)");
    let hostile = Origin::peer("x\nlocal b1b2c3d4", Principal::Local(principal(B)));
    assert_eq!(hostile.label(), "local x_local_b1b2c3d4 (peer, unverified)");
    assert!(principal(B).is_session());
    assert!(!principal("child-1").is_session());
    assert!(principal(&format!("{SESSION_PRINCIPAL_PREFIX}x")).is_session());
}

#[test]
fn an_ask_sent_from_here_is_settled_once_by_the_verified_addressee_and_never_by_another_session() {
    let h = Harness::new();
    let first = h.ask_to(B, incarnation(2), "q1");
    h.register_ask(&first);
    let reply = h.reply(B, "r1", &first);
    assert_eq!(
        h.admit(reply),
        Admission::Decided(IngestOutcome::Accepted {
            receipt: DeliveryReceipt::Queued,
            dropped: Vec::new(),
            answered: Some(AnswerSettled {
                ask: first.clone(),
                reply: message("r1"),
            }),
        }),
        "an expected reply is not unsolicited, so hold-by-default does not hold it"
    );
    assert_eq!(
        h.receiver
            .with_mailbox(|mailbox| mailbox.outbound_ask_state(&first)),
        Some(AskState::Consumed(key(B, "r1")))
    );
    assert_eq!(
        h.admit(h.reply(B, "r2", &first)),
        refused(RefusalReason::ParentConsumed),
        "it settles once"
    );

    let second = h.ask_to(B, incarnation(2), "q2");
    h.register_ask(&second);
    // C claims B's incarnation for the answerer, or its own: neither is B's answer.
    let mut copied = h.reply(C, "x1", &second);
    copied.source_incarnation = incarnation(3);
    assert_eq!(h.admit(copied), refused(RefusalReason::ForeignParent));
    let mut own = h.reply(C, "x2", &second);
    own.source_incarnation = incarnation(3);
    if let LocalIntent::Reply {
        addressee_incarnation,
        ..
    } = &mut own.intent
    {
        *addressee_incarnation = incarnation(3);
    }
    assert_eq!(h.admit(own), refused(RefusalReason::UnknownParent));
    assert_eq!(
        h.receiver
            .with_mailbox(|mailbox| mailbox.outbound_ask_state(&second)),
        Some(AskState::Open),
        "a foreign reply leaves the ask open"
    );
    assert_eq!(
        h.receipt(&key(C, "x1")),
        Some(DeliveryReceipt::Refused(RefusalReason::ForeignParent))
    );
    assert!(matches!(
        h.admit(h.reply(B, "r3", &second)),
        Admission::Decided(IngestOutcome::Accepted {
            answered: Some(_),
            ..
        })
    ));
}

#[test]
fn a_reply_to_a_local_ask_is_still_possible_after_thirty_minutes_and_not_after_an_hour() {
    let h = Harness::new();
    let early = h.ask_to(B, incarnation(2), "q1");
    let late = h.ask_to(B, incarnation(2), "q2");
    h.register_ask(&early);
    h.register_ask(&late);
    h.advance(30 * 60_000);
    assert!(matches!(
        h.admit(h.reply(B, "r1", &early)),
        Admission::Decided(IngestOutcome::Accepted {
            answered: Some(_),
            ..
        })
    ));
    h.advance(30 * 60_000 + 1);
    assert_eq!(
        h.admit(h.reply(B, "r2", &late)),
        refused(RefusalReason::UnknownParent),
        "the ask's own hour has run out"
    );
}

#[test]
fn a_held_message_released_after_thirty_minutes_starts_and_after_an_hour_is_expired() {
    let h = Harness::new();
    let mut first = h.text(B, "h1");
    first.lifetime_ms = 2 * HOUR_MS;
    let mut second = h.text(B, "h2");
    second.lifetime_ms = 2 * HOUR_MS;
    h.admit(first);
    h.admit(second);

    h.advance(30 * 60_000);
    assert!(matches!(
        h.release(&key(B, "h1")),
        Ok(DecisionOutcome::Released { .. })
    ));
    let scheduled = h.receiver.schedule(Boundary::Idle, None);
    assert!(scheduled.staged, "{scheduled:?}");
    let injection = h.receiver.take(true).expect("the released block is served");
    assert!(
        injection
            .block
            .contains("local b1b2c3d4 (peer, unverified)"),
        "{}",
        injection.block
    );
    assert!(h.receiver.confirm(injection.id));
    h.receiver.settled(injection.id, Witness::Accepted);

    h.advance(30 * 60_000 + 1);
    assert_eq!(
        h.release(&key(B, "h2")),
        Ok(DecisionOutcome::RefusedOnRelease(RefusalReason::Expired))
    );
    assert_eq!(
        h.receipt(&key(B, "h2")),
        Some(DeliveryReceipt::Refused(RefusalReason::Expired))
    );
}

#[test]
fn an_ask_to_this_side_stays_answerable_for_the_later_of_five_minutes_and_its_own_validity() {
    let h = Harness::new();
    h.receiver.set_session_policy(Accept::Allow);
    let mut local = h.arrival(B, "ask-local", LocalIntent::Ask(AskAddressee::Agent));
    local.lifetime_ms = HOUR_MS;
    h.admit(local);
    assert!(matches!(
        h.inject_paired(
            1,
            "ask-paired",
            DeliveryIntent::Ask(AskAddressee::Operator),
            true,
        ),
        IngestOutcome::Accepted { .. }
    ));
    let wanted = |h: &Harness| {
        let asks = h.receiver.with_mailbox(|mailbox| mailbox.reply_wanted());
        let local = asks
            .iter()
            .filter(|(ask, _)| matches!(ask.asker, Principal::Local(_)))
            .count();
        (asks.len() - local, local)
    };
    // Any later arrival is what lets the mailbox retire what has run out.
    let tick = |h: &Harness, id: &str| {
        h.admit(h.text(C, id));
    };
    assert_eq!(wanted(&h), (1, 1));

    h.advance(240_000);
    tick(&h, "t1");
    assert_eq!(wanted(&h), (1, 1), "four minutes in, both are open");
    h.advance(120_000);
    tick(&h, "t2");
    assert_eq!(
        wanted(&h),
        (0, 1),
        "the paired ask keeps its five minutes; the local one has its hour"
    );
    h.advance(30 * 60_000);
    tick(&h, "t3");
    assert_eq!(wanted(&h), (0, 1));
    h.advance(HOUR_MS);
    tick(&h, "t4");
    assert_eq!(wanted(&h), (0, 0));
}

#[test]
fn an_item_that_expires_after_it_was_taken_is_refused_before_its_block_goes_out() {
    let h = Harness::new();
    h.receiver.set_session_policy(Accept::Allow);

    h.admit(h.text(B, "live"));
    assert!(h.receiver.schedule(Boundary::Idle, None).staged);
    let live = h.receiver.take(true).expect("the staged block");
    assert!(h.receiver.confirm(live.id), "a live item passes");
    h.receiver.settled(live.id, Witness::Accepted);

    h.admit(h.text(B, "stale"));
    assert!(h.receiver.schedule(Boundary::Idle, None).staged);
    let stale = h.receiver.take(true).expect("the staged block");
    h.advance(60_001);
    assert!(
        !h.receiver.confirm(stale.id),
        "nothing goes on a request once the item ran out"
    );
    assert_eq!(
        h.receipt(&key(B, "stale")),
        Some(DeliveryReceipt::Refused(RefusalReason::Expired))
    );
    assert!(!h.receiver.confirm(stale.id), "and it stays settled");
}

#[test]
fn new_sessions_share_one_wake_allowance_for_a_window_and_paired_and_owned_traffic_is_unaffected() {
    let h = Harness::new();
    h.receiver.set_session_policy(Accept::Allow);
    let newcomers: Vec<String> = (1..=6).map(|n| format!("session-new{n}")).collect();
    for name in &newcomers {
        assert_eq!(
            accepted_receipt(h.admit(h.text(name, "a1"))),
            DeliveryReceipt::Queued
        );
    }
    let mut woken = 0;
    let mut limited = Vec::new();
    for _ in &newcomers {
        let scheduled = h.wake();
        woken += usize::from(scheduled.staged);
        limited.extend(scheduled.held);
    }
    assert_eq!(woken, 5, "six newcomers together get one allowance");
    assert_eq!(limited.len(), 1);
    assert_eq!(limited[0].key, key("session-new6", "a1"));
    assert_eq!(
        limited[0].reason,
        HeldReason::WakeLimit {
            scope: QuotaScope::Peer,
            limit: 5,
            window_secs: 60,
        }
    );

    // The shared allowance is spent, and a paired peer and an owned child each still
    // have their own five.
    for who in ["paired", "child"] {
        let (mut spent, mut held) = (0, 0);
        for n in 1..=6 {
            let id = format!("{who}{n}");
            if who == "paired" {
                h.inject_paired(1, &id, DeliveryIntent::Text, true);
            } else {
                inject_local(&h.receiver, "child", "child-1", &id, "x", true);
            }
            let scheduled = h.wake();
            spent += usize::from(scheduled.staged);
            held += scheduled.held.len();
        }
        assert_eq!((spent, held), (5, 1), "{who} keeps its own five");
    }

    h.advance(WINDOW_MS);
    for name in &newcomers {
        h.admit(h.text(name, "b1"));
        assert!(h.wake().staged, "{name} has its own allowance now");
    }
    for n in 2..=5 {
        h.admit(h.text("session-new1", &format!("b{n}")));
        assert!(h.wake().staged, "its own allowance is five");
    }
    h.admit(h.text("session-new1", "b6"));
    let over = h.wake();
    assert!(!over.staged);
    assert_eq!(over.held.len(), 1);
    h.admit(h.text("session-new2", "b2"));
    assert!(h.wake().staged, "another session's meter is its own");
}

#[test]
fn wakes_spent_as_a_newcomer_also_count_on_the_sessions_own_meter() {
    let h = Harness::new();
    h.admit(h.text(B, "first"));
    h.receiver.set_session_policy(Accept::Allow);
    h.advance(50_000);
    for n in 1..=5 {
        h.admit(h.text(B, &format!("w{n}")));
        assert!(h.wake().staged, "w{n}");
    }
    h.advance(11_000);
    h.admit(h.text(B, "w6"));
    let scheduled = h.wake();
    assert!(
        !scheduled.staged,
        "past its first window it is no newcomer, and it has spent its own five"
    );
    assert_eq!(scheduled.held.len(), 1);
}

#[test]
fn a_session_dropped_from_the_first_seen_table_is_a_newcomer_again_never_freer() {
    let h = Harness::new();
    h.receiver.set_session_policy(Accept::Allow);
    let established = "session-established";
    h.admit(h.text(established, "m0"));
    assert!(h.wake().staged);
    h.advance(WINDOW_MS + 1_000);

    // Five sessions first seen now spend the shared allowance.
    for n in 1..=5 {
        let name = format!("session-n{n}");
        h.admit(h.text(&name, "a1"));
        assert!(h.wake().staged, "{name}");
    }
    h.admit(h.text(established, "m1"));
    assert!(
        h.wake().staged,
        "an established session is not held back by the newcomers' allowance"
    );

    // Enough other sessions arrive to push it out of the bounded table. Their replies
    // answer nothing, so they leave no item behind, only the record of being seen.
    for n in 0..1_030 {
        let name = format!("session-flood{n}");
        let reply = h.arrival(
            &name,
            "f1",
            LocalIntent::Reply {
                thread: thread(),
                message: message("nothing"),
                asker_incarnation: h.receiver.incarnation(),
                addressee_incarnation: incarnation(2),
            },
        );
        assert_eq!(h.admit(reply), refused(RefusalReason::UnknownParent));
    }
    h.admit(h.text(established, "m2"));
    let scheduled = h.wake();
    assert!(!scheduled.staged, "it shares the spent allowance again");
    assert_eq!(scheduled.held.len(), 1);
}

#[test]
fn a_send_target_is_allowed_for_the_exact_incarnation_until_forgotten() {
    let h = Harness::new();
    let target = principal(B);
    assert!(
        !h.receiver.target_allowed(&target, incarnation(2)),
        "none by default"
    );
    h.receiver.allow_target(target.clone(), incarnation(2));
    assert!(h.receiver.target_allowed(&target, incarnation(2)));
    assert!(
        !h.receiver.target_allowed(&target, incarnation(3)),
        "a later occupant needs a fresh selection"
    );
    assert!(!h.receiver.target_allowed(&principal(C), incarnation(2)));
    h.receiver.forget_targets();
    assert!(!h.receiver.target_allowed(&target, incarnation(2)));
}
