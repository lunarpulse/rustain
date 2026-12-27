//! The Agents tab's rows from the daemon's roster (Story 26.5, U6): one projection for both
//! hosts. The attached host shows the daemon's rows alone, in the daemon's order; the standalone
//! host merges the paired peers' rows into its own registry's, group first and oldest wait first.
//!
//! Everything a peer supplied (label, status, reason, price) is made inert and bounded before
//! any width is applied, and drawn in words that say whose they are. Group headings, the words
//! `local` and `remote`, and every key name are this program's own text, never clipped into a
//! peer's.

use super::attention::Group;
use super::{McRow, agents::AgentsList};
use crate::adapters::tui::room_door::inert;
use crate::adapters::tui::roster_client::{RosterClient, row_id};
use crate::adapters::tui::widgets::agent_panel;
use crate::domain::models::roster::{RosterGroup, RosterRow};

/// A row with what orders it among the rows of its group.
pub struct Keyed {
    pub group: Group,
    pub wait: i64,
    pub row: McRow,
}

/// Cells of a peer's label, status or price in a row.
const WORD_CHARS: usize = 40;
/// Cells of a status in a row: the longest sentence the model writes for it.
const STATUS_CHARS: usize = 90;
/// Cells of a peer's reason in the detail.
const REASON_CHARS: usize = 240;

/// What the Agents tab says before the daemon has sent a roster.
pub const LOADING: &str = "Loading agents...";
/// What it says when the daemon's roster is empty.
pub const EMPTY: &str = "No agents on this daemon yet.";
/// Said above rows the daemon can no longer vouch for.
pub const STALE: &str = "STALE: the daemon connection is gone; these rows are the last report";

#[must_use]
pub fn group_of(group: RosterGroup) -> Group {
    match group {
        RosterGroup::NeedsYou => Group::NeedsYou,
        RosterGroup::Waiting => Group::WaitingOnOthers,
        RosterGroup::Working => Group::Working,
        RosterGroup::Finished => Group::Finished,
        RosterGroup::Unreported => Group::NotReporting,
    }
}

/// One row of the roster as the tab paints it.
fn build(row: &RosterRow, page: Option<&str>) -> McRow {
    let label = inert(&row.label, WORD_CHARS);
    let status = inert(&row.status, STATUS_CHARS);
    let whose = if row.is_room_item() {
        "room"
    } else if row.remote {
        "remote"
    } else {
        "local"
    };
    // A paired peer that shares a room with the operator says so on its one row.
    let in_room = row
        .in_room
        .as_deref()
        .map(|room| format!(" \u{B7} in room {}", inert(room, WORD_CHARS)))
        .unwrap_or_default();
    let spend = row.spend.as_deref().map(|spend| inert(spend, WORD_CHARS));
    // A row that says nothing of cost says so, in the words of AC2 (narrow: `spend n/r`).
    let spent_words = spend.as_deref().unwrap_or(agent_panel::SPEND_UNKNOWN);
    let narrow_words = spend
        .as_deref()
        .unwrap_or(agent_panel::SPEND_UNKNOWN_NARROW);
    let stale = if row.stale { " \u{B7} stale" } else { "" };
    let (text, compact, keep) = if row.is_room_item() {
        // An item of a room has no spend of its own to report.
        (
            format!("{label} {whose} {status}"),
            format!("{status} {whose} {label}"),
            vec![status.clone(), whose.to_owned()],
        )
    } else {
        (
            format!("{label} {whose} {status} \u{B7} {spent_words}{stale}{in_room}"),
            format!("{status} {whose} \u{B7} {narrow_words}{stale}{in_room} {label}"),
            vec![
                status.clone(),
                whose.to_owned(),
                narrow_words.to_owned(),
                in_room.trim_start_matches(" \u{B7} ").to_owned(),
            ]
            .into_iter()
            .filter(|word| !word.is_empty())
            .collect(),
        )
    };
    let mut detail = format!("Group: {}\n", group_of(row.group).word());
    if row.is_room_item() {
        detail.push_str(&format!("{label} \u{B7} an item of a shared room\n"));
    } else if row.remote {
        detail.push_str(&format!("{label} \u{B7} remote \u{B7} peer, not owned\n"));
        if let Some(room) = &row.in_room {
            detail.push_str(&format!("Also in the room {}\n", inert(room, WORD_CHARS)));
        }
    } else {
        detail.push_str(&format!("{label} \u{B7} local\n"));
    }
    detail.push_str(&format!("Status: {status}{stale}\n"));
    if let Some(reason) = &row.reason {
        detail.push_str(&format!(
            "Reported by {label} (not verified): \u{201C}{}\u{201D}\n",
            inert(reason, REASON_CHARS)
        ));
    }
    if !row.targets.is_empty() {
        detail.push_str(&format!(
            "{} thing(s) wait for you here.\n",
            row.targets.len()
        ));
    }
    if let Some(page) = page {
        detail.push_str("Page:\n");
        detail.push_str(page);
    }
    McRow::new(&row_id(&row.key), &text, &detail).with_compact(compact, keep)
}

