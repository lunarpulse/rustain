//! Area test binary `daemon` — Grand Plan P0-3 (docs/rustain-grand-plan-2026-10-22.md §4).
//!
//! 4 former `tests/*.rs` roots, compiled and linked once instead of 4 times.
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

#[path = "../conformance_persona_surfaces.rs"]
mod conformance_persona_surfaces;

#[path = "../conformance_daemon_cli.rs"]
mod conformance_daemon_cli;

#[path = "../crash_recovery.rs"]
mod crash_recovery;

#[path = "../daemon_crash_recovery.rs"]
mod daemon_crash_recovery;

#[path = "../daemon_lifecycle.rs"]
mod daemon_lifecycle;

#[path = "../conformance_c2b_release_features.rs"]
mod conformance_c2b_release_features;

#[path = "../daemon_channel_link.rs"]
mod daemon_channel_link;

#[path = "../daemon_agent_roster.rs"]
mod daemon_agent_roster;

#[path = "../daemon_local_child.rs"]
mod daemon_local_child;

#[path = "../conformance_23_8_daemon_trace.rs"]
mod conformance_23_8_daemon_trace;

#[path = "../conformance_22_5_effort_acp.rs"]
mod conformance_22_5_effort_acp;

#[path = "../conformance_22_5_effort_daemon.rs"]
mod conformance_22_5_effort_daemon;

#[path = "../conformance_27_1_local_sessions.rs"]
mod conformance_27_1_local_sessions;

#[path = "../conformance_27_1_slice3_messages.rs"]
mod conformance_27_1_slice3_messages;

#[path = "../conformance_27_5_conversation_receiver.rs"]
mod conformance_27_5_conversation_receiver;

#[path = "../conformance_23_9_real_binary.rs"]
mod conformance_23_9_real_binary;

#[path = "../conformance_23_8_daemon_background.rs"]
mod conformance_23_8_daemon_background;

#[path = "../completion_notices_24_1.rs"]
mod completion_notices_24_1;

#[cfg(unix)]
#[path = "../daemon_sigpipe.rs"]
mod daemon_sigpipe;

#[path = "../conformance_23_6_daemon_failover.rs"]
mod conformance_23_6_daemon_failover;

mod tool_output_offload_daemon;

mod tool_output_offload_a2a;

#[path = "../hooks_2br_daemon.rs"]
mod hooks_2br_daemon;

#[path = "../work_record_24_3_daemon.rs"]
mod work_record_24_3_daemon;

// Story 28.6: the request boundary of a room-bound session (witnesses W1 and W2).
mod room_spend_dispatch;

// Story 28.6 review fixes: the same boundary through real daemon turns (witnesses E1 and E2).
mod room_spend_turns;
