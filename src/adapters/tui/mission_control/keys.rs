//! The one key executor of the top Mission Control frame (both hosts). A key resolves in
//! `Context::MissionControl` (its own rows, then the RU-25 rows of `InspectorBody`); a key the
//! registry has no row for, and a row that cannot act now, is consumed: never the composer,
//! never the Stage, never a card beneath. The filter field of Messages is a text context of its
//! own (`Context::InspectorSearch`, routed before this executor).

use super::{McPane, McTab};
use crate::adapters::tui::app::InputAction;
use crate::adapters::tui::keymap::table_mission::MissionCmd;
use crate::adapters::tui::keymap::table_overlay::OverlayCmd;
use crate::adapters::tui::keymap::{self, CommandId, Context, Host, Key, Resolved};
use crate::adapters::tui::presentation::reducer;
use crate::adapters::tui::presentation::viewer::{self, ViewerCmd};
use crate::adapters::tui::state::TuiState;

pub(crate) fn on_key(state: &mut TuiState, key: Key, host: Host) -> InputAction {
    if !super::is_top(state) {
        return InputAction::Consumed;
    }
    // A reorder in progress has a context of its own: only its rows act.
    let context = if super::reordering(state) {
        Context::MissionReorder
    } else {
        Context::MissionControl
    };
    let Resolved::Hit(row) = keymap::resolve(context, host, &[key]) else {
        return InputAction::Consumed;
    };
    state.needs_redraw = true;
    match row.command {
        CommandId::Mission(MissionCmd::ReorderDown) => {
            return InputAction::TaskReorderMove(crate::adapters::tui::state::Direction::Down);
        }
        CommandId::Mission(MissionCmd::ReorderUp) => {
            return InputAction::TaskReorderMove(crate::adapters::tui::state::Direction::Up);
        }
        CommandId::Mission(MissionCmd::ReorderCommit) => return InputAction::TaskReorderCommit,
        CommandId::Mission(MissionCmd::ReorderCancel) => return InputAction::TaskReorderCancel,
        CommandId::Mission(MissionCmd::Back) => back(state),
        CommandId::Mission(MissionCmd::PrevTab) => return step_tab(state, false, host),
        CommandId::Mission(MissionCmd::NextTab) => return step_tab(state, true, host),
        CommandId::Mission(MissionCmd::Focus) => toggle_pane(state),
        // The filter, the export and the row actions act only where the rail painted their
        // hints whole.
        CommandId::Overlay(OverlayCmd::InspectorSearch) => {
            let mission = &mut state.mission_control;
            if mission.fit().search
                && let Some(search) = mission.search_mut()
            {
                search.open();
            }
        }
        CommandId::Mission(MissionCmd::Export) => {
            let mission = &state.mission_control;
            if mission.tab == McTab::Messages
                && mission.fit().export
                && mission
                    .messages
                    .as_ref()
                    .is_some_and(|page| page.report.is_some())
            {
                return InputAction::ExportTransparency;
            }
        }
        CommandId::Mission(MissionCmd::Open) => {
            let mission = &state.mission_control;
            if mission.fit().open
                && let Some(id) = mission.selected_id()
            {
                match mission.tab {
                    McTab::Artifacts => return InputAction::OpenArtifactWindow(id.to_owned()),
                    McTab::Agents => {
                        // A row of the daemon's roster (every row attached, a paired peer's
                        // row standalone) opens through its exact target; a local child's
                        // row opens its window.
                        if host == Host::Attached
                            || crate::adapters::tui::roster_client::is_remote_id(id)
                        {
                            let id = id.to_owned();
                            crate::adapters::tui::roster_client::open_row(state, &id);
                            return InputAction::Consumed;
                        }
                        return super::agents::open_action(id);
                    }
                    McTab::Tasks => {
                        if let Some(task) = super::tasks::selected_ref(state) {
                            return InputAction::OpenTaskWindow(task);
                        }
                    }
                    _ => {}
                }
            }
        }
        CommandId::Mission(MissionCmd::NextAsk) => {
            if state.mission_control.tab == McTab::Agents {
                crate::adapters::tui::roster_client::next_ask(state);
            }
        }
        // The peer thread of a delegation row, only where the rail painted the hint whole (so
        // only where the A2A owner verified an offer) and no lookup is already pending for it.
        CommandId::Mission(MissionCmd::Thread) => {
            if state.mission_control.tab == McTab::Agents
                && state.mission_control.fit().thread
                && !super::agents::thread_pending(state)
                && super::agents::thread_offer(state).is_some()
                && let Some(entry) = super::agents::selected(state)
            {
                return InputAction::OpenAgentThread(entry.agent_id.clone());
            }
        }
        CommandId::Mission(MissionCmd::Pause) => {
            let mission = &state.mission_control;
            if mission.fit().pause
                && let Some(id) = mission.selected_id()
            {
                match mission.tab {
                    McTab::Agents => {
                        return InputAction::AgentPauseResume(super::agents::agent_id(id));
                    }
                    McTab::Tasks => {
                        if let Some(task) = super::tasks::selected_ref(state) {
                            return InputAction::TaskPause(task);
                        }
                    }
                    _ => {}
                }
            }
        }
        CommandId::Mission(MissionCmd::Kill) => {
            let mission = &state.mission_control;
            if mission.fit().kill
                && let Some(id) = mission.selected_id()
            {
                match mission.tab {
                    McTab::Agents => return InputAction::AgentKill(super::agents::agent_id(id)),
                    McTab::Tasks => {
                        if let Some(task) = super::tasks::selected_ref(state) {
                            return InputAction::TaskCancelPlan(task);
                        }
                    }
                    _ => {}
                }
            }
        }
        CommandId::Mission(MissionCmd::Skip) => {
            if state.mission_control.tab == McTab::Tasks
                && state.mission_control.fit().skip
                && let Some(task) = super::tasks::selected_ref(state)
            {
                return InputAction::TaskSkip(task);
            }
        }
        CommandId::Mission(MissionCmd::CopyRow) => {
            if state.mission_control.tab.is_list() && state.mission_control.fit().copy {
                copy_row(state);
            }
        }
        CommandId::Viewer(command) if !command.horizontal() => scroll(state, command),
        _ => {}
    }
    InputAction::Consumed
}

