pub mod agent_core;
pub mod agents_thread;
pub mod app_context;
pub mod app_state;
pub mod approval_bridge;
pub mod artifact_bridge;
pub mod ask_limits;
#[cfg(unix)]
pub(crate) mod attach_agents;
#[cfg(unix)]
pub(crate) mod attach_interrupt;
#[cfg(all(test, unix))]
mod attach_keys_split_tests;
#[cfg(unix)]
pub mod attach_loop;
#[cfg(unix)]
mod attach_pair;
#[cfg(all(test, unix))]
mod attach_room_tests;
#[cfg(all(test, unix))]
mod attach_share_tests;
pub mod conversation_host;
pub mod decision_effects;
pub mod effort_bridge;
pub(crate) mod error_notices;
pub mod event_bus;
pub mod event_loop;
mod event_loop_context;
pub mod event_loop_render;
pub mod failover;
pub mod history_bridge;
pub mod hook_repair;
pub mod launchpad_facts;
pub mod mission_bridge;
pub(crate) mod model_fallback;
pub(crate) mod notice_actions;
pub mod owned_tab;
#[cfg(all(target_os = "linux", feature = "relay-server", feature = "p2p"))]
pub mod pair_host;
pub mod panel_bridge;
pub mod peer_bridge;
pub mod provider_chunk;
pub(crate) mod quit_guard;
pub mod recipient_view;
pub(crate) mod recovery_prompt;
pub mod room_bridge;
pub mod room_dispatch;
pub mod skill_catalog;
#[cfg(test)]
mod state_extraction_tests;
pub(crate) mod system_notice;
pub mod task_panel_bridge;
#[cfg(feature = "a2a")]
pub mod team_proposal_bridge;
#[cfg(unix)]
pub mod team_send_cli;
pub mod terminal_status_bridge;
pub mod thread_open;
pub(crate) mod ticket_bridge;
pub mod transparency_bridge;
pub mod tui_turn_lifecycle;
pub mod turn;
pub mod turn_driver;
#[cfg(feature = "session-visit")]
pub mod visit_open;
pub mod wave_launch;
pub mod work_record;
