//! Composition of the operator's hooks for a host (Story 23.2a, D-47, D-106).
//!
//! Hooks are default-off. This resolves the one operator-owned registration
//! (`<platform config base>/rustain/hooks.toml`) for a host that explicitly asks, binds
//! it to that host's enforcing sandbox and designated workspace, and returns one runner
//! for one turn. A genuinely missing registration is `Ok(None)`; every other problem
//! (unreadable, redirected, replaceable, malformed, unsupported, unconfinable) is an error
//! the host must surface, never "no hooks" and never a fallback to another source.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::domain::ports::{HookRunner, SandboxManager};

/// Locations that must stay outside anything a hook can write or a registration can
/// name: rustain's configuration (platform and effective directories, every loaded
/// trusted file), data and credential locations.
pub fn protected_locations(trusted_files: &[PathBuf]) -> Vec<PathBuf> {
    let mut protected = Vec::new();
    if let Some(base) = dirs::config_dir() {
        protected.push(base.join("rustain"));
    }
    if let Some(dir) = crate::infrastructure::utils::env_var_trimmed("RUSTAIN_CONFIG_DIR") {
        protected.push(PathBuf::from(dir));
    }
    if let Ok(data) = crate::infrastructure::paths::data_dir_path() {
        protected.push(data);
    }
    protected.extend(trusted_files.iter().cloned());
    protected
}

/// What a long-lived surface (the TUI, ACP, the daemon) needs to resolve the operator's hooks for
/// one turn: the same inputs `ask` passes to [`resolve_for_host`], held by the host and read
/// again for every turn. The registration is re-validated each time (a file that was fine at
/// startup and is replaceable now is refused now), and nothing is cached between turns.
/// The latest scoped turn's hook state and the shutdown flag, under ONE lock: installing a runner
/// and closing admission can never interleave, so no runner can appear after shutdown began.
#[derive(Default)]
struct ActiveSlot {
    closed: bool,
    hooks: Option<Arc<crate::domain::services::tool_scheduler::TurnHooks>>,
}

#[derive(Clone)]
pub struct HookHost {
    workspace: PathBuf,
    /// The resolved sandbox facts of the session, for its work record (Story 24.3).
    session: Arc<crate::domain::models::sandbox::SandboxSession>,
    sandbox: Arc<arc_swap::ArcSwap<Arc<dyn SandboxManager>>>,
    trusted_files: Vec<PathBuf>,
    writable_roots: Vec<PathBuf>,
    /// Test-only: the registration location to read instead of the platform one.
    #[cfg(any(test, feature = "test-instrumentation"))]
    location: Option<PathBuf>,
    /// The hook state of the latest scoped turn, so an owner that aborts the producer (the daemon's
    /// interrupt) can still stop and join that turn's checks before it announces the stop.
    gate: HookGate,
}

/// The hook admission gate (shutdown flag + latest turn's hook state). A long-lived host creates it
/// eagerly and shares it with every [`HookHost`] it will ever build, so closing it applies to a
/// runtime that does not exist yet.
#[derive(Clone, Default)]
pub struct HookGate(Arc<parking_lot::Mutex<ActiveSlot>>);

impl HookGate {
    /// Close admission for good, atomically with runner installation.
    pub fn close(&self) {
        self.0.lock().closed = true;
    }

    /// Stop and join the latest scoped turn's checks (bounded). Callers racing each other wait on
    /// the same runner barrier, so none returns before the tree is gone.
    pub async fn settle(&self) -> Result<(), crate::domain::ports::HookUnsettled> {
        let hooks = self.0.lock().hooks.clone();
        match hooks {
            Some(hooks) => hooks.runner().stop_and_join().await,
            None => Ok(()),
        }
    }
}

impl HookHost {
    /// `sandbox` is the session's live manager slot and `session` its resolved scope: a hook is
    /// confined by exactly the enforcing backend the session's own tools run under.
    pub fn new(
        workspace: &Path,
        sandbox: Arc<arc_swap::ArcSwap<Arc<dyn SandboxManager>>>,
        session: &crate::domain::models::sandbox::SandboxSession,
    ) -> Self {
        Self {
            workspace: workspace.to_path_buf(),
            session: Arc::new(session.clone()),
            sandbox,
            trusted_files: session.provenance.trusted_files.clone(),
            writable_roots: session.scope.writable_roots.clone(),
            #[cfg(any(test, feature = "test-instrumentation"))]
            location: None,
            gate: HookGate::default(),
        }
    }

