use async_trait::async_trait;

use crate::domain::models::sandbox::SandboxPolicy;

/// OS-level sandbox enforcement (ADR-06-04, amended by ADR-23-1-01).
///
/// **Orthogonal** to `PermissionMode` and `PermissionChain::check`:
/// - `PermissionMode` is the UX intent surface (`/mode` keybind).
/// - `PermissionChain::check` is the *application-layer* refusal: it asks
///   *"should the model be told no?"* and emits a permission-denied tool result
///   that the model can react to.
/// - `SandboxManager` is the *OS-layer* enforcement: it asks *"once a command
///   is spawned, what can it and everything it starts touch?"*
///
/// Both layers run; both are independent; defense-in-depth.
///
/// Two impls ship:
/// - `NoOpSandbox`: the sandbox is off, unavailable or not supported on this
///   OS. `apply` is a no-op.
/// - `LandlockSandbox` (Linux, `sandbox` cargo feature, a default feature):
///   `apply` registers a `pre_exec` closure that restricts the child with a
///   Landlock ruleset derived from the policy.
///
/// Confinement is per spawn. The rustain process itself is never confined
/// (ADR-23-1-01 §3): Landlock binds the calling thread only, and a confined
/// rustain could not write its own state.
///
/// # Conformance note
///
/// This trait MUST NOT contain `use` imports from `crate::adapters` or
/// `crate::infrastructure`. Return/adapter types are referenced via full
/// inline paths (e.g., `crate::adapters::sandbox::SandboxError`) per the
/// hexagonal dependency rule enforced by
/// `tests/conformance.rs::test_domain_no_adapter_or_infra_imports`.
#[async_trait]
pub trait SandboxManager: Send + Sync {
    /// Stable identifier for logs, the adapter-status panel (Story 8.5), and
    /// capability matching: `NoOp` or `Landlock`.
    fn kind(&self) -> crate::adapters::sandbox::SandboxAdapterKind;

    /// The Linux file worker, when the workspace was selected for enforced
    /// file operations. Other backends do not supply an authority.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    fn workspace_binding(&self) -> Option<&crate::adapters::workspace_worker::WorkspaceBinding> {
        None
    }

    /// Inspect the actual descriptors used to grant Linux write access.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    fn check_held_writable_roots(
        &self,
        _check: &mut dyn FnMut(
            &std::path::Path,
            std::os::fd::BorrowedFd<'_>,
        ) -> std::io::Result<()>,
    ) -> std::io::Result<()> {
        Ok(())
    }

    /// Story 23.7 (AC2): a manager for one child that may write exactly
    /// `writable_roots` (which hold `workspace`, when given), opened now and held for the
    /// child's lifetime. The session manager and its allowlist are unchanged.
    /// A backend that cannot enforce a distinct write set refuses, so a
    /// confined child never falls back to the session's broader grants.
    fn for_child(
        &self,
        _writable_roots: &[std::path::PathBuf],
        _workspace: Option<&std::path::Path>,
    ) -> Result<std::sync::Arc<dyn SandboxManager>, crate::adapters::sandbox::SandboxError> {
        Err(crate::adapters::sandbox::SandboxError::Unsupported {
            adapter: self.kind(),
            reason: "this adapter cannot confine a child to its own checkout".to_string(),
        })
    }

    /// Apply the policy to a `tokio::process::Command` before `spawn()`.
    ///
    /// For `NoOpSandbox`: returns `Ok(())`; the command spawns unconfined.
    ///
    /// For `LandlockSandbox`: builds the ruleset in the parent and registers a
    /// `pre_exec` closure that restricts the child between `fork()` and
    /// `execve()`; descendants inherit the domain. A restriction that is not
    /// fully enforced fails the spawn: nothing runs unconfined.
    ///
    /// Returns `SandboxError::Unsupported` for a policy the adapter cannot
    /// express (a read-only path under a writable root, or `Permissive`), and
    /// `SandboxError::RulesetBuildFailed(_)` when the ruleset cannot be built.
    async fn apply(
        &self,
        cmd: &mut tokio::process::Command,
        policy: &SandboxPolicy,
    ) -> Result<(), crate::adapters::sandbox::SandboxError>;

    /// Confine `cmd` to the strict one-document profile (Story 23.12) before
    /// `spawn()`: read-only access to `profile.read_paths` only, no writes, no
    /// network and no sockets, signals and ptrace confined to its own tree. A
    /// restriction that is not fully enforced fails the spawn.
    ///
    /// The default is `Unsupported`: a backend that cannot prove this profile
    /// runs nothing. `NoOpSandbox` therefore never launches a document child.
    async fn apply_document_only(
        &self,
        _cmd: &mut tokio::process::Command,
        _profile: &crate::domain::models::sandbox::DocumentOnlyProfile,
    ) -> Result<(), crate::adapters::sandbox::SandboxError> {
        Err(crate::adapters::sandbox::SandboxError::Unsupported {
            adapter: self.kind(),
            reason: "this sandbox cannot confine a one-document child".into(),
        })
    }

    /// Confine `cmd` to the strict external-agent profile (Story 24.5) before `spawn()`:
    /// read-only access to `profile.read_paths`, read and write access to the private
    /// scratch directory only, no network and no socket of any family, signals and ptrace
    /// confined to its own tree. A restriction that is not fully enforced fails the spawn.
    ///
    /// The default is `Unsupported`: a backend that cannot prove this profile runs
    /// nothing. `NoOpSandbox` therefore never launches an external agent.
    async fn apply_external_agent(
        &self,
        _cmd: &mut tokio::process::Command,
        _profile: &crate::domain::models::sandbox::ExternalAgentProfile,
    ) -> Result<(), crate::adapters::sandbox::SandboxError> {
        Err(crate::adapters::sandbox::SandboxError::Unsupported {
            adapter: self.kind(),
            reason: "this sandbox cannot confine an external agent".into(),
        })
    }

    /// Confine `cmd` to the strict hook-check profile (Story 23.2a) before `spawn()`:
    /// reads only the profile's grants and the designated workspace, writes only inside
    /// that workspace (the child's working directory, entered by descriptor), no network,
    /// no socket, signals and ptrace confined to its own tree. The workspace must be the
    /// object this sandbox holds as its session workspace binding. A restriction that is
    /// not fully enforced fails the spawn.
    ///
    /// The default is `Unsupported`: a backend that cannot prove this profile runs
    /// nothing. `NoOpSandbox` therefore never launches a hook.
    async fn apply_hook_profile(
        &self,
        _cmd: &mut tokio::process::Command,
        _profile: &crate::domain::models::sandbox::HookProfile,
    ) -> Result<(), crate::adapters::sandbox::SandboxError> {
        Err(crate::adapters::sandbox::SandboxError::Unsupported {
            adapter: self.kind(),
            reason: "this sandbox cannot confine a hook check".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trait_object_safe() {
        let _: Box<dyn SandboxManager> = Box::new(crate::adapters::sandbox::NoOpSandbox);
    }
}
