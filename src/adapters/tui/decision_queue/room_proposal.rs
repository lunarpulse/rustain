//! A mediator's proposal to close a discussion, as a Needs-you card (Story 28.2).
//!
//! The card exists on the host of the one who opened the discussion, and on no other: the
//! proposal is in every member's record, but only the opener's operator is asked. In this
//! version the card can only wait (`Later`): closing a discussion is not built yet, so nothing
//! on it decides anything and nothing was changed. The mediator's words are another member's
//! text: they go through the door's inert filter, behind a `│ ` gutter.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{
    Arrival, DecisionDraft, DecisionKey, DecisionKind, DecisionSubject, NO_LONGER_PENDING, Raised,
    raise, withdraw_key,
};
use crate::adapters::shared_room::EntryHash;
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
    rows.extend(wrap(
        "Closing a discussion is not in this version of the room, so this card can only wait. Nothing was changed.",
        width,
    ));
    let normal = Style::default().fg(theme.colors.fg_primary);
    let head = normal.add_modifier(Modifier::BOLD);
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| Line::from(Span::styled(row, if index == 0 { head } else { normal })))
        .collect()
}
