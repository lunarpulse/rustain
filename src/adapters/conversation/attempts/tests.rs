//! The tracker against a fake store and an injected clock: no transport, no frame.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use super::*;
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    AskAddressee, DeliveryMode, DestinationBinding, ItemParts, LocalAuthor, LocalPrincipal, Origin,
    Principal, RefusalReason,
};
use crate::domain::ports::conversation_delivery::AttemptStoreError;

const HORIZON: u64 = 10_000;

/// Records in memory, classifying updates with the domain's own record rules, as the
/// durable store does. `refuse_begin` makes the next begins fail.
#[derive(Default)]
struct FakeStore {
    records: parking_lot::Mutex<Vec<AttemptRecord>>,
    refuse_begin: parking_lot::Mutex<Option<AttemptStoreError>>,
}

impl AttemptStore for FakeStore {
    fn begin(&self, record: &AttemptRecord, _now: u64) -> Result<(), AttemptStoreError> {
        if let Some(error) = self.refuse_begin.lock().clone() {
            return Err(error);
        }
        self.records.lock().push(record.clone());
        Ok(())
    }

    fn update(
        &self,
        id: &AttemptId,
        update: AttemptUpdate,
    ) -> Result<AttemptRecord, AttemptStoreError> {
        let mut records = self.records.lock();
        let record = records
            .iter_mut()
            .find(|r| &r.id == id)
            .ok_or(AttemptStoreError::Unknown)?;
        match update {
            AttemptUpdate::Receipt(receipt) => record.advance(receipt),
            AttemptUpdate::Late(evidence) => record.note_late(evidence),
            AttemptUpdate::Evidence(evidence) => record.apply_evidence(evidence).map(|_| ()),
        }
        .map_err(|_| AttemptStoreError::Regression)?;
        Ok(record.clone())
    }

    fn get(&self, id: &AttemptId) -> Option<AttemptRecord> {
        self.records.lock().iter().find(|r| &r.id == id).cloned()
    }

    fn records(&self) -> Vec<AttemptRecord> {
        self.records.lock().clone()
    }
}

struct Rig {
    store: Arc<FakeStore>,
    clock: Arc<AtomicI64>,
    accepted: Arc<parking_lot::Mutex<Vec<AskHandle>>>,
    tracker: AttemptTracker,
}

fn rig(max_tracked: usize) -> Rig {
    rig_over(Arc::new(FakeStore::default()), max_tracked)
}

fn rig_over(store: Arc<FakeStore>, max_tracked: usize) -> Rig {
    let clock = Arc::new(AtomicI64::new(1_000));
    let accepted = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let tracker = AttemptTracker::new(
        store.clone(),
        Arc::new({
            let clock = Arc::clone(&clock);
            move || clock.load(Ordering::SeqCst)
        }),
        Arc::new({
            let accepted = Arc::clone(&accepted);
            move |ask: &AskHandle| accepted.lock().push(ask.clone())
        }),
        max_tracked,
    );
    Rig {
        store,
        clock,
        accepted,
        tracker,
    }
}

