//! Event-loop handler module — Story 8.0a extraction destination.
//!
//! By-feature submodules + `shared.rs` per ADR-08-01 §D4. See:
//! - `_bmad-output/planning-artifacts/architecture/adr/ADR-08-01-handler-extraction-pattern.md`
//! - `_bmad-output/implementation-artifacts/8-0a-event-loop-handler-extraction.md`
//!
//! Domain isolation invariant: this module MUST NOT import anything from
//! `crate::infrastructure::*`. Enforced by `tests/conformance.rs` and by
//! `tools/ci/check-handler-extraction-scope.sh`.
//!
//! Spawn-stays invariant (ADR-08-01 §D2 / §D8.2): this module MUST NOT
//! reference `tokio::spawn`, `task_tracker.spawn`, `TaskTracker`, or
//! `CancellationToken`. Spawns are constructed at the dispatch site in
//! `event_loop.rs::run()` from data payloads returned via `HandlerOutcome`.

use std::sync::Arc;

use crate::domain::events::{AppEvent, CompactionPurpose};
use crate::domain::ports::StreamingProvider;

// By-feature submodules (Task 2 scaffolding — empty stubs until Phase 2/4).
#[cfg(feature = "a2a")]
pub mod a2a_catalog;
pub mod accounts;
pub mod adapter_override;
pub mod artifact_command;
pub mod bookmark;
pub mod budget;
pub mod clipboard;
pub mod compact_slash;
pub mod compaction;
pub mod config;
pub mod config_slash;
pub mod consolidation;
pub mod context_command;
pub mod context_warning;
pub mod export;
pub mod forget_command;
pub mod login;
pub mod mcp_catalog;
pub mod model_switch;
pub mod notice;
pub mod peer_command;
pub mod plan_card;
pub(crate) mod plan_decisions;
pub mod profile_switch;
pub(crate) mod recipient_actions;
pub mod render_error;
pub mod room_command;
pub mod scroll;
pub mod search;
pub mod shared;
pub mod steer_slash;
pub mod team_command;
pub mod tool_focus;
pub mod transcript_target;
pub mod transparency;
pub mod turn_finalize;
pub mod usage_panel;
pub mod wave_overlay;

/// Handler-to-dispatch contract per ADR-08-01 §D1.
///
/// Helpers extracted from `event_loop.rs::run()` return a `HandlerOutcome`
/// describing what side-effect (if any) the dispatch arm should perform.
///
/// LOAD-BEARING INVARIANT: payloads are DATA — never `BoxFuture`, never
/// `impl Future`, never any future-typed value. Futures are constructed
/// at the dispatch site so the cancellation-token-tree topology
/// (ADR-06-03) stays observably anchored in `event_loop.rs::run()`. A
/// handler that holds or returns a future has taken the spawn out of the
/// dispatch arm, which silently dissolves the "spawn stays in
/// event_loop.rs" guarantee.
///
/// Adding a 5th variant requires preserving this invariant — or amending
/// ADR-08-01 with an explicit justification for why it no longer holds.
#[allow(dead_code)] // populated by Phase 2+ extractions; full use in Phase 4
pub enum HandlerOutcome {
    /// Pure state mutation; no side-effect to perform.
    Quiet,
    /// Emit an `AppEvent` via `EventBus::emit_domain` (preserves dual-channel contract per ADR-06-06).
    Notify(AppEvent),
    /// Caller spawns a follow-up task. The payload is DATA — never a `BoxFuture`.
    /// See `SpawnRequest` for the per-shape data payloads.
    RequestSpawn(SpawnRequest),
    /// Specialized spawn for the compaction path, whose lifecycle and join-handle
    /// storage diverge enough from generic spawns to warrant a distinct variant.
    RequestCompaction(CompactionPayload),
}

