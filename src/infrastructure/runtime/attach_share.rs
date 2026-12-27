//! The share door and the session reader in the attached client (Story 26.4, slices S1 and S2):
//! the writer's frame for guest links, and a paired host's session read through one, with their
//! keys, frames and paint, kept out of the two big attach files.
//!
//! The door itself is `TuiState::share` and the reader `TuiState::share_reader` (what this
//! client knows); this module is the host side, built like the room door's. The reader, when it
//! is open, lies above the door: it owns the keys and the paint, and a printable key it does not
//! bind is refused once in words, never typed anywhere. `/share` opens it. While it is open and nothing lies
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

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::Clear;
use tokio::sync::mpsc;

use super::attach_keys::attached_avail_ctx;
use super::attach_room::Taken;
use crate::adapters::daemon::protocol::{
    ClientFrame, DaemonFrame, ReaderAct, ReaderEvent, ShareOutcome,
};
use crate::adapters::tui::clipboard::copy_private;
use crate::adapters::tui::decision_queue;
use crate::adapters::tui::keymap::table::GlobalCmd;
use crate::adapters::tui::keymap::table_overlay::OverlayCmd;
use crate::adapters::tui::keymap::table_share::ReaderCmd;
use crate::adapters::tui::keymap::{
    Availability, CommandId, Context, Host, Key, Resolved, resolve,
};
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::presentation::geometry;
use crate::adapters::tui::state::TuiState;

/// True for every daemon frame the door or the reader applies.
pub(crate) fn is_share_frame(frame: &DaemonFrame) -> bool {
    matches!(
        frame,
        DaemonFrame::ShareResult { .. } | DaemonFrame::ShareReader { .. }
    )
}

/// Nothing lies above the frames and no menu is pending.
fn free(state: &TuiState) -> bool {
    state.modal_stack.is_empty() && state.pending_leader.is_none()
}

/// The reader is open: it owns the keys, above the door.
fn reader_captures(state: &TuiState) -> bool {
    state.share_reader.is_open() && free(state)
}

/// The door is open with nothing above it, the reader included: it owns the keys.
fn captures(state: &TuiState) -> bool {
    state.share.is_open() && !state.share_reader.is_open() && free(state)
}

/// Keep the server's dialogs in step with the reader: offers are withdrawn the moment the link
/// cannot take an answer (closed, ended, broken, or without the option), and the reader is told
/// how many still wait.
fn sync_offers(state: &mut TuiState) {
    if !state.share_reader.takes_offers() {
        decision_queue::share::withdraw_all(state);
    }
    let waiting = decision_queue::share::waiting(state);
    state.share_reader.set_waiting(waiting);
}

/// Write what the door and the reader queued, once each; whether anything was.
fn drain(state: &mut TuiState, frame_tx: &mpsc::UnboundedSender<ClientFrame>) -> bool {
    let queued: Vec<ClientFrame> = state
        .share
        .take_outbox()
        .into_iter()
        .chain(state.share_reader.take_outbox())
        .collect();
    let sent = !queued.is_empty();
    for frame in queued {
        let _ = frame_tx.send(frame);
    }
    sent
}

/// Send what the door, the reader and the decision cards queued, once each. Called after every
/// key, so an answer given on a card leaves at once; it repaints only when it sent something.
pub(crate) fn pump(state: &mut TuiState, frame_tx: &mpsc::UnboundedSender<ClientFrame>) {
    sync_offers(state);
    if drain(state, frame_tx) {
        state.needs_redraw = true;
    }
}

