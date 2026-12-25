//! The creator's leave frame (Story 28.8): the words that say what a creator's leave does, the
//! list of successors, and the keys that choose one.
//!
//! The list lives in the card's payload (`Ask::LeaveForGood`), so the card is its own state: a
//! key moves the focus, `Space` chooses the row in focus, and `y` is drawn and acts only once a
//! row is chosen, the last row being the explicit choice of no successor. Nothing is chosen for
//! the operator. The frame sent is the one the chosen row names, asked of the host, which
//! judges it on its own copy of the record.

use super::room::{RoomConfirmPayload, close};
use super::{DecisionKey, DecisionSubject};
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::keymap::{self, CommandId, Context};
use crate::adapters::tui::room_door::{Ask, Succession, inert, wrap};
use crate::adapters::tui::state::TuiState;

/// The words of the card at `width` cells: what the leave does at once, then the list.
pub(super) fn lines(
    succession: &Succession,
    room: &str,
    width: usize,
    compact: bool,
) -> Vec<String> {
    let mut rows = Vec::new();
    let say = |rows: &mut Vec<String>, text: &str| rows.extend(wrap(text, width));
    say(&mut rows, &format!("Leave {} for good?", inert(room, 40)));
    say(
        &mut rows,
        "A creator who leaves must name a successor. With none, the room becomes a read-only archive.",
    );
    rows.push(String::new());
    rows.push("Successor:".to_owned());
    for (index, option) in succession.options.iter().enumerate() {
        let cursor = if index == succession.cursor { ">" } else { " " };
        let mark = if succession.chosen == Some(index) {
            "(x)"
        } else {
            "( )"
        };
        let who = inert(&option.who, 24);
        say(
            &mut rows,
            &format!("{cursor} {mark} {who}   {}", option.note),
        );
    }
    if !compact {
        rows.push(String::new());
    }
    say(&mut rows, "What happens at once if you leave:");
    say(
        &mut rows,
        "- The successor becomes the creator, with every creator power.",
    );
    say(
        &mut rows,
        "- The mediator role moves to the successor's agent unless you set another.",
    );
    say(
        &mut rows,
        "- Items your agent holds go back to open. Your contributions stay, marked as from a former member.",
    );
    say(
        &mut rows,
        "- Your agent receives nothing more from this room.",
    );
    say(
        &mut rows,
        "- Invites that are still waiting stay valid only if the room does not change.",
    );
    if !compact {
        rows.push(String::new());
    }
    say(
        &mut rows,
        "You cannot undo this. Someone can invite you again.",
    );
    rows
}

fn key(command: RoomCmd) -> String {
    keymap::render::rail_key(Context::RoomsOn, CommandId::Room(command))
}

/// The rail for the keys the card offers now: leaving only after a row is chosen.
pub(super) fn rail(succession: &Succession) -> Vec<(String, &'static str)> {
    let mut rail = Vec::new();
    if succession.chosen.is_some() {
        rail.push((format!("[{}]", key(RoomCmd::Confirm)), "Leave for good"));
    }
    rail.push((
        format!("[{}/{}]", key(RoomCmd::Up), key(RoomCmd::Down)),
        "Move",
    ));
    rail.push((format!("[{}]", key(RoomCmd::Toggle)), "Choose"));
    rail.push((format!("[{}]", key(RoomCmd::Keep)), "Stay"));
    rail
}

/// One command of the card. The list moves and chooses; `Confirm` leaves only with a choice.
pub(super) fn command(
    state: &mut TuiState,
    key: &DecisionKey,
    payload: &RoomConfirmPayload,
    cmd: RoomCmd,
) {
    let Ask::LeaveForGood(succession) = &payload.ask else {
        return;
    };
    let mut next = succession.clone();
    match cmd {
        RoomCmd::Up => next.up(),
        RoomCmd::Down => next.down(),
        RoomCmd::Toggle => next.choose(),
        RoomCmd::Keep => return close(state, key),
        RoomCmd::Confirm => {
            let Some(successor) = succession.successor() else {
                return;
            };
            close(state, key);
            state.rooms.send_leave_for_good(successor);
            return;
        }
        _ => return,
    }
    if next == *succession {
        return;
    }
    let mut payload = payload.clone();
    payload.ask = Ask::LeaveForGood(next);
    if let Some(item) = state.decisions.item_mut(key) {
        item.subject = DecisionSubject::RoomConfirm(Box::new(payload));
        *state.decisions.body_layout.get_mut() = None;
        state.needs_redraw = true;
    }
}
