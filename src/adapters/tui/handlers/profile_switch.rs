//! Profile-switch request handler — Story 8.4 AC-4.
//!
//! `handle_profile_switch_requested` executes the Hot phase synchronously and
//! returns `RequestSpawn(ProfileSwap {...})` for the Warm+Cold continuation.
//! `handle_profile_swap_continuation` is invoked from the dispatch-site
//! `tokio::spawn` body and returns `Result<AppEvent, AppEvent>` for emission.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arc_swap::ArcSwap;

use crate::adapters::tui::handlers::HandlerOutcome;
use crate::adapters::tui::presentation::{self, Surface};
use crate::adapters::tui::state::{ProfileSwitcherState, TuiState};
use crate::domain::errors::TransitionError;
use crate::domain::events::AppEvent;
use crate::domain::models::{PortDimension, ProfileIdentityColor, TransitionState};
use crate::domain::ports::{ChannelPort, MemoryPort, ProfileResolver, SchedulerPort, SessionPort};
use crate::domain::services::swap_tier::{PortDiff, SwapPolicy, SwapTier, TransitionPlan};
use crate::infrastructure::composition::ComposeContext;
use crate::infrastructure::runtime::agent_core::AgentCore;

/// Initialize opening data lazily; reopening retains the existing sheet.
pub fn open(state: &mut TuiState, initialize: impl FnOnce(&mut ProfileSwitcherState)) {
    presentation::reducer::open(state, Surface::ProfileSwitcher);
    if presentation::reducer::initialize_surface(state, Surface::ProfileSwitcher) {
        initialize(&mut state.profile_switcher);
    }
}

/// Preview either the named palette target or the currently selected profile.
pub fn preview(state: &mut TuiState, name: Option<&str>) {
    if let Some(name) = name
        && let Some(index) = state
            .profile_switcher
            .profiles
            .iter()
            .position(|p| p.name == name)
    {
        state.profile_switcher.selected = index;
        state.needs_redraw = true;
    }
    if let Some(profile) = state.profile_switcher.selected_profile()
        && let Some(plan) = state.profile_switcher.compute_diff_for_selected(profile)
    {
        state.profile_switcher.enter_preview(plan);
        state.needs_redraw = true;
    }
}

/// Completion releases only its sheet, never the interrupted base or a higher frame.
pub fn complete(state: &mut TuiState) {
    presentation::reducer::close(state, Surface::ProfileSwitcher);
}

static SWITCH_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

pub struct SwitchGuard;

impl SwitchGuard {
    pub fn acquire() -> Option<Self> {
        if SWITCH_IN_PROGRESS
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            Some(Self)
        } else {
            None
        }
    }
}

impl Drop for SwitchGuard {
    fn drop(&mut self) {
        SWITCH_IN_PROGRESS.store(false, Ordering::Release);
    }
}

fn port_name(port: PortDimension) -> &'static str {
    match port {
        PortDimension::Persona => "persona",
        PortDimension::Memory => "memory",
        PortDimension::Session => "session",
        PortDimension::Tools => "tools",
        PortDimension::Channels => "channels",
        PortDimension::Scheduler => "scheduler",
        PortDimension::Context => "context",
        PortDimension::Skills => "skills",
    }
}

