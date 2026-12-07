use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Ephemeral in-process scratch workspace handle.
///
/// The live temporary directory is intentionally not serializable and never
/// persisted. Merge-back consumes the durable, review-gated [`UnifiedDiff`],
/// not this handle.
pub struct IsolationHandle {
    temp_dir: Option<tempfile::TempDir>,
    path: PathBuf,
    canonical_root: PathBuf,
    backend: ProvisioningTier,
    created_at_ms: u64,
    stopped: bool,
}

impl std::fmt::Debug for IsolationHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IsolationHandle")
            .field("path", &self.path)
            .field("canonical_root", &self.canonical_root)
            .field("backend", &self.backend)
            .field("created_at_ms", &self.created_at_ms)
            .field("stopped", &self.stopped)
            .finish_non_exhaustive()
    }
}

impl IsolationHandle {
    pub fn new(
        temp_dir: tempfile::TempDir,
        backend: ProvisioningTier,
        created_at_ms: u64,
    ) -> Result<Self, IsolationError> {
        let path = temp_dir.path().to_path_buf();
        let canonical_root =
            path.canonicalize()
                .map_err(|source| IsolationError::CanonicalizeRoot {
                    path: path.clone(),
                    source,
                })?;
        Ok(Self {
            temp_dir: Some(temp_dir),
            path,
            canonical_root,
            backend,
            created_at_ms,
            stopped: false,
        })
    }

    /// A handle over a checkout the backend itself owns and removes on
    /// `stop` (no temporary directory to drop): the Git worktree backend.
    pub fn managed(
        path: PathBuf,
        backend: ProvisioningTier,
        created_at_ms: u64,
    ) -> Result<Self, IsolationError> {
        let canonical_root =
            path.canonicalize()
                .map_err(|source| IsolationError::CanonicalizeRoot {
                    path: path.clone(),
                    source,
                })?;
        Ok(Self {
            temp_dir: None,
            path,
            canonical_root,
            backend,
            created_at_ms,
            stopped: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    pub fn backend(&self) -> ProvisioningTier {
        self.backend
    }

    pub fn created_at_ms(&self) -> u64 {
        self.created_at_ms
    }

    pub fn mark_stopped(mut self) {
        self.stopped = true;
        let _ = self.temp_dir.take();
    }
}

#[cfg(test)]
impl IsolationHandle {
    /// Test-only ctor that injects a `canonical_root` independent of `path`'s
    /// live resolution, so the §3.7 #6 `stop()` canonical-guard can be armed (a
    /// mismatched root → `TeardownRefused`). Production always canonicalizes at
    /// `new`; this seam exists solely to simulate a post-`start` swap.
    pub(crate) fn with_canonical_root_for_test(
        temp_dir: tempfile::TempDir,
        canonical_root: PathBuf,
        created_at_ms: u64,
    ) -> Self {
        let path = temp_dir.path().to_path_buf();
        Self {
            temp_dir: Some(temp_dir),
            path,
            canonical_root,
            backend: ProvisioningTier::ScratchCopy,
            created_at_ms,
            stopped: false,
        }
    }
}

impl Drop for IsolationHandle {
    fn drop(&mut self) {
        if !self.stopped {
            tracing::warn!(path = %self.path.display(), "isolation handle dropped without explicit stop");
        }
    }
}

/// Provisioning tier seam: a private scratch copy (14.5) or a linked Git
/// worktree of a runtime-managed store (23.7). R2 may add reflink/overlayfs
/// backends behind the same provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvisioningTier {
    ScratchCopy,
    GitWorktree,
}

impl ProvisioningTier {
    /// Operator-facing name of the backend, for notices.
    pub const fn label(self) -> &'static str {
        match self {
            Self::ScratchCopy => "scratch copy",
            Self::GitWorktree => "git worktree",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedDiff {
    pub backend: ProvisioningTier,
    pub diff: String,
}

impl UnifiedDiff {
    pub fn new(backend: ProvisioningTier, diff: String) -> Self {
        Self { backend, diff }
    }

    pub fn is_empty(&self) -> bool {
        self.diff.is_empty()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IsolationError {
    #[error("isolation backend unavailable: {backend}: {reason}")]
    BackendUnavailable {
        backend: &'static str,
        reason: String,
    },
    #[error("isolation failed closed: {reason}")]
    FailClosed { reason: String },
    #[error("failed to canonicalize isolation root {path}: {source}")]
    CanonicalizeRoot {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("scratch copy failed from {from} to {to}: {source}")]
    CopyFailed {
        from: PathBuf,
        to: PathBuf,
        source: std::io::Error,
    },
    #[error("git command `{cmd}` failed in {cwd}: {stderr}")]
    GitFailed {
        cmd: &'static str,
        cwd: PathBuf,
        stderr: String,
    },
    #[error("scratch teardown refused: {reason}")]
    TeardownRefused { reason: String },
}

impl From<IsolationError> for crate::domain::models::subagent_error::SubagentError {
    fn from(value: IsolationError) -> Self {
        crate::domain::models::subagent_error::SubagentError::Internal(value.to_string())
    }
}