impl Rig {
    fn advance(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    fn start(&self, attempt: &AttemptId, item: &ConversationItem, horizon: u64) {
        self.tracker
            .begin(attempt, item, horizon, || Ok(()))
            .expect("begin");
    }

    async fn events(&self, attempt: &AttemptId) -> Option<Observation> {
        self.tracker.observe(attempt, 0, Duration::ZERO).await
    }
}

fn peer(byte: u8) -> PeerId {
    PeerId::from_public_key(&[byte; 32]).unwrap()
}

fn id(text: &str) -> AttemptId {
    AttemptId::parse(text).unwrap()
}

fn incarnation(byte: u8) -> SessionIncarnation {
    SessionIncarnation::from_bytes([byte; 16])
}

fn grant(text: &str) -> GrantId {
    GrantId::parse(text).unwrap()
}

const SOURCE: u8 = 1;
const DESTINATION: u8 = 2;

fn paired_item(to: u8, message: &str, intent: DeliveryIntent) -> ConversationItem {
    ConversationItem::new(ItemParts {
        intent,
        thread: ThreadId::parse("t").unwrap(),
        message: MessageId::parse(message).unwrap(),
        mode: DeliveryMode::Steer,
        origin: Origin::local(
            LocalAuthor::Writer,
            LocalPrincipal::parse("session-me").unwrap(),
        ),
        source_incarnation: incarnation(SOURCE),
        destination: DestinationBinding {
            principal: Principal::Paired {
                peer: peer(to),
                pair_generation: 1,
            },
            incarnation: incarnation(DESTINATION),
            grant: Some(grant("g1")),
        },
        body: "hello".to_owned(),
    })
    .unwrap()
}

fn local_item(to: &str, message: &str) -> ConversationItem {
    ConversationItem::new(ItemParts {
        intent: DeliveryIntent::Text,
        thread: ThreadId::parse("t").unwrap(),
        message: MessageId::parse(message).unwrap(),
        mode: DeliveryMode::Steer,
        origin: Origin::local(
            LocalAuthor::Writer,
            LocalPrincipal::parse("session-me").unwrap(),
        ),
        source_incarnation: incarnation(SOURCE),
        destination: DestinationBinding {
            principal: Principal::Local(LocalPrincipal::parse(to).unwrap()),
            incarnation: incarnation(DESTINATION),
            grant: None,
        },
        body: "hello".to_owned(),
    })
    .unwrap()
}

fn local_ask(to: &str, message: &str) -> ConversationItem {
    ConversationItem::new(ItemParts {
        intent: DeliveryIntent::Ask(AskAddressee::Agent),
        thread: ThreadId::parse("t").unwrap(),
        message: MessageId::parse(message).unwrap(),
        mode: DeliveryMode::Steer,
        origin: Origin::local(
            LocalAuthor::Writer,
            LocalPrincipal::parse("session-me").unwrap(),
        ),
        source_incarnation: incarnation(SOURCE),
        destination: DestinationBinding {
            principal: Principal::Local(LocalPrincipal::parse(to).unwrap()),
            incarnation: incarnation(DESTINATION),
            grant: None,
        },
        body: "hello".to_owned(),
    })
    .unwrap()
}

fn key(item: &ConversationItem) -> PrincipalKey {
    item.destination().principal.key()
}

/// The claim a receiver that matches `item` would make.
fn claim<'a>(
    item: &'a ConversationItem,
    grant: Option<&'a GrantId>,
    receipt: &'a DeliveryReceipt,
) -> ReceiptClaim<'a> {
    ReceiptClaim {
        thread: item.thread(),
        message: item.message(),
        from_incarnation: incarnation(DESTINATION),
        to_incarnation: incarnation(SOURCE),
        grant,
        receipt,
    }
}

/// Apply `receipt` as if the receiver of `item` had sent it, under `grant`.
fn apply(
    rig: &Rig,
    item: &ConversationItem,
    grant: Option<&GrantId>,
    receipt: DeliveryReceipt,
) -> bool {
    rig.tracker
        .apply_receipt(&key(item), &claim(item, grant, &receipt))
}

fn unknown() -> DeliveryReceipt {
    DeliveryReceipt::Unknown(LastConfirmed::Nothing)
}

#[tokio::test]
async fn a_refused_begin_tracks_nothing_and_never_admits() {
    for (error, reason) in [
        (AttemptStoreError::Full, NotSentReason::StoreFull),
        (
            AttemptStoreError::Unwritable,
            NotSentReason::StoreUnavailable,
        ),
    ] {
        let rig = rig(4);
        *rig.store.refuse_begin.lock() = Some(error);
        let item = paired_item(7, "m1", DeliveryIntent::Text);
        let a = id("a1");
        let mut admitted = false;
        let result = rig.tracker.begin(&a, &item, HORIZON, || {
            admitted = true;
            Ok(())
        });
        assert_eq!(result, Err(reason));
        assert!(!admitted, "nothing is admitted before the durable begin");
        assert!(rig.events(&a).await.is_none());
        assert!(rig.store.records().is_empty());
    }
}

