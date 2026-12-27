//! The room door in the attached client (Story 28.1): the door's keys, its frames and its
//! paint, kept out of the two big attach files.
//!
//! The door itself is `TuiState::rooms` (what this client knows); this module is the host
//! side. While the door is open and nothing lies above it, it owns every key: a key resolves
//! in the keymap context of its pane (`Ctrl+X` opens the menu and the quit guard still
//! answer), a resolved room command goes to `RoomDoor::on_key`, and each frame that returns is
//! sent exactly once. Text typed into the form arrives as characters. A command that acts is
//! refused with its remedy in a read-only client, which sees the room without its actions.
//! The composer's draft and focus are never touched: the door owns the keys while it is open. Room
//! frames from the daemon are applied here, and after every frame and key the Needs-you cards
//! are brought in line and whatever they queued is sent ([`AttachedRoom::pump`]). A window
//! opened above the door (the Needs-you list, help) takes the keys until it closes; the door
//! is painted only while nothing lies above it.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::Clear;
use tokio::sync::mpsc;

use super::attach_keys::attached_avail_ctx;
use crate::adapters::daemon::protocol::{ClientFrame, DaemonFrame};
use crate::adapters::tui::decision_queue::room::pump;
use crate::adapters::tui::keymap::table::GlobalCmd;
use crate::adapters::tui::keymap::table_overlay::OverlayCmd;
use crate::adapters::tui::keymap::{
    Availability, CommandId, Host, Key, KeyHints, Resolved, RoomCmd, RoomPane, resolve,
};
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::presentation::geometry;
use crate::adapters::tui::state::TuiState;

/// What the door did with one key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Taken {
    /// The door is not on top: the key belongs to whoever is.
    Not,
    /// The door consumed the key.
    Handled,
    /// The key asked to quit this client; the caller runs the guarded quit.
    Quit,
}

/// What the host keeps beside the door.
pub(crate) struct AttachedRoom {
    hints: KeyHints,
}

/// True for every daemon frame the door applies.
pub(crate) fn is_room_frame(frame: &DaemonFrame) -> bool {
    matches!(
        frame,
        DaemonFrame::CreateRoomResult { .. }
            | DaemonFrame::RoomResult { .. }
            | DaemonFrame::RoomInviteResult { .. }
            | DaemonFrame::RoomInvites { .. }
            | DaemonFrame::RoomInviteNotice { .. }
            | DaemonFrame::RoomNotice { .. }
            | DaemonFrame::RoomBody { .. }
            | DaemonFrame::RoomsSwitchResult { .. }
            | DaemonFrame::FallbackReview { .. }
            | DaemonFrame::FallbackAnswered { .. }
    )
}

/// The character a key types into a field: a plain or shifted printable key.
fn typed(key: &KeyEvent) -> Option<char> {
    let plain = (key.modifiers - KeyModifiers::SHIFT).is_empty();
    match key.code {
        KeyCode::Char(c) if plain && !c.is_control() => Some(c),
        _ => None,
    }
}

/// The door is open with nothing above it and no menu pending: it owns the keys.
fn captures(state: &TuiState) -> bool {
    state.rooms.pane().is_some() && state.modal_stack.is_empty() && state.pending_leader.is_none()
}

impl AttachedRoom {
    pub(crate) fn new() -> Self {
        Self {
            hints: KeyHints::default(),
        }
    }

    /// This connection has attached: tell the door, and send what it asked for now, so a card
    /// that arrived while nobody was attached shows without a key being pressed first.
    pub(crate) fn attach(
        state: &mut TuiState,
        writer: bool,
        frame_tx: &mpsc::UnboundedSender<ClientFrame>,
    ) {
        state.rooms.attach(writer);
        Self::pump(state, frame_tx);
    }

    /// Bring the Needs-you cards in line with the door and send what they queued, once.
    pub(crate) fn pump(state: &mut TuiState, frame_tx: &mpsc::UnboundedSender<ClientFrame>) {
        for frame in pump(state) {
            let _ = frame_tx.send(frame);
        }
    }

