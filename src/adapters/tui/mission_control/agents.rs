//! The Agents tab's rows (Story 21.7 A6, AC11): the subagent roster the registry last
//! reported, as a list tab.
//!
//! No second renderer and no poll: a row is `agent_panel::row_text` of a cached
//! `AgentRowView`, the wide detail preview is `agent_panel::detail_text`, and the tab follows
//! the registry through the one refresh the event loop already runs on every subagent
//! `CapabilityEvent` ([`sync`]). A row's id is the agent id, so a selection survives a refresh
//! that reorders the roster and a vanished agent leaves the muted placeholder behind (A3).

use std::collections::{HashMap, HashSet};

use super::roster_rows::{self, Keyed};
use super::{McRow, McTab, attention};
use crate::adapters::tui::app::InputAction;
use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::widgets::agent_panel::{self, RowWords};
use crate::domain::models::SentThreadOffer;
use crate::domain::models::subagent_view::{AgentRowView, ChildUsage};
use crate::domain::models::{AgentId, NodeState};

/// What the tab shows: the rows and the words for an empty roster.
pub struct AgentsList {
    pub rows: Vec<McRow>,
    pub empty: Option<String>,
    /// The group headings with their counts (`NEEDS YOU 1 · WORKING 2`), painted above the
    /// rows when the roster spans more than one group.
    pub note: Option<String>,
}

/// The zero state: the roster is empty, so say how it fills (Story 26.5, AC1).
pub const EMPTY: &str = "No agents yet. Start one, or pair with a server agent (/pair).";

#[cfg(test)]
thread_local! {
    /// How many details this thread built (the witness that a refresh builds none).
    static DETAIL_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Build the tab from the roster and the cached tails of their output: NEEDS YOU, WAITING ON
/// SOMEONE ELSE, WORKING, then FINISHED, the oldest first in each group and ties in the
/// registry's order. A row's id is the agent id, so the order never changes which agent is
/// selected.
#[must_use]
pub fn list(
    entries: &[AgentRowView],
    tails: &HashMap<AgentId, String>,
    settled: &HashSet<AgentId>,
) -> AgentsList {
    list_with(entries, tails, settled, &Accounts::default(), Vec::new())
}

/// What the registry's own accounting says of the rows: each child's usage and which failed
/// children outlived their parent.
#[derive(Default)]
pub struct Accounts<'a> {
    usage: Option<&'a HashMap<AgentId, ChildUsage>>,
    parent_finished: Option<&'a HashSet<AgentId>>,
}

impl<'a> Accounts<'a> {
    #[must_use]
    pub fn new(
        usage: &'a HashMap<AgentId, ChildUsage>,
        parent_finished: &'a HashSet<AgentId>,
    ) -> Self {
        Self {
            usage: Some(usage),
            parent_finished: Some(parent_finished),
        }
    }

    /// The words of one row. A failed child whose parent finished says so; the spend is the
    /// child's own accounting, else the tokens its row carries, else none: a row with no
    /// measured spend keeps its pinned shape (state, owner, label, status, tail) and the
    /// detail says `Spend: not reported`.
    fn words(&self, entry: &AgentRowView) -> RowWords {
        let finished = entry.current_status == NodeState::Failed
            && self
                .parent_finished
                .is_some_and(|set| set.contains(&entry.agent_id));
        let status = if finished {
            format!("{} (its parent finished)", agent_panel::status_word(entry))
        } else {
            agent_panel::status_word(entry).to_owned()
        };
        let own = self
            .usage
            .and_then(|usage| usage.get(&entry.agent_id))
            .and_then(ChildUsage::words);
        RowWords {
            status,
            spend: own.or_else(|| agent_panel::spend_text(entry)),
        }
    }

    /// What the detail says of spend.
    fn spend_line(&self, entry: &AgentRowView) -> String {
        self.words(entry)
            .spend
            .unwrap_or_else(|| "not reported".to_owned())
    }
}

