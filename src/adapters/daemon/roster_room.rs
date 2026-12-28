//! What shared rooms add to the operator roster (Story 28.6, unit 7): one item per thing in a
//! room that waits for this operator, and which paired peers share a room with it.
//!
//! The facts are read from the room's view and nothing else, through the same questions the
//! room door asks to raise its cards, so the roster and the cards cannot disagree. An item names
//! the exact thing (a bundle revision, a pair of contributions, a call), so a replacement is
//! another item and never inherits the old one's selection. Everything a member wrote (the
//! room's name, a label, an inviter) is made safe and bounded here, before it can reach a row.

use crate::adapters::shared_room::{
    Attention, BundleStateView, ConflictStateView, InviteCard, MemberStateView, RoomView,
};
use crate::domain::models::roster::{
    RoomItemFact, RoomMate, RoomMateState, RoomRosterFacts, RoomTargetKind,
};
use crate::domain::services::peer_text::sanitize_display_line;

/// Cells of one member-written word in a row.
const WORD_CLIP: usize = 40;
/// The conflict items one room lists, as many as its door raises cards for.
const MAX_CONFLICTS: usize = 10;

fn clip(text: &str) -> String {
    sanitize_display_line(text)
        .chars()
        .take(WORD_CLIP)
        .collect()
}

/// The items of `view` that wait for its viewer, and the paired-peer candidates among its
/// members. A reader of the room only (no decision role, no approval) is given no item.
#[must_use]
pub(super) fn room_roster_facts(view: &RoomView) -> RoomRosterFacts {
    let room = view.room.to_string();
    let room_name = clip(&view.name);
    let mut items: Vec<RoomItemFact> = Vec::new();
    let mut push = |kind: RoomTargetKind, entry: String, label: String| {
        items.push(RoomItemFact {
            room: room.clone(),
            room_name: room_name.clone(),
            kind,
            entry,
            label,
            since: None,
            generation: 1,
        });
    };
    for wait in view.own_waits() {
        push(
            RoomTargetKind::OwnApproval,
            wait.id.clone(),
            "your agent's call".to_owned(),
        );
    }
    if view.may_decide {
        for bundle in &view.bundles {
            if bundle.state == BundleStateView::Current {
                push(
                    RoomTargetKind::Bundle,
                    bundle.entry.to_hex(),
                    format!("bundle, revision {}", bundle.revision),
                );
            }
        }
        let listed = |entry: &crate::adapters::shared_room::EntryHash| {
            view.contributions.iter().any(|work| work.entry == *entry)
        };
        for conflict in view
            .conflicts
            .iter()
            .filter(|conflict| {
                matches!(
                    conflict.state,
                    ConflictStateView::Undecided | ConflictStateView::Candidate { .. }
                )
            })
            .filter(|conflict| listed(&conflict.a) && listed(&conflict.b))
            .take(MAX_CONFLICTS)
        {
            push(
                RoomTargetKind::Conflict,
                format!("{}:{}", conflict.a.to_hex(), conflict.b.to_hex()),
                format!(
                    "conflict, {} and {}",
                    clip(&conflict.a_label),
                    clip(&conflict.b_label)
                ),
            );
        }
        for disagreement in &view.disagreements {
            if !disagreement
                .decisions
                .iter()
                .any(|decision| decision.superseded_by.is_none())
            {
                push(
                    RoomTargetKind::Disagreement,
                    disagreement.item.to_hex(),
                    format!("disagreement on {}", clip(&disagreement.item_label)),
                );
            }
        }
    }
    for wait in view.fallback_review() {
        push(
            RoomTargetKind::Fallback,
            wait.entry.to_hex(),
            "a member's call".to_owned(),
        );
    }
    for proposal in view.proposals_for_viewer() {
        push(
            RoomTargetKind::CloseProposal,
            proposal.entry.to_hex(),
            "close a discussion".to_owned(),
        );
    }
    let mates = view
        .members
        .iter()
        .filter(|member| member.state == MemberStateView::Current && member.peer != view.you)
        .map(|member| RoomMate {
            peer: member.peer.as_str().to_owned(),
            room_name: room_name.clone(),
            state: mate_state(view, &member.peer),
        })
        .collect();
    RoomRosterFacts { items, mates }
}

/// The strongest state the room page lists for `peer`'s agent.
fn mate_state(view: &RoomView, peer: &crate::domain::models::PeerId) -> RoomMateState {
    let strongest = view
        .spend
        .members
        .iter()
        .find(|member| member.peer == *peer)
        .and_then(|member| member.attention.first().copied());
    match strongest {
        Some(Attention::AtLimit) => RoomMateState::AtLimit,
        Some(Attention::WaitingOnApproval) => RoomMateState::WaitingOnApproval,
        Some(Attention::HeldWakeLimit) => RoomMateState::HeldWakeLimit,
        Some(Attention::Named) => RoomMateState::Named,
        Some(Attention::Working) => RoomMateState::Working(
            view.items
                .iter()
                .find(|item| item.holder.as_ref() == Some(peer))
                .map(|item| clip(&item.label)),
        ),
        Some(Attention::Quiet) | None => RoomMateState::Quiet,
    }
}

/// The invites that wait for an answer, as items.
#[must_use]
pub(super) fn invite_facts(cards: &[InviteCard]) -> Vec<RoomItemFact> {
    cards
        .iter()
        .filter(|card| card.is_open())
        .map(|card| RoomItemFact {
            room: card.room.to_string(),
            room_name: clip(&card.room_name),
            kind: RoomTargetKind::Invite,
            entry: card.invite.to_hex(),
            label: format!(
                "invited by {}",
                clip(
                    card.inviter
                        .alias
                        .as_deref()
                        .unwrap_or(&card.inviter.declared.operator_label)
                )
            ),
            since: None,
            generation: 1,
        })
        .collect()
}

#[cfg(test)]
#[path = "roster_room_tests.rs"]
mod tests;
