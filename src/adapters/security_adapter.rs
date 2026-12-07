//! Concrete SecurityPort adapter.
//! Wraps blocklist, path validation, and mode management.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use async_trait::async_trait;

use crate::domain::errors::PermissionError;
use crate::domain::models::{FileContextProvenance, FileOperation, PathAccessType, PermissionMode};
use crate::domain::ports::SecurityPort;

pub struct SecurityAdapter {
    workspace_path: PathBuf,
    /// `workspace_path` resolved once, at construction: the path rule's root.
    confinement_root: PathBuf,
    blocked_commands: Vec<String>,
    blocked_paths: Vec<String>,
    mode: Arc<AtomicU8>,
    /// When set, the permission mode is the source's, read at every check
    /// (Story 23.7: a worktree child follows the session's live mode instead of
    /// the mode it was launched under).
    mode_source: Option<Arc<dyn SecurityPort>>,
    /// Active skill directories that are readable regardless of workspace boundary (AC7).
    ///
    /// CONFORMANCE_EXCEPTION_STD_SYNC_LOCK (PERMANENT, ADR-07-01): held only for
    /// short critical sections (HashSet::contains/insert/remove on a small set,
    /// ≤1µs), never across `.await`. Verified by audit of all 26 call sites.
    /// Migration to `tokio::sync::RwLock` would propagate `async fn` through
    /// `PermissionChain::check` into the synchronous tool-execution path
    /// (ADR-06-02 ToolCall FSM stability concern) — migration cost exceeds
    /// runtime benefit. This exception is INTENTIONAL and PERMANENT, not a
    /// to-fix item. See ADR-07-01 (Epic 7 retro AI-7.5, closes DF-158).
    active_skill_dirs: std::sync::RwLock<std::collections::HashSet<PathBuf>>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: PERMANENT per ADR-07-01 (closes DF-158); short critical sections, never across await.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    active_skill_roots:
        std::sync::RwLock<std::collections::HashMap<PathBuf, (PathBuf, Arc<std::fs::File>)>>, // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: short registry work only, no file I/O under lock.
}

impl SecurityAdapter {
    /// Follow `source`'s permission mode live (Story 23.7).
    pub fn following_mode_of(mut self, source: Arc<dyn SecurityPort>) -> Self {
        self.mode_source = Some(source);
        self
    }

    pub fn new(workspace_path: PathBuf) -> Self {
        let blocked_commands = vec![
            "rm -rf /".to_string(),
            "dd if=/dev/zero".to_string(),
            "mkfs".to_string(),
            ":(){ :|:& };:".to_string(),
            "> /dev/sda".to_string(),
            "chmod -R 777 /".to_string(),
            "chown -R".to_string(),
            "sudo rm".to_string(),
            "sudo dd".to_string(),
        ];

        let blocked_paths = crate::adapters::path_confinement::DEFAULT_BLOCKED_PATH_PREFIXES
            .iter()
            .map(|prefix| (*prefix).to_string())
            .collect();

        Self {
            // Resolved once (Story 23.1 security review R2-H1): a root later
            // swapped for a symlink must not move the confinement boundary.
            confinement_root: std::fs::canonicalize(&workspace_path)
                .unwrap_or_else(|_| workspace_path.clone()),
            workspace_path,
            blocked_commands,
            blocked_paths,
            mode: Arc::new(AtomicU8::new(PermissionMode::Normal as u8)),
            mode_source: None,
            active_skill_dirs: std::sync::RwLock::new(std::collections::HashSet::new()), // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: PERMANENT per ADR-07-01 (closes DF-158); short critical sections, never across await.
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            active_skill_roots: Default::default(),
        }
    }

    /// Validate a shell command against the blocklist.
    fn validate_command(&self, command: &str) -> Result<(), PermissionError> {
        let command_lower = command.to_lowercase();

        for blocked in &self.blocked_commands {
            if command_lower.contains(&blocked.to_lowercase()) {
                // `PermissionError::Blocked` owns the one `Command blocked:`
                // prefix; this reason must not repeat it (Q-6 AC5).
                return Err(PermissionError::Blocked(format!(
                    "dangerous pattern '{blocked}'"
                )));
            }
        }

        let suspicious_patterns = [
            "&& rm -rf",
            "; rm -rf",
            "| rm -rf",
            "`rm -rf",
            "$(rm -rf",
            ">/dev/sd",
            ">/dev/nvme",
            "&>/dev/sd",
        ];

        for pattern in &suspicious_patterns {
            if command_lower.contains(pattern) {
                return Err(PermissionError::Blocked(format!(
                    "Suspicious command pattern detected: {}",
                    pattern
                )));
            }
        }

        Ok(())
    }