/// Send what the door and the reader queued, once each, and repaint.
fn send(state: &mut TuiState, frame_tx: &mpsc::UnboundedSender<ClientFrame>) {
    pump(state, frame_tx);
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
    let mut changed = state.share.apply(frame) | state.share_reader.apply(frame);
    // The server's dialogs are offered only to a link that holds the option; any other offer is
    // dropped unread.
    if let DaemonFrame::ShareReader { event } = frame {
        match event {
            ReaderEvent::Offer(offer) if state.share_reader.takes_offers() => {
                changed |= decision_queue::share::show(state, offer).is_some();
            }
            ReaderEvent::OfferClosed { decision } => {
                decision_queue::share::withdraw(state, decision);
                changed = true;
            }
            // The toast keys on the issuer's word, never on the answer having been sent.
            ReaderEvent::Decided { decision, outcome } => {
                decision_queue::share::decided(state, decision, outcome);
                notifications::info(
                    state,
                    NoticeSource::Peer,
                    decision_queue::share::decided_words(outcome),
                );
                changed = true;
            }
            ReaderEvent::NotDone {
                act: ReaderAct::Decide,
                reason,
            } => decision_queue::share::not_confirmed(state, reason),
            _ => {}
        }
    }
    // A state read says where this client's own reader stands: a reader the daemon holds and
    // this client is not showing opens.
    if let DaemonFrame::ShareResult {
        outcome: ShareOutcome::Status { reader, .. },
    } = frame
    {
        changed |= state.share_reader.on_status(reader.as_ref());
    }
    // An act of the reader the daemon refused before it handed it on has no event to say so.
    if let DaemonFrame::ShareResult {
        outcome: ShareOutcome::Refused { reason },
    } = frame
    {
        changed |= state.share_reader.on_refused(reason);
    }
    if changed {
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
    if reader_captures(state) {
        return reader_key(state, read_only, frame_tx, key);
    }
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

/// One key while the reader may own it. While its Say field is open the field's own keys
/// answer and a printable key is text; otherwise a printable key is refused once in words.
fn reader_key(
    state: &mut TuiState,
    read_only: bool,
    frame_tx: &mpsc::UnboundedSender<ClientFrame>,
    key: &KeyEvent,
) -> Taken {
    let saying = state.share_reader.is_saying();
    let context = if saying {
        Context::ShareSay
    } else {
        Context::ShareReader
    };
    match resolve(context, Host::Attached, &[Key::from_crossterm(key)]) {
        Resolved::Hit(row) => match row.command {
            CommandId::Global(GlobalCmd::OpenLeader) => {
                state.pending_leader = Some(context);
                state.leader_feedback = None;
                state.needs_redraw = true;
            }
            CommandId::Overlay(OverlayCmd::QuitRequest) => return Taken::Quit,
            CommandId::Reader(cmd) => {
                match row.availability(&attached_avail_ctx(state, read_only)) {
                    Availability::Available if cmd == ReaderCmd::Decide => {
                        if !decision_queue::share::open_first(state) {
                            notifications::info(
                                state,
                                NoticeSource::Attached,
                                "No dialog of the host's agent waits for you.",
                            );
                        }
                    }
                    Availability::Available => {
                        state.share_reader.on_key(cmd);
                        send(state, frame_tx);
                    }
                    Availability::Unavailable(why) => {
                        notifications::info(state, NoticeSource::Attached, why);
                    }
                }
            }
            _ => {}
        },
        Resolved::Pending | Resolved::Miss => {
            let plain = (key.modifiers - KeyModifiers::SHIFT).is_empty();
            if let (true, KeyCode::Char(c)) = (plain, key.code)
                && !c.is_control()
            {
                if saying {
                    // RU-6: an arriving decision never takes focus from someone typing.
                    state.last_printable_at = Some(state.notifications.now());
                    state.share_reader.say_char(c);
                } else {
                    state.share_reader.refuse_typing();
                }
                state.needs_redraw = true;
            }
        }
    }
    Taken::Handled
}

/// Whether a paste is the door's or the reader's to take: while one is open it is taken. Into
/// the Say field it is typed, a line break as a space; anywhere else it is dropped, and
/// nothing is inserted into the composer beneath.
pub(crate) fn paste(state: &mut TuiState, text: &str) -> bool {
    if reader_captures(state) {
        if state.share_reader.is_saying() {
            state.last_printable_at = Some(state.notifications.now());
            for c in text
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
                state.share_reader.say_char(c);
            }
            state.needs_redraw = true;
        }
        return true;
    }
    captures(state)
}

/// Paint the door as the sheet the other L2 frames use, above the Stage and its composer and
/// clear of the two rows below the shell.
pub(crate) fn paint(f: &mut Frame<'_>, state: &TuiState) {
    let reader = state.share_reader.is_open();
    if !(reader || state.share.is_open()) || !state.modal_stack.is_empty() {
        return;
    }
    let area = f.area();
    let region = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(2));
    let rect = geometry::frame_rect(region);
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    f.render_widget(Clear, rect);
    if reader {
        state.share_reader.draw(rect, f.buffer_mut());
    } else {
        state.share.draw(rect, f.buffer_mut());
    }
}
