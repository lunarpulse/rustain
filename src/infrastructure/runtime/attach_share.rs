//! The share door in the attached client (Story 26.4, slice S1): the writer's frame for guest
//! links, its keys, its frames and its paint, kept out of the two big attach files.
//!
//! The door itself is `TuiState::share` (what this client knows); this module is the host
//! side, built like the room door's. `/share` opens it. While it is open and nothing lies
//! above it, it owns every key: a key resolves in its own keymap context (`Ctrl+X` opens the
//! menu and the quit guard still answer), a resolved command goes to
//! [`ShareDoor::on_key`](crate::adapters::tui::share_door::ShareDoor::on_key), and each frame
//! that returns is sent exactly once. A command that acts is refused with its remedy in a
//! read-only client, which sees the links without its actions. The composer's draft and focus
//! are never touched, and a paste while the door is open is dropped: a link, or anything
//! else, never reaches the composer beneath.
//!
//! The one secret in this frame is the link a mint returns. It is painted in the door and
//! copied only through the private OSC 52 path on the writer's key; it appears in no notice.

use crossterm::event::KeyEvent;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::Clear;
use tokio::sync::mpsc;

use super::attach_keys::attached_avail_ctx;
use super::attach_room::Taken;
use crate::adapters::daemon::protocol::{ClientFrame, DaemonFrame};
use crate::adapters::tui::clipboard::copy_private;
use crate::adapters::tui::keymap::table::GlobalCmd;
use crate::adapters::tui::keymap::table_overlay::OverlayCmd;
use crate::adapters::tui::keymap::{
    Availability, CommandId, Context, Host, Key, Resolved, resolve,
};
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::presentation::geometry;
use crate::adapters::tui::state::TuiState;

/// True for every daemon frame the door applies.
pub(crate) fn is_share_frame(frame: &DaemonFrame) -> bool {
    matches!(frame, DaemonFrame::ShareResult { .. })
}

/// The door is open with nothing above it and no menu pending: it owns the keys.
fn captures(state: &TuiState) -> bool {
    state.share.is_open() && state.modal_stack.is_empty() && state.pending_leader.is_none()
}

/// Send what the door queued, once each.
fn send(state: &mut TuiState, frame_tx: &mpsc::UnboundedSender<ClientFrame>) {
    for frame in state.share.take_outbox() {
        let _ = frame_tx.send(frame);
    }
    state.needs_redraw = true;
}

/// `/share [alias]`: open the door and ask the daemon for the state. `alias` picks the paired
/// host the next mint is for.
pub(crate) fn open(
    state: &mut TuiState,
    read_only: bool,
    frame_tx: &mpsc::UnboundedSender<ClientFrame>,
    alias: Option<String>,
) {
    state.share.open(!read_only, alias);
    send(state, frame_tx);
}

/// Apply one frame of the daemon's share family.
pub(crate) fn apply(
    state: &mut TuiState,
    frame_tx: &mpsc::UnboundedSender<ClientFrame>,
    frame: &DaemonFrame,
) {
    if state.share.apply(frame) {
        state.needs_redraw = true;
    }
    send(state, frame_tx);
}

/// One key while the door may own it.
pub(crate) fn key(
    state: &mut TuiState,
    read_only: bool,
    frame_tx: &mpsc::UnboundedSender<ClientFrame>,
    key: &KeyEvent,
) -> Taken {
    if !captures(state) {
        return Taken::Not;
    }
    if let Resolved::Hit(row) = resolve(
        Context::ShareDoor,
        Host::Attached,
        &[Key::from_crossterm(key)],
    ) {
        match row.command {
            CommandId::Global(GlobalCmd::OpenLeader) => {
                state.pending_leader = Some(Context::ShareDoor);
                state.leader_feedback = None;
                state.needs_redraw = true;
            }
            CommandId::Overlay(OverlayCmd::QuitRequest) => return Taken::Quit,
            CommandId::Share(cmd) => {
                match row.availability(&attached_avail_ctx(state, read_only)) {
                    Availability::Available => {
                        state.share.on_key(cmd, copy_private);
                        send(state, frame_tx);
                    }
                    Availability::Unavailable(why) => {
                        notifications::info(state, NoticeSource::Attached, why);
                    }
                }
            }
            _ => {}
        }
    }
    Taken::Handled
}

/// Whether a paste is the door's to drop: while it is open it is taken and nothing is inserted
/// anywhere.
pub(crate) fn paste(state: &TuiState) -> bool {
    captures(state)
}

/// Paint the door as the sheet the other L2 frames use, above the Stage and its composer and
/// clear of the two rows below the shell.
pub(crate) fn paint(f: &mut Frame<'_>, state: &TuiState) {
    if !state.share.is_open() || !state.modal_stack.is_empty() {
        return;
    }
    let area = f.area();
    let region = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(2));
    let rect = geometry::frame_rect(region);
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    f.render_widget(Clear, rect);
    state.share.draw(rect, f.buffer_mut());
}