#[tokio::test]
async fn the_intent_is_durable_before_admission_and_a_failed_admission_is_not_sent() {
    let rig = rig(4);
    let item = paired_item(7, "m1", DeliveryIntent::Text);
    let a = id("a1");
    let durable_at_admission = parking_lot::Mutex::new(false);
    let result = rig.tracker.begin(&a, &item, HORIZON, || {
        *durable_at_admission.lock() = rig.store.get(&a).is_some();
        Err(NotSentReason::Preflight)
    });
    assert_eq!(result, Err(NotSentReason::Preflight));
    assert!(*durable_at_admission.lock());
    assert_eq!(
        rig.store.get(&a).unwrap().receipt,
        Some(DeliveryReceipt::NotSent(NotSentReason::Preflight))
    );
    // The attempt never became observable.
    assert!(rig.events(&a).await.is_none());
}

#[tokio::test]
async fn a_full_table_evicts_only_resolved_or_expired_attempts() {
    let rig = rig(2);
    let (a1, a2, a3, a4, a5) = (id("a1"), id("a2"), id("a3"), id("a4"), id("a5"));
    rig.start(&a1, &paired_item(7, "m1", DeliveryIntent::Text), HORIZON);
    rig.start(&a2, &paired_item(7, "m2", DeliveryIntent::Text), HORIZON);
    // Both are live uncertainties: nothing may be dropped to make room.
    let third = paired_item(7, "m3", DeliveryIntent::Text);
    let full = rig.tracker.begin(&a3, &third, HORIZON, || Ok(()));
    assert_eq!(full, Err(NotSentReason::StoreFull));
    assert!(
        rig.store.get(&a3).is_none(),
        "a refused attempt leaves no record"
    );
    // A resolved one is the victim, and only it.
    let declined = DeliveryReceipt::Refused(RefusalReason::ConsentDeclined);
    rig.tracker.finish(&a2, declined);
    rig.start(&a3, &paired_item(7, "m3", DeliveryIntent::Text), HORIZON);
    assert!(rig.events(&a1).await.is_some());
    assert!(rig.events(&a2).await.is_none());
    assert!(rig.events(&a3).await.is_some());
    // Past a1's horizon it is expired (unknown, then dropped); a3 is just as old.
    rig.advance(i64::try_from(HORIZON).unwrap());
    rig.start(&a4, &paired_item(7, "m4", DeliveryIntent::Text), HORIZON);
    rig.start(&a5, &paired_item(7, "m5", DeliveryIntent::Text), HORIZON);
    assert!(rig.events(&a4).await.is_some());
    assert!(rig.events(&a5).await.is_some());
}

#[tokio::test]
async fn local_attempts_hold_at_most_half_of_the_table_and_a_paired_send_finds_the_rest() {
    let rig = rig(4);
    rig.start(&id("l1"), &local_item("session-a", "m1"), HORIZON);
    rig.start(&id("l2"), &local_item("session-a", "m2"), HORIZON);
    let third = local_item("session-a", "m3");
    assert_eq!(
        rig.tracker.begin(&id("l3"), &third, HORIZON, || Ok(())),
        Err(NotSentReason::StoreFull),
        "a third local attempt would take the paired half"
    );
    assert!(
        rig.store.get(&id("l3")).is_none(),
        "a refused attempt leaves no record"
    );
    rig.start(
        &id("p1"),
        &paired_item(7, "m4", DeliveryIntent::Text),
        HORIZON,
    );
    rig.start(
        &id("p2"),
        &paired_item(7, "m5", DeliveryIntent::Text),
        HORIZON,
    );
    // A local attempt that resolved frees its share.
    rig.tracker.finish(
        &id("l1"),
        DeliveryReceipt::Refused(RefusalReason::ConsentDeclined),
    );
    rig.tracker
        .begin(&id("l4"), &third, HORIZON, || Ok(()))
        .expect("a resolved local attempt made room");
}

/// An hour and two minutes: a held local message's lifetime and the sender's grace.
const LOCAL_HORIZON: u64 = 3_720_000;

