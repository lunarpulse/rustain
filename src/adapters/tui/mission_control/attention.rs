//! Which local agents need the operator (Story 26.5, local slice).
//!
//! One projection of the cached subagent roster serves the Agents tab's grouping, the mission
//! strip's names, the status cue's count and `Ctrl+X j`. It reads only what the registry already
//! reports: a typed wait reason and a terminal failure. Nothing here parses output, and an
//! ordinary completion is never a request for attention.
//!
//! * `NEEDS YOU`: the agent is parked on an answer or a decision only the operator can give
//!   (`AwaitingHumanInput`, `AwaitingPeerResponse`), or it failed and the operator has not yet
//!   inspected that attempt. Inspection is opening its window; it settles that attempt alone
//!   (a later attempt has its own agent id) and leaves the failure visible under FINISHED.
//! * `WAITING ON SOMEONE ELSE`: parked on a spoke, an artifact, a budget pause, or suspended.
//! * `WORKING`: running or queued.  * `FINISHED`: done, cancelled, or a settled failure.

use std::collections::HashSet;

use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::text_geometry as geom;
use crate::domain::models::subagent_view::AgentRowView;
use crate::domain::models::{AgentId, NodeState, WaitReason};
use crate::domain::services::peer_text::sanitize_display_line;

/// Names painted on the strip before `+N`.
const STRIP_NAMES: usize = 2;
/// Cells of one name on the strip.
const NAME_CELLS: usize = 14;

/// The four actionability groups, in the order the roster renders them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    NeedsYou,
    WaitingOnOthers,
    Working,
    Finished,
    /// Paired hosts that are not reporting: listed below the four groups, counted in none.
    NotReporting,
}

impl Group {
    /// The words of the group, as the detail names it.
    #[must_use]
    pub const fn word(self) -> &'static str {
        match self {
            Self::NeedsYou => "NEEDS YOU",
            Self::WaitingOnOthers => "WAITING ON SOMEONE ELSE",
            Self::Working => "WORKING",
            Self::Finished => "FINISHED",
            Self::NotReporting => "NOT REPORTING",
        }
    }
}

/// What the operator has already dealt with, and where `Ctrl+X j` last went.
#[derive(Debug, Clone, Default)]
pub struct AttentionState {
    /// Failed attempts the operator inspected (by agent id, so a sibling or a later attempt of
    /// the same label is a different identity).
    settled: HashSet<AgentId>,
    /// The `(wait start, agent id)` key of the target `Ctrl+X j` opened last.
    last_jump: Option<(i64, String)>,
}

impl AttentionState {
    /// Settle one terminal attempt; `true` when it was not settled before.
    pub fn settle(&mut self, id: &AgentId) -> bool {
        self.settled.insert(id.clone())
    }

    /// Forget the inspection of an agent that is no longer a failed one in `entries`: the next
    /// failure of the same agent id is another attempt and needs inspecting again.
    pub fn retain_failed(&mut self, entries: &[AgentRowView]) {
        self.settled.retain(|id| {
            entries
                .iter()
                .any(|entry| entry.agent_id == *id && entry.current_status == NodeState::Failed)
        });
    }

    #[must_use]
    pub fn settled(&self) -> &HashSet<AgentId> {
        &self.settled
    }
}

/// What orders an agent among its group: how long it has waited (when the registry stamped
/// the wait), else how long it has existed.
pub(super) fn wait_key(entry: &AgentRowView) -> i64 {
    entry.waiting_since.unwrap_or(entry.spawned_at)
}

/// The group of one agent.
#[must_use]
pub fn group_of(entry: &AgentRowView, settled: &HashSet<AgentId>) -> Group {
    match entry.current_status {
        NodeState::Waiting => match entry.wait_reason {
            Some(WaitReason::AwaitingHumanInput | WaitReason::AwaitingPeerResponse) => {
                Group::NeedsYou
            }
            _ => Group::WaitingOnOthers,
        },
        NodeState::Suspended => Group::WaitingOnOthers,
        NodeState::Running | NodeState::Created => Group::Working,
        NodeState::Failed if !settled.contains(&entry.agent_id) => Group::NeedsYou,
        NodeState::Failed | NodeState::Completed | NodeState::Cancelled => Group::Finished,
    }
}

