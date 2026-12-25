//! Area test binary `cli` — Grand Plan P0-3 (docs/rustain-grand-plan-2026-10-22.md §4).
//!
//! 15 former `tests/*.rs` roots, compiled and linked once instead of 15 times.
//! Each root stays at its original path (story records cite them); it is loaded
//! here as a module via `#[path]`. Add a new root by appending one `mod` line to
//! exactly one area binary — `every_integration_test_root_is_owned_by_one_area_binary`
//! (src/domain/ports/capability_provider.rs) fails the lib tests otherwise.
//!
//! Feature-gated roots keep their `#![cfg(...)]` inner attribute, so this binary
//! compiles in every lane and only the modules whose feature is on carry tests.

#[path = "../cli_ask.rs"]
mod cli_ask;

#[path = "../cli_auth.rs"]
mod cli_auth;

#[path = "../cli_catalog.rs"]
mod cli_catalog;

#[path = "../cli_completions.rs"]
mod cli_completions;

#[path = "../cli_flags.rs"]
mod cli_flags;

#[path = "../cli_team_consent.rs"]
mod cli_team_consent;

#[path = "../cli_version.rs"]
mod cli_version;

#[path = "../hooks_23_2.rs"]
mod hooks_23_2;

#[path = "../work_record_24_3.rs"]
mod work_record_24_3;

#[path = "../cli_work_record_24_3.rs"]
mod cli_work_record_24_3;

#[path = "../work_receipt_24_4.rs"]
mod work_receipt_24_4;

#[path = "../conformance_20_1a_auth_store_v2.rs"]
mod conformance_20_1a_auth_store_v2;

#[path = "../conformance_20_1b_anthropic_subscription.rs"]
mod conformance_20_1b_anthropic_subscription;

#[path = "../conformance_20_1b2_anthropic_session_recovery.rs"]
mod conformance_20_1b2_anthropic_session_recovery;

#[path = "../conformance_20_1c_credential_gated_discovery.rs"]
mod conformance_20_1c_credential_gated_discovery;

#[path = "../conformance_20_1d_codex_subscription.rs"]
mod conformance_20_1d_codex_subscription;

#[path = "../conformance_20_1d1b_codex_replay_discovery.rs"]
mod conformance_20_1d1b_codex_replay_discovery;

#[path = "../conformance_20_1d2_device_and_xai.rs"]
mod conformance_20_1d2_device_and_xai;

#[path = "../conformance_20_1d3_copilot.rs"]
mod conformance_20_1d3_copilot;

#[path = "../conformance_20_1d4_gemini_cli.rs"]
mod conformance_20_1d4_gemini_cli;

#[path = "../conformance_20_1d4b_gemini_cli_discovery.rs"]
mod conformance_20_1d4b_gemini_cli_discovery;

#[path = "../conformance_20_1d4a_tool_turn_fidelity.rs"]
mod conformance_20_1d4a_tool_turn_fidelity;

#[path = "../conformance_20_1d5_openrouter_accounts.rs"]
mod conformance_20_1d5_openrouter_accounts;

#[path = "../conformance_20_1e_tui_login.rs"]
mod conformance_20_1e_tui_login;

#[path = "../conformance_20_1e2_tui_accounts.rs"]
mod conformance_20_1e2_tui_accounts;

#[path = "../conformance_20_9g_relock_refresh_order.rs"]
mod conformance_20_9g_relock_refresh_order;

#[path = "../conformance_auth_cli.rs"]
mod conformance_auth_cli;

#[path = "../conformance_c12_init_channel.rs"]
mod conformance_c12_init_channel;

#[path = "../conformance_config_exposure.rs"]
mod conformance_config_exposure;

#[path = "../conformance_catalog_cli.rs"]
mod conformance_catalog_cli;

#[path = "../conformance_23_1a_session_store.rs"]
mod conformance_23_1a_session_store;

#[path = "../conformance_release_workflow.rs"]
mod conformance_release_workflow;

#[path = "../conformance_session_cli.rs"]
mod conformance_session_cli;

#[path = "../conformance_startup_multi_provider.rs"]
mod conformance_startup_multi_provider;

#[path = "../doctor_health.rs"]
mod doctor_health;

#[path = "../doctor_offline.rs"]
mod doctor_offline;

#[path = "../install_script.rs"]
mod install_script;

#[path = "../model_catalog_e2e.rs"]
mod model_catalog_e2e;

#[path = "../session_persistence.rs"]
mod session_persistence;

#[path = "../startup_panic.rs"]
mod startup_panic;

#[path = "../conformance_23_8_trace_export.rs"]
mod conformance_23_8_trace_export;

#[path = "../conformance_26_1_relay_optin.rs"]
mod conformance_26_1_relay_optin;

mod rooms_setting;