/// `c` on a list tab: the selected row's text, or its detail text while the detail pane has
/// focus on a wide frame. All or nothing: the byte length is judged before any string is built.
fn copy_row(state: &mut TuiState) {
    let mission = &state.mission_control;
    let detail = mission.pane == McPane::Detail && mission.fit().wide;
    let built = mission
        .selected_row()
        .filter(|row| detail && row.lazy_detail)
        .and_then(|row| super::agents::detail_for(state, &row.id));
    let text = mission.selected_row().map(|row| match &built {
        Some(built) => built.as_str(),
        None if detail => row.detail.as_str(),
        None => row.text.as_str(),
    });
    let outcome = text.map(|text| {
        (text.len() <= crate::adapters::tui::tool_inspector::source::COPY_MAX_BYTES)
            .then(|| text.to_owned())
    });
    crate::adapters::tui::artifact_window::deliver_copy(state, "row text", outcome);
}

/// `Esc` / `Ctrl+C`: a kept filter clears first, then the frame backs.
fn back(state: &mut TuiState) {
    if state.mission_control.filter_kept() {
        super::clear_search(state);
    } else {
        reducer::back(state);
    }
}

/// A wheel step scrolls the body like the line keys (state-only, never a close).
pub(crate) fn on_wheel(
    state: &mut TuiState,
    delta: crate::domain::models::view_state::ScrollDelta,
) {
    use crate::domain::models::view_state::ScrollDelta::{WheelDown, WheelUp};
    let (up, lines) = match delta {
        WheelUp(lines) => (true, lines),
        WheelDown(lines) => (false, lines),
        _ => return,
    };
    for _ in 0..lines {
        scroll(
            state,
            if up {
                ViewerCmd::LineUp
            } else {
                ViewerCmd::LineDown
            },
        );
    }
    state.needs_redraw = true;
}

/// `Left`/`Right`: the previous or next delivered tab, wrapping; inert with one tab. The new
/// tab's source is read by the host (`InputAction::OpenMissionControl`).
fn step_tab(state: &mut TuiState, forward: bool, host: Host) -> InputAction {
    let delivered = state.mission_control.delivered(host);
    let tabs = delivered.as_slice();
    if tabs.len() < 2 {
        return InputAction::Consumed;
    }
    let at = tabs
        .iter()
        .position(|tab| *tab == state.mission_control.tab)
        .unwrap_or(0);
    let next = if forward {
        (at + 1) % tabs.len()
    } else {
        (at + tabs.len() - 1) % tabs.len()
    };
    reducer::set_mission_tab(state, tabs[next]);
    if host == Host::Attached {
        // The attached hub has no host effect (its Agents tab is the daemon's roster, already
        // held); the A2A log is read where the leader reads it, and this says so.
        if tabs[next] == McTab::Messages && state.mission_control.messages.is_none() {
            state.mission_control.messages_failed = Some(format!(
                "The A2A log is read with {}.",
                keymap::render::leader_follow_up_long(
                    crate::adapters::tui::keymap::table::LeaderCmd::A2aLog
                )
            ));
        }
        return InputAction::Consumed;
    }
    InputAction::OpenMissionControl(tabs[next])
}

