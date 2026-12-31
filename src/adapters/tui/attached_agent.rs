//! The attached host's agent page and its instruction editor (Story 26.5, protocol 30).
//!
//! Opening a local child's row of the daemon's roster reaches the same agent page the standalone
//! terminal has, with the same private instruction editor ([`agent_engagement`]); only where the
//! facts come from differs. The attached client holds no registry: the page is what the daemon
//! said when it opened (`RosterDetail::Child`), the row is the roster's own, and a send is one
//! [`ClientFrame::InstructChild`] that the daemon judges at its effect (trusted-local, read-write,
//! the writer lease, a running child of its own). The editor can therefore be offered, never
//! authorised, here: its Send is a request, and a refusal is said in the daemon's words.
//!
//! The daemon keeps no journal of an instruction, so the receipt ladder ends at
//! [`LocalEngageStatus::Handed`]: put into the agent's mailbox, not read back.

use std::collections::BTreeMap;

use crate::adapters::daemon::protocol::{ClientFrame, InstructOutcome};
use crate::adapters::share::PrivateText;
use crate::adapters::tui::agent_engagement;
use crate::adapters::tui::agent_window::AgentWindowState;
use crate::adapters::tui::app::InputAction;
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::presentation::reducer;
use crate::adapters::tui::room_door::inert;
use crate::adapters::tui::state::TuiState;
use crate::domain::models::roster::{RosterKey, RosterRow};
use crate::domain::models::subagent_view::{AgentRowView, OwnershipKind};
use crate::domain::models::{AgentId, CorrelationId, NodeState};
use crate::infrastructure::subagent::local_engagement::{
    LocalEngageCommand, LocalEngageRefusal, LocalEngageStatus, LocalEngageTarget,
};

/// What the editor calls the place the attempt runs in (the standalone host names its
/// conversation here).
const ROOT: &str = "daemon";
/// The most sends waiting for an answer: the editor allows one pending send per attempt and eight
/// parked drafts, so a larger book is not a state the editor can reach.
const MAX_IN_FLIGHT: usize = 16;

/// The sends made and not yet answered, by request number.
#[derive(Debug, Default)]
pub struct InFlight(BTreeMap<u32, (LocalEngageTarget, CorrelationId)>);

fn target(agent: &AgentId) -> LocalEngageTarget {
    LocalEngageTarget {
        root: ROOT.to_owned(),
        attempt: agent.clone(),
    }
}

/// The roster's row of a local agent, in the shape the agent page reads. Only what the roster
/// said: a state word, a label and when a wait began.
fn view_of(row: &RosterRow, agent: &AgentId) -> AgentRowView {
    let current_status = match row.status.as_str() {
        "working" => NodeState::Running,
        "finished" => NodeState::Completed,
        "failed" => NodeState::Failed,
        _ => NodeState::Waiting,
    };
    AgentRowView {
        isolated: false,
        agent_id: agent.clone(),
        parent_id: AgentId::root(),
        subagent_type: row.label.clone(),
        spawned_at: 0,
        depth: 1,
        current_status,
        ownership: OwnershipKind::Owned,
        effective_model: String::new(),
        tools_summary: String::new(),
        tokens_in: 0,
        tokens_out: 0,
        cache_creation_tokens: None,
        cache_read_tokens: None,
        reasoning_tokens: None,
        turns: 0,
        wait_reason: None,
        waiting_since: row.waiting_since,
    }
}

fn local_row<'a>(state: &'a TuiState, agent: &AgentId) -> Option<&'a RosterRow> {
    state
        .roster
        .view()?
        .rows
        .as_ref()?
        .iter()
        .find(|row| matches!(&row.key, RosterKey::Local { agent_id } if agent_id == agent))
}

/// Open the agent page of a local child with the page the daemon returned.
pub(crate) fn open(state: &mut TuiState, agent: &AgentId, page: &str) {
    let Some(row) = local_row(state, agent) else {
        return;
    };
    let entries = [view_of(row, agent)];
    let window = AgentWindowState::of_daemon(agent.clone(), &entries, page);
    let title = window.title();
    reducer::open_agent_window(state, window, title);
    sync(state);
}

