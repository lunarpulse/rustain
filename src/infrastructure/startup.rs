use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;

use crate::adapters::cli::commands::{
    AuthAction, Cli, CliParseFailure, Command, ConfigAction, DaemonAction, ParsedCli,
    ProfileAction, parse_cli_from,
};
use crate::adapters::cli::session::SessionAction;
use crate::adapters::filesystem::FileSystemStorage;
use crate::adapters::ledger::FileUsageLedger;
use crate::adapters::persona_adapter::PersonaAdapter;
use crate::adapters::plan_manager::PlanManager;
use crate::adapters::project_context_loader::ProjectContextLoader;
use crate::adapters::security_adapter::SecurityAdapter;
use crate::adapters::skill_activation::SkillActivator;
use crate::adapters::skill_registry::SkillRegistry;
use crate::adapters::toolset_adapter::ToolSetAdapter;
use crate::adapters::tui::terminal;
use crate::adapters::workspace_registry::FileWorkspaceRegistry;
use crate::domain::errors::ProviderError;
use crate::domain::events::AppEvent;
use crate::domain::models::NoticeLevel;
use crate::domain::models::{AutoApprovePolicy, PermissionMode, ProviderConfig, SandboxPolicy};
use crate::domain::ports::{
    ClipboardPort, PersonaPort, ProfileResolver, SecurityPort, StoragePort, StreamingProvider,
    ToolSetPort, WorkspaceRegistryReaderPort,
};
use crate::domain::services::plan_mode_injector::{DefaultPlanInjector, PlanModeInjector};
use crate::infrastructure::runtime::app_state::AppState;
use crate::infrastructure::runtime::event_loop;
use crate::infrastructure::{config, logging, paths, signals, standing_grants};

/// Error type for subcommand exits where output was already printed.
/// Carries the exit code so destructive/scriptable subcommands can return
/// distinct non-zero codes (Story 13.5b).
#[derive(Debug)]
pub struct SubcommandExit(pub i32);

impl SubcommandExit {
    /// Generic non-zero exit code used by most subcommand failures.
    pub const GENERIC: i32 = 1;
}

impl std::fmt::Display for SubcommandExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "subcommand exited with code {}", self.0)
    }
}

impl std::error::Error for SubcommandExit {}

/// Story 19.18d `A17` — the active profile's resolved A2A roster: the one
/// derivation both `--serve-a2a` roots (the daemon and standalone) hand the
/// listener, so `server.peerKeys` binds against the same peers in both. An
/// unresolved profile is an empty roster; a binding then refuses as `R1`,
/// naming the alias.
fn active_a2a_roster(
    profile: Option<crate::domain::models::profile::ResolvedProfile>,
) -> Vec<crate::domain::models::A2aPeerSpec> {
    profile.map(|profile| profile.a2a_peers).unwrap_or_default()
}

fn ensure_a2a_feature_enabled(
    peers: &[crate::domain::models::A2aPeerSpec],
    serve_requested: bool,
) -> Result<()> {
    #[cfg(feature = "a2a")]
    {
        let _ = (peers, serve_requested);
        Ok(())
    }
    #[cfg(not(feature = "a2a"))]
    {
        if peers.is_empty() && !serve_requested {
            Ok(())
        } else {
            anyhow::bail!(
                "A2A peers or serving are configured, but this build has the `a2a` feature disabled"
            )
        }
    }
}

fn ensure_p2p_feature_enabled(listen_requested: bool) -> Result<()> {
    #[cfg(feature = "p2p")]
    {
        let _ = listen_requested;
        Ok(())
    }
    #[cfg(not(feature = "p2p"))]
    {
        if listen_requested {
            anyhow::bail!(
                ".rustain/p2p.json enables the listener, but this build has the `p2p` feature disabled"
            )
        }
        Ok(())
    }
}

/// Decision-Core (Story 18.0 pattern): effect-free, value-returning.
///
/// Command intercepts run in source order, so a combination that both branches
/// would claim silently drops one of the two modes. Story 18.1a refused every
/// combination for exactly that reason. Story 18.1b makes ONE of them real:
/// `daemon` composes the A2A listener as a sibling task inside its own
/// lifecycle, so the pair is genuinely served, not silently halved. Every other
/// subcommand is still refused.
fn evaluate_serve_a2a_combination(
    serve_requested: bool,
    subcommand: Option<&Command>,
) -> Result<()> {
    if !serve_requested {
        return Ok(());
    }
    match subcommand {
        None
        | Some(Command::Daemon {
            action: DaemonAction::Start { .. } | DaemonAction::Run,
        }) => Ok(()),
        Some(_) => anyhow::bail!(
            "--serve-a2a can run standalone or combined with `rustain daemon`, but not with \
             this subcommand: the command intercepts run in source order, so one of the two \
             modes would be silently discarded"
        ),
    }
}

#[cfg(test)]
mod a2a_feature_tests {
    use super::ensure_a2a_feature_enabled;
    use crate::domain::models::{A2aPeerSource, A2aPeerSpec, RedactedUrl};

    fn configured_peer() -> A2aPeerSpec {
        A2aPeerSpec::new(
            "peer",
            RedactedUrl::from("https://peer.example"),
            A2aPeerSource::Workspace,
        )
    }

    #[test]
    fn configured_peer_matches_the_compile_time_feature_policy() {
        let peer = configured_peer();
        let result = ensure_a2a_feature_enabled(std::slice::from_ref(&peer), false);
        #[cfg(feature = "a2a")]
        assert!(result.is_ok());
        #[cfg(not(feature = "a2a"))]
        assert!(
            result
                .expect_err("feature-off A2A config must fail loud")
                .to_string()
                .contains("feature disabled")
        );
        assert!(ensure_a2a_feature_enabled(&[], false).is_ok());
        let serve_result = ensure_a2a_feature_enabled(&[], true);
        #[cfg(feature = "a2a")]
        assert!(serve_result.is_ok());
        #[cfg(not(feature = "a2a"))]
        assert!(serve_result.is_err());
    }

    #[test]
    fn serve_a2a_pairs_with_daemon_and_refuses_to_shadow_anything_else() {
        use super::{Command, evaluate_serve_a2a_combination};
        use crate::adapters::cli::commands::DaemonAction;

        let start = Command::Daemon {
            action: DaemonAction::Start { foreground: true },
        };
        let run = Command::Daemon {
            action: DaemonAction::Run,
        };
        assert!(evaluate_serve_a2a_combination(false, None).is_ok());
        assert!(evaluate_serve_a2a_combination(true, None).is_ok());
        assert!(evaluate_serve_a2a_combination(false, Some(&start)).is_ok());
        // These are the only daemon actions that compose the sibling listener.
        assert!(evaluate_serve_a2a_combination(true, Some(&start)).is_ok());
        assert!(evaluate_serve_a2a_combination(true, Some(&run)).is_ok());
        for action in [
            DaemonAction::Stop,
            DaemonAction::Status { json: false },
            DaemonAction::Attach { plain: false },
            DaemonAction::Install {
                print: false,
                system: false,
            },
            DaemonAction::Uninstall { system: false },
        ] {
            let daemon = Command::Daemon { action };
            assert!(
                evaluate_serve_a2a_combination(true, Some(&daemon))
                    .expect_err("a daemon action that does not start the listener must fail loud")
                    .to_string()
                    .contains("not with this subcommand")
            );
        }
        assert!(
            evaluate_serve_a2a_combination(true, Some(&Command::Init))
                .expect_err("a combination that drops one mode must fail loud")
                .to_string()
                .contains("not with this subcommand")
        );
    }
}

/// Writable standalone-TUI startup on the sessions store, in the order D-24 B fixes: reclaim
/// abandoned write scratch first, then recover interrupted rewind transactions, both before
/// any session is restored or saved (`--new` is a real writer too, so it also runs this).
pub(crate) async fn recover_sessions_store(storage: &dyn StoragePort) {
    storage.sweep_session_scratch().await;
    // DF-109 (AC3): reconcile rewind transactions interrupted by a crash, so recovered
    // conversations are consistent when session restoration loads them.
    if let Err(e) = storage.reconcile_pending_txns().await {
        tracing::warn!("Failed to reconcile pending rewind transactions: {}", e);
    }
}

#[cfg(test)]
mod d24b_recovery_order_tests {
    use super::recover_sessions_store;
    use crate::adapters::filesystem::FileSystemStorage;
    use crate::domain::errors::StorageError;
    use crate::domain::ports::StoragePort;
    use parking_lot::Mutex;

