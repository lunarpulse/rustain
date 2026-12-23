//! Story 26.5 AC6 — the attached client's copy of the daemon's agent roster.
//!
//! The daemon publishes its own roster on the attach stream (`RawEventKind::AgentRoster`): the
//! writer is sent the rows, a read-only mirror the counts. This module only records what the
//! frame says; every roster the client shows is therefore the daemon's current one, replaced
//! whole by each frame, never merged with an older one and never read from the attaching
//! client's own working directory. A frame without rows drops every row the client held, so a
//! mirror never keeps names it was once sent.

use crate::adapters::tui::state::TuiState;
use crate::domain::models::subagent_view::{
    AgentRosterView, AgentRowView, RosterCounts, WireAgentRow,
};

/// What the attached daemon last said of its roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachedAgents {
    /// The writer's view: the rows the daemon sent (bounded), the roster's real counts, and how
    /// many agents the rows leave out.
    Rows {
        rows: Vec<AgentRowView>,
        counts: RosterCounts,
        omitted: usize,
    },
    /// A read-only mirror's view: the counts, nothing to name or act on.
    Counts(RosterCounts),
}

impl AttachedAgents {
    /// `(running, total)` as the daemon counted them, or `None` while it supervises nothing.
    #[must_use]
    pub fn running_total(&self) -> Option<(usize, usize)> {
        let counts = match self {
            Self::Rows { counts, .. } | Self::Counts(counts) => counts,
        };
        (counts.total > 0).then_some((counts.running, counts.total))
    }

    /// The rows the daemon's frame left out (a bounded projection says so).
    #[must_use]
    pub fn omitted(&self) -> usize {
        match self {
            Self::Rows { omitted, .. } => *omitted,
            Self::Counts(_) => 0,
        }
    }

    /// The rows the client holds: none for a mirror.
    #[must_use]
    pub fn rows(&self) -> &[AgentRowView] {
        match self {
            Self::Rows { rows, .. } => rows,
            Self::Counts(_) => &[],
        }
    }
}

/// Apply one roster frame, replacing whatever the client held. Returns `true`: the strip must
/// be repainted.
pub fn apply(state: &mut TuiState, view: AgentRosterView) -> bool {
    state.attached_agents = Some(match view.rows {
        Some(rows) => AttachedAgents::Rows {
            rows: rows.into_iter().map(WireAgentRow::into_view).collect(),
            counts: view.counts,
            omitted: view.omitted,
        },
        None => AttachedAgents::Counts(view.counts),
    });
    state.needs_redraw = true;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::tui::keymap::Host;
    use crate::adapters::tui::widgets::mission_strip;
    use crate::domain::models::subagent_view::{AgentRowView, OwnershipKind};
    use crate::domain::models::{AgentId, NodeState, WaitReason};

    fn row(name: &str, status: NodeState, at: i64) -> AgentRowView {
        AgentRowView {
            agent_id: AgentId::new(),
            parent_id: AgentId::root(),
            subagent_type: name.to_owned(),
            spawned_at: at,
            depth: 1,
            current_status: status,
            ownership: OwnershipKind::Owned,
            effective_model: String::new(),
            tools_summary: String::new(),
            tokens_in: 0,
            tokens_out: 0,
            cache_creation_tokens: None,
            cache_read_tokens: None,
            reasoning_tokens: None,
            turns: 0,
            isolated: false,
            wait_reason: (status == NodeState::Waiting).then_some(WaitReason::AwaitingHumanInput),
            waiting_since: None,
        }
    }

    fn strip(state: &TuiState) -> String {
        let facts = mission_strip::facts(state, Host::Attached, None);
        mission_strip::text(&facts, Host::Attached, 80)
    }

    #[test]
    fn story26_5_the_writer_strip_names_the_daemons_asks_and_the_mirror_strip_counts_only() {
        let roster = vec![
            row("alpha", NodeState::Waiting, 1),
            row("beta", NodeState::Running, 2),
        ];
        let mut writer = TuiState::new(80, 24);
        assert!(apply(&mut writer, AgentRosterView::for_writer(&roster)));
        assert_eq!(strip(&writer), "Asks you: alpha \u{B7} Agents 1/2");
        let mut mirror = TuiState::new(80, 24);
        assert!(apply(&mut mirror, AgentRosterView::for_mirror(&roster)));
        assert_eq!(strip(&mirror), "Agents 1/2", "counts, no name and no ask");
        assert!(
            mirror
                .attached_agents
                .as_ref()
                .is_some_and(|held| held.rows().is_empty()),
            "a mirror holds no row"
        );
    }

    #[test]
    fn story26_5_a_truncated_roster_is_counted_whole_and_the_strip_says_what_is_unlisted() {
        let roster: Vec<AgentRowView> = (0..300)
            .map(|n| row(&format!("a{n}"), NodeState::Running, n))
            .collect();
        let mut state = TuiState::new(80, 24);
        apply(&mut state, AgentRosterView::for_writer(&roster));
        let held = state.attached_agents.as_ref().expect("a roster");
        assert_eq!(held.rows().len(), 256);
        assert_eq!(held.omitted(), 44);
        assert_eq!(strip(&state), "Agents 300/300 (+44 unlisted)");
    }

    #[test]
    fn story26_5_each_frame_replaces_the_roster_and_a_counts_frame_drops_every_row() {
        let first = vec![row("alpha", NodeState::Running, 1)];
        let second = vec![row("gamma", NodeState::Running, 3)];
        let mut state = TuiState::new(80, 24);
        apply(&mut state, AgentRosterView::for_writer(&first));
        apply(&mut state, AgentRosterView::for_writer(&second));
        let names: Vec<&str> = state
            .attached_agents
            .as_ref()
            .expect("a roster")
            .rows()
            .iter()
            .map(|entry| entry.subagent_type.as_str())
            .collect();
        assert_eq!(names, ["gamma"], "replaced, not merged: no duplicate");
        assert!(
            state.agent_panel_state.cached_entries.is_empty(),
            "the local registry's roster is never written by the daemon's"
        );
        // The same session handed a counts frame holds no row, and so no authority to name one.
        apply(&mut state, AgentRosterView::for_mirror(&second));
        assert!(
            state
                .attached_agents
                .as_ref()
                .is_some_and(|held| held.rows().is_empty()),
            "a counts frame drops every row"
        );
        apply(&mut state, AgentRosterView::for_writer(&[]));
        assert_eq!(strip(&state), "^X l Messages");
    }
}