/// The roster moved or the connection changed: the open page follows its agent (a vanished one
/// keeps its last facts under `This agent is no longer running.`), and the editor is told what
/// may be written to it now.
pub(crate) fn sync(state: &mut TuiState) {
    let Some(window) = state.agent_window.as_ref() else {
        return;
    };
    if !state.roster.attached() {
        return;
    }
    let agent = window.agent_id.clone();
    let row = local_row(state, &agent);
    let entries: Vec<AgentRowView> = row.map(|row| view_of(row, &agent)).into_iter().collect();
    let words = row.map(|row| row.status.clone());
    let page = state.roster.page(agent.as_str()).map(str::to_owned);
    let stale = state.roster.stale();
    if let Some(window) = state.agent_window.as_mut() {
        window.follow(&entries, page.as_deref());
    }
    let here = target(&agent);
    let (exact, availability) = match (words.as_deref(), stale) {
        (_, true) => (None, Err("The daemon connection is gone")),
        (None, _) => (None, Err("Exact local attempt unavailable")),
        (Some("working"), _) => (Some(&here), Ok(())),
        (Some("finished" | "failed"), _) => (Some(&here), Err("Attempt is terminal")),
        (Some(_), _) => (Some(&here), Err("Attempt is not running")),
    };
    agent_engagement::sync_source(state, exact, availability);
    state.needs_redraw = true;
}

/// What the key front door produced in the agent page: only a send leaves the host, as one
/// request to the daemon; every other action is the page's own state.
pub(crate) fn take(state: &mut TuiState, action: InputAction) {
    if let InputAction::SendLocalEngagement(command) = action {
        send(state, command);
    }
}

fn refuse(state: &mut TuiState, command: &LocalEngageCommand, words: &str) {
    agent_engagement::set_status(
        state,
        &command.target,
        &command.correlation,
        LocalEngageStatus::Refused {
            reason: LocalEngageRefusal::Unavailable,
        },
    );
    agent_engagement::set_daemon_note(state, &command.target, words.to_owned());
    notifications::warning(state, NoticeSource::Peer, words.to_owned());
}

fn send(state: &mut TuiState, command: LocalEngageCommand) {
    if !agent_engagement::issued(state, &command) {
        return;
    }
    if state.roster.stale() || state.roster.in_flight.0.len() >= MAX_IN_FLIGHT {
        refuse(
            state,
            &command,
            "The daemon connection is gone. Nothing was sent.",
        );
        return;
    }
    let LocalEngageCommand {
        target,
        correlation,
        text,
    } = command;
    let frame = |request| ClientFrame::InstructChild {
        request,
        correlation: correlation.0.clone(),
        agent_id: target.attempt.clone(),
        text: PrivateText::new(text),
    };
    let request = state.roster.queue(frame);
    state
        .roster
        .in_flight
        .0
        .insert(request, (target, correlation));
}

/// The daemon answered a send of this client.
pub(crate) fn on_result(
    state: &mut TuiState,
    request: u32,
    correlation: &str,
    outcome: InstructOutcome,
) {
    let Some((target, sent)) = state.roster.in_flight.0.remove(&request) else {
        return;
    };
    if sent.0 != correlation {
        // Not the answer to that send: it stays unanswered, never taken for delivered.
        state.roster.in_flight.0.insert(request, (target, sent));
        return;
    }
    match outcome {
        InstructOutcome::Accepted => {
            agent_engagement::set_status(state, &target, &sent, LocalEngageStatus::Handed);
        }
        InstructOutcome::Refused { reason } => {
            agent_engagement::set_status(
                state,
                &target,
                &sent,
                LocalEngageStatus::Refused {
                    reason: LocalEngageRefusal::Unavailable,
                },
            );
            let words = inert(&reason, 160);
            agent_engagement::set_daemon_note(state, &target, words.clone());
            notifications::warning(
                state,
                NoticeSource::Peer,
                format!("The daemon refused: {words}"),
            );
        }
    }
    state.needs_redraw = true;
}

/// The connection ended with sends unanswered: each may or may not have been taken, and none is
/// sent again.
pub(crate) fn lost(state: &mut TuiState) {
    let unanswered = std::mem::take(&mut state.roster.in_flight.0);
    for (target, sent) in unanswered.into_values() {
        agent_engagement::set_status(state, &target, &sent, LocalEngageStatus::Unknown);
    }
    sync(state);
}

#[cfg(test)]
#[path = "attached_agent_tests.rs"]
mod tests;