/// `Tab`: master ⇄ detail, only where the painted frame showed both.
fn toggle_pane(state: &mut TuiState) {
    let mission = &mut state.mission_control;
    if !mission.tab.is_list() || !mission.fit().wide {
        return;
    }
    mission.pane = match mission.pane {
        McPane::Master => McPane::Detail,
        McPane::Detail => McPane::Master,
    };
}

/// The RU-25 rows by value: a body tab scrolls, a list tab moves its selection (master) or
/// scrolls its detail preview.
fn scroll(state: &mut TuiState, command: ViewerCmd) {
    match state.mission_control.tab {
        McTab::Room => room_scroll(state, command),
        McTab::Messages => {
            if let Some(page) = state.mission_control.messages.as_mut() {
                let (rows, viewport) = page.fit();
                // A pending jump-to-end (`follow`, set by `G`) is resolved against the live
                // fit, so relative moves start from the real bottom.
                if page.viewer.follow {
                    page.viewer.top = usize::MAX;
                }
                viewer::apply(&mut page.viewer, command, rows, viewport);
            }
        }
        McTab::Agents | McTab::Tasks | McTab::Artifacts | McTab::Probe => {
            let mission = &mut state.mission_control;
            match (mission.pane, mission.fit().wide) {
                (McPane::Detail, true) => {
                    let fit = mission.fit();
                    viewer::apply(
                        &mut mission.detail,
                        command,
                        fit.detail_rows,
                        fit.detail_viewport,
                    );
                }
                _ => {
                    mission.move_selection(command);
                    // A pending thread lookup belongs to the row it was pressed on: moving off
                    // it voids it for good (coming back does not revive it).
                    state.agent_threads.opening = None;
                }
            }
        }
    }
}

/// The Room body scrolls by node rows; the cursor follows the first painted row so the next
/// paint keeps the position and a refold rebases it by identity.
fn room_scroll(state: &mut TuiState, command: ViewerCmd) {
    let room = &mut state.room_panel;
    let mut position = viewer::Viewer {
        top: room.scroll_offset,
        ..Default::default()
    };
    viewer::apply(
        &mut position,
        command,
        room.visible_len(),
        room.viewport_rows,
    );
    room.scroll_offset = position.top;
    let mut cursor = position.top;
    room.synchronize_selection(&mut cursor);
    state.mission_control.room_cursor = cursor;
}

