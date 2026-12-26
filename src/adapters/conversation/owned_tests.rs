//! Story 27.2 (2A): an owned group through the receiver, as 2B submits it and 2C's turn
//! port claims it. The mailbox's own rules are proved in `conversation_mailbox`; these
//! prove the front door, the staged claim and what the model request reads.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::policy::ConversationPolicy;
use super::receiver::ConversationReceiver;
use super::scheduler::RunningTurn;
use super::test_support::{OWNED_PRINCIPAL, owned_destination, owned_group, owned_member};
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    DeliveryReceipt, GroupMember, GroupOutcome, ItemKey, LocalPrincipal, MessageId, NotSentReason,
    PrincipalKey, RefusalReason, SendHandle, SessionIncarnation, SupervisorFact,
};
use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant, SubmitError};
use crate::domain::services::conversation_mailbox::{Boundary, Startup};
use crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook;

const SESSION: &str = "session-aaaa";

struct NoPairing;

impl GrantAuthority for NoPairing {
    fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
        None
    }
}

struct Rig {
    receiver: Arc<ConversationReceiver>,
}

impl Rig {
    fn start() -> Self {
        let clock = Arc::new(AtomicU64::new(1_000));
        let ticking = Arc::clone(&clock);
        let receiver = Arc::new(ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            Arc::new(move || ticking.load(Ordering::SeqCst)),
            Arc::new(NoPairing),
        ));
        assert!(receiver.bind_session(LocalPrincipal::parse(SESSION).unwrap()));
        Self { receiver }
    }

    fn handle(&self) -> SendHandle {
        SendHandle::authorize(owned_destination(&self.receiver, SESSION))
    }

    fn member(&self, message: &str) -> GroupMember {
        owned_member(&self.receiver, SESSION, message, 600_000)
    }

    fn key(&self, message: &str) -> ItemKey {
        ItemKey {
            principal: PrincipalKey::Local(LocalPrincipal::parse(OWNED_PRINCIPAL).unwrap()),
            message: MessageId::parse(message).unwrap(),
        }
    }

    fn receipt(&self, message: &str) -> Option<DeliveryReceipt> {
        let key = self.key(message);
        self.receiver
            .with_mailbox(|mailbox| mailbox.receipt_of(&key))
    }

    fn owned(&self) -> PrincipalKey {
        PrincipalKey::Local(LocalPrincipal::parse(OWNED_PRINCIPAL).unwrap())
    }

    /// Submit a group of `a`, a host fact, then `c`, and stage its wake at idle.
    fn stage_group(&self) {
        let fact = GroupMember::Fact(SupervisorFact::LaunchRefused {
            member: MessageId::parse("b").unwrap(),
            reason: "no allowance".into(),
        });
        let group = owned_group(
            &self.receiver,
            SESSION,
            "g1",
            vec![self.member("a"), fact, self.member("c")],
        );
        let submitted = self.receiver.submit_owned(&self.handle(), group).unwrap();
        assert_eq!(submitted.outcome, GroupOutcome::Queued);
        assert!(self.receiver.schedule(Boundary::Idle, None).staged);
    }
}

#[test]
fn submit_owned_admits_only_what_its_handle_and_session_authorize() {
    let rig = Rig::start();
    let group = || owned_group(&rig.receiver, SESSION, "g1", vec![rig.member("a")]);

    // A handle for another destination authorizes nothing.
    let elsewhere = SendHandle::authorize(owned_destination(&rig.receiver, "session-zzzz"));
    assert_eq!(
        rig.receiver.submit_owned(&elsewhere, group()).err(),
        Some(SubmitError::NotSent(NotSentReason::NotAuthorized))
    );
    // A principal a session could prove is not an owned child's.
    let mut session_principal = group();
    session_principal.principal = LocalPrincipal::parse("session-bbbb").unwrap();
    assert_eq!(
        rig.receiver
            .submit_owned(&rig.handle(), session_principal)
            .err(),
        Some(SubmitError::NotSent(NotSentReason::NotAuthorized))
    );
    assert_eq!(rig.receipt("a"), None, "nothing was admitted by a refusal");

    let admitted = rig.receiver.submit_owned(&rig.handle(), group()).unwrap();
    assert_eq!(admitted.outcome, GroupOutcome::Queued);
    assert_eq!(rig.receipt("a"), Some(DeliveryReceipt::Queued));
}