#[tokio::test]
async fn a_local_text_is_no_longer_observed_once_admitted_so_200_fit_in_an_hour() {
    let rig = rig(256);
    for n in 0..200 {
        let item = local_item("session-a", &format!("m{n}"));
        let attempt = id(&format!("a{n}"));
        rig.tracker
            .begin(&attempt, &item, LOCAL_HORIZON, || Ok(()))
            .unwrap_or_else(|reason| panic!("send {n} refused: {reason:?}"));
        assert!(apply(&rig, &item, None, DeliveryReceipt::Admitted));
    }
    let first = id("a0");
    let seen = rig.events(&first).await.expect("tracked");
    assert!(seen.terminal, "admitted is where a local text's story ends");
    // The horizon passing does not turn the settled text into an uncertainty.
    rig.advance(i64::try_from(LOCAL_HORIZON).unwrap() + 1);
    let seen = rig.events(&first).await.expect("tracked");
    assert_eq!(
        seen.events
            .iter()
            .map(|e| e.receipt.clone())
            .collect::<Vec<_>>(),
        vec![DeliveryReceipt::Admitted]
    );
}

#[tokio::test]
async fn a_local_ask_keeps_its_observation_after_admitted_and_still_counts_against_the_half() {
    let rig = rig(4);
    for (attempt, message) in [("l1", "m1"), ("l2", "m2")] {
        let ask = local_ask("session-a", message);
        rig.start(&id(attempt), &ask, LOCAL_HORIZON);
        assert!(apply(&rig, &ask, None, DeliveryReceipt::Admitted));
    }
    let seen = rig.events(&id("l1")).await.expect("tracked");
    assert!(!seen.terminal, "an answer can still follow an ask");
    assert_eq!(
        rig.tracker.begin(
            &id("l3"),
            &local_item("session-a", "m3"),
            LOCAL_HORIZON,
            || Ok(())
        ),
        Err(NotSentReason::StoreFull)
    );
}

#[tokio::test]
async fn a_receipt_that_does_not_match_changes_nothing() {
    let rig = rig(8);
    let to_a = paired_item(7, "m1", DeliveryIntent::Text);
    let to_b = paired_item(8, "m1", DeliveryIntent::Text);
    let (a, b) = (id("a1"), id("b1"));
    rig.start(&a, &to_a, HORIZON);
    rig.start(&b, &to_b, HORIZON);
    let queued = DeliveryReceipt::Queued;
    let g1 = grant("g1");
    let g2 = grant("g2");

    let mut wrong_destination = claim(&to_a, Some(&g1), &queued);
    wrong_destination.from_incarnation = incarnation(99);
    let mut wrong_source = claim(&to_a, Some(&g1), &queued);
    wrong_source.to_incarnation = incarnation(99);
    let wrong_grant = claim(&to_a, Some(&g2), &queued);
    let no_grant = claim(&to_a, None, &queued);
    for refused in [wrong_destination, wrong_source, wrong_grant, no_grant] {
        assert!(!rig.tracker.apply_receipt(&key(&to_a), &refused));
    }
    // Another principal with the same thread and message id is a different attempt:
    // a peer cannot speak for a message it was not sent.
    let stranger = PrincipalKey::Peer(peer(9));
    let foreign = claim(&to_a, Some(&g1), &queued);
    assert!(!rig.tracker.apply_receipt(&stranger, &foreign));
    for attempt in [&a, &b] {
        assert!(rig.events(attempt).await.unwrap().events.is_empty());
        assert_eq!(rig.store.get(attempt).unwrap().receipt, None);
    }

    // The matching claim lands on its own attempt only.
    assert!(apply(&rig, &to_a, Some(&g1), DeliveryReceipt::Queued));
    assert_eq!(rig.events(&a).await.unwrap().events.len(), 1);
    assert!(rig.events(&b).await.unwrap().events.is_empty());
}

#[tokio::test]
async fn a_peer_cannot_assert_the_senders_own_conclusions() {
    let rig = rig(8);
    let item = paired_item(7, "m1", DeliveryIntent::Text);
    let a = id("a1");
    rig.start(&a, &item, HORIZON);
    let g1 = grant("g1");
    for receipt in [
        DeliveryReceipt::Answered(MessageId::parse("r").unwrap()),
        DeliveryReceipt::NotSent(NotSentReason::Preflight),
        unknown(),
    ] {
        assert!(!apply(&rig, &item, Some(&g1), receipt));
    }
    assert!(rig.events(&a).await.unwrap().events.is_empty());
}

