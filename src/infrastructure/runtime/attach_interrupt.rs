//! Attached-host stop capability, client side (Story 21.2 A4 / AC8).
//!
//! The daemon projects the live terminal turn's generation to the writer
//! ([`DaemonFrame::ActiveTurn`]); the attached host's Ctrl+C arm asks
//! [`AttachedInterrupt::interrupt_frame`] for the control to send and the
//! reader arm feeds every `ActiveTurn` / `InterruptResult` frame back through
//! [`AttachedInterrupt::apply`]. The generation is a stale-target fence only:
//! authorization is the daemon's, and a refusal is shown honestly as an
//! Advisory notice (the connection and the turn it names are untouched).

use crate::adapters::daemon::protocol::{
    ClientFrame, DaemonFrame, InterruptOutcome, InterruptRefusal, SteerOutcome, TurnGeneration,
};
use crate::domain::models::NoticeLevel;

/// One user-visible line about a stop request. Always [`NoticeLevel::Advisory`]:
/// it never ends or alters the turn it describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InterruptNotice {
    pub(crate) level: NoticeLevel,
    pub(crate) text: String,
}

impl InterruptNotice {
    fn advisory(text: impl Into<String>) -> Self {
        Self {
            level: NoticeLevel::Advisory,
            text: text.into(),
        }
    }
}

/// Copy for the Ctrl+C that has nothing to send: the host calls this when
/// [`AttachedInterrupt::interrupt_frame`] returned `None`.
pub(crate) fn nothing_to_stop_notice(read_only: bool) -> InterruptNotice {
    InterruptNotice::advisory(if read_only {
        InterruptRefusal::ReadOnly.to_string()
    } else {
        InterruptRefusal::NoActiveTurn.to_string()
    })
}

/// The projected live terminal-turn generation for one attachment.
#[derive(Debug, Default)]
pub(crate) struct AttachedInterrupt {
    read_only: bool,
    generation: Option<TurnGeneration>,
    /// Story 23.9: the last `/steer` request number sent. Strictly increasing per connection
    /// and never reused, whatever the daemon answered.
    last_steer: std::sync::atomic::AtomicU32,
    /// Steering the daemon queued and has not yet said was sent or not sent.
    queued_steers: std::collections::BTreeSet<u32>,
}

/// `Steering sent` for the first command, `Steering sent (n)` after, as the local TUI words it.
fn numbered(base: &str, ordinal: u32) -> String {
    if ordinal <= 1 {
        base.to_owned()
    } else {
        format!("{base} ({ordinal})")
    }
}

impl AttachedInterrupt {
    /// `read_only` attachments never offer a stop control (the daemon refuses
    /// one regardless; this only avoids sending it).
    pub(crate) fn new(read_only: bool) -> Self {
        Self {
            read_only,
            generation: None,
            ..Self::default()
        }
    }