/// [`list`] with the paired peers' rows (Story 26.5) merged in: the same four groups, the
/// oldest wait first, the local registry's rows before a peer's on a tie.
#[must_use]
pub fn list_with(
    entries: &[AgentRowView],
    tails: &HashMap<AgentId, String>,
    settled: &HashSet<AgentId>,
    accounts: &Accounts<'_>,
    remote: Vec<Keyed>,
) -> AgentsList {
    let order = attention::ordered(entries, settled);
    let mut keyed = order
        .into_iter()
        .map(|(index, group)| {
            let entry = &entries[index];
            let tail = tails.get(&entry.agent_id).map_or("", String::as_str);
            let words = accounts.words(entry);
            let mut keep = vec![
                words.status.clone(),
                agent_panel::where_word(entry.ownership).to_owned(),
            ];
            keep.extend(words.spend.clone());
            // The detail is built for the selected row alone, by [`detail_for`].
            let row = McRow::new(
                entry.agent_id.as_str(),
                &agent_panel::row_text_with(entry, tail, &words),
                "",
            )
            .with_lazy_detail()
            .with_compact(agent_panel::compact_text_with(entry, &words), keep);
            Keyed {
                group,
                wait: attention::wait_key(entry),
                row,
            }
        })
        .collect::<Vec<_>>();
    keyed.extend(remote);
    keyed.sort_by_key(|keyed| (keyed.group, keyed.wait));
    let note = roster_rows::group_note(keyed.iter().map(|keyed| keyed.group));
    let rows = keyed.into_iter().map(|keyed| keyed.row).collect::<Vec<_>>();
    AgentsList {
        empty: rows.is_empty().then(|| EMPTY.to_owned()),
        rows,
        note,
    }
}

/// The detail preview of one agent: its group, the facts, the spend line and the tail of its
/// output. Built only for the row that is selected or copied, never for the whole roster.
fn detail_of(
    entry: &AgentRowView,
    entries: &[AgentRowView],
    tail: &str,
    accounts: &Accounts<'_>,
    settled: &HashSet<AgentId>,
) -> String {
    #[cfg(test)]
    DETAIL_BUILDS.with(|builds| builds.set(builds.get() + 1));
    // The spend line sits after the facts, so the head of the detail stays as pinned.
    let body = agent_panel::detail_text(entry, entries, tail).replacen(
        "\n\nRecent output:",
        &format!("\nSpend: {}\n\nRecent output:", accounts.spend_line(entry)),
        1,
    );
    format!(
        "Group: {}\n{body}",
        attention::group_of(entry, settled).word()
    )
}

/// The detail of the local agent a row id names, from the registry's cache; `None` once the
/// agent has left it.
#[must_use]
pub fn detail_for(state: &TuiState, id: &str) -> Option<String> {
    let panel = &state.agent_panel_state;
    let entry = panel
        .cached_entries
        .iter()
        .find(|entry| entry.agent_id.as_str() == id)?;
    let tail = panel
        .spool_tail_cache
        .get(&entry.agent_id)
        .map_or("", String::as_str);
    Some(detail_of(
        entry,
        &panel.cached_entries,
        tail,
        &Accounts::new(&panel.usage, &panel.parent_finished),
        state.attention.settled(),
    ))
}

/// The agent a row id names.
#[must_use]
pub fn agent_id(id: &str) -> AgentId {
    AgentId::from_validated(id.to_owned())
}

/// `Enter` on an Agents row.
#[must_use]
pub fn open_action(id: &str) -> InputAction {
    InputAction::OpenAgentWindow(agent_id(id))
}

/// The roster entry of the selected row, if it is still there.
#[must_use]
pub fn selected(state: &TuiState) -> Option<&AgentRowView> {
    let id = state.mission_control.selected_id()?;
    state
        .agent_panel_state
        .cached_entries
        .iter()
        .find(|entry| entry.agent_id.as_str() == id)
}

/// The verified peer exchange of the selected row (story `agents-thread` D2, D3): the offer
/// the A2A owner computed for that very agent id at the last roster refresh, only while the
/// row is still in the roster. Never a label, never a guess.
#[must_use]
pub fn thread_offer(state: &TuiState) -> Option<&SentThreadOffer> {
    let entry = selected(state)?;
    state.agent_threads.offers.get(&entry.agent_id)
}