#[test]
fn an_unbound_session_admits_no_group() {
    let clock = Arc::new(AtomicU64::new(1_000));
    let ticking = Arc::clone(&clock);
    let receiver = ConversationReceiver::new(
        LocalPrincipal::parse("hq").unwrap(),
        SessionIncarnation::from_bytes([1; 16]),
        ConversationPolicy::disabled(),
        Startup::ProvenFresh,
        Arc::new(move || ticking.load(Ordering::SeqCst)),
        Arc::new(NoPairing),
    );
    let handle = SendHandle::authorize(owned_destination(&receiver, SESSION));
    let member = owned_member(&receiver, SESSION, "a", 60_000);
    let group = owned_group(&receiver, SESSION, "g1", vec![member]);
    assert_eq!(
        receiver.submit_owned(&handle, group).err(),
        Some(SubmitError::NotSent(NotSentReason::NotAuthorized))
    );
}

#[test]
fn a_group_never_rides_a_running_turns_next_step_and_wakes_at_the_turn_end() {
    let rig = Rig::start();
    let group = owned_group(&rig.receiver, SESSION, "g1", vec![rig.member("a")]);
    rig.receiver.submit_owned(&rig.handle(), group).unwrap();
    let running = RunningTurn {
        generation: 1,
        token: None,
    };

    let busy = rig.receiver.schedule(Boundary::StepResult, Some(&running));
    assert!(!busy.staged, "a busy step is not a boundary for a group");
    assert!(
        rig.receiver.take(true).is_none(),
        "no request of the running turn carries it"
    );
    assert_eq!(rig.receipt("a"), Some(DeliveryReceipt::Queued));

    rig.receiver.turn_finished(1);
    assert!(rig.receiver.schedule(Boundary::TurnEnd, None).staged);
}

#[test]
fn the_wake_reads_each_child_and_each_host_line_in_declared_order() {
    let rig = Rig::start();
    rig.stage_group();
    let injection = rig.receiver.take(true).expect("the staged wake");
    assert!(
        injection.own_results,
        "a staged group of the operator's own children says so"
    );
    let block = &injection.block;
    let at = |needle: &str| {
        block
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} is missing from {block}"))
    };
    let (first, host, second) = (
        at("message a"),
        at("[parent supervisor | member b | launch refused"),
        at("message c"),
    );
    assert!(first < host && host < second, "declared order: {block}");
    assert_eq!(
        block.matches("[conversation delivery").count(),
        1,
        "one block, one marker"
    );
    // The host line sits between the first child's closed block and the next one's start.
    let closed = at("[end of peer message a]");
    let next = block.rfind("[peer message from").expect("the second child");
    assert!(
        closed < host && host < next,
        "the host line is outside every child block: {block}"
    );
}

#[test]
fn the_lineage_is_readable_only_under_the_exact_claim() {
    let rig = Rig::start();
    rig.stage_group();
    let (principal, wake_id, incarnation) =
        rig.receiver.staged_wake_claim().expect("a staged wake");
    assert_eq!(principal, rig.owned());
    let lineage = |principal: &PrincipalKey, id: u64, inc: SessionIncarnation| {
        rig.receiver
            .staged_owned(principal, id, inc)
            .map(|owned| owned.lineage_ref)
    };
    assert_eq!(
        lineage(&principal, wake_id, incarnation).as_deref(),
        Some("lineage-1")
    );
    let owned = rig
        .receiver
        .staged_owned(&principal, wake_id, incarnation)
        .expect("the claim");
    assert_eq!(owned.children, ["child-a", "child-a"]);
    assert!(owned.block.contains("[conversation delivery conv."));
    assert_eq!(lineage(&principal, wake_id + 1, incarnation), None);
    assert_eq!(
        lineage(&principal, wake_id, SessionIncarnation::from_bytes([9; 16])),
        None
    );
    let other = PrincipalKey::Local(LocalPrincipal::parse("session-bbbb").unwrap());
    assert_eq!(lineage(&other, wake_id, incarnation), None);
}

