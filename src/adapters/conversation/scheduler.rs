//! The receiving session's scheduler (Story 26.3, slice 4; ADR-26-3-01 §4).
//!
//! The mailbox decides *what* may run and reserves both wake meters; the turn
//! runtime's request hook serves a block at a step result. This is the part in
//! between that acts on the session itself, at the boundaries the hook cannot see:
//!
//! * `Idle` — eligible, non-held work arrives while nothing runs: a turn starts
//!   with no further prompt;
//! * `TurnEnd` — the whole turn finished, so `queue` work (and a held message the
//!   writer released) may start;
//! * `StepResult` — work arrives during a turn: a steer is staged for the next
//!   request of that turn, a queue waits, and an authorized `interrupt` cancels the
//!   exact step it was bound to.
//!
//! Every decision is one [`ConversationReceiver::schedule`] call: both meters are
//! reserved, the interrupt gate re-judged and the step compared **before** the
//! running turn's token is fired or anything is staged, all under one lock. A
//! replacement turn is opened only after the cancelled turn has cleaned up; if that
//! cleanup cannot be proved, the work is refused as never dispatched rather than
//! started beside a half-stopped turn. Nothing here decides a held message, answers
//! a prompt or writes a row: the session's own port starts the turn.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::receiver::ConversationReceiver;
use crate::domain::services::conversation_mailbox::Boundary;

/// The turn running when the scheduler sampled the session: its generation and, only
/// when that turn may be cancelled for an authorized interrupt, its token. Token and
/// generation come from one read, so they always name the same turn.
#[derive(Clone, Debug)]
pub struct RunningTurn {
    pub generation: u64,
    pub token: Option<CancellationToken>,
}

/// What came of asking the port to start the staged wake's turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartOutcome {
    Started,
    /// Another turn won (typed input, say). The wake is not lost: an owned group goes back
    /// to its place and starts at the next eligible turn.
    Busy,
    /// The turn cannot start at all (a closed tab, a replaced session, a port that is gone).
    Gone,
}

/// What the scheduler needs from the session that runs turns.
#[async_trait]
pub trait ConversationTurnPort: Send + Sync {
    /// Nothing is running on the session right now.
    fn idle(&self) -> bool;
    /// The running turn, as one sample.
    async fn running_turn(&self) -> Option<RunningTurn>;
    /// Resolves once turn `generation` (the one that was cancelled) has ended, with
    /// whether its cleanup is *proved*: `false` when that turn reported that a hook
    /// tree could not be proved stopped. Holding the turn lock again is not proof.
    async fn turn_ended(&self, generation: u64) -> bool;
    /// Start a turn whose only new input is the staged wake. `false` means no turn
    /// started (the wake goes unsent).
    async fn start_turn(&self) -> bool;
    /// [`Self::start_turn`] with the reason a turn did not start. A port that cannot tell
    /// busy from gone says gone, as `false` always meant.
    async fn start_turn_outcome(&self) -> StartOutcome {
        if self.start_turn().await {
            StartOutcome::Started
        } else {
            StartOutcome::Gone
        }
    }
}

/// What one scheduling run did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ran {
    pub started: bool,
    pub cancelled: bool,
    /// Items parked by a wake limit.
    pub held: usize,
    /// Items refused before delivery.
    pub refused: usize,
    /// A cancelled turn did not finish cleaning up in time: the replacement was not
    /// opened and its work was refused as never dispatched.
    pub cleanup_failed: bool,
    /// An owned group's turn lost to another turn: the group waits, queued, for the next.
    pub requeued: bool,
}

pub struct ConversationScheduler {
    receiver: Arc<ConversationReceiver>,
    port: Arc<dyn ConversationTurnPort>,
    cleanup_bound: Duration,
}

impl ConversationScheduler {
    /// Longest a cancelled turn may take to finish before the replacement is refused.
    pub const CLEANUP_BOUND: Duration = Duration::from_secs(10);

    pub fn new(receiver: Arc<ConversationReceiver>, port: Arc<dyn ConversationTurnPort>) -> Self {
        Self {
            receiver,
            port,
            cleanup_bound: Self::CLEANUP_BOUND,
        }
    }