    struct Order(Mutex<Vec<&'static str>>);

    #[async_trait::async_trait]
    impl StoragePort for Order {
        async fn save_conversation(
            &self,
            _: &crate::domain::models::Conversation,
        ) -> Result<(), StorageError> {
            Ok(())
        }
        async fn load_conversation(
            &self,
            _: &str,
        ) -> Result<Option<crate::domain::models::Conversation>, StorageError> {
            Ok(None)
        }
        async fn list_conversations(
            &self,
        ) -> Result<Vec<crate::domain::models::ConversationSummary>, StorageError> {
            Ok(Vec::new())
        }
        async fn read_snapshot(
            &self,
            _: &str,
            _: crate::domain::models::checkpoint::CheckpointId,
            _: &std::path::Path,
        ) -> Result<Option<Vec<u8>>, StorageError> {
            Ok(None)
        }
        async fn sweep_session_scratch(&self) {
            self.0.lock().push("sweep");
        }
        async fn reconcile_pending_txns(&self) -> Result<(), StorageError> {
            self.0.lock().push("reconcile");
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_scratch_sweep_runs_before_rewind_recovery() {
        let order = Order(Mutex::new(Vec::new()));
        recover_sessions_store(&order).await;
        assert_eq!(*order.0.lock(), ["sweep", "reconcile"]);
    }

    #[tokio::test]
    async fn the_real_store_loses_its_orphan_at_standalone_startup() {
        let dir = tempfile::TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(sessions.join("s1")).unwrap();
        let root_orphan = sessions.join(".rustain-424242-1.tmp");
        let dir_orphan = sessions.join("s1").join(".rustain-424242-2.tmp");
        std::fs::write(&root_orphan, b"abandoned").unwrap();
        std::fs::write(&dir_orphan, b"abandoned").unwrap();
        recover_sessions_store(&FileSystemStorage::new(sessions)).await;
        assert!(!root_orphan.exists() && !dir_orphan.exists());
    }
}

/// Ordered startup sequence.
/// 1. Parse CLI args
/// 2. Initialize logging (so config warnings are captured)
/// 3. Load config
/// 4. Install panic hook
/// 5. Construct provider
/// 6. Setup terminal
/// 7. Enter event loop
/// Whether `command` serves or stays connected rather than printing and ending. `ask` and
/// `try` set the signal aside themselves.
fn keeps_running(command: Option<&Command>) -> bool {
    matches!(
        command,
        None | Some(
            Command::Daemon {
                action: DaemonAction::Start { .. }
                    | DaemonAction::Run
                    | DaemonAction::Attach { .. },
            } | Command::Acp { .. }
                | Command::Relay { .. }
                | Command::Pair { .. }
        )
    )
}

pub async fn run() -> Result<()> {
    // Story 13.7 AC1 — install the startup panic hook BEFORE everything else
    // (even CLI parsing) so any panic during arg parsing, logging init, `-c`
    // override parsing, or config loading is captured to ~/.rustain/panic.log
    // with a user-friendly stderr message. The TUI hook (install_panic_hook)
    // installs later (~line 245) and superseds this one via AtomicBool.
    signals::install_startup_panic_hook();
    // 1. Parse CLI args — augment with rich long_version (FR109)
    // Early protected path: an `export` or `--record-local-traces` argument
    // error prints one fixed usage (no argument echoed) and exits 2 before
    // logging, config, directories or any provider. Help/version are normal.
    let ParsedCli {
        cli,
        record_local_traces,
        pair_local_run,
        pair_local_ca_fd,
        try_view,
        try_mode,
    } = {
        // Leak the version string to get a 'static str required by clap's API.
        // This runs once at startup; the allocation is intentionally permanent.
        let long_ver: &'static str =
            Box::leak(crate::infrastructure::build_info::long_version().into_boxed_str());
        match parse_cli_from(std::env::args_os(), long_ver) {
            Ok(parsed) => parsed,
            Err(CliParseFailure::Clap(e)) => e.exit(),
            Err(CliParseFailure::Usage(text)) => {
                eprintln!("{text}");
                std::process::exit(2);
            }
        }
    };

    // `main` lets a closed pipe end a command that only prints. One that keeps running holds
    // sockets and child pipes, where the same signal would end it because someone else went
    // away: there the write must come back as an error.
    if keeps_running(cli.command.as_ref()) {
        signals::ignore_sigpipe();
    }

    // Story 24.4 — `session work-record verify` is an offline check of one named file: it
    // dispatches immediately after parsing, before logging (which creates the data directory
    // and the day's log), configuration or profile selection, any directory, store or key.
    // The effect-free `--serve-a2a` combination check comes first: `verify` is not a serve mode.
    evaluate_serve_a2a_combination(cli.serve_a2a.is_some(), cli.command.as_ref())?;
    if let Some(Command::Session {
        action:
            SessionAction::WorkRecord {
                action:
                    Some(crate::adapters::cli::session::WorkRecordAction::Verify {
                        file,
                        expect_peer,
                        json,
                    }),
                ..
            },
    }) = &cli.command
    {
        // The offline check returns before the pairing-run join below, so the two
        // local-run flags would be silently ignored. Refuse the combination here,
        // without contacting any supervisor.
        if pair_local_run.is_some() || pair_local_ca_fd.is_some() {
            eprintln!(
                "rustain: --pair-local-run and --pair-local-ca-fd do not apply to \
                 `session work-record verify`, which is an offline check"
            );
            return Err(SubcommandExit(2).into());
        }
        let code = crate::adapters::cli::session::work_receipt::run_verify(
            file,
            expect_peer.as_deref(),
            *json,
            &mut std::io::stdout(),
        );
        return if code == 0 {
            Ok(())
        } else {
            Err(SubcommandExit(code).into())
        };
    }

    // Story 26.2 (ADR-26-2-01 Amendment 1) — the two local-run flags are checked
    // against the live supervisor here, before logging, config or any network
    // I/O, so no client is ever built on trust that was not confirmed.
    if let Err(message) = crate::adapters::cli::relay::pair_cli::join_local_run(
        pair_local_run.as_deref(),
        pair_local_ca_fd,
        cli.command.as_ref(),
    ) {
        eprintln!("rustain: {message}");
        return Err(SubcommandExit(2).into());
    }

    // Story 27.1 — `sessions list` reads the account's live-session directory only: it
    // dispatches before logging, configuration, profile selection and any provider, and
    // creates nothing.
    if let Some(Command::Sessions { action }) = &cli.command {
        let crate::adapters::cli::sessions::SessionsAction::List { json } = action;
        let code = crate::adapters::cli::sessions::run_list(
            *json,
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        )
        .await;
        return if code == 0 {
            Ok(())
        } else {
            Err(SubcommandExit(code).into())
        };
    }

    // Story 23.8 AC4 — `export` dispatches before logging, config, paths,
    // provider or UI setup, and never records.
    if let Some(Command::Export {
        session_id,
        file,
        otlp_endpoint,
    }) = cli.command
    {
        return dispatch_export(session_id, file, otlp_endpoint).await;
    }

    // `try --hq|--srv|--pane NAME` shows a pane of a live run, read-only: no logging,
    // configuration, provider or key, and it writes nothing. The sentences live in
    // `adapters::try_pack`.
    if let (Some(Command::Try { .. }), Some(pane)) = (&cli.command, &try_view) {
        return match crate::adapters::try_pack::view(pane).await {
            Ok(()) => Ok(()),
            Err(sentence) => {
                eprintln!("{sentence}");
                Err(SubcommandExit(2).into())
            }
        };
    }

    // `try` without `--room` plays the control-centre pack (or, with `--mode live`, prints
    // its by-hand pages): no logging, config, provider or key of the operator's. Like the
    // relay arm it carries no string literal; the sentences live in `adapters::try_pack`.
    if let Some(Command::Try {
        room: false, scene, ..
    }) = &cli.command
    {
        let mode = try_mode.unwrap_or(crate::adapters::try_pack::TryMode::Replay);
        return match crate::adapters::try_pack::try_pack(*scene, mode).await {
            0 => Ok(()),
            code => Err(SubcommandExit(code).into()),
        };
    }

    // `try --room --playbook` prints an embedded page; `try --room` replays the room scenes
    // on this machine. Neither reads logging, config, provider or key of the operator's.
    if let Some(Command::Try {
        room,
        scene,
        playbook,
        states,
    }) = &cli.command
    {
        if *room && *states {
            return match crate::adapters::try_pack::try_room_states().await {
                0 => Ok(()),
                code => Err(SubcommandExit(code).into()),
            };
        }
        if *room && !*playbook {
            return match crate::adapters::try_pack::try_room_run(*scene).await {
                0 => Ok(()),
                code => Err(SubcommandExit(code).into()),
            };
        }
        return match crate::adapters::try_pack::try_room(*room, *scene) {
            Ok(page) => {
                print!("{page}");
                Ok(())
            }
            Err(refusal) => {
                eprintln!("{refusal}");
                Err(SubcommandExit(2).into())
            }
        };
    }

    // 2. Initialize logging BEFORE config load so parse warnings are captured
    let _log_guard = logging::init(cli.log_level.as_deref().unwrap_or("info"))?;
    tracing::info!("Starting rustain...");

    let cli_config_overrides = if cli.config_override.is_empty() {
        None
    } else {
        match config::parse_config_overrides(&cli.config_override) {
            Ok(value) => Some(value),
            Err(e) => {
                eprintln!("{e}");
                return Err(anyhow::anyhow!("Invalid -c override: {e}"));
            }
        }
    };

    // Story 8.1 AC-10 — capture CLI snapshot for config reload handler
    let cli_snapshot = Cli {
        log_level: cli.log_level.clone(),
        command: None,
        new: cli.new,
        session: cli.session.clone(),
        snapshot_retention: cli.snapshot_retention,
        config_file: cli.config_file.clone(),
        model: cli.model.clone(),
        config_override: cli.config_override.clone(),
        profile: cli.profile.clone(),
        persona: cli.persona.clone(),
        memory: cli.memory.clone(),
        session_adapter: cli.session_adapter.clone(),
        tools: cli.tools.clone(),
        channels: cli.channels.clone(),
        scheduler: cli.scheduler.clone(),
        context: cli.context.clone(),
        tool_exposure: cli.tool_exposure.clone(),
        skill_exposure: cli.skill_exposure.clone(),
        sandbox_adapter: cli.sandbox_adapter.clone(),
        serve_a2a: cli.serve_a2a.clone(),
    };

    // Story 18.1a — refuse an unserveable combination BEFORE any command
    // intercept runs. Placed here because the intercepts return in source order,
    // so a check sited next to the serve intercept would already have been
    // skipped by the daemon branch above it. Story 18.1b permits `daemon`.
    evaluate_serve_a2a_combination(cli.serve_a2a.is_some(), cli.command.as_ref())?;

    // 3. Load config — two-pass for story 8.2 chicken-and-egg resolution (AC-15).
    //
    // Pass 1: bootstrap config with NoopProfileResolver to discover active_profile name
    let noop = crate::adapters::profile_resolver::noop::NoopProfileResolver;
    let config_snapshot = exit_on_exposed_source(config::ConfigSnapshot::capture(&cli))?;
    let bootstrap_config =
        exit_on_exposed_source(config_snapshot.load(&cli, &noop, cli_config_overrides.as_ref()))?;

    // Resolve effective active profile name (CLI > env > config > default "coding")
    let config_dir = paths::config_dir().unwrap_or_else(|_| std::path::PathBuf::from(".rustain"));
    let profiles_dir = config_dir.join("profiles");

    // Only operator sources choose a profile (an untrusted `active_profile` is dropped).
    let effective_name =
        crate::infrastructure::profile_resolution::effective_profile_name(&cli, &bootstrap_config);
    let operator_named =
        effective_name != crate::domain::models::AppConfig::default().active_profile;

    // Pass 2: construct TomlProfileResolver, load full config with profile overrides at layer 6
    //
    // Story C-12 (AC1): `init` reads the profile as data, so a channel adapter
    // whose feature is not compiled in does not abort it before dispatch (its
    // channel step can skip or keep it). Every other command, the daemon
    // included, still fails closed on that selection below.
    type ResolveFn = fn(
        &str,
        std::path::PathBuf,
    ) -> Result<
        crate::adapters::profile_resolver::toml_resolver::TomlProfileResolver,
        crate::domain::errors::ProfileError,
    >;
    let resolve: ResolveFn = if matches!(cli.command, Some(Command::Init)) {
        crate::adapters::profile_resolver::toml_resolver::TomlProfileResolver::new_for_init
    } else {
        crate::adapters::profile_resolver::toml_resolver::TomlProfileResolver::new
    };
    let (mut toml_resolver, startup_notices): (
        crate::adapters::profile_resolver::toml_resolver::TomlProfileResolver,
        Vec<String>,
    ) = match resolve(&effective_name, profiles_dir.clone()) {
        Ok(r) => (r, Vec::new()),
        Err(crate::domain::errors::ProfileError::ProfileNotFound { .. })
            if operator_named && !matches!(cli.command, Some(Command::Init)) =>
        {
            // (`init` reads the profile as data and keeps its own fallback.)
            // An operator-named profile that is missing is never replaced: its claims are
            // unknown, so falling back would let a bundled provider stand in for them.
            eprintln!(
                "The profile selected by your configuration was not found; refusing to fall \
                 back to the default profile."
            );
            std::process::exit(2);
        }
        Err(crate::domain::errors::ProfileError::ProfileNotFound {
            name,
            search_paths: _,
        }) => {
            // AC-6 fallback: profile not found -> fall back to coding + emit warning
            tracing::warn!("Profile '{}' not found; falling back to 'coding'", name);
            let fallback = match resolve("coding", profiles_dir.clone()) {
                Ok(r) => r,
                Err(fallback_err) => {
                    tracing::error!("Critical: coding profile fallback failed: {}", fallback_err);
                    eprintln!(
                        "Critical: built-in 'coding' profile failed to load: {}",
                        fallback_err
                    );
                    std::process::exit(2);
                }
            };
            let notices = vec![format!(
                "Profile '{}' not found in any search path; falling back to 'coding'",
                name
            )];
            (fallback, notices)
        }
        Err(e) => {
            // AC-8: ALL OTHER validation errors are FATAL at startup
            eprintln!("Profile load failed: {}", e);
            std::process::exit(2);
        }
    };

    let app_config = exit_on_exposed_source(config_snapshot.load(
        &cli,
        &toml_resolver,
        cli_config_overrides.as_ref(),
    ))?;

    // Story 9.4 — validate tools.exposure BEFORE AgentCore composition
    if let Err(e) = validate_tools_exposure(&app_config.tools.exposure) {
        eprintln!("Config validation failed: {}", e);
        std::process::exit(1);
    }

    // Story 9.6 — validate skill_exposure.kind BEFORE AgentCore composition
    if let Err(e) = validate_skill_exposure(&app_config.skill_exposure.kind) {
        eprintln!("Config validation failed: {}", e);
        std::process::exit(1);
    }

    // Story 9.5 — validate sandbox.adapter BEFORE AgentCore composition
    if let Err(e) = validate_sandbox_adapter(&app_config.sandbox.adapter) {
        eprintln!("Config validation failed: {}", e);
        std::process::exit(1);
    }

    // Story 11.6 — validate assembler.strategy BEFORE AgentCore composition
    if let Err(e) = validate_assembler_strategy(&app_config.assembler.strategy) {
        eprintln!("Config validation failed: {}", e);
        std::process::exit(1);
    }

    // Story 9.7 — validate [search] config (on/off per ADR-09-02)
    #[cfg(feature = "meta-search")]
    if let Err(e) = app_config.search.validate() {
        eprintln!("Config validation failed: {}", e);
        std::process::exit(1);
    }

    // Accumulate any profile-related notices for post-EventBus flush
    let mut accumulated_notices: Vec<String> = startup_notices;

    // Story 9.9 (AC2 / A17): a whole-file MCP config failure is LOUD and
    // NON-FATAL. `accumulated_notices` is emitted below through
    // `event_bus.emit_domain(AppEvent::SystemNotice { level: Warning, .. })`,
    // which reaches a `FeedbackBlock` in the TUI — unlike the `tracing::warn!`
    // this replaced, which only ever reached `~/.rustain/rustain.log`.
    accumulated_notices.extend(toml_resolver.take_mcp_config_notices());

    // AC-10: preview warning notice (once per process lifetime)
    if let Some(preview_name) = toml_resolver.take_preview_warning() {
        accumulated_notices.push(preview_profile_notice(preview_name));
    }

    // AC-10: warn if custom (non-built-in) profile sets preview=true
    {
        use crate::domain::ports::ProfileResolver;
        if let Some(resolved) = toml_resolver.resolve_active() {
            if resolved.preview
                && !crate::adapters::profile_resolver::embedded::embedded_names()
                    .contains(&resolved.name.as_str())
            {
                accumulated_notices.push(format!(
                    "Profile '{}' sets preview=true but is not a built-in profile. The preview flag is intended for built-in profiles only.",
                    resolved.name
                ));
            }
        }
    }

    // Wrap resolver for hot-swap (Story 8.4 — profile switching) per Gate 1.5
    let profile_resolver_arc: Arc<dyn crate::domain::ports::ProfileResolver> =
        Arc::new(toml_resolver);
    let profile_resolver_swap: Arc<
        arc_swap::ArcSwap<Arc<dyn crate::domain::ports::ProfileResolver>>,
    > = Arc::new(arc_swap::ArcSwap::from_pointee(
        profile_resolver_arc.clone(),
    ));

    // 4. Install panic hook
    signals::install_panic_hook();

    // 4a. Intercept init/doctor/migrate subcommands BEFORE provider construction and terminal setup
    if let Some(Command::Init) = cli.command {
        // The sign-in step lists what `auth login` and the TUI then use.
        let reload = || {
            config::try_load_with_config_overrides(
                &cli,
                &*profile_resolver_arc,
                cli_config_overrides.as_ref(),
            )
        };
        // Story C-12 (AC2): the channel step's requested profile is startup's
        // name (`--profile` → `RUSTAIN_PROFILE` → stored `active_profile` →
        // `coding`), taken before init writes anything — never the `coding`
        // fallback a missing name resolved to above.
        // The channel step reads profiles as data, leniently; signing in serves a
        // session, so the selected (or default) profile must resolve STRICTLY first.
        let sign_in_allowed =
            crate::adapters::profile_resolver::toml_resolver::TomlProfileResolver::resolves_strictly(
                &effective_name,
                profiles_dir.clone(),
            );
        return match crate::adapters::cli::init::run_init(&effective_name, sign_in_allowed, &reload)
            .await
        {
            Err(error) if error.to_string() == crate::adapters::cli::init::PROFILE_UNRESOLVED => {
                eprintln!("{error}");
                std::process::exit(2);
            }
            other => other,
        };
    }
    // Story 13.3b — Completions subcommand intercept. Sync (no .await), no provider needed.
    if let Some(Command::Completions { shell, bin_name }) = cli.command {
        return crate::adapters::cli::completions::run_completions(shell, bin_name).map_err(|e| {
            // Surface the error to the user on stderr; main.rs suppresses
            // SubcommandExit errors, so logging alone would hide the message.
            eprintln!("{e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    // Story 13.4a/13.4b/13.4c — Auth subcommand intercept. Runs before provider
    // construction and terminal setup. All auth subcommands are read-only/offline-safe
    // except `auth login` which validates via an ad hoc candidate adapter.
    if let Some(Command::Auth { action }) = &cli.command {
        match action {
            AuthAction::Login {
                provider,
                method,
                json,
            } => {
                let store: Arc<dyn crate::domain::ports::AuthStorePort> =
                    Arc::new(crate::adapters::auth_store::FileAuthStore::new());
                let result = crate::adapters::cli::auth::login::login_and_rediscover(
                    provider,
                    *method,
                    *json,
                    &store,
                    &app_config,
                )
                .await;
                return result.map_err(|error| {
                    tracing::error!("Auth login subcommand failed: {error}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
            AuthAction::Status { json } => {
                let store: Arc<dyn crate::domain::ports::AuthStorePort> =
                    Arc::new(crate::adapters::auth_store::FileAuthStore::new());
                return crate::adapters::cli::auth::status::run_auth_status(
                    *json,
                    &store,
                    &app_config,
                )
                .await
                .map_err(|e| {
                    tracing::error!("Auth status subcommand failed: {e}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
            AuthAction::List { json } => {
                let store: Arc<dyn crate::domain::ports::AuthStorePort> =
                    Arc::new(crate::adapters::auth_store::FileAuthStore::new());
                return crate::adapters::cli::auth::list::run_auth_list(*json, &app_config, &store)
                    .await
                    .map_err(|e| {
                        tracing::error!("Auth list subcommand failed: {e}");
                        SubcommandExit(SubcommandExit::GENERIC).into()
                    });
            }
            AuthAction::Logout {
                provider,
                id: None,
                json,
            } => {
                let store: Arc<dyn crate::domain::ports::AuthStorePort> =
                    Arc::new(crate::adapters::auth_store::FileAuthStore::new());
                return crate::adapters::cli::auth::logout::run_auth_logout(
                    provider, *json, &store,
                )
                .await
                .map_err(|e| {
                    eprintln!("Auth logout failed: {e}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
            // Per-account changes print their own errors and the discovery line.
            AuthAction::Logout {
                provider,
                id: Some(id),
                json,
            } => {
                let store: Arc<dyn crate::domain::ports::AuthStorePort> =
                    Arc::new(crate::adapters::auth_store::FileAuthStore::new());
                let before = store.snapshot().await.unwrap_or_default();
                crate::adapters::cli::auth::logout::run_auth_logout_row(
                    provider,
                    *id,
                    *json,
                    &store,
                    &app_config,
                )
                .await
                .map_err(|_| SubcommandExit(SubcommandExit::GENERIC))?;
                crate::adapters::cli::auth::rediscover(provider, &app_config, &before).await;
                return Ok(());
            }
            AuthAction::Use { provider, id, json } => {
                let store: Arc<dyn crate::domain::ports::AuthStorePort> =
                    Arc::new(crate::adapters::auth_store::FileAuthStore::new());
                let before = store.snapshot().await.unwrap_or_default();
                crate::adapters::cli::auth::use_account::run_auth_use(
                    provider,
                    *id,
                    *json,
                    &store,
                    &app_config,
                )
                .await
                .map_err(|_| SubcommandExit(SubcommandExit::GENERIC))?;
                crate::adapters::cli::auth::rediscover(provider, &app_config, &before).await;
                return Ok(());
            }
            AuthAction::Accounts { provider, json } => {
                let store: Arc<dyn crate::domain::ports::AuthStorePort> =
                    Arc::new(crate::adapters::auth_store::FileAuthStore::new());
                return crate::adapters::cli::auth::accounts::run_auth_accounts(
                    provider.as_deref(),
                    *json,
                    &store,
                    &app_config,
                )
                .await
                .map_err(|e| {
                    eprintln!("Auth accounts failed: {e}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
        }
    }
    // Story 13.5a / 13.5b — Session subcommand intercept. Runs before provider
    // construction and terminal setup. `session list` is read-only, offline-safe,
    // and non-billable. `session delete` is the first irreversible, scriptable
    // destructive operation; it carries distinct exit codes.
    if let Some(Command::Session { action }) = &cli.command {
        match action {
            SessionAction::UpgradeStore { ack_offline } => {
                use crate::domain::ports::WorkspaceRegistrarPort as _;
                use crate::infrastructure::session_store::SessionStoreAddress;

                anyhow::ensure!(
                    *ack_offline,
                    "stop all session writers and pass --ack-offline"
                );
                let address = SessionStoreAddress::resolve(&paths::workspace_dir()?)?;
                anyhow::ensure!(
                    !crate::adapters::daemon::has_live_workspace_writer(address.workspace()),
                    "stop the workspace daemon and any auto-restart before upgrading the session store"
                );
                let sandbox = crate::infrastructure::sandbox::resolve_sandbox(
                    &app_config,
                    address.workspace(),
                    PermissionMode::Normal,
                    &crate::infrastructure::sandbox::SandboxProbe::detect(),
                )?;
                sandbox.verify_session_store(&address, address.workspace())?;
                let target = address.upgrade_quiescent(&sandbox.session.scope.writable_roots)?;
                if let Err(error) = FileWorkspaceRegistry::new()?
                    .note_workspace(address.workspace())
                    .await
                {
                    tracing::warn!(%error, "could not update workspace registry after session store activation");
                }
                println!("Session store active at {}", target.display());
                return Ok(());
            }
            SessionAction::WorkRecord {
                session,
                task,
                json,
                action,
            } => {
                let workspace = paths::workspace_dir()?;
                let exporting = matches!(
                    action,
                    Some(crate::adapters::cli::session::WorkRecordAction::Export { .. })
                );
                // An export reports a store that cannot be opened in fixed words: the lookup
                // error can name an entry of the store, which an export must not forward.
                let opened =
                    crate::infrastructure::session_store::SessionStoreAddress::resolve(&workspace)
                        .and_then(|address| address.readable_sessions().map(|dir| (address, dir)));
                let (address, sessions_dir) = match opened {
                    Ok(opened) => opened,
                    Err(_) if exporting => {
                        eprintln!(
                            "Work record export failed: the session store could not be opened; nothing was exported"
                        );
                        return Err(SubcommandExit(SubcommandExit::GENERIC).into());
                    }
                    Err(error) => return Err(error),
                };
                let storage = FileSystemStorage::with_workspace_root(sessions_dir, workspace);
                let mut stdout = std::io::stdout();
                if let Some(crate::adapters::cli::session::WorkRecordAction::Export {
                    session,
                    task,
                    output,
                }) = action
                {
                    return crate::adapters::cli::session::work_receipt::run_export(
                        session,
                        task,
                        output,
                        &storage,
                        &paths::data_dir()?,
                        address.namespace(),
                        &mut stdout,
                    )
                    .await
                    .map_err(|e| {
                        eprintln!("Work record export failed: {e:#}");
                        SubcommandExit(SubcommandExit::GENERIC).into()
                    });
                }
                let Some(session) = session else {
                    // Unreachable: clap requires a session unless a subcommand is given.
                    return Err(SubcommandExit(2).into());
                };
                return crate::adapters::cli::session::work_record::run_session_work_record(
                    session,
                    task.as_deref(),
                    *json,
                    &storage,
                    &mut stdout,
                )
                .await
                .map_err(|e| {
                    eprintln!("Work record failed: {e:#}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
            SessionAction::List { json, all } => {
                let workspace = paths::workspace_dir()?;
                let address =
                    crate::infrastructure::session_store::SessionStoreAddress::resolve(&workspace)?;
                let sessions_dir = address.readable_sessions()?;
                let storage: Arc<dyn StoragePort> = Arc::new(
                    FileSystemStorage::with_workspace_root(sessions_dir, workspace.clone()),
                );
                let reader: Arc<dyn WorkspaceRegistryReaderPort> =
                    Arc::new(FileWorkspaceRegistry::new()?);
                return crate::adapters::cli::session::list::run_session_list(
                    *json, *all, &workspace, &storage, &reader,
                )
                .await
                .map_err(|e| {
                    tracing::error!("Session list subcommand failed: {e}");
                    eprintln!("Session list failed: {e:#}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
            SessionAction::Delete {
                id,
                all,
                all_workspaces,
                workspace,
                force,
                dry_run,
                json,
            } => {
                use std::io::IsTerminal;
                let workspace_root = paths::workspace_dir()?;
                let storage_for =
                    |ws: &std::path::Path| -> Result<(Arc<dyn StoragePort>, PathBuf)> {
                        let address =
                            crate::infrastructure::session_store::SessionStoreAddress::resolve(ws)?;
                        let path = address.readable_sessions()?;
                        Ok((
                            Arc::new(FileSystemStorage::with_workspace_root(
                                path.clone(),
                                address.workspace().to_path_buf(),
                            )),
                            path,
                        ))
                    };
                let verify_write = |ws: &std::path::Path, root: &std::path::Path| -> Result<()> {
                    use crate::infrastructure::sandbox::{SandboxProbe, resolve_sandbox};
                    let address =
                        crate::infrastructure::session_store::SessionStoreAddress::resolve(ws)?;
                    anyhow::ensure!(
                        address.readable_sessions()? == root,
                        "workspace session store changed since delete selection"
                    );
                    let target_config = config::ConfigSnapshot::capture_workspace(
                        &cli,
                        address.workspace().into(),
                    )?
                    .load(
                        &cli,
                        profile_resolver_arc.as_ref(),
                        cli_config_overrides.as_ref(),
                    )?;
                    let sandbox = resolve_sandbox(
                        &target_config,
                        address.workspace(),
                        PermissionMode::Normal,
                        &SandboxProbe::detect(),
                    )?;
                    sandbox.verify_session_store(&address, address.workspace())
                };
                let reader: Arc<dyn WorkspaceRegistryReaderPort> =
                    Arc::new(FileWorkspaceRegistry::new()?);
                let holder = crate::adapters::daemon::session_holder::DaemonSessionHolder;
                let stdin = std::io::stdin();
                let mut stdin_lock = stdin.lock();
                let mut stdout = std::io::stdout();
                let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
                return crate::adapters::cli::session::delete::run_session_delete(
                    id.clone(),
                    *all,
                    *all_workspaces,
                    workspace.clone(),
                    *force,
                    *dry_run,
                    *json,
                    &workspace_root,
                    storage_for,
                    verify_write,
                    &holder,
                    &*reader,
                    is_tty,
                    &mut stdin_lock,
                    &mut stdout,
                )
                .await
                .map_err(|e| {
                    tracing::error!("Session delete subcommand failed: {e}");
                    if e.downcast_ref::<SubcommandExit>().is_some() {
                        e
                    } else {
                        eprintln!("Session delete failed: {e:#}");
                        SubcommandExit(SubcommandExit::GENERIC).into()
                    }
                });
            }
        }
    }

    // Story 18.4b (AC2/AC3/AC5/AC6) — the `rustain peer` verbs. Intercepted
    // here, BEFORE provider construction, for the same reason `team log` is:
    // reading and writing a local transport allowlist is offline-safe and
    // non-billable. All logic lives in `peer_bridge`, so this stays a dispatch.
    if let Some(Command::Peer { action }) = &cli.command {
        return crate::infrastructure::runtime::peer_bridge::run_cli(action)
            .await
            .map_err(|e| {
                eprintln!("rustain: peer command failed: {e}");
                SubcommandExit(SubcommandExit::GENERIC).into()
            });
    }

    // Story 18.4c-b (AC2/AC3/AC5/AC6) — the `rustain relay serve` verb.
    // Intercepted here, BEFORE provider construction, for the same reason the
    // `peer` verbs are: running a relay is a network role, not a model call, and
    // `--print-service-unit` is pure text.
    //
    // ⛔ This arm carries NO string literal, deliberately. An `if let` arm is not
    // a function, so `function_source` has no `fn <name>(` needle for it and a
    // message written here could not be added to the wording ceiling's
    // hand-named list — it would be operator copy covered by nothing. Every
    // relay string lives in `adapters::cli::relay::serve`, which the ceiling
    // scans whole-file, and `the_relay_dispatch_arm_carries_no_operator_copy`
    // holds this line.
    if let Some(Command::Relay { action }) = &cli.command {
        return crate::adapters::cli::relay::run_cli(action).await;
    }

    // Story 26.2 — `rustain pair`: the server's half of first contact. Before
    // provider construction, like `peer`: it is a transport act, not a model call.
    if let Some(Command::Pair { id }) = &cli.command {
        let code = crate::adapters::cli::pair::run(*id).await;
        return if code == 0 {
            Ok(())
        } else {
            Err(SubcommandExit(code).into())
        };
    }

    // Team verbs run before provider construction; send delegates to the daemon.
    if let Some(Command::Team { action }) = &cli.command {
        use crate::adapters::cli::team::TeamAction;
        use crate::infrastructure::runtime::transparency_bridge::{
            load_team_status_at, revoke_sender_consent_at,
        };
        use std::io::Write;
        match action {
            TeamAction::Send(args) => {
                let request = args.parse().map_err(|error| {
                    eprintln!("rustain: team send failed: {error}");
                    anyhow::Error::from(SubcommandExit(2))
                })?;
                let workspace = paths::workspace_dir()?;
                #[cfg(unix)]
                let result = crate::infrastructure::runtime::team_send_cli::run_cli_team_send(
                    &workspace,
                    request,
                    &mut std::io::stdout(),
                )
                .await;
                #[cfg(not(unix))]
                let result: anyhow::Result<()> = {
                    let _ = (workspace, request);
                    Err(anyhow::anyhow!("daemon attach is only supported on Unix"))
                };
                return result.map_err(|error| {
                    eprintln!("rustain: team send failed: {error}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
            TeamAction::Log {
                filter,
                json,
                export,
            } => {
                let workspace = paths::workspace_dir()?;
                let reader: Arc<dyn crate::domain::ports::RoomJournalReader> = Arc::new(
                    crate::infrastructure::subagent::WorkspaceJournalReader::open_workspace(
                        &workspace,
                    ),
                );
                let service = crate::infrastructure::transparency::TransparencyService::new(
                    reader,
                    workspace.clone(),
                );
                let result: anyhow::Result<()> = async {
                    let report = service.report().await?;
                    let export_summary = if *export {
                        Some(service.export_report(&report).await?)
                    } else {
                        None
                    };
                    let mut stdout = std::io::stdout();
                    crate::adapters::cli::team::log::render_team_log(
                        filter.as_deref(),
                        *json,
                        &report,
                        export_summary.as_ref(),
                        &mut stdout,
                    )
                }
                .await;
                return result.map_err(|e| {
                    eprintln!("rustain: team log failed: {e}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
            TeamAction::Status => {
                let workspace = paths::workspace_dir()?;
                let peers = active_a2a_roster(profile_resolver_arc.resolve_active());
                let result: anyhow::Result<()> = async {
                    let message = load_team_status_at(&workspace, &peers)
                        .await
                        .map_err(anyhow::Error::msg)?;
                    writeln!(std::io::stdout(), "{message}")?;
                    Ok(())
                }
                .await;
                return result.map_err(|e| {
                    eprintln!("rustain: team status failed: {e}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
            TeamAction::Untrust { target } => {
                let workspace = paths::workspace_dir()?;
                let peers = active_a2a_roster(profile_resolver_arc.resolve_active());
                let result: anyhow::Result<()> = async {
                    let now = chrono::Utc::now().timestamp_millis();
                    let (message, _) = revoke_sender_consent_at(&workspace, &peers, target, now)
                        .await
                        .map_err(anyhow::Error::msg)?;
                    writeln!(std::io::stdout(), "{message}")?;
                    Ok(())
                }
                .await;
                return result.map_err(|e| {
                    eprintln!("rustain: team untrust failed: {e}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
        }
    }
    // Story 23.11: in every build, an unconfined child must not start beside
    // stored MCP grants it could read.
    if let Ok(root) = paths::mcp_oauth_root() {
        let excluded = crate::infrastructure::sandbox::subtree_facts(
            &app_config,
            &paths::workspace_dir()?,
            &crate::infrastructure::sandbox::SandboxProbe::detect(),
            &root,
        )
        .is_some_and(|(enforced, denied, _)| enforced && denied);
        if !excluded {
            crate::adapters::child_env::install_grant_guard(root);
        }
    }
    // Story 23.11 (`mcp-oauth`): install the loopback-only OAuth host before any
    // MCP client is built, and run the explicit `rustain mcp-oauth` actions.
    #[cfg(feature = "mcp-oauth")]
    {
        let active = {
            use crate::domain::ports::ProfileResolver;
            profile_resolver_arc.resolve_active()
        };
        let profile_name = active
            .as_ref()
            .map_or_else(|| effective_name.clone(), |profile| profile.name.clone());
        crate::infrastructure::mcp_oauth::install(
            &app_config,
            &profile_name,
            &paths::workspace_dir()?,
            active
                .as_ref()
                .map(|profile| profile.mcp_servers.iter().map(|s| s.id.clone()).collect())
                .unwrap_or_default(),
        );
        if let Some(Command::McpOauth { action }) = &cli.command {
            let servers = active
                .map(|profile| profile.mcp_servers)
                .unwrap_or_default();
            return crate::infrastructure::mcp_oauth::run(action, &servers, &profile_name)
                .await
                .map_err(|error| {
                    eprintln!("rustain: mcp-oauth: {error}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
        }
    }
    if let Some(Command::Doctor {
        terminal,
        adapters,
        json,
    }) = cli.command
    {
        // Build a minimal provider layer so `rustain doctor` can run non-billable
        // connectivity probes against configured providers (Story 13.2 AC8).
        let provider_layer = init_provider_layer(&app_config);
        let provider_pairs: Vec<(String, Option<Arc<dyn StreamingProvider>>)> = provider_layer
            .registry
            .iter_provider_arcs()
            .into_iter()
            .map(|(id, provider)| (id, Some(provider)))
            .collect();
        // Resolve every profile-backed doctor input once so the policy check sees
        // the same effective A2A peer set as runtime composition.
        let (mcp_servers, a2a_peers) = {
            use crate::domain::ports::ProfileResolver;
            profile_resolver_swap
                .load()
                .resolve_active()
                .map(|profile| (profile.mcp_servers.clone(), profile.a2a_peers.clone()))
                .unwrap_or_default()
        };
        // Story 23.1 AC8 — the same resolver the session roots use.
        let sandbox = crate::infrastructure::sandbox::doctor_sandbox_check(
            &app_config,
            &paths::workspace_dir()?,
            &crate::infrastructure::sandbox::SandboxProbe::detect(),
        );
        return crate::adapters::cli::doctor::run_doctor(
            terminal,
            adapters,
            json,
            provider_pairs,
            mcp_servers,
            a2a_peers,
            sandbox,
        )
        .await
        .map_err(|e| {
            tracing::error!("Doctor subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    if let Some(Command::Migrate {
        from,
        path,
        yes,
        select,
        dry_run,
    }) = cli.command
    {
        return crate::adapters::cli::migrate::run_migrate(
            from, path, yes, select, dry_run, app_config,
        )
        .await
        .map_err(|e| {
            tracing::error!("Migrate subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    #[cfg(feature = "openai")]
    if let Some(Command::UpdateCatalog { output, provider }) = cli.command {
        return crate::adapters::cli::update_catalog::run_update_catalog(output, provider)
            .await
            .map_err(|e| {
                tracing::error!("UpdateCatalog subcommand failed: {e}");
                SubcommandExit(SubcommandExit::GENERIC).into()
            });
    }
    #[cfg(not(feature = "openai"))]
    if let Some(Command::UpdateCatalog { .. }) = cli.command {
        anyhow::bail!(
            "update-catalog requires the 'openai' feature — rebuild with --features openai"
        );
    }
    #[cfg(feature = "self-update")]
    if let Some(Command::Update {
        check,
        output_format,
    }) = cli.command
    {
        if check {
            // run_check always returns ExitCode::SUCCESS; we discard it and exit 0.
            let _exit_code =
                crate::adapters::self_update::orchestrator::run_check(&output_format).await;
            std::process::exit(0);
        }
        return crate::adapters::self_update::orchestrator::run_update()
            .await
            .map_err(|e| {
                eprintln!("✗ {e}");
                SubcommandExit(SubcommandExit::GENERIC).into()
            });
    }
    #[cfg(not(feature = "self-update"))]
    if let Some(Command::Update { .. }) = cli.command {
        anyhow::bail!(
            "self-update requires the 'self-update' feature — rebuild with --features self-update"
        );
    }
    // Story 8.1 AC-9 + Story 13.2a — Config subcommand intercept
    if let Some(Command::Config { action }) = &cli.command {
        match action {
            ConfigAction::Reload => {
                return crate::adapters::cli::config_cmd::run_config_reload()
                    .await
                    .map_err(|e| {
                        tracing::error!("Config reload subcommand failed: {e}");
                        SubcommandExit(SubcommandExit::GENERIC).into()
                    });
            }
            ConfigAction::Show { json } => {
                return crate::adapters::cli::config_cmd::run_config_show_with_overrides(
                    *json,
                    &profile_resolver_arc,
                    &cli,
                    cli_config_overrides.as_ref(),
                )
                .await
                .map_err(|e| {
                    tracing::error!("Config show subcommand failed: {e}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
            ConfigAction::Edit { global } => {
                return crate::adapters::cli::config_cmd::run_config_edit(*global, &cli)
                    .await
                    .map_err(|e| {
                        tracing::error!("Config edit subcommand failed: {e}");
                        SubcommandExit(SubcommandExit::GENERIC).into()
                    });
            }
            ConfigAction::Path { json } => {
                return crate::adapters::cli::config_cmd::run_config_path(*json, &cli)
                    .await
                    .map_err(|e| {
                        tracing::error!("Config path subcommand failed: {e}");
                        SubcommandExit(SubcommandExit::GENERIC).into()
                    });
            }
            ConfigAction::Validate { json } => {
                return crate::adapters::cli::config_cmd::run_config_validate_with_overrides(
                    *json,
                    &profile_resolver_arc,
                    &cli,
                    cli_config_overrides.as_ref(),
                )
                .await
                .map_err(|e| {
                    tracing::error!("Config validate subcommand failed: {e}");
                    SubcommandExit(SubcommandExit::GENERIC).into()
                });
            }
        }
    }

    // Story 8.4 AC-7 — Profile switch subcommand intercept
    if let Some(Command::Profile {
        action: ProfileAction::Switch { name, start },
    }) = &cli.command
    {
        return crate::adapters::cli::profile::run_profile_switch(name.clone(), *start)
            .await
            .map_err(|e| {
                tracing::error!("Profile switch subcommand failed: {e}");
                SubcommandExit(SubcommandExit::GENERIC).into()
            });
    }

    // Profile subcommands (Story 8.6a) — terminate before terminal setup
    if let Some(Command::Profile {
        action: ProfileAction::List { json },
    }) = &cli.command
    {
        return crate::adapters::cli::profile::run_profile_list(
            *json,
            &profile_resolver_arc,
            &cli,
            &bootstrap_config,
        )
        .await
        .map_err(|e| {
            tracing::error!("Profile list subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    if let Some(Command::Profile {
        action:
            ProfileAction::Show {
                name,
                json,
                toml_out,
            },
    }) = &cli.command
    {
        return crate::adapters::cli::profile::run_profile_show(
            name.clone(),
            *json,
            *toml_out,
            &profile_resolver_arc,
            &cli,
            &bootstrap_config,
        )
        .await
        .map_err(|e| {
            tracing::error!("Profile show subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    if let Some(Command::Profile {
        action:
            ProfileAction::Create {
                name,
                extends,
                from,
            },
    }) = &cli.command
    {
        return crate::adapters::cli::profile::run_profile_create(
            name.clone(),
            extends.clone(),
            from.clone(),
            &profile_resolver_arc,
            &cli,
            &bootstrap_config,
        )
        .await
        .map_err(|e| {
            tracing::error!("Profile create subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    if let Some(Command::Profile {
        action: ProfileAction::Edit { name, no_validate },
    }) = &cli.command
    {
        return crate::adapters::cli::profile::run_profile_edit(
            name.clone(),
            *no_validate,
            &profile_resolver_arc,
            &cli,
            &bootstrap_config,
        )
        .await
        .map_err(|e| {
            tracing::error!("Profile edit subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    if let Some(Command::Profile {
        action: ProfileAction::Validate { name, all, json },
    }) = &cli.command
    {
        return crate::adapters::cli::profile::run_profile_validate(
            name.clone(),
            *all,
            *json,
            &profile_resolver_arc,
            &cli,
            &bootstrap_config,
        )
        .await
        .map_err(|e| {
            tracing::error!("Profile validate subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    if let Some(Command::Profile {
        action: ProfileAction::Export { name, output },
    }) = &cli.command
    {
        return crate::adapters::cli::profile::run_profile_export(
            name.clone(),
            output.clone(),
            &profile_resolver_arc,
            &cli,
            &bootstrap_config,
        )
        .await
        .map_err(|e| {
            tracing::error!("Profile export subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    if let Some(Command::Profile {
        action: ProfileAction::Import { path, name, force },
    }) = &cli.command
    {
        return crate::adapters::cli::profile::run_profile_import(
            path.clone(),
            name.clone(),
            *force,
            // Story 19.12 A21 — `import` keeps its shipped behaviour: it does NOT
            // refuse a built-in collision. Only the `install` local-path arm does.
            false,
            // Direct `import` remains strict about unavailable adapter features.
            // `install` forwards its CLI flag through the same shared pipeline.
            true,
            &profile_resolver_arc,
            &cli,
            &bootstrap_config,
        )
        .await
        .map_err(|e| {
            tracing::error!("Profile import subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    // Profile install (Story 8.6b) — public-repo HTTPS fetch + validate + community/ dir install.
    // Network call inside; honours --strict-features.
    #[cfg(any(feature = "anthropic", feature = "openai", feature = "ollama"))]
    if let Some(Command::Profile {
        action:
            ProfileAction::Install {
                spec,
                name,
                force,
                strict_features,
            },
    }) = &cli.command
    {
        return crate::adapters::cli::profile::run_profile_install(
            spec.clone(),
            name.clone(),
            *force,
            *strict_features,
            &profile_resolver_arc,
            &cli,
            &bootstrap_config,
        )
        .await
        .map_err(|e| {
            tracing::error!("Profile install subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }
    #[cfg(not(any(feature = "anthropic", feature = "openai", feature = "ollama")))]
    if let Some(Command::Profile {
        action: ProfileAction::Install { .. },
    }) = &cli.command
    {
        eprintln!(
            "Error: 'rustain profile install' requires HTTPS support. Rebuild with --features anthropic."
        );
        return Err(SubcommandExit(SubcommandExit::GENERIC).into());
    }

    // Story 9.8 — Catalog dev-tool dispatch (before TUI initialization)
    #[cfg(feature = "meta-search")]
    if let Some(Command::Catalog { action }) = cli.command.clone() {
        let workspace_path = std::env::current_dir()
            .map_err(|e| anyhow::anyhow!("Failed to get current directory: {}", e))?;
        let exit_code =
            crate::adapters::cli::catalog::run_catalog_action(action, &app_config, workspace_path)
                .await
                .unwrap_or_else(|e| {
                    eprintln!("rustain catalog: {}", e);
                    1
                });
        std::process::exit(exit_code);
    }

    // Story 12.1a — Daemon subcommand intercept. MUST run before provider
    // construction + terminal setup: the daemon is headless (no TUI, no
    // provider layer in 12.1a) and `start` re-execs a detached child. The memory
    // adapter name is resolved from the active profile so the headless daemon
    if let Some(Command::Daemon { action }) = cli.command.clone() {
        // Story 18.1b — `--serve-a2a` is honoured HERE, inside daemon mode: the
        // listener becomes a sibling task sharing the daemon's node tree, core
        // and event bus, which is the only composition that can execute inbound
        // tasks. `evaluate_serve_a2a_combination` already cleared the pair.
        if cli.serve_a2a.is_some() {
            ensure_a2a_feature_enabled(&[], true)?;
        }
        use crate::domain::models::profile::PortDimension;
        let workspace = std::env::current_dir()
            .map_err(|e| anyhow::anyhow!("Failed to get current directory: {}", e))?;
        let starts_listener = matches!(&action, DaemonAction::Start { .. } | DaemonAction::Run);
        let p2p_listen = if starts_listener {
            let p2p_config_path = paths::workspace_p2p_config_path(&workspace);
            let p2p_listen = crate::adapters::peer_authority::listener_requested(&p2p_config_path)
                .map_err(anyhow::Error::msg)?;
            if p2p_listen {
                if let crate::domain::models::P2pConfigState::Malformed { reason } =
                    crate::adapters::peer_authority::roster_at(&p2p_config_path)
                {
                    anyhow::bail!(
                        "P2P listener configuration in {} is malformed: {reason}",
                        p2p_config_path.display()
                    );
                }
            }
            p2p_listen
        } else {
            false
        };
        ensure_p2p_feature_enabled(p2p_listen)?;
        let resolved_profile = profile_resolver_arc.resolve_active();
        let resolved_selection = resolved_profile.as_ref().map(|profile| &profile.selection);
        let memory_adapter = resolved_selection
            .and_then(|selection| {
                selection
                    .dimensions
                    .get(&PortDimension::Memory)
                    .map(|adapter| adapter.adapter.clone())
            })
            .unwrap_or_else(|| "noop".to_string());
        let selection = resolved_selection.cloned().unwrap_or_default();
        // Story C-3 (AD-1) — what the active profile + workspace `.claude/mcp.json`
        // resolved to; `build_daemon_core` applies the parity rule.
        let resolved_mcp = resolved_profile.as_ref().map_or_else(
            || crate::infrastructure::composition::DaemonMcpTools {
                mcp_servers: Vec::new(),
                include_builtin: true,
            },
            |profile| crate::infrastructure::composition::DaemonMcpTools {
                mcp_servers: profile.mcp_servers.clone(),
                include_builtin: profile.include_builtin_tools,
            },
        );
        // `daemon start` re-execs its child and `daemon install` writes its unit
        // with `--profile <active_profile>`; carry the name this process resolved
        // (CLI > env > config), not the config file's value.
        let mut app_config = app_config;
        app_config.active_profile = effective_name;
        if matches!(action, DaemonAction::Run) {
            // The detached child of `daemon start` carries the parent's trusted
            // channel-approval recipient selection (see the daemon module).
            crate::adapters::daemon::apply_carried_recipient(
                &mut app_config,
                crate::infrastructure::utils::env_var_trimmed(
                    crate::adapters::daemon::CHANNEL_APPROVAL_RECIPIENT_ENV,
                ),
            );
        }
        let a2a_server_allow_v1 = resolved_profile
            .as_ref()
            .is_some_and(|profile| profile.a2a_server_allow_v1);
        let a2a_peers = active_a2a_roster(resolved_profile);
        // 18.9b-a review patch — refuse only the actions that BOOT a daemon
        // (AC3(a) demands refusing start). Gating every DaemonAction left a
        // feature-off binary unable to stop/status/attach to a daemon an
        // a2a-enabled build had started.
        if matches!(action, DaemonAction::Start { .. } | DaemonAction::Run) {
            ensure_a2a_feature_enabled(&a2a_peers, false)?;
        }
        // OD-2: the daemon composes the outbound roster even without a listener,
        // and this branch returns before the TUI notice flush. Say once, in the
        // process that runs the daemon, that the workspace file named settings
        // this build never reads. With `--serve-a2a` the listener says it.
        if cli.serve_a2a.is_none()
            && matches!(
                action,
                DaemonAction::Start { foreground: true } | DaemonAction::Run
            )
        {
            for line in crate::adapters::a2a::config::workspace_ignored_authority_notices(
                &paths::workspace_a2a_config_path(&workspace),
            ) {
                tracing::warn!("{line}");
            }
        }
        return crate::adapters::daemon::run_daemon_recorded(
            action,
            workspace,
            app_config,
            memory_adapter,
            selection,
            a2a_peers,
            a2a_server_allow_v1,
            cli.serve_a2a.clone(),
            p2p_listen,
            resolved_mcp,
            // Consent for this daemon process only; `start` forwards it to the
            // detached child through the daemon adapter's internal route.
            record_local_traces,
        )
        .await
        .map_err(|e| {
            tracing::error!("Daemon subcommand failed: {e}");
            // Story 19.18d `A19` (`OQ5` = A) — a daemon refusal (a `peerKeys`
            // binding refusal among them) must reach the operator, not only
            // the log: the standalone `--serve-a2a` precedent below. This is
            // the ONE stderr report for a daemon failure; the daemon adapter
            // returns its errors rather than printing them. A
            // `DaemonRefusal` already reads as the finished diagnostic, so it
            // prints verbatim; anything else gets the generic prefix.
            if let Some(refusal) = e.downcast_ref::<crate::adapters::daemon::DaemonRefusal>() {
                eprintln!("{refusal}");
            } else {
                eprintln!("rustain: daemon failed: {e:#}");
            }
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }

    // Story 18.1a — loopback A2A server intercept, standalone. Reached only when
    // there is no subcommand: `daemon` handles the combined form above.
    //
    // Standalone serves DISCOVERY only. It has no `DaemonCore`, so it has no
    // peer-turn path to run an inbound task on, and admission answers a policy
    // verdict naming `rustain daemon start --serve-a2a=<addr>` rather than
    // pretending a capability it does not have.
    if let Some(addr) = cli.serve_a2a.clone() {
        ensure_a2a_feature_enabled(&[], true)?;
        #[cfg(feature = "a2a")]
        {
            let workspace = std::env::current_dir()
                .map_err(|e| anyhow::anyhow!("Failed to get current directory: {e}"))?;
            let node_journal = std::sync::Arc::new(
                crate::infrastructure::subagent::NodeJournal::open_workspace(&workspace)
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!("opening node journal for standalone A2A: {error}")
                    })?,
            );
            let room: std::sync::Arc<dyn crate::domain::ports::RoomJournal> = std::sync::Arc::new(
                crate::infrastructure::subagent::NodeRoomJournal::new(node_journal, None),
            );
            // Standalone discovery-only serve has no event loop, so the
            // latched journal-failure condition has nowhere to surface: the
            // sink still fails closed and logs at `error!`. It also admits no
            // tasks, so the only records it could lose are refusals.
            let transparency = std::sync::Arc::new(
                crate::adapters::a2a::transparency::TransparencySink::new(room),
            );
            // Story 19.18d `A17` — the same roster derivation the daemon
            // branch uses, so `server.peerKeys` binds against it here too.
            let resolved_profile = profile_resolver_arc.resolve_active();
            // D-133: the listener's `allowV1` is the user profile's, never the
            // workspace file's.
            let allow_v1 = resolved_profile
                .as_ref()
                .is_some_and(|profile| profile.a2a_server_allow_v1);
            // OD-2: so are the listener's admission, TLS, API-key and peer-key
            // settings; the workspace file supplies none of them.
            let authority = crate::adapters::a2a::config::extract_profile_a2a_server_authority(
                resolved_profile.as_ref().and_then(|profile| {
                    crate::adapters::a2a::config::profile_tools_config(&profile.selection)
                }),
            )
            .map_err(|e| {
                eprintln!("rustain: invalid [tools.config.a2a_server]: {e}");
                SubcommandExit(SubcommandExit::GENERIC)
            })?;
            let roster = active_a2a_roster(resolved_profile);
            return crate::adapters::a2a::server::run(
                addr,
                app_config,
                workspace,
                None,
                transparency,
                roster,
                allow_v1,
                authority,
                None,
            )
            .await
            .map_err(|e| {
                tracing::error!("A2A server failed: {e:#}");
                // AC4a's refusal has to reach the operator, not just the
                // log: `SubcommandExit` carries only an exit code, so a
                // bare map would turn "non-loopback bind refused, see
                // 18-1b" into a silent exit 1.
                eprintln!("rustain: A2A server failed: {e:#}");
                SubcommandExit(SubcommandExit::GENERIC).into()
            });
        }
        #[cfg(not(feature = "a2a"))]
        {
            let _ = addr;
            unreachable!("ensure_a2a_feature_enabled rejects serving without the feature");
        }
    }
    // Story 14.7 — ACP server intercept. MUST run before provider construction
    // and terminal setup: stdout is the JSON-RPC transport.
    if let Some(Command::Acp { client }) = cli.command.clone() {
        let workspace = std::env::current_dir()
            .map_err(|e| anyhow::anyhow!("Failed to get current directory: {}", e))?;
        let selection = profile_resolver_arc
            .resolve_active()
            .map(|profile| profile.selection)
            .unwrap_or_default();
        let persona = crate::infrastructure::composition::compose_headless_persona(
            &selection,
            cli.persona.as_deref(),
            &config_dir,
        )
        .unwrap_or_else(|e| {
            eprintln!("Adapter composition failed: {e}");
            std::process::exit(2);
        });
        let recording = record_local_traces
            .then(crate::adapters::ledger::local_trace::FileTraceRecorder::for_run);
        return crate::adapters::acp::run::run_acp_recorded(
            app_config,
            workspace,
            cli.model.clone(),
            client,
            persona,
            recording,
        )
        .await
        .map_err(|e| {
            tracing::error!("ACP subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }

    // Story 13.1a — Ask subcommand intercept. MUST run before provider
    // construction + terminal setup: `ask` is headless (no TUI). Like the
    // Daemon block, `run_ask` does its own composition via `build_cli_core`.
    if let Some(Command::Ask {
        query,
        file,
        yolo,
        final_message_only,
        output_format,
        dry_run,
        effort,
        limits,
    }) = cli.command.clone()
    {
        // Story 22.1a AC8: the flag overrides config for this run only.
        let mut app_config = app_config;
        if let Some(effort) = effort {
            app_config.effort = effort;
        }
        let selection = profile_resolver_arc
            .resolve_active()
            .map(|profile| profile.selection)
            .unwrap_or_default();
        let persona = crate::infrastructure::composition::compose_headless_persona(
            &selection,
            cli.persona.as_deref(),
            &config_dir,
        )
        .unwrap_or_else(|e| {
            eprintln!("Adapter composition failed: {e}");
            std::process::exit(2);
        });
        let recording = (record_local_traces && !dry_run)
            .then(crate::adapters::ledger::local_trace::FileTraceRecorder::for_run);
        return crate::adapters::cli::ask::run_ask_recorded(
            query,
            file,
            yolo,
            final_message_only,
            output_format,
            dry_run,
            limits,
            app_config,
            cli.session.clone(),
            cli.new,
            cli.model.clone(),
            persona,
            recording,
        )
        .await
        .map_err(|e| {
            tracing::error!("Ask subcommand failed: {e}");
            SubcommandExit(SubcommandExit::GENERIC).into()
        });
    }

    // 5. Apply model override from env (before provider + event loop, so status bar sees it)
    let mut app_config = app_config;
    // CONFORMANCE_EXCEPTION_ENV_LAYER_BYPASS: legacy env-var, see Story 8.1 Decision Gate item 1.2
    if let Some(model_override) =
        crate::infrastructure::utils::env_var_trimmed("ANTHROPIC_DEFAULT_SONNET_MODEL")
    {
        tracing::info!(
            "Model override from ANTHROPIC_DEFAULT_SONNET_MODEL: {}",
            model_override
        );
        app_config.model = model_override;
    }

    // Story 8.1 AC-7 — wrap config in ArcSwap for atomic reload
    // Clone the config into the ArcSwap; keep app_config for the rest of startup.
    let app_config_swap = Arc::new(arc_swap::ArcSwap::from_pointee(app_config.clone()));

    // 5a. Construct provider layer
    let ProviderLayer {
        router,
        registry: provider_registry,
        deferred_notices,
        store_warning,
        active_id: _active_id,
        unsupported_discovery,
        discovery_targets,
        catalogue_targets,
    } = init_provider_layer(&app_config);
    // ArcSwap hot-swap holder wraps the router (not a bare adapter)
    let provider_swap = Arc::new(arc_swap::ArcSwap::from_pointee(
        router.clone() as Arc<dyn StreamingProvider>
    ));

    // 5b. Construct security and toolset adapters
    let workspace_path = std::env::current_dir()
        .map_err(|e| anyhow::anyhow!("Failed to get current directory: {}", e))?;

    // 6. Create AppState (owns EventBus + CancellationToken + ApprovalRuntime)
    let raw_capacity = app_config.runtime.event_bus.raw_capacity;
    let user_config = paths::config_dir()
        .unwrap_or_else(|_| workspace_path.join(".rustain"))
        .join("config.toml");
    let approval_runtime = standing_grants::approval_runtime(
        standing_grants::Host::Terminal,
        user_config,
        &workspace_path,
        raw_capacity,
        app_config.subagents.auto_approve,
    );
    if app_config.subagents.auto_approve == AutoApprovePolicy::Allow {
        let msg = "⚠ subagents.auto_approve = 'allow' — subagent tool calls bypass user approval. Use only on trusted workloads.";
        tracing::warn!("{}", msg);
        accumulated_notices.push(msg.to_string());
    }
    let plans_dir = workspace_path.join(".rustain").join("plans");
    let plan_manager = Arc::new(PlanManager::new(plans_dir));
    let plan_injector = Arc::new(DefaultPlanInjector::new());

    let initial_mode = app_config.initial_permission_mode();
    // Story 23.1 — the one sandbox resolver (ADR-23-1-01 §6).
    let resolved_sandbox = match crate::infrastructure::sandbox::resolve_sandbox(
        &app_config,
        &workspace_path,
        initial_mode,
        &crate::infrastructure::sandbox::SandboxProbe::detect(),
    ) {
        Ok(resolved) => resolved,
        Err(e) => {
            eprintln!("Config validation failed: {e}");
            std::process::exit(1);
        }
    };

    let usage_ledger: Arc<dyn crate::domain::ports::UsageLedgerPort> =
        Arc::new(FileUsageLedger::new());

    // Story 7.5 AC7 — load BudgetState (dismissed-until) once at startup.
    let budget_state_store = Arc::new(crate::adapters::budget::BudgetStateStore::new());

    let refresh_tracker = crate::adapters::tui::refresh_tracker::RefreshTracker::new();

    // Story 8.3 AC-7 — create EventBus early so domain_tx is available
    // for storage/tools/persona construction and AgentCore composition
    // before AppState::new is called later.
    let (event_bus, domain_rx) =
        crate::infrastructure::runtime::event_bus::EventBus::new(raw_capacity);
    let event_bus = Arc::new(event_bus);
    let domain_tx = event_bus.domain_tx.clone();

    // Flush accumulated profile-related notices after EventBus is wired.  Story 8.2
    // AC-6 fallback + AC-10 preview-warning both queue notices during two-pass load
    // (before EventBus exists); emit them now via emit_domain to preserve the
    // EventBus bypass ratchet (MAX_KNOWN_BYPASSES = 48, unchanged).
    for msg in &accumulated_notices {
        let _ = event_bus.emit_domain(AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Warning,
            message: msg.clone(),
        });
    }
    if let Some(error) = store_warning {
        let _ = event_bus.emit_domain(AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Warning,
            message: auth_store_warning(&error),
        });
    }

    // Story 7.6 AC7 — emit startup toast for providers that don't support discovery
    for (id, kind) in &unsupported_discovery {
        let _ = domain_tx.send(AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Warning,
            message: format!(
                "{} doesn't support model discovery — using config.toml list",
                kind
            ),
        });
        tracing::warn!(
            "Provider '{}' (kind={}) uses a static catalog — dynamic discovery is not yet supported.",
            id,
            kind
        );
    }

    // Health checks are independent: six configured accounts still cost one timeout.
    let health = futures::future::join_all(
        provider_registry
            .iter_provider_arcs()
            .into_iter()
            .map(|(id, provider)| async move { (id, provider.health_check().await) }),
    )
    .await;
    for (id, result) in health {
        // D4: a gateway without `/models` answered; it is reachable and posts no notice.
        let result = match result {
            Err(ProviderError::EndpointUnsupported(code)) => {
                tracing::info!(provider = %id, code, "health endpoint unsupported");
                Ok(())
            }
            other => other,
        };
        provider_registry.update_health(&id, result.is_ok());
        if let Err(error) = result {
            let (level, message) = if matches!(error, ProviderError::AuthenticationFailed) {
                provider_registry.set_discovery_status(
                    &id,
                    crate::domain::models::provider::DiscoveryStatus::Unauthenticated,
                );
                if let Some(provider) = router.get_provider(&id) {
                    let mut models = provider.list_models();
                    for model in &mut models {
                        model.stale = true;
                    }
                    provider.set_discovered_models(models);
                }
                let message = catalogue_targets.iter().find(|target| target.provider_id == id)
                    .map(crate::infrastructure::model_discovery::rejected_notice)
                    .unwrap_or_else(|| format!("Provider '{id}' rejected its credential (HTTP 401/403) — run `rustain auth login {id}`"));
                (NoticeLevel::Warning, message)
            } else {
                match &error {
                    ProviderError::ConnectionFailed(message) => {
                        (NoticeLevel::Error, message.clone())
                    }
                    _ => (
                        NoticeLevel::Warning,
                        format!("Provider '{id}' unavailable: {error}"),
                    ),
                }
            };
            let _ = event_bus.emit_domain(AppEvent::SystemNotice {
                conversation_id: None,
                level,
                message,
            });
        }
    }

    // Flush deferred construction-failure notices
    for (id, e) in &deferred_notices {
        let _ = domain_tx.send(AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Warning,
            message: crate::infrastructure::live_providers::provider_setup_failed(id, e, true),
        });
    }

    // The live layer owns the target sets from here on: an in-process sign-in
    // replaces entries the startup refresh, the timer and remerges all read.
    let live = crate::infrastructure::live_providers::LiveProviders::new(
        router.clone(),
        provider_registry.clone(),
        discovery_targets,
        catalogue_targets,
        event_bus.clone(),
        refresh_tracker.clone(),
        app_config.clone(),
    );
    for target in live.discovery_targets().iter() {
        let target = target.clone();
        let live = live.clone();
        let tracker = refresh_tracker.clone();
        let registry = provider_registry.clone();
        let events = event_bus.clone();
        tokio::spawn(async move {
            crate::infrastructure::model_discovery::refresh_and_announce(
                &target,
                live.cache(),
                &registry,
                false,
                &events,
                &tracker,
            )
            .await;
        });
    }
    spawn_periodic_catalog_refresh(live.clone());

    let security_adapter = SecurityAdapter::new(workspace_path.clone());
    security_adapter.set_mode(initial_mode);
    let security: Arc<dyn SecurityPort> = Arc::new(security_adapter);

    if initial_mode == PermissionMode::Plan {
        let _ = plan_manager.ensure_dir().await;
        plan_injector.as_ref().reset_reentry();
    }
    // Tools, visible rewind, and interrupted-rewind recovery must share the
    // same storage and held file authority. CLI retention overrides config.
    let store_address = Arc::new(
        crate::infrastructure::session_store::SessionStoreAddress::resolve(&workspace_path)?,
    );
    resolved_sandbox.verify_session_store(&store_address, &workspace_path)?;
    let tools_sessions_dir =
        store_address.open_or_create(&resolved_sandbox.session.scope.writable_roots)?;
    resolved_sandbox.verify_session_store(&store_address, &workspace_path)?;
    let storage = Arc::new(
        resolved_sandbox.bind_workspace_storage(
            FileSystemStorage::with_workspace_root(
                tools_sessions_dir.clone(),
                workspace_path.clone(),
            )
            .with_workspace_registrar(Arc::new(FileWorkspaceRegistry::new()?))
            .with_snapshot_retention(
                cli.snapshot_retention
                    .or(app_config.snapshot_retention_count),
            ),
            Arc::clone(&security),
            &store_address,
        )?,
    );
    let tools_storage: Arc<dyn StoragePort> = storage.clone();
    let shared_skill_registry = Arc::new(tokio::sync::RwLock::new(SkillRegistry::new()));
    let skill_activator = Arc::new(SkillActivator::with_registry(shared_skill_registry));
    skill_activator.set_event_tx(domain_tx.clone()).await;
    // Story 9.6 — two-layer skill cache (L1 LRU + L2 disk snapshot).
    // The cache is constructed BEFORE SkillRegistry::discover (which runs in
    // event_loop.rs). The `SkillCache::warm_up(...)` call that populates the
    // cache from the discovered registry is deferred to event_loop.rs after
    // `SkillRegistry::discover` completes. The cache itself is available
    // immediately (empty L1) for early consumers like `skill_view`.
    let shared_skill_cache = Arc::new(crate::infrastructure::skill_cache::SkillCache::new(
        crate::infrastructure::skill_cache::SkillCacheConfig::default(),
    ));
    // Story 9.5 / 23.1 — shared sandbox slot and policy ref holding the
    // resolved manager, created EARLY so ToolSetAdapter, ComposeContext,
    // AgentCore and AppState share the SAME Arc instances.
    let sandbox_slot: Arc<arc_swap::ArcSwap<Arc<dyn crate::domain::ports::SandboxManager>>> =
        resolved_sandbox.slot();
    let sandbox_policy_ref: Arc<tokio::sync::RwLock<SandboxPolicy>> =
        resolved_sandbox.policy_cell();

    let agent_activator = Arc::new(crate::adapters::agent_activation::AgentActivator::new(
        Arc::clone(&security),
    ));
    let mut tools_adapter = ToolSetAdapter::new(
        workspace_path.clone(),
        Arc::clone(&tools_storage),
        Arc::clone(&sandbox_slot),
        Arc::clone(&sandbox_policy_ref),
    );
    tools_adapter.set_activator(Arc::clone(&skill_activator));
    tools_adapter.set_skill_cache(Arc::clone(&shared_skill_cache));
    tools_adapter.set_plan_manager(plan_manager.clone());
    tools_adapter.set_event_tx(domain_tx.clone());

    // Story 9.7 Phase B — late-init slot for CapabilityRegistry.
    // The registry is created inside CompositeToolsetAdapter during
    // AgentCore::compose() — AFTER this meta-search block. The rebuild_fn
    // captures this OnceLock; it is set once compose + populate complete.
    #[cfg(feature = "meta-search")]
    let capability_registry_slot: Arc<
        std::sync::OnceLock<Arc<crate::domain::models::capability_registry::CapabilityRegistry>>,
    > = Arc::new(std::sync::OnceLock::new());

    // Story 9.7 Phase B — construct meta-search engine (gated)
    #[cfg(feature = "meta-search")]
    let (meta_search_engine, _catalog_registry): (
        Option<Arc<dyn crate::domain::ports::search::MetaSearchEngine>>,
        Option<Arc<crate::infrastructure::composition::catalog_observer_registry::CatalogObserverRegistry>>,
    ) = {
        let index_arcswap: Arc<arc_swap::ArcSwap<crate::infrastructure::search::MergedIndex>> =
            Arc::new(arc_swap::ArcSwap::from_pointee(crate::infrastructure::search::MergedIndex::empty()));
        let engine: Arc<dyn crate::domain::ports::search::MetaSearchEngine> =
            Arc::new(crate::infrastructure::search::Bm25SearchEngine::new(Arc::clone(&index_arcswap)));
        tools_adapter.set_meta_search_engine(Arc::clone(&engine));

        let rebuild_fn: std::sync::Arc<dyn Fn() -> Arc<crate::infrastructure::search::MergedIndex> + Send + Sync> = {
            let skill_cache = Arc::clone(&shared_skill_cache);
            let registry_slot = Arc::clone(&capability_registry_slot);
            let tools_fallback: Arc<dyn crate::domain::ports::ToolSetPort> = Arc::new(tools_adapter.clone());
            std::sync::Arc::new(move || {
                let tool_descs: Vec<crate::domain::models::tool_descriptor::ToolDescriptor> = if let Some(reg) = registry_slot.get() {
                    let caps = reg.snapshot();
                    caps.iter().map(|c| crate::domain::models::tool_descriptor::ToolDescriptor::from(c)).collect()
                } else {
                    tools_fallback.describe()
                };

                let skill_metas = skill_cache.try_snapshot_metadata();

                let mut overrides: std::collections::BTreeMap<crate::domain::models::doc_key::DocKey, String> = std::collections::BTreeMap::new();
                for s in &skill_metas {
                    if let Some(ref terse) = s.terse {
                        overrides.insert(
                            crate::domain::models::doc_key::DocKey::new(
                                crate::domain::models::capability_kind::CapabilityKind::Skill,
                                s.name.clone(),
                            ),
                            terse.clone(),
                        );
                    }
                }

                let mut refs: Vec<&dyn crate::domain::ports::search::IndexableItem> = Vec::with_capacity(tool_descs.len() + skill_metas.len());
                for t in &tool_descs { refs.push(t); }
                for s in &skill_metas { refs.push(s); }

                Arc::new(crate::infrastructure::search::MergedIndex::from_items_with_overrides(&refs, &overrides))
            })
        };
        let registry = crate::infrastructure::composition::catalog_observer_registry::CatalogObserverRegistry::new(
            Arc::clone(&index_arcswap),
            rebuild_fn,
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        let _handle: tokio::task::JoinHandle<()> = Arc::clone(&registry).spawn_reindex_task(cancel).await;
        // Story 9.7 Phase B — build initial merged index from builtin tools so
        // `search_skills` AND `search_tools` return non-empty results before any catalog deltas arrive.
        registry.rebuild_now();
        (Some(engine), Some(registry))
    };
    #[cfg(not(feature = "meta-search"))]
    let (meta_search_engine, _catalog_registry): (
        Option<Arc<dyn crate::domain::ports::search::MetaSearchEngine>>,
        Option<()>,
    ) = (None, None);

    // Story 16.9: construct progress channel when live_tail is enabled
    let (progress_tx, progress_rx) = if app_config.tool_progress.live_tail {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tools_adapter.set_progress_tx(Some(tx.clone())).await;
        tools_adapter
            .set_tool_progress_config(app_config.tool_progress.clone())
            .await;
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let _tools_direct: Arc<dyn ToolSetPort> = Arc::new(tools_adapter); // Story 8.3: kept for dual-construction, superseded by agent_core-sourced tools below

    // 5c. Discover and load project context
    let context_loader = ProjectContextLoader::new(workspace_path.clone());
    let project_context = context_loader.discover().unwrap_or_else(|e| {
        tracing::warn!("Failed to discover project context: {}", e);
        crate::domain::models::project_context::ProjectContext::empty()
    });
    let persona_adapter = PersonaAdapter::new(project_context.clone());

    // Emit context loading notices (Phase D: Task 7)
    if persona_adapter.has_context() {
        let paths: Vec<String> = persona_adapter
            .file_paths()
            .iter()
            .map(|p| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string()
            })
            .collect();
        let msg = format!(
            "Project context: {} ({} chars)",
            paths.join(", "),
            persona_adapter.total_chars(),
        );
        tracing::info!("{}", msg);
        let _ = domain_tx.send(AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Info,
            message: msg,
        });

        if persona_adapter.is_truncated() {
            let warn_msg = format!(
                "Project context truncated: some files omitted (budget: {} chars)",
                crate::domain::models::project_context::CONTEXT_BUDGET_CHARS,
            );
            tracing::warn!("{}", warn_msg);
            let _ = domain_tx.send(AppEvent::SystemNotice {
                conversation_id: None,
                level: NoticeLevel::Warning,
                message: warn_msg,
            });
        }
    }

    // Story 8.3 AC-7 — compose AgentCore from active profile selection
    let resolved = profile_resolver_arc
        .resolve_active()
        .expect("post-Pass-2 toml_resolver always has resolve_active populated");
    ensure_a2a_feature_enabled(&resolved.a2a_peers, false)?;
    #[cfg(feature = "a2a")]
    let team_proposals = (!resolved.a2a_peers.is_empty()).then(|| {
        Arc::new(
            crate::infrastructure::runtime::team_proposal_bridge::StandaloneTeamProposalSink::new(
                event_bus.clone(),
            ),
        )
    });
    // Story 23.12: the foreground TUI host offers Diagnostics when the user registered a server.
    #[cfg(all(target_os = "linux", feature = "lsp-diagnostics"))]
    if let Some(service) =
        crate::adapters::lsp_diagnostics::LspDiagnostics::load(&config_dir, &workspace_path)
    {
        crate::adapters::lsp_diagnostics::install_foreground(service);
    }
    let compose_ctx = crate::infrastructure::composition::ComposeContext {
        workspace_path: workspace_path.clone(),
        config_dir: config_dir.clone(),
        project_context: project_context.clone(),
        storage: Arc::clone(&tools_storage) as Arc<dyn StoragePort>,
        skill_activator: Arc::clone(&skill_activator),
        mcp_servers: resolved.mcp_servers.clone(),
        a2a_peers: resolved.a2a_peers.clone(),
        include_builtin_tools: resolved.include_builtin_tools,
        domain_tx: Some(domain_tx.clone()),
        channel_turn_tx: None,
        tool_exposure: app_config.tools.exposure.clone(),
        assembler: app_config.assembler.strategy.clone(),
        skill_exposure: app_config.skill_exposure.kind.clone(),
        skill_cache: Arc::clone(&shared_skill_cache),
        sandbox: resolved_sandbox.session.clone(),
        sandbox_slot: Arc::clone(&sandbox_slot),
        sandbox_policy: Arc::clone(&sandbox_policy_ref),
        // Story 11.1 — shared memory slot for the `remember` tool. `build_memory`
        // publishes the composed adapter into it during compose (and on reload).
        memory_slot: Arc::new(arc_swap::ArcSwap::from_pointee(Arc::new(
            crate::adapters::noop::NoOpMemory,
        )
            as Arc<dyn crate::domain::ports::MemoryPort>)),
        memory_write_gate: Arc::new(tokio::sync::RwLock::new(())),
        peer_topic_store: Arc::new(crate::adapters::rap::PeerTopicStore::new()),
        #[cfg(feature = "meta-search")]
        search_config: app_config.search.clone(),
        #[cfg(feature = "meta-search")]
        meta_search_engine: meta_search_engine.clone(),
    };
    // AD-15 — `--persona` replaces the whole persona reference BEFORE compose,
    // so it can rescue a profile whose persona file is broken.
    let mut compose_selection = resolved.selection.clone();
    if let Some(name) = cli.persona.as_deref() {
        compose_selection.dimensions.insert(
            crate::domain::models::profile::PortDimension::Persona,
            crate::domain::models::profile::AdapterRef {
                adapter: name.to_string(),
                _config: None,
            },
        );
    }
    let agent_core_inner = match crate::infrastructure::runtime::agent_core::AgentCore::compose(
        &resolved.name,
        &compose_selection,
        &compose_ctx,
    ) {
        Ok(core) => Arc::new(core),
        Err(e) => {
            eprintln!("Adapter composition failed: {}", e);
            std::process::exit(2);
        }
    };
    let compose_snapshot = Arc::new(compose_ctx);

    // Story 23.1 — the sandbox status reaches the user before the first tool
    // call (ADR-23-1-01 §7). The rustain process itself is never confined:
    // the manager confines each spawned command.
    {
        crate::adapters::tui::widgets::status_bar::set_sandbox_enforced(
            compose_snapshot.sandbox.status.is_enforced(),
        );
        let notice = compose_snapshot.sandbox.notice();
        let _ = event_bus.emit_domain(AppEvent::SystemNotice {
            conversation_id: None,
            level: notice.level,
            message: notice.text,
        });
    }

    // Story 8.5 AC-8 — apply startup-time adapter overrides from CLI flags
    {
        use crate::domain::models::profile::{AdapterRef, PortDimension};
        let cli_overrides: [(PortDimension, Option<&str>); 7] = [
            (PortDimension::Persona, cli.persona.as_deref()),
            (PortDimension::Memory, cli.memory.as_deref()),
            (PortDimension::Session, cli.session_adapter.as_deref()),
            (PortDimension::Tools, cli.tools.as_deref()),
            (PortDimension::Channels, cli.channels.as_deref()),
            (PortDimension::Scheduler, cli.scheduler.as_deref()),
            (PortDimension::Context, cli.context.as_deref()),
        ];
        for (port, name_opt) in &cli_overrides {
            // AD-15 — `--persona` was applied to the selection before compose.
            if *port == PortDimension::Persona {
                continue;
            }
            if let Some(name) = name_opt {
                let adapter_ref = AdapterRef {
                    adapter: name.to_string(),
                    _config: None,
                };
                match crate::infrastructure::composition::build_for_port(
                    *port,
                    &adapter_ref,
                    &compose_snapshot,
                ) {
                    Ok(built) => {
                        agent_core_inner.store_for_port(built);
                        tracing::info!(port = ?port, adapter = %name, source = "cli", "Startup CLI adapter override applied");
                    }
                    Err(e) => {
                        eprintln!(
                            "Adapter override failed: --{}='{}' ({})",
                            crate::domain::services::adapter_overlay::port_label(*port),
                            name,
                            e
                        );
                        std::process::exit(1);
                    }
                }
            }
        }
    }

    // Story 8.3 AC-9 — replace legacy direct port extraction with agent_core-sourced
    let persona: Arc<dyn PersonaPort> = Arc::clone(&*agent_core_inner.persona.load());
    let tools: Arc<dyn ToolSetPort> = Arc::clone(&*agent_core_inner.tools.load());

    // Story 14.3b — hoist the orchestrator out of the composite-tools block so
    // AppState can hold it. The orchestrator is bound to the SAME ports as the
    // runner (AC8); those ports only exist when the toolset is the
    // CompositeToolsetAdapter (the app default). A non-composite toolset opts
    // out of the subagent subsystem entirely, so `/fanout` is unavailable there
    // by construction.
    let mut orchestrator: Option<Arc<dyn crate::domain::ports::Orchestrator>> = None;
    // The delegation grant the interactive host describes background-capable calls with. Set
    // only where the subagent provider is composed with it; without it no turn can describe one.
    let mut owned_grant: Option<crate::domain::models::CapabilityToken> = None;
    // Story 18.2 (AC3) — the TUI's read seam onto the durable room journal.
    // Captured here because the journal is opened inside the composite-toolset
    // branch below; the TUI receives the domain port, never the concrete
    // `NodeJournal`.
    let mut journal_reader: Option<Arc<dyn crate::domain::ports::RoomJournalReader>> = None;
    // Story 18.3a-c (AC5) — the verdict verb's narrow domain port. Captured
    // here for the same reason as `journal_reader`: the merge-back service and
    // the artifact store are constructed inside the composite-toolset branch
    // below and then MOVED into the fork-join executor, so what the TUI needs
    // must be retained before the move. The TUI receives the domain port, never
    // the concrete `PatchMergeBack`.
    let mut patch_review_recorder: Option<Arc<dyn crate::domain::ports::PatchReviewRecorder>> =
        None;
    let mut patch_apply_executor: Option<Arc<dyn crate::domain::ports::PatchApplyExecutor>> = None;
    // Story 18.3a-f — the sibling resolution seam. Bound to the same
    // `PatchMergeBack` as the apply port, ⛔ never a second service: both use
    // cases must contend for the SAME in-process guard and the SAME workspace
    // file lock, and two instances would serialize against nothing.
    let mut patch_apply_resolver: Option<Arc<dyn crate::domain::ports::PatchApplyResolver>> = None;
    #[cfg(feature = "a2a")]
    let mut a2a_send_runtime: Option<Arc<crate::adapters::a2a::driver::A2aDelegationRuntime>> =
        None;
    #[cfg(feature = "mcp")]
    let mut mcp_task_runtimes: Vec<Arc<crate::adapters::mcp::task_driver::McpTaskRuntime>> =
        Vec::new();
    // Story 10.2 — wire subagent provider into CompositeToolsetAdapter
    {
        use crate::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
        if let Some(composite) = tools.as_any().downcast_ref::<CompositeToolsetAdapter>() {
            // Eager agent discovery (needed for SubagentProvider::discover)
            let agent_registry = Arc::new(tokio::sync::RwLock::new(
                crate::adapters::agent_registry::AgentRegistry::discover(&workspace_path),
            ));

            let node_journal = Arc::new(
                crate::infrastructure::subagent::NodeJournal::open_workspace(&workspace_path)
                    .await
                    .expect("NodeJournal creation failed"),
            );
            journal_reader =
                Some(node_journal.clone() as Arc<dyn crate::domain::ports::RoomJournalReader>);
            let orchestration_clock = Arc::new(crate::domain::clock::SystemClock::default())
                as Arc<dyn crate::domain::clock::Clock>;
            // Story Q-6 AC6: admit the workspace's delegation authority only from
            // verified, fresh conservation history (or establish a new authority
            // for a workspace that has none). A refusal leaves an unspendable
            // root: delegated work is disabled, never reset to a spendable one.
            let admission = match crate::infrastructure::paths::data_dir() {
                Ok(data_dir) => {
                    crate::infrastructure::subagent::authority_trust::admit_workspace_authority(
                        &workspace_path,
                        &data_dir,
                        node_journal.clone(),
                        orchestration_clock.clone(),
                    )
                    .await
                }
                Err(_) => crate::infrastructure::subagent::authority_trust::AuthorityAdmission::refused(
                    orchestration_clock.clone(),
                    crate::infrastructure::subagent::authority_trust::AdmissionRefusal::StoreUnavailable,
                ),
            };
            if let crate::infrastructure::subagent::authority_trust::AdmissionStatus::Refused(why) =
                admission.status
            {
                let message = why.diagnostic();
                tracing::error!("{message}");
                let _ = event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: None,
                    level: NoticeLevel::Warning,
                    message,
                });
            }
            let root_authority = admission.root;
            let authority_ledger = admission.ledger;
            // Construct subagent infrastructure first so trust-drop revoke can
            // route into cascade_kill (AC5): the provider holds an Arc<NodeTree>.
            let now_fn = {
                use crate::domain::clock::Clock;
                let clock = Arc::new(crate::domain::clock::SystemClock::default());
                Arc::new(move || clock.wall_now_ms())
            };
            let subagent_registry = Arc::new(
                crate::infrastructure::subagent::NodeTree::with_event_tx(domain_tx.clone(), now_fn)
                    .with_journal(node_journal.clone())
                    .with_host_binding(crate::infrastructure::subagent::current_host_binding(
                        &workspace_path,
                    ))
                    .with_on_cascade_kill({
                        let authority_ledger = authority_ledger.clone();
                        Arc::new(move |id| {
                            let _ = authority_ledger.revoke_scope(id);
                        })
                    }),
            );
            // Rehydrate the process-local NodeTree before any fork-join resume.
            // The daemon singleton serializes reconciliation's journal folds;
            // it is released before the shorter per-wave journal claim.
            let recovery_report =
                match crate::infrastructure::subagent::DaemonSingletonLock::try_acquire(
                    &workspace_path,
                )
                .await
                {
                    Ok(singleton) => {
                        let host_id =
                            crate::infrastructure::subagent::current_host_id(&workspace_path);
                        match crate::infrastructure::subagent::NodeRecovery::reconcile(
                            &node_journal,
                            subagent_registry.as_ref(),
                            &singleton,
                            &host_id,
                        )
                        .await
                        {
                            Ok(report) => Some(report),
                            Err(error) => {
                                tracing::warn!(
                                    %error,
                                    "interactive node recovery failed; durable parks remain for a later restart"
                                );
                                None
                            }
                        }
                    }
                    Err(crate::infrastructure::subagent::RecoveryError::SingletonBusy) => {
                        tracing::info!(
                            "another process owns node reconciliation; this process will not resume its parks"
                        );
                        None
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            "node recovery lock failed; durable parks remain for a later restart"
                        );
                        None
                    }
                };
            // Story 18.9b-a: compose outbound A2A only after the durable node
            // tree and room journal exist, then install that single provider on
            // the standalone capability composite.
            #[cfg(feature = "a2a")]
            {
                let egress = Arc::new(crate::adapters::a2a::egress::A2aEgress::compose(
                    resolved.a2a_peers.clone(),
                    subagent_registry.as_ref().clone(),
                    Arc::new(
                        crate::infrastructure::subagent::node_journal::NodeRoomJournal::new(
                            node_journal.clone(),
                            Some(domain_tx.clone()),
                        ),
                    ),
                    node_journal.clone(),
                    domain_tx.clone(),
                    // Story 19.18c `A3`/`P5` — the one loader helper, over the
                    // SAME per-user data dir the daemon root reads, so both
                    // processes derive identical capabilities.
                    crate::adapters::a2a::item_capability::load_item_capability_key(
                        crate::infrastructure::paths::data_dir(),
                    ),
                )?);
                egress.install(
                    composite,
                    team_proposals.as_ref().map(|sink| {
                        sink.clone() as Arc<dyn crate::domain::ports::TeamProposalSink>
                    }),
                );
                a2a_send_runtime = Some(egress.runtime().clone());
            }
            // Story 17.5a — inject the MCP Tasks runtime into every MCP
            // client now that the node tree, journal, and clock all exist.
            // One runtime per client: `disconnect` cascades only that
            // client's own task nodes (AC5). Lifecycle flows exclusively
            // through the domain seams (`TaskNodes` / `SupervisedNodes` /
            // `RoomJournal`); the MCP adapter never holds a concrete
            // `NodeTree`/`NodeJournal` (ADR-17-5-01 D2).
            #[cfg(feature = "mcp")]
            {
                mcp_task_runtimes = {
                    let task_nodes: Arc<dyn crate::domain::ports::TaskNodes> =
                        subagent_registry.clone();
                    let supervised: Arc<dyn crate::domain::ports::SupervisedNodes> =
                        subagent_registry.clone();
                    let room: Arc<dyn crate::domain::ports::RoomJournal> =
                        Arc::new(crate::infrastructure::subagent::NodeRoomJournal::new(
                            node_journal.clone(),
                            Some(domain_tx.clone()),
                        ));
                    let task_clock: Arc<dyn crate::domain::clock::Clock> =
                        Arc::new(crate::domain::clock::SystemClock::default());
                    let mut runtimes = Vec::new();
                    for client in composite.mcp_clients() {
                        let runtime =
                            Arc::new(crate::adapters::mcp::task_driver::McpTaskRuntime::new(
                                task_nodes.clone(),
                                supervised.clone(),
                                room.clone(),
                                task_clock.clone(),
                            ));
                        client.set_task_runtime(Arc::clone(&runtime));
                        runtimes.push(runtime);
                    }
                    runtimes
                };
            }
            let authority_provider: Arc<dyn crate::domain::ports::AuthorityProvider> = Arc::new(
                crate::adapters::authority::InProcessAuthorityProvider::new(
                    authority_ledger.clone(),
                )
                .with_node_tree(subagent_registry.clone()),
            );
            let spool = Arc::new(
                crate::infrastructure::subagent::SubagentSpool::new(
                    paths::data_dir()
                        .unwrap_or_else(|_| workspace_path.join(".rustain"))
                        .join("spool"),
                )
                .await
                .expect("SubagentSpool creation failed"),
            );

            // Minimal ProviderInfoPort wrapper for SubagentProvider
            struct StartupProviderInfo {
                router: Arc<crate::adapters::provider::ProviderRouter>,
                registry: Arc<crate::adapters::provider::ProviderRegistry>,
            }
            impl crate::domain::ports::ProviderInfoPort for StartupProviderInfo {
                fn active_delegate_id(&self) -> String {
                    self.router.active_delegate_id()
                }
                fn get_model(
                    &self,
                    provider_id: &str,
                    model_id: &str,
                ) -> Option<crate::domain::models::provider::ModelDescriptor> {
                    self.registry.get_model(provider_id, model_id)
                }
                fn get_model_provider(
                    &self,
                    model_id: &str,
                    prefer: Option<&str>,
                ) -> Option<String> {
                    self.registry.get_model_provider(model_id, prefer)
                }
                fn list_providers(
                    &self,
                ) -> Vec<crate::domain::models::provider::ProviderDescriptor> {
                    self.registry.list_providers()
                }
                fn list_models_by_provider(
                    &self,
                    provider_id: &str,
                ) -> Vec<crate::domain::models::provider::ModelDescriptor> {
                    self.registry.list_models_by_provider(provider_id)
                }
                fn list_locked_providers(
                    &self,
                ) -> Vec<crate::domain::models::provider::LockedProvider> {
                    self.registry.list_locked()
                }
                fn discovery_status(
                    &self,
                    provider_id: &str,
                ) -> Option<crate::domain::models::provider::DiscoveryStatus> {
                    self.registry.discovery_status(provider_id)
                }
                fn sign_in_hint(&self, provider_id: &str) -> Option<String> {
                    self.registry.sign_in_hint(provider_id)
                }
                fn get_provider(
                    &self,
                    provider_id: &str,
                ) -> Option<Arc<dyn crate::domain::ports::StreamingProvider>> {
                    self.router.get_provider(provider_id)
                }
                fn set_active_provider(
                    &self,
                    provider_id: &str,
                ) -> Result<(), crate::domain::errors::ProviderError> {
                    self.router.set_active(provider_id)
                }
                fn now_unix(&self) -> i64 {
                    crate::infrastructure::clock_util::now_unix()
                }
                fn today_start_unix_ms(&self) -> i64 {
                    crate::infrastructure::clock_util::today_start_unix_ms()
                }
            }

            let model_router: Arc<dyn crate::domain::ports::ProviderInfoPort> =
                Arc::new(StartupProviderInfo {
                    router: router.clone(),
                    registry: provider_registry.clone(),
                });

            // ToolScheduler for the runner (child body is v0 no-op; scheduler unused until 10.7)
            let subagent_scheduler = crate::domain::services::tool_scheduler::ToolScheduler::new(
                security.clone(),
                _tools_direct.clone(),
                approval_runtime.clone(),
                1024,
            );
            #[cfg(any(test, feature = "test-instrumentation"))]
            crate::adapters::tool_trace::install(&subagent_scheduler);

            // Story 23.7: the managed worktree root lives in the protected data
            // directory, outside every child write grant; only selected
            // explicitly (`[subagents].isolation = "worktree"`).
            let worktree_root = match app_config.subagents.isolation {
                crate::domain::models::SubagentIsolation::Worktree => {
                    Some(crate::infrastructure::paths::data_dir_path()?.join("worktrees"))
                }
                crate::domain::models::SubagentIsolation::Scratch => None,
            };
            let isolation_provider: Arc<dyn crate::domain::ports::IsolationProvider> =
                match &worktree_root {
                    // Source inspection and seeding run under the session sandbox;
                    // a non-enforcing sandbox makes every worktree launch refuse.
                    Some(root) => {
                        let provider = Arc::new(
                            crate::adapters::isolation::GitWorktreeIsolationProvider::with_sandbox(
                                root.clone(),
                                Arc::clone(&resolved_sandbox.manager),
                            ),
                        );
                        // Reconcile interrupted runs now and tell the operator about
                        // any that still hold a change nobody confirmed as stored.
                        let recovering = Arc::clone(&provider);
                        let notices = event_bus.clone();
                        tokio::spawn(async move {
                            if let Ok(report) = recovering.recover().await
                                && !report.quarantined.is_empty()
                            {
                                let _ = notices.emit_domain(
                                    crate::domain::events::AppEvent::SystemNotice {
                                        conversation_id: None,
                                        level: crate::domain::models::NoticeLevel::Warning,
                                        message: format!(
                                            "{} interrupted worktree run(s) hold changes that were never confirmed as stored; they are preserved under {} for manual recovery.",
                                            report.quarantined.len(),
                                            recovering.managed_root().display()
                                        ),
                                    },
                                );
                            }
                        });
                        provider as Arc<dyn crate::domain::ports::IsolationProvider>
                    }
                    None => Arc::new(
                        // Story 23.1 (review H3): scratch-dir git runs confined.
                        crate::adapters::isolation::CowIsolationProvider::default().with_sandbox(
                            Arc::clone(&resolved_sandbox.manager),
                            resolved_sandbox.session.scope.ceiling(),
                        ),
                    ),
                };
            let worktree_selected = worktree_root.is_some();
            let tools_factory_worktree_root = worktree_root;
            let tools_factory_protected = vec![workspace_path.clone(), tools_sessions_dir.clone()];
            let tools_factory_storage = tools_storage.clone();
            let tools_factory_sandbox_slot = sandbox_slot.clone();
            let tools_factory_sandbox_policy = sandbox_policy_ref.clone();
            let tools_factory_skill_activator = skill_activator.clone();
            let tools_factory_skill_cache = shared_skill_cache.clone();
            let tools_factory_plan_manager = plan_manager.clone();
            let tools_factory_domain_tx = domain_tx.clone();
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            let tools_factory_sessions_dir = tools_sessions_dir.clone();
            let tools_factory_store_address = Arc::clone(&store_address);
            let tools_factory_resolved_sandbox = resolved_sandbox.clone();
            let tools_factory: Arc<
                dyn Fn(
                        &std::path::Path,
                    ) -> Result<
                        Arc<dyn crate::domain::ports::ToolSetPort>,
                        crate::domain::models::SubagentError,
                    > + Send
                    + Sync,
            > = Arc::new(move |workspace| {
                let path = std::fs::canonicalize(workspace).map_err(|error| {
                    crate::domain::models::SubagentError::Internal(format!(
                        "isolated workspace canonicalization failed: {error}"
                    ))
                })?;
                // Story 23.7 (AC2): a worktree child gets its own sandbox,
                // opened after its checkout exists: write set = its checkout
                // (plus non-overlapping session roots), never the source, the
                // managed store, sibling checkouts or the session store.
                // With worktree isolation selected EVERY isolated workspace is a
                // worktree checkout and gets child confinement; a managed root
                // that no longer holds the checkout (retargeted symlink) refuses
                // instead of silently selecting the session sandbox.
                let managed_root = match &tools_factory_worktree_root {
                    Some(root) => {
                        let canonical = std::fs::canonicalize(root).map_err(|_| {
                            crate::domain::models::SubagentError::Internal(
                                "the managed worktree root is unavailable".to_string(),
                            )
                        })?;
                        if !path.starts_with(&canonical) {
                            return Err(crate::domain::models::SubagentError::Internal(
                                "the checkout is not under the managed worktree root".to_string(),
                            ));
                        }
                        Some(canonical)
                    }
                    None => None,
                };
                let (child_sandbox, child_slot, child_policy) = match managed_root {
                    Some(root) => {
                        let mut protected = tools_factory_protected.clone();
                        protected.push(root);
                        let child = tools_factory_resolved_sandbox
                            .for_child_checkout(&path, &protected)
                            .map_err(|error| {
                                crate::domain::models::SubagentError::Internal(format!(
                                    "worktree child confinement unavailable: {error}"
                                ))
                            })?;
                        // The tool adapter shares the live session policy cell: the
                        // child's own ceiling is applied inside its sandbox manager.
                        let slot = child.slot();
                        (child, slot, tools_factory_sandbox_policy.clone())
                    }
                    None => (
                        tools_factory_resolved_sandbox.clone(),
                        tools_factory_sandbox_slot.clone(),
                        tools_factory_sandbox_policy.clone(),
                    ),
                };
                tools_factory_store_address
                    .validate_binding(&path, &child_sandbox.session.scope.writable_roots)
                    .map_err(|error| {
                        crate::domain::models::SubagentError::Internal(format!(
                            "isolated workspace session store validation failed: {error:#}"
                        ))
                    })?;
                let storage = tools_factory_storage.clone();
                #[cfg(all(target_os = "linux", feature = "sandbox"))]
                let (storage, isolated) = {
                    use std::os::unix::fs::OpenOptionsExt as _;
                    let manager = child_slot.load();
                    if crate::adapters::workspace_worker::WorkspaceBinding::of(&***manager)
                        .is_some()
                    {
                        let attach = || -> anyhow::Result<_> {
                            let path = path.clone();
                            let root = std::fs::OpenOptions::new()
                                .read(true)
                                .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
                                .open(&path)?;
                            child_sandbox
                                .verify_session_store(&tools_factory_store_address, &path)?;
                            tools_factory_store_address.verify_held_workspace(&path, &root)?;
                            let binding = crate::adapters::workspace_worker::WorkspaceBinding::new(
                                path.clone(),
                                root,
                            )?;
                            let checked =
                                binding.checked_for_store(&tools_factory_store_address)?;
                            let isolated_storage = FileSystemStorage::with_workspace_root(
                                tools_factory_sessions_dir.clone(),
                                path.clone(),
                            )
                            .with_file_worker(checked)?;
                            Ok((Arc::new(isolated_storage) as Arc<dyn StoragePort>, binding))
                        };
                        let (storage, binding) = attach().map_err(|error| {
                            crate::domain::models::SubagentError::Internal(format!(
                                "isolated workspace file authority unavailable: {error:#}"
                            ))
                        })?;
                        (storage, Some(binding))
                    } else {
                        (storage, None)
                    }
                };
                #[cfg(all(target_os = "linux", feature = "sandbox"))]
                let adapter_workspace = isolated
                    .as_ref()
                    .map(|binding| binding.path().to_path_buf())
                    .unwrap_or_else(|| workspace.to_path_buf());
                #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
                let adapter_workspace = workspace.to_path_buf();
                let mut adapter = crate::adapters::toolset_adapter::ToolSetAdapter::new(
                    adapter_workspace,
                    storage,
                    child_slot,
                    child_policy,
                );
                #[cfg(all(target_os = "linux", feature = "sandbox"))]
                if let Some(binding) = isolated {
                    // The isolated runner does not register external skill roots.
                    adapter.set_file_worker(
                        binding.worker(),
                        binding.path().to_path_buf(),
                        Arc::new(crate::adapters::noop::NoOpSecurity),
                    );
                }
                if tools_factory_worktree_root.is_some() {
                    // A worktree child's descendants must not outlive their command.
                    adapter.set_reap_descendants();
                }
                adapter.set_activator(tools_factory_skill_activator.clone());
                adapter.set_skill_cache(tools_factory_skill_cache.clone());
                adapter.set_plan_manager(tools_factory_plan_manager.clone());
                adapter.set_event_tx(tools_factory_domain_tx.clone());
                Ok(Arc::new(adapter) as Arc<dyn crate::domain::ports::ToolSetPort>)
            });

            let artifact_store = Arc::new(crate::adapters::artifact::FileSystemArtifactStore::new(
                &workspace_path,
            ));
            let artifact_host =
                crate::infrastructure::subagent::current_host_binding(&workspace_path);
            #[cfg(feature = "session-visit")]
            let session_history = Arc::new(
                crate::infrastructure::subagent::session_history::SessionHistory::new(
                    node_journal.clone(),
                    artifact_store.clone(),
                    artifact_host.clone(),
                ),
            );
            let runner = crate::adapters::subagent::InProcessSubagentRunner::new(
                router.clone() as Arc<dyn crate::domain::ports::StreamingProvider>,
                tools_storage.clone(),
                security.clone(),
                _tools_direct.clone(),
                approval_runtime.clone(),
                subagent_scheduler,
                event_bus.clone(),
                subagent_registry.clone(),
                sandbox_policy_ref.clone(),
                spool.clone(),
                authority_provider.clone(),
                root_authority.clone(),
            )
            .with_isolation(workspace_path.clone(), isolation_provider, tools_factory)
            .with_ledger(usage_ledger.clone())
            .with_effort_config(Arc::new(app_config.clone()));
            // Story 24.5: the operator's external ACP agents, only when they registered some.
            // Their peers run under the session sandbox's limits and never see the workspace
            // except through the broker.
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            let runner = match crate::infrastructure::paths::data_dir_path()
                .ok()
                .and_then(|data| {
                    crate::adapters::acp_client::ExternalAgents::load(
                        &config_dir,
                        &workspace_path,
                        vec![data.clone(), tools_sessions_dir.clone()],
                        data.join("acp-runtime"),
                        resolved_sandbox.slot(),
                    )
                }) {
                Some(agents) => runner.with_external_agents(agents),
                None => runner,
            };
            // Story 23.7 (AC5): per-child allowances apply only when configured.
            let child_budget = crate::infrastructure::subagent::ChildBudgetPolicy::new(
                app_config.subagents.child_token_limit,
                app_config.subagents.child_cost_limit_micros,
                app_config.pricing.clone(),
            );
            let child_accounting = child_budget.is_some();
            let runner = match child_budget {
                Some(policy) => runner.with_child_budget(policy),
                None => runner,
            };
            let runner = match app_config.subagents.child_time_limit_secs {
                Some(secs) => runner.with_child_time_limit(std::time::Duration::from_secs(secs)),
                None => runner,
            };
            // Story 23.8: child attempts record spans through the same (stateless)
            // recorder the foreground turn uses, only when capture is on.
            let runner = if record_local_traces {
                runner.with_trace_recorder(
                    crate::adapters::ledger::local_trace::FileTraceRecorder::for_run(),
                )
            } else {
                runner
            };
            #[cfg(feature = "session-visit")]
            let runner = runner.with_session_history(session_history.clone());
            let runner: Arc<dyn crate::domain::ports::SubagentRunner> = Arc::new(runner);

            // Story 14.3 — fork-join orchestrator, bound to the SAME ports as
            // the runner (AC8: drives children through the SubagentRunner port,
            // never a concrete impl). The executor is the multi-node
            // generalization of the single-turn driver; the coordinator's turn
            // loop invokes `run_fork_join` when it fans out (the trigger — a
            // model fan-out intent — is the connection point wired with the
            // turn-loop integration).
            let supervisor = Arc::new(
                crate::infrastructure::supervisor::Supervisor::new(
                    crate::domain::models::FORK_JOIN_SPAWN_CAP,
                    crate::domain::models::FORK_JOIN_SPAWN_CAP,
                    authority_ledger.clone(),
                    root_authority.clone(),
                    orchestration_clock.clone(),
                    event_bus.clone(),
                )
                .with_journal(node_journal.clone())
                .with_nodes(
                    subagent_registry.clone() as Arc<dyn crate::domain::ports::SupervisedNodes>
                ),
            );
            let recovered_occupancy = subagent_registry
                .list()
                .await
                .into_iter()
                .filter(|entry| {
                    matches!(
                        entry.current_status,
                        crate::domain::models::NodeState::Running
                            | crate::domain::models::NodeState::Waiting
                    )
                })
                .count();
            supervisor
                .derive_recovered_occupancy(recovered_occupancy)
                .await
                .map_err(|error| anyhow::anyhow!(error.to_string()))?;
            // 17.5b (Task 6): wire the input-request artifact sink into every
            // MCP task runtime. The coordinator authority + host are
            // orchestrator-only fields; the sink impl supplies them so the
            // adapter stays free of authority plumbing.
            #[cfg(feature = "mcp")]
            {
                let sink_room: Arc<dyn crate::domain::ports::RoomJournal> =
                    Arc::new(crate::infrastructure::subagent::NodeRoomJournal::new(
                        node_journal.clone(),
                        Some(domain_tx.clone()),
                    ));
                let sink: Arc<dyn crate::domain::ports::ArtifactSink> =
                    Arc::new(crate::infrastructure::subagent::JournalArtifactSink::new(
                        artifact_store.clone(),
                        sink_room,
                        root_authority.id,
                        artifact_host.clone(),
                        crate::domain::models::AgentId::local_operator(),
                    ));
                for runtime in &mcp_task_runtimes {
                    runtime.set_artifact_sink(sink.clone());
                }
            }
            let patch_merge_back =
                Arc::new(crate::infrastructure::orchestrator::PatchMergeBack::new(
                    workspace_path.clone(),
                    artifact_store.clone(),
                    node_journal.clone(),
                    event_bus.clone(),
                    // Story 23.1 (review H3): workspace git runs confined.
                    Arc::new(crate::adapters::merge_back::GitPatchApplier::with_sandbox(
                        Arc::clone(&resolved_sandbox.manager),
                        resolved_sandbox.session.scope.ceiling(),
                    )),
                ));
            patch_apply_executor = Some(patch_merge_back.clone()
                as std::sync::Arc<dyn crate::domain::ports::PatchApplyExecutor>);
            patch_apply_resolver = Some(patch_merge_back.clone()
                as std::sync::Arc<dyn crate::domain::ports::PatchApplyResolver>);
            // Story 17.3c (D1): preserve the pre-isolation direct-write
            // contract — user-originated fanout edits auto-apply through the
            // journal-authoritative gate; self-originated stay review-gated.
            //
            // ⚑ Story 18.3a-c (AC4): bound to a `let` rather than written
            // inline, because the SAME value now reaches two consumers — the
            // executor's apply path and the operator-facing row annotation.
            // `DF-18-3a-MERGEBACK-POLICY-VISIBILITY` requires the explainer to
            // be "sourced from the same resolver the apply path uses"; a second
            // literal here would be the drift it exists to prevent.
            let merge_back_policy = crate::domain::services::patch_review::MergeBackPolicy {
                auto_approve_user_originated: true,
            };
            // Story 18.3a-c (AC5): the TUI's verdict verb needs the store and
            // the merge-back service, both of which the executor is about to
            // take ownership of. Clone the `Arc`s BEFORE the move; the port is
            // handed to the composition root's `AppState` slot below.
            patch_review_recorder = Some(std::sync::Arc::new(
                crate::infrastructure::orchestrator::JournalPatchReview::new(
                    patch_merge_back.clone(),
                    artifact_store.clone(),
                    merge_back_policy,
                ),
            )
                as std::sync::Arc<dyn crate::domain::ports::PatchReviewRecorder>);
            // Story 23.6: the provider reads the live trusted snapshot per
            // launch (a /config reload applies to children launched after it),
            // and also resolves fork/join spoke routes for the executor.
            let subagent_provider = crate::adapters::subagent::SubagentProvider::new(
                runner.clone(),
                subagent_registry.clone(),
                agent_registry,
                model_router,
                spool.clone(),
            )
            .with_live_failover(app_config_swap.clone());
            let subagent_provider = if child_accounting {
                subagent_provider.with_child_accounting()
            } else {
                subagent_provider
            };
            let subagent_provider = if worktree_selected {
                subagent_provider.refusing_isolated_direct_tasks()
            } else {
                subagent_provider
            };
            #[cfg(feature = "session-visit")]
            let subagent_provider = subagent_provider.with_session_history(session_history);
            // Story 27.2: background tasks exist only where the operator's user profile opted
            // in. This is the one interactive composition (`ask`, ACP and the daemon compose
            // elsewhere and never reach here), so nothing else can switch them on.
            let owned_selection = profile_resolver_arc
                .resolve_active()
                .map(|profile| profile.selection)
                .unwrap_or_default();
            let owned_policy = crate::adapters::subagent::owned_tasks::OwnedTaskPolicy::load(
                &owned_selection,
                &workspace_path,
            );
            for message in owned_policy.notices {
                tracing::warn!("{message}");
                let _ = event_bus.emit_domain(AppEvent::SystemNotice {
                    conversation_id: None,
                    level: NoticeLevel::Warning,
                    message,
                });
            }
            let subagent_provider = match owned_policy.policy {
                Some(policy) => subagent_provider.with_owned_policy(policy),
                None => subagent_provider,
            };
            let subagent_provider = Arc::new(subagent_provider);
            subagent_provider
                .set_authority(authority_provider.clone(), root_authority.clone())
                .await;
            owned_grant = Some(root_authority.clone());

            let fork_join_executor = Arc::new(
                crate::infrastructure::orchestrator::ForkJoinExecutor::new(
                    runner,
                    authority_provider.clone(),
                    authority_ledger.clone(),
                    event_bus.clone(),
                    orchestration_clock,
                    root_authority.clone(),
                )
                .with_journal(node_journal.clone())
                .with_supervisor(supervisor)
                .with_artifact_store(artifact_store, artifact_host)
                .with_patch_merge_back(patch_merge_back)
                .with_merge_back_policy(merge_back_policy)
                .with_permission_source(security.clone())
                .with_spoke_router(subagent_provider.clone())
                // Story 24.5: each governed dispatch group opens its own durable work-record
                // task under the live coordinator grant, when this host records work.
                .with_dispatch_admitter(tools_storage.work_records().map(|port| {
                    let scope = crate::infrastructure::runtime::work_record::WorkScope::new(
                        crate::domain::models::work_record::Surface::Tui,
                        Arc::new(resolved_sandbox.session.clone()),
                        &workspace_path,
                        &app_config,
                    );
                    let route_provider = router.clone();
                    let route_security = security.clone();
                    let route_model = app_config.model.clone();
                    crate::infrastructure::runtime::work_record::HostDispatchAdmitter::new(
                        port,
                        scope,
                        Arc::new(
                            move || crate::infrastructure::runtime::work_record::HostRoute {
                                provider: route_provider.provider_id(),
                                model: route_model.clone(),
                                tier: crate::domain::models::work_record::Tier::Flagship,
                                mode: route_security.current_mode(),
                            },
                        ),
                        domain_tx.clone(),
                    ) as Arc<dyn crate::domain::ports::DispatchAdmitter>
                })),
            );
            let orchestrator_inner: Arc<dyn crate::domain::ports::Orchestrator> =
                fork_join_executor.clone();
            orchestrator = Some(orchestrator_inner);

            composite.set_subagent_provider(subagent_provider);

            // Resume only after composition is complete. The wave runs under a
            // supervised Tokio task so a long-lived provider cannot block
            // application startup; the durable claim prevents another process
            // from selecting the same park concurrently.
            if let Some(recovery_report) = recovery_report
                && !recovery_report.parked.is_empty()
            {
                let resume_executor = fork_join_executor.clone();
                tokio::spawn(async move {
                    match resume_executor.resume_fork_join_run(&recovery_report).await {
                        Ok(resumed) if !resumed.is_empty() => {
                            tracing::info!(
                                waves = resumed.len(),
                                "resumed durably parked fork-join wave(s) after restart"
                            );
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                "fork-join resumption failed; parked spokes remain durable for the next restart"
                            );
                        }
                    }
                });
            }

            // Story 14-4a (AC5, CS-1) — re-store the agent_message_bus slot with
            // a LocalMessageBus wired to the REAL subagent_registry tree (not the
            // phantom Default::default() empty tree composed at AgentCore::compose).
            // This matches the 11-slot re-store pattern (sandbox, tool_exposure, etc.).
            agent_core_inner.agent_message_bus.store(Arc::new(Arc::new(
                crate::infrastructure::agent_message_bus::LocalMessageBus::new(
                    (*subagent_registry).clone(),
                    Arc::new(crate::domain::ports::RelationshipDeliveryPolicy),
                ),
            )
                as Arc<dyn crate::domain::ports::AgentMessageBus>));
        }
    }
    // PATCH-6 (review): the orchestrator stays an `Option`. A non-composite
    // toolset override legitimately has no subagent subsystem (no runner), so
    // `/fanout` surfaces a SystemNotice ("fan-out unavailable with the current
    // toolset") instead of the process panicking at startup. The normal
    // (composite-toolset) path sets it. `orchestrator` (the Option from above)
    // flows to AppState::new unchanged.

    // Deferred AppState::new — now that AgentCore is composed, create the runtime state
    // Story 9.5 — telemetry aggregator (7-day rolling window for active-ratio metrics).
    let telemetry = {
        let cache_dir = dirs::cache_dir()
            .unwrap_or_else(|| std::path::PathBuf::from(".").join(".cache"))
            .join("rustain")
            .join("telemetry");
        crate::infrastructure::telemetry::ActiveRatioWindow::new(Some(
            cache_dir.join("active_ratio_window.json"),
        ))
        .await
    };

    // Story 17.3a (Tasks 6 + 7) — composition-root opt-in point for the WASM
    // execution sandbox (`WasmIsolationBackend`, the sole file that may name the
    // concrete type). Party ruling N4: there is NO untrusted-tool/extension
    // population in rustain today, so this binding is intentionally inert —
    // `None`, not configured — and NO production tool dispatch routes through
    // it. When such a population exists (Epic 18 territory), construct
    // `crate::adapters::wasm::WasmIsolationBackend` here and inject the
    // `Arc<dyn ExecutionSandbox>` BELOW `ToolSetPort::execute`; the approval
    // seam (`ApprovalRuntime` / `PermissionMode`) and `ToolScheduler` stay
    // untouched ("subprocess-today → WASM-later changes no call site"). The
    // proving consumer for 17.3a is the adversarial fixture suite, not this
    // call site (`tests/wasm_execution_sandbox.rs`).
    #[cfg(feature = "wasm-sandbox")]
    let _execution_sandbox: Option<std::sync::Arc<dyn crate::domain::ports::ExecutionSandbox>> =
        None;

    #[cfg(feature = "meta-search")]
    let catalog_registry_for_app_state = _catalog_registry.clone();

    let (mut app_state, domain_rx) = AppState::new(
        event_bus,
        domain_rx,
        approval_runtime.clone(),
        sandbox_policy_ref,
        plan_manager.clone(),
        plan_injector.clone(),
        provider_swap,
        provider_registry.clone(),
        usage_ledger,
        budget_state_store,
        app_config_swap.clone(),
        agent_core_inner,
        orchestrator,
        compose_snapshot,
        profile_resolver_swap,
        cli_snapshot,
        cli_config_overrides.clone(),
        telemetry,
        #[cfg(feature = "meta-search")]
        catalog_registry_for_app_state,
    );
    // Story 18.2 (AC3): the transparency read seam. Assigned after
    // construction rather than passed positionally — `AppState::new` already
    // takes 19 arguments and a 20th buys nothing.
    app_state.transparency = journal_reader.clone().map(|reader| {
        Arc::new(
            crate::infrastructure::transparency::TransparencyService::new(
                reader,
                workspace_path.clone(),
            ),
        )
    });
    // Story 18.3a (AC4): the room-role projection's holder. Bound to the same
    // read side of the same one journal — no second store. It refolds on a
    // high-water sequence compare before every `/room role` read and decision,
    // so a grant or revocation appended by any writer takes effect without a
    // restart (18.3d's shipped defect was exactly the missing half of this).
    if let Some(reader) = journal_reader {
        app_state.room_roles =
            Arc::new(crate::adapters::policy::JournalRoomRoleProjection::with_reader(reader));
    }
    // Story 18.3a-c (AC5): the verdict verb's port slot. Carries the SAME
    // `PatchMergeBack`, the SAME `ArtifactStore` and the SAME `MergeBackPolicy`
    // the fork-join executor was composed with, cloned above before the move —
    // so the surface and the apply path can never be reading two different
    // stores or describing two different policies.
    app_state.patch_review = patch_review_recorder;
    app_state.patch_apply = patch_apply_executor;
    app_state.patch_resolve = patch_apply_resolver;
    #[cfg(feature = "a2a")]
    {
        app_state.a2a_send = a2a_send_runtime;
        app_state.team_proposals = team_proposals;
    }

    if let Err(e) = storage.ensure_dir().await {
        tracing::warn!("Failed to create sessions directory: {}", e);
        let _ = domain_tx.send(AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Warning,
            message: format!("Session persistence unavailable: {}", e),
        });
    }

    // D-24 B scratch sweep, then DF-109 (AC3) reconciliation of rewind transactions
    // interrupted by a crash. Both must run before session restoration so that recovered
    // conversations are in a consistent state when we attempt to load them.
    recover_sessions_store(storage.as_ref()).await;

    // Session restoration: --new skips restore, --session <id> loads specific session
    // recovery_prompt: Some((title, token_count)) if crash detected
    let (restored_conversation, recovery_prompt) = if cli.new {
        tracing::info!("Starting new session (--new flag)");
        (None, None)
    } else if let Some(ref session_id) = cli.session {
        // Validate --session <id> exists BEFORE terminal setup
        match storage.load_conversation_with_exit(session_id).await {
            Ok(Some((conv, _clean_exit))) => {
                tracing::info!(
                    "Restored specific session: {} ({} messages)",
                    conv.title.as_str(),
                    conv.messages.len()
                );
                // Don't show recovery prompt for explicit --session restore
                (Some(conv), None)
            }
            Ok(None) => {
                eprintln!("Error: session '{}' not found", session_id);
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("Error: failed to load session '{}': {}", session_id, e);
                std::process::exit(1);
            }
        }
    } else {
        // Default: load most recent session with crash detection
        match storage.list_conversations().await {
            Ok(summaries) if !summaries.is_empty() => {
                let most_recent = &summaries[0];
                match storage.load_conversation_with_exit(&most_recent.id).await {
                    Ok(Some((conv, clean_exit))) => {
                        tracing::info!(
                            "Restored session: {} ({} messages, clean_exit={})",
                            conv.title.as_str(),
                            conv.messages.len(),
                            clean_exit,
                        );
                        let recovery = if !clean_exit && !conv.messages.is_empty() {
                            // Crash detected: prepare recovery prompt info
                            let title = if conv.title.is_empty() {
                                "Untitled".to_string()
                            } else {
                                conv.title.clone()
                            };
                            let token_count = conv
                                .messages
                                .last()
                                .and_then(|m| m.token_count)
                                .unwrap_or(0);
                            Some((title, token_count))
                        } else {
                            None
                        };
                        (Some(conv), recovery)
                    }
                    Ok(None) => {
                        tracing::warn!("Session file listed but not loadable");
                        (None, None)
                    }
                    Err(e) => {
                        tracing::warn!("Failed to load last session: {}", e);
                        (None, None)
                    }
                }
            }
            _ => (None, None),
        }
    };

    let storage_port = tools_storage;

    signals::set_shutdown_sender(app_state.event_bus.domain_tx.clone());
    signals::set_event_bus(app_state.event_bus.clone());
    signals::set_session_cancel(app_state.session_cancel.clone());
    signals::install_signal_handlers().await;

    // 5e. Construct clipboard adapter
    #[cfg(feature = "clipboard")]
    let clipboard: Arc<dyn ClipboardPort> =
        Arc::new(crate::adapters::clipboard_adapter::ArboardClipboard::new());
    #[cfg(not(feature = "clipboard"))]
    let clipboard: Arc<dyn ClipboardPort> =
        Arc::new(crate::adapters::clipboard_adapter::NoOpClipboard::new());

    // 7. Setup terminal (mouse capture gated by config + RUSTAIN_NO_MOUSE env. Story 16.8, AC14)
    let mouse_enabled = app_config_swap.load().mouse.capture
        && crate::infrastructure::utils::env_var_trimmed("RUSTAIN_NO_MOUSE")
            != Some("1".to_string());
    let mut tui = terminal::setup(mouse_enabled)?;

    // P13: AC14 first-launch hint — if mouse capture is active, inform the user.
    if mouse_enabled {
        let _ = domain_tx.send(AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Info,
            message: "Mouse scroll enabled. Hold Shift to select text for copy.".to_string(),
        });
    }

    // Story 9.1 — MCP lazy-connect: spawn after terminal setup, before event loop (NFR10).
    #[cfg(feature = "mcp")]
    {
        use crate::adapters::composite_toolset_adapter::CompositeToolsetAdapter;
        if let Some(composite) = tools.as_any().downcast_ref::<CompositeToolsetAdapter>() {
            composite.start_mcp_connections();
            // Story 9.3a — populate the capability registry (best-effort at startup;
            // the registry will also populate via McpCatalogChanged events post-connect).
            if let Err(e) = composite.populate_registry().await {
                tracing::warn!(error = %e, "Capability registry population failed at startup; will retry on MCP catalog changes");
            }
            // Story 9.7 Phase B — wire catalog delta broadcast into the composite adapter
            #[cfg(feature = "meta-search")]
            if let Some(reg) = &_catalog_registry {
                composite.set_catalog_broadcast(reg.tool_sender.clone());
                let _ = capability_registry_slot.set(Arc::clone(composite.capability_registry()));
                reg.rebuild_now();
                tracing::debug!(
                    tools = composite.capability_registry().snapshot().len(),
                    "P-R2-1: initial MergedIndex built from live catalog"
                );
            }
        }
    }

    // models.dev live pricing — best-effort background refresh (60-min spaced).
    // Keeps the disk cache fresh; `config` load merges it into the effective
    // pricing map. Detached + non-blocking: failures log and retry next cycle.
    // Mirrors opencode's spaced-refresh posture.
    #[cfg(feature = "models-dev")]
    {
        let live = live.clone();
        tokio::spawn(async move {
            use crate::adapters::models_dev::{CACHE_TTL, load_cache, refresh};
            loop {
                // Skip the network fetch when the on-disk cache is still fresh —
                // avoids a blocking HTTP request on every app launch.
                let fresh = load_cache()
                    .map(|c| !c.is_stale(CACHE_TTL))
                    .unwrap_or(false);
                if !fresh {
                    match refresh().await {
                        Ok(_) => live.remerge().await,
                        Err(error) => {
                            tracing::warn!(%error, "models.dev refresh failed; will retry")
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_secs(60 * 60)).await;
            }
        });
    }

    let recording =
        record_local_traces.then(crate::adapters::ledger::local_trace::FileTraceRecorder::for_run);
    let result = event_loop::run(
        &mut tui,
        domain_rx,
        app_state,
        router.clone(),
        router.clone(),
        security,
        tools,
        persona,
        storage_port,
        storage,
        clipboard,
        workspace_path,
        restored_conversation,
        recovery_prompt,
        skill_activator,
        agent_activator,
        approval_runtime,
        progress_tx,
        progress_rx,
        Some(refresh_tracker),
        live,
        #[cfg(feature = "mcp")]
        mcp_task_runtimes,
        recording,
        owned_grant,
    )
    .await;

    // 9. Teardown terminal (always, even on error)
    if let Err(e) = terminal::teardown(mouse_enabled) {
        tracing::error!("Terminal teardown failed: {}", e);
    }
    tracing::info!("Rustain shutdown complete.");

    result
}

/// Extract the provider construction logic for testability.
/// Use named fields — do NOT revert to a tuple alias. Story 7.6 amendment.
pub struct ProviderLayer {
    pub router: Arc<crate::adapters::provider::ProviderRouter>,
    pub registry: Arc<crate::adapters::provider::ProviderRegistry>,
    pub deferred_notices: Vec<(String, ProviderError)>,
    pub store_warning: Option<String>,
    pub active_id: String,
    /// Providers where `discover_models = true` but the kind doesn't support it (Story 7.6 AC7).
    pub unsupported_discovery: Vec<(String, String)>, // (provider_id, kind)
    pub discovery_targets: Vec<crate::adapters::model_catalog_cache::DiscoveryTarget>,
    /// Seeded catalogues republished after models.dev updates, without advertising discovery.
    pub catalogue_targets: Vec<crate::adapters::model_catalog_cache::DiscoveryTarget>,
}

pub fn init_provider_layer(app_config: &crate::domain::models::AppConfig) -> ProviderLayer {
    use crate::infrastructure::live_providers::{Gated, apply_gated, discovers, gate_entry};
    use crate::infrastructure::provider_availability::{
        Availability, ProviderOrigin, availability, effective_providers,
    };
    let provider_registry = Arc::new(crate::adapters::provider::ProviderRegistry::new());
    let (snapshot, store_warning) =
        match crate::adapters::auth_store::FileAuthStore::try_snapshot_sync() {
            Ok(snapshot) => (snapshot, None),
            Err(error) => (Default::default(), Some(error.to_string())),
        };
    let entries = effective_providers(app_config);
    let initial_id = entries
        .iter()
        .find(|entry| {
            entry.origin == ProviderOrigin::Config
                && entry.cfg.enabled
                && matches!(
                    availability(
                        entry,
                        &snapshot,
                        &crate::infrastructure::utils::env_var_trimmed
                    ),
                    Availability::Locked { .. }
                )
        })
        .map(|entry| entry.id.clone())
        .unwrap_or_else(|| "anthropic".into());
    let router = Arc::new(crate::adapters::provider::ProviderRouter::new(
        initial_id.clone(),
    ));
    let mut deferred_notices = Vec::new();
    let mut unsupported_discovery = Vec::new();
    let mut discovery_targets = Vec::new();
    let mut catalogue_targets = Vec::new();
    let mut first_config = None;
    let mut anthropic_routed = false;
    for entry in entries.into_iter().filter(|entry| entry.cfg.enabled) {
        let gated = gate_entry(&entry, &snapshot, app_config);
        apply_gated(&provider_registry, &router, &entry.id, &gated);
        match gated {
            Gated::Locked { .. } => {}
            Gated::Built { provider, target } => {
                if entry.origin == ProviderOrigin::Config && first_config.is_none() {
                    first_config = Some(provider.provider_id());
                }
                anthropic_routed |= provider.provider_id() == "anthropic";
                catalogue_targets.push(target.clone());
                if discovers(&entry) {
                    discovery_targets.push(target);
                } else if entry.cfg.discover_models {
                    unsupported_discovery.push((entry.id.clone(), entry.kind().to_owned()));
                }
            }
            Gated::Failed(error) => deferred_notices.push((entry.id.clone(), error)),
        }
    }
    // A routable default keeps serving; a locked configured entry names the
    // missing login only when nothing usable would otherwise be active.
    let active_id = first_config.unwrap_or_else(|| {
        if anthropic_routed {
            "anthropic".into()
        } else {
            initial_id
        }
    });
    if let Err(error) = router.set_active(&active_id) {
        tracing::debug!("Default provider is not available: {error}");
    }
    ProviderLayer {
        router,
        registry: provider_registry,
        deferred_notices,
        store_warning,
        active_id,
        unsupported_discovery,
        discovery_targets,
        catalogue_targets,
    }
}

/// Build the Anthropic provider from environment variables (legacy fallback).
///
/// Auth precedence (CC-compatible): `ANTHROPIC_AUTH_TOKEN` > `ANTHROPIC_API_KEY`.
/// - `ANTHROPIC_AUTH_TOKEN` → `Authorization: Bearer {token}` (gateways/proxies)
/// - `ANTHROPIC_API_KEY` → `X-Api-Key: {key}` (direct Anthropic)
pub(crate) fn build_anthropic_provider_from_env(
    config: &crate::domain::models::AppConfig,
) -> Result<Arc<dyn StreamingProvider>> {
    #[cfg(feature = "anthropic")]
    {
        let lookup = crate::infrastructure::utils::env_var_trimmed;
        let base_url = crate::infrastructure::provider_factory::anthropic_base_url(None, &lookup);
        let handle = match crate::infrastructure::provider_factory::anthropic_handle(
            "anthropic",
            vec!["ANTHROPIC_AUTH_TOKEN".into(), "ANTHROPIC_API_KEY".into()],
            &base_url,
            None,
        ) {
            Ok(handle) => handle,
            Err(crate::domain::errors::ProviderError::AuthenticationFailed) => anyhow::bail!(
                "No API key found.\n\n\
                 Set one of:\n\
                 \n\
                 export ANTHROPIC_API_KEY=sk-ant-...       # Direct Anthropic\n\
                 export ANTHROPIC_AUTH_TOKEN=your-key       # Anthropic-compatible gateway\n\
                 rustain auth login anthropic               # Store via auth.json\n\
                 \n\
                 Get your API key at: https://console.anthropic.com/"
            ),
            Err(error) => return Err(error.into()),
        };
        // Stored subscriptions and login keys outrank env; warn only when env Bearer wins.
        if lookup("ANTHROPIC_AUTH_TOKEN").is_some()
            && lookup("ANTHROPIC_API_KEY").is_some()
            && crate::adapters::cli::auth::source_for(
                "anthropic",
                &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_API_KEY"],
                &crate::adapters::auth_store::FileAuthStore::snapshot_sync(),
                &lookup,
                crate::infrastructure::provider_factory::row_policy(
                    "anthropic",
                    "anthropic",
                    &base_url,
                ),
            )
            .is_some_and(|selected| {
                matches!(
                    &selected.source,
                    crate::domain::models::AuthSource::Env { var } if var == "ANTHROPIC_AUTH_TOKEN"
                )
            })
        {
            tracing::warn!(
                "Both ANTHROPIC_AUTH_TOKEN and ANTHROPIC_API_KEY are set; using ANTHROPIC_AUTH_TOKEN (Bearer auth)"
            );
        }
        let adapter = crate::adapters::anthropic::AnthropicAdapter::with_credential(
            crate::adapters::anthropic::AnthropicCredential::Resolved(handle),
            config.model.clone(),
            Some(base_url),
        )
        .map_err(|e| anyhow::anyhow!("Failed to create Anthropic adapter: {}", e))?;
        tracing::info!("Anthropic provider initialized (model: {})", config.model);
        Ok(Arc::new(adapter))
    }

    #[cfg(not(feature = "anthropic"))]
    {
        let _ = config;
        tracing::warn!("No provider feature enabled — using NoOp provider");
        Ok(Arc::new(crate::adapters::noop::NoOpProvider))
    }
}

/// Spawn a background periodic catalog refresh timer (Story 7.7 AC3).
///
/// Fires every 4 hours aligned to UTC hour boundaries (00:00, 04:00, 08:00, ...).
/// Each tick re-fetches the roster of every *current* live discovery target, so
/// a provider unlocked by an in-process sign-in is refreshed too, including when
/// the TUI started with none.
pub fn spawn_periodic_catalog_refresh(
    live: Arc<crate::infrastructure::live_providers::LiveProviders>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        use chrono::Timelike;

        // Align to next UTC 4h boundary
        let now = chrono::Utc::now();
        let current_hour = now.hour();
        let next_boundary_hour = ((current_hour / 4) + 1) * 4;
        let next_boundary = if next_boundary_hour >= 24 {
            // Roll to next day at 00:00 UTC
            now.date_naive()
                .succ_opt()
                .unwrap_or(now.date_naive())
                .and_hms_opt(0, 0, 0)
                .map(|dt| dt.and_utc())
                .unwrap_or(now + chrono::Duration::hours(4))
        } else {
            now.date_naive()
                .and_hms_opt(next_boundary_hour, 0, 0)
                .map(|dt| dt.and_utc())
                .unwrap_or(now + chrono::Duration::hours(4))
        };

        let until_first = (next_boundary - now)
            .to_std()
            .unwrap_or(std::time::Duration::from_secs(3600 * 4));
        tracing::info!(
            "Periodic catalog refresh: first tick in {:.1}m (next UTC boundary {:02}:00)",
            until_first.as_secs_f64() / 60.0,
            next_boundary_hour % 24,
        );

        tokio::time::sleep(until_first).await;

        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600 * 4));

        loop {
            interval.tick().await;
            tracing::info!("Periodic catalog refresh tick");
            live.periodic_tick().await;
        }
    })
}

/// The startup notice explaining the preview profile's fallbacks.
#[must_use]
pub fn preview_profile_notice(profile_name: &str) -> String {
    format!(
        "Profile '{profile_name} (preview)': preview mode uses the terminal channel instead of Telegram and does not run cron jobs."
    )
}

/// The startup warning when `auth.json` cannot be read.
#[must_use]
pub fn auth_store_warning(error: &str) -> String {
    format!(
        "auth.json unreadable; stored credentials ignored: {error}. Fix or remove auth.json, then sign in again with /login."
    )
}

/// Story 9.6 — validate the `skill_exposure.kind` config value at startup.
///
/// Phase A accepts ONLY `"l1-metadata"` (the DEFAULT) and `"static-full"`.
/// `"meta-search"` produces an actionable error pointing at Story 9.7.
pub fn validate_skill_exposure(kind: &str) -> Result<(), crate::domain::errors::DomainError> {
    use crate::domain::errors::{ConfigError, DomainError};
    if kind.is_empty() {
        return Err(DomainError::Config(ConfigError::Invalid {
            field: "skill_exposure.kind".into(),
            value: "empty exposure strategy value is invalid. \
                    Accepts `\"l1-metadata\"` (the default) or `\"static-full\"` \
                    (codex-parity opt-in)."
                .to_string(),
        }));
    }
    match kind {
        "l1-metadata" | "static-full" => Ok(()),
        #[cfg(feature = "meta-search")]
        "meta-search" => Ok(()),
        #[cfg(not(feature = "meta-search"))]
        "meta-search" => Err(DomainError::Config(ConfigError::Invalid {
            field: "skill_exposure.kind".into(),
            value: "`meta-search` skill exposure strategy requires the `meta-search` cargo feature. \
                     Compile with `--features meta-search` or set `[skill_exposure].kind = \"l1-metadata\"` \
                     (the default) or remove the key entirely."
                .to_string(),
        })),
        other => Err(DomainError::Config(ConfigError::Invalid {
            field: "skill_exposure.kind".into(),
            value: format!(
                "unknown skill exposure strategy `{}`. Accepts only `\"l1-metadata\"` \
                 (default) and `\"static-full\"` (codex-parity opt-in fallback). \
                 Reserved value: `\"meta-search\"` (requires `--features meta-search`).",
                other
            ),
        })),
    }
}

/// Story 11.6 — validate the `assembler.strategy` config value at startup.
///
/// Accepts `"passthrough"` (the default) and `"windowing"`. An unknown or empty
/// name produces an actionable error rather than a silent fallback (mirrors
/// `validate_tools_exposure`). NO `GroupingConfig` threshold is configurable —
/// only the strategy name (FR121 / ADR-11-2 "zero user-visible settings").
pub fn validate_assembler_strategy(
    strategy: &str,
) -> Result<(), crate::domain::errors::DomainError> {
    use crate::domain::errors::{ConfigError, DomainError};
    match strategy.trim() {
        "passthrough" | "windowing" => Ok(()),
        "" => Err(DomainError::Config(ConfigError::Invalid {
            field: "assembler.strategy".into(),
            value: "empty assembler strategy is invalid. Accepts `\"passthrough\"` (the \
                    default) or `\"windowing\"` (within-session windowing). Remove the \
                    `[assembler]` block to use the default."
                .to_string(),
        })),
        other => Err(DomainError::Config(ConfigError::Invalid {
            field: "assembler.strategy".into(),
            value: format!(
                "unknown assembler strategy `{other}`. Accepts only `\"passthrough\"` \
                 (default, behaviour-preserving) and `\"windowing\"` (within-session \
                 grouped windowing)."
            ),
        })),
    }
}

/// Story 9.4 — validate the `tools.exposure` config value at startup.
///
/// Phase A accepts ONLY `"static-full"`. `"meta-search"` produces an actionable
/// error pointing at Story 9.7. Unknown values produce a generic error.
pub fn validate_tools_exposure(exposure: &str) -> Result<(), crate::domain::errors::DomainError> {
    use crate::domain::errors::{ConfigError, DomainError};
    if exposure.is_empty() {
        return Err(DomainError::Config(ConfigError::Invalid {
            field: "tools.exposure".into(),
            value: "\
                empty exposure strategy value is invalid. \
                Accepts only `\"static-full\"` (the default). \
                Remove `[tools]` block or set `[tools].exposure = \"static-full\"`."
                .to_string(),
        }));
    }
    match exposure {
        "static-full" => Ok(()),
        #[cfg(feature = "meta-search")]
        "meta-search" => Ok(()),
        #[cfg(not(feature = "meta-search"))]
        "meta-search" => Err(DomainError::Config(ConfigError::Invalid {
            field: "tools.exposure".into(),
            value: "`meta-search` exposure strategy requires the `meta-search` cargo feature. \
                     Compile with `--features meta-search` or set `[tools].exposure = \"static-full\"` \
                     (the default) or remove the key entirely."
                .to_string(),
        })),
        other => Err(DomainError::Config(ConfigError::Invalid {
            field: "tools.exposure".into(),
            value: format!(
                "unknown exposure strategy `{}`. Accepts only `\"static-full\"`. \
                 Reserved value: `\"meta-search\"` (requires `--features meta-search`).",
                other
            ),
        })),
    }
}

/// Story 9.5, amended by Story 23.1 — validate the `sandbox.adapter` config
/// value at startup.
///
/// Accepts `"auto"` (the default), `"landlock"` (Linux builds with the
/// `sandbox` cargo feature only; startup fails when the kernel cannot enforce
/// it) and `"noop"` (off).
pub fn validate_sandbox_adapter(adapter: &str) -> Result<(), crate::domain::errors::DomainError> {
    use crate::domain::errors::{ConfigError, DomainError};
    if adapter.is_empty() {
        return Err(DomainError::Config(ConfigError::Invalid {
            field: "sandbox.adapter".into(),
            value: "empty sandbox adapter value is invalid. \
                    Accepts `\"auto\"` (the default: Landlock on Linux when the kernel supports it), \
                    `\"landlock\"` (required: Linux only, requires `sandbox` cargo feature) \
                    or `\"noop\"` (sandbox off)."
                .to_string(),
        }));
    }
    match adapter {
        "auto" | "noop" => Ok(()),
        "landlock" => {
            #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
            {
                return Err(DomainError::Config(ConfigError::Invalid {
                    field: "sandbox.adapter".into(),
                    value: "`landlock` sandbox adapter requires the `sandbox` cargo feature \
                             AND a Linux build. Rebuild with `--features sandbox`, or set \
                             `[sandbox].adapter = \"auto\"` (the default) or `\"noop\"`."
                        .to_string(),
                }));
            }
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            Ok(())
        }
        other => Err(DomainError::Config(ConfigError::Invalid {
            field: "sandbox.adapter".into(),
            value: format!(
                "unknown sandbox adapter `{}`. Accepts only `\"auto\"` (the default), \
                 `\"landlock\"` (Linux + `sandbox` feature only) and `\"noop\"` (sandbox off).",
                other
            ),
        })),
    }
}

/// `rustain export`: runs the blocking exporter off the async workers and maps
/// the outcome. Success prints counts only; every failure is a sanitized
/// one-line stderr message and exit 1.
async fn dispatch_export(
    session_id: String,
    file: Option<PathBuf>,
    otlp_endpoint: Option<String>,
) -> Result<()> {
    let outcome = tokio::task::spawn_blocking(move || {
        crate::adapters::cli::export::run_export(
            &session_id,
            file.as_deref(),
            otlp_endpoint.as_deref(),
        )
    })
    .await;
    match outcome {
        Ok(Ok(counts)) => {
            println!(
                "exported {} usage record(s) and {} span(s)",
                counts.usage, counts.spans
            );
            Ok(())
        }
        Ok(Err(error)) => {
            eprintln!("rustain: export failed: {error}");
            Err(SubcommandExit(SubcommandExit::GENERIC).into())
        }
        Err(_) => {
            eprintln!("rustain: export failed");
            Err(SubcommandExit(SubcommandExit::GENERIC).into())
        }
    }
}

/// An operator-owned config file or profile the agent can write is refused: exit 2 with
/// the one fixed message, never a partial load.
fn exit_on_exposed_source<T>(
    loaded: Result<T, crate::domain::errors::DomainError>,
) -> Result<T, crate::domain::errors::DomainError> {
    use crate::domain::errors::{ConfigError, DomainError};
    if let Err(DomainError::Config(ConfigError::Extract { reason })) = &loaded {
        if config::FATAL_SOURCE_MESSAGES.contains(&reason.as_str()) {
            eprintln!("{reason}");
            std::process::exit(2);
        }
    }
    loaded
}