#[test]
fn unstaging_a_claim_touches_only_that_claim() {
    let rig = Rig::start();
    rig.stage_group();
    let (principal, wake_id, incarnation) = rig.receiver.staged_wake_claim().unwrap();

    assert_eq!(
        rig.receiver
            .unstage_claim(&principal, wake_id + 1, incarnation),
        0
    );
    assert!(
        rig.receiver.wake_staged(),
        "another claim's call changed nothing"
    );
    assert_eq!(
        rig.receiver.unstage_claim(&principal, wake_id, incarnation),
        2,
        "both items of the group"
    );
    for message in ["a", "c"] {
        assert_eq!(
            rig.receipt(message),
            Some(DeliveryReceipt::Refused(RefusalReason::NotDispatched))
        );
    }
    assert!(!rig.receiver.wake_staged());
}

#[test]
fn a_replaced_session_retires_the_group_with_a_reason_its_producer_reads() {
    let rig = Rig::start();
    let group = owned_group(
        &rig.receiver,
        SESSION,
        "g1",
        vec![rig.member("a"), rig.member("c")],
    );
    rig.receiver.submit_owned(&rig.handle(), group).unwrap();
    rig.receiver.close_session();

    let retired = rig.receiver.take_retired();
    assert_eq!(retired.len(), 2);
    for item in &retired {
        assert_eq!(item.key.principal, rig.owned());
        assert_eq!(
            item.receipt,
            DeliveryReceipt::Refused(RefusalReason::StaleIncarnation)
        );
    }

    // The ended incarnation's handle can no longer submit anything.
    let late = owned_group(&rig.receiver, SESSION, "g2", vec![rig.member("d")]);
    let refused = rig.receiver.submit_owned(&rig.handle(), late).unwrap();
    assert_eq!(
        refused.outcome,
        GroupOutcome::Refused(RefusalReason::StaleIncarnation)
    );

    rig.receiver
        .open_session(SessionIncarnation::from_bytes([2; 16]))
        .unwrap();
    let successor = owned_group(&rig.receiver, SESSION, "g3", vec![rig.member("e")]);
    let admitted = rig.receiver.submit_owned(&rig.handle(), successor).unwrap();
    assert_eq!(
        admitted.outcome,
        GroupOutcome::Queued,
        "the successor incarnation admits again"
    );
}

#[test]
fn a_group_whose_turn_lost_goes_back_queued_and_starts_again_at_the_next_boundary() {
    let rig = Rig::start();
    rig.stage_group();
    let (principal, wake_id, incarnation) = rig.receiver.staged_wake_claim().unwrap();

    assert!(
        !rig.receiver
            .requeue_claim(&principal, wake_id + 1, incarnation),
        "another claim is not ours to withdraw"
    );
    assert!(rig.receiver.requeue_claim(&principal, wake_id, incarnation));
    assert!(!rig.receiver.wake_staged());
    for message in ["a", "c"] {
        assert_eq!(
            rig.receipt(message),
            Some(DeliveryReceipt::Queued),
            "not refused, and not lost"
        );
    }

    let again = rig.receiver.schedule(Boundary::TurnEnd, None);
    assert!(again.staged, "it starts at the next eligible new turn");
    let (_, next_id, _) = rig.receiver.staged_wake_claim().unwrap();
    assert_ne!(next_id, wake_id, "a new claim, never the withdrawn one");
    assert_eq!(
        rig.receiver
            .staged_owned(&principal, next_id, incarnation)
            .map(|owned| owned.lineage_ref)
            .as_deref(),
        Some("lineage-1")
    );
}

#[test]
fn a_wake_that_is_not_an_owned_group_is_never_requeued() {
    let rig = Rig::start();
    rig.receiver
        .set_session_policy(super::policy::Accept::Allow);
    super::test_support::inject_local(&rig.receiver, "b1b2", "session-bbbb", "m1", "hello", true);
    assert!(rig.receiver.schedule(Boundary::Idle, None).staged);
    let (principal, wake_id, incarnation) = rig.receiver.staged_wake_claim().unwrap();

    assert!(
        !rig.receiver.requeue_claim(&principal, wake_id, incarnation),
        "a session's item keeps today's behaviour"
    );
    assert!(rig.receiver.wake_staged(), "and nothing about it changed");
}
