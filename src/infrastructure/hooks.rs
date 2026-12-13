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

/// The runner for one turn of a host, or `None` when the operator registered no hook.
#[cfg(all(target_os = "linux", feature = "sandbox"))]
pub fn resolve_for_host(
    workspace: &Path,
    sandbox: Arc<dyn SandboxManager>,
    trusted_files: &[PathBuf],
) -> Result<Option<Arc<dyn HookRunner>>, crate::adapters::hooks::HooksError> {
    use crate::adapters::hooks::{ConfinedHookRunner, HooksError, SourceProblem, TrustGuard};
    let path = match crate::adapters::hooks::platform_hooks_path() {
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
    let workspace = std::fs::canonicalize(workspace)
        .map_err(|_| HooksError::Setup("hooks: the workspace could not be resolved".into()))?;
    let protected = protected_locations(trusted_files);
    let guard = TrustGuard {
        workspace: workspace.clone(),
        protected: protected.clone(),
    };
    let Some(registry) = crate::adapters::hooks::load_registry(&path, &guard)? else {
        return Ok(None);
    };
    let runner = ConfinedHookRunner::new(registry, sandbox, workspace, protected)
        .map_err(|_| HooksError::Setup("hooks: the workspace could not be inspected".into()))?;
    Ok(Some(Arc::new(runner)))
}

/// A build without the Linux enforcing sandbox cannot confine a hook: a registration it
/// finds is refused, never ignored and never run unconfined.
#[cfg(not(all(target_os = "linux", feature = "sandbox")))]
pub fn resolve_for_host(
    _workspace: &Path,
    _sandbox: Arc<dyn SandboxManager>,
    _trusted_files: &[PathBuf],
) -> Result<Option<Arc<dyn HookRunner>>, HooksUnsupported> {
    let registered = dirs::config_dir()
        .map(|base| base.join("rustain").join("hooks.toml"))
        .is_some_and(|path| std::fs::symlink_metadata(path).is_ok());
    if registered {
        Err(HooksUnsupported)
    } else {
        Ok(None)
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