#[tokio::test]
async fn weaker_or_repeated_evidence_is_a_no_op() {
    let rig = rig(8);
    let item = paired_item(7, "m1", DeliveryIntent::Text);
    let a = id("a1");
    rig.start(&a, &item, HORIZON);
    let g1 = grant("g1");
    let g = Some(&g1);
    assert!(apply(&rig, &item, g, DeliveryReceipt::Admitted));
    let stored = rig.store.get(&a).unwrap();
    // Repeated and weaker evidence neither persists nor publishes.
    assert!(apply(&rig, &item, g, DeliveryReceipt::Admitted));
    assert!(apply(&rig, &item, g, DeliveryReceipt::Queued));
    assert_eq!(rig.store.get(&a).unwrap(), stored);
    let observation = rig.events(&a).await.unwrap();
    assert_eq!(
        observation.events,
        vec![Observed {
            receipt: DeliveryReceipt::Admitted,
            late: false
        }]
    );
    assert!(!observation.terminal);
}

#[tokio::test]
async fn evidence_after_unknown_is_recorded_as_late_and_never_rewrites_it() {
    let rig = rig(8);
    let item = paired_item(7, "m1", DeliveryIntent::Text);
    let a = id("a1");
    rig.start(&a, &item, HORIZON);
    rig.tracker.finish(&a, unknown());
    let g1 = grant("g1");
    assert!(apply(&rig, &item, Some(&g1), DeliveryReceipt::Queued));
    // The same late evidence again adds nothing.
    assert!(apply(&rig, &item, Some(&g1), DeliveryReceipt::Queued));
    let observation = rig.events(&a).await.unwrap();
    assert_eq!(
        observation.events,
        vec![
            Observed {
                receipt: unknown(),
                late: false
            },
            Observed {
                receipt: DeliveryReceipt::Queued,
                late: true
            },
        ]
    );
    assert!(
        observation.terminal,
        "a late event never reopens the attempt"
    );
    let record = rig.store.get(&a).unwrap();
    assert_eq!(record.receipt, Some(unknown()));
    assert_eq!(record.late, Some(DeliveryReceipt::Queued));
}

#[tokio::test]
async fn each_attempt_ends_at_its_own_horizon() {
    let rig = rig(8);
    let short = paired_item(7, "m1", DeliveryIntent::Text);
    let long = paired_item(7, "m2", DeliveryIntent::Text);
    let (a, b) = (id("a1"), id("b1"));
    rig.start(&a, &short, 1_000);
    rig.start(&b, &long, 5_000);
    let g1 = grant("g1");

    rig.advance(2_000);
    let ended = rig.events(&a).await.unwrap();
    assert!(ended.terminal);
    assert_eq!(ended.events[0].receipt, unknown());
    let open = rig.events(&b).await.unwrap();
    assert!(!open.terminal);
    assert!(open.events.is_empty());
    // Evidence after the horizon is refused; before it, taken.
    assert!(!apply(&rig, &short, Some(&g1), DeliveryReceipt::Queued));
    assert!(apply(&rig, &long, Some(&g1), DeliveryReceipt::Queued));

    rig.advance(4_000);
    let ended = rig.events(&b).await.unwrap();
    assert!(ended.terminal);
    assert_eq!(
        ended.events.last().unwrap().receipt,
        DeliveryReceipt::Unknown(LastConfirmed::Queued)
    );
    assert!(!apply(&rig, &long, Some(&g1), DeliveryReceipt::Admitted));
}

#[tokio::test]
async fn a_recovered_record_is_history_that_fresh_evidence_never_matches() {
    let first = rig(8);
    let item = paired_item(7, "m1", DeliveryIntent::Text);
    let a = id("a1");
    first.start(&a, &item, HORIZON);
    let g1 = grant("g1");
    assert!(apply(&first, &item, Some(&g1), DeliveryReceipt::Queued));

    // A new process over the same durable records.
    let restarted = rig_over(Arc::clone(&first.store), 8);
    let history = restarted.events(&a).await.unwrap();
    assert_eq!(history.events.len(), 1);
    let before = restarted.store.get(&a).unwrap();
    assert!(!apply(
        &restarted,
        &item,
        Some(&g1),
        DeliveryReceipt::Admitted
    ));
    restarted.tracker.note_local(
        &key(&item),
        item.thread(),
        item.message(),
        DeliveryReceipt::Admitted,
    );
    assert_eq!(restarted.store.get(&a).unwrap(), before);
    assert_eq!(restarted.events(&a).await.unwrap().events.len(), 1);
}

