//! Story 23.12 — language-server diagnostics for one finalized file revision
//! (FR190, D-72; D-73 option A: a one-shot native client over private stdio on
//! the local Linux foreground host).
//!
//! After the agent changed a workspace file, it can ask what the user's
//! registered language server reports for exactly that revision. The check runs
//! only when every gate holds, in this order, and refuses without launching or
//! submitting anything otherwise:
//!
//! 1. the request is one `file_path`, nothing else (AC3);
//! 2. the active conversation's own checkpoint store proves a finalized, definite
//!    change of that file and records its post-image digest (AC1, AC2);
//! 3. the document's bytes, read through the workspace worker, hash to that digest;
//! 4. the trusted per-user registration names a program for the file type (AC3);
//! 5. the sandbox confines the server to a read-only allowlist with no network
//!    (AC4), else nothing runs;
//! 6. one initialize / didOpen / pull-diagnostic exchange under a single 10-second
//!    deadline, with every input bounded (AC5);
//! 7. the file's bytes and checkpoint proof are checked again, so a change during
//!    the check yields a refusal, never a result about different bytes.
//!
//! Every failure is one safe, fixed-text error in the tool channel (AC6); none is
//! ever a clean result. The module names no path, source line, server output,
//! stderr, command or environment in any error, log or trace.

mod client;
mod frame;
mod launch;
mod registry;
mod render;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use self::registry::{Registry, TrustGuard};
use crate::domain::errors::ToolError;
use crate::domain::models::ToolDefinition;
use crate::domain::ports::{
    AuthorizedSnapshotPath, FileRevisionProof, SandboxManager, StoragePort,
};

pub use self::registry::REGISTRY_FILE;

/// The tool's name.
pub const TOOL_NAME: &str = "Diagnostics";
/// One end-to-end deadline per call, startup included. There is no retry.
const DEADLINE: Duration = Duration::from_secs(10);
/// The largest document sent to a server.
const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;

/// Why a check was not completed. Each variant has one fixed message; none carries
/// a path, a command, an environment, stderr or server text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticsError {
    /// No finalized change by this agent in this conversation matches the file.
    Ineligible,
    /// No usable registration for this file type.
    ServerUnavailable,
    /// The sandbox cannot confine a language server on this host.
    ConfinementUnavailable,
    /// The server could not complete the check.
    Failed(&'static str),
    /// The server's reply was invalid, uncorrelated or over a limit.
    InvalidResponse(&'static str),
    /// The deadline elapsed.
    Timeout,
    /// The turn was cancelled.
    Cancelled,
}

impl DiagnosticsError {
    fn message(self) -> String {
        match self {
            Self::Ineligible => "Diagnostics refused: this file has no finalized change made by \
                this agent in this conversation that matches its current contents. No language \
                server was started and nothing was submitted."
                .into(),
            Self::ServerUnavailable => "Diagnostics unavailable: there is no usable language \
                server registration for this file type. Nothing was checked."
                .into(),
            Self::ConfinementUnavailable => "Diagnostics unavailable: the sandbox cannot \
                confine a language server on this host, so none was started. Nothing was checked."
                .into(),
            Self::Failed(reason) => {
                format!("Diagnostics failed: {reason}. Nothing was checked.")
            }
            Self::InvalidResponse(reason) => format!(
                "Diagnostics failed: the language server's reply was not accepted ({reason}). \
                 Nothing was checked."
            ),
            Self::Timeout => format!(
                "Diagnostics timed out after {} seconds and the language server was stopped. \
                 Nothing was checked.",
                DEADLINE.as_secs()
            ),
            Self::Cancelled => "Diagnostics cancelled.".into(),
        }
    }
}

impl From<DiagnosticsError> for ToolError {
    fn from(error: DiagnosticsError) -> Self {
        match error {
            DiagnosticsError::Cancelled => ToolError::Cancelled,
            other => ToolError::ExecutionFailed(other.message()),
        }
    }
}

/// Reads one workspace file through the enforced workspace authority.
#[async_trait]
pub trait DocumentReader: Send + Sync {
    /// The file's bytes, `None` when it does not exist.
    async fn read(
        &self,
        relative: &Path,
        cancel: &CancellationToken,
    ) -> Result<Option<Vec<u8>>, ToolError>;
}

/// Who asked about which file, from the executing host, never from the model.
pub struct CheckRequest<'a> {
    pub conversation_id: &'a str,
    /// Workspace-relative, already normalised by the workspace authority.
    pub relative: &'a Path,
}

/// The host services one check needs.
pub struct CheckDeps<'a> {
    pub storage: &'a dyn StoragePort,
    pub reader: &'a dyn DocumentReader,
    pub sandbox: &'a dyn SandboxManager,
    /// Canonical roots the session's tools can write.
    pub writable_roots: &'a [PathBuf],
    pub cancel: &'a CancellationToken,
}

/// The diagnostics service of one foreground host.
#[derive(Debug)]
pub struct LspDiagnostics {
    registry_path: PathBuf,
    workspace: PathBuf,
    protected: Vec<PathBuf>,
    deadline: Duration,
}

