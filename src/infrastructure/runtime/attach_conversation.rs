//! The attached writer's pairing and paired-conversation frames (Stories 26.2, 26.3, 27.1),
//! kept out of the attach loop so that features that follow have room there.

use crate::adapters::daemon::protocol::DaemonFrame;
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::state::TuiState;

/// Applies the frame when it is one of the pairing's or the paired conversation's answers to
/// this writer, and gives any other frame back untouched.
pub(super) fn route_conversation_frame(
    state: &mut TuiState,
    frame: DaemonFrame,
) -> Option<DaemonFrame> {
    match frame {
        DaemonFrame::PairState { view } => crate::adapters::tui::pair_ui::on_state(state, view),
        DaemonFrame::PairNotice { waiting } => {
            crate::adapters::tui::pair_ui::on_notice(state, waiting);
        }
        DaemonFrame::HeldPeerMessages { outcome } => {
            crate::adapters::tui::conversation_ui::on_held(state, outcome);
        }
        DaemonFrame::PeerOwnerResult { outcome } => {
            crate::adapters::tui::conversation_ui::on_owner(state, outcome);
        }
        DaemonFrame::SessionsResult { outcome } => {
            // The sends read this client's own front door asked for is followed there; any
            // other answer is the operator's `/sessions`, shown as text.
            if !crate::adapters::tui::conversation_ui::on_sessions(state, &outcome) {
                let (refused, text) =
                    crate::adapters::daemon::attach_sessions::outcome_text(&outcome);
                if refused {
                    notifications::warning(state, NoticeSource::Session, text);
                } else {
                    notifications::info(state, NoticeSource::Session, text);
                }
            }
            state.needs_redraw = true;
        }
        frame @ (DaemonFrame::Roster { .. }
        | DaemonFrame::RosterResult { .. }
        | DaemonFrame::InstructResult { .. }) => {
            return super::super::attach_agents::route_roster_frame(state, frame);
        }
        other => return Some(other),
    }
    None
}