    /// Validate a file path against workspace boundaries and blocklist.
    ///
    /// The classification itself is `path_confinement::confine`, shared with the
    /// `Write`/`Edit` executors; only the active-skill-directory read exemption
    /// is this adapter's own state.
    fn validate_path(
        &self,
        path: &Path,
        op: FileOperation,
        provenance: FileContextProvenance,
    ) -> Result<PathAccessType, PermissionError> {
        crate::adapters::path_confinement::confine(
            &self.confinement_root,
            &self.blocked_paths,
            path,
            op,
            provenance,
            &|resolved| {
                self.active_skill_dirs
                    .read()
                    .is_ok_and(|dirs| dirs.iter().any(|dir| resolved.starts_with(dir)))
            },
        )
    }
}

impl std::fmt::Debug for SecurityAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecurityAdapter")
            .field("workspace_path", &self.workspace_path)
            .field("mode", &self.current_mode())
            .finish()
    }
}

#[async_trait]
impl SecurityPort for SecurityAdapter {
    fn check_blocklist(&self, command: &str) -> Result<(), PermissionError> {
        self.validate_command(command)
    }

    fn check_workspace_access(
        &self,
        path: &Path,
        op: FileOperation,
    ) -> Result<PathAccessType, PermissionError> {
        self.validate_path(path, op, FileContextProvenance::ModelSuggested)
    }

    fn check_workspace_access_with_provenance(
        &self,
        path: &Path,
        op: FileOperation,
        provenance: FileContextProvenance,
    ) -> Result<PathAccessType, PermissionError> {
        self.validate_path(path, op, provenance)
    }

    fn add_active_skill_dir(&self, dir: PathBuf) {
        let canonical = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            if let Ok(root) = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&canonical)
            {
                if let Ok(mut roots) = self.active_skill_roots.write() {
                    roots
                        .entry(canonical.clone())
                        .or_insert_with(|| (dir, Arc::new(root)));
                }
            }
        }
        if let Ok(mut dirs) = self.active_skill_dirs.write() {
            dirs.insert(canonical);
        }
    }

    fn remove_active_skill_dir(&self, dir: &Path) {
        let canonical = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if let Ok(mut dirs) = self.active_skill_dirs.write() {
            dirs.remove(&canonical);
        }
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        if let Ok(mut roots) = self.active_skill_roots.write() {
            roots.retain(|path, (registered, _)| path != &canonical && registered != dir);
        }
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    fn read_active_skill_file(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        use crate::adapters::path_confinement::{WORKSPACE_FILE_LIMIT, open_regular_read_beneath};
        use std::io::{Error, ErrorKind, Read as _};

        let denied = || Error::from(ErrorKind::PermissionDenied);
        if path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(denied());
        }
        let absolute = self.confinement_root.join(path);
        let blocked = |candidate: &Path| {
            self.blocked_paths
                .iter()
                .any(|prefix| candidate.starts_with(prefix))
        };
        if blocked(&absolute) {
            return Err(denied());
        }
        let canonical = std::fs::canonicalize(&absolute).ok();
        let (root, relative) = {
            let roots = self.active_skill_roots.read().map_err(|_| denied())?;
            // A direct name of an approved root is relative to the held root.
            // A workspace alias may name a skill only if its resolved spelling
            // identifies a root that was separately registered, not a new one.
            let locate = |candidate: &Path| {
                if blocked(candidate) {
                    return None;
                }
                roots
                    .iter()
                    .filter_map(|(prefix, (_, root))| {
                        let relative = candidate.strip_prefix(prefix).ok()?;
                        (!relative.as_os_str().is_empty()).then_some((prefix, root, relative))
                    })
                    .max_by_key(|(prefix, _, _)| prefix.as_os_str().len())
                    .map(|(_, root, relative)| (Arc::clone(root), relative.to_path_buf()))
            };
            locate(&absolute)
                .or_else(|| canonical.as_deref().and_then(locate))
                .ok_or_else(denied)?
        };
        let file = match open_regular_read_beneath(&root, &relative) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut bytes = Vec::new();
        file.take(WORKSPACE_FILE_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > WORKSPACE_FILE_LIMIT {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "skill file exceeds 64 MiB",
            ));
        }
        Ok(Some(bytes))
    }

    fn current_mode(&self) -> PermissionMode {
        if let Some(source) = &self.mode_source {
            return source.current_mode();
        }
        match self.mode.load(Ordering::Acquire) {
            0 => PermissionMode::Normal,
            1 => PermissionMode::Yolo,
            2 => PermissionMode::Plan,
            3 => PermissionMode::AutoEdit,
            _ => PermissionMode::Normal,
        }
    }

    fn set_mode(&self, mode: PermissionMode) {
        let val = match mode {
            PermissionMode::Normal => 0u8,
            PermissionMode::Yolo => 1u8,
            PermissionMode::Plan => 2u8,
            PermissionMode::AutoEdit => 3u8,
        };
        self.mode.store(val, Ordering::Release);
    }
}
/// Headless security adapter — permanently Normal; `set_mode` is a no-op.
/// Used by the daemon so Yolo can never leak via a future call site (AC6).
pub struct HeadlessSecurityAdapter(SecurityAdapter);

