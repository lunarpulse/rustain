//! Area test binary `tui` — Grand Plan P0-3 (docs/rustain-grand-plan-2026-10-22.md §4).
//!
//! 44 former `tests/*.rs` roots, compiled and linked once instead of 44 times.
//! Each root stays at its original path (story records cite them); it is loaded
//! here as a module via `#[path]`. Add a new root by appending one `mod` line to
//! exactly one area binary — `every_integration_test_root_is_owned_by_one_area_binary`
//! (src/domain/ports/capability_provider.rs) fails the lib tests otherwise.
//!
//! Feature-gated roots keep their `#![cfg(...)]` inner attribute, so this binary
//! compiles in every lane and only the modules whose feature is on carry tests.

#[allow(dead_code, unused_imports)]
#[path = "../common/mod.rs"]
mod common;

#[path = "../common/render_helpers.rs"]
mod render_helpers;

#[path = "../chat_pane.rs"]
mod chat_pane;

#[path = "../hooks_2br_tui.rs"]
mod hooks_2br_tui;

#[path = "../hooks_2br_producer.rs"]
mod hooks_2br_producer;

#[path = "../command_palette.rs"]
mod command_palette;

#[path = "../slash_argument_parsing.rs"]
mod slash_argument_parsing;

#[path = "../conformance_21_2_shortcut_truth.rs"]
mod conformance_21_2_shortcut_truth;

#[path = "../conformance_21_3_keymap.rs"]
mod conformance_21_3_keymap;

#[path = "../conformance_21_4_modal_stack.rs"]
mod conformance_21_4_modal_stack;

#[path = "../conformance_21_6_decision_queue.rs"]
mod conformance_21_6_decision_queue;

#[path = "../conformance_21_7_mission_control.rs"]
mod conformance_21_7_mission_control;

#[path = "../conformance_21_8_thread_inspector.rs"]
mod conformance_21_8_thread_inspector;

#[path = "../conformance_21_14_onboarding.rs"]
mod conformance_21_14_onboarding;

#[path = "../conformance_21_1_notification_lifecycle.rs"]
mod conformance_21_1_notification_lifecycle;

#[path = "../conformance_19_1_line_diff.rs"]
mod conformance_19_1_line_diff;

#[path = "../conformance_21_11_display_width.rs"]
mod conformance_21_11_display_width;

#[path = "../conformance_21_12_markdown.rs"]
mod conformance_21_12_markdown;

#[path = "../conformance_tui_orchestration.rs"]
mod conformance_tui_orchestration;

#[path = "../conformance_20_9a_tui_ephemeral_rows.rs"]
mod conformance_20_9a_tui_ephemeral_rows;

#[path = "../conformance_20_9e_styled_osc8.rs"]
mod conformance_20_9e_styled_osc8;

#[path = "../conformance_20_9j_sign_in_link.rs"]
mod conformance_20_9j_sign_in_link;

#[path = "../conformance_vim_keymap_conflicts.rs"]
mod conformance_vim_keymap_conflicts;

#[path = "../conformance_vim_motion_outcomes.rs"]
mod conformance_vim_motion_outcomes;

#[path = "../e2e_autocomplete.rs"]
mod e2e_autocomplete;

#[path = "../e2e_bookmarks.rs"]
mod e2e_bookmarks;

#[path = "../e2e_clipboard.rs"]
mod e2e_clipboard;

#[path = "../e2e_command_palette.rs"]
mod e2e_command_palette;

#[path = "../e2e_compaction.rs"]
mod e2e_compaction;

#[path = "../e2e_crash_recovery.rs"]
mod e2e_crash_recovery;

#[path = "../e2e_cross_search.rs"]
mod e2e_cross_search;

#[path = "../e2e_event_bus.rs"]
mod e2e_event_bus;

#[path = "../e2e_export.rs"]
mod e2e_export;

#[path = "../e2e_export_filesystem.rs"]
mod e2e_export_filesystem;

#[path = "../e2e_filesystem.rs"]
mod e2e_filesystem;

#[path = "../e2e_fork.rs"]
mod e2e_fork;

#[path = "../e2e_fork_sidebar.rs"]
mod e2e_fork_sidebar;

#[path = "../e2e_fork_tail_after_plan.rs"]
mod e2e_fork_tail_after_plan;

#[path = "../e2e_d24_ordering.rs"]
mod e2e_d24_ordering;

#[path = "../e2e_harness.rs"]
pub mod e2e_harness;

#[path = "../e2e_help_overlay.rs"]
mod e2e_help_overlay;

#[path = "../e2e_history_import.rs"]
mod e2e_history_import;

#[path = "../e2e_image_persistence.rs"]
mod e2e_image_persistence;

#[path = "../e2e_input_history.rs"]
mod e2e_input_history;

#[path = "../e2e_markdown.rs"]
mod e2e_markdown;

#[path = "../e2e_model_switcher.rs"]
mod e2e_model_switcher;

#[path = "../e2e_multi_tab.rs"]
mod e2e_multi_tab;

#[path = "../e2e_rewind.rs"]
mod e2e_rewind;

#[path = "../e2e_search.rs"]
mod e2e_search;

#[path = "../e2e_sidebar.rs"]
mod e2e_sidebar;

#[path = "../help_overlay.rs"]
mod help_overlay;

#[path = "../input_box.rs"]
mod input_box;

#[path = "../input_history.rs"]
mod input_history;

#[path = "../render_interleaved_parts.rs"]
mod render_interleaved_parts;

#[path = "../render_snapshots.rs"]
mod render_snapshots;

#[path = "../scroll.rs"]
mod scroll;

#[path = "../snapshot_semantic_clusters.rs"]
mod snapshot_semantic_clusters;

#[path = "../snapshot_tier_divergence.rs"]
mod snapshot_tier_divergence;

#[path = "../status_bar.rs"]
mod status_bar;

#[path = "../theme.rs"]
mod theme;

#[path = "../tui_render.rs"]
mod tui_render;

#[path = "../virtual_scroll.rs"]
mod virtual_scroll;

#[path = "../widget_in_context.rs"]
mod widget_in_context;

#[path = "../conformance_21_5_tool_inspector.rs"]
mod conformance_21_5_tool_inspector;

#[path = "../conformance_21_13_block_viewer.rs"]
mod conformance_21_13_block_viewer;

#[path = "../conformance_21_9_stage_polish.rs"]
mod conformance_21_9_stage_polish;

#[path = "../conformance_22_0a_local_thinking_timeline.rs"]
mod conformance_22_0a_local_thinking_timeline;

#[path = "../conformance_visit_async_open.rs"]
mod conformance_visit_async_open;