#[tokio::test]
async fn recovery_keeps_only_the_newest_attempts_that_fit() {
    let first = rig(8);
    for n in 1..=3 {
        first.start(
            &id(&format!("a{n}")),
            &paired_item(7, &format!("m{n}"), DeliveryIntent::Text),
            HORIZON,
        );
    }
    let restarted = rig_over(Arc::clone(&first.store), 2);
    assert!(restarted.events(&id("a1")).await.is_none());
    assert!(restarted.events(&id("a2")).await.is_some());
    assert!(restarted.events(&id("a3")).await.is_some());
}

#[tokio::test]
async fn paired_and_local_attempts_are_told_apart_by_principal() {
    let rig = rig(8);
    let local = local_item("session-other", "m1");
    let paired = paired_item(7, "m1", DeliveryIntent::Text);
    let (l, p) = (id("l1"), id("p1"));
    rig.start(&l, &local, HORIZON);
    rig.start(&p, &paired, HORIZON);
    // A local attempt has no grant to echo; a paired one must.
    assert!(apply(&rig, &local, None, DeliveryReceipt::Queued));
    let g1 = grant("g1");
    assert!(!apply(&rig, &local, Some(&g1), DeliveryReceipt::Admitted));
    assert!(!apply(&rig, &paired, None, DeliveryReceipt::Queued));
    assert_eq!(rig.events(&l).await.unwrap().events.len(), 1);
    assert!(rig.events(&p).await.unwrap().events.is_empty());
}

#[tokio::test]
async fn an_accepted_reply_retires_exactly_its_ask() {
    let rig = rig(8);
    let ask = AskHandle {
        asker: Principal::Paired {
            peer: peer(7),
            pair_generation: 1,
        },
        asker_incarnation: incarnation(DESTINATION),
        addressee: Principal::Local(LocalPrincipal::parse("session-me").unwrap()),
        addressee_incarnation: incarnation(SOURCE),
        thread: ThreadId::parse("t").unwrap(),
        message: MessageId::parse("ask").unwrap(),
    };
    let reply = paired_item(7, "m1", DeliveryIntent::Reply(ask.clone()));
    let text = paired_item(7, "m2", DeliveryIntent::Text);
    let (r, t) = (id("r1"), id("t1"));
    rig.start(&r, &reply, HORIZON);
    rig.start(&t, &text, HORIZON);
    let g1 = grant("g1");
    assert!(apply(&rig, &text, Some(&g1), DeliveryReceipt::Queued));
    assert!(rig.accepted.lock().is_empty());
    assert!(apply(&rig, &reply, Some(&g1), DeliveryReceipt::Queued));
    assert_eq!(*rig.accepted.lock(), vec![ask]);
}

#[tokio::test]
async fn a_parked_decision_clears_with_evidence_and_with_the_horizon() {
    let rig = rig(8);
    let item = paired_item(7, "m1", DeliveryIntent::Ask(AskAddressee::Operator));
    let other = paired_item(7, "m2", DeliveryIntent::Text);
    let (a, b) = (id("a1"), id("b1"));
    rig.start(&a, &item, HORIZON);
    rig.start(&b, &other, 1_000);
    rig.tracker.mark_decision_pending(&a);
    rig.tracker.mark_decision_pending(&b);
    assert!(rig.events(&a).await.unwrap().decision_pending);
    assert!(rig.events(&b).await.unwrap().decision_pending);
    // Evidence is the decision.
    let g1 = grant("g1");
    assert!(apply(&rig, &item, Some(&g1), DeliveryReceipt::Queued));
    assert!(!rig.events(&a).await.unwrap().decision_pending);
    // The end of the observation leaves only `unknown`, nothing parked.
    rig.advance(2_000);
    let ended = rig.events(&b).await.unwrap();
    assert!(ended.terminal);
    assert!(!ended.decision_pending);
}