    /// Hand `cmd` to the door, send what it returns once each.
    fn run(
        &mut self,
        state: &mut TuiState,
        frame_tx: &mpsc::UnboundedSender<ClientFrame>,
        cmd: RoomCmd,
    ) {
        for frame in state.rooms.on_key(cmd) {
            let _ = frame_tx.send(frame);
        }
        state.needs_redraw = true;
    }

    /// `Ctrl+X o`: open the door (idempotent while it is open).
    pub(crate) fn open(
        &mut self,
        state: &mut TuiState,
        frame_tx: &mpsc::UnboundedSender<ClientFrame>,
    ) {
        self.run(state, frame_tx, RoomCmd::Open);
    }

    /// Apply one frame of the daemon's room family.
    pub(crate) fn apply(
        &mut self,
        state: &mut TuiState,
        frame_tx: &mpsc::UnboundedSender<ClientFrame>,
        frame: &DaemonFrame,
    ) {
        if state.rooms.apply(frame)
            || crate::adapters::tui::decision_queue::room_fallback::apply_frame(state, frame)
        {
            state.needs_redraw = true;
        }
        Self::pump(state, frame_tx);
    }

    /// One key while the door may own it.
    pub(crate) fn key(
        &mut self,
        state: &mut TuiState,
        read_only: bool,
        frame_tx: &mpsc::UnboundedSender<ClientFrame>,
        key: &KeyEvent,
    ) -> Taken {
        if !captures(state) {
            return Taken::Not;
        }
        let Some(pane) = state.rooms.pane() else {
            return Taken::Not;
        };
        let context = pane.context();
        if pane == RoomPane::Form {
            // A form or the Say draft is text being typed: RU-6's grace applies to it.
            state.last_printable_at = Some(state.notifications.now());
        }
        match resolve(context, Host::Attached, &[Key::from_crossterm(key)]) {
            Resolved::Hit(row) => match row.command {
                CommandId::Global(GlobalCmd::OpenLeader) => {
                    state.pending_leader = Some(context);
                    state.leader_feedback = None;
                    state.needs_redraw = true;
                }
                CommandId::Overlay(OverlayCmd::QuitRequest) => return Taken::Quit,
                CommandId::Room(cmd) => {
                    match row.availability(&attached_avail_ctx(state, read_only)) {
                        Availability::Available => self.run(state, frame_tx, cmd),
                        Availability::Unavailable(why) => {
                            notifications::info(state, NoticeSource::Attached, why);
                        }
                    }
                }
                _ => {}
            },
            Resolved::Pending | Resolved::Miss => {
                if pane == RoomPane::Form
                    && let Some(c) = typed(key)
                {
                    self.run(state, frame_tx, RoomCmd::Char(c));
                }
            }
        }
        Taken::Handled
    }

    /// A paste goes into the form's field as typed characters and nowhere else; with the
    /// door on another pane it is dropped, never inserted into the composer beneath.
    pub(crate) fn paste(
        &mut self,
        state: &mut TuiState,
        frame_tx: &mpsc::UnboundedSender<ClientFrame>,
        text: &str,
    ) -> bool {
        if !captures(state) {
            return false;
        }
        if state.rooms.pane() == Some(RoomPane::Form) {
            state.last_printable_at = Some(state.notifications.now());
            // A line break is a space: two words never glue together.
            let flat = text.replace("\r\n", "\n");
            for c in flat
                .chars()
                .map(|c| {
                    if matches!(c, '\n' | '\r' | '\t') {
                        ' '
                    } else {
                        c
                    }
                })
                .filter(|c| !c.is_control())
            {
                self.run(state, frame_tx, RoomCmd::Char(c));
            }
            Self::pump(state, frame_tx);
        }
        true
    }

    /// Paint the door as the sheet the other L2 frames use, above the Stage and its composer
    /// and clear of the two rows below the shell.
    pub(crate) fn paint(&self, f: &mut Frame<'_>, state: &TuiState) {
        if state.rooms.pane().is_none() || !state.modal_stack.is_empty() {
            return;
        }
        let area = f.area();
        let region = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(2));
        let rect = geometry::frame_rect(region);
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        f.render_widget(Clear, rect);
        state.rooms.draw(rect, f.buffer_mut(), &self.hints);
    }
}