/// Spawn-shape variants per the 3 spawn-bearing handlers identified in
/// Story 8.0a Task 0 bucketing (DGI-C per handler-bucket.md). Resolved as
/// an in-scope refinement of ADR-08-01 §D1 — Winston sign-off 2026-05-16.
///
/// Adding a new variant: prototype the source handler first (per ADR-08-01
/// §D7 prototype-first rule), then add the variant + its dispatch-arm
/// pattern documentation comment.
#[allow(dead_code)]
pub enum SpawnRequest {
    /// Authentication work is planned synchronously; dispatch binds context and
    /// constructs the futures, including independent picker validation children.
    Authentication(AuthWork),
    /// Health-check pattern from `apply_model_switch` (formerly `event_loop.rs:9842`).
    ///
    /// **Dispatch-arm pattern:**
    /// ```text
    /// tokio::spawn(async move { provider.health_check().await })
    /// ```
    HealthCheck {
        provider_id: String,
        model_id: String,
        provider: Arc<dyn StreamingProvider>,
    },
    /// Scheduled-event pattern from `apply_open_cross_search_result`
    /// (formerly `event_loop.rs:7897` — peek-highlight expiry).
    ///
    /// `deadline` is an absolute tokio::time::Instant (not a Duration) so
    /// the caller computes `now + delay` at the handler site, preserving
    /// the existing semantics from the peek-expiry code path.
    ///
    /// **Dispatch-arm pattern:**
    /// ```text
    /// tokio::spawn(async move {
    ///     tokio::time::sleep_until(deadline).await;
    ///     let _ = tx.send(event); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS — preserved from pre-extraction
    /// })
    /// ```
    ScheduledEvent {
        deadline: tokio::time::Instant,
        event: AppEvent,
    },
    /// Story 8.4 — Warm+Cold continuation of a profile switch.
    /// Dispatch-arm pattern:
    /// ```text
    /// let event_bus_clone = Arc::clone(&event_bus);
    /// tokio::spawn(async move {
    ///     match handle_profile_swap_continuation(payload).await {
    ///         Ok(event) | Err(event) => { let _ = event_bus_clone.emit_domain(event); }
    ///     }
    /// });
    /// ```
    ProfileSwap {
        profile_name: String,
        identity_color: crate::domain::models::ProfileIdentityColor,
        warm_cold_diffs: Vec<crate::domain::services::swap_tier::PortDiff>,
        agent_core: std::sync::Arc<crate::infrastructure::runtime::agent_core::AgentCore>,
        compose_snapshot: std::sync::Arc<crate::infrastructure::composition::ComposeContext>,
        profile_resolver: std::sync::Arc<
            arc_swap::ArcSwap<std::sync::Arc<dyn crate::domain::ports::ProfileResolver>>,
        >,
        app_config: std::sync::Arc<arc_swap::ArcSwap<crate::domain::models::AppConfig>>,
        guard: Option<crate::adapters::tui::handlers::profile_switch::SwitchGuard>,
        new_resolver: std::sync::Arc<dyn crate::domain::ports::ProfileResolver>,
    },
}

/// Authentication launch plans. Only data crosses the handler boundary:
/// collaborators, cancellation tokens, UI handles and futures belong to dispatch.
pub enum AuthWork {
    Login {
        login_id: u64,
        plan: crate::adapters::auth::host::LoginPlan,
        method: &'static crate::domain::models::AuthMethod,
        origin: crate::adapters::tui::state::LoginOrigin,
    },
    Targets {
        generation: u64,
    },
    Providers {
        generation: u64,
    },
    Listing {
        generation: u64,
        mode: crate::adapters::tui::state::OverlayMode,
        provider: String,
    },
    Change {
        generation: u64,
        change: crate::adapters::tui::accounts_runtime::Change,
        provider: String,
        id: u64,
    },
}

/// Payload for the compaction spawn — extracted verbatim from `spawn_compaction`
/// (formerly `event_loop.rs:9567`) parameter list. Per ADR-08-01 §D1, payloads
/// carry data only — the `tokio::spawn(...)` future is constructed at the
/// dispatch site so the `event_loop.rs` spawn-topology stays grep-able.
///
/// **Dispatch-arm pattern (Task 3 prototype target):**
/// ```text
/// tokio::spawn(async move {
///     // body that was in spawn_compaction (lines 9577-9612), preserved verbatim
/// })
/// ```
#[allow(dead_code)]
pub struct CompactionPayload {
    pub provider: Arc<dyn StreamingProvider>,
    pub model: String,
    pub history_text: String,
    pub conversation_id: String,
    pub first_kept_message_id: Option<String>,
    pub pre_tokens: u32,
    pub purpose: CompactionPurpose,
    pub domain_tx: tokio::sync::mpsc::UnboundedSender<AppEvent>,
}
