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
use crate::infrastructure::runtime::tui_turn_lifecycle::ConversationRequestHook;

/// What the scheduler needs from the session that runs turns.
#[async_trait]
pub trait ConversationTurnPort: Send + Sync {
    /// Nothing is running on the session right now.
    fn idle(&self) -> bool;
    /// The running turn's cancellation token, when that turn may be cancelled for an
    /// authorized interrupt.
    async fn running_turn(&self) -> Option<CancellationToken>;
    /// Resolves once the turn that was running has ended and been cleaned up.
    async fn turn_ended(&self);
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

    async fn running_turn(&self) -> Option<CancellationToken> {
        self.server.upgrade()?.running_conversation_turn().await
    }

    async fn turn_ended(&self) {
        if let Some(server) = self.server.upgrade() {
            // The turn lock is held until the turn has settled and cleaned up.
            drop(server.turn_serial.lock().await);
        }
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
        // An arrival that finds a turn running is never an idle start; and an idle
        // start only on an idle session, so a turn that began meanwhile is not raced.
        let boundary = match boundary {
            Boundary::Idle if !self.port.idle() => Boundary::StepResult,
            other => other,
        };
        let running = self.port.running_turn().await;
        let scheduled = self.receiver.schedule(boundary, running.as_ref());
        let mut ran = Ran {
            cancelled: scheduled.cancelled,
            held: scheduled.held.len(),
            refused: scheduled.refused.len(),
            ..Ran::default()
        };
        if scheduled.cancelled
            && tokio::time::timeout(self.cleanup_bound, self.port.turn_ended())
                .await
                .is_err()
        {
            self.receiver.unstage();
            ran.cleanup_failed = true;
            return ran;
        }
        // Staged work needs a turn of its own only when nothing is running to carry it
        // (a steer staged during a busy turn rides that turn's next request).
        if ConversationRequestHook::staged(self.receiver.as_ref()) && self.port.idle() {
            if self.port.start_turn().await {
                ran.started = true;
            } else {
                self.receiver.unstage();
            }
        }
        ran
    }
}
