//! Concrete `PatchApplier` backed by `git` shell-outs.
//!
//! The domain/use-case layer decides *whether* to apply via the pure
//! `may_apply_patch` gate; this adapter is the git-over-workspace seam — it
//! mutates the One-Ring workspace with `git apply` and reads the workspace
//! revision with `git rev-parse`. `git` is shell-out only (no `git2`/`gix`).

use std::path::Path;
use std::process::Stdio;

use async_trait::async_trait;
use tokio::io::AsyncWriteExt;

use crate::domain::ports::{PatchApplier, PatchApplyError};

/// Apply patches via `git apply --whitespace=nowarn -` reading the body from stdin.
///
/// Story 23.1 (review H3): the workspace is writable by sandboxed commands, so
/// its `.git/config` and `.gitattributes` may name filters and hooks. Every
/// git command here is hardened (no fsmonitor, no hooks) and runs under the
/// session sandbox (`sandbox`, the ceiling policy) so a planted filter runs
/// confined, never as rustain.
#[derive(Clone, Default)]
pub struct GitPatchApplier {
    sandbox: crate::adapters::isolation::GitSandbox,
}

impl GitPatchApplier {
    /// Run git under `manager` and `policy`.
    pub fn with_sandbox(
        manager: std::sync::Arc<dyn crate::domain::ports::SandboxManager>,
        policy: crate::domain::models::SandboxPolicy,
    ) -> Self {
        Self {
            sandbox: Some((manager, policy)),
        }
    }

    async fn git(
        workspace: &Path,
        sandbox: &crate::adapters::isolation::GitSandbox,
    ) -> Result<tokio::process::Command, PatchApplyError> {
        let mut cmd = crate::adapters::isolation::hardened_git(workspace);
        if let Some((manager, policy)) = sandbox {
            manager
                .apply(&mut cmd, policy)
                .await
                .map_err(|e| PatchApplyError::Io(format!("git could not be sandboxed: {e}")))?;
        }
        Ok(cmd)
    }
}

/// The branch a worktree patch was cut for: its first line, if it is the
/// `# rustain-target-ref: <ref|detached>` header.
fn patch_target_ref(body: &[u8]) -> Option<String> {
    let header = crate::adapters::isolation::TARGET_REF_HEADER.as_bytes();
    let rest = body.strip_prefix(header)?;
    let line = rest.split(|byte| *byte == b'\n').next()?;
    Some(String::from_utf8_lossy(line).trim().to_string())
}

#[async_trait]
impl PatchApplier for GitPatchApplier {
    async fn apply(&self, workspace: &Path, body: &[u8]) -> Result<(), PatchApplyError> {
        // A worktree patch names the branch it was cut for (first line). It is
        // applied only while that branch is still the one checked out: a clean
        // apply onto another branch would edit the wrong line of history.
        if let Some(target) = patch_target_ref(body) {
            let current = Self::git(workspace, &self.sandbox)
                .await?
                .args(["symbolic-ref", "-q", "HEAD"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output()
                .await
                .map_err(|source| PatchApplyError::Io(source.to_string()))?;
            let current = if current.status.success() {
                String::from_utf8_lossy(&current.stdout).trim().to_string()
            } else {
                "detached".to_string()
            };
            if current != target {
                return Err(PatchApplyError::Conflict(
                    "the patch was cut for a different branch than the one now checked out"
                        .to_string(),
                ));
            }
        }
        let mut child = Self::git(workspace, &self.sandbox)
            .await?
            .args(["apply", "--whitespace=nowarn", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| PatchApplyError::Io(source.to_string()))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| PatchApplyError::Io("git apply stdin unavailable".into()))?;
        stdin
            .write_all(body)
            .await
            .map_err(|source| PatchApplyError::Io(source.to_string()))?;
        // Drop stdin so git sees EOF and processes the patch.
        drop(stdin);
        let output = child
            .wait_with_output()
            .await
            .map_err(|source| PatchApplyError::Io(source.to_string()))?;
        if output.status.success() {
            return Ok(());
        }
        let diagnostic = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let lower = diagnostic.to_ascii_lowercase();
        // F12 — conflict ≠ corruption: a corrupt/unparseable patch is a hard
        // error; a well-formed patch that does not apply cleanly is a conflict.
        if lower.contains("corrupt patch")
            || lower.contains("unrecognized input")
            || lower.contains("patch fragment without header")
            || lower.contains("invalid path")
        {
            Err(PatchApplyError::Malformed)
        } else {
            Err(PatchApplyError::Conflict(diagnostic))
        }
    }

    async fn revision(&self, workspace: &Path) -> Option<String> {
        // Best effort by contract: `git rev-parse HEAD` fails on a repository
        // with no commits and outside a repository entirely, and both are
        // supported workspaces for `git apply`. Every failure mode collapses
        // to `None` — this value is a preimage witness for the durable apply
        // record, never an input to control flow.
        let output = Self::git(workspace, &self.sandbox)
            .await
            .ok()?
            .args(["rev-parse", "HEAD"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .await
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let revision = String::from_utf8(output.stdout).ok()?.trim().to_owned();
        (!revision.is_empty()).then_some(revision)
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;

    #[test]
    fn the_target_header_is_read_from_the_first_line_only() {
        assert_eq!(
            patch_target_ref(b"# rustain-target-ref: refs/heads/main\ndiff --git a/x b/x\n"),
            Some("refs/heads/main".to_string())
        );
        assert_eq!(
            patch_target_ref(b"# rustain-target-ref: detached\n"),
            Some("detached".to_string())
        );
        assert_eq!(patch_target_ref(b"diff --git a/x b/x\n"), None);
        assert_eq!(
            patch_target_ref(b"\n# rustain-target-ref: refs/heads/x\n"),
            None
        );
    }

    #[tokio::test]
    async fn a_patch_for_another_branch_is_refused_and_one_for_this_branch_applies() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        run(&["init", "--quiet"]);
        std::fs::write(dir.path().join("a.txt"), "one\n").unwrap();
        run(&["add", "-A"]);
        run(&["commit", "--quiet", "-m", "base"]);
        let branch = run(&["symbolic-ref", "HEAD"]);
        let patch = |target: &str| {
            format!(
                "{}{target}\ndiff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+two\n",
                crate::adapters::isolation::TARGET_REF_HEADER
            )
        };
        let applier = GitPatchApplier::default();
        let wrong = applier
            .apply(dir.path(), patch("refs/heads/elsewhere").as_bytes())
            .await
            .unwrap_err();
        assert!(matches!(wrong, PatchApplyError::Conflict(_)), "{wrong}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "one\n"
        );
        applier
            .apply(dir.path(), patch(&branch).as_bytes())
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "two\n"
        );
    }
}