    #[must_use]
    pub fn with_cleanup_bound(mut self, bound: Duration) -> Self {
        self.cleanup_bound = bound;
        self
    }

    /// Start the session's one deadline timer. A held or queued item that nobody touches
    /// would only be noticed as expired at the next arrival, release or turn end, so an
    /// idle receiver would tell its sender far too late. The timer sleeps until the earliest
    /// validity among the items that wait and then retires what has run out, which tells
    /// the sender, and runs an idle decision after it. It sleeps on the receiver's
    /// changes when nothing waits (no polling, no wake-up for an empty mailbox) and ends
    /// with the session.
    pub fn watch_deadlines(self: &Arc<Self>) {
        tokio::spawn(deadline_timer(
            Arc::downgrade(self),
            self.receiver.deadline_notifier(),
        ));
    }

    /// Act at `boundary`. Call it when an item arrives (`Idle` if the session is
    /// idle, otherwise `StepResult`), when a held item is released, and when a turn
    /// ends (`TurnEnd`).
    pub async fn run(&self, boundary: Boundary) -> Ran {
        // One sample of the running turn. Whatever is staged is bound to *this*
        // turn's generation (a steer) or to a wake turn of its own, so a turn that
        // began or ended after the sample can neither take it nor strand it.
        let running = self.port.running_turn().await;
        // An arrival that finds a turn running is never an idle start.
        let boundary = match boundary {
            Boundary::Idle if running.is_some() || !self.port.idle() => Boundary::StepResult,
            other => other,
        };
        // The last decision before anything is activated, staged or cancelled: every
        // peer with waiting work is judged again against its pairing as it stands now
        // (a fresh cross-process decision on a blocking worker). Work bound to a grant
        // that no longer qualifies is refused here, so a revoked peer's item can
        // neither start a turn nor fire a cancel. The schedule below acts only on the
        // items this decision found qualified: work that arrived after its read waits
        // for the next decision.
        let fenced = {
            let receiver = Arc::clone(&self.receiver);
            tokio::task::spawn_blocking(move || receiver.fence())
                .await
                .unwrap_or_default()
        };
        let scheduled = self
            .receiver
            .schedule_fenced(boundary, running.as_ref(), &fenced);
        let mut ran = Ran {
            cancelled: scheduled.cancelled,
            held: scheduled.held.len(),
            refused: scheduled.refused.len() + fenced.retired.len(),
            ..Ran::default()
        };
        let mut fired = scheduled.cancelled;
        // The replacement is gated from the instant its interrupt was selected. If this
        // run is dropped before it judges, the gate closes on the failure side.
        let mut judge = scheduled.replacement.map(|replacement| CleanupJudge {
            receiver: &self.receiver,
            replacement,
            judged: false,
        });
        if let (Some(pending), Some(judge)) = (&scheduled.pending_cancel, judge.as_mut()) {
            // The selected interrupt's own grant is decided afresh at the cancellation
            // boundary, immediately before the token is fired.
            let receiver = Arc::clone(&self.receiver);
            let pending = pending.clone();
            let bound = self.cleanup_bound;
            fired = tokio::task::spawn_blocking(move || receiver.commit_cancel(&pending, bound))
                .await
                .unwrap_or(false);
            ran.cancelled = fired;
            if !fired {
                ran.refused += 1;
                judge.settle(false);
            }
        }
        if let (true, Some(mut judge)) = (fired, judge) {
            // The receiver gates the staged replacement from the moment its cancel was
            // selected; it opens only when the cancelled generation's cleanup is proved,
            // for this run and for any concurrent turn-end nudge alike.
            let generation = running.as_ref().map_or(0, |turn| turn.generation);
            let proved = matches!(
                tokio::time::timeout(self.cleanup_bound, self.port.turn_ended(generation)).await,
                Ok(true)
            );
            judge.settle(proved);
            if !proved {
                ran.cleanup_failed = true;
                return ran;
            }
        }
        // Staged work needs a turn of its own only when it is a wake and nothing is
        // running to carry it (a steer staged during a busy turn rides that turn).
        if let Some((principal, wake_id, incarnation)) = self.receiver.staged_wake_claim()
            && self.port.idle()
        {
            // Only the wake this run asked a turn for is withdrawn: one staged since is not
            // ours.
            match self.port.start_turn_outcome().await {
                StartOutcome::Started => ran.started = true,
                StartOutcome::Busy => {
                    ran.requeued = self
                        .receiver
                        .requeue_claim(&principal, wake_id, incarnation);
                    if !ran.requeued {
                        self.receiver
                            .unstage_claim(&principal, wake_id, incarnation);
                    }
                }
                StartOutcome::Gone => {
                    self.receiver
                        .unstage_claim(&principal, wake_id, incarnation);
                }
            }
        }
        ran
    }
}