    /// The record scope of a turn on this host's surface (Story 24.3).
    pub fn work_scope(
        &self,
        surface: crate::domain::models::work_record::Surface,
        config: &crate::domain::models::AppConfig,
    ) -> crate::infrastructure::runtime::work_record::WorkScope {
        crate::infrastructure::runtime::work_record::WorkScope::new(
            surface,
            Arc::clone(&self.session),
            &self.workspace,
            config,
        )
    }

    /// Read the registration at `location` instead of the platform one (test harnesses).
    #[cfg(any(test, feature = "test-instrumentation"))]
    pub fn with_registration_location(mut self, location: PathBuf) -> Self {
        self.location = Some(location);
        self
    }

    /// Use `gate` (shared with the host's eagerly created core) instead of a private one.
    pub fn with_gate(mut self, gate: HookGate) -> Self {
        self.gate = gate;
        self
    }

    /// Close admission for good (daemon shutdown): from now on every scope is refused. Atomic with
    /// the install of a runner.
    pub fn close_admission(&self) {
        self.gate.close();
    }

    /// Stop and join every check of the latest scoped turn (bounded by the runner): the aborting
    /// owner calls this before it publishes the turn's stop, so no check outlives the announcement.
    pub async fn settle_active(&self) -> Result<(), crate::domain::ports::HookUnsettled> {
        self.gate.settle().await
    }

    /// The hook scope for one turn: `None` when the operator registered nothing (the turn
    /// is then exactly the ordinary one); a refusal, with its reason, when a registration
    /// exists but cannot be proved trustworthy or confined (never "no hooks", never another
    /// source); otherwise the turn's own runner.
    pub fn scope_for_turn(&self) -> Option<crate::infrastructure::runtime::turn::HookScope> {
        use crate::infrastructure::runtime::turn::HookScope;
        let sandbox: Arc<dyn SandboxManager> = Arc::clone(&self.sandbox.load());
        #[cfg(any(test, feature = "test-instrumentation"))]
        let resolved = match &self.location {
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            Some(location) => resolve_at(
                Ok(location.clone()),
                &self.workspace,
                sandbox,
                &self.trusted_files,
                &self.writable_roots,
            )
            .map_err(|error| error.to_string()),
            _ => resolve_for_host(
                &self.workspace,
                sandbox,
                &self.trusted_files,
                &self.writable_roots,
            )
            .map_err(|error| error.to_string()),
        };
        #[cfg(not(any(test, feature = "test-instrumentation")))]
        let resolved = resolve_for_host(
            &self.workspace,
            sandbox,
            &self.trusted_files,
            &self.writable_roots,
        )
        .map_err(|error| error.to_string());
        match resolved {
            Ok(None) => None,
            Ok(Some(runner)) => {
                let hooks = crate::domain::services::tool_scheduler::TurnHooks::new(runner);
                let mut slot = self.gate.0.lock();
                if slot.closed {
                    Some(HookScope::Refused(
                        "hooks: the host is shutting down, no check can start".into(),
                    ))
                } else {
                    slot.hooks = Some(Arc::clone(&hooks));
                    Some(HookScope::Active(hooks))
                }
            }
            Err(reason) => Some(HookScope::Refused(reason)),
        }
    }
}

/// The runner for one turn of a host, or `None` when the operator registered no hook.
#[cfg(all(target_os = "linux", feature = "sandbox"))]
pub fn resolve_for_host(
    workspace: &Path,
    sandbox: Arc<dyn SandboxManager>,
    trusted_files: &[PathBuf],
    writable_roots: &[PathBuf],
) -> Result<Option<Arc<dyn HookRunner>>, crate::adapters::hooks::HooksError> {
    resolve_at(
        crate::adapters::hooks::platform_hooks_path(),
        workspace,
        sandbox,
        trusted_files,
        writable_roots,
    )
}