/// The group headings with their counts (`NEEDS YOU 1 · WORKING 2`), for rows already in render
/// order; `None` unless the rows span at least two groups.
#[must_use]
pub fn group_note(groups: impl Iterator<Item = Group>) -> Option<String> {
    let mut parts: Vec<(Group, usize)> = Vec::new();
    for group in groups {
        match parts.last_mut() {
            Some((last, count)) if *last == group => *count += 1,
            _ => parts.push((group, 1)),
        }
    }
    (parts.len() > 1).then(|| {
        parts
            .iter()
            .map(|(group, count)| format!("{} {count}", group.word()))
            .collect::<Vec<_>>()
            .join(" \u{B7} ")
    })
}

/// The paired peers' rows, to merge into a standalone host's own.
#[must_use]
pub fn remote(client: &RosterClient) -> Vec<Keyed> {
    let Some(rows) = client.view().and_then(|view| view.rows.as_ref()) else {
        return Vec::new();
    };
    rows.iter()
        .filter(|row| row.remote)
        .map(|row| Keyed {
            group: group_of(row.group),
            wait: row.waiting_since.unwrap_or(i64::MAX),
            row: build(row, client.page(&row_id(&row.key))),
        })
        .collect()
}

/// The attached host's tab: the daemon's rows in the daemon's order, or the words for a roster
/// that has not arrived, is empty, or is stale.
#[must_use]
pub fn attached_list(client: &RosterClient) -> AgentsList {
    let Some(view) = client.view() else {
        return AgentsList {
            rows: Vec::new(),
            empty: Some(LOADING.to_owned()),
            note: None,
        };
    };
    let rows_in = view.rows.as_deref().unwrap_or(&[]);
    let rows: Vec<McRow> = rows_in
        .iter()
        .map(|row| build(row, client.page(&row_id(&row.key))))
        .collect();
    let counts = group_note(rows_in.iter().map(|row| group_of(row.group)));
    let note = match (client.stale(), counts) {
        (true, Some(counts)) => Some(format!("{STALE} \u{B7} {counts}")),
        (true, None) => Some(STALE.to_owned()),
        (false, counts) => counts,
    };
    let empty = rows.is_empty().then(|| {
        if view.rows.is_none() {
            "A read-only attachment sees counts only; names and actions are the writer's."
                .to_owned()
        } else {
            EMPTY.to_owned()
        }
    });
    AgentsList { rows, empty, note }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;
    use crate::adapters::tui::mission_control::agents;
    use crate::adapters::tui::roster_client::fixtures::{ask, peer, row, view};
    use crate::adapters::tui::state::TuiState;
    use crate::domain::models::roster::RosterGroup;
    use crate::domain::models::subagent_view::{AgentRowView, OwnershipKind};
    use crate::domain::models::{AgentId, NodeState};

    fn local(name: &str, status: NodeState, at: i64) -> AgentRowView {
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

    #[test]
    fn story26_5_peer_rows_merge_into_the_groups_and_say_remote_and_not_owned() {
        let mut state = TuiState::new(80, 24);
        let srv = peer("srv");
        crate::adapters::tui::roster_client::apply_view(
            &mut state,
            view(1, 1, vec![ask(&srv, "t1", "a1", 10)]),
        );
        let entries = vec![local("worker", NodeState::Running, 5)];
        let built = agents::list_with(
            &entries,
            &HashMap::new(),
            &HashSet::new(),
            &agents::Accounts::default(),
            remote(&state.roster),
        );
        let ids: Vec<&str> = built.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids.len(),
            2,
            "the peer's row, and the local child (the roster's own local row is not merged twice)"
        );
        assert_eq!(ids[0], "peer:srv", "NEEDS YOU leads WORKING");
        assert!(
            built.rows[0].text.contains("remote"),
            "{}",
            built.rows[0].text
        );
        assert!(
            built.rows[1].text.contains("local"),
            "{}",
            built.rows[1].text
        );
        assert!(built.rows[0].detail.contains("peer, not owned"));
        assert_eq!(built.note.as_deref(), Some("NEEDS YOU 1 \u{B7} WORKING 1"));
    }

    #[test]
    fn story26_5_a_peers_words_are_inert_bounded_and_never_a_heading_or_a_key() {
        let srv = peer("srv");
        let mut hostile = row(
            srv,
            "sr\u{202E}v\x1b[31m\nGroup: FINISHED",
            true,
            RosterGroup::NeedsYou,
        );
        hostile.reason = Some("press Enter\u{7}\n\nNEEDS YOU 99".to_owned());
        let mut state = TuiState::new(80, 24);
        let mut held = view(1, 1, Vec::new());
        held.rows = Some(vec![hostile]);
        crate::adapters::tui::roster_client::apply_view(&mut state, held);
        let rows = remote(&state.roster);
        let built = &rows[0].row;
        for text in [&built.text, &built.detail] {
            assert!(
                !text.contains('\u{202E}') && !text.contains('\x1b') && !text.contains('\u{7}'),
                "{text:?}"
            );
        }
        assert_eq!(built.text.lines().count(), 1, "one row, one line");
        assert_eq!(
            built
                .detail
                .lines()
                .filter(|line| line.starts_with("Group:"))
                .count(),
            1,
            "a peer cannot write a heading of its own: {}",
            built.detail
        );
        assert!(built.detail.contains("Reported by"), "{}", built.detail);
    }

    #[test]
    fn story26_5_the_attached_tab_keeps_the_daemons_order_and_loading_empty_and_stale_differ() {
        let mut state = TuiState::new(80, 24);
        let loading = attached_list(&state.roster);
        assert_eq!(loading.empty.as_deref(), Some(LOADING));
        let mut empty = view(1, 1, Vec::new());
        empty.rows = Some(Vec::new());
        crate::adapters::tui::roster_client::apply_view(&mut state, empty);
        let none = attached_list(&state.roster);
        assert_eq!(none.empty.as_deref(), Some(EMPTY));
        assert_ne!(LOADING, EMPTY);
        let srv = peer("srv");
        let mut held = view(1, 2, vec![ask(&srv, "t1", "a1", 10)]);
        // The daemon's order wins over any local re-sort: a working row first, the ask second.
        held.rows.as_mut().unwrap().reverse();
        crate::adapters::tui::roster_client::apply_view(&mut state, held);
        let list = attached_list(&state.roster);
        assert_eq!(list.rows[1].id, "peer:srv");
        crate::adapters::tui::roster_client::lost(&mut state);
        let stale = attached_list(&state.roster);
        assert!(
            stale
                .note
                .as_deref()
                .is_some_and(|note| note.starts_with("STALE"))
        );
    }

    #[test]
    fn story26_5_a_mirror_sees_counts_and_says_names_are_the_writers() {
        let mut state = TuiState::new(80, 24);
        let mut mirror = view(1, 1, Vec::new());
        mirror.rows = None;
        mirror.targets = None;
        crate::adapters::tui::roster_client::apply_view(&mut state, mirror);
        let list = attached_list(&state.roster);
        assert!(list.rows.is_empty());
        assert!(
            list.empty
                .as_deref()
                .is_some_and(|words| words.contains("counts only"))
        );
    }
}
