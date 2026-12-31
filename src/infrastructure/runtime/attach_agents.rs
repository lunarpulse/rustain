//! The attached client's routing for the daemon's roster (Story 26.5, U5), kept out of the
//! attach loop and the key front door so features that follow have room there.
//!
//! Routing comes first and the keys last: the frames ([`DaemonFrame::Roster`] and its answers)
//! are applied to the client's copy before the Agents tab, `Enter`, `n` or `Ctrl+X j` mean
//! anything over an attachment. Every request leaves through [`pump`], is named by an exact
//! target and the generation the operator saw, and is judged again by the daemon at its
//! effect: a read-only mirror is sent no rows, so it has nothing to open, answer or send.

use tokio::sync::mpsc;

use crate::adapters::daemon::protocol::{ClientFrame, DaemonFrame};
use crate::adapters::tui::mission_control::{McTab, agents};
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::presentation;
use crate::adapters::tui::roster_client;
use crate::adapters::tui::state::TuiState;

/// Applies the frame when it is the roster or an answer to a request of this client, and gives
/// any other frame back untouched.
pub(crate) fn route_roster_frame(state: &mut TuiState, frame: DaemonFrame) -> Option<DaemonFrame> {
    match frame {
        DaemonFrame::Roster { view } => {
            roster_client::apply_view(state, view);
        }
        DaemonFrame::RosterResult { request, outcome } => {
            roster_client::on_result(state, request, outcome);
        }
        #[cfg(feature = "local-engage")]
        DaemonFrame::InstructResult {
            request,
            correlation,
            outcome,
        } => crate::adapters::tui::attached_agent::on_result(state, request, &correlation, outcome),
        other => return Some(other),
    }
    None
}

/// The standalone host collects paired peers' status only when its owner switched collection on
/// (off is the default and costs no connection): then it holds a connection for the roster, so
/// an unsolicited ask reaches the strip and the cue before `/talk` is ever typed.
pub(crate) fn install_local(state: &mut TuiState) {
    let on = crate::infrastructure::paths::config_dir().is_ok_and(|dir| {
        !crate::adapters::daemon::read_status_policy(&dir.join("config.toml"))
            .collect
            .is_empty()
    });
    state.roster.set_enabled(on);
}

/// This client shows the daemon's roster alone, never merged with a local registry.
pub(crate) fn attach(state: &mut TuiState) {
    state.roster.set_attached();
    agents::sync(state);
}

/// `Ctrl+X s` over an attachment: Mission Control on the Agents tab, from the roster held.
pub(crate) fn open_agents(state: &mut TuiState) {
    presentation::reducer::open_mission_control(state, McTab::Agents);
    agents::sync(state);
}

/// `Ctrl+X j` over an attachment: the next thing that needs the operator, wrapping, or one
/// sentence that nothing does.
pub(crate) fn jump(state: &mut TuiState) {
    if !roster_client::jump_wrapping(state) {
        notifications::info(state, NoticeSource::Chord, "Nothing needs you right now.");
    }
}

/// Put the frames the front door queued on the connection.
pub(crate) fn pump(state: &mut TuiState, frame_tx: &mpsc::UnboundedSender<ClientFrame>) {
    for frame in state.roster.take_outbox() {
        let _ = frame_tx.send(frame);
    }
}
