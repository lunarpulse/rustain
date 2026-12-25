//! Story 27.2 slice 3 (3A): the one place a follow-up claims a child that is parked.
//!
//! A child parked by the operator (`Op::Pause`, observed as `Suspended`) waits for a
//! command. Two parties may want to end that wait: the operator's manual resume, which
//! continues the old request, and a follow-up, which gives the same live attempt a new one.
//! Both go through this slot, under one lock, so exactly one of them wins:
//!
//! * the child [`park`](ParkSlot::park)s when it starts waiting and [`release`](ParkSlot::release)s
//!   when a resume is processed; a claim installed before that moment is handed to the child,
//!   which puts the new request into its conversation *before* it continues, so the old request
//!   is never dispatched on its own;
//! * a follow-up [`claim`](ParkSlot::claim)s only while the child is parked and nothing else
//!   has claimed it, and learns on a channel whether the child took the request over;
//! * when the child ends, [`close`](ParkSlot::close) refuses every later claim and tells a
//!   claim that was never taken over that it did not happen.

use std::sync::Arc;

use parking_lot::Mutex; // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: a table step that never awaits; the claim and the resume must be one step. Story 27.2.
use tokio::sync::oneshot;

/// What the child did with a claim it was handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimAnswer {
    /// The new request is in the child's conversation; the old one will not run on its own.
    Installed,
    /// The child ended before it took the request over: nothing happened.
    NotInstalled,
}

/// Why a claim was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimRefusal {
    /// The child is running, or already resumed: there is no park to claim.
    NotParked,
    /// Another follow-up claimed this park first.
    Taken,
    /// The child has ended.
    Closed,
}

struct Claim {
    prompt: String,
    on_install: Box<dyn FnOnce() + Send>,
    ack: oneshot::Sender<ClaimAnswer>,
}

#[derive(Default)]
struct State {
    parked: bool,
    closed: bool,
    claim: Option<Claim>,
}

/// A claim the child took over at its resume.
pub struct ClaimedRequest {
    pub prompt: String,
    on_install: Box<dyn FnOnce() + Send>,
    ack: oneshot::Sender<ClaimAnswer>,
}

impl ClaimedRequest {
    /// The child has put the request into its conversation. Runs the claimant's commit step
    /// (it moves the obligation to the new request) and then tells the claimant.
    pub fn installed(self) {
        (self.on_install)();
        let _ = self.ack.send(ClaimAnswer::Installed);
    }
}

pub struct ParkSlot {
    state: Mutex<State>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: see the import above.
}

impl ParkSlot {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::default()), // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: see the import above.
        })
    }

    /// The child is waiting for a command in its parked state.
    pub fn park(&self) {
        self.state.lock().parked = true;
    }

    /// A resume was processed. Whatever claimed the park is handed over; with none this is
    /// the operator's plain resume of the old request.
    pub fn release(&self) -> Option<ClaimedRequest> {
        let mut state = self.state.lock();
        state.parked = false;
        state.claim.take().map(|claim| ClaimedRequest {
            prompt: claim.prompt,
            on_install: claim.on_install,
            ack: claim.ack,
        })
    }

    /// Whether the child waits parked and unclaimed right now.
    pub fn is_parked(&self) -> bool {
        let state = self.state.lock();
        state.parked && !state.closed && state.claim.is_none()
    }

    /// Claim the current park for a new request. `on_install` runs once, when the child has
    /// installed the request and before it continues. The caller must then wake the child
    /// (a resume command): either that or the operator's own resume hands the claim over.
    ///
    /// # Errors
    /// [`ClaimRefusal`] when there is no park to claim; nothing changed.
    pub fn claim(
        &self,
        prompt: String,
        on_install: Box<dyn FnOnce() + Send>,
    ) -> Result<oneshot::Receiver<ClaimAnswer>, ClaimRefusal> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(ClaimRefusal::Closed);
        }
        if !state.parked {
            return Err(ClaimRefusal::NotParked);
        }
        if state.claim.is_some() {
            return Err(ClaimRefusal::Taken);
        }
        let (ack, answer) = oneshot::channel();
        state.claim = Some(Claim {
            prompt,
            on_install,
            ack,
        });
        Ok(answer)
    }

    /// The child ended. No claim can be made any more, and one that was never taken over
    /// is answered: it did not happen.
    pub fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        state.parked = false;
        if let Some(claim) = state.claim.take() {
            let _ = claim.ack.send(ClaimAnswer::NotInstalled);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn counted() -> (Arc<AtomicUsize>, Box<dyn FnOnce() + Send>) {
        let count = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&count);
        (
            count,
            Box::new(move || {
                seen.fetch_add(1, Ordering::SeqCst);
            }),
        )
    }

    #[test]
    fn only_a_parked_unclaimed_child_can_be_claimed() {
        let slot = ParkSlot::new();
        assert_eq!(
            slot.claim("a".into(), counted().1).unwrap_err(),
            ClaimRefusal::NotParked
        );
        slot.park();
        assert!(slot.is_parked());
        let first = slot.claim("a".into(), counted().1);
        assert!(first.is_ok());
        assert!(
            !slot.is_parked(),
            "a claimed park is not open to a second claim"
        );
        assert_eq!(
            slot.claim("b".into(), counted().1).unwrap_err(),
            ClaimRefusal::Taken
        );
    }

    #[tokio::test]
    async fn a_resume_hands_the_claim_to_the_child_exactly_once() {
        let slot = ParkSlot::new();
        slot.park();
        let (commits, step) = counted();
        let answer = slot.claim("new request".into(), step).unwrap();
        let claimed = slot.release().expect("the claim is handed over");
        assert_eq!(claimed.prompt, "new request");
        assert_eq!(
            commits.load(Ordering::SeqCst),
            0,
            "not committed until installed"
        );
        claimed.installed();
        assert_eq!(commits.load(Ordering::SeqCst), 1);
        assert_eq!(answer.await, Ok(ClaimAnswer::Installed));
        // A second resume is the operator's plain one.
        assert!(slot.release().is_none());
        assert_eq!(
            slot.claim("late".into(), counted().1).unwrap_err(),
            ClaimRefusal::NotParked
        );
    }

    #[tokio::test]
    async fn a_resume_that_came_first_leaves_nothing_to_claim() {
        let slot = ParkSlot::new();
        slot.park();
        assert!(
            slot.release().is_none(),
            "the operator's resume continues the old request"
        );
        assert_eq!(
            slot.claim("late".into(), counted().1).unwrap_err(),
            ClaimRefusal::NotParked
        );
    }

    #[tokio::test]
    async fn a_child_that_ends_before_taking_the_claim_answers_not_installed() {
        let slot = ParkSlot::new();
        slot.park();
        let (commits, step) = counted();
        let answer = slot.claim("never".into(), step).unwrap();
        slot.close();
        assert_eq!(answer.await, Ok(ClaimAnswer::NotInstalled));
        assert_eq!(
            commits.load(Ordering::SeqCst),
            0,
            "the commit step never ran"
        );
        assert_eq!(
            slot.claim("after".into(), counted().1).unwrap_err(),
            ClaimRefusal::Closed
        );
        assert!(!slot.is_parked());
    }
}
