//! The attached client's private daemon frames that raise or close a decision: a memory
//! consolidation proposal and a team-send proposal. Child of `attach_loop`, so it reaches
//! the team request bookkeeping that module keeps private.

use super::{Arc, AttachedTeamRequest, AttachedTeamRequests, DaemonFrame, TuiState};

pub(super) fn apply_attached_consolidation_frame(
    state: &mut TuiState,
    frame: DaemonFrame,
    read_only: bool,
) {
    if !read_only && let DaemonFrame::ConsolidationProposed { token, proposals } = frame {
        crate::adapters::tui::decision_queue::raise_attached_consolidation(
            state,
            token,
            proposals.into_iter().map(|pf| (pf.fact, true)).collect(),
        );
    }
}

/// Consume private DTOs explicitly; these never enter the public RawEvent bus.
pub(super) fn apply_attached_proposal_frame(
    state: &mut TuiState,
    read_only: bool,
    requests: &mut AttachedTeamRequests,
    conversation_id: &str,
    frame: DaemonFrame,
) {
    use crate::adapters::daemon::protocol::TeamProposalCloseOutcome;
    match frame {
        DaemonFrame::TeamProposal {
            proposal,
            recipients,
            message_type,
            body,
        } => {
            if !read_only {
                crate::adapters::tui::decision_queue::raise_team_proposal(
                    state,
                    Arc::new(crate::domain::models::TeamProposal {
                        id: proposal,
                        conversation_id: conversation_id.to_owned(),
                        recipients,
                        message_type,
                        body,
                    }),
                    crate::adapters::tui::decision_queue::Responder::Attached,
                );
            }
        }
        DaemonFrame::TeamProposalClosed { proposal, outcome } => {
            let queued = state.decisions.items().any(|item| {
                item.kind == crate::adapters::tui::decision_queue::DecisionKind::TeamProposal
                    && item.conversation_id.as_deref() == Some(conversation_id)
                    && item.source == proposal
                    && item.responder == crate::adapters::tui::decision_queue::Responder::Attached
            });
            let sending = matches!(
                requests.pending.get(&proposal),
                Some(AttachedTeamRequest::Send { .. })
            );
            if !queued && !sending {
                return;
            }
            let busy = matches!(&outcome, TeamProposalCloseOutcome::Refused { reason }
                if reason == "Not sent yet — this daemon is busy sending. The proposal is still waiting.");
            if !busy {
                crate::adapters::tui::decision_queue::withdraw_team_proposal_id(
                    state,
                    conversation_id,
                    &proposal,
                    matches!(outcome, TeamProposalCloseOutcome::Withdrawn),
                );
            }
            if sending
                && let Some(AttachedTeamRequest::Send { block_id, .. }) =
                    requests.pending.remove(&proposal)
            {
                state.team_send_blocks.remove(&block_id);
                state.feedback_blocks.remove(&block_id);
            }
            let message = match outcome {
                TeamProposalCloseOutcome::Dismissed => {
                    "Proposal dismissed. Nothing was sent.".into()
                }
                TeamProposalCloseOutcome::Withdrawn => {
                    "Proposal withdrawn with the conversation. Nothing was sent.".into()
                }
                TeamProposalCloseOutcome::Refused { reason } => reason,
            };
            crate::adapters::tui::handlers::team_command::show_team_send(
                state,
                "team-proposal-status",
                message,
            );
        }
        _ => return,
    }
    state.needs_redraw = true;
}