async fn deadline_timer(
    scheduler: std::sync::Weak<ConversationScheduler>,
    changed: Arc<tokio::sync::Notify>,
) {
    // The deadline an idle decision was last run for. If it did not retire that item (one
    // already handed to a request is beyond expiry), waiting on the same time again would
    // spin: the next change is what ends this.
    let mut acted_on = None;
    loop {
        let woken = changed.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        let Some(this) = scheduler.upgrade() else {
            return;
        };
        let next = this.receiver.next_deadline_ms();
        let due_in = next
            .filter(|at| acted_on != Some(*at))
            .map(|at| Duration::from_millis(at.saturating_sub(this.receiver.now_ms())));
        drop(this);
        match due_in {
            None => woken.await,
            Some(wait) => {
                if tokio::time::timeout(wait, woken).await.is_err() {
                    let Some(this) = scheduler.upgrade() else {
                        return;
                    };
                    acted_on = next;
                    // What ran out is retired first, whatever the session is doing: a
                    // staged wake would stop a whole decision before it got there. The
                    // ordinary decision follows only when something was retired, as the
                    // room it leaves may let other work start.
                    if this.receiver.retire_expired() > 0 {
                        this.run(Boundary::Idle).await;
                    }
                }
            }
        }
    }
}

/// Settles the receiver's cleanup gate exactly once, as unproved if the run that
/// opened it never got to judge.
struct CleanupJudge<'a> {
    receiver: &'a ConversationReceiver,
    /// The exact staged replacement this run's cancel is waiting on.
    replacement: u64,
    judged: bool,
}

impl CleanupJudge<'_> {
    fn settle(&mut self, proved: bool) {
        self.judged = true;
        self.receiver.cleanup_settled(self.replacement, proved);
    }
}