/// A `t` lookup for the selected row is in flight (the rail says so and `t` is inert).
#[must_use]
pub fn thread_pending(state: &TuiState) -> bool {
    selected(state).is_some_and(|entry| {
        state
            .agent_threads
            .opening
            .as_ref()
            .is_some_and(|opening| opening.agent == entry.agent_id)
    })
}

/// The registry changed (or the tab opened): rebuild the tab's rows and refresh an open agent
/// window from the same cache.
pub fn sync(state: &mut TuiState) {
    let panel = &state.agent_panel_state;
    // The attached host shows the daemon's roster alone; the standalone host merges the paired
    // peers' rows (Story 26.5) into its own registry's.
    let list = if state.roster.attached() {
        roster_rows::attached_list(&state.roster)
    } else {
        list_with(
            &panel.cached_entries,
            &panel.spool_tail_cache,
            state.attention.settled(),
            &Accounts::new(&panel.usage, &panel.parent_finished),
            roster_rows::remote(&state.roster),
        )
    };
    state
        .mission_control
        .set_list(McTab::Agents, list.rows, list.empty, list.note);
    crate::adapters::tui::agent_window::refresh(state);
    state.needs_redraw = true;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::subagent_view::OwnershipKind;
    use crate::domain::models::{NodeState, WaitReason};

    fn entry(name: &str, status: NodeState) -> AgentRowView {
        AgentRowView {
            isolated: false,
            agent_id: AgentId::new(),
            parent_id: AgentId::root(),
            subagent_type: name.to_owned(),
            spawned_at: 0,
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

    #[test]
    fn story21_7_an_empty_roster_says_so_and_a_row_is_keyed_by_the_agent_id() {
        let empty = list(&[], &HashMap::new(), &HashSet::new());
        assert!(empty.rows.is_empty());
        assert_eq!(empty.empty.as_deref(), Some(EMPTY));
        let mut waiting = entry("mcp-task", NodeState::Waiting);
        waiting.wait_reason = Some(WaitReason::AwaitingHumanInput);
        let tails = HashMap::from([(waiting.agent_id.clone(), "asking\n".to_owned())]);
        let built = list(std::slice::from_ref(&waiting), &tails, &HashSet::new());
        assert!(built.empty.is_none());
        assert_eq!(built.rows[0].id, waiting.agent_id.as_str());
        assert!(
            built.rows[0].text.contains("awaiting your answer  asking"),
            "{}",
            built.rows[0].text
        );
        assert!(built.rows[0].lazy_detail && built.rows[0].detail.is_empty());
        let detail = detail_of(
            &waiting,
            std::slice::from_ref(&waiting),
            "asking\n",
            &Accounts::default(),
            &HashSet::new(),
        );
        assert!(detail.contains("Recent output:\n  asking"));
        assert!(detail.starts_with("Group: NEEDS YOU\n"));
        assert_eq!(built.note, None, "one group needs no heading");
        assert_eq!(
            built.rows[0].keep,
            ["awaiting your answer", "local"],
            "the state and whose agent it is survive a narrow list"
        );
        assert!(
            built.rows[0].text.contains(" local "),
            "{}",
            built.rows[0].text
        );
    }

    #[test]
    fn story26_5_rows_follow_the_groups_and_selection_follows_the_agent_not_the_place() {
        use crate::adapters::tui::presentation::viewer::ViewerCmd;
        let mut state = TuiState::new(80, 24);
        let (mut working, mut asking, mut done) = (
            entry("worker", NodeState::Running),
            entry("asker", NodeState::Waiting),
            entry("finished", NodeState::Completed),
        );
        asking.wait_reason = Some(WaitReason::AwaitingHumanInput);
        (working.spawned_at, asking.spawned_at, done.spawned_at) = (1, 5, 2);
        state.agent_panel_state.cached_entries =
            vec![done.clone(), working.clone(), asking.clone()];
        sync(&mut state);
        state.mission_control.switch_to(McTab::Agents);
        let ids: Vec<String> = state
            .mission_control
            .rows()
            .iter()
            .map(|row| row.id.clone())
            .collect();
        assert_eq!(
            ids,
            [
                asking.agent_id.as_str(),
                working.agent_id.as_str(),
                done.agent_id.as_str()
            ]
        );
        // Select the worker, then the asker's arrival reorders nothing under the selection.
        // The first row is selected from the start; one step reaches the worker.
        state.mission_control.move_selection(ViewerCmd::LineDown);
        assert_eq!(
            state.mission_control.selected_id(),
            Some(working.agent_id.as_str())
        );
        working.current_status = NodeState::Waiting;
        working.wait_reason = Some(WaitReason::AwaitingHumanInput);
        state.agent_panel_state.cached_entries = vec![done, working.clone(), asking];
        sync(&mut state);
        assert_eq!(
            state.mission_control.selected_id(),
            Some(working.agent_id.as_str())
        );
        assert_eq!(
            state.mission_control.rows()[0].id,
            working.agent_id.as_str(),
            "the older ask is now first, and the selected identity did not move with it"
        );
    }

    #[test]
    fn story21_7_sync_follows_the_registry_cache_and_keeps_the_selected_id() {
        let mut state = TuiState::new(80, 24);
        let (a, b) = (
            entry("alpha", NodeState::Running),
            entry("beta", NodeState::Created),
        );
        state.agent_panel_state.cached_entries = vec![a.clone(), b.clone()];
        sync(&mut state);
        state.mission_control.switch_to(McTab::Agents);
        assert_eq!(state.mission_control.rows().len(), 2);
        // Select beta, then refresh with the roster reversed: still beta.
        state
            .mission_control
            .move_selection(crate::adapters::tui::presentation::viewer::ViewerCmd::LineDown);
        state
            .mission_control
            .move_selection(crate::adapters::tui::presentation::viewer::ViewerCmd::LineDown);
        assert_eq!(
            state.mission_control.selected_id(),
            Some(b.agent_id.as_str())
        );
        state.agent_panel_state.cached_entries = vec![b.clone(), a];
        sync(&mut state);
        assert_eq!(
            state.mission_control.selected_id(),
            Some(b.agent_id.as_str())
        );
        assert_eq!(
            selected(&state).map(|e| e.subagent_type.as_str()),
            Some("beta")
        );
    }

    #[test]
    fn agents_thread_the_offer_follows_the_selected_row_by_id_never_by_label() {
        use crate::adapters::tui::presentation::viewer::ViewerCmd;
        use crate::adapters::tui::state::AgentThreadOpening;

        let mut state = TuiState::new(80, 24);
        // Two delegation rows carry the same label; only the second has an offer.
        let (a, b) = (
            entry("a2a-peer", NodeState::Running),
            entry("a2a-peer", NodeState::Running),
        );
        state.agent_panel_state.cached_entries = vec![a.clone(), b.clone()];
        state.agent_threads.offers.insert(
            b.agent_id.clone(),
            SentThreadOffer {
                peer: "marcus".to_owned(),
                task: "t-b".to_owned(),
            },
        );
        sync(&mut state);
        state.mission_control.switch_to(McTab::Agents);
        // No explicit selection resolves to the first row (`a`), which has no offer.
        assert!(thread_offer(&state).is_none(), "the first row has no offer");
        state.mission_control.move_selection(ViewerCmd::Top);
        assert_eq!(
            state.mission_control.selected_id(),
            Some(a.agent_id.as_str())
        );
        assert!(thread_offer(&state).is_none(), "the label decides nothing");
        state.mission_control.move_selection(ViewerCmd::LineDown);
        assert_eq!(
            thread_offer(&state).map(|offer| offer.task.as_str()),
            Some("t-b")
        );
        assert!(!thread_pending(&state));
        state.agent_threads.opening = Some(AgentThreadOpening {
            agent: a.agent_id.clone(),
            generation: 1,
        });
        assert!(
            !thread_pending(&state),
            "another row's lookup is not this row's"
        );
        state.agent_threads.opening = Some(AgentThreadOpening {
            agent: b.agent_id.clone(),
            generation: 2,
        });
        assert!(thread_pending(&state));
        // The row leaves the roster: the placeholder offers nothing though the map still holds it.
        state.agent_panel_state.cached_entries = vec![a];
        sync(&mut state);
        assert!(thread_offer(&state).is_none());
        assert!(!thread_pending(&state));
    }

    #[test]
    fn story26_5_a_standalone_row_shows_the_childs_own_spend_its_unmeasured_charge_and_its_parent_finished()
     {
        use crate::domain::models::subagent_view::{
            CostReading, EffectiveLimits, InconclusiveCharge, MeasuredUsage,
        };
        let priced = entry("priced", NodeState::Running);
        let charged = entry("charged", NodeState::Running);
        let bare = entry("bare", NodeState::Running);
        let failed = entry("failed", NodeState::Failed);
        let usage = HashMap::from([
            (
                priced.agent_id.clone(),
                ChildUsage {
                    measured: MeasuredUsage {
                        operations: 2,
                        tokens: 900,
                        cost: CostReading::Known { micros: 420_000 },
                    },
                    limits: EffectiveLimits {
                        tokens: None,
                        cost_micros: Some(2_000_000),
                    },
                    ..ChildUsage::default()
                },
            ),
            (
                charged.agent_id.clone(),
                ChildUsage {
                    inconclusive: InconclusiveCharge {
                        operations: 1,
                        tokens: 0,
                        cost_micros: 150_000,
                    },
                    ..ChildUsage::default()
                },
            ),
        ]);
        let finished = HashSet::from([failed.agent_id.clone()]);
        let entries = [
            priced.clone(),
            charged.clone(),
            bare.clone(),
            failed.clone(),
        ];
        let built = list_with(
            &entries,
            &HashMap::new(),
            &HashSet::new(),
            &Accounts::new(&usage, &finished),
            Vec::new(),
        );
        let text = |id: &AgentId| {
            built
                .rows
                .iter()
                .find(|row| row.id == id.as_str())
                .map(|row| row.text.clone())
                .expect("the row")
        };
        assert!(text(&priced.agent_id).contains("$0.42 of $2.00"));
        assert!(
            text(&charged.agent_id).contains("charged $0.15, not measured"),
            "{}",
            text(&charged.agent_id)
        );
        assert!(text(&failed.agent_id).contains("failed (its parent finished)"));
        let accounts = Accounts::new(&usage, &finished);
        let detail = |id: &AgentId| {
            let one = entries
                .iter()
                .find(|entry| entry.agent_id == *id)
                .expect("the entry");
            detail_of(one, &entries, "", &accounts, &HashSet::new())
        };
        assert!(
            detail(&bare.agent_id).contains("Spend: not reported"),
            "a child with no accounting says so, never a guessed amount"
        );
        assert!(detail(&priced.agent_id).contains("Spend: $0.42 of $2.00"));
    }

    #[test]
    fn story26_5_a_refresh_of_hundreds_of_agents_builds_the_detail_of_the_selected_one_only() {
        let mut state = TuiState::new(130, 30);
        state.agent_panel_state.cached_entries = (0..300)
            .map(|n| entry(&format!("worker-{n}"), NodeState::Running))
            .collect();
        let chosen = state.agent_panel_state.cached_entries[7].agent_id.clone();
        DETAIL_BUILDS.with(|builds| builds.set(0));
        sync(&mut state);
        assert_eq!(
            DETAIL_BUILDS.with(std::cell::Cell::get),
            0,
            "a refresh builds no detail"
        );
        let row = state
            .mission_control
            .list_for(McTab::Agents)
            .and_then(|list| list.rows().iter().find(|row| row.id == chosen.as_str()))
            .expect("the row");
        assert!(row.detail.is_empty(), "no row holds a detail");
        let detail = detail_for(&state, chosen.as_str()).expect("the selected agent");
        assert!(detail.contains("worker-7"), "{detail}");
        assert_eq!(DETAIL_BUILDS.with(std::cell::Cell::get), 1);
    }
}