pub async fn handle_profile_switch_requested(
    state: &mut TuiState,
    agent_core: &Arc<AgentCore>,
    compose_snapshot: &Arc<ComposeContext>,
    app_config: &Arc<ArcSwap<crate::domain::models::AppConfig>>,
    profile_resolver: &Arc<ArcSwap<Arc<dyn ProfileResolver>>>,
    target_name: String,
    mcp_config_notices: &mut Vec<String>,
) -> HandlerOutcome {
    let _guard = match SwitchGuard::acquire() {
        Some(g) => g,
        None => {
            return HandlerOutcome::Notify(AppEvent::ProfileSwitchFailed {
                profile_name: target_name,
                error: "Another profile switch is already in progress".to_string(),
                rolled_back: true,
            });
        }
    };

    tracing::info!(profile = %target_name, "Profile switch requested");

    let current_config = app_config.load_full();
    let current_name = current_config.active_profile.clone();

    if current_name == target_name {
        return HandlerOutcome::Notify(AppEvent::ProfileSwitched {
            profile_name: target_name,
            identity_color: ProfileIdentityColor(0),
            summary: "no changes — already active".to_string(),
            warm_cold_pending: false,
        });
    }

    let current_resolver = profile_resolver.load_full();
    let current_selection = match current_resolver.resolve_active() {
        Some(r) => r.selection,
        None => {
            return HandlerOutcome::Notify(AppEvent::ProfileSwitchFailed {
                profile_name: target_name,
                error: "Could not resolve current profile".to_string(),
                rolled_back: true,
            });
        }
    };

    // Story C-2 (AD-13): the config root the process was composed with
    // (honours `RUSTAIN_CONFIG_DIR`), not `dirs::config_dir()`.
    let profiles_dir = compose_snapshot.config_dir.join("profiles");

    let mut target_resolver =
        match crate::adapters::profile_resolver::toml_resolver::TomlProfileResolver::new(
            &target_name,
            profiles_dir.clone(),
        ) {
            Ok(r) => r,
            Err(e) => {
                return HandlerOutcome::Notify(AppEvent::ProfileSwitchFailed {
                    profile_name: target_name,
                    error: format!("Profile not found: {e}"),
                    rolled_back: true,
                });
            }
        };
    mcp_config_notices.extend(target_resolver.take_mcp_config_notices());

    let target_resolved = match target_resolver.resolve_active() {
        Some(r) => r,
        None => {
            return HandlerOutcome::Notify(AppEvent::ProfileSwitchFailed {
                profile_name: target_name,
                error: "Could not resolve target profile".to_string(),
                rolled_back: true,
            });
        }
    };
    if let Some(notice) =
        crate::domain::services::adapter_catalog::AdapterCatalog::daemon_only_notice(
            &target_resolved.name,
            &target_resolved.selection,
        )
    {
        mcp_config_notices.push(notice);
    }

    let identity_color = target_resolver
        .list_profiles()
        .into_iter()
        .find(|p| p.name == target_name)
        .map(|p| p.identity_color)
        .unwrap_or_else(|| {
            crate::domain::services::identity_color::derive_identity_color(&target_name, None)
        });

    let tools_tier = agent_core.tools.load_full().swap_tier();
    // C2-04: the completion consumer clears every session override, so the
    // diff must be taken against what is LIVE (profile selection overlaid with
    // the session overrides); otherwise an overridden port whose target
    // reference equals the profile's would never be rebuilt and would keep the
    // override while its record is gone.
    let mut current_dimensions = current_selection.dimensions.clone();
    for (port, overridden) in &state.session_overrides {
        current_dimensions.insert(*port, overridden.clone());
    }
    let plan = TransitionPlan::from_selections(
        &current_dimensions,
        &target_resolved.selection.dimensions,
        &target_name,
        identity_color.0,
        Some(tools_tier),
    );

    let hot_count = plan
        .diffs
        .iter()
        .filter(|d| d.tier == SwapTier::Hot)
        .count();
    let warm_count = plan
        .diffs
        .iter()
        .filter(|d| d.tier == SwapTier::Warm)
        .count();
    let cold_count = plan
        .diffs
        .iter()
        .filter(|d| d.tier == SwapTier::Cold)
        .count();
    tracing::info!(
        profile = %target_name,
        hot_count, warm_count, cold_count,
        "Profile transition plan computed"
    );

    if plan.diffs.is_empty() {
        return HandlerOutcome::Notify(AppEvent::ProfileSwitched {
            profile_name: target_name,
            identity_color,
            summary: "no changes".to_string(),
            warm_cold_pending: false,
        });
    }

    let hot_diffs: Vec<_> = plan
        .diffs
        .iter()
        .filter(|d| d.tier == SwapTier::Hot)
        .cloned()
        .collect();

    let warm_cold_diffs: Vec<_> = plan
        .diffs
        .iter()
        .filter(|d| d.tier != SwapTier::Hot)
        .cloned()
        .collect();

    let summary = format!(
        "{} hot, {} warm, {} cold",
        hot_diffs.len(),
        warm_cold_diffs
            .iter()
            .filter(|d| d.tier == SwapTier::Warm)
            .count(),
        warm_cold_diffs
            .iter()
            .filter(|d| d.tier == SwapTier::Cold)
            .count(),
    );

    let _prev_persona = agent_core.persona.load_full();
    let _prev_tools = agent_core.tools.load_full();
    let _prev_context = agent_core.context.load_full();

    // Pre-build all hot adapters before swapping any (atomicity per P-2)
    let mut new_persona: Option<Arc<dyn crate::domain::ports::PersonaPort>> = None;
    let mut new_tools: Option<Arc<dyn crate::domain::ports::ToolSetPort>> = None;
    let mut new_context: Option<Arc<dyn crate::domain::ports::ContextPort>> = None;

    // P-1: Create a compose context with target profile's MCP servers
    // (compose_snapshot.mcp_servers holds startup profile's servers, which is stale)
    let target_compose_ctx = {
        let mut ctx = (**compose_snapshot).clone();
        ctx.mcp_servers = target_resolved.mcp_servers.clone();
        ctx
    };
    let target_compose_snapshot = Arc::new(target_compose_ctx);

    for diff in &hot_diffs {
        match diff.port {
            PortDimension::Persona => {
                match crate::infrastructure::composition::build_persona(
                    &diff.to_adapter,
                    target_resolved
                        .selection
                        .dimensions
                        .get(&PortDimension::Persona)
                        .and_then(|a| a._config.as_ref()),
                    &target_compose_snapshot,
                ) {
                    Ok(a) => new_persona = Some(a),
                    Err(e) => {
                        return HandlerOutcome::Notify(AppEvent::ProfileSwitchFailed {
                            profile_name: target_name,
                            error: format!("Failed to build persona '{}': {e}", diff.to_adapter),
                            rolled_back: true,
                        });
                    }
                }
            }
            PortDimension::Tools => {
                match crate::infrastructure::composition::build_tools(
                    &diff.to_adapter,
                    None,
                    &target_compose_snapshot,
                ) {
                    Ok(a) => new_tools = Some(a),
                    Err(e) => {
                        return HandlerOutcome::Notify(AppEvent::ProfileSwitchFailed {
                            profile_name: target_name,
                            error: format!("Failed to build tools '{}': {e}", diff.to_adapter),
                            rolled_back: true,
                        });
                    }
                }
            }
            PortDimension::Context => {
                match crate::infrastructure::composition::build_context(
                    &diff.to_adapter,
                    None,
                    &target_compose_snapshot,
                ) {
                    Ok(a) => new_context = Some(a),
                    Err(e) => {
                        return HandlerOutcome::Notify(AppEvent::ProfileSwitchFailed {
                            profile_name: target_name,
                            error: format!("Failed to build context '{}': {e}", diff.to_adapter),
                            rolled_back: true,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    // Atomic swap all hot adapters (ArcSwap is lock-free)
    if let Some(a) = new_persona {
        agent_core.persona.store(Arc::new(a));
        tracing::debug!(port = ?PortDimension::Persona, "Hot swap executed");
    }
    if let Some(a) = new_tools {
        agent_core.tools.store(Arc::new(a));
        tracing::debug!(port = ?PortDimension::Tools, "Hot swap executed");
    }
    if let Some(a) = new_context {
        agent_core.context.store(Arc::new(a));
        tracing::debug!(port = ?PortDimension::Context, "Hot swap executed");
    }

    if warm_cold_diffs.is_empty() {
        let mut new_config = (*current_config).clone();
        new_config.active_profile = target_name.clone();
        app_config.store(Arc::new(new_config));

        let new_resolver: Arc<dyn ProfileResolver> = Arc::new(target_resolver);
        profile_resolver.store(Arc::new(new_resolver));

        HandlerOutcome::Notify(AppEvent::ProfileSwitched {
            profile_name: target_name,
            identity_color,
            summary,
            warm_cold_pending: false,
        })
    } else {
        HandlerOutcome::RequestSpawn(crate::adapters::tui::handlers::SpawnRequest::ProfileSwap {
            profile_name: target_name,
            identity_color,
            warm_cold_diffs,
            agent_core: Arc::clone(agent_core),
            compose_snapshot: target_compose_snapshot,
            profile_resolver: Arc::clone(profile_resolver),
            app_config: Arc::clone(app_config),
            guard: Some(_guard),
            new_resolver: Arc::new(target_resolver),
        })
    }
}

// Both arms carry the same `AppEvent` back to the event loop (success vs failure
// notice); boxing only the `Err` side would make the two paths asymmetric for no
// runtime benefit on a once-per-swap call.
#[allow(clippy::result_large_err)]
pub async fn handle_profile_swap_continuation(
    diffs: Vec<PortDiff>,
    agent_core: Arc<AgentCore>,
    compose_snapshot: Arc<ComposeContext>,
    profile_name: String,
    identity_color: ProfileIdentityColor,
    app_config: Arc<ArcSwap<crate::domain::models::AppConfig>>,
    profile_resolver: Arc<ArcSwap<Arc<dyn ProfileResolver>>>,
    new_resolver: Arc<dyn ProfileResolver>,
) -> Result<AppEvent, AppEvent> {
    let warm_diffs: Vec<_> = diffs
        .iter()
        .filter(|d| d.tier == SwapTier::Warm)
        .cloned()
        .collect();
    let cold_diffs: Vec<_> = diffs
        .iter()
        .filter(|d| d.tier == SwapTier::Cold)
        .cloned()
        .collect();

    let warm_count = warm_diffs.len();
    let cold_count = cold_diffs.len();

    // Snapshot current adapters for rollback (ArcSwap load_full → Arc<Arc<dyn Port>>)
    let prev_memory = agent_core.memory.load_full();
    let prev_session = agent_core.session.load_full();
    let prev_channels = agent_core.channels.load_full();
    let prev_scheduler = agent_core.scheduler.load_full();

    let start = std::time::Instant::now();

    // Warm phase
    for diff in &warm_diffs {
        if let Err(e) = execute_warm_swap(diff, &agent_core, &compose_snapshot).await {
            tracing::warn!(
                port = ?diff.port,
                error = %e,
                "Warm swap rolled back — restoring previous adapter"
            );
            agent_core.memory.store(prev_memory);
            agent_core.session.store(prev_session);
            return Err(AppEvent::ProfileSwitchFailed {
                profile_name,
                error: e.to_string(),
                rolled_back: true,
            });
        }
        tracing::info!(
            port = ?diff.port,
            from = %diff.from_adapter,
            to = %diff.to_adapter,
            policy = ?diff.policy,
            elapsed_ms = start.elapsed().as_millis(),
            "Warm swap complete"
        );
    }

    // Cold phase
    for diff in &cold_diffs {
        match execute_cold_swap(diff, &agent_core, &compose_snapshot).await {
            Ok(_) => {
                tracing::info!(
                    port = ?diff.port,
                    from = %diff.from_adapter,
                    to = %diff.to_adapter,
                    elapsed_ms = start.elapsed().as_millis(),
                    "Cold swap complete (loop restart)"
                );
            }
            Err(e) => {
                tracing::error!(
                    port = ?diff.port,
                    error = %e,
                    "Cold swap failed — start_loop returned error"
                );
                {
                    let current_channels = agent_core.channels.load_full();
                    let _ = current_channels.shutdown_loop().await;
                }
                {
                    let current_scheduler = agent_core.scheduler.load_full();
                    let _ = current_scheduler.shutdown_loop().await;
                }
                agent_core.channels.store(prev_channels);
                agent_core.scheduler.store(prev_scheduler);
                return Err(AppEvent::ProfileSwitchFailed {
                    profile_name,
                    error: e.to_string(),
                    rolled_back: true,
                });
            }
        }
    }

    let total_elapsed_ms = start.elapsed().as_millis();

    let current_config = app_config.load_full();
    let mut new_config = (*current_config).clone();
    new_config.active_profile = profile_name.clone();
    app_config.store(Arc::new(new_config));
    profile_resolver.store(Arc::new(new_resolver));

    tracing::info!(profile = %profile_name, total_elapsed_ms, "Profile switch complete");

    Ok(AppEvent::ProfileSwitched {
        profile_name,
        identity_color,
        summary: format!("{warm_count} warm, {cold_count} cold"),
        warm_cold_pending: false,
    })
}

/// Story 23.6: after a successful `/profile` switch, re-derive the trusted
/// failover table, role map and tariffs from the NEW profile (the hot switch
/// otherwise keeps cloning the old profile's policy). Fail closed: a profile that
/// cannot be loaded, or whose destinations name provider entries the running
/// router was not built from, leaves no failover at all.
pub fn refresh_trusted_policy(
    app_config: &ArcSwap<crate::domain::models::AppConfig>,
    cli: &crate::adapters::cli::commands::Cli,
    cli_config_overrides: Option<&serde_json::Value>,
    profiles_dir: PathBuf,
    profile_name: &str,
) {
    let loaded = crate::adapters::profile_resolver::toml_resolver::TomlProfileResolver::new(
        profile_name,
        profiles_dir,
    )
    .map_err(|e| e.to_string())
    .and_then(|resolver| {
        crate::infrastructure::config::load_for_switched_profile(
            cli,
            &resolver,
            cli_config_overrides,
            profile_name,
        )
        .map_err(|e| e.to_string())
    });
    let mut next = (*app_config.load_full()).clone();
    apply_trusted_policy(&mut next, loaded);
    next.active_profile = profile_name.to_owned();
    app_config.store(Arc::new(next));
}

fn apply_trusted_policy(
    next: &mut crate::domain::models::AppConfig,
    loaded: Result<crate::domain::models::AppConfig, String>,
) {
    let entry = |config: &crate::domain::models::AppConfig, id: &str| {
        config
            .provider
            .get(id)
            .and_then(|entry| serde_json::to_value(entry).ok())
    };
    // The daily cap decides whether routed calls may have alternatives at all
    // (foreground and children read it from this config): it follows the profile
    // on every successful derivation, whether or not the table is adopted.
    if let Ok(loaded) = &loaded {
        next.budget.daily_limit_usd = loaded.budget.daily_limit_usd;
    }
    match loaded {
        Ok(loaded)
            if loaded.failover.provider_ids().into_iter().all(|id| {
                entry(&loaded, id).is_some() && entry(&loaded, id) == entry(next, id)
            }) =>
        {
            next.failover = loaded.failover;
            next.pricing = loaded.pricing;
        }
        Ok(_) => {
            tracing::warn!(
                "The new profile authorizes failover destinations the running providers were \
                 not built from; failover is off until restart"
            );
            next.failover = Default::default();
        }
        Err(error) => {
            tracing::warn!(%error, "Could not derive failover policy for the new profile; failover is off");
            next.failover = Default::default();
        }
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use crate::domain::models::failover::FailoverRouteConfig;
    use crate::domain::models::{AppConfig, ModelTarget, ProviderConfig};

    fn entry(id: &str, port: u16) -> ProviderConfig {
        serde_json::from_value(serde_json::json!({
            "provider_id": id, "model_id": "m", "api_key_env": "K",
            "kind": "openai-compatible", "base_url": format!("http://127.0.0.1:{port}/v1")
        }))
        .expect("a provider entry")
    }

    fn config_with_route(b_port: u16) -> AppConfig {
        let mut config = AppConfig::default();
        config.provider.insert("a".into(), entry("a", 1));
        config.provider.insert("b".into(), entry("b", b_port));
        config.failover.routes.push(FailoverRouteConfig {
            provider: "a".into(),
            model: "m".into(),
            alternatives: vec![ModelTarget::new("b", "m2")],
        });
        config
    }

    #[test]
    fn a_destination_the_new_profile_forbids_is_dropped_and_one_it_authorizes_is_adopted() {
        // Running config authorizes A -> B; the new profile authorizes nothing.
        let mut next = config_with_route(2);
        let mut loaded = next.clone();
        loaded.failover = Default::default();
        apply_trusted_policy(&mut next, Ok(loaded));
        assert!(
            next.failover.is_empty(),
            "B is unauthorized after the switch"
        );

        // The new profile authorizes A -> B against the same entries: adopted.
        let mut next = config_with_route(2);
        next.failover = Default::default();
        apply_trusted_policy(&mut next, Ok(config_with_route(2)));
        assert_eq!(next.failover.routes.len(), 1);

        // It names an entry the running router was not built from: refused.
        let mut next = config_with_route(2);
        apply_trusted_policy(&mut next, Ok(config_with_route(3)));
        assert!(next.failover.is_empty());

        // Switching from an uncapped to a capped profile applies the cap, which
        // both the foreground and the child routes read to drop alternatives.
        let mut next = config_with_route(2);
        assert!(next.budget.daily_limit_usd.is_none());
        let mut capped = config_with_route(2);
        capped.budget.daily_limit_usd = Some(5.0);
        apply_trusted_policy(&mut next, Ok(capped));
        assert_eq!(next.budget.daily_limit_usd, Some(5.0));
        let mut uncapped = config_with_route(2);
        uncapped.budget.daily_limit_usd = None;
        apply_trusted_policy(&mut next, Ok(uncapped));
        assert_eq!(next.budget.daily_limit_usd, None);

        // A profile that cannot be loaded leaves no failover.
        let mut next = config_with_route(2);
        apply_trusted_policy(&mut next, Err("unreadable".into()));
        assert!(next.failover.is_empty());
    }
}

async fn execute_warm_swap(
    diff: &PortDiff,
    agent_core: &AgentCore,
    compose_snapshot: &ComposeContext,
) -> Result<(), TransitionError> {
    match diff.port {
        PortDimension::Memory => {
            // Story 12.4 — acquire the exclusive write gate so no held-writer
            // (remember/store through the live slot) is in-flight during the swap.
            // Writers take shared read locks; this exclusive lock blocks until
            // every in-flight write finishes, preventing a write landing on the
            // soon-to-be-detached old adapter.
            let _write_gate = compose_snapshot.memory_write_gate.write().await;

            let old_arc = agent_core.memory.load_full();
            let state = old_arc.prepare_detach().await?;

            let new_adapter = crate::infrastructure::composition::build_memory(
                &diff.to_adapter,
                None,
                compose_snapshot,
            )
            .map_err(|e| TransitionError::PrepareFailed {
                port_type: "memory",
                adapter_id: diff.to_adapter.clone(),
                reason: e.to_string(),
            })?;

            // TODO Story 8.4-FU1: Merge and Selective policies currently fall through to CarryOver
            // until real (non-NoOp) memory/session adapters land in Epic 12+.
            let effective_state = match diff.policy {
                SwapPolicy::CarryOver | SwapPolicy::Merge | SwapPolicy::Selective => state,
                SwapPolicy::FreshStart => TransitionState::empty("memory"),
            };
            new_adapter.receive_state(effective_state).await?;
            agent_core.memory.store(Arc::new(new_adapter));
            let current = agent_core.memory.load_full();
            current.post_transition_verify().await?;
        }
        PortDimension::Session => {
            let old_arc = agent_core.session.load_full();
            let state = old_arc.prepare_detach().await?;

            let new_adapter = crate::infrastructure::composition::build_session(
                &diff.to_adapter,
                None,
                compose_snapshot,
            )
            .map_err(|e| TransitionError::PrepareFailed {
                port_type: "session",
                adapter_id: diff.to_adapter.clone(),
                reason: e.to_string(),
            })?;

            // TODO Story 8.4-FU1: Merge and Selective policies currently fall through to CarryOver
            // until real (non-NoOp) memory/session adapters land in Epic 12+.
            let effective_state = match diff.policy {
                SwapPolicy::CarryOver | SwapPolicy::Merge | SwapPolicy::Selective => state,
                SwapPolicy::FreshStart => TransitionState::empty("session"),
            };
            new_adapter.receive_state(effective_state).await?;
            agent_core.session.store(Arc::new(new_adapter));
            let current = agent_core.session.load_full();
            current.post_transition_verify().await?;
        }
        PortDimension::Tools => {
            let old_arc = agent_core.tools.load_full();
            let state = old_arc.prepare_detach().await?;

            let new_adapter = crate::infrastructure::composition::build_tools(
                &diff.to_adapter,
                None,
                compose_snapshot,
            )
            .map_err(|e| TransitionError::PrepareFailed {
                port_type: "tools",
                adapter_id: diff.to_adapter.clone(),
                reason: e.to_string(),
            })?;

            let effective_state = match diff.policy {
                SwapPolicy::CarryOver | SwapPolicy::Merge | SwapPolicy::Selective => state,
                SwapPolicy::FreshStart => TransitionState::empty("tools"),
            };
            new_adapter.receive_state(effective_state).await?;
            agent_core.tools.store(Arc::new(new_adapter));
            let current = agent_core.tools.load_full();
            current.post_transition_verify().await?;

            // P-8: Start MCP connections on the new composite adapter after profile switch
            #[cfg(feature = "mcp")]
            {
                use crate::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
                if let Some(composite) = current.as_any().downcast_ref::<CompositeToolsetAdapter>()
                {
                    composite.start_mcp_connections();
                }
            }
        }
        _ => {
            return Err(TransitionError::PrepareFailed {
                port_type: port_name(diff.port),
                adapter_id: diff.to_adapter.clone(),
                reason: format!("{:?} is not a Warm-tier port", diff.port),
            });
        }
    }
    Ok(())
}

async fn execute_cold_swap(
    diff: &PortDiff,
    agent_core: &AgentCore,
    compose_snapshot: &ComposeContext,
) -> Result<(), TransitionError> {
    match diff.port {
        PortDimension::Channels => {
            let old_arc = agent_core.channels.load_full();
            old_arc.shutdown_loop().await?;

            let new_adapter = crate::infrastructure::composition::build_channels(
                &diff.to_adapter,
                None,
                compose_snapshot,
            )
            .map_err(|e| TransitionError::RestartFailed {
                port_type: "channels",
                adapter_id: diff.to_adapter.clone(),
                reason: e.to_string(),
            })?;

            agent_core.channels.store(Arc::new(new_adapter));
            let current = agent_core.channels.load_full();
            current.start_loop().await?;
        }
        PortDimension::Scheduler => {
            let old_arc = agent_core.scheduler.load_full();
            old_arc.shutdown_loop().await?;

            let new_adapter = crate::infrastructure::composition::build_scheduler(
                &diff.to_adapter,
                None,
                compose_snapshot,
            )
            .map_err(|e| TransitionError::RestartFailed {
                port_type: "scheduler",
                adapter_id: diff.to_adapter.clone(),
                reason: e.to_string(),
            })?;

            agent_core.scheduler.store(Arc::new(new_adapter));
            let current = agent_core.scheduler.load_full();
            current.start_loop().await?;
        }
        _ => {
            return Err(TransitionError::RestartFailed {
                port_type: port_name(diff.port),
                adapter_id: diff.to_adapter.clone(),
                reason: format!("{:?} is not a Cold-tier port", diff.port),
            });
        }
    }
    Ok(())
}