impl Drop for CleanupJudge<'_> {
    fn drop(&mut self) {
        if !self.judged {
            self.receiver.cleanup_settled(self.replacement, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::time::Instant;

    use super::*;
    use crate::adapters::conversation::policy::ConversationPolicy;
    use crate::adapters::conversation::receiver::{Admission, LocalArrival, LocalIntent};
    use crate::domain::models::PeerId;
    use crate::domain::models::conversation_delivery::{
        DeliveryMode, DeliveryReceipt, ItemKey, LocalPrincipal, MessageId, PrincipalKey,
        RefusalReason, SessionIncarnation, ThreadId,
    };
    use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
    use crate::domain::services::conversation_mailbox::Startup;
    use crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook as _;

    const START_MS: u64 = 1_000;

    struct NoPairing;

    impl GrantAuthority for NoPairing {
        fn qualified(&self, _: &PeerId) -> Option<QualifiedGrant> {
            None
        }
    }

    /// An idle session that only counts how often the scheduler looked at it.
    #[derive(Default)]
    struct CountingPort {
        runs: AtomicUsize,
    }

    #[async_trait]
    impl ConversationTurnPort for CountingPort {
        fn idle(&self) -> bool {
            true
        }
        async fn running_turn(&self) -> Option<RunningTurn> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            None
        }
        async fn turn_ended(&self, _: u64) -> bool {
            true
        }
        async fn start_turn(&self) -> bool {
            false
        }
    }

    struct Rig {
        receiver: Arc<ConversationReceiver>,
        clock: Arc<AtomicU64>,
        port: Arc<CountingPort>,
        _scheduler: Arc<ConversationScheduler>,
    }

    impl Rig {
        /// A receiver on an injected clock, held by default, with the deadline timer
        /// watching it.
        fn start() -> Self {
            let clock = Arc::new(AtomicU64::new(START_MS));
            let ticking = Arc::clone(&clock);
            let receiver = Arc::new(ConversationReceiver::new(
                LocalPrincipal::parse("hq").unwrap(),
                SessionIncarnation::from_bytes([1; 16]),
                ConversationPolicy::disabled(),
                Startup::ProvenFresh,
                Arc::new(move || ticking.load(Ordering::SeqCst)),
                Arc::new(NoPairing),
            ));
            assert!(receiver.bind_session(LocalPrincipal::parse("session-aaaa").unwrap()));
            let port = Arc::new(CountingPort::default());
            let scheduler = Arc::new(ConversationScheduler::new(
                Arc::clone(&receiver),
                port.clone(),
            ));
            scheduler.watch_deadlines();
            Self {
                receiver,
                clock,
                port,
                _scheduler: scheduler,
            }
        }

        /// A text from `session-bbbb` valid for `lifetime_ms` from now; held (the default).
        fn send(&self, id: &str, lifetime_ms: u64) -> ItemKey {
            let admission = self.receiver.admit_local(LocalArrival {
                source: LocalPrincipal::parse("session-bbbb").unwrap(),
                display_id: "b1b2c3d4".to_owned(),
                thread: ThreadId::parse("t").unwrap(),
                message: MessageId::parse(id).unwrap(),
                mode: DeliveryMode::Steer,
                source_incarnation: SessionIncarnation::from_bytes([2; 16]),
                destination_incarnation: self.receiver.incarnation(),
                body: "hello".to_owned(),
                lifetime_ms,
                arrived: Instant::now(),
                intent: LocalIntent::Text,
            });
            assert!(matches!(admission, Admission::Decided(_)), "{admission:?}");
            ItemKey {
                principal: PrincipalKey::Local(LocalPrincipal::parse("session-bbbb").unwrap()),
                message: MessageId::parse(id).unwrap(),
            }
        }

        fn receipt(&self, key: &ItemKey) -> Option<DeliveryReceipt> {
            self.receiver
                .with_mailbox(|mailbox| mailbox.receipt_of(key))
        }

        /// Move the receiver's clock to `at` and the runtime's by the same distance.
        async fn pass_to(&self, at: u64) {
            let from = self.clock.swap(at, Ordering::SeqCst);
            tokio::time::advance(Duration::from_millis(at - from)).await;
            self.let_the_timer_run().await;
        }

        fn deadline(&self) -> u64 {
            self.receiver.next_deadline_ms().expect("an item waits")
        }

        async fn let_the_timer_run(&self) {
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }
        }

        /// Wait (in real time: the decision fences on a blocking worker) until `done`.
        async fn until(&self, done: impl Fn() -> bool) {
            for _ in 0..5_000 {
                if done() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
                tokio::task::yield_now().await;
            }
            panic!("the condition never held");
        }

        fn runs(&self) -> usize {
            self.port.runs.load(Ordering::SeqCst)
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_receiver_retires_a_held_item_at_its_deadline_and_not_before() {
        let rig = Rig::start();
        let key = rig.send("m1", 60_000);
        assert!(matches!(rig.receipt(&key), Some(DeliveryReceipt::Held(_))));
        let deadline = rig.deadline();
        rig.let_the_timer_run().await;

        rig.pass_to(deadline - 1).await;
        assert_eq!(
            rig.runs(),
            0,
            "nothing looked at the session before the deadline"
        );
        assert!(matches!(rig.receipt(&key), Some(DeliveryReceipt::Held(_))));

        rig.pass_to(deadline).await;
        rig.until(|| rig.receipt(&key) == Some(DeliveryReceipt::Refused(RefusalReason::Expired)))
            .await;
        assert_eq!(rig.runs(), 1, "one decision, made at the deadline");
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_waiting_means_no_wake_up_however_long_the_session_idles() {
        let rig = Rig::start();
        rig.let_the_timer_run().await;
        rig.pass_to(START_MS + 10 * 3_600_000).await;
        assert_eq!(rig.runs(), 0);

        // An item that arrives later is waited for, and once retired the timer rests again.
        let key = rig.send("m1", 1_000);
        let deadline = rig.deadline();
        rig.let_the_timer_run().await;
        rig.pass_to(deadline).await;
        rig.until(|| rig.receipt(&key) == Some(DeliveryReceipt::Refused(RefusalReason::Expired)))
            .await;
        let after_expiry = rig.runs();
        assert_eq!(after_expiry, 1);
        rig.pass_to(deadline + 10 * 3_600_000).await;
        assert_eq!(rig.runs(), after_expiry);
    }

    /// A steer is staged for the running turn when another held item runs out: the staged
    /// wake stops a whole scheduling decision before it expires anything, but the sender of
    /// the held item is still told at its deadline.
    #[tokio::test(start_paused = true)]
    async fn a_held_item_expires_on_time_while_a_wake_is_staged() {
        use crate::adapters::conversation::policy::Accept;
        use crate::domain::services::conversation_mailbox::Boundary;

        let rig = Rig::start();
        let held = rig.send("held", 5_000);
        let deadline = rig.deadline();
        rig.receiver.set_session_policy(Accept::Allow);
        rig.receiver.step_began();
        rig.send("steer", 60_000);
        let turn = RunningTurn {
            generation: 1,
            token: None,
        };
        let scheduled = rig.receiver.schedule(Boundary::StepResult, Some(&turn));
        assert!(scheduled.staged, "{scheduled:?}");
        assert!(matches!(rig.receipt(&held), Some(DeliveryReceipt::Held(_))));
        rig.let_the_timer_run().await;

        rig.pass_to(deadline).await;
        rig.until(|| rig.receipt(&held) == Some(DeliveryReceipt::Refused(RefusalReason::Expired)))
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_nearer_deadline_that_arrives_later_is_the_one_waited_for() {
        let rig = Rig::start();
        let far = rig.send("far", 60_000);
        let far_deadline = rig.deadline();
        rig.let_the_timer_run().await;
        let near = rig.send("near", 5_000);
        let near_deadline = rig.deadline();
        assert!(near_deadline < far_deadline);
        rig.let_the_timer_run().await;

        rig.pass_to(near_deadline).await;
        rig.until(|| rig.receipt(&near) == Some(DeliveryReceipt::Refused(RefusalReason::Expired)))
            .await;
        assert!(
            matches!(rig.receipt(&far), Some(DeliveryReceipt::Held(_))),
            "the later item is still waiting"
        );

        rig.pass_to(far_deadline).await;
        rig.until(|| rig.receipt(&far) == Some(DeliveryReceipt::Refused(RefusalReason::Expired)))
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_receiver_retires_a_whole_group_at_its_earliest_deadline() {
        use crate::adapters::conversation::test_support::{
            OWNED_PRINCIPAL, owned_destination, owned_group, owned_member,
        };
        use crate::domain::models::conversation_delivery::SendHandle;
        const SESSION: &str = "session-aaaa";
        let rig = Rig::start();
        let handle = SendHandle::authorize(owned_destination(&rig.receiver, SESSION));
        let group = owned_group(
            &rig.receiver,
            SESSION,
            "g1",
            vec![
                owned_member(&rig.receiver, SESSION, "a", 5_000),
                owned_member(&rig.receiver, SESSION, "b", 60_000),
            ],
        );
        rig.receiver.submit_owned(&handle, group).unwrap();
        let key = |message: &str| ItemKey {
            principal: PrincipalKey::Local(LocalPrincipal::parse(OWNED_PRINCIPAL).unwrap()),
            message: MessageId::parse(message).unwrap(),
        };
        let deadline = rig.deadline();
        assert_eq!(deadline, START_MS + 5_000, "the earliest member sets it");
        rig.let_the_timer_run().await;

        rig.pass_to(deadline).await;
        rig.until(|| {
            rig.receipt(&key("a")) == Some(DeliveryReceipt::Refused(RefusalReason::Expired))
        })
        .await;
        assert_eq!(
            rig.receipt(&key("b")),
            Some(DeliveryReceipt::Refused(RefusalReason::GroupRetired)),
            "the member that had time left went with its group"
        );
        assert_eq!(rig.runs(), 1);
        assert!(rig.receiver.next_deadline_ms().is_none());
    }

    /// A port whose turn never starts, for the stated reason.
    struct Declining(StartOutcome);

    #[async_trait]
    impl ConversationTurnPort for Declining {
        fn idle(&self) -> bool {
            true
        }
        async fn running_turn(&self) -> Option<RunningTurn> {
            None
        }
        async fn turn_ended(&self, _: u64) -> bool {
            true
        }
        async fn start_turn(&self) -> bool {
            false
        }
        async fn start_turn_outcome(&self) -> StartOutcome {
            self.0
        }
    }

    /// A session whose scheduler asks `reason`'s port to start the turn of a queued group
    /// (`owned`) or of a session's single item, then runs once at idle.
    async fn run_declined(reason: StartOutcome, owned: bool) -> (Ran, Arc<ConversationReceiver>) {
        use crate::adapters::conversation::test_support::{
            inject_local, owned_destination, owned_group, owned_member,
        };
        use crate::domain::models::conversation_delivery::SendHandle;
        const SESSION: &str = "session-aaaa";
        let receiver = Arc::new(ConversationReceiver::new(
            LocalPrincipal::parse("hq").unwrap(),
            SessionIncarnation::from_bytes([1; 16]),
            ConversationPolicy::disabled(),
            Startup::ProvenFresh,
            Arc::new(|| START_MS),
            Arc::new(NoPairing),
        ));
        assert!(receiver.bind_session(LocalPrincipal::parse(SESSION).unwrap()));
        if owned {
            let handle = SendHandle::authorize(owned_destination(&receiver, SESSION));
            let members = vec![
                owned_member(&receiver, SESSION, "a", 60_000),
                owned_member(&receiver, SESSION, "b", 60_000),
            ];
            let group = owned_group(&receiver, SESSION, "g1", members);
            receiver.submit_owned(&handle, group).unwrap();
        } else {
            inject_local(&receiver, "bb", "session-bbbb", "m1", "hello", true);
        }
        let scheduler =
            ConversationScheduler::new(Arc::clone(&receiver), Arc::new(Declining(reason)));
        let ran = scheduler.run(Boundary::Idle).await;
        (ran, receiver)
    }

    fn owned_receipt(receiver: &ConversationReceiver, message: &str) -> Option<DeliveryReceipt> {
        use crate::adapters::conversation::test_support::OWNED_PRINCIPAL;
        let key = ItemKey {
            principal: PrincipalKey::Local(LocalPrincipal::parse(OWNED_PRINCIPAL).unwrap()),
            message: MessageId::parse(message).unwrap(),
        };
        receiver.with_mailbox(|mailbox| mailbox.receipt_of(&key))
    }

    #[tokio::test]
    async fn a_busy_port_puts_an_owned_group_back_and_a_gone_port_refuses_it() {
        let (busy, receiver) = run_declined(StartOutcome::Busy, true).await;
        assert!(busy.requeued && !busy.started);
        assert!(!receiver.wake_staged());
        for message in ["a", "b"] {
            assert_eq!(
                owned_receipt(&receiver, message),
                Some(DeliveryReceipt::Queued)
            );
        }

        let (gone, receiver) = run_declined(StartOutcome::Gone, true).await;
        assert!(!gone.requeued);
        for message in ["a", "b"] {
            assert_eq!(
                owned_receipt(&receiver, message),
                Some(DeliveryReceipt::Refused(RefusalReason::NotDispatched))
            );
        }
    }

    #[tokio::test]
    async fn a_busy_port_leaves_a_sessions_item_to_today_s_behaviour() {
        let (ran, receiver) = run_declined(StartOutcome::Busy, false).await;
        assert!(!ran.requeued, "only an owned group is requeued");
        assert!(!receiver.wake_staged(), "the wake was unstaged as before");
        let key = ItemKey {
            principal: PrincipalKey::Local(LocalPrincipal::parse("session-bbbb").unwrap()),
            message: MessageId::parse("m1").unwrap(),
        };
        assert_eq!(
            receiver.with_mailbox(|mailbox| mailbox.receipt_of(&key)),
            Some(DeliveryReceipt::Refused(RefusalReason::NotDispatched))
        );
    }
}