impl LspDiagnostics {
    /// The service for this host when the user has a registration file in
    /// `config_dir`; `None` otherwise, and the tool is then not offered. The file's
    /// content is not trusted here: every call validates it again.
    pub fn load(config_dir: &Path, workspace: &Path) -> Option<Arc<Self>> {
        let registry_path = config_dir.join(REGISTRY_FILE);
        std::fs::symlink_metadata(&registry_path).ok()?;
        let workspace = std::fs::canonicalize(workspace).ok()?;
        let canonical = |path: PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
        let mut protected = vec![workspace.clone(), canonical(config_dir.to_path_buf())];
        if let Ok(data) = crate::infrastructure::paths::data_dir_path() {
            protected.push(canonical(data));
        }
        Some(Arc::new(Self {
            registry_path,
            workspace,
            protected,
            deadline: DEADLINE,
        }))
    }

    /// Test seam: a service with a shorter deadline.
    #[cfg(test)]
    fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Check one finalized file revision. Returns the result text of a completed
    /// check; every other outcome is an error.
    pub async fn check(
        &self,
        request: &CheckRequest<'_>,
        deps: &CheckDeps<'_>,
    ) -> Result<String, DiagnosticsError> {
        let deadline = Instant::now() + self.deadline;
        let path = AuthorizedSnapshotPath::new(request.relative)
            .map_err(|_| DiagnosticsError::Ineligible)?;
        let proof = Self::prove(request, &path, deps).await?;
        let expected = match &proof {
            FileRevisionProof::Finalized { post_sha256, .. } => post_sha256.as_str(),
            FileRevisionProof::NoProof => return Err(DiagnosticsError::Ineligible),
        };
        let bytes = Self::read_revision(request, deps, expected).await?;
        let text = String::from_utf8(bytes)
            .map_err(|_| DiagnosticsError::Failed("the document is not valid UTF-8"))?;
        if text.len() > MAX_DOCUMENT_BYTES {
            return Err(DiagnosticsError::Failed(
                "the document is too large for a diagnostics check",
            ));
        }

        let extension = request
            .relative
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or(DiagnosticsError::ServerUnavailable)?;
        let guard = TrustGuard {
            workspace: self.workspace.clone(),
            protected: self.protected.clone(),
            writable: deps.writable_roots.to_vec(),
        };
        let registry = Registry::load(&self.registry_path, &guard)
            .map_err(|_| DiagnosticsError::ServerUnavailable)?;
        let registration = registry
            .for_extension(extension)
            .ok_or(DiagnosticsError::ServerUnavailable)?;
        if Instant::now() >= deadline {
            return Err(DiagnosticsError::Timeout);
        }
        let findings = launch::run_check(
            deps.sandbox,
            registration,
            extension,
            &text,
            deadline,
            deps.cancel,
        )
        .await?;

        // The result is about the bytes that were sent; it stands only if they are still
        // the file's settled revision.
        if Self::prove(request, &path, deps).await? != proof {
            return Err(DiagnosticsError::Ineligible);
        }
        Self::read_revision(request, deps, expected).await?;
        Ok(render::render(
            &request.relative.to_string_lossy(),
            findings,
        ))
    }

    async fn prove(
        request: &CheckRequest<'_>,
        path: &AuthorizedSnapshotPath,
        deps: &CheckDeps<'_>,
    ) -> Result<FileRevisionProof, DiagnosticsError> {
        deps.storage
            .finalized_file_revision(request.conversation_id, path)
            .await
            .map_err(|_| DiagnosticsError::Ineligible)
    }

    /// The file's current bytes, only if they are exactly the proven post-image.
    async fn read_revision(
        request: &CheckRequest<'_>,
        deps: &CheckDeps<'_>,
        expected_sha256: &str,
    ) -> Result<Vec<u8>, DiagnosticsError> {
        let bytes = match deps.reader.read(request.relative, deps.cancel).await {
            Ok(Some(bytes)) => bytes,
            Err(ToolError::Cancelled) => return Err(DiagnosticsError::Cancelled),
            Ok(None) | Err(_) => return Err(DiagnosticsError::Ineligible),
        };
        if format!("{:x}", Sha256::digest(&bytes)) != expected_sha256 {
            return Err(DiagnosticsError::Ineligible);
        }
        Ok(bytes)
    }
}

/// The tool input's single path. Any other parameter — a command, server, arguments,
/// environment, working directory, document text or second path — is refused.
pub fn requested_path(input: &Value) -> Result<&str, ToolError> {
    let object = input.as_object().ok_or_else(|| {
        ToolError::InvalidInput("Diagnostics takes an object with one `file_path`".into())
    })?;
    if object.len() != 1 {
        return Err(ToolError::InvalidInput(
            "Diagnostics takes exactly one parameter, `file_path`; it accepts no command, \
             server, arguments, environment, working directory, text or second path"
                .into(),
        ));
    }
    match object.get("file_path") {
        Some(Value::String(path))
            if !path.is_empty() && path.len() <= 4096 && !path.contains('\0') =>
        {
            Ok(path)
        }
        _ => Err(ToolError::InvalidInput(
            "`file_path` must be one workspace file path".into(),
        )),
    }
}

/// The model-facing definition. Only a host with a trusted registration offers it.
pub fn tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: TOOL_NAME.to_string(),
        description: "Ask the user's registered language server for diagnostics on ONE \
            workspace file that you changed in this conversation with Write, Edit or \
            apply_patch. It reports findings for exactly that revision of the file, or a clean \
            result only when the server completed the check and reported none. Any error \
            (refused, unavailable, failed, timed out) means the file was NOT checked and is \
            never a clean result. Takes only `file_path`."
            .to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "file_path": {
                    "type": "string",
                    "description": "The workspace file you changed and want checked"
                }
            },
            "required": ["file_path"],
            "additionalProperties": false
        }),
        parallel_safe: false,
    }
}