/// The roster indexes in render order: group first, then the oldest agent first, ties in the
/// registry's own (stable) order.
#[must_use]
pub fn ordered(entries: &[AgentRowView], settled: &HashSet<AgentId>) -> Vec<(usize, Group)> {
    let mut order: Vec<(usize, Group)> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (index, group_of(entry, settled)))
        .collect();
    order.sort_by_key(|(index, group)| (*group, wait_key(&entries[*index])));
    order
}

/// Every agent that needs the operator, once each, oldest first (a total order, so a jump
/// sequence is reproducible). A host that cannot open an agent's window passes
/// `can_inspect = false`: a failure it could never settle is not an ask it can offer.
fn needs_you<'a>(
    entries: &'a [AgentRowView],
    settled: &HashSet<AgentId>,
    can_inspect: bool,
) -> Vec<&'a AgentRowView> {
    let mut list: Vec<&AgentRowView> = entries
        .iter()
        .filter(|entry| {
            group_of(entry, settled) == Group::NeedsYou
                && (can_inspect || entry.current_status != NodeState::Failed)
        })
        .collect();
    list.sort_by(|a, b| {
        (wait_key(a), a.agent_id.as_str()).cmp(&(wait_key(b), b.agent_id.as_str()))
    });
    list
}

/// How many agents need the operator.
#[must_use]
pub fn count(state: &TuiState) -> usize {
    let settled = state.attention.settled();
    // A paired peer's agent counts once however many things it asks (Story 26.5).
    // An item of a shared room counts once, as its own row (Story 28.6).
    let remote = state
        .roster
        .asking()
        .iter()
        .filter(|row| row.remote || row.is_room_item())
        .count();
    remote
        + state
            .agent_panel_state
            .cached_entries
            .iter()
            .filter(|entry| group_of(entry, settled) == Group::NeedsYou)
            .count()
}

/// Whether `Ctrl+X j` has somewhere to take the operator for `entry`: a failed attempt opens
/// its window, an ask opens the decision that answers it (an ask whose decision has not reached
/// the queue has no surface yet, and is not a jump target).
fn routable(state: &TuiState, entry: &AgentRowView) -> bool {
    entry.current_status == NodeState::Failed
        || crate::adapters::tui::decision_queue::has_decision_for_agent(state, &entry.agent_id)
}

/// The target of the next `Ctrl+X j`: the first routable needing agent after the one opened
/// last, wrapping. A settled, finished or vanished agent is skipped because it is no longer in
/// the list.
#[must_use]
pub fn next_target(state: &TuiState) -> Option<AgentId> {
    let list: Vec<&AgentRowView> = needs_you(
        &state.agent_panel_state.cached_entries,
        state.attention.settled(),
        true,
    )
    .into_iter()
    .filter(|entry| routable(state, entry))
    .collect();
    let first = list.first()?;
    let after = state.attention.last_jump.as_ref();
    let pick = after
        .and_then(|(at, id)| {
            list.iter()
                .find(|entry| (wait_key(entry), entry.agent_id.as_str()) > (*at, id.as_str()))
        })
        .unwrap_or(first);
    Some(pick.agent_id.clone())
}

/// Where the standalone host's `Ctrl+X j` goes next.
#[derive(Debug, PartialEq, Eq)]
pub enum Jump {
    Local(AgentId),
    Remote(crate::domain::models::roster::TargetKey),
}

/// The next target across the host's own agents and the paired peers' asks as one order
/// (oldest wait first, then identity), after the one opened last, wrapping. A peer's ask never
/// waits behind a local agent that keeps asking.
#[must_use]
pub fn next_merged(state: &TuiState) -> Option<Jump> {
    let mut list: Vec<((i64, String), Jump)> = needs_you(
        &state.agent_panel_state.cached_entries,
        state.attention.settled(),
        true,
    )
    .into_iter()
    .filter(|entry| routable(state, entry))
    .map(|entry| {
        (
            (wait_key(entry), entry.agent_id.as_str().to_owned()),
            Jump::Local(entry.agent_id.clone()),
        )
    })
    .collect();
    list.extend(state.roster.targets().into_iter().map(|target| {
        (
            (target.since.unwrap_or(i64::MAX), target.key.0.clone()),
            Jump::Remote(target.key.clone()),
        )
    }));
    list.sort_by(|a, b| a.0.cmp(&b.0));
    let after = state.attention.last_jump.as_ref();
    let at = after
        .and_then(|cursor| list.iter().position(|(key, _)| key > cursor))
        .unwrap_or(0);
    if list.is_empty() {
        return None;
    }
    Some(list.swap_remove(at).1)
}

