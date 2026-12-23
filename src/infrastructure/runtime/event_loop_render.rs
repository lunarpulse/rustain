//! Full-frame TUI painter, split out of `event_loop.rs` to keep that file under its line budget.

use anyhow::Result;

use super::event_loop::{paint_wave_base, resolve_resize_anchor};
use super::{launchpad_facts, notice_actions};
use crate::adapters::tui::layout;
use crate::adapters::tui::notifications;
use crate::adapters::tui::presentation;
use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::widgets::{chat_pane, input_box, monitor, status_bar, toast_layer};
use crate::domain::models::{Conversation, FocusState, StreamingState};
use crate::domain::ports::SecurityPort;
use crate::domain::services::session_index::SessionIndex;

/// Render the full TUI frame.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn render(
    terminal: &mut ratatui::Terminal<impl ratatui::backend::Backend<Error: Send + Sync + 'static>>,
    state: &mut TuiState,
    conversation: &Conversation,
    streaming: &StreamingState,
    config_model: &str,
    provider_id: &str,
    security: &dyn SecurityPort,
    tab_count: usize,
    active_tab_index: usize,
    tab_manager: Option<&mut crate::domain::models::tab::TabManager>,
    session_index: &SessionIndex,
    context_window: u32,
) -> Result<()> {
    // Mission Control's Tasks tab and an open task window follow the active conversation.
    if crate::adapters::tui::mission_control::tasks_surface_open(state) {
        crate::adapters::tui::mission_control::tasks::sync(state, conversation);
    }
    // The History window reads the in-memory session index (never storage): re-read it only
    // when the index changed.
    crate::adapters::tui::history_window::sync(
        state,
        session_index,
        crate::domain::models::session_meta::now_unix(),
    );
    let tab_manager_for_bar = tab_manager.as_deref();
    let preview_clock = tab_manager_for_bar
        .is_none()
        .then(crate::domain::clock::SystemClock::default);
    let inspector_clock: &dyn crate::domain::clock::Clock = tab_manager_for_bar
        .map(|tabs| &*tabs.active_tab().clock)
        .unwrap_or_else(|| preview_clock.as_ref().expect("preview clock"));
    crate::adapters::tui::tool_inspector::refresh(
        state,
        conversation,
        tab_manager_for_bar.map(|tabs| &tabs.active_tab().reducer),
        inspector_clock,
        tab_count,
    );
    crate::adapters::tui::block_viewer::refresh(
        state,
        conversation,
        tab_manager_for_bar.map(|tabs| &tabs.active_tab().reducer),
        tab_count,
    );
    launchpad_facts::refresh(
        state,
        conversation,
        config_model,
        provider_id,
        session_index,
        inspector_clock,
    );
    notifications::begin_draw(state);
    let log_facts = notice_actions::log_facts(
        conversation,
        streaming,
        tab_manager_for_bar,
        state.context_warn_level != crate::adapters::tui::state::ContextWarnLevel::None,
    );
    // Items of a conversation that no longer exists can never be decided.
    crate::adapters::tui::decision_queue::prune_closed(state, &log_facts);
    let scroll_offset = state.scroll_snapshot;
    let auto_scroll = state.auto_snapshot;
    let mut content_height = 0usize;
    let mut block_bounds: Vec<usize> = Vec::new();
    let mut msg_bounds: Vec<usize> = Vec::new();
    let mut user_msg_bounds: Vec<usize> = Vec::new();
    let mut focused_item_id: Option<String> = None;
    let mut vp_height: u16 = state.viewport_height;
    state.restore_unflushed_log_visits();
    state.local_read_only = tab_manager_for_bar.is_some_and(|tm| tm.active_tab().read_only);

    let permission_mode = security.current_mode();
    let leader_tail = crate::adapters::tui::app::status_tail(state);

    // Split immutable feedback and mutable per-tab height-cache borrows inside the closure.

    let mut decision_painted = false;
    let mut rendered_hint = None;
    terminal.draw(|frame| {
        let wave_frame_open = presentation::is_open(state, presentation::Surface::WaveOverlay);
        let TuiState {
            ref feedback_blocks,
            ref theme,
            ref status,
            ref token_usage,
            ref input_buffer,
            cursor_position,
            ref focus,
            has_project_context,
            multiline_mode,
            input_scroll_offset,
            ref search_state,
            active_profile: ref _active_profile,
            ref selected_model,
            ref image_indicator,
            monitor,
            ..
        } = *state;

        let display_model = selected_model.as_deref().unwrap_or(config_model);
        let area = frame.area();

        match layout::compute_layout(area, theme, input_buffer, tab_count, monitor) {
            Some(app_layout) => {
                let mut shell = presentation::Shell::new(area, &app_layout);
                shell.stage = tab_manager_for_bar.map(|tm| {
                    (
                        conversation,
                        tm.active_tab().session_meta.bookmarks.as_slice(),
                    )
                });
                let _is_compact = area.width < 80 || area.height < 24;

                let mut opaque = presentation::occlusion::OpaqueRects::new(app_layout.chat_pane);

                // Render tab bar if present
                if let (Some(tab_bar_area), Some(tm)) = (app_layout.tab_bar, tab_manager_for_bar) {
                    use crate::adapters::tui::widgets::tab_bar;
                    tab_bar::render_tab_bar(
                        tm,
                        active_tab_index,
                        tab_bar_area,
                        frame.buffer_mut(),
                        theme,
                    );
                }

                // The column paints the current Mission Control tab body, read-only (A16).
                if let Some(column) = app_layout.sidebar {
                    monitor::render(frame, column, state);
                }

                // Story 4-4 AC2: thread search query + focused match into chat pane
                // rendering so substring matches render with highlight styling.
                let search_open = state
                    .modal_stack
                    .all_frames()
                    .any(|frame| frame.surface == presentation::Surface::Search);
                let search_query_opt: Option<&str> =
                    if search_open && !search_state.query.is_empty() {
                        Some(search_state.query.as_str())
                    } else {
                        None
                    };
                let focused_match_opt = if search_open {
                    search_state.matches.get(search_state.focused_match_index)
                } else {
                    None
                };

                vp_height = app_layout.chat_pane.height;

                // Story 4-4 AC9: source the bookmark list from the active
                // tab's session_meta (in-memory mirror of meta.json).
                let bookmark_indices: &[usize] = tab_manager_for_bar
                    .map(|tm| tm.active_tab().session_meta.bookmarks.as_slice())
                    .unwrap_or(&[]);
                {
                    // Extract view_state, open_turn, and clock from the active tab.
                    // If no tab manager is available, use defaults (render-only views
                    // like standalone conversation previews).
                    let default_vs = crate::domain::models::view_state::ViewState::default();
                    let (view_state_ref, open_turn_ref, clock_ref): (
                        &crate::domain::models::view_state::ViewState,
                        Option<&crate::domain::models::turn::Turn>,
                        &dyn crate::domain::clock::Clock,
                    ) = if let Some(tm) = tab_manager_for_bar {
                        let tab = tm.active_tab();
                        (
                            &tab.view_state,
                            tab.reducer.open_turn.as_ref(),
                            &*tab.clock as &dyn crate::domain::clock::Clock,
                        )
                    } else {
                        (&default_vs, None, inspector_clock)
                    };
                    // Story 16.9: capture liveness snapshot for live rail rendering
                    let liveness_snapshot: Option<crate::domain::models::LivenessSnapshot> =
                        tab_manager_for_bar.map(|tm| tm.active_tab().reducer.liveness());
                    let liveness_ref: Option<&crate::domain::models::LivenessSnapshot> =
                        liveness_snapshot.as_ref();
                    let tab_id = state.active_tab_id;
                    let (code_cap_rows, reasoning) = (state.code_max_rows, state.reasoning_display);
                    let render_state = state.tab_render_states.entry(tab_id).or_default();
                    render_state.osc8_links =
                        crate::adapters::tui::widgets::hyperlink::terminal_supports_osc8();
                    render_state.set_code_cap(Some(code_cap_rows));
                    render_state.set_reasoning(reasoning);
                    let open_prose_ref: Option<&str> = tab_manager_for_bar
                        .map(|tm| tm.active_tab().reducer.open_prose.as_deref())
                        .unwrap_or(None);
                    let result = chat_pane::render_with_search(
                        frame,
                        app_layout.chat_pane,
                        conversation,
                        open_turn_ref,
                        streaming,
                        view_state_ref,
                        clock_ref,
                        scroll_offset,
                        auto_scroll,
                        theme,
                        render_state,
                        feedback_blocks,
                        search_query_opt,
                        focused_match_opt,
                        search_state.matches.as_slice(),
                        bookmark_indices,
                        crate::adapters::tui::handlers::plan_card::pending_plan_id(
                            &state.decisions,
                            &conversation.id,
                        ),
                        liveness_ref,
                        open_prose_ref,
                        chat_pane::ToolFocus {
                            current: state.focused_item_id.as_deref(),
                            inspector_marker: state.focus == FocusState::Chat
                                && state.modal_stack.is_empty(),
                            blocks: true,
                        },
                    );
                    content_height = result.total_content_height;
                    block_bounds = result.block_boundaries;
                    msg_bounds = result.message_boundaries;
                    user_msg_bounds = result.user_message_boundaries;
                    focused_item_id = result.focused_item_id;
                }

                opaque.host(paint_wave_base(
                    frame,
                    app_layout.chat_pane,
                    state.wave_run.as_deref(),
                    state.wave_state.as_ref(),
                    state.rerunning_slot,
                    wave_frame_open,
                ));

                let session_title = if !conversation.title.is_empty() {
                    Some(conversation.title.as_str())
                } else {
                    None
                };
                state
                    .notifications
                    .set_capacity(toast_layer::capacity_for(app_layout.chat_pane.height));
                rendered_hint = crate::adapters::tui::hints::contextual_hint(
                    focus,
                    state.session_count,
                    state.hint_fade_sessions(),
                    state.is_vscode,
                    &state.modal_stack,
                    state.pending_leader,
                    *focus == FocusState::Chat
                        && state.modal_stack.is_empty()
                        && focused_item_id.is_some(),
                );
                let paint_status = |frame: &mut ratatui::Frame<'_>| {
                    status_bar::render(
                        frame,
                        app_layout.status_bar,
                        display_model,
                        Some(provider_id),
                        status,
                        theme,
                        scroll_offset,
                        &msg_bounds,
                        content_height,
                        app_layout.chat_pane.height,
                        permission_mode,
                        token_usage.as_ref(),
                        context_window,
                        has_project_context,
                        session_title,
                        multiline_mode,
                        state.context_injection_on,
                        state
                            .last_context_bundle
                            .as_ref()
                            .map_or(0, |b| b.diagnostics.total_tokens as u32),
                        rendered_hint.as_deref(),
                        state.active_skill_count,
                        state.active_agent_name.as_deref(),
                        state.pending_plan_reminder_at_turn,
                        None,
                        tab_manager_for_bar.is_some_and(|tm| {
                            matches!(
                                tm.active_tab().view_state.mode,
                                crate::domain::models::AnchorMode::Pinned(_)
                            )
                        }),
                        state.daily_budget.as_ref(),
                        state.active_profile.as_ref(),
                        tab_manager_for_bar.is_some_and(|tm| tm.active_tab().read_only),
                        None, // Story 12.2c — local TUI is not an attach client
                        state.log_awareness.display,
                        crate::adapters::tui::widgets::status_bar::NoticeBadges {
                            unseen: state.notifications.unseen(),
                            decisions: state.decisions.len(),
                            asks: crate::adapters::tui::mission_control::attention::count(state),
                            tail: leader_tail,
                            effort: state.effort_view.chip(),
                            stage: crate::adapters::tui::conversation_ui::stage_receipt(state),
                            ..Default::default()
                        },
                    );
                };
                input_box::render(
                    frame,
                    app_layout.input_area,
                    input_buffer,
                    cursor_position,
                    if state.modal_stack.is_empty()
                        && state.pending_leader.is_none()
                        && !state.reverse_search.is_open()
                    {
                        focus.clone()
                    } else {
                        FocusState::Chat
                    },
                    theme,
                    multiline_mode,
                    input_scroll_offset,
                    image_indicator.as_deref(),
                );

                shell.chat_pane = app_layout.chat_pane;
                decision_painted = presentation::compose(
                    frame,
                    state,
                    &shell,
                    crate::adapters::tui::keymap::Host::Local,
                    &log_facts,
                    &mut opaque,
                    paint_status,
                );
            }
            None => {
                presentation::paint_too_small(frame, area);
            }
        }
    })?;
    // The 500 ms inert window runs from a frame the user could really see.
    if decision_painted {
        crate::adapters::tui::decision_queue::note_painted(state);
    }

    state.total_content_height = content_height;
    state.block_boundaries = block_bounds;
    state.message_boundaries = msg_bounds;
    state.user_message_boundaries = user_msg_bounds;
    state.focused_item_id = focused_item_id;
    state.current_hint = rendered_hint;
    state.viewport_height = vp_height;
    state.log_visits_presented();

    resolve_resize_anchor(tab_manager, state);
    Ok(())
}
