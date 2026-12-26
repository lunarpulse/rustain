//! A mediator's proposal to close a discussion, as a Needs-you card (Story 28.2).
//!
//! The card exists on the host of the one who opened the discussion, and on no other: the
//! proposal is in every member's record, but only the opener's operator is asked. For the
//! discussion of an item the operator answers: `y` closes it, `n` keeps it open, and either way
//! the room sees what was decided. A discussion that belongs to no item has nothing to close:
//! its card can only wait (`Later`). The mediator's words are another member's text: they go
//! through the door's inert filter, behind a `│ ` gutter.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::room::{close, esc_key, key_command};
use super::{
    Arrival, DecisionDraft, DecisionKey, DecisionKind, DecisionSubject, NO_LONGER_PENDING, Raised,
    raise, withdraw_key,
};
use crate::adapters::shared_room::EntryHash;
use crate::adapters::tui::keymap::Context;
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::room_door::{ProposalFacts, wrap, wrap_hanging};
use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::theme::Theme;

/// One proposal the operator is asked about: the entry that holds it and what the room's
/// record says of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomProposalPayload {
    pub facts: ProposalFacts,
}

/// The identity of the card of the proposal `entry`.
#[must_use]
pub fn proposal_key(entry: &EntryHash) -> DecisionKey {
    DecisionKey {
        kind: DecisionKind::RoomProposal,
        source: format!("room-proposal:{}", entry.to_hex()),
        conversation_id: None,
    }
}

/// Bring the cards in line with the proposals the door's record holds for this operator: one is
/// raised, counted and never focused when it arrives, and one goes when its proposal is no
/// longer there or this client no longer writes.
pub(super) fn sync(state: &mut TuiState) {
    let wanted = if state.rooms.is_writer() {
        state.rooms.proposals()
    } else {
        Vec::new()
    };
    let queued: Vec<DecisionKey> = state
        .decisions
        .items()
        .filter(|item| matches!(item.subject, DecisionSubject::RoomProposal(_)))
        .map(|item| item.key())
        .collect();
    for key in &queued {
        if !wanted
            .iter()
            .any(|facts| proposal_key(&facts.entry) == *key)
        {
            withdraw_key(state, key, NO_LONGER_PENDING);
        }
    }
    for facts in wanted {
        let key = proposal_key(&facts.entry);
        if state.decisions.contains_key(&key) {
            continue;
        }
        notifications::info(
            state,
            NoticeSource::System,
            format!(
                "{} proposes closing a discussion you opened",
                facts.mediator
            ),
        );
        let draft = DecisionDraft::new(DecisionKind::RoomProposal, "")
            .source(key.source)
            .subject(DecisionSubject::RoomProposal(Box::new(
                RoomProposalPayload { facts },
            )));
        // Accumulate: counted, never focused, never over a draft.
        let _: Raised = raise(state, draft, Arrival::Accumulate);
    }
}

/// The rail of the card: the two answers when the discussion belongs to an item, else only
/// the way out that decides nothing.
pub(super) fn rail(answerable: bool) -> Vec<(String, &'static str)> {
    if answerable {
        vec![
            (key_command(Context::RoomsOn, RoomCmd::Confirm), "Close it"),
            (key_command(Context::RoomsOn, RoomCmd::Keep), "Keep open"),
            (esc_key(), "Later"),
        ]
    } else {
        vec![(esc_key(), "Later")]
    }
}

/// `y` closes the discussion and `n` keeps it open: one frame, sent once, and the card goes.
pub(super) fn on_command(state: &mut TuiState, key: &DecisionKey, cmd: RoomCmd) {
    let Some(DecisionSubject::RoomProposal(payload)) =
        state.decisions.item(key).map(|item| item.subject.clone())
    else {
        return;
    };
    let kept = match cmd {
        RoomCmd::Confirm => false,
        RoomCmd::Keep => true,
        _ => return,
    };
    let Some(item) = payload.facts.item else {
        notifications::info(
            state,
            NoticeSource::System,
            "This discussion belongs to no item, so it cannot be closed or kept open from here."
                .to_owned(),
        );
        return;
    };
    if !state.rooms.can_act() {
        return;
    }
    state
        .rooms
        .answer_discussion(item, payload.facts.entry, kept);
    close(state, key);
}

/// The words of the card at `width` cells.
pub(crate) fn lines(
    payload: &RoomProposalPayload,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let facts = &payload.facts;
    let mut rows = Vec::new();
    rows.extend(wrap(
        &format!(
            "{} as mediator recommends closing this discussion:",
            facts.mediator
        ),
        width,
    ));
    rows.extend(wrap_hanging(&facts.text, "│ ", "│ ", width));
    rows.push(String::new());
    rows.extend(wrap(
        &if facts.opened.is_empty() {
            "Your agent opened it.".to_owned()
        } else {
            format!("Your agent opened it at {}.", facts.opened)
        },
        width,
    ));
    rows.extend(wrap(
        "Only you can close it. A mediator's proposal closes nothing by itself.",
        width,
    ));
    rows.push(String::new());
    if facts.item.is_some() {
        rows.extend(wrap(
            "If you close it: nobody can add chat to it. The item stays as it is, and its holder can still post a contribution.",
            width,
        ));
        rows.extend(wrap(
            "If you keep it open: the room sees that you kept it open.",
            width,
        ));
        rows.push(String::new());
        rows.extend(wrap("Actions become live 500 ms after first paint.", width));
    } else {
        rows.extend(wrap(
            "This discussion belongs to no item, so there is nothing to close here. The card can only wait. Nothing was changed.",
            width,
        ));
    }
    let normal = Style::default().fg(theme.colors.fg_primary);
    let head = normal.add_modifier(Modifier::BOLD);
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| Line::from(Span::styled(row, if index == 0 { head } else { normal })))
        .collect()
}