/// Remember that `Ctrl+X j` opened the paired peer's target `key`, which waited since `since`.
pub fn note_remote_jump(
    state: &mut TuiState,
    since: Option<i64>,
    key: &crate::domain::models::roster::TargetKey,
) {
    state.attention.last_jump = Some((since.unwrap_or(i64::MAX), key.0.clone()));
}

/// Remember that `Ctrl+X j` opened `id`.
pub fn note_jump(state: &mut TuiState, id: &AgentId) {
    let key = state
        .agent_panel_state
        .cached_entries
        .iter()
        .find(|entry| &entry.agent_id == id)
        .map(|entry| (wait_key(entry), entry.agent_id.as_str().to_owned()));
    state.attention.last_jump = key;
}

/// The strip's names: the oldest needing agents of `entries` (each a single safe line,
/// cell-bounded), then `+N` for the rest. `None` when nothing needs the operator.
/// `can_inspect`: the host can open an agent's window (see [`needs_you`]).
#[must_use]
pub fn strip_names(
    entries: &[AgentRowView],
    settled: &HashSet<AgentId>,
    can_inspect: bool,
) -> Option<String> {
    strip_names_with(entries, settled, can_inspect, &[])
}

/// [`strip_names`] followed by the labels of the daemon roster's agents that ask (a paired
/// peer's, or the daemon's own), each counted once: peer text is made safe and bounded here,
/// before any width is applied.
#[must_use]
pub fn strip_names_with(
    entries: &[AgentRowView],
    settled: &HashSet<AgentId>,
    can_inspect: bool,
    extra: &[&str],
) -> Option<String> {
    let list = needs_you(entries, settled, can_inspect);
    let labels: Vec<&str> = list
        .iter()
        .map(|entry| entry.subagent_type.as_str())
        .chain(extra.iter().copied())
        .collect();
    if labels.is_empty() {
        return None;
    }
    use std::fmt::Write as _;
    let mut out = String::new();
    for label in labels.iter().take(STRIP_NAMES) {
        if !out.is_empty() {
            out.push_str(", ");
        }
        let safe = sanitize_display_line(label);
        out.push_str(&geom::ellipsize(&safe, NAME_CELLS, "\u{2026}"));
    }
    if labels.len() > STRIP_NAMES {
        let _ = write!(out, " +{}", labels.len() - STRIP_NAMES);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::subagent_view::OwnershipKind;

    fn entry(name: &str, status: NodeState, at: i64) -> AgentRowView {
        AgentRowView {
            isolated: false,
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
            wait_reason: None,
            waiting_since: None,
        }
    }

    fn asking(name: &str, at: i64) -> AgentRowView {
        AgentRowView {
            wait_reason: Some(WaitReason::AwaitingHumanInput),
            waiting_since: None,
            ..entry(name, NodeState::Waiting, at)
        }
    }

    fn state_with(entries: Vec<AgentRowView>) -> TuiState {
        let mut state = TuiState::new(80, 24);
        state.agent_panel_state.cached_entries = entries;
        state
    }

    #[test]
    fn story26_5_only_an_operator_ask_or_an_uninspected_failure_needs_you() {
        let settled = HashSet::new();
        let group = |e: &AgentRowView| group_of(e, &settled);
        assert_eq!(group(&asking("a", 1)), Group::NeedsYou);
        let mut decision = entry("d", NodeState::Waiting, 1);
        decision.wait_reason = Some(WaitReason::AwaitingPeerResponse);
        assert_eq!(group(&decision), Group::NeedsYou);
        for reason in [
            None,
            Some(WaitReason::AwaitingSpoke),
            Some(WaitReason::BudgetPaused),
            Some(WaitReason::AwaitingUpstreamArtifact),
        ] {
            let mut other = entry("o", NodeState::Waiting, 1);
            other.wait_reason = reason;
            assert_eq!(group(&other), Group::WaitingOnOthers, "{reason:?}");
        }
        assert_eq!(
            group(&entry("s", NodeState::Suspended, 1)),
            Group::WaitingOnOthers
        );
        assert_eq!(group(&entry("r", NodeState::Running, 1)), Group::Working);
        assert_eq!(group(&entry("q", NodeState::Created, 1)), Group::Working);
        // Ordinary completion is not a request for attention.
        assert_eq!(group(&entry("c", NodeState::Completed, 1)), Group::Finished);
        assert_eq!(group(&entry("x", NodeState::Cancelled, 1)), Group::Finished);
        assert_eq!(group(&entry("f", NodeState::Failed, 1)), Group::NeedsYou);
    }

    #[test]
    fn story26_5_the_roster_renders_needs_you_waiting_working_finished_oldest_first() {
        let entries = vec![
            entry("done", NodeState::Completed, 1),
            entry("work-new", NodeState::Running, 9),
            entry("work-old", NodeState::Running, 2),
            entry("parked", NodeState::Waiting, 3),
            asking("ask-new", 8),
            asking("ask-old", 4),
        ];
        let names: Vec<&str> = ordered(&entries, &HashSet::new())
            .into_iter()
            .map(|(index, _)| entries[index].subagent_type.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "ask-old", "ask-new", "parked", "work-old", "work-new", "done"
            ]
        );
    }

    #[test]
    fn story26_5_the_oldest_wait_comes_first_not_the_oldest_agent() {
        let mut long_lived = asking("long-lived", 1);
        long_lived.waiting_since = Some(900);
        let mut early_waiter = asking("early-waiter", 50);
        early_waiter.waiting_since = Some(100);
        let entries = vec![long_lived, early_waiter];
        let names: Vec<&str> = ordered(&entries, &HashSet::new())
            .into_iter()
            .map(|(index, _)| entries[index].subagent_type.as_str())
            .collect();
        assert_eq!(names, ["early-waiter", "long-lived"]);
    }

    #[test]
    fn story26_5_equal_ages_keep_the_registry_order() {
        let entries = vec![
            entry("first", NodeState::Running, 0),
            entry("second", NodeState::Running, 0),
            entry("third", NodeState::Running, 0),
        ];
        let order = ordered(&entries, &HashSet::new());
        assert_eq!(
            order.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            [0, 1, 2]
        );
    }

    #[test]
    fn story26_5_inspecting_one_failed_attempt_settles_only_that_attempt() {
        let (a, b) = (
            entry("worker", NodeState::Failed, 1),
            entry("worker", NodeState::Failed, 2),
        );
        let mut state = state_with(vec![a.clone(), b.clone()]);
        assert_eq!(count(&state), 2, "two failed attempts, two cues");
        assert!(state.attention.settle(&a.agent_id));
        assert!(
            !state.attention.settle(&a.agent_id),
            "a reinspection changes nothing"
        );
        assert_eq!(count(&state), 1);
        assert_eq!(next_target(&state), Some(b.agent_id.clone()));
        // A later failed attempt with the same label is a new identity and still needs you.
        let later = entry("worker", NodeState::Failed, 3);
        state.agent_panel_state.cached_entries.push(later.clone());
        assert_eq!(count(&state), 2);
        // The settled failure remains in the roster, under FINISHED.
        let order = ordered(
            &state.agent_panel_state.cached_entries,
            state.attention.settled(),
        );
        assert_eq!(order.last().map(|(_, g)| *g), Some(Group::Finished));
    }

    #[test]
    fn story26_5_jump_visits_each_target_in_turn_wraps_and_skips_the_gone() {
        let (a, b, c) = (
            entry("a", NodeState::Failed, 1),
            entry("b", NodeState::Failed, 2),
            entry("c", NodeState::Failed, 3),
        );
        let quiet = entry("quiet", NodeState::Running, 0);
        let mut state = state_with(vec![c.clone(), quiet, a.clone(), b.clone()]);
        let mut visited = Vec::new();
        for _ in 0..4 {
            let id = next_target(&state).expect("a target");
            note_jump(&mut state, &id);
            visited.push(id);
        }
        assert_eq!(
            visited,
            [
                a.agent_id.clone(),
                b.agent_id.clone(),
                c.agent_id.clone(),
                a.agent_id.clone()
            ],
            "oldest first, then wrap"
        );
        // `a` was opened last; `b` leaves: the next target is `c`, never a stale one.
        state
            .agent_panel_state
            .cached_entries
            .retain(|e| e.agent_id != b.agent_id);
        assert_eq!(next_target(&state), Some(c.agent_id));
        state.agent_panel_state.cached_entries.clear();
        assert_eq!(next_target(&state), None);
    }

    #[test]
    fn story26_5_an_ask_with_no_decision_yet_is_not_a_jump_target() {
        let ask = asking("asker", 1);
        let failed = entry("failed", NodeState::Failed, 2);
        let state = state_with(vec![ask.clone(), failed.clone()]);
        assert_eq!(count(&state), 2, "both need the operator");
        assert_eq!(
            next_target(&state),
            Some(failed.agent_id),
            "only the one with a surface can be opened"
        );
        assert_eq!(next_target(&state_with(vec![ask])), None);
    }

    #[test]
    fn story26_5_the_strip_names_the_oldest_asks_bounded_with_overflow_and_one_agent_counts_once() {
        let state = state_with(vec![
            asking("alpha", 1),
            asking("beta", 2),
            asking("gamma", 3),
            asking("delta", 4),
        ]);
        assert_eq!(count(&state), 4);
        let names = |state: &TuiState| {
            strip_names(
                &state.agent_panel_state.cached_entries,
                state.attention.settled(),
                true,
            )
        };
        assert_eq!(names(&state).as_deref(), Some("alpha, beta +2"));
        assert_eq!(names(&state_with(Vec::new())), None);
        // A host that cannot open a window offers no failure it could never settle.
        let failed = vec![entry("broken", NodeState::Failed, 1)];
        assert_eq!(
            strip_names(&failed, &HashSet::new(), true).as_deref(),
            Some("broken")
        );
        assert_eq!(strip_names(&failed, &HashSet::new(), false), None);
        let hostile = state_with(vec![asking(
            "evil\nNeeds you\u{1b}[31m\u{202e}-and-a-very-long-label-that-is-cut",
            1,
        )]);
        let names = names(&hostile).expect("one name");
        assert!(!names.contains(['\n', '\u{1b}', '\u{202e}']), "{names:?}");
        assert!(geom::cells(&names) <= NAME_CELLS, "{names:?}");
    }

    #[test]
    fn story26_5_a_peers_ask_is_reached_in_one_cycle_with_the_local_agents_that_need_you() {
        use crate::adapters::tui::roster_client::fixtures::{ask, peer, view};
        let mut state = state_with(vec![
            entry("early", NodeState::Failed, 5),
            entry("late", NodeState::Failed, 50),
        ]);
        let srv = peer("srv");
        assert!(crate::adapters::tui::roster_client::apply_view(
            &mut state,
            view(1, 1, vec![ask(&srv, "t1", "a1", 20)]),
        ));
        let mut visited = Vec::new();
        for _ in 0..4 {
            let jump = next_merged(&state).expect("something needs you");
            match &jump {
                Jump::Local(id) => {
                    note_jump(&mut state, id);
                    visited.push(
                        state
                            .agent_panel_state
                            .cached_entries
                            .iter()
                            .find(|e| &e.agent_id == id)
                            .map(|e| e.subagent_type.clone())
                            .unwrap(),
                    );
                }
                Jump::Remote(key) => {
                    let since = state
                        .roster
                        .targets()
                        .iter()
                        .find(|t| &t.key == key)
                        .and_then(|t| t.since);
                    note_remote_jump(&mut state, since, key);
                    visited.push(format!("remote {}", key.0));
                }
            }
        }
        assert_eq!(
            visited,
            ["early", "remote t1", "late", "early"],
            "oldest wait first across both kinds, then wrapping: the peer's ask is not starved"
        );
    }

    #[test]
    fn story26_5_a_failure_inspected_once_is_new_again_when_the_agent_fails_again() {
        let failed = entry("worker", NodeState::Failed, 5);
        let id = failed.agent_id.clone();
        let mut state = state_with(vec![failed.clone()]);
        assert!(state.attention.settle(&id));
        state
            .attention
            .retain_failed(&state.agent_panel_state.cached_entries);
        assert!(
            state.attention.settled().contains(&id),
            "still the same failure"
        );
        // The agent is attached again and runs: its next failure is another attempt.
        let running = AgentRowView {
            current_status: NodeState::Running,
            ..failed
        };
        state.attention.retain_failed(&[running]);
        assert!(!state.attention.settled().contains(&id));
    }
}