/// The raw press-only rule of the frame (RU-29): conversion discards kind and modifiers, so the
/// host's raw pre-filter asks this first. Only a plain Press acts: a Release, a Repeat and an
/// Alt variant never do, and a Ctrl letter acts only where the registry binds it (`Ctrl+X`,
/// `Ctrl+P`, `Ctrl+Q`, `Ctrl+C`, `Ctrl+D`, `Ctrl+U`); shifted printables (`G`) resolve normally.
/// The open filter field is a text context with readline chords of its own: the guard stands
/// aside there (like every text field of the thread window).
pub(crate) fn ignores_raw_key(state: &TuiState, key: &crossterm::event::KeyEvent) -> bool {
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    if !super::is_top(state) {
        return false;
    }
    if super::search_editing(state) {
        return false;
    }
    if key.kind != KeyEventKind::Press {
        return true;
    }
    match key.code {
        KeyCode::Char(c) => {
            let plain = key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
            !plain && !(key.modifiers == KeyModifiers::CONTROL && "xpqcdu".contains(c))
        }
        _ => !key.modifiers.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::tui::mission_control::{Fit, agents};
    use crate::adapters::tui::state::AgentThreadOpening;
    use crate::domain::models::subagent_view::{AgentRowView, OwnershipKind};
    use crate::domain::models::{AgentId, NodeState, SentThreadOffer};

    fn delegation_row() -> AgentRowView {
        AgentRowView {
            isolated: false,
            agent_id: AgentId::new(),
            parent_id: AgentId::root(),
            subagent_type: "a2a-peer".to_owned(),
            spawned_at: 0,
            depth: 1,
            current_status: NodeState::Running,
            ownership: OwnershipKind::Peer,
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

    /// What a paint that fitted `t Open thread` whole records.
    fn painted_thread(state: &TuiState) {
        let fit = Fit {
            thread: true,
            ..Fit::default()
        };
        state.mission_control.set_fit(fit);
    }

    /// Mission Control on Agents with two offered delegation rows, the first selected and its
    /// hint painted.
    fn agents_frame() -> (TuiState, AgentId, AgentId) {
        let mut state = TuiState::new(80, 24);
        let (a, b) = (delegation_row(), delegation_row());
        let (first, second) = (a.agent_id.clone(), b.agent_id.clone());
        for id in [&first, &second] {
            let offer = SentThreadOffer {
                peer: "marcus".to_owned(),
                task: id.as_str().to_owned(),
            };
            state.agent_threads.offers.insert(id.clone(), offer);
        }
        state.agent_panel_state.cached_entries = vec![a, b];
        agents::sync(&mut state);
        reducer::open_mission_control(&mut state, McTab::Agents);
        state.mission_control.move_selection(ViewerCmd::Top);
        painted_thread(&state);
        (state, first, second)
    }

    #[test]
    fn agents_thread_t_needs_the_painted_hint_the_selected_offer_and_no_pending_lookup() {
        let (mut state, a, b) = agents_frame();
        assert_eq!(
            on_key(&mut state, Key::Char('t'), Host::Local),
            InputAction::OpenAgentThread(a.clone())
        );
        // The key opens nothing by itself: the host owns the lookup and its generation.
        assert_eq!(state.agent_threads.opening, None);
        assert_eq!(
            on_key(&mut state, Key::Char('t'), Host::Attached),
            InputAction::Consumed
        );
        // A lookup pending for the selected row holds the key.
        state.agent_threads.opening = Some(AgentThreadOpening {
            agent: a.clone(),
            generation: 1,
        });
        assert_eq!(
            on_key(&mut state, Key::Char('t'), Host::Local),
            InputAction::Consumed
        );
        // Another row's lookup does not.
        state.agent_threads.opening = Some(AgentThreadOpening {
            agent: b,
            generation: 2,
        });
        assert_eq!(
            on_key(&mut state, Key::Char('t'), Host::Local),
            InputAction::OpenAgentThread(a.clone())
        );
        state.agent_threads.opening = None;
        // The hint was not painted.
        state.mission_control.set_fit(Fit::default());
        assert_eq!(
            on_key(&mut state, Key::Char('t'), Host::Local),
            InputAction::Consumed
        );
        // Painted, but the roster refresh withdrew the offer since.
        painted_thread(&state);
        assert!(state.agent_threads.offers.remove(&a).is_some());
        assert_eq!(
            on_key(&mut state, Key::Char('t'), Host::Local),
            InputAction::Consumed
        );
        // Another tab never opens a thread, whatever the fit says.
        let (mut tasks, _, _) = agents_frame();
        reducer::set_mission_tab(&mut tasks, McTab::Tasks);
        painted_thread(&tasks);
        assert_eq!(
            on_key(&mut tasks, Key::Char('t'), Host::Local),
            InputAction::Consumed
        );
    }

    #[test]
    fn agents_thread_moving_the_selection_voids_a_pending_lookup_for_good() {
        let (mut state, a, b) = agents_frame();
        state.agent_threads.opening = Some(AgentThreadOpening {
            agent: a.clone(),
            generation: 1,
        });
        assert!(agents::thread_pending(&state));
        assert_eq!(
            on_key(&mut state, Key::Char('j'), Host::Local),
            InputAction::Consumed
        );
        assert_eq!(state.mission_control.selected_id(), Some(b.as_str()));
        assert_eq!(state.agent_threads.opening, None);
        // Coming back does not revive it.
        assert_eq!(
            on_key(&mut state, Key::Char('k'), Host::Local),
            InputAction::Consumed
        );
        assert_eq!(state.mission_control.selected_id(), Some(a.as_str()));
        assert!(!agents::thread_pending(&state));
    }
    /// Story 26.5: over an attachment `Enter` asks the daemon to open the selected row's exact
    /// ask with the generation the operator saw (never the child of the same name), and only
    /// where the rail painted the hint.
    #[test]
    fn story26_5_attached_enter_asks_for_the_exact_target_and_the_keys_stay_state_only() {
        use crate::adapters::daemon::protocol::{ClientFrame, RosterRequest};
        use crate::adapters::tui::roster_client::{self, fixtures};
        use crate::domain::models::roster::TargetRef;
        let mut state = TuiState::new(80, 24);
        state.roster.set_attached();
        let srv = fixtures::peer("srv");
        roster_client::apply_view(
            &mut state,
            fixtures::view(1, 1, vec![fixtures::ask(&srv, "t1", "a1", 10)]),
        );
        reducer::open_mission_control(&mut state, McTab::Agents);
        state.mission_control.move_selection(ViewerCmd::Top);
        state.mission_control.set_fit(Fit {
            open: true,
            ..Fit::default()
        });
        assert_eq!(state.mission_control.selected_id(), Some("peer:srv"));
        assert_eq!(
            on_key(&mut state, Key::Enter, Host::Attached),
            InputAction::Consumed,
            "the attached hub has no host effect"
        );
        assert!(matches!(
            state.roster.take_outbox().as_slice(),
            [ClientFrame::Roster {
                action: RosterRequest::Open {
                    target: TargetRef::Thread { ask, .. },
                    generation: Some(7),
                },
                ..
            }] if ask == "a1"
        ));
        // Without the painted hint the key is dead.
        state.mission_control.set_fit(Fit::default());
        on_key(&mut state, Key::Enter, Host::Attached);
        assert!(state.roster.take_outbox().is_empty());
    }
}