/// [`resolve_for_host`] with the platform location injected.
#[cfg(all(target_os = "linux", feature = "sandbox"))]
fn resolve_at(
    location: Result<PathBuf, crate::adapters::hooks::SourceError>,
    workspace: &Path,
    sandbox: Arc<dyn SandboxManager>,
    trusted_files: &[PathBuf],
    writable_roots: &[PathBuf],
) -> Result<Option<Arc<dyn HookRunner>>, crate::adapters::hooks::HooksError> {
    use crate::adapters::hooks::{ConfinedHookRunner, HooksError, SourceProblem, TrustGuard};
    let path = match location {
        Ok(path) => path,
        // A host with no per-user configuration location has nowhere an operator could have
        // registered a hook: that is not a new startup failure for it. It is said once, and no
        // hook runs (default-off).
        Err(error) if error.problem == SourceProblem::UnknownConfigBase => {
            tracing::warn!("{error}; no hook can be registered, none will run");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    // Absence is proved first and cheaply: with no registration nothing else is looked at, so a
    // turn with no hook costs one lookup and can never newly fail (a vanished workspace included).
    // A present registration is validated in full below.
    let Some(text) = crate::adapters::hooks::read_source(&path)? else {
        return Ok(None);
    };
    let workspace = std::fs::canonicalize(workspace)
        .map_err(|_| HooksError::Setup("hooks: the workspace could not be resolved".into()))?;
    let protected = protected_locations(trusted_files);
    let guard = TrustGuard {
        workspace: workspace.clone(),
        protected: protected.clone(),
        writable: writable_roots.to_vec(),
    };
    // A registration location the session's own tool commands can write is not an operator's:
    // a model could have planted it. Present and exposed: refused unread. Absent and exposed:
    // nothing is loaded (and nothing planted is ever trusted by a host that sees the exposure).
    if super::sandbox::registration_exposed(&path, writable_roots) {
        return if std::fs::symlink_metadata(&path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            Ok(None)
        } else {
            Err(HooksError::Setup(
                "hook registration refused: its location can be written by tool commands of this session"
                    .into(),
            ))
        };
    }
    let registry = crate::adapters::hooks::HookRegistry::parse(&text, &guard)?;
    // A file that registers nothing arms nothing.
    if registry.is_empty() {
        return Ok(None);
    }
    let runner = ConfinedHookRunner::new(registry, sandbox, workspace, protected)
        .map_err(|_| HooksError::Setup("hooks: the workspace could not be inspected".into()))?;
    Ok(Some(Arc::new(runner)))
}

#[cfg(all(test, target_os = "linux", feature = "sandbox"))]
mod tests {
    use super::*;
    use crate::adapters::hooks::{SourceError, SourceProblem};

    fn sandbox() -> Arc<dyn SandboxManager> {
        Arc::new(crate::adapters::sandbox::NoOpSandbox)
    }

    /// Round 4: the gate is owned by the long-lived host and shared with a runtime's host that is
    /// built LATER: once it is closed, that host can never install a runner.
    #[test]
    fn a_gate_closed_before_the_hosts_exists_refuses_every_later_scope() {
        use std::os::unix::fs::PermissionsExt as _;
        if !crate::adapters::sandbox::landlock::require_landlock("gate_closed_before_host", 6) {
            return;
        }
        let home = tempfile::tempdir_in(env!("HOME")).unwrap();
        let base = std::fs::canonicalize(home.path()).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
        let workspace = base.join("ws");
        std::fs::create_dir(&workspace).unwrap();
        let file = base.join("hooks.toml");
        let sh = std::fs::canonicalize("/usr/bin/sh").unwrap();
        std::fs::write(
            &file,
            format!(
                "[on_stop]\ncommand = \"{}\"\nargs = [\"-c\", \"true\"]\nread_paths = [\"/usr\"]\n",
                sh.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let gate = HookGate::default();
        let host = || {
            HookHost::new(
                &workspace,
                Arc::new(arc_swap::ArcSwap::from_pointee(sandbox())),
                &crate::domain::models::sandbox::SandboxSession::off(),
            )
            .with_registration_location(file.clone())
            .with_gate(gate.clone())
        };
        assert!(
            matches!(
                host().scope_for_turn(),
                Some(crate::infrastructure::runtime::turn::HookScope::Active(_))
            ),
            "control: an open gate installs a runner"
        );
        gate.close();
        assert!(
            matches!(
                host().scope_for_turn(),
                Some(crate::infrastructure::runtime::turn::HookScope::Refused(_))
            ),
            "a host built after the close cannot install one"
        );
    }

    #[test]
    fn with_no_registration_a_vanished_workspace_never_refuses_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("vanished-workspace");
        let missing = dir.path().join("nope/hooks.toml");
        assert!(
            resolve_at(Ok(missing), &gone, sandbox(), &[], &[])
                .unwrap()
                .is_none(),
            "absence is proved first; the workspace is never looked at"
        );
    }

    #[test]
    fn a_host_with_no_config_location_runs_no_hook_and_does_not_fail_but_other_errors_do() {
        let dir = tempfile::tempdir().unwrap();
        let unknown = SourceError {
            path: None,
            problem: SourceProblem::UnknownConfigBase,
        };
        assert!(
            resolve_at(Err(unknown), dir.path(), sandbox(), &[], &[])
                .unwrap()
                .is_none()
        );
        // Any other unprovable source stays an error, never absence.
        let broken = SourceError {
            path: Some(dir.path().join("hooks.toml")),
            problem: SourceProblem::Redirected,
        };
        assert!(resolve_at(Err(broken), dir.path(), sandbox(), &[], &[]).is_err());
        // Control: a genuinely missing registration at a real location is none.
        let missing = dir.path().join("nope/hooks.toml");
        assert!(
            resolve_at(Ok(missing), dir.path(), sandbox(), &[], &[])
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_registration_location_the_sessions_tools_can_write_is_never_loaded() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
        let file = base.join("hooks.toml");
        let roots = [base.clone()];
        // Absent and exposed: nothing to load, nothing trusted.
        assert!(
            resolve_at(Ok(file.clone()), &base, sandbox(), &[], &roots)
                .unwrap()
                .is_none()
        );
        // A (planted) file inside a writable root is refused unread, with a fixed message.
        std::fs::write(&file, "[on_stop]\ncommand = \"/bin/sh\"\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let Err(error) = resolve_at(Ok(file.clone()), &base, sandbox(), &[], &roots) else {
            panic!("exposed registration must be refused");
        };
        assert!(
            error.to_string().contains("written by tool commands"),
            "{error}"
        );
        assert!(
            !error.to_string().contains("/bin/sh"),
            "no content echo: {error}"
        );
        // Control: the same file with no exposing root is parsed (and fails on its own merits).
        let control = resolve_at(Ok(file), &base, sandbox(), &[], &[]);
        assert!(
            !matches!(&control, Err(error) if error.to_string().contains("written by tool commands")),
            "not refused for exposure without an exposing root"
        );
    }
}

/// A build without the Linux enforcing sandbox cannot confine a hook: a registration it
/// finds is refused, never ignored and never run unconfined.
#[cfg(not(all(target_os = "linux", feature = "sandbox")))]
pub fn resolve_for_host(
    _workspace: &Path,
    _sandbox: Arc<dyn SandboxManager>,
    _trusted_files: &[PathBuf],
    _writable_roots: &[PathBuf],
) -> Result<Option<Arc<dyn HookRunner>>, HooksUnsupported> {
    // Only a proven NotFound is absence; any other answer is surfaced.
    let Some(path) = dirs::config_dir().map(|base| base.join("rustain").join("hooks.toml")) else {
        return Ok(None);
    };
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(HooksUnsupported),
    }
}

#[cfg(not(all(target_os = "linux", feature = "sandbox")))]
#[derive(Debug)]
pub struct HooksUnsupported;

#[cfg(not(all(target_os = "linux", feature = "sandbox")))]
impl std::fmt::Display for HooksUnsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "hook registration found, but this build cannot confine a hook (it needs Linux and \
             the `sandbox` feature); no hook was run",
        )
    }
}
