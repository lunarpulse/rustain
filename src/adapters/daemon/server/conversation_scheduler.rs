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

use super::rap_inbound::ConversationReceiver;
use crate::domain::services::conversation_mailbox::Boundary;

/// The turn running when the scheduler sampled the session: its generation and, only
/// when that turn may be cancelled for an authorized interrupt, its token. Token and
/// generation come from one read, so they always name the same turn.
#[derive(Clone, Debug)]
pub struct RunningTurn {
    pub generation: u64,
    pub token: Option<CancellationToken>,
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
}

/// The daemon session's own turns, as the scheduler drives them: the one
/// conversation's `turn_serial`, active-turn slot and wake turn. Holds the server
/// weakly so a scheduler never keeps a shut-down daemon alive.
pub struct DaemonSessionTurns {
    server: std::sync::Weak<super::AttachServer>,
}

impl DaemonSessionTurns {
    #[must_use]
    pub fn new(server: std::sync::Weak<super::AttachServer>) -> Self {
        Self { server }
    }
}

#[async_trait]
impl ConversationTurnPort for DaemonSessionTurns {
    fn idle(&self) -> bool {
        self.server.upgrade().is_some_and(|server| {
            !server
                .operator_turn_active
                .load(std::sync::atomic::Ordering::Acquire)
                && server.turn_serial.try_lock().is_ok()
        })
    }

    async fn running_turn(&self) -> Option<RunningTurn> {
        self.server.upgrade()?.running_conversation_turn().await
    }

    async fn turn_ended(&self, generation: u64) -> bool {
        let Some(server) = self.server.upgrade() else {
            return false;
        };
        // The turn lock is held until the turn has settled; what it says about
        // cleanup is the outcome the cancelled generation itself recorded.
        drop(server.turn_serial.lock().await);
        !server.cleanup_unproved(generation)
    }

    async fn start_turn(&self) -> bool {
        match self.server.upgrade() {
            Some(server) => server.drive_wake_turn().await,
            None => false,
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
            fired = tokio::task::spawn_blocking(move || receiver.commit_cancel(&pending))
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
        if self.receiver.wake_staged() && self.port.idle() {
            if self.port.start_turn().await {
                ran.started = true;
            } else {
                self.receiver.unstage();
            }
        }
        ran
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