impl HeadlessSecurityAdapter {
    pub fn new(workspace_path: PathBuf) -> Self {
        Self(SecurityAdapter::new(workspace_path))
    }
}

#[async_trait]
impl SecurityPort for HeadlessSecurityAdapter {
    fn check_blocklist(&self, command: &str) -> Result<(), PermissionError> {
        self.0.check_blocklist(command)
    }
    fn check_workspace_access(
        &self,
        path: &Path,
        op: FileOperation,
    ) -> Result<PathAccessType, PermissionError> {
        self.0.check_workspace_access(path, op)
    }
    fn check_workspace_access_with_provenance(
        &self,
        path: &Path,
        op: FileOperation,
        provenance: FileContextProvenance,
    ) -> Result<PathAccessType, PermissionError> {
        self.0
            .check_workspace_access_with_provenance(path, op, provenance)
    }
    fn add_active_skill_dir(&self, dir: PathBuf) {
        self.0.add_active_skill_dir(dir)
    }
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    fn read_active_skill_file(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        self.0.read_active_skill_file(path)
    }
    fn remove_active_skill_dir(&self, dir: &Path) {
        self.0.remove_active_skill_dir(dir)
    }
    fn current_mode(&self) -> PermissionMode {
        PermissionMode::Normal
    }
    fn set_mode(&self, _mode: PermissionMode) {
        tracing::debug!("headless security: set_mode ignored (permanently Normal)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    fn make_adapter() -> SecurityAdapter {
        SecurityAdapter::new(env::current_dir().unwrap())
    }

    #[test]
    fn test_blocklist_catches_rm_rf() {
        let adapter = make_adapter();
        assert!(adapter.check_blocklist("rm -rf /").is_err());
    }

    #[test]
    fn test_blocklist_catches_fork_bomb() {
        let adapter = make_adapter();
        assert!(adapter.check_blocklist(":(){ :|:& };:").is_err());
    }

    #[test]
    fn test_blocklist_catches_dd() {
        let adapter = make_adapter();
        assert!(
            adapter
                .check_blocklist("dd if=/dev/zero of=/dev/sda")
                .is_err()
        );
    }

    #[test]
    fn test_blocklist_allows_safe_commands() {
        let adapter = make_adapter();
        assert!(adapter.check_blocklist("echo hello").is_ok());
        assert!(adapter.check_blocklist("ls -la").is_ok());
        assert!(adapter.check_blocklist("cargo test").is_ok());
    }

    #[test]
    fn test_blocklist_catches_suspicious_patterns() {
        let adapter = make_adapter();
        assert!(adapter.check_blocklist("ls && rm -rf /").is_err());
        assert!(adapter.check_blocklist("cat file; rm -rf /").is_err());
        assert!(adapter.check_blocklist("echo | rm -rf /").is_err());
    }

    #[test]
    fn test_workspace_rejects_path_traversal() {
        let adapter = make_adapter();
        let result =
            adapter.check_workspace_access(Path::new("../../../etc/passwd"), FileOperation::Read);
        assert!(result.is_err());
    }

    #[test]
    fn test_workspace_allows_relative_path() {
        let adapter = make_adapter();
        let result =
            adapter.check_workspace_access(Path::new("./src/main.rs"), FileOperation::Read);
        assert!(result.is_ok());
    }

    #[test]
    fn test_workspace_rejects_system_paths() {
        let adapter = make_adapter();
        let result = adapter.check_workspace_access(Path::new("/etc/passwd"), FileOperation::Read);
        assert!(result.is_err());
    }

    #[test]
    fn test_workspace_deeply_nested_nonexistent_path_returns_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter = SecurityAdapter::new(tmp.path().to_path_buf());
        let path = tmp.path().join("deep").join("missing").join("file.txt");
        let result = adapter.check_workspace_access(&path, FileOperation::Write);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("not in workspace"),
            "Error should be user-friendly: {}",
            err_msg
        );
    }

    #[test]
    fn remote_provided_paths_fail_closed_where_user_paths_may_be_external() {
        let workspace = tempfile::TempDir::new().unwrap();
        let adapter = SecurityAdapter::new(workspace.path().to_path_buf());
        let missing = workspace.path().join("missing-remote-file");

        assert_eq!(
            adapter
                .check_workspace_access_with_provenance(
                    &missing,
                    FileOperation::Read,
                    FileContextProvenance::UserProvided,
                )
                .unwrap(),
            PathAccessType::External
        );
        assert!(
            adapter
                .check_workspace_access_with_provenance(
                    &missing,
                    FileOperation::Read,
                    FileContextProvenance::RemoteProvided,
                )
                .is_err(),
            "cross-process provenance must never inherit the user fail-open exception"
        );
    }

    #[test]
    fn test_workspace_rejects_path_escaping_parent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter = SecurityAdapter::new(tmp.path().to_path_buf());
        let parent = tmp.path().join("parent");
        std::fs::create_dir(&parent).unwrap();
        let path = parent.join("..").join("..").join("etc").join("passwd");
        let result = adapter.check_workspace_access(&path, FileOperation::Write);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("outside workspace") || err_msg.contains("traversal"));
    }

    #[test]
    fn test_active_skill_dir_grants_read_then_revokes_on_remove() {
        let workspace = tempfile::TempDir::new().unwrap();
        let skill_root = tempfile::TempDir::new().unwrap();
        let skill_dir = skill_root.path().join("my-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let skill_file = skill_dir.join("helper.md");
        std::fs::write(&skill_file, "content").unwrap();

        let adapter = SecurityAdapter::new(workspace.path().to_path_buf());

        assert!(
            adapter
                .check_workspace_access(&skill_file, FileOperation::Read)
                .is_err()
        );
        assert!(
            adapter
                .check_workspace_access(&skill_file, FileOperation::Write)
                .is_err()
        );

        adapter.add_active_skill_dir(skill_dir.clone());
        let read = adapter.check_workspace_access(&skill_file, FileOperation::Read);
        assert!(read.is_ok());
        assert!(
            adapter
                .check_workspace_access_with_provenance(
                    &skill_file,
                    FileOperation::Read,
                    FileContextProvenance::RemoteProvided,
                )
                .is_err(),
            "remote provenance must not inherit an active-skill read exemption"
        );

        let write = adapter.check_workspace_access(&skill_file, FileOperation::Write);
        assert!(write.is_err());

        let sibling = skill_root.path().join("not-a-skill.md");
        std::fs::write(&sibling, "x").unwrap();
        assert!(
            adapter
                .check_workspace_access(&sibling, FileOperation::Read)
                .is_err()
        );

        adapter.remove_active_skill_dir(&skill_dir);
        assert!(
            adapter
                .check_workspace_access(&skill_file, FileOperation::Read)
                .is_err()
        );
    }

    #[test]
    fn a_following_adapter_reads_the_sources_live_mode() {
        let source = Arc::new(SecurityAdapter::new(PathBuf::from("/tmp")));
        let follower = SecurityAdapter::new(PathBuf::from("/tmp"))
            .following_mode_of(source.clone() as Arc<dyn SecurityPort>);
        source.set_mode(PermissionMode::Yolo);
        assert_eq!(follower.current_mode(), PermissionMode::Yolo);
        source.set_mode(PermissionMode::Plan);
        assert_eq!(follower.current_mode(), PermissionMode::Plan);
    }

    #[test]
    fn test_permission_mode_switching() {
        let adapter = make_adapter();
        assert_eq!(adapter.current_mode(), PermissionMode::Normal);
        adapter.set_mode(PermissionMode::Yolo);
        assert_eq!(adapter.current_mode(), PermissionMode::Yolo);
        adapter.set_mode(PermissionMode::Normal);
        assert_eq!(adapter.current_mode(), PermissionMode::Normal);
    }
}

#[cfg(test)]
mod headless_tests {
    use super::*;

    /// AC6: HeadlessSecurityAdapter is permanently Normal; set_mode is a no-op.
    #[test]
    fn headless_security_never_yolo() {
        let adapter = HeadlessSecurityAdapter::new(PathBuf::from("/tmp"));
        assert_ne!(adapter.current_mode(), PermissionMode::Yolo);
        assert_eq!(adapter.current_mode(), PermissionMode::Normal);
        adapter.set_mode(PermissionMode::Yolo);
        assert_ne!(adapter.current_mode(), PermissionMode::Yolo);
        assert_eq!(adapter.current_mode(), PermissionMode::Normal);
    }
}