    /// The `/steer <text>` control for the live terminal turn (Story 23.9), or the refusal to
    /// show with nothing sent. The daemon alone decides authority; this only avoids sending
    /// what cannot work and mints the next request number.
    pub(crate) fn steer_frame(&self, text: Option<&str>) -> Result<ClientFrame, String> {
        use std::sync::atomic::Ordering::Relaxed;
        // Every command takes a number, refused or not (as the local TUI numbers them); a
        // number is never reused.
        let ordinal = self.last_steer.fetch_add(1, Relaxed).saturating_add(1);
        if self.read_only {
            return Err(numbered("Steering needs this writable tab", ordinal));
        }
        let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) else {
            return Err(numbered("Usage: /steer <text>", ordinal));
        };
        let Some(generation) = self.generation else {
            return Err(numbered("No active turn to steer.", ordinal));
        };
        Ok(ClientFrame::Steer {
            request: ordinal,
            generation,
            text: text.to_owned(),
        })
    }

    /// The connection closed: steering the daemon queued but never settled is unconfirmed,
    /// neither sent nor certainly not sent.
    pub(crate) fn unconfirmed_notice(&mut self) -> Option<InterruptNotice> {
        (!std::mem::take(&mut self.queued_steers).is_empty()).then(|| {
            InterruptNotice::advisory(
                "Steering delivery unconfirmed: the connection closed before the daemon said whether it was sent",
            )
        })
    }

    /// The daemon projected a live terminal-origin turn to this writer.
    pub(crate) fn turn_projected(&self) -> bool {
        self.generation.is_some()
    }

    /// The stop control for the currently projected terminal turn, if any.
    /// Pure: sending it twice is answered honestly by the daemon.
    pub(crate) fn interrupt_frame(&self) -> Option<ClientFrame> {
        if self.read_only {
            return None;
        }
        self.generation
            .map(|generation| ClientFrame::InterruptTurn { generation })
    }

    /// Feed one daemon frame. Returns the notice to show, if any. Frames that
    /// are not part of the interrupt capability are ignored.
    pub(crate) fn apply(&mut self, frame: &DaemonFrame) -> Option<InterruptNotice> {
        match frame {
            DaemonFrame::ActiveTurn { generation } => {
                self.generation = *generation;
                None
            }
            DaemonFrame::InterruptResult {
                generation,
                outcome: InterruptOutcome::Interrupted,
            } => {
                // The turn's terminal event (and `ActiveTurn { None }`) follow;
                // keep the generation so a repeat press is answered honestly.
                let _ = generation;
                None
            }
            DaemonFrame::InterruptResult {
                generation,
                outcome: InterruptOutcome::Refused { reason },
            } => {
                // A refusal about the generation we hold means that target is
                // not interruptible by us; one about an older press must not
                // clear a newer projection.
                if self.generation == Some(*generation)
                    && *reason != InterruptRefusal::AlreadyInterrupted
                {
                    self.generation = None;
                }
                Some(InterruptNotice::advisory(reason.to_string()))
            }
            DaemonFrame::SteerOutcome { request, outcome } => {
                let (level, text) = match outcome {
                    SteerOutcome::Queued => {
                        self.queued_steers.insert(*request);
                        (NoticeLevel::Info, numbered("Steering queued", *request))
                    }
                    SteerOutcome::Sent => {
                        self.queued_steers.remove(request);
                        (NoticeLevel::Info, numbered("Steering sent", *request))
                    }
                    SteerOutcome::NotSent => {
                        self.queued_steers.remove(request);
                        (
                            NoticeLevel::Advisory,
                            numbered("Steering was not sent", *request),
                        )
                    }
                    SteerOutcome::Refused { reason } => (
                        NoticeLevel::Advisory,
                        numbered(&reason.to_string(), *request),
                    ),
                };
                Some(InterruptNotice { level, text })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn projected(generation: u64) -> DaemonFrame {
        DaemonFrame::ActiveTurn {
            generation: Some(TurnGeneration(generation)),
        }
    }

    #[test]
    fn story21_2_interrupt_frame_needs_a_projected_generation() {
        let mut state = AttachedInterrupt::new(false);
        assert!(state.interrupt_frame().is_none(), "nothing projected yet");
        assert!(state.apply(&projected(4)).is_none());
        assert!(matches!(
            state.interrupt_frame(),
            Some(ClientFrame::InterruptTurn {
                generation: TurnGeneration(4)
            })
        ));
        assert!(
            state
                .apply(&DaemonFrame::ActiveTurn { generation: None })
                .is_none()
        );
        assert!(
            state.interrupt_frame().is_none(),
            "turn end clears the target"
        );
    }

    #[test]
    fn story21_2_read_only_attachment_never_offers_a_stop() {
        let mut state = AttachedInterrupt::new(true);
        state.apply(&projected(1));
        assert!(state.interrupt_frame().is_none());
        let notice = nothing_to_stop_notice(true);
        assert_eq!(notice.level, NoticeLevel::Advisory);
        assert_eq!(notice.text, InterruptRefusal::ReadOnly.to_string());
    }

    #[test]
    fn story21_2_refusal_is_an_advisory_notice_and_clears_a_dead_target() {
        for reason in [
            InterruptRefusal::Stale,
            InterruptRefusal::NoActiveTurn,
            InterruptRefusal::NotWriter,
            InterruptRefusal::ReadOnly,
            InterruptRefusal::PeerTier,
            InterruptRefusal::WrongOrigin,
        ] {
            let mut state = AttachedInterrupt::new(false);
            state.apply(&projected(2));
            let notice = state
                .apply(&DaemonFrame::InterruptResult {
                    generation: TurnGeneration(2),
                    outcome: InterruptOutcome::Refused { reason },
                })
                .expect("a refusal is shown, never swallowed");
            assert_eq!(notice.level, NoticeLevel::Advisory);
            assert_eq!(notice.text, reason.to_string());
            assert!(!notice.level.is_turn_fatal(), "the turn keeps running");
            assert!(state.interrupt_frame().is_none(), "{reason:?} clears");
        }
    }

    #[test]
    fn story21_2_duplicate_refusal_keeps_the_settling_target() {
        let mut state = AttachedInterrupt::new(false);
        state.apply(&projected(3));
        let notice = state
            .apply(&DaemonFrame::InterruptResult {
                generation: TurnGeneration(3),
                outcome: InterruptOutcome::Refused {
                    reason: InterruptRefusal::AlreadyInterrupted,
                },
            })
            .expect("duplicate stop is acknowledged");
        assert_eq!(
            notice.text,
            InterruptRefusal::AlreadyInterrupted.to_string()
        );
        assert!(state.interrupt_frame().is_some());
    }

    #[test]
    fn story21_2_late_refusal_for_an_older_turn_keeps_the_newer_target() {
        let mut state = AttachedInterrupt::new(false);
        state.apply(&projected(5));
        state.apply(&projected(6));
        state.apply(&DaemonFrame::InterruptResult {
            generation: TurnGeneration(5),
            outcome: InterruptOutcome::Refused {
                reason: InterruptRefusal::Stale,
            },
        });
        assert!(matches!(
            state.interrupt_frame(),
            Some(ClientFrame::InterruptTurn {
                generation: TurnGeneration(6)
            })
        ));
    }

    #[test]
    fn story21_2_successful_stop_is_silent_and_keeps_the_target_until_turn_end() {
        let mut state = AttachedInterrupt::new(false);
        state.apply(&projected(8));
        assert!(
            state
                .apply(&DaemonFrame::InterruptResult {
                    generation: TurnGeneration(8),
                    outcome: InterruptOutcome::Interrupted,
                })
                .is_none()
        );
        assert!(state.interrupt_frame().is_some());
        state.apply(&DaemonFrame::ActiveTurn { generation: None });
        assert!(state.interrupt_frame().is_none());
    }

    fn steer_request(state: &AttachedInterrupt, text: &str) -> Result<u32, String> {
        match state.steer_frame(Some(text)) {
            Ok(ClientFrame::Steer { request, .. }) => Ok(request),
            Ok(other) => panic!("not a steer: {other:?}"),
            Err(refusal) => Err(refusal),
        }
    }

    /// Story 23.9: a steer needs a writable attachment, text and a projected turn; every
    /// command takes the next number, refused or not, and a number is never reused.
    #[test]
    fn story23_9_steer_frames_need_a_writer_text_and_a_live_turn_and_never_reuse_a_number() {
        let mut state = AttachedInterrupt::new(false);
        assert_eq!(
            steer_request(&state, "x").unwrap_err(),
            "No active turn to steer."
        );
        state.apply(&projected(3));
        assert_eq!(
            state.steer_frame(None).unwrap_err(),
            "Usage: /steer <text> (2)"
        );
        assert_eq!(steer_request(&state, "  x  "), Ok(3));
        assert_eq!(steer_request(&state, "y"), Ok(4));
        let Ok(ClientFrame::Steer {
            generation, text, ..
        }) = state.steer_frame(Some(" z "))
        else {
            panic!("a steer");
        };
        assert_eq!((generation, text.as_str()), (TurnGeneration(3), "z"));
        let mut read_only = AttachedInterrupt::new(true);
        read_only.apply(&projected(3));
        assert_eq!(
            steer_request(&read_only, "x").unwrap_err(),
            "Steering needs this writable tab"
        );
    }

    /// The daemon's answers become body-free notices; a `queued` that never settles is reported
    /// unconfirmed when the connection closes, and a settled one is not.
    #[test]
    fn story23_9_outcomes_become_notices_and_an_unsettled_queue_is_unconfirmed_at_close() {
        use crate::adapters::daemon::protocol::SteerRefusal;
        let mut state = AttachedInterrupt::new(false);
        let outcome = |request, outcome| DaemonFrame::SteerOutcome { request, outcome };
        let queued = state.apply(&outcome(1, SteerOutcome::Queued)).unwrap();
        assert_eq!(queued.text, "Steering queued");
        let sent = state.apply(&outcome(1, SteerOutcome::Sent)).unwrap();
        assert_eq!(
            (sent.text.as_str(), sent.level),
            ("Steering sent", NoticeLevel::Info)
        );
        assert!(
            state.unconfirmed_notice().is_none(),
            "settled: nothing unconfirmed"
        );
        state.apply(&outcome(2, SteerOutcome::Queued));
        let not_sent = state.apply(&outcome(2, SteerOutcome::NotSent)).unwrap();
        assert_eq!(not_sent.text, "Steering was not sent (2)");
        let refusal = state
            .apply(&outcome(
                3,
                SteerOutcome::Refused {
                    reason: SteerRefusal::Occupied,
                },
            ))
            .unwrap();
        assert_eq!(
            refusal.text,
            "A steering message is already waiting for this turn. (3)"
        );
        state.apply(&outcome(4, SteerOutcome::Queued));
        let lost = state.unconfirmed_notice().expect("queued, never settled");
        assert!(lost.text.contains("unconfirmed"));
        assert!(state.unconfirmed_notice().is_none(), "reported once");
    }
}
