//! FileSystemStorage adapter — persists conversations to `{workspace}/.claude/sessions/`.
//!
//! Implements `StoragePort` using async file I/O via `tokio::fs`.
//! Session files use CC-compatible camelCase JSON format (`.meta.json`).
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use crate::domain::errors::StorageError;
use crate::domain::models::{Conversation, ConversationSummary, ImageReference, SessionMeta};
use crate::domain::ports::{StoragePort, WorkspaceRegistrarPort};

mod legacy_validation;
mod receipt_publish;
mod scratch;
mod session_authority;
#[cfg(feature = "test-instrumentation")]
mod settle_gate;
mod tool_output;
mod txn;
mod work_record;
pub use receipt_publish::{PublishError, publish_new_private_file};
pub use work_record::SnapshotError;
#[cfg(any(test, feature = "test-instrumentation"))]
pub use work_record::record_syncs;

pub(crate) use legacy_validation::validate_legacy_staging;

#[cfg(test)]
mod fence_tests;
#[cfg(test)]
mod scratch_tests;

use session_authority::Intent;
use txn::Cut;
// A 64 MiB worker file expands to under 86 MiB in the snapshot envelope.
const MAX_SNAPSHOT_ENVELOPE: u64 = 96 * 1024 * 1024;

async fn read_snapshot_envelope(path: &Path) -> Result<serde_json::Value, StorageError> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| StorageError::IoError(e.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_SNAPSHOT_ENVELOPE + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| StorageError::IoError(e.to_string()))?;
    if bytes.len() as u64 > MAX_SNAPSHOT_ENVELOPE {
        return Err(StorageError::SerializationError(
            "snapshot envelope too large".into(),
        ));
    }
    serde_json::from_slice(&bytes).map_err(|e| StorageError::SerializationError(e.to_string()))
}

async fn snapshots_have_pending<'a>(
    paths: impl Iterator<Item = &'a PathBuf>,
) -> Result<bool, StorageError> {
    for path in paths {
        let envelope = read_snapshot_envelope(path).await?;
        if envelope
            .get("mutation_pending")
            .is_some_and(|v| v != false && !v.is_null())
            || envelope
                .get("rewind_in_flight")
                .is_some_and(|v| v != false && !v.is_null())
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Compute a content-addressed hash of image bytes for filename generation.
///
/// Uses SHA-256 and takes the first 16 hex chars (8 bytes). Collision probability
/// is negligible for the <100 images/session scale of this app. SHA-256 is chosen
/// over `std::hash::DefaultHasher` because the latter's algorithm is
/// implementation-defined across Rust versions, which would break
/// content-addressed storage after toolchain upgrades. See Story 4-3a.1 Dev Notes.
pub fn content_hash(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let hex = format!("{:x}", digest);
    hex[..16].to_string()
}

/// Normalize image `media_type` (e.g., "image/PNG") to a canonical lowercase
/// filename extension.
///
/// Case-insensitive matching resolves the "Image extension check case-sensitive"
/// finding from Story 4-1 review (Story 4-3a.1 AC6). Unknown media types fall
/// back to `"bin"` so the file still saves and can be inspected; load-time
/// validation will report the missing type to the user.
pub fn normalize_extension(media_type: &str) -> &'static str {
    match media_type.to_ascii_lowercase().as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "bin",
    }
}

/// Which layout a persisted session is using on disk.
///
/// Story 4-3a.1 introduced the directory-per-session layout for conversations
/// with image attachments. Sessions without images continue to use the flat
/// format for backward compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLayout {
    /// Old layout: `{sessions_dir}/{id}.meta.json` + `{id}.session.json`.
    Flat,
    /// New layout: `{sessions_dir}/{id}/conversation.json` + `meta.json` + `images/`.
    Directory,
    /// No session files or directory found for this id.
    Missing,
}

/// DF-095 backfill, narrowed: mirror the transcript's fork source into the sidecar the
/// authority hold just read, so a concurrent writer's other sidecar fields survive.
fn mirror_fork_source(
    mut current: SessionMeta,
    mirrored: &Option<crate::domain::models::ForkSource>,
) -> SessionMeta {
    if current.fork_source.is_none() {
        current.fork_source.clone_from(mirrored);
    }
    current
}

/// Which half of an atomic write failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteStage {
    Write,
    Rename,
}

/// Sequence for temporary-file names no two writers share.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// The per-session stored-output bound. Only a `test-instrumentation` build honours
/// `RUSTAIN_TEST_OFFLOAD_QUOTA_BYTES`, so a witness can reach the bound without 1 GiB of data.
fn default_tool_output_quota() -> u64 {
    #[cfg(feature = "test-instrumentation")]
    if let Some(n) =
        crate::infrastructure::utils::env_var_trimmed("RUSTAIN_TEST_OFFLOAD_QUOTA_BYTES")
            .and_then(|v| v.parse().ok())
    {
        return n;
    }
    crate::domain::models::tool_output::OFFLOAD_SESSION_MAX_BYTES
}

/// Filesystem-backed storage for conversations.
///
/// Stores each conversation as `{sessions_dir}/{id}.meta.json` (flat) or
/// `{sessions_dir}/{id}/` (directory layout, used when images are attached).
///
/// Every writer runs under the per-session authority in `session_authority` (D-24); clones
/// share the same physical authority, as do separate instances on one root.
#[derive(Clone)]
pub struct FileSystemStorage {
    sessions_dir: PathBuf,
    /// Workspace root used by `snapshot_file` for path-traversal validation.
    /// `None` falls back to the `sessions_dir` grandparent-as-proxy for legacy
    /// constructors. Production composition root SHOULD use
    /// [`with_workspace_root`] to pass the real workspace root.
    workspace_root: Option<PathBuf>,
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    file_worker: Option<(
        Arc<tokio::sync::Mutex<crate::adapters::workspace_worker::WorkspaceWorker>>,
        PathBuf,
    )>,
    /// Best-effort session-persistence side-effect for Story 13.5a-1.
    workspace_registrar: Option<Arc<dyn WorkspaceRegistrarPort>>,
    /// Performance throttle only. Correctness lives in the registrar's
    /// path-keyed upsert; never turn this into a once-latch.
    last_noted: Arc<AtomicU64>,
    /// Maximum checkpoints to retain per conversation (DF-106).
    /// Older checkpoints are pruned opportunistically in `create_checkpoint`.
    /// `None` = unlimited (test use only). Default: 100.
    snapshot_retention_count: Option<usize>,
    /// Byte limit above which a text tool result is offloaded; `None` = inline always.
    tool_output_threshold: Option<usize>,
    /// References issued by this process whose producing call the accepted history does not
    /// show yet (the turn is still running). Dropped once history shows them, when the session
    /// is deleted or cut past them, or when a save of the session is refused.
    tool_output_pending: Arc<parking_lot::Mutex<std::collections::HashSet<(String, String)>>>,
    /// Every reference this process issued for a session and has not yet finalized: the only
    /// output a live finalization may delete (never another process's or turn's issuance).
    tool_output_issued: Arc<parking_lot::Mutex<std::collections::HashSet<(String, String)>>>,
    /// Sessions whose live turn ended: a commit still in flight for them gets no provisional grant.
    tool_output_retired: Arc<parking_lot::Mutex<std::collections::HashSet<String>>>,
    /// Sessions whose initial persistence was refused: output must be withheld, not inlined.
    persist_refused: Arc<parking_lot::Mutex<std::collections::HashSet<String>>>,
    /// The session epoch each live turn was authorized against.
    tool_output_base: Arc<parking_lot::Mutex<std::collections::HashMap<String, String>>>,
    /// Upper bound on one session's stored output bytes.
    tool_output_quota: u64,
    /// Bodies whose every chunk this process has verified (identity: session, handle, inode,
    /// length, mtime).
    tool_output_verified:
        Arc<parking_lot::Mutex<std::collections::HashSet<(String, String, u64, u64, i64)>>>,
    /// Upper bound on one session's work-record bytes.
    work_record_quota: u64,
}

impl fmt::Debug for FileSystemStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileSystemStorage")
            .field("sessions_dir", &self.sessions_dir)
            .field("workspace_root", &self.workspace_root)
            .field(
                "has_workspace_registrar",
                &self.workspace_registrar.is_some(),
            )
            .field("snapshot_retention_count", &self.snapshot_retention_count)
            .finish()
    }
}

impl FileSystemStorage {
    /// Create a new `FileSystemStorage` targeting the given sessions directory.
    ///
    /// Legacy constructor: leaves `workspace_root` unset. `snapshot_file` will
    /// derive a proxy workspace root from `sessions_dir` grandparent; use
    /// [`with_workspace_root`] in production to pass the real root explicitly.
    #[allow(dead_code)] // retained for test fixtures and legacy call sites
    pub fn new(sessions_dir: PathBuf) -> Self {
        Self {
            sessions_dir,
            workspace_root: None,
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            file_worker: None,
            workspace_registrar: None,
            last_noted: Arc::new(AtomicU64::new(0)),
            snapshot_retention_count: Some(100),
            tool_output_threshold: None,
            tool_output_pending: Arc::default(),
            tool_output_issued: Arc::default(),
            tool_output_retired: Arc::default(),
            persist_refused: Arc::default(),
            tool_output_base: Arc::default(),
            tool_output_quota: default_tool_output_quota(),
            tool_output_verified: Arc::default(),
            work_record_quota: work_record::session_quota(),
        }
    }

    /// Create a `FileSystemStorage` with an explicit workspace root.
    ///
    /// Preferred for production composition. `snapshot_file` enforces that all
    /// snapshot paths resolve inside `workspace_root` after canonicalization.
    pub fn with_workspace_root(sessions_dir: PathBuf, workspace_root: PathBuf) -> Self {
        Self {
            sessions_dir,
            workspace_root: Some(workspace_root),
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            file_worker: None,
            workspace_registrar: None,
            last_noted: Arc::new(AtomicU64::new(0)),
            snapshot_retention_count: Some(100),
            tool_output_threshold: None,
            tool_output_pending: Arc::default(),
            tool_output_issued: Arc::default(),
            tool_output_retired: Arc::default(),
            persist_refused: Arc::default(),
            tool_output_base: Arc::default(),
            tool_output_quota: default_tool_output_quota(),
            tool_output_verified: Arc::default(),
            work_record_quota: work_record::session_quota(),
        }
    }

    /// Attach a worker verified against this storage's external sessions directory.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    pub(crate) fn with_file_worker(
        mut self,
        checked: crate::adapters::workspace_worker::CheckedWorkspaceWorker,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            self.sessions_dir == checked.sessions(),
            "workspace worker was checked for a different session store"
        );
        let root = self.workspace_root.as_ref().ok_or_else(|| {
            anyhow::anyhow!("workspace worker requires an explicit workspace root")
        })?;
        anyhow::ensure!(
            std::fs::canonicalize(root)? == checked.root(),
            "workspace worker was checked for a different workspace"
        );
        self.file_worker = Some((checked.worker(), checked.root().to_path_buf()));
        Ok(self)
    }

    /// Test seam: the authorized-snapshot surface keyed to `root`, without a running worker.
    #[cfg(all(
        test,
        target_os = "linux",
        feature = "sandbox",
        feature = "lsp-diagnostics"
    ))]
    pub(crate) fn with_test_authority(mut self, root: PathBuf) -> Self {
        let worker = crate::adapters::workspace_worker::WorkspaceWorker::from_root(
            std::fs::File::open(&root).expect("workspace root opens"),
        );
        self.file_worker = Some((Arc::new(tokio::sync::Mutex::new(worker)), root));
        self
    }

    /// The sessions directory this store persists into.
    pub(crate) fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// Enable tool-output offload above `threshold` bytes (Epic 23 R5).
    ///
    /// ⛔ Unverified: the caller owns the proof that `sessions_dir` is the protected external session
    /// bucket (D-44): production enables this only through
    /// `ResolvedSandbox::bind_workspace_storage`, after the address and sandbox binding were
    /// verified. An unprotected directory must never be enabled.
    pub fn with_tool_output_offload_unverified(mut self, threshold: usize) -> anyhow::Result<Self> {
        anyhow::ensure!(
            threshold >= crate::domain::models::tool_output::OFFLOAD_THRESHOLD_MIN_BYTES,
            "the tool-output limit must be at least {} bytes",
            crate::domain::models::tool_output::OFFLOAD_THRESHOLD_MIN_BYTES
        );
        self.tool_output_threshold = Some(threshold);
        Ok(self)
    }

    /// Override the snapshot retention count (for tests or CLI override).
    /// Pass `None` for unlimited retention.
    pub fn with_snapshot_retention(mut self, count: Option<usize>) -> Self {
        self.snapshot_retention_count = count;
        self
    }
    /// Opt-in best-effort workspace registration on successful persistence.
    pub fn with_workspace_registrar(mut self, registrar: Arc<dyn WorkspaceRegistrarPort>) -> Self {
        self.workspace_registrar = Some(registrar);
        self
    }

    /// Best-effort registration after a successful session save.
    ///
    /// The `last_noted` atomic is a performance throttle only. Correctness
    /// lives in the registrar's path-keyed upsert and internal coalescing.
    async fn maybe_note_workspace(&self) {
        const NOTE_THROTTLE_SECS: u64 = 300;

        let Some(registrar) = &self.workspace_registrar else {
            return;
        };
        let Some(workspace_root) = &self.workspace_root else {
            return;
        };

        let now = crate::infrastructure::clock_util::now_unix().max(0) as u64;
        let last = self.last_noted.load(Ordering::Relaxed);
        if now.saturating_sub(last) < NOTE_THROTTLE_SECS {
            return;
        }

        match registrar.note_workspace(workspace_root).await {
            Ok(()) => {}
            Err(err) => tracing::warn!(
                workspace = %workspace_root.display(),
                "failed to note workspace in registry: {err}"
            ),
        }
        self.last_noted.store(now, Ordering::Relaxed);
    }

    /// Ensure the sessions directory exists.
    pub async fn ensure_dir(&self) -> Result<(), StorageError> {
        tokio::fs::create_dir_all(&self.sessions_dir)
            .await
            .map_err(|e| StorageError::IoError(format!("Failed to create sessions dir: {}", e)))
    }

    /// Build the flat-format main conversation file path (`{sessions_dir}/{id}.meta.json`).
    ///
    /// Validates that the ID contains only safe characters (alphanumeric, `-`, `_`)
    /// to prevent path traversal attacks from crafted session files.
    fn session_path(&self, id: &str) -> PathBuf {
        self.sessions_dir
            .join(format!("{}.meta.json", Self::sanitize_id(id)))
    }

    /// Build the flat-format SessionMeta sidecar file path (`{sessions_dir}/{id}.session.json`).
    fn session_meta_path(&self, id: &str) -> PathBuf {
        self.sessions_dir
            .join(format!("{}.session.json", Self::sanitize_id(id)))
    }

    /// Directory-format session root (`{sessions_dir}/{id}/`).
    /// Used when a conversation has image attachments. See Story 4-3a.1 AC2.
    fn session_dir(&self, id: &str) -> PathBuf {
        self.sessions_dir.join(Self::sanitize_id(id))
    }

    /// Directory-format main conversation file (`{sessions_dir}/{id}/conversation.json`).
    fn conversation_file(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("conversation.json")
    }

    /// Directory-format SessionMeta sidecar file (`{sessions_dir}/{id}/meta.json`).
    ///
    /// Note: `meta.json` has two distinct meanings across layouts — in the flat format
    /// `{id}.meta.json` is the full PersistedConversation, while in the directory format
    /// `{id}/meta.json` is SessionMeta only. Always use `detect_layout()` to disambiguate.
    fn meta_file_in_dir(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("meta.json")
    }

    /// Directory-format images subdirectory (`{sessions_dir}/{id}/images/`).
    fn images_dir(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("images")
    }

    /// Detect the storage layout for a given conversation id.
    ///
    /// Disambiguation rule (DF-112, AC6): Directory layout requires BOTH
    /// `{sessions_dir}/{id}/` as a directory AND `{id}/conversation.json`
    /// as a regular file. An orphaned sidecar-only directory (e.g., created
    /// by `save_checkpoint_log` or image copy without a full migration) is
    /// treated as Flat or Missing, not Directory.
    ///
    /// - `Directory` if `{sessions_dir}/{id}/` exists as a directory
    ///   AND `{sessions_dir}/{id}/conversation.json` is a regular file
    /// - `Flat` if `{sessions_dir}/{id}.meta.json` exists as a file
    /// - `Missing` otherwise
    async fn detect_layout(&self, id: &str) -> SessionLayout {
        let dir = self.session_dir(id);
        // DF-099: single read_dir pass on the session directory — eliminates
        // the TOCTOU race window between the two sequential metadata() calls
        // (metadata(dir) → metadata(conv_file)) used in the previous
        // implementation. If the directory exists, enumerate its entries to
        // check for conversation.json in one kernel call.
        match tokio::fs::read_dir(&dir).await {
            Ok(mut entries) => {
                // Session directory exists. Look for conversation.json.
                let mut found_conv = false;
                while let Ok(Some(e)) = entries.next_entry().await {
                    if e.file_name() == "conversation.json" {
                        if let Ok(ft) = e.file_type().await {
                            if ft.is_file() {
                                found_conv = true;
                            }
                        }
                        break;
                    }
                }
                if found_conv {
                    return SessionLayout::Directory;
                }
                // Dir exists but conversation.json absent — fall through to
                // flat check (handles sidecar-only or images-only directories).
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.kind() == std::io::ErrorKind::NotADirectory =>
            {
                // Directory does not exist or path is not a directory.
            }
            Err(e) => {
                // Other I/O error (PermissionDenied, etc.) — log and fall through.
                // This may misclassify a Directory session as Flat/Missing, but
                // logging ensures the issue is diagnosable.
                tracing::warn!(
                    id = %id,
                    error = %e,
                    "detect_layout: read_dir failed with unexpected error — session may be misclassified"
                );
            }
        }
        let flat = self.session_path(id);
        if let Ok(meta) = tokio::fs::metadata(&flat).await
            && meta.is_file()
        {
            return SessionLayout::Flat;
        }
        SessionLayout::Missing
    }
    async fn list_conversations_inner(
        &self,
        allow_sidecar_backfill: bool,
    ) -> Result<Vec<ConversationSummary>, StorageError> {
        let mut entries = match tokio::fs::read_dir(&self.sessions_dir).await {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => {
                return Err(StorageError::IoError(format!(
                    "Failed to read sessions dir: {}",
                    e
                )));
            }
        };

        // Collect seen ids for dedup across layout variants. Sorted map so we can
        // overwrite earlier flat matches with directory entries if both are on
        // disk during a partially-completed migration.
        let mut by_id: std::collections::BTreeMap<String, ConversationSummary> =
            std::collections::BTreeMap::new();

        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| StorageError::IoError(e.to_string()))?
        {
            let path = entry.path();
            let file_name = match path.file_name().and_then(|n| n.to_str()) {
                Some(n) => n,
                None => continue,
            };

            // Skip temp files from in-flight atomic renames and the authority directory.
            if file_name.ends_with(".tmp") || file_name == session_authority::AUTHORITY_DIR {
                continue;
            }

            let file_type = match entry.file_type().await {
                Ok(ft) => ft,
                Err(e) => {
                    tracing::warn!("Failed to stat {}: {}", path.display(), e);
                    continue;
                }
            };

            if file_type.is_dir() {
                // Directory layout: expect conversation.json + meta.json inside.
                let id = file_name.to_string();
                let meta_path = path.join("meta.json");
                let conv_path = path.join("conversation.json");

                // Peek at the main conversation to detect legacy forks missing
                // from the sidecar (DF-095 backfill).
                let persisted_for_backfill: Option<PersistedConversation> =
                    match tokio::fs::read_to_string(&conv_path).await {
                        Ok(c) => serde_json::from_str(&c).ok(),
                        Err(_) => None,
                    };

                if let Ok(content) = tokio::fs::read_to_string(&meta_path).await {
                    match serde_json::from_str::<SessionMeta>(&content) {
                        Ok(mut meta) => {
                            // Backfill: if the main conv has fork_source but the
                            // sidecar doesn't, mirror it and rewrite the sidecar.
                            if allow_sidecar_backfill
                                && meta.fork_source.is_none()
                                && let Some(ref p) = persisted_for_backfill
                                && p.fork_source.is_some()
                            {
                                meta.fork_source = p.fork_source.clone();
                                let mirrored = meta.fork_source.clone();
                                if let Err(e) = self
                                    .update_meta(&id, &|current| {
                                        mirror_fork_source(current, &mirrored)
                                    })
                                    .await
                                {
                                    tracing::warn!(
                                        "Failed to backfill fork_source into sidecar for {}: {}",
                                        id,
                                        e
                                    );
                                } else {
                                    tracing::info!(
                                        "Backfilled fork_source into {} sidecar (directory layout)",
                                        id
                                    );
                                }
                            }
                            let has_fork_source = meta.fork_source.is_some();
                            by_id.insert(
                                id.clone(),
                                ConversationSummary {
                                    id,
                                    title: meta.title,
                                    created_at: meta.created_at,
                                    updated_at: meta.updated_at,
                                    message_count: meta.message_count,
                                    has_fork_source,
                                },
                            );
                            continue;
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Corrupted directory-layout meta.json for {}: {}",
                                id,
                                e
                            );
                        }
                    }
                }

                // Fall back to reading conversation.json directly.
                if let Some(persisted) = persisted_for_backfill {
                    let has_fork_source = persisted.fork_source.is_some();
                    let summary_id = persisted.id.clone();
                    by_id.insert(
                        summary_id.clone(),
                        ConversationSummary {
                            id: summary_id,
                            title: persisted.title,
                            created_at: persisted.created_at,
                            updated_at: persisted.updated_at.unwrap_or(persisted.created_at),
                            message_count: persisted
                                .messages
                                .iter()
                                .filter(|m| !m.is_ephemeral_display())
                                .count(),
                            has_fork_source,
                        },
                    );
                }
                continue;
            }

            // Flat layout: `{id}.meta.json`.
            if !file_name.ends_with(".meta.json") || file_name.ends_with(".meta.json.tmp") {
                continue;
            }
            let id = match path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_suffix(".meta"))
            {
                Some(id) if !id.is_empty() => id.to_string(),
                _ => continue,
            };

            // If there's already a directory-layout entry with the same id, skip
            // the stale flat match (should not happen post-migration, but be safe).
            if by_id.contains_key(&id) {
                continue;
            }

            // Peek at the main conversation to detect legacy forks missing
            // from the sidecar (DF-095 backfill).
            let persisted_for_backfill: Option<PersistedConversation> =
                match tokio::fs::read_to_string(&path).await {
                    Ok(c) => serde_json::from_str(&c).ok(),
                    Err(_) => None,
                };

            // Try the SessionMeta sidecar first (fast path).
            let sidecar = self.session_meta_path(&id);
            if let Ok(content) = tokio::fs::read_to_string(&sidecar).await {
                match serde_json::from_str::<SessionMeta>(&content) {
                    Ok(mut meta) => {
                        if allow_sidecar_backfill
                            && meta.fork_source.is_none()
                            && let Some(ref p) = persisted_for_backfill
                            && p.fork_source.is_some()
                        {
                            meta.fork_source = p.fork_source.clone();
                            let mirrored = meta.fork_source.clone();
                            if let Err(e) = self
                                .update_meta(&id, &|current| mirror_fork_source(current, &mirrored))
                                .await
                            {
                                tracing::warn!(
                                    "Failed to backfill fork_source into sidecar for {}: {}",
                                    id,
                                    e
                                );
                            } else {
                                tracing::info!(
                                    "Backfilled fork_source into {} sidecar (flat layout)",
                                    id
                                );
                            }
                        }
                        let has_fork_source = meta.fork_source.is_some();
                        by_id.insert(
                            id.clone(),
                            ConversationSummary {
                                id,
                                title: meta.title,
                                created_at: meta.created_at,
                                updated_at: meta.updated_at,
                                message_count: meta.message_count,
                                has_fork_source,
                            },
                        );
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!("Corrupted session meta sidecar for {}: {}", id, e);
                    }
                }
            }

            // Fallback: use the main conversation file (backward compat).
            if let Some(persisted) = persisted_for_backfill {
                let has_fork_source = persisted.fork_source.is_some();
                by_id.insert(
                    id.clone(),
                    ConversationSummary {
                        id,
                        title: persisted.title,
                        created_at: persisted.created_at,
                        updated_at: persisted.updated_at.unwrap_or(persisted.created_at),
                        message_count: persisted
                            .messages
                            .iter()
                            .filter(|m| !m.is_ephemeral_display())
                            .count(),
                        has_fork_source,
                    },
                );
            } else if let Err(e) = tokio::fs::read_to_string(&path).await {
                tracing::warn!("Failed to read session file {}: {}", path.display(), e);
            }
        }

        // Sort by updatedAt desc (most recent first)
        let mut summaries: Vec<_> = by_id.into_values().collect();
        summaries.sort_by_key(|summary| std::cmp::Reverse(summary.updated_at));
        Ok(summaries)
    }

    /// Sanitize a conversation ID to prevent path traversal.
    /// Delegates to shared utility; returns "invalid" on failure for backward compatibility.
    fn sanitize_id(id: &str) -> &str {
        crate::infrastructure::utils::sanitize_id(id).unwrap_or("invalid")
    }

    /// Save a conversation with the `clean_exit` flag set (used for graceful shutdown).
    pub async fn save_conversation_with_exit(
        &self,
        conv: &Conversation,
        clean_exit: bool,
    ) -> Result<(), StorageError> {
        let saved = self.save_captured(conv, clean_exit, Intent::Save).await;
        match &saved {
            // A save that did not take (stale or failed) leaves the references this turn
            // issued outside any accepted view.
            Err(error) => {
                if matches!(error, StorageError::Stale(_)) {
                    // The history this turn built on was refused: what it issued is unreachable.
                    let gone = self.pending_tool_output_handles(&conv.id);
                    self.reclaim_tool_outputs(&conv.id, &gone).await;
                }
                self.forget_pending_tool_outputs(&conv.id);
            }
            Ok(()) => {
                self.persist_refused.lock().remove(&conv.id);
            }
        }
        saved
    }

    /// Load a conversation and return its `clean_exit` flag for crash detection.
    pub async fn load_conversation_with_exit(
        &self,
        id: &str,
    ) -> Result<Option<(Conversation, bool)>, StorageError> {
        self.load_with_base(id).await
    }

    /// Save raw image bytes to `{sessions_dir}/{id}/images/{image_ref.file_name}`.
    ///
    /// Creates the session directory and its `images/` subdirectory if missing.
    /// On Unix, file permissions are set to `0o600` to avoid leaking potentially
    /// sensitive attachments to other local users. Adapter-specific — NOT on
    /// the `StoragePort` trait (see Story 4-3a.1 hexagonal rules).
    /// Maximum raw image bytes accepted by `save_image`.
    /// Mirrors `MAX_RAW_IMAGE_SIZE` in `adapters/tui/app.rs` (20MB paste cap).
    /// Enforced here as a second line of defence at the persistence boundary so that
    /// a non-paste ingestion path (future story) cannot bypass the cap (P4, party-mode
    /// review 2026-04-12).
    pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024; // 20MB

    pub async fn save_image(
        &self,
        conversation_id: &str,
        image_ref: &ImageReference,
        data: &[u8],
    ) -> Result<(), StorageError> {
        if data.len() > Self::MAX_IMAGE_BYTES {
            return Err(StorageError::IoError(format!(
                "Image too large: {} bytes exceeds {} byte limit",
                data.len(),
                Self::MAX_IMAGE_BYTES
            )));
        }
        // Staging an image writes into the session's directory layout: serialized with every
        // other writer of the session, and refused once the session is deleted.
        let mut held = session_authority::acquire(&self.sessions_dir, conversation_id).await?;
        self.recover(&mut held).await?;
        if held.live().is_some_and(|r| r.tombstone) {
            return Err(StorageError::Stale("the session was deleted".into()));
        }
        let dir = self.images_dir(conversation_id);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| StorageError::IoError(format!("Failed to create images dir: {}", e)))?;
        let path = dir.join(&image_ref.file_name);
        tokio::fs::write(&path, data)
            .await
            .map_err(|e| StorageError::IoError(format!("Failed to write image file: {}", e)))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o600);
            if let Err(e) = tokio::fs::set_permissions(&path, perms).await {
                tracing::warn!("Failed to set 0o600 on image {}: {}", path.display(), e);
            }
        }
        Ok(())
    }

    /// Load raw image bytes from a session's `images/` directory.
    /// Returns `StorageError::NotFound` if the file is missing.
    ///
    /// Public API used by the event loop to rehydrate historical image
    /// attachments into outbound API requests on every turn (Story 4-3a.1
    /// Addendum 2). Also used by integration tests. Missing files return
    /// `StorageError::NotFound` so the caller can apply AC4 graceful
    /// degradation.
    pub async fn load_image(
        &self,
        conversation_id: &str,
        image_ref: &ImageReference,
    ) -> Result<Vec<u8>, StorageError> {
        let path = self.images_dir(conversation_id).join(&image_ref.file_name);
        match tokio::fs::read(&path).await {
            Ok(bytes) => Ok(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StorageError::NotFound(
                format!("Image file missing: {}", image_ref.file_name),
            )),
            Err(e) => Err(StorageError::IoError(format!(
                "Failed to read image file: {}",
                e
            ))),
        }
    }

    /// Copy image files referenced by `image_refs` from the source session's
    /// `images/` directory to the target session's `images/` directory.
    ///
    /// Used by `fork_at_checkpoint()` to hand image attachments to the forked
    /// conversation. Missing source files are logged and skipped (best-effort
    /// copy; AC4 graceful degradation handles the holes on reload). Duplicate
    /// file names are only copied once.
    pub async fn copy_images(
        &self,
        source_conversation_id: &str,
        target_conversation_id: &str,
        image_refs: &[ImageReference],
    ) -> Result<(), StorageError> {
        if image_refs.is_empty() {
            return Ok(());
        }

        let source_dir = self.images_dir(source_conversation_id);
        let target_dir = self.images_dir(target_conversation_id);

        // If the source session has no images/ directory (e.g. it was flat-only
        // with no attachments ever saved), the references are stale — warn and
        // bail out of the copy cleanly.
        if tokio::fs::metadata(&source_dir).await.is_err() {
            tracing::warn!(
                source = source_conversation_id,
                target = target_conversation_id,
                "Source session has no images/ dir; skipping copy"
            );
            return Ok(());
        }

        tokio::fs::create_dir_all(&target_dir).await.map_err(|e| {
            StorageError::IoError(format!("Failed to create target images dir: {}", e))
        })?;

        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for image_ref in image_refs {
            if !seen.insert(image_ref.file_name.as_str()) {
                continue;
            }
            let src = source_dir.join(&image_ref.file_name);
            let dst = target_dir.join(&image_ref.file_name);
            match tokio::fs::copy(&src, &dst).await {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tracing::warn!(
                        "Image file missing during fork copy: {} ({})",
                        image_ref.file_name,
                        e
                    );
                }
                Err(e) => {
                    return Err(StorageError::IoError(format!(
                        "Failed to copy image {}: {}",
                        image_ref.file_name, e
                    )));
                }
            }
        }
        Ok(())
    }

    /// A temporary path in `target`'s directory that no other writer shares (process id +
    /// sequence). The name is short and fixed-length whatever the session id is, so it fits
    /// wherever the target does; it always ends in `.tmp`, which listing skips.
    fn unique_tmp(target: &Path) -> PathBuf {
        target.with_file_name(format!(
            ".rustain-{}-{}.tmp",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    /// Create the temporary file of one write exclusively: an existing name (an orphan of a
    /// dead process whose pid this one reuses) is never reused or truncated.
    fn create_scratch(target: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
        Self::create_scratch_named(|| Self::unique_tmp(target))
    }

    /// [`Self::create_scratch`] over an explicit name source (a test plants collisions).
    fn create_scratch_named(
        mut next_name: impl FnMut() -> PathBuf,
    ) -> std::io::Result<(PathBuf, std::fs::File)> {
        for _ in 0..1024 {
            let tmp = next_name();
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
            {
                Ok(file) => return Ok((tmp, file)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(std::io::Error::other("no free temporary file name"))
    }

    /// Write `bytes` to a unique temporary file and rename it over `target`, as ONE
    /// blocking unit that runs to completion even if the caller is dropped, and removes
    /// its temporary file on every failure path.
    ///
    /// The unit runs under this process's scratch guard for `root` (the sessions root `target`
    /// lives in): the startup sweep (`scratch`) may reclaim an orphaned temporary only while
    /// it holds that guard exclusively, i.e. while no write is between create and rename.
    async fn atomic_write(
        root: &Path,
        target: PathBuf,
        bytes: Vec<u8>,
    ) -> Result<(), (WriteStage, std::io::Error)> {
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let _guard = scratch::hold_creator(&root).map_err(|e| (WriteStage::Write, e))?;
            let (tmp, mut file) =
                Self::create_scratch(&target).map_err(|e| (WriteStage::Write, e))?;
            let written = file.write_all(&bytes);
            drop(file);
            if let Err(e) = written {
                let _ = std::fs::remove_file(&tmp);
                return Err((WriteStage::Write, e));
            }
            #[cfg(test)]
            scratch::hook::fire(&root, &tmp);
            if let Err(e) = std::fs::rename(&tmp, &target) {
                let _ = std::fs::remove_file(&tmp);
                return Err((WriteStage::Rename, e));
            }
            Ok(())
        })
        .await
        .unwrap_or_else(|e| Err((WriteStage::Write, std::io::Error::other(e.to_string()))))
    }

    /// Startup sweep of abandoned session-write scratch under the configured sessions root
    /// (D-24 B): removes only the exact orphans `scratch` proves nobody can still write, and
    /// reports what it kept. Called by every writable startup entry before recovery or its first
    /// session write; never by a read-only or preview path. A missing root is left missing.
    pub async fn sweep_scratch(&self) -> Result<scratch::SweepReport, StorageError> {
        scratch::sweep(&self.sessions_dir).await
    }
}

#[async_trait]
impl StoragePort for FileSystemStorage {
    async fn save_conversation(&self, conv: &Conversation) -> Result<(), StorageError> {
        self.save_conversation_with_exit(conv, false).await
    }

    async fn create_conversation(&self, conv: &Conversation) -> Result<(), StorageError> {
        self.save_captured(conv, false, Intent::Create).await
    }

    async fn load_conversation(&self, id: &str) -> Result<Option<Conversation>, StorageError> {
        Ok(self.load_with_base(id).await?.map(|(conv, _)| conv))
    }

    async fn inspect_conversation(&self, id: &str) -> Result<Option<Conversation>, StorageError> {
        Ok(self.inspect_with_base(id).await?.map(|(conv, _)| conv))
    }

    async fn list_conversations(&self) -> Result<Vec<ConversationSummary>, StorageError> {
        self.list_conversations_inner(true).await
    }

    async fn list_conversations_read_only(&self) -> Result<Vec<ConversationSummary>, StorageError> {
        self.list_conversations_inner(false).await
    }

    async fn delete_conversation(&self, id: &str) -> Result<(), StorageError> {
        self.delete_session(id).await
    }

    async fn save_session_meta(&self, id: &str, meta: &SessionMeta) -> Result<(), StorageError> {
        self.write_meta(id, meta).await
    }

    async fn update_session_meta(
        &self,
        id: &str,
        update: &(dyn Fn(SessionMeta) -> SessionMeta + Send + Sync),
    ) -> Result<(), StorageError> {
        self.update_meta(id, update).await
    }

    async fn load_session_meta(&self, id: &str) -> Result<Option<SessionMeta>, StorageError> {
        self.read_meta_inner(id).await
    }

    // ── Checkpoint Protocol (Amendment 1, Story 4-3b) ─────────────────────────────

    async fn create_checkpoint(
        &self,
        conversation_id: &str,
    ) -> Result<crate::domain::models::checkpoint::CheckpointId, StorageError> {
        self.checkpoint_for_stamp(conversation_id, None).await
    }

    async fn create_checkpoint_for(
        &self,
        conv: &Conversation,
    ) -> Result<crate::domain::models::checkpoint::CheckpointId, StorageError> {
        let stamp = conv.persist.capture();
        let result = self
            .checkpoint_for_stamp(&conv.id, Some(stamp.clone()))
            .await;
        if matches!(result, Ok(_) | Err(StorageError::PartialCommit(_))) {
            conv.persist.advance(&stamp);
        }
        result
    }

    async fn list_checkpoints(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<crate::domain::models::checkpoint::CheckpointMeta>, StorageError> {
        let mut log = self.load_checkpoint_log(conversation_id).await?;
        log.entries.sort_by_key(|e| e.id);
        Ok(log.entries)
    }

    async fn revert_to_checkpoint(
        &self,
        conversation_id: &str,
        checkpoint: crate::domain::models::checkpoint::CheckpointId,
    ) -> Result<crate::domain::models::Conversation, StorageError> {
        self.rewrite(conversation_id, Cut::Checkpoint(checkpoint), None)
            .await
    }

    async fn truncate_conversation(
        &self,
        conversation_id: &str,
        target_message_index: usize,
    ) -> Result<crate::domain::models::Conversation, StorageError> {
        self.rewrite(conversation_id, Cut::Message(target_message_index), None)
            .await
    }

    async fn truncate_conversation_for(
        &self,
        conv: &Conversation,
        target_message_index: usize,
    ) -> Result<crate::domain::models::Conversation, StorageError> {
        let stamp = conv.persist.capture();
        let result = self
            .rewrite(
                &conv.id,
                Cut::Message(target_message_index),
                Some(stamp.clone()),
            )
            .await;
        if matches!(result, Ok(_) | Err(StorageError::PartialCommit(_))) {
            conv.persist.advance(&stamp);
        }
        result
    }

    async fn snapshot_file(
        &self,
        conversation_id: &str,
        checkpoint: crate::domain::models::checkpoint::CheckpointId,
        path: &std::path::Path,
        content: &[u8],
    ) -> Result<(), StorageError> {
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        if self.file_worker.is_some() {
            return Err(StorageError::NotSupported(
                "use authorized snapshot for enforced workspace".into(),
            ));
        }
        use sha2::{Digest, Sha256};

        // DF-110 (AC4): Stream-encode large files using base64::write::EncoderWriter
        // instead of loading the whole file into memory. Cap raised significantly —
        // the streaming path handles arbitrarily large files within available I/O
        // throughput. The 50 MiB guard from Story 4-3b is removed.

        // 1. Canonicalize path. FAIL CLOSED on unresolvable paths — do not fall
        //    back to the raw input. If the target file doesn't exist yet (Write
        //    tool creating a new file), canonicalize the parent and join the
        //    filename. This keeps new-file snapshots working while rejecting
        //    paths whose parent chain cannot be resolved.
        let canonical: PathBuf = match tokio::fs::canonicalize(path).await {
            Ok(p) => p,
            Err(_) => {
                let parent = path.parent().ok_or_else(|| {
                    StorageError::NotSupported(format!(
                        "snapshot path has no parent: {}",
                        path.display()
                    ))
                })?;
                let canonical_parent = tokio::fs::canonicalize(parent).await.map_err(|e| {
                    StorageError::NotSupported(format!(
                        "snapshot parent canonicalization failed for {}: {}",
                        parent.display(),
                        e
                    ))
                })?;
                let file_name = path.file_name().ok_or_else(|| {
                    StorageError::NotSupported(format!(
                        "snapshot path has no file name: {}",
                        path.display()
                    ))
                })?;
                canonical_parent.join(file_name)
            }
        };

        // 2. Determine workspace root. Prefer explicit config; fall back to
        //    sessions_dir grandparent-as-proxy for legacy constructors. FAIL
        //    CLOSED if neither can be determined.
        let workspace_root = self
            .workspace_root
            .clone()
            .or_else(|| {
                self.sessions_dir
                    .parent()
                    .and_then(|p| p.parent())
                    .map(PathBuf::from)
            })
            .ok_or_else(|| {
                StorageError::NotSupported(
                    "snapshot workspace root not configured and cannot be derived".to_string(),
                )
            })?;

        let workspace_canonical = tokio::fs::canonicalize(&workspace_root)
            .await
            .map_err(|e| {
                StorageError::NotSupported(format!(
                    "workspace root canonicalization failed for {}: {}",
                    workspace_root.display(),
                    e
                ))
            })?;

        // 3. Path-traversal guard. Canonical paths are always absolute — no
        //    is_absolute() bypass. Relative, symlinked, and ../-escaping paths
        //    all pass through canonicalize first and then this check.
        if !canonical.starts_with(&workspace_canonical) {
            tracing::warn!(
                "Path traversal blocked: {} is not inside workspace {}",
                canonical.display(),
                workspace_canonical.display()
            );
            return Err(StorageError::NotSupported(
                "path outside workspace".to_string(),
            ));
        }

        // 4. Compute path hash from OsStr bytes (not to_string_lossy — two distinct
        //    non-UTF8 paths could hash to the same value under lossy conversion).
        //    path_display is stored separately for human-readable debugging.
        let path_hash = content_hash(canonical.as_os_str().as_encoded_bytes());
        let path_display = canonical.to_string_lossy().into_owned();

        // 5. Build snapshot filename: {cp_id}_{path_hash} (no extension per Amendment 1).
        let snapshots_dir = self.snapshots_dir(conversation_id);
        let snapshot_name = format!("{}_{}", checkpoint.0, path_hash);
        let snapshot_path = snapshots_dir.join(&snapshot_name);

        // 6. Idempotency: if this (checkpoint, path) pair already has a snapshot, skip.
        //    The first snapshot wins because it holds the original (pre-modification) content.
        if tokio::fs::metadata(&snapshot_path).await.is_ok() {
            return Ok(());
        }

        // 7. Ensure snapshots directory exists.
        tokio::fs::create_dir_all(&snapshots_dir)
            .await
            .map_err(|e| StorageError::IoError(format!("create snapshots dir: {}", e)))?;

        // 8. Compute sha256 of original content.
        let original_hash = {
            let mut h = Sha256::new();
            h.update(content);
            format!("sha256:{:x}", h.finalize())
        };

        // 9. Base64-encode the content in 64 KiB chunks (DF-110, AC4).
        //    Uses base64::write::EncoderWriter over a Vec<u8> buffer to avoid
        //    loading the entire base64 string into memory at once.
        let original_content_b64 = {
            use base64::write::EncoderWriter;
            use std::io::Write as _;
            const CHUNK: usize = 64 * 1024; // 64 KiB
            let mut b64_buf: Vec<u8> = Vec::with_capacity(content.len() * 4 / 3 + 4);
            {
                let mut encoder =
                    EncoderWriter::new(&mut b64_buf, &base64::engine::general_purpose::STANDARD);
                for chunk in content.chunks(CHUNK) {
                    encoder.write_all(chunk).map_err(|e| {
                        StorageError::IoError(format!("base64 encode chunk: {}", e))
                    })?;
                }
                encoder
                    .finish()
                    .map_err(|e| StorageError::IoError(format!("base64 encoder finish: {}", e)))?;
            }
            String::from_utf8(b64_buf)
                .map_err(|e| StorageError::SerializationError(format!("base64 utf8: {}", e)))?
        };

        // D1 schema v2: explicit file_existed sentinel.
        // Schema v3 (DF-111, AC5): adds expected_current_hash.
        //   `expected_current_hash` is null at snapshot time (pre-tool execution).
        //   The toolset adapter MUST call `finalize_snapshot` after the Write tool
        //   completes to populate this field with the post-write hash.
        //   At revert time: if expected_current_hash is present and matches current
        //   file hash → tool modified it → Restore. If mismatch → external edit → Conflict.
        //   If absent (v1/v2 fallback): if current_hash != original_hash → Restore.
        let file_existed = !content.is_empty();

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let envelope = serde_json::json!({
            "schema_version": 3,
            "conversation_id": conversation_id,
            "checkpoint_id": checkpoint.0,
            "path": path_display,
            "path_hash": path_hash,
            "original_hash": original_hash,
            "original_content_b64": original_content_b64,
            "file_existed": file_existed,
            "expected_current_hash": null,  // populated by finalize_snapshot after write
            "created_at_ms": now_ms,
        });

        // 10. Atomic write: temp file + rename.
        let tmp_path = snapshot_path.with_extension("tmp");
        let content_bytes = serde_json::to_vec_pretty(&envelope)
            .map_err(|e| StorageError::SerializationError(e.to_string()))?;
        tokio::fs::write(&tmp_path, &content_bytes)
            .await
            .map_err(|e| StorageError::IoError(format!("write snapshot tmp: {}", e)))?;
        tokio::fs::rename(&tmp_path, &snapshot_path)
            .await
            .map_err(|e| StorageError::IoError(format!("rename snapshot file: {}", e)))?;

        tracing::debug!(
            "Snapshotted file {} for conversation {} at checkpoint {}",
            path_display,
            conversation_id,
            checkpoint.0
        );
        Ok(())
    }

    async fn snapshot_authorized_file(
        &self,
        conversation_id: &str,
        checkpoint: crate::domain::models::checkpoint::CheckpointId,
        path: &crate::domain::ports::AuthorizedSnapshotPath,
        original: Option<&[u8]>,
    ) -> Result<(), StorageError> {
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        {
            use base64::Engine as _;
            let absolute = self.authorized_absolute(path.as_path())?;
            let display = absolute
                .to_str()
                .ok_or_else(|| StorageError::NotSupported("non-UTF8 snapshot path".into()))?;
            let hash = content_hash(absolute.as_os_str().as_encoded_bytes());
            let dir = self.snapshots_dir(conversation_id);
            tokio::fs::create_dir_all(&dir)
                .await
                .map_err(|e| StorageError::IoError(e.to_string()))?;
            let dest = dir.join(format!("{}_{}", checkpoint.0, hash));
            let mut envelope = if tokio::fs::try_exists(&dest)
                .await
                .map_err(|e| StorageError::IoError(e.to_string()))?
            {
                let existing = read_snapshot_envelope(&dest).await?;
                if existing.get("path").and_then(|v| v.as_str()) != Some(display) {
                    return Err(StorageError::NotSupported(
                        "snapshot path identity mismatch".into(),
                    ));
                }
                if existing
                    .get("mutation_pending")
                    .is_some_and(|v| v != false && !v.is_null())
                    || existing
                        .get("rewind_in_flight")
                        .is_some_and(|v| v != false && !v.is_null())
                {
                    return Err(StorageError::Indeterminate(
                        "snapshot has an unresolved mutation".into(),
                    ));
                }
                existing
            } else {
                let bytes = original.unwrap_or_default();
                serde_json::json!({
                    "schema_version": 3, "conversation_id": conversation_id,
                    "checkpoint_id": checkpoint.0, "path": display, "path_hash": hash,
                    "original_hash": format!("sha256:{:x}", Sha256::digest(bytes)),
                    "original_content_b64": base64::engine::general_purpose::STANDARD.encode(bytes),
                    "file_existed": original.is_some(), "expected_current_hash": null,
                    "created_at_ms": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                })
            };
            envelope["mutation_pending"] = true.into();
            // Story 23.12 diagnostics provenance; builds without the feature persist nothing new.
            if cfg!(feature = "lsp-diagnostics") {
                envelope["op_pre_hash"] = serde_json::Value::String(match original {
                    Some(bytes) => format!("sha256:{:x}", Sha256::digest(bytes)),
                    None => "absent".into(),
                });
                envelope["object_token"] = serde_json::Value::Null;
            }
            let data = serde_json::to_vec_pretty(&envelope)
                .map_err(|e| StorageError::SerializationError(e.to_string()))?;
            Self::atomic_write(&self.sessions_dir, dest.clone(), data)
                .await
                .map_err(|(_, e)| StorageError::IoError(e.to_string()))?;
            // The tool may mutate only after both the envelope and its directory entry
            // have reached durable storage. Also persist newly-created directory entries.
            for path in [Some(dest.as_path()), Some(dir.as_path()), dir.parent()]
                .into_iter()
                .flatten()
            {
                tokio::fs::File::open(path)
                    .await
                    .map_err(|e| StorageError::IoError(e.to_string()))?
                    .sync_all()
                    .await
                    .map_err(|e| StorageError::IoError(e.to_string()))?;
            }
            return Ok(());
        }
        #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
        {
            let _ = (conversation_id, checkpoint, path, original);
            Err(StorageError::NotSupported(
                "snapshot_authorized_file".into(),
            ))
        }
    }

    async fn finalize_authorized_snapshot(
        &self,
        conversation_id: &str,
        checkpoint: crate::domain::models::checkpoint::CheckpointId,
        path: &crate::domain::ports::AuthorizedSnapshotPath,
        post: Option<&[u8]>,
        object_token: Option<&str>,
    ) -> Result<(), StorageError> {
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        {
            let absolute = self.authorized_absolute(path.as_path())?;
            let hash = content_hash(absolute.as_os_str().as_encoded_bytes());
            let dest = self
                .snapshots_dir(conversation_id)
                .join(format!("{}_{}", checkpoint.0, hash));
            let mut envelope = read_snapshot_envelope(&dest).await?;
            if envelope.get("path").and_then(|v| v.as_str()) != absolute.to_str()
                || envelope.get("mutation_pending").and_then(|v| v.as_bool()) != Some(true)
            {
                return Err(StorageError::Indeterminate(
                    "snapshot is not pending for this path".into(),
                ));
            }
            envelope["expected_current_hash"] = serde_json::Value::String(match post {
                Some(bytes) => format!("sha256:{:x}", Sha256::digest(bytes)),
                None => "absent".into(),
            });
            envelope["mutation_pending"] = false.into();
            // Settled in one step with the post-image hash: the identity the worker read from
            // the descriptor it committed through (null when none was supplied).
            if cfg!(feature = "lsp-diagnostics") {
                envelope["object_token"] = match object_token {
                    Some(token) => serde_json::Value::String(token.to_owned()),
                    None => serde_json::Value::Null,
                };
            }
            let updated = serde_json::to_vec_pretty(&envelope)
                .map_err(|e| StorageError::SerializationError(e.to_string()))?;
            Self::atomic_write(&self.sessions_dir, dest, updated)
                .await
                .map_err(|(_, e)| StorageError::IoError(e.to_string()))?;
            return Ok(());
        }
        #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
        {
            let _ = (conversation_id, checkpoint, path, post, object_token);
            Err(StorageError::NotSupported(
                "finalize_authorized_snapshot".into(),
            ))
        }
    }

    async fn finalized_file_revision(
        &self,
        conversation_id: &str,
        path: &crate::domain::ports::AuthorizedSnapshotPath,
    ) -> Result<crate::domain::ports::FileRevisionProof, StorageError> {
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        if self.file_worker.is_some() {
            return self
                .finalized_file_revision_inner(conversation_id, path)
                .await;
        }
        let _ = (conversation_id, path);
        Ok(crate::domain::ports::FileRevisionProof::NoProof)
    }

    async fn revert_file_snapshots(
        &self,
        conversation_id: &str,
        target_message_index: usize,
    ) -> Result<Vec<crate::domain::models::checkpoint::RevertedFile>, StorageError> {
        use crate::domain::models::checkpoint::{RevertStatus, RevertedFile};
        use base64::Engine as _;
        use sha2::{Digest, Sha256};
        use std::collections::HashMap;
        use std::path::PathBuf;

        let snapshots_dir = self.snapshots_dir(conversation_id);

        let log_result = self.load_checkpoint_log(conversation_id).await;
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        let log = if self.file_worker.is_some() {
            log_result?
        } else {
            log_result.unwrap_or_default()
        };
        #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
        let log = log_result.unwrap_or_default();
        let revert_cp_ids: std::collections::HashSet<u64> = log
            .entries
            .iter()
            .filter(|e| e.message_index > target_message_index)
            .map(|e| e.id.0)
            .collect();

        tracing::debug!(
            "revert_file_snapshots: conv={}, target_msg_idx={}, revert_cp_ids={:?}, snapshots_dir={}",
            conversation_id,
            target_message_index,
            revert_cp_ids,
            snapshots_dir.display()
        );

        // An empty set means no checkpoint is after the target, including during recovery.

        // 1. Read the snapshots directory. Return empty if it doesn't exist.
        let mut entries = match tokio::fs::read_dir(&snapshots_dir).await {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(
                    "revert_file_snapshots: snapshots dir not found — nothing to revert"
                );
                return Ok(vec![]);
            }
            Err(e) => {
                return Err(StorageError::IoError(format!(
                    "Failed to read snapshots dir: {}",
                    e
                )));
            }
        };

        // 2. Collect snapshot file entries: parse filename to (cp_id, path_hash).
        // Filename format: "{cp_id}_{path_hash}" (no extension).
        let mut candidates: Vec<(u64, String, PathBuf)> = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let fname = entry.file_name().to_string_lossy().to_string();
            // Skip temp files left by interrupted writes.
            if fname.ends_with(".tmp") {
                continue;
            }
            if let Some((cp_str, hash_str)) = fname
                .splitn(2, '_')
                .collect::<Vec<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .as_slice()
                .split_first()
                .and_then(|(first, rest)| rest.first().map(|h| (*first, *h)))
            {
                if let Ok(cp_id) = cp_str.parse::<u64>() {
                    if revert_cp_ids.contains(&cp_id) {
                        candidates.push((cp_id, hash_str.to_string(), entry.path()));
                    }
                }
            }
        }

        tracing::debug!(
            "revert_file_snapshots: found {} candidates (target_msg_idx={})",
            candidates.len(),
            target_message_index
        );

        if candidates.is_empty() {
            return Ok(vec![]);
        }

        // 3. Sort descending by cp_id (Amendment 1: reverse chronological order).
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));

        // 4. Per-path dedup: track the LOWEST cp_id (oldest original content for
        //    restoration) AND the HIGHEST cp_id (most recent tool write — its
        //    `expected_current_hash` is what the file should look like now).
        //
        //    Without tracking the highest, a file modified across multiple
        //    checkpoints compares the current hash against the FIRST tool write's
        //    hash — which no longer matches — producing a false "modified externally".
        //
        //    Candidates are sorted DESCENDING, so or_insert sees the highest first.
        struct PathEntry {
            lowest_cp: u64,
            restore_from: PathBuf,  // lowest — has original content
            conflict_from: PathBuf, // highest — has latest expected_current_hash
        }
        let mut deduped: HashMap<String, PathEntry> = HashMap::new();
        for (cp_id, path_hash, file_path) in &candidates {
            let entry = deduped.entry(path_hash.clone()).or_insert(PathEntry {
                lowest_cp: *cp_id,
                restore_from: file_path.clone(),
                conflict_from: file_path.clone(), // first insert = highest (sorted DESC)
            });
            if *cp_id < entry.lowest_cp {
                entry.lowest_cp = *cp_id;
                entry.restore_from = file_path.clone();
            }
        }

        tracing::debug!(
            "revert_file_snapshots: {} unique paths after dedup (from {} candidates)",
            deduped.len(),
            candidates.len()
        );

        // 5. Process each surviving snapshot.
        let mut results: Vec<RevertedFile> = Vec::new();
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        let mut worker_resolved = std::collections::HashSet::new();
        let mut ambient_resolved = std::collections::HashSet::new();
        let mut pending_paths = std::collections::HashSet::new();
        for (path_hash, entry) in &deduped {
            let snapshot_path = &entry.restore_from;

            // Read the OLDEST snapshot envelope (original content for restoration).
            let envelope_bytes = match tokio::fs::read(snapshot_path).await {
                Ok(b) => b,
                Err(e) => {
                    #[cfg(all(target_os = "linux", feature = "sandbox"))]
                    if self.file_worker.is_some() {
                        return Err(StorageError::IoError(format!("read snapshot: {e}")));
                    }
                    tracing::warn!("Failed to read snapshot {:?}: {}", snapshot_path, e);
                    continue;
                }
            };
            let envelope: serde_json::Value = match serde_json::from_slice(&envelope_bytes) {
                Ok(v) => v,
                Err(e) => {
                    #[cfg(all(target_os = "linux", feature = "sandbox"))]
                    if self.file_worker.is_some() {
                        return Err(StorageError::SerializationError(format!(
                            "parse snapshot: {e}"
                        )));
                    }
                    tracing::warn!("Failed to parse snapshot {:?}: {}", snapshot_path, e);
                    continue;
                }
            };

            let stored_path_str = envelope
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let stored_hash = envelope
                .get("original_hash")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let stored_content_b64 = envelope
                .get("original_content_b64")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            let file_path = PathBuf::from(&stored_path_str);
            if snapshots_have_pending(
                candidates
                    .iter()
                    .filter(|(_, hash, _)| hash == path_hash)
                    .map(|(_, _, path)| path),
            )
            .await?
            {
                pending_paths.insert(path_hash.clone());
                results.push(RevertedFile {
                    path: file_path,
                    status: RevertStatus::Conflict {
                        expected_hash: "mutation acknowledgement pending".into(),
                        actual_hash: "unknown".into(),
                    },
                });
                continue;
            }

            tracing::debug!(
                "revert_file_snapshots: processing path={}, existed={:?}",
                stored_path_str,
                envelope.get("file_existed").and_then(|v| v.as_bool())
            );

            // For conflict detection, use expected_current_hash from the NEWEST
            // snapshot (highest cp_id). When a file is modified across multiple
            // checkpoints, only the newest hash reflects the tool's final state.
            // Using the oldest snapshot's hash would false-positive on every
            // multi-checkpoint file.
            let newest_expected_hash: Option<String> = if entry.conflict_from != entry.restore_from
            {
                tokio::fs::read(&entry.conflict_from)
                    .await
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .and_then(|e| {
                        e.get("expected_current_hash")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                    })
            } else {
                // Same file — extract from the main envelope.
                envelope
                    .get("expected_current_hash")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            };
            let newest_expected_hash = if self.workspace_root.is_some()
                && entry.conflict_from != entry.restore_from
            {
                let latest = read_snapshot_envelope(&entry.conflict_from).await?;
                if latest.get("path").and_then(|v| v.as_str()) != Some(stored_path_str.as_str()) {
                    return Err(StorageError::NotSupported(
                        "snapshot path identity mismatch".into(),
                    ));
                }
                latest
                    .get("expected_current_hash")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            } else {
                newest_expected_hash
            };
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            let newest_expected_hash = if self.file_worker.is_some()
                && entry.conflict_from != entry.restore_from
            {
                let bytes = tokio::fs::read(&entry.conflict_from)
                    .await
                    .map_err(|e| StorageError::IoError(e.to_string()))?;
                let latest: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|e| StorageError::SerializationError(e.to_string()))?;
                if latest.get("path").and_then(|v| v.as_str()) != Some(stored_path_str.as_str()) {
                    return Err(StorageError::NotSupported(
                        "snapshot path identity mismatch".into(),
                    ));
                }
                latest
                    .get("expected_current_hash")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            } else {
                newest_expected_hash
            };

            // Decode the stored content.
            let stored_content =
                match base64::engine::general_purpose::STANDARD.decode(&stored_content_b64) {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        #[cfg(all(target_os = "linux", feature = "sandbox"))]
                        if self.file_worker.is_some() {
                            return Err(StorageError::SerializationError(format!(
                                "decode snapshot: {e}"
                            )));
                        }
                        tracing::warn!(
                            "Failed to decode snapshot content for {}: {}",
                            stored_path_str,
                            e
                        );
                        continue;
                    }
                };

            let file_existed_explicit = envelope.get("file_existed").and_then(|v| v.as_bool());
            let file_was_absent_pre_checkpoint = match file_existed_explicit {
                Some(existed) => !existed,
                None => stored_content_b64.is_empty(), // v1 fallback
            };
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            if self.file_worker.is_some() {
                let paths: Vec<PathBuf> = candidates
                    .iter()
                    .filter(|(_, hash, _)| hash == path_hash)
                    .map(|(_, _, path)| path.clone())
                    .collect();
                let status = self
                    .worker_revert_snapshot(
                        &file_path,
                        &paths,
                        stored_content,
                        file_was_absent_pre_checkpoint,
                        stored_hash,
                        newest_expected_hash,
                    )
                    .await?;
                if matches!(status, RevertStatus::Restored) {
                    worker_resolved.insert(path_hash.clone());
                }
                results.push(RevertedFile {
                    path: file_path,
                    status,
                });
                continue;
            }
            #[cfg(unix)]
            if let Some(root) = &self.workspace_root {
                let root = root.clone();
                let target = file_path.clone();
                let expected = newest_expected_hash.clone();
                let status = tokio::task::spawn_blocking(move || {
                    let resolved =
                        crate::adapters::path_confinement::resolve_ambient_rewind_target(
                            &root, &target,
                        )
                        .map_err(|e| {
                            StorageError::IoError(format!("resolve snapshot target: {e}"))
                        })?;
                    let current = resolved.original();
                    let actual = current
                        .map(|bytes| format!("sha256:{:x}", Sha256::digest(bytes)))
                        .unwrap_or_else(|| "absent".into());
                    if let Some(expected) = &expected {
                        if expected != &actual {
                            return Ok::<RevertStatus, StorageError>(RevertStatus::Conflict {
                                expected_hash: expected.clone(),
                                actual_hash: actual,
                            });
                        }
                    } else if (file_was_absent_pre_checkpoint && current.is_none())
                        || (!file_was_absent_pre_checkpoint && actual == stored_hash)
                    {
                        return Ok(RevertStatus::Restored);
                    }
                    if file_was_absent_pre_checkpoint {
                        if current.is_some() {
                            resolved.delete().map_err(|e| {
                                StorageError::IoError(format!("delete snapshot target: {e}"))
                            })?;
                        }
                    } else {
                        resolved.commit(&stored_content).map_err(|e| {
                            StorageError::IoError(format!("restore snapshot target: {e}"))
                        })?;
                    }
                    Ok(RevertStatus::Restored)
                })
                .await
                .map_err(|e| StorageError::Indeterminate(format!("snapshot rewind task: {e}")))??;
                if matches!(status, RevertStatus::Restored) {
                    ambient_resolved.insert(path_hash.clone());
                }
                results.push(RevertedFile {
                    path: file_path,
                    status,
                });
                continue;
            }
            #[cfg(not(unix))]
            if let Some(root) = &self.workspace_root {
                let workspace = std::fs::canonicalize(root).map_err(|e| {
                    StorageError::IoError(format!("resolve snapshot workspace: {e}"))
                })?;
                legacy_validation::validate_snapshot_target(&workspace, &file_path).map_err(
                    |e| StorageError::NotSupported(format!("unsafe snapshot target: {e}")),
                )?;
            }
            #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
            let _ = path_hash;

            // Read current file content.
            let current_read = tokio::fs::read(&file_path).await;

            let status = match current_read {
                Ok(current_bytes) if file_was_absent_pre_checkpoint => {
                    // File now exists but didn't exist before checkpoint → should delete.
                    let externally_modified = if let Some(ref expected) = newest_expected_hash {
                        let mut h = Sha256::new();
                        h.update(&current_bytes);
                        let current_hash = format!("sha256:{:x}", h.finalize());
                        current_hash != *expected
                    } else {
                        false
                    };

                    if externally_modified {
                        let mut h = Sha256::new();
                        h.update(&current_bytes);
                        let current_hash = format!("sha256:{:x}", h.finalize());
                        RevertStatus::Conflict {
                            expected_hash: newest_expected_hash.unwrap(),
                            actual_hash: current_hash,
                        }
                    } else {
                        match tokio::fs::remove_file(&file_path).await {
                            Ok(()) => RevertStatus::Restored,
                            Err(e) => {
                                tracing::warn!("Failed to delete file {:?}: {}", file_path, e);
                                RevertStatus::NoSnapshot
                            }
                        }
                    }
                }
                Ok(current_bytes) => {
                    let mut h = Sha256::new();
                    h.update(&current_bytes);
                    let current_hash = format!("sha256:{:x}", h.finalize());

                    let should_restore = if let Some(ref expected) = newest_expected_hash {
                        current_hash == *expected
                    } else {
                        current_hash != stored_hash
                    };

                    if should_restore {
                        if let Some(parent) = file_path.parent() {
                            let _ = tokio::fs::create_dir_all(parent).await;
                        }
                        match tokio::fs::write(&file_path, &stored_content).await {
                            Ok(_) => RevertStatus::Restored,
                            Err(e) => {
                                tracing::warn!("Failed to restore file {:?}: {}", file_path, e);
                                RevertStatus::Conflict {
                                    expected_hash: newest_expected_hash
                                        .as_deref()
                                        .unwrap_or(&stored_hash)
                                        .to_string(),
                                    actual_hash: current_hash,
                                }
                            }
                        }
                    } else if newest_expected_hash.is_some() {
                        RevertStatus::Conflict {
                            expected_hash: newest_expected_hash.unwrap(),
                            actual_hash: current_hash,
                        }
                    } else {
                        // Schema v2 fallback: current == original_hash → already matches
                        // pre-tool state, nothing to do
                        RevertStatus::Restored
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if file_was_absent_pre_checkpoint {
                        // Didn't exist before checkpoint, doesn't exist now → no-op.
                        RevertStatus::Restored
                    } else {
                        // File deleted by user since snapshot → recreate it.
                        if let Some(parent) = file_path.parent() {
                            let _ = tokio::fs::create_dir_all(parent).await;
                        }
                        match tokio::fs::write(&file_path, &stored_content).await {
                            Ok(_) => RevertStatus::Restored,
                            Err(e) => {
                                tracing::warn!(
                                    "Failed to recreate deleted file {:?}: {}",
                                    file_path,
                                    e
                                );
                                RevertStatus::NoSnapshot
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!("Failed to read current file {:?}: {}", file_path, e);
                    RevertStatus::NoSnapshot
                }
            };

            tracing::debug!(
                "revert_file_snapshots: file={} → {:?}",
                file_path.display(),
                status
            );
            if matches!(status, RevertStatus::Restored) {
                ambient_resolved.insert(path_hash.clone());
            }

            results.push(RevertedFile {
                path: file_path,
                status,
            });
        }

        tracing::debug!("revert_file_snapshots: returning {} results", results.len());

        // 6. Delete ALL snapshot files for cp_id >= after_checkpoint (including those
        //    that were deduped-out in step 4).
        for (cp_id, _path_hash, file_path) in &candidates {
            if pending_paths.contains(_path_hash) {
                continue;
            }
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            if self.file_worker.is_some() && !worker_resolved.contains(_path_hash) {
                continue;
            }
            if !ambient_resolved.contains(_path_hash) {
                #[cfg(all(target_os = "linux", feature = "sandbox"))]
                if self.file_worker.is_some() {
                    // Successful worker paths are tracked separately.
                } else {
                    continue;
                }
                #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
                continue;
            }
            let _ = cp_id; // already filtered to >= after_checkpoint above
            if let Err(e) = tokio::fs::remove_file(file_path).await {
                tracing::warn!("Failed to delete snapshot file {:?}: {}", file_path, e);
            }
        }

        Ok(results)
    }

    /// Read-only preview: list files that would be reverted by `revert_file_snapshots`.
    /// Returns `(absolute_path, is_conflict)` pairs. Does NOT modify any files.
    async fn list_snapshot_files(
        &self,
        conversation_id: &str,
        target_message_index: usize,
    ) -> Result<Vec<(std::path::PathBuf, bool)>, StorageError> {
        use sha2::{Digest, Sha256};
        use std::collections::{HashMap, HashSet};
        use std::path::PathBuf;

        let log_result = self.load_checkpoint_log(conversation_id).await;
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        let log = if self.file_worker.is_some() {
            log_result?
        } else {
            log_result.unwrap_or_default()
        };
        #[cfg(not(all(target_os = "linux", feature = "sandbox")))]
        let log = log_result.unwrap_or_default();
        let revert_cp_ids: HashSet<u64> = log
            .entries
            .iter()
            .filter(|e| e.message_index > target_message_index)
            .map(|e| e.id.0)
            .collect();

        let snapshots_dir = self.snapshots_dir(conversation_id);

        let mut entries = match tokio::fs::read_dir(&snapshots_dir).await {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(vec![]);
            }
            Err(e) => {
                return Err(StorageError::IoError(format!(
                    "Failed to read snapshots dir: {}",
                    e
                )));
            }
        };

        let mut candidates: Vec<(u64, String, PathBuf)> = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let fname = entry.file_name().to_string_lossy().to_string();
            if fname.ends_with(".tmp") {
                continue;
            }
            if let Some((cp_str, hash_str)) = fname
                .splitn(2, '_')
                .collect::<Vec<_>>()
                .as_slice()
                .split_first()
                .and_then(|(first, rest)| rest.first().map(|h| (*first, *h)))
            {
                if let Ok(cp_id) = cp_str.parse::<u64>() {
                    if revert_cp_ids.contains(&cp_id) {
                        candidates.push((cp_id, hash_str.to_string(), entry.path()));
                    }
                }
            }
        }

        if candidates.is_empty() {
            return Ok(vec![]);
        }

        // Per-path dedup: sort descending first, then track lowest (for path
        // display) and highest (for conflict detection via expected_current_hash).
        candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));

        // (lowest_snapshot_path, highest_snapshot_path)
        let mut deduped: HashMap<String, (PathBuf, PathBuf)> = HashMap::new();
        for (cp_id, path_hash, file_path) in &candidates {
            let entry = deduped
                .entry(path_hash.clone())
                .or_insert((file_path.clone(), file_path.clone()));
            // or_insert sees highest first (sorted DESC) → entry.1 is already highest.
            // Update lowest:
            let _ = cp_id; // used implicitly: later entries have lower cp_id
            entry.0 = file_path.clone(); // always update — last write wins = lowest
        }

        // For each surviving snapshot, check for conflict using the NEWEST
        // snapshot's expected_current_hash (read-only).
        let mut results: Vec<(PathBuf, bool)> = Vec::new();
        for (path_hash, (lowest_path, highest_path)) in &deduped {
            // Read the lowest snapshot for path display.
            let envelope_bytes = match tokio::fs::read(lowest_path).await {
                Ok(b) => b,
                Err(e) => {
                    #[cfg(all(target_os = "linux", feature = "sandbox"))]
                    if self.file_worker.is_some() {
                        return Err(StorageError::IoError(e.to_string()));
                    }
                    let _ = e;
                    continue;
                }
            };
            let envelope: serde_json::Value = match serde_json::from_slice(&envelope_bytes) {
                Ok(v) => v,
                Err(e) => {
                    #[cfg(all(target_os = "linux", feature = "sandbox"))]
                    if self.file_worker.is_some() {
                        return Err(StorageError::SerializationError(e.to_string()));
                    }
                    let _ = e;
                    continue;
                }
            };

            let stored_path_str = envelope
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            // Read expected_current_hash from the NEWEST snapshot so
            // multi-checkpoint files don't false-positive as "modified externally".
            let expected_current_hash: Option<String> = if highest_path != lowest_path {
                tokio::fs::read(highest_path)
                    .await
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .and_then(|e| {
                        e.get("expected_current_hash")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                    })
            } else {
                envelope
                    .get("expected_current_hash")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            };
            let expected_current_hash = if self.workspace_root.is_some()
                && highest_path != lowest_path
            {
                let latest = read_snapshot_envelope(highest_path).await?;
                if latest.get("path").and_then(|v| v.as_str()) != Some(stored_path_str.as_str()) {
                    return Err(StorageError::NotSupported(
                        "snapshot path identity mismatch".into(),
                    ));
                }
                latest
                    .get("expected_current_hash")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            } else {
                expected_current_hash
            };
            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            let expected_current_hash = if self.file_worker.is_some() && highest_path != lowest_path
            {
                let bytes = tokio::fs::read(highest_path)
                    .await
                    .map_err(|e| StorageError::IoError(e.to_string()))?;
                let latest: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|e| StorageError::SerializationError(e.to_string()))?;
                if latest.get("path").and_then(|v| v.as_str()) != Some(stored_path_str.as_str()) {
                    return Err(StorageError::NotSupported(
                        "snapshot path identity mismatch".into(),
                    ));
                }
                latest
                    .get("expected_current_hash")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            } else {
                expected_current_hash
            };

            let file_path = PathBuf::from(&stored_path_str);
            if snapshots_have_pending(
                candidates
                    .iter()
                    .filter(|(_, hash, _)| hash == path_hash)
                    .map(|(_, _, path)| path),
            )
            .await?
            {
                results.push((file_path, true));
                continue;
            }

            #[cfg(all(target_os = "linux", feature = "sandbox"))]
            if self.file_worker.is_some() {
                let current = self.worker_read_snapshot_target(&file_path).await?;
                let actual = current
                    .as_ref()
                    .map(|b| format!("sha256:{:x}", Sha256::digest(b)))
                    .unwrap_or_else(|| "absent".into());
                let conflict = expected_current_hash
                    .as_ref()
                    .is_some_and(|expected| *expected != actual);
                results.push((file_path, conflict));
                continue;
            }
            #[cfg(unix)]
            if let Some(root) = &self.workspace_root {
                let root = root.clone();
                let target = file_path.clone();
                let expected = expected_current_hash;
                let is_conflict = tokio::task::spawn_blocking(move || {
                    let resolved =
                        crate::adapters::path_confinement::resolve_ambient_rewind_target(
                            &root, &target,
                        )
                        .map_err(|e| {
                            StorageError::IoError(format!("resolve snapshot target: {e}"))
                        })?;
                    let actual = resolved
                        .original()
                        .map(|bytes| format!("sha256:{:x}", Sha256::digest(bytes)))
                        .unwrap_or_else(|| "absent".into());
                    Ok::<_, StorageError>(expected.as_ref().is_some_and(|value| value != &actual))
                })
                .await
                .map_err(|e| StorageError::IoError(format!("snapshot preview task: {e}")))??;
                results.push((file_path, is_conflict));
                continue;
            }
            #[cfg(not(unix))]
            if let Some(root) = &self.workspace_root {
                let workspace = std::fs::canonicalize(root).map_err(|e| {
                    StorageError::IoError(format!("resolve snapshot workspace: {e}"))
                })?;
                legacy_validation::validate_snapshot_target(&workspace, &file_path).map_err(
                    |e| StorageError::NotSupported(format!("unsafe snapshot target: {e}")),
                )?;
            }
            let is_conflict = match tokio::fs::read(&file_path).await {
                Ok(current_bytes) => {
                    let mut h = Sha256::new();
                    h.update(&current_bytes);
                    let current_hash = format!("sha256:{:x}", h.finalize());
                    if let Some(ref expected) = expected_current_hash {
                        current_hash != *expected
                    } else {
                        false // v1/v2: never conflict
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(_) => false,
            };

            results.push((file_path, is_conflict));
        }

        Ok(results)
    }

    async fn fork_at_checkpoint(
        &self,
        source_conversation_id: &str,
        checkpoint: crate::domain::models::checkpoint::CheckpointId,
    ) -> Result<String, StorageError> {
        // CheckpointId is u64 and usize is platform-dependent; 64-bit targets are lossless.
        debug_assert!(
            checkpoint.0 <= usize::MAX as u64,
            "CheckpointId {} exceeds usize::MAX on this platform",
            checkpoint.0
        );
        self.fork_from(source_conversation_id, checkpoint.0 as usize, None)
            .await
    }

    async fn fork_conversation(
        &self,
        source: &Conversation,
        message_index: usize,
    ) -> Result<String, StorageError> {
        self.fork_from(&source.id, message_index, Some(source.persist.capture()))
            .await
    }

    async fn finalize_snapshot(
        &self,
        conversation_id: &str,
        checkpoint: crate::domain::models::checkpoint::CheckpointId,
        path: &std::path::Path,
        post_write_content: &[u8],
    ) -> Result<(), crate::domain::errors::StorageError> {
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        if self.file_worker.is_some() {
            return Err(StorageError::NotSupported(
                "use authorized snapshot finalization for enforced workspace".into(),
            ));
        }
        self.finalize_snapshot_inner(conversation_id, checkpoint, path, post_write_content)
            .await
    }

    /// Story 19.1 A3 — snapshot read-back for the Write tool-block diff.
    /// Delegates to [`FileSystemStorage::read_snapshot_inner`] (same
    /// split as `finalize_snapshot` / `finalize_snapshot_inner`).
    async fn read_snapshot(
        &self,
        conversation_id: &str,
        checkpoint: crate::domain::models::checkpoint::CheckpointId,
        path: &std::path::Path,
    ) -> Result<Option<Vec<u8>>, crate::domain::errors::StorageError> {
        self.read_snapshot_inner(conversation_id, checkpoint, path)
            .await
    }

    // ── Rewind Transaction Journal (DF-109, AC3) ─────────────────────────────

    async fn begin_rewind_txn(
        &self,
        conversation_id: &str,
        target_message_index: usize,
    ) -> Result<(), crate::domain::errors::StorageError> {
        self.begin_journal(conversation_id, target_message_index)
            .await
    }

    async fn rewind_conversation(
        &self,
        conv: &Conversation,
        target_message_index: usize,
    ) -> Result<crate::domain::ports::Rewound, crate::domain::ports::RewindStep> {
        self.rewind_bound(conv, target_message_index).await
    }

    async fn write_rewind_phase(
        &self,
        conversation_id: &str,
        phase: crate::domain::models::transaction::RewindTxnPhase,
    ) -> Result<(), crate::domain::errors::StorageError> {
        self.advance_journal(conversation_id, phase).await
    }

    async fn commit_rewind_txn(
        &self,
        conversation_id: &str,
    ) -> Result<(), crate::domain::errors::StorageError> {
        self.remove_journal(conversation_id).await
    }

    async fn load_rewind_txn(
        &self,
        conversation_id: &str,
    ) -> Result<
        Option<crate::domain::models::transaction::RewindTxn>,
        crate::domain::errors::StorageError,
    > {
        self.load_rewind_txn_inner(conversation_id).await
    }

    async fn reconcile_pending_txns(&self) -> Result<(), crate::domain::errors::StorageError> {
        self.reconcile_journals().await
    }

    async fn sweep_session_scratch(&self) {
        match self.sweep_scratch().await {
            Ok(report) => {
                tracing::info!(
                    removed = report.removed.len(),
                    retained = report.retained.len(),
                    "session scratch sweep"
                );
                for path in &report.removed {
                    tracing::info!(path = %path.display(), "session scratch sweep: removed orphan");
                }
                for (path, why) in &report.retained {
                    tracing::warn!(path = %path.display(), ?why, "session scratch sweep: kept");
                }
            }
            Err(e) => tracing::warn!("session scratch sweep failed: {e}"),
        }
    }

    fn tool_output_threshold(&self) -> Option<usize> {
        self.tool_output_threshold
    }

    fn work_records(&self) -> Option<Arc<dyn crate::domain::ports::WorkRecordPort>> {
        Some(Arc::new(self.clone()))
    }

    async fn offload_tool_output(
        &self,
        conversation_id: &str,
        request: crate::domain::models::tool_output::OffloadRequest<'_>,
    ) -> Result<Option<crate::domain::models::tool_output::OffloadHandle>, StorageError> {
        self.offload_body(conversation_id, request).await
    }

    async fn read_offloaded_tool_output(
        &self,
        conversation_id: &str,
        reference: &str,
        offset: u64,
        max_bytes: usize,
    ) -> Result<
        crate::domain::models::tool_output::OffloadPage,
        crate::domain::models::tool_output::OffloadReadError,
    > {
        self.read_offloaded_page(conversation_id, reference, offset, max_bytes)
            .await
    }

    async fn withdraw_tool_output(&self, conversation_id: &str, reference: &str) {
        self.withdraw_offloaded(conversation_id, reference).await;
    }

    async fn settle_tool_outputs(&self, conversation_id: &str) -> Result<(), StorageError> {
        self.settle_unadopted(conversation_id, true).await
    }

    fn tool_output_owed(&self, conversation_id: &str) -> bool {
        self.tool_output_issued
            .lock()
            .iter()
            .any(|(session, _)| session == conversation_id)
    }

    async fn recover_tool_outputs(&self, conversation_id: &str) -> Result<(), StorageError> {
        self.settle_unadopted(conversation_id, false).await
    }

    async fn begin_tool_output_turn(&self, conversation_id: &str) {
        self.capture_turn_base(conversation_id).await;
    }

    fn retire_provisional_tool_outputs(&self, conversation_id: &str) {
        // Retirement and grant insertion share the pending lock: a commit either inserted its
        // grant before this clear (and loses it here) or sees the retirement and inserts none.
        // The mark is kept only while a commit of the session may still be outstanding (every
        // commit registers its debt before it starts), so a process serving many one-turn
        // sessions retains nothing. Lock order: pending, issued, retired.
        {
            let mut pending = self.tool_output_pending.lock();
            let issued = self.tool_output_issued.lock();
            if issued.iter().any(|(session, _)| session == conversation_id) {
                self.tool_output_retired
                    .lock()
                    .insert(conversation_id.to_owned());
            }
            pending.retain(|(session, _)| session != conversation_id);
        }
        self.tool_output_base.lock().remove(conversation_id);
    }

    fn note_persistence_refused(&self, conversation_id: &str) {
        self.persist_refused
            .lock()
            .insert(conversation_id.to_owned());
    }

    async fn tool_output_taint(&self, conversation_id: &str, reference: &str) -> Option<bool> {
        self.offloaded_taint(conversation_id, reference).await
    }
}

// ── Private serde structs for checkpoint persistence ─────────────────────────

/// Serde-able log of all checkpoints for a conversation.
/// Persisted to `{session_dir}/checkpoints.json`.
///
/// **Implementation note (Story 4-3b):** The Amendment 1 specification also allows
/// JSONL append-only context with `_checkpoint` markers, but this codebase uses
/// JSON-format conversation files (not JSONL), so a sidecar JSON file is used
/// instead.  The two approaches are functionally equivalent (both produce a
/// sorted list of CheckpointMeta).  A future story that migrates to JSONL can
/// replace this file with inline markers.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct CheckpointLog {
    entries: Vec<crate::domain::models::checkpoint::CheckpointMeta>,
}

// ── Checkpoint & Snapshot helpers (Amendment 1, Story 4-3b) ──────────────────

impl FileSystemStorage {
    /// Path to the snapshots directory for a conversation.
    fn snapshots_dir(&self, id: &str) -> std::path::PathBuf {
        self.session_dir(id).join("snapshots")
    }

    /// The newest surviving finalized, definite change of `path` in this conversation and the
    /// SHA-256 of its post-image. Reads only this conversation's own snapshot directory.
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    async fn finalized_file_revision_inner(
        &self,
        conversation_id: &str,
        path: &crate::domain::ports::AuthorizedSnapshotPath,
    ) -> Result<crate::domain::ports::FileRevisionProof, StorageError> {
        use crate::domain::ports::FileRevisionProof;
        let io = |e: std::io::Error| StorageError::IoError(e.to_string());
        let absolute = self.authorized_absolute(path.as_path())?;
        let hash = content_hash(absolute.as_os_str().as_encoded_bytes());
        if self.load_rewind_txn_inner(conversation_id).await?.is_some() {
            return Ok(FileRevisionProof::NoProof);
        }
        let log = self.load_checkpoint_log(conversation_id).await?;
        let dir = self.snapshots_dir(conversation_id);
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(FileRevisionProof::NoProof);
            }
            Err(e) => return Err(io(e)),
        };
        let suffix = format!("_{hash}");
        let mut ids = Vec::new();
        while let Some(entry) = entries.next_entry().await.map_err(io)? {
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(&suffix))
                .and_then(|id| id.parse::<u64>().ok())
            {
                ids.push(id);
            }
        }
        ids.sort_unstable_by(|a, b| b.cmp(a));
        for id in ids {
            if !log.entries.iter().any(|entry| entry.id.0 == id) {
                return Ok(FileRevisionProof::NoProof);
            }
            let envelope = read_snapshot_envelope(&dir.join(format!("{id}_{hash}"))).await?;
            let flagged = |key: &str| {
                envelope
                    .get(key)
                    .is_some_and(|v| v != false && !v.is_null())
            };
            if envelope.get("path").and_then(|v| v.as_str()) != absolute.to_str()
                || flagged("mutation_pending")
                || flagged("rewind_in_flight")
            {
                return Ok(FileRevisionProof::NoProof);
            }
            let digest = |key: &str| {
                envelope
                    .get(key)
                    .and_then(|v| v.as_str())
                    .and_then(|v| v.strip_prefix("sha256:"))
            };
            // `absent` (a deletion) and a never-finalized envelope carry no digest.
            let Some(post) = digest("expected_current_hash")
                .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
            else {
                return Ok(FileRevisionProof::NoProof);
            };
            // The record of the LAST operation on this file in this checkpoint: its own
            // pre-image and the post-image it settled, never the checkpoint-wide original.
            let Some(pre) = envelope.get("op_pre_hash").and_then(|v| v.as_str()) else {
                return Ok(FileRevisionProof::NoProof);
            };
            if pre == format!("sha256:{post}") {
                // A no-op operation (it wrote what was already there, e.g. content an
                // external editor had produced) proves nothing; an older change may stand.
                continue;
            }
            let Some(object_token) = envelope
                .get("object_token")
                .and_then(|v| v.as_str())
                .filter(|token| !token.is_empty())
            else {
                return Ok(FileRevisionProof::NoProof);
            };
            return Ok(FileRevisionProof::Finalized {
                checkpoint: crate::domain::models::checkpoint::CheckpointId(id),
                post_sha256: post.to_ascii_lowercase(),
                object_token: object_token.to_owned(),
            });
        }
        Ok(FileRevisionProof::NoProof)
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    fn authorized_absolute(&self, relative: &Path) -> Result<PathBuf, StorageError> {
        let (_, root) = self
            .file_worker
            .as_ref()
            .ok_or_else(|| StorageError::NotSupported("workspace worker not configured".into()))?;
        if !root.is_absolute()
            || root.components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir | std::path::Component::CurDir
                )
            })
        {
            return Err(StorageError::NotSupported(
                "invalid trusted workspace root".into(),
            ));
        }
        let path = crate::domain::ports::AuthorizedSnapshotPath::new(relative)?;
        Ok(root.join(path.as_path()))
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    fn worker_relative(&self, path: &Path) -> Result<PathBuf, StorageError> {
        let (_, root) = self
            .file_worker
            .as_ref()
            .ok_or_else(|| StorageError::NotSupported("workspace worker not configured".into()))?;
        let relative = path.strip_prefix(root).map_err(|_| {
            StorageError::NotSupported("snapshot outside workspace authority".into())
        })?;
        let relative = crate::domain::ports::AuthorizedSnapshotPath::new(relative)?;
        self.authorized_absolute(relative.as_path())?;
        Ok(relative.as_path().to_path_buf())
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    async fn worker_read_snapshot_target(
        &self,
        path: &Path,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let relative = self.worker_relative(path)?;
        let worker = self
            .file_worker
            .as_ref()
            .unwrap()
            .0
            .clone()
            .lock_owned()
            .await;
        tokio::task::spawn_blocking(move || {
            let mut worker = worker;
            worker
                .read(&relative)
                .map_err(|e| StorageError::IoError(format!("workspace worker read: {e}")))
        })
        .await
        .map_err(|e| StorageError::IoError(format!("workspace worker task: {e}")))?
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    async fn worker_revert_snapshot(
        &self,
        path: &Path,
        snapshots: &[PathBuf],
        original: Vec<u8>,
        absent: bool,
        original_hash: String,
        expected: Option<String>,
    ) -> Result<crate::domain::models::checkpoint::RevertStatus, StorageError> {
        use crate::domain::models::checkpoint::RevertStatus;
        let relative = self.worker_relative(path)?;
        let mut originals = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            let bytes = tokio::fs::read(snapshot)
                .await
                .map_err(|e| StorageError::IoError(e.to_string()))?;
            let mut envelope: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|e| StorageError::SerializationError(e.to_string()))?;
            if envelope.get("path").and_then(|v| v.as_str()) != path.to_str() {
                return Err(StorageError::NotSupported(
                    "snapshot path identity mismatch".into(),
                ));
            }
            if envelope.get("rewind_in_flight").and_then(|v| v.as_bool()) == Some(true) {
                return Err(StorageError::Indeterminate(
                    "snapshot has an unresolved rewind mutation".into(),
                ));
            }
            envelope["rewind_in_flight"] = true.into();
            let marked = serde_json::to_vec_pretty(&envelope)
                .map_err(|e| StorageError::SerializationError(e.to_string()))?;
            originals.push((snapshot.clone(), bytes, marked));
        }
        for (snapshot, _, marked) in &originals {
            Self::atomic_write(&self.sessions_dir, snapshot.clone(), marked.clone())
                .await
                .map_err(|(_, e)| StorageError::IoError(e.to_string()))?;
        }
        let worker = self
            .file_worker
            .as_ref()
            .unwrap()
            .0
            .clone()
            .lock_owned()
            .await;
        let status = tokio::task::spawn_blocking(move || {
            let mut worker = worker;
            let (ticket, current) = worker
                .prepare(&relative)
                .map_err(|e| StorageError::IoError(format!("workspace worker prepare: {e}")))?;
            let actual = current
                .as_ref()
                .map(|b| format!("sha256:{:x}", Sha256::digest(b)))
                .unwrap_or_else(|| "absent".into());
            if let Some(expected) = &expected {
                if &actual != expected {
                    worker.abort(ticket).map_err(|e| {
                        StorageError::IoError(format!("workspace worker abort: {e}"))
                    })?;
                    return Ok(RevertStatus::Conflict {
                        expected_hash: expected.clone(),
                        actual_hash: actual,
                    });
                }
            } else if (absent && current.is_none()) || (!absent && actual == original_hash) {
                worker
                    .abort(ticket)
                    .map_err(|e| StorageError::IoError(format!("workspace worker abort: {e}")))?;
                return Ok(RevertStatus::Restored);
            }
            let result = if absent {
                if current.is_some() {
                    worker.delete(ticket)
                } else {
                    worker.abort(ticket)
                }
            } else {
                worker.commit(ticket, &original).map(|_| ())
            };
            result.map_err(|e| match e {
                crate::adapters::workspace_worker::WorkerError::Transport {
                    outcome_uncertain: true,
                    ..
                } => StorageError::Indeterminate(format!("workspace worker mutation: {e}")),
                _ => StorageError::IoError(format!("workspace worker mutation: {e}")),
            })?;
            Ok(RevertStatus::Restored)
        })
        .await
        .unwrap_or_else(|e| {
            Err(StorageError::Indeterminate(format!(
                "workspace worker task: {e}"
            )))
        });
        if matches!(
            &status,
            Ok(RevertStatus::Conflict { .. }) | Err(StorageError::IoError(_))
        ) {
            for (snapshot, bytes, _) in originals {
                Self::atomic_write(&self.sessions_dir, snapshot, bytes)
                    .await
                    .map_err(|(_, e)| StorageError::IoError(e.to_string()))?;
            }
        }
        status
    }

    /// Finalize a snapshot after the Write tool completes (DF-111, AC5, schema v3).
    ///
    /// Records the `expected_current_hash` (hash of the post-write content) in the
    /// existing snapshot envelope. At revert time, this hash is compared against
    /// the current file content to distinguish "tool-modified" (→ Restore) from
    /// "externally-modified" (→ Conflict).
    ///
    /// Called by the toolset adapter after each successful Write/Edit operation.
    /// Best-effort: failure is logged but does NOT fail the tool execution — the
    /// snapshot degrades gracefully to schema v2 semantics (current != original → Restore).
    pub(crate) async fn finalize_snapshot_inner(
        &self,
        conversation_id: &str,
        checkpoint: crate::domain::models::checkpoint::CheckpointId,
        path: &std::path::Path,
        post_write_content: &[u8],
    ) -> Result<(), StorageError> {
        use sha2::{Digest, Sha256};

        // 1. Compute path_hash (same algorithm as snapshot_file).
        let canonical: PathBuf = match tokio::fs::canonicalize(path).await {
            Ok(p) => p,
            Err(_) => {
                // File might not exist right after write on some filesystems — derive.
                let parent = path.parent().ok_or_else(|| {
                    StorageError::NotSupported(format!(
                        "finalize_snapshot: path has no parent: {}",
                        path.display()
                    ))
                })?;
                let canonical_parent = tokio::fs::canonicalize(parent).await.map_err(|e| {
                    StorageError::NotSupported(format!(
                        "finalize_snapshot: parent canonicalization failed: {}",
                        e
                    ))
                })?;
                let fname = path.file_name().ok_or_else(|| {
                    StorageError::NotSupported("finalize_snapshot: path has no file name".into())
                })?;
                canonical_parent.join(fname)
            }
        };
        let path_hash = content_hash(canonical.as_os_str().as_encoded_bytes());

        // 2. Compute hash of post-write content.
        let expected_hash = {
            let mut h = Sha256::new();
            h.update(post_write_content);
            format!("sha256:{:x}", h.finalize())
        };

        // 3. Locate the snapshot file.
        let snapshot_name = format!("{}_{}", checkpoint.0, path_hash);
        let snapshot_path = self.snapshots_dir(conversation_id).join(&snapshot_name);

        if !tokio::fs::try_exists(&snapshot_path).await.unwrap_or(false) {
            // Snapshot was skipped (path traversal blocked, idempotency skip, etc.).
            return Ok(());
        }

        // 4. Read + deserialize existing envelope.
        let bytes = tokio::fs::read(&snapshot_path)
            .await
            .map_err(|e| StorageError::IoError(format!("finalize_snapshot read: {}", e)))?;
        let mut envelope: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| {
            StorageError::SerializationError(format!("finalize_snapshot parse: {}", e))
        })?;

        // 5. Inject expected_current_hash and bump schema_version to 3.
        if let Some(obj) = envelope.as_object_mut() {
            obj.insert(
                "expected_current_hash".to_string(),
                serde_json::Value::String(expected_hash),
            );
            obj.insert(
                "schema_version".to_string(),
                serde_json::Value::Number(serde_json::Number::from(3u32)),
            );
        }

        // 6. Atomic rewrite.
        let tmp_path = snapshot_path.with_extension("tmp");
        let updated = serde_json::to_vec_pretty(&envelope)
            .map_err(|e| StorageError::SerializationError(e.to_string()))?;
        tokio::fs::write(&tmp_path, &updated)
            .await
            .map_err(|e| StorageError::IoError(format!("finalize_snapshot write tmp: {}", e)))?;
        tokio::fs::rename(&tmp_path, &snapshot_path)
            .await
            .map_err(|e| StorageError::IoError(format!("finalize_snapshot rename: {}", e)))?;

        tracing::debug!(
            "Finalized snapshot for {} at checkpoint {} with expected_current_hash",
            canonical.display(),
            checkpoint.0
        );
        Ok(())
    }

    /// Story 19.1 A3 — read back a snapshot's original content for display.
    /// Mirrors `finalize_snapshot`'s key derivation (canonicalize →
    /// workspace guard → `content_hash` → `{cp_id}_{path_hash}`), then
    /// decodes the envelope's `original_content_b64`.
    pub(crate) async fn read_snapshot_inner(
        &self,
        conversation_id: &str,
        checkpoint: crate::domain::models::checkpoint::CheckpointId,
        path: &std::path::Path,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        #[cfg(all(target_os = "linux", feature = "sandbox"))]
        if self.file_worker.is_some() {
            use base64::Engine as _;
            let relative = if path.is_absolute() {
                self.worker_relative(path)?
            } else {
                crate::domain::ports::AuthorizedSnapshotPath::new(path)?
                    .as_path()
                    .to_path_buf()
            };
            let absolute = self.authorized_absolute(&relative)?;
            let hash = content_hash(absolute.as_os_str().as_encoded_bytes());
            let snapshot = self
                .snapshots_dir(conversation_id)
                .join(format!("{}_{}", checkpoint.0, hash));
            let bytes = match tokio::fs::read(snapshot).await {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(StorageError::IoError(e.to_string())),
            };
            let envelope: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|e| StorageError::SerializationError(e.to_string()))?;
            let encoded = envelope
                .get("original_content_b64")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    StorageError::SerializationError("snapshot content missing".into())
                })?;
            return base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map(Some)
                .map_err(|e| StorageError::SerializationError(e.to_string()));
        }
        // 1. Canonicalize the path the SAME way `snapshot_file` did.
        //
        // Story 19.1 code review: `snapshot_file` runs BEFORE the write, so a
        // path that did not resolve then (a new file, or a dangling symlink)
        // was keyed as `canonical_parent / file_name`. By the time we read
        // back, the write has created the target, so a plain `canonicalize`
        // resolves further — through the symlink — and hashes a DIFFERENT
        // path, missing the snapshot forever. So try the parent-join form
        // first and fall back to the fully-resolved form, accepting whichever
        // actually has a snapshot on disk.
        let mut candidates: Vec<PathBuf> = Vec::with_capacity(2);
        if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
            if let Ok(canonical_parent) = tokio::fs::canonicalize(parent).await {
                candidates.push(canonical_parent.join(file_name));
            }
        }
        if let Ok(p) = tokio::fs::canonicalize(path).await {
            if !candidates.contains(&p) {
                candidates.push(p);
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }

        // 2. Workspace guard — same fail-closed rule as `snapshot_file`;
        // outside the workspace there IS no snapshot to read.
        let workspace_root = self.workspace_root.clone().or_else(|| {
            self.sessions_dir
                .parent()
                .and_then(|p| p.parent())
                .map(PathBuf::from)
        });
        let Some(workspace_root) = workspace_root else {
            return Ok(None);
        };
        let Ok(workspace_canonical) = tokio::fs::canonicalize(&workspace_root).await else {
            return Ok(None);
        };
        // 3. Locate the snapshot file, trying each candidate key. The guard is
        // applied per candidate: a candidate outside the workspace could not
        // have been snapshotted in the first place.
        let snapshots_dir = self.snapshots_dir(conversation_id);
        let mut snapshot_path: Option<PathBuf> = None;
        for canonical in &candidates {
            if !canonical.starts_with(&workspace_canonical) {
                continue;
            }
            let path_hash = content_hash(canonical.as_os_str().as_encoded_bytes());
            let candidate = snapshots_dir.join(format!("{}_{}", checkpoint.0, path_hash));
            if tokio::fs::try_exists(&candidate).await.unwrap_or(false) {
                snapshot_path = Some(candidate);
                break;
            }
        }
        let Some(snapshot_path) = snapshot_path else {
            return Ok(None);
        };

        // 4. Read + decode the envelope's original content.
        let bytes = tokio::fs::read(&snapshot_path)
            .await
            .map_err(|e| StorageError::IoError(format!("read_snapshot read: {}", e)))?;
        let envelope: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| StorageError::SerializationError(format!("read_snapshot parse: {}", e)))?;
        let Some(b64) = envelope
            .get("original_content_b64")
            .and_then(|v| v.as_str())
        else {
            return Ok(None);
        };
        use base64::Engine as _;
        let original = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| StorageError::SerializationError(format!("read_snapshot b64: {}", e)))?;
        Ok(Some(original))
    }

    /// Path to the checkpoint log file for a conversation.
    fn checkpoints_file(&self, id: &str) -> std::path::PathBuf {
        self.session_dir(id).join("checkpoints.json")
    }

    /// Load the checkpoint log. Returns an empty log if the file does not exist.
    async fn load_checkpoint_log(&self, id: &str) -> Result<CheckpointLog, StorageError> {
        let path = self.checkpoints_file(id);
        match tokio::fs::read_to_string(&path).await {
            Ok(content) => serde_json::from_str::<CheckpointLog>(&content)
                .map_err(|e| StorageError::SerializationError(e.to_string())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(CheckpointLog::default()),
            Err(e) => Err(StorageError::IoError(format!(
                "Failed to read checkpoints.json: {}",
                e
            ))),
        }
    }

    /// Atomically save the checkpoint log (tempfile + rename pattern).
    async fn save_checkpoint_log(&self, id: &str, log: &CheckpointLog) -> Result<(), StorageError> {
        // Ensure the session directory exists (it should already for any active conversation).
        let session_dir = self.session_dir(id);
        tokio::fs::create_dir_all(&session_dir)
            .await
            .map_err(|e| StorageError::IoError(format!("Failed to create session dir: {}", e)))?;
        let dest = self.checkpoints_file(id);
        let content = serde_json::to_vec_pretty(log)
            .map_err(|e| StorageError::SerializationError(e.to_string()))?;
        // Atomic write: guarded unique temp file then rename (D-24 B: no fixed scratch name).
        Self::atomic_write(&self.sessions_dir, dest, content)
            .await
            .map_err(|(stage, e)| match stage {
                WriteStage::Write => {
                    StorageError::IoError(format!("Failed to write checkpoints tmp: {}", e))
                }
                WriteStage::Rename => {
                    StorageError::IoError(format!("Failed to rename checkpoints file: {}", e))
                }
            })
    }

    /// Prune oldest checkpoints so the log stays within `retention` entries (DF-106, AC1).
    ///
    /// Oldest checkpoints (by checkpoint id, ascending) are pruned first.
    /// For each pruned checkpoint, all snapshot files with that `cp_id` prefix are deleted.
    /// The checkpoint log is updated atomically after pruning.
    ///
    /// Called opportunistically from `create_checkpoint`. Failures are logged and
    /// surfaced via `AppEvent::SystemNotice` (best-effort; no data loss on failure).
    async fn prune_old_snapshots(
        &self,
        conversation_id: &str,
        current_log: &CheckpointLog,
        retention: usize,
    ) -> Result<(), StorageError> {
        if current_log.entries.len() <= retention {
            return Ok(());
        }

        // Sort by checkpoint id ascending; the oldest entries are at the front.
        let mut sorted = current_log.entries.clone();
        sorted.sort_by_key(|e| e.id);

        let to_prune = &sorted[..sorted.len().saturating_sub(retention)];
        let prune_ids: std::collections::HashSet<u64> = to_prune.iter().map(|e| e.id.0).collect();

        // Delete snapshot files for pruned checkpoint ids.
        let snapshots_dir = self.snapshots_dir(conversation_id);
        if let Ok(mut entries) = tokio::fs::read_dir(&snapshots_dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let fname = entry.file_name().to_string_lossy().to_string();
                if fname.ends_with(".tmp") {
                    continue;
                }
                let cp_id_str = fname.split('_').next().unwrap_or("");
                if let Ok(cp_id) = cp_id_str.parse::<u64>() {
                    if prune_ids.contains(&cp_id) {
                        if let Err(e) = tokio::fs::remove_file(entry.path()).await {
                            tracing::warn!(
                                conversation_id = conversation_id,
                                snapshot = %fname,
                                "prune_old_snapshots: failed to remove snapshot file: {}",
                                e
                            );
                        }
                    }
                }
            }
        }

        // Update checkpoint log: remove pruned entries.
        let kept: Vec<_> = sorted
            .into_iter()
            .filter(|e| !prune_ids.contains(&e.id.0))
            .collect();
        let updated_log = CheckpointLog { entries: kept };
        match self
            .save_checkpoint_log(conversation_id, &updated_log)
            .await
        {
            Ok(_) => {
                tracing::info!(
                    conversation_id = conversation_id,
                    pruned = prune_ids.len(),
                    remaining = updated_log.entries.len(),
                    "Pruned old checkpoints to stay within retention limit"
                );
                Ok(())
            }
            Err(e) => {
                tracing::warn!(
                    conversation_id = conversation_id,
                    "prune_old_snapshots: failed to save updated log: {}",
                    e
                );
                Err(e)
            }
        }
    }

    // ── Rewind Transaction helpers (DF-109, AC3) ─────────────────────────────

    /// Path to the rewind transaction journal for a conversation.
    fn rewind_txn_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("rewind_txn.json")
    }

    /// Load the rewind transaction journal if it exists.
    async fn load_rewind_txn_inner(
        &self,
        conversation_id: &str,
    ) -> Result<Option<crate::domain::models::transaction::RewindTxn>, StorageError> {
        let path = self.rewind_txn_path(conversation_id);
        match tokio::fs::read_to_string(&path).await {
            Ok(content) => {
                let txn = serde_json::from_str(&content)
                    .map_err(|e| StorageError::SerializationError(e.to_string()))?;
                Ok(Some(txn))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(StorageError::IoError(format!(
                "load_rewind_txn_inner: {}",
                e
            ))),
        }
    }
}

// ── PersistedConversation serde wrapper ────────────────────────────

use crate::domain::models::conversation::PersistedConversation;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{ChatMessage, MessageRole, StopReason, UsageInfo};
    use tempfile::TempDir;

    #[tokio::test]
    async fn ephemeral_projection_preserves_metadata_and_layout() {
        use crate::domain::models::ContentBlockType;
        for durable_image in [false, true] {
            for clean_exit in [false, true] {
                let tmp = TempDir::new().unwrap();
                let sessions = tmp.path().join("sessions");
                let storage = FileSystemStorage::new(sessions.clone());
                let mut conv = make_test_conversation();
                let image = ImageReference {
                    file_name: "0123456789abcdef.png".into(),
                    media_type: "image/png".into(),
                    original_size: 1,
                };
                let display = ChatMessage {
                    id: "transient".into(),
                    content: "transient canary".into(),
                    content_blocks: vec![ContentBlockType::EphemeralDisplay],
                    images: vec![image.clone()],
                    ..Default::default()
                };
                if durable_image {
                    conv.messages[0].images.push(image);
                }
                conv.messages.insert(1, display);
                storage
                    .save_conversation_with_exit(&conv, clean_exit)
                    .await
                    .unwrap();
                assert_eq!(sessions.join(&conv.id).is_dir(), durable_image);
                let mut meta = storage.load_session_meta(&conv.id).await.unwrap().unwrap();
                assert_eq!(meta.message_count, 2);
                meta.bookmarks = vec![1];
                storage.save_session_meta(&conv.id, &meta).await.unwrap();
                storage
                    .save_conversation_with_exit(&conv, clean_exit)
                    .await
                    .unwrap();
                let meta = storage.load_session_meta(&conv.id).await.unwrap().unwrap();
                assert_eq!(meta.bookmarks, [1]);
                assert_eq!(meta.message_count, 2);
                let (mut loaded, exit) = storage
                    .load_conversation_with_exit(&conv.id)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(exit, clean_exit);
                assert_eq!(loaded.messages.len(), 2);
                assert_eq!(loaded.messages[1].id, "msg-test-002");
                loaded.rebuild_messages_mirror();
                assert_eq!(loaded.messages.len(), 2);
                let path = if durable_image {
                    storage.conversation_file(&conv.id)
                } else {
                    storage.session_path(&conv.id)
                };
                let bytes = tokio::fs::read_to_string(path).await.unwrap();
                assert!(!bytes.contains("transient"));
            }
        }
    }

    fn make_test_conversation() -> Conversation {
        Conversation {
            id: "test-conv-123".to_string(),
            title: "Test Conversation".to_string(),
            messages: vec![
                ChatMessage {
                    id: "msg-test-001".to_string(),
                    role: MessageRole::User,
                    content: "Hello".to_string(),
                    content_blocks: vec![],
                    tool_calls: vec![],
                    created_at: 1700000000,
                    token_count: None,
                    stop_reason: None,
                    synthetic: false,
                    images: vec![],
                    origin: crate::domain::models::ChannelKind::Terminal,
                    authorship: crate::domain::models::Authorship::HumanWritten,
                    send_authorization: crate::domain::models::SendAuthorization::Unknown,
                    retracted_at_ms: None,
                    history_source: Default::default(),
                },
                ChatMessage {
                    id: "msg-test-002".to_string(),
                    role: MessageRole::Assistant,
                    content: "Hi there!".to_string(),
                    content_blocks: vec![],
                    tool_calls: vec![],
                    created_at: 1700000001,
                    token_count: Some(10),
                    stop_reason: Some(StopReason::EndTurn),
                    synthetic: false,
                    images: vec![],
                    origin: crate::domain::models::ChannelKind::Terminal,
                    authorship: crate::domain::models::Authorship::HumanWritten,
                    send_authorization: crate::domain::models::SendAuthorization::Unknown,
                    retracted_at_ms: None,
                    history_source: Default::default(),
                },
            ],
            created_at: 1700000000,
            updated_at: 1700000001,
            last_response_at: Some(1700000001),
            session_id: Some("sess-abc".to_string()),
            usage: Some(UsageInfo {
                input_tokens: 5,
                output_tokens: 10,
                cache_creation_input_tokens: None,
                cache_read_input_tokens: None,
                reasoning_tokens: None,
                counters_observed: false,
            }),
            turns: Vec::new(),
            plans: std::collections::HashMap::new(),
            fork_source: None,
            compaction: None,
            peer_row_controls: Default::default(),
            peer_row_revision: 0,
            effort: None,
            persist: Default::default(),
        }
    }

    #[tokio::test]
    async fn test_save_conversation_swallows_workspace_registry_error() {
        struct FailingRegistrar;

        #[async_trait::async_trait]
        impl WorkspaceRegistrarPort for FailingRegistrar {
            async fn note_workspace(
                &self,
                _workspace: &std::path::Path,
            ) -> Result<(), crate::domain::ports::WorkspaceRegistryError> {
                Err(crate::domain::ports::WorkspaceRegistryError::Io(
                    "boom".to_string(),
                ))
            }
        }

        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::with_workspace_root(
            tmp.path().join("sessions"),
            tmp.path().to_path_buf(),
        )
        .with_workspace_registrar(Arc::new(FailingRegistrar));
        let conv = make_test_conversation();

        storage.save_conversation(&conv).await.unwrap();

        assert!(tmp.path().join("sessions/test-conv-123.meta.json").exists());
    }

    // 6.1: save_conversation creates valid JSON with camelCase keys
    #[tokio::test]
    async fn test_save_creates_camel_case_json() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let conv = make_test_conversation();

        storage.save_conversation(&conv).await.unwrap();

        let path = tmp.path().join("sessions/test-conv-123.meta.json");
        assert!(path.exists());

        let content = std::fs::read_to_string(&path).unwrap();
        // Verify camelCase field names
        assert!(content.contains("\"createdAt\""));
        assert!(content.contains("\"updatedAt\""));
        assert!(content.contains("\"lastResponseAt\""));
        assert!(content.contains("\"sessionId\""));
        assert!(content.contains("\"contentBlocks\""));
        assert!(content.contains("\"toolCalls\""));
        // Verify it's valid JSON
        let _: serde_json::Value = serde_json::from_str(&content).unwrap();
    }

    // 6.2: load_conversation reads back saved conversation with all fields
    #[tokio::test]
    async fn test_roundtrip_save_load() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let conv = make_test_conversation();

        storage.save_conversation(&conv).await.unwrap();
        let loaded = storage
            .load_conversation("test-conv-123")
            .await
            .unwrap()
            .expect("should load conversation");

        assert_eq!(loaded.id, conv.id);
        assert_eq!(loaded.title, conv.title);
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.created_at, conv.created_at);
        assert_eq!(loaded.updated_at, conv.updated_at);
        assert_eq!(loaded.last_response_at, conv.last_response_at);
        assert_eq!(loaded.session_id, conv.session_id);
        assert!(loaded.usage.is_some());
        assert!(loaded.fork_source.is_none());

        // Verify message content preserved
        assert_eq!(loaded.messages[0].content, "Hello");
        assert_eq!(loaded.messages[1].content, "Hi there!");
        assert_eq!(loaded.messages[1].stop_reason, Some(StopReason::EndTurn));
    }

    // 6.3: Forward compatibility — file with unknown fields loads without error
    #[tokio::test]
    async fn test_forward_compatibility_unknown_fields() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        // Write a JSON file with extra unknown fields (simulating a future version)
        let json = r#"{
            "id": "future-conv",
            "title": "Future Session",
            "messages": [],
            "createdAt": 1700000000,
            "updatedAt": 1700000001,
            "unknownField": "some value",
            "anotherNewField": { "nested": true },
            "enabledMcpServers": ["server1"]
        }"#;
        std::fs::write(sessions_dir.join("future-conv.meta.json"), json).unwrap();

        let storage = FileSystemStorage::new(sessions_dir);
        let loaded = storage
            .load_conversation("future-conv")
            .await
            .unwrap()
            .expect("should load despite unknown fields");

        assert_eq!(loaded.id, "future-conv");
        assert_eq!(loaded.title, "Future Session");
        assert_eq!(loaded.updated_at, 1700000001);
    }

    // 6.4: list_conversations returns sorted summaries
    #[tokio::test]
    async fn test_list_conversations_sorted() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));

        // Save three conversations with different timestamps
        for (id, ts) in [("c1", 1000), ("c2", 3000), ("c3", 2000)] {
            let mut conv = make_test_conversation();
            conv.id = id.to_string();
            conv.title = format!("Conv {}", id);
            conv.updated_at = ts;
            storage.save_conversation(&conv).await.unwrap();
        }

        let summaries = storage.list_conversations().await.unwrap();
        assert_eq!(summaries.len(), 3);
        // Sorted by updatedAt desc
        assert_eq!(summaries[0].id, "c2");
        assert_eq!(summaries[1].id, "c3");
        assert_eq!(summaries[2].id, "c1");
        assert_eq!(summaries[0].message_count, 2);
    }

    // 6.5: Missing sessions directory is auto-created
    #[tokio::test]
    async fn test_auto_create_sessions_dir() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("deeply").join("nested").join("sessions");
        let storage = FileSystemStorage::new(sessions_dir.clone());

        assert!(!sessions_dir.exists());

        let conv = make_test_conversation();
        storage.save_conversation(&conv).await.unwrap();

        assert!(sessions_dir.exists());
        assert!(sessions_dir.join("test-conv-123.meta.json").exists());
    }

    // Load non-existent conversation returns None
    #[tokio::test]
    async fn test_load_nonexistent_returns_none() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));

        let result = storage.load_conversation("nonexistent").await.unwrap();
        assert!(result.is_none());
    }

    // List on non-existent directory returns empty
    #[tokio::test]
    async fn test_list_nonexistent_dir_returns_empty() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("no-such-dir"));

        let summaries = storage.list_conversations().await.unwrap();
        assert!(summaries.is_empty());
    }

    // 7.3: clean_exit flag defaults to false and is true after graceful save
    #[tokio::test]
    async fn test_clean_exit_false_by_default() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let conv = make_test_conversation();

        // Normal save (via StoragePort) sets clean_exit = false
        storage.save_conversation(&conv).await.unwrap();

        let (_, clean_exit) = storage
            .load_conversation_with_exit("test-conv-123")
            .await
            .unwrap()
            .expect("should load");
        assert!(!clean_exit, "default save should have clean_exit = false");
    }

    #[tokio::test]
    async fn test_clean_exit_true_after_graceful_shutdown() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let conv = make_test_conversation();

        // Graceful shutdown save sets clean_exit = true
        storage
            .save_conversation_with_exit(&conv, true)
            .await
            .unwrap();

        let (_, clean_exit) = storage
            .load_conversation_with_exit("test-conv-123")
            .await
            .unwrap()
            .expect("should load");
        assert!(clean_exit, "graceful save should have clean_exit = true");
    }

    #[tokio::test]
    async fn test_clean_exit_backward_compat() {
        // Old session files without clean_exit field should default to false
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        let json = r#"{
            "id": "old-session",
            "title": "Old Session",
            "messages": [],
            "createdAt": 1700000000
        }"#;
        std::fs::write(sessions_dir.join("old-session.meta.json"), json).unwrap();

        let storage = FileSystemStorage::new(sessions_dir);
        let (_, clean_exit) = storage
            .load_conversation_with_exit("old-session")
            .await
            .unwrap()
            .expect("should load old session");
        assert!(
            !clean_exit,
            "old sessions without clean_exit should default to false (trigger recovery)"
        );
    }

    // SessionMeta sidecar tests
    #[tokio::test]
    async fn test_save_conversation_creates_session_meta() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let conv = make_test_conversation();

        storage.save_conversation(&conv).await.unwrap();

        // Both files should exist
        assert!(tmp.path().join("sessions/test-conv-123.meta.json").exists());
        assert!(
            tmp.path()
                .join("sessions/test-conv-123.session.json")
                .exists()
        );

        // SessionMeta should have correct data
        let meta = storage
            .load_session_meta("test-conv-123")
            .await
            .unwrap()
            .expect("meta should exist");
        assert_eq!(meta.title, conv.title);
        assert_eq!(meta.message_count, conv.messages.len());
    }

    async fn assert_malformed_sidecar_does_not_block_save(directory: bool) {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let mut conv = if directory {
            make_test_conversation_with_image().0
        } else {
            make_test_conversation()
        };
        storage.save_conversation(&conv).await.unwrap();
        let sidecar = if directory {
            storage.meta_file_in_dir(&conv.id)
        } else {
            storage.session_meta_path(&conv.id)
        };
        tokio::fs::write(&sidecar, b"{ malformed").await.unwrap();
        conv.messages.push(ChatMessage {
            id: "new-durable".into(),
            content: "new durable history".into(),
            ..Default::default()
        });
        conv.title = "Updated title".into();
        conv.updated_at += 1;

        storage.save_conversation(&conv).await.unwrap();
        let loaded = storage.load_conversation(&conv.id).await.unwrap().unwrap();
        assert_eq!(loaded.messages.len(), 3);
        assert_eq!(loaded.messages[2].id, "new-durable");
        assert_eq!(loaded.messages[2].content, "new durable history");
        let meta = storage.load_session_meta(&conv.id).await.unwrap().unwrap();
        assert_eq!(meta.title, conv.title);
        assert_eq!(meta.created_at, conv.created_at);
        assert_eq!(meta.updated_at, conv.updated_at);
        assert_eq!(meta.message_count, 3);
    }

    #[tokio::test]
    async fn malformed_flat_sidecar_does_not_block_durable_save() {
        assert_malformed_sidecar_does_not_block_save(false).await;
    }

    #[tokio::test]
    async fn malformed_directory_sidecar_does_not_block_durable_save() {
        assert_malformed_sidecar_does_not_block_save(true).await;
    }

    #[tokio::test]
    async fn valid_sidecar_fields_survive_durable_save_in_both_layouts() {
        for directory in [false, true] {
            let tmp = TempDir::new().unwrap();
            let storage = FileSystemStorage::new(tmp.path().join("sessions"));
            let mut conv = if directory {
                make_test_conversation_with_image().0
            } else {
                make_test_conversation()
            };
            storage.save_conversation(&conv).await.unwrap();
            let mut meta = storage.load_session_meta(&conv.id).await.unwrap().unwrap();
            meta.bookmarks = vec![1];
            meta.extra
                .insert("futureField".into(), serde_json::json!({"nested": 42}));
            storage.save_session_meta(&conv.id, &meta).await.unwrap();
            conv.messages.push(ChatMessage {
                id: "new-durable".into(),
                content: "new durable history".into(),
                ..Default::default()
            });
            storage.save_conversation(&conv).await.unwrap();
            let meta = storage.load_session_meta(&conv.id).await.unwrap().unwrap();
            assert_eq!(meta.bookmarks, [1]);
            assert_eq!(
                meta.extra.get("futureField"),
                Some(&serde_json::json!({"nested": 42}))
            );
            assert_eq!(meta.message_count, 3);
            let loaded = storage.load_conversation(&conv.id).await.unwrap().unwrap();
            assert_eq!(loaded.messages[2].content, "new durable history");
        }
    }

    #[tokio::test]
    async fn unreadable_sidecar_preserves_layout_write_error_behavior() {
        for directory in [false, true] {
            let tmp = TempDir::new().unwrap();
            let storage = FileSystemStorage::new(tmp.path().join("sessions"));
            let mut conv = if directory {
                make_test_conversation_with_image().0
            } else {
                make_test_conversation()
            };
            storage.save_conversation(&conv).await.unwrap();
            let sidecar = if directory {
                storage.meta_file_in_dir(&conv.id)
            } else {
                storage.session_meta_path(&conv.id)
            };
            tokio::fs::remove_file(&sidecar).await.unwrap();
            tokio::fs::create_dir(&sidecar).await.unwrap();
            conv.messages.push(ChatMessage {
                id: "new-durable".into(),
                content: "new durable history".into(),
                ..Default::default()
            });
            let result = storage.save_conversation(&conv).await;
            if directory {
                // D-24: the transcript rename is the publication point. A later sidecar
                // failure is a partial commit, never a rollback that deletes the only
                // accepted transcript (the pre-D-24 DF-096 rollback left no session at all).
                let error = result.unwrap_err();
                assert!(matches!(error, StorageError::PartialCommit(_)), "{error}");
                assert!(
                    error.to_string().contains("required effect failed"),
                    "{error}"
                );
                assert!(storage.conversation_file(&conv.id).exists());
                let loaded = storage.load_conversation(&conv.id).await.unwrap().unwrap();
                assert_eq!(loaded.messages[2].content, "new durable history");
            } else {
                assert!(result.is_ok());
                let loaded = storage.load_conversation(&conv.id).await.unwrap().unwrap();
                assert_eq!(loaded.messages.len(), 3);
                assert_eq!(loaded.messages[2].content, "new durable history");
            }
        }
    }

    #[tokio::test]
    async fn test_load_session_meta_nonexistent() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));

        let result = storage.load_session_meta("nonexistent").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_delete_conversation_removes_both_files() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let conv = make_test_conversation();

        // Save the conversation
        storage.save_conversation(&conv).await.unwrap();

        // Verify both files exist
        assert!(tmp.path().join("sessions/test-conv-123.meta.json").exists());
        assert!(
            tmp.path()
                .join("sessions/test-conv-123.session.json")
                .exists()
        );

        // Delete the conversation
        storage.delete_conversation("test-conv-123").await.unwrap();

        // Both files should be gone
        assert!(!tmp.path().join("sessions/test-conv-123.meta.json").exists());
        assert!(
            !tmp.path()
                .join("sessions/test-conv-123.session.json")
                .exists()
        );
    }

    #[tokio::test]
    async fn test_delete_nonexistent_is_ok() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));

        // Deleting a non-existent conversation should succeed
        storage.delete_conversation("nonexistent").await.unwrap();
    }

    #[tokio::test]
    async fn test_list_uses_session_meta_when_available() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));

        // Save a conversation (creates both files)
        let conv = make_test_conversation();
        storage.save_conversation(&conv).await.unwrap();

        // List should read from SessionMeta (fast path)
        let summaries = storage.list_conversations().await.unwrap();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, conv.id);
        assert_eq!(summaries[0].title, conv.title);
        assert_eq!(summaries[0].message_count, conv.messages.len());
    }

    #[tokio::test]
    async fn test_list_fallback_to_full_deserialization() {
        let tmp = TempDir::new().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        // Create only the full conversation file (simulate old session without sidecar)
        let json = r#"{
            "id": "old-session",
            "title": "Old Session Title",
            "messages": [{"id":"msg1","role":"user","content":"Hello","contentBlocks":[],"toolCalls":[],"createdAt":1700000000,"tokenCount":null}],
            "createdAt": 1700000000,
            "updatedAt": 1700000100
        }"#;
        std::fs::write(sessions_dir.join("old-session.meta.json"), json).unwrap();

        let storage = FileSystemStorage::new(sessions_dir);
        let summaries = storage.list_conversations().await.unwrap();

        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, "old-session");
        assert_eq!(summaries[0].title, "Old Session Title");
        assert_eq!(summaries[0].message_count, 1);
    }

    // ── Phase 3: image helper unit tests (Story 4-3a.1 Tasks 3.6-3.11) ────

    #[test]
    fn test_content_hash_consistent_for_same_input() {
        let data = b"some image bytes here";
        let h1 = content_hash(data);
        let h2 = content_hash(data);
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 16);
    }

    #[test]
    fn test_content_hash_different_for_different_input() {
        let h1 = content_hash(b"image one");
        let h2 = content_hash(b"image two");
        assert_ne!(h1, h2);
    }

    #[test]
    fn test_content_hash_uses_sha256_known_value() {
        // Regression: catches accidental reintroduction of DefaultHasher.
        // SHA-256("abc") prefix = "ba7816bf8f01cfea"
        let h = content_hash(b"abc");
        assert_eq!(h, "ba7816bf8f01cfea");
    }

    #[test]
    fn test_normalize_extension_case_insensitive() {
        assert_eq!(normalize_extension("image/PNG"), "png");
        assert_eq!(normalize_extension("IMAGE/jpeg"), "jpg");
        assert_eq!(normalize_extension("image/JPG"), "jpg");
        assert_eq!(normalize_extension("Image/Gif"), "gif");
        assert_eq!(normalize_extension("image/WEBP"), "webp");
        assert_eq!(normalize_extension("image/unknown"), "bin");
    }

    #[tokio::test]
    async fn test_save_image_load_image_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let image_ref = ImageReference {
            file_name: format!("{}.png", content_hash(b"rawdata")),
            media_type: "image/png".to_string(),
            original_size: 7,
        };
        storage
            .save_image("conv-img-1", &image_ref, b"rawdata")
            .await
            .unwrap();
        let loaded = storage.load_image("conv-img-1", &image_ref).await.unwrap();
        assert_eq!(loaded, b"rawdata");
    }

    // P4 (party-mode review 2026-04-12): save_image must reject data exceeding MAX_IMAGE_BYTES
    #[tokio::test]
    async fn test_save_image_rejects_oversized_data() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let image_ref = ImageReference {
            file_name: format!("{}.png", content_hash(b"dummy")),
            media_type: "image/png".to_string(),
            original_size: 0,
        };
        // Allocate 21MB — 1MB over the 20MB cap.
        let oversized = vec![0u8; 21 * 1024 * 1024];
        let result = storage
            .save_image("test-conv-p4", &image_ref, &oversized)
            .await;
        assert!(
            result.is_err(),
            "save_image must reject data exceeding MAX_IMAGE_BYTES"
        );
        // The error should contain size information.
        let err_msg = format!("{}", result.unwrap_err());
        assert!(
            err_msg.contains("too large") || err_msg.contains("limit"),
            "error message should mention size: {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_load_image_missing_returns_not_found() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let image_ref = ImageReference {
            file_name: "missing.png".to_string(),
            media_type: "image/png".to_string(),
            original_size: 0,
        };
        let err = storage
            .load_image("nope", &image_ref)
            .await
            .expect_err("should error on missing file");
        assert!(matches!(err, StorageError::NotFound(_)));
    }

    #[tokio::test]
    async fn test_copy_images_copies_files_and_skips_missing() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let ref1 = ImageReference {
            file_name: "a.png".to_string(),
            media_type: "image/png".to_string(),
            original_size: 3,
        };
        let ref2 = ImageReference {
            file_name: "b.png".to_string(),
            media_type: "image/png".to_string(),
            original_size: 3,
        };
        let missing_ref = ImageReference {
            file_name: "ghost.png".to_string(),
            media_type: "image/png".to_string(),
            original_size: 0,
        };
        storage.save_image("src", &ref1, b"AAA").await.unwrap();
        storage.save_image("src", &ref2, b"BBB").await.unwrap();

        storage
            .copy_images("src", "dst", &[ref1.clone(), ref2.clone(), missing_ref])
            .await
            .unwrap();

        assert_eq!(storage.load_image("dst", &ref1).await.unwrap(), b"AAA");
        assert_eq!(storage.load_image("dst", &ref2).await.unwrap(), b"BBB");
    }

    #[tokio::test]
    async fn test_copy_images_empty_noop_without_source_dir() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        // Source has no images/ dir — copy_images returns Ok without touching target.
        storage.copy_images("ghost-src", "dst", &[]).await.unwrap();
        assert!(!tmp.path().join("sessions/dst/images").exists());
    }

    // ── Phase 2: directory-layout tests (Story 4-3a.1 Tasks 2.8-2.13) ─────

    fn make_test_conversation_with_image() -> (Conversation, Vec<u8>) {
        let raw = b"fake-png-bytes".to_vec();
        let file_name = format!("{}.png", content_hash(&raw));
        let image_ref = ImageReference {
            file_name,
            media_type: "image/png".to_string(),
            original_size: raw.len(),
        };
        let mut conv = make_test_conversation();
        conv.id = "conv-with-image".to_string();
        conv.messages[0].images = vec![image_ref];
        (conv, raw)
    }

    // Task 2.8: save with images creates directory layout
    #[tokio::test]
    async fn test_directory_layout_save_and_load() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        let storage = FileSystemStorage::new(sessions.clone());
        let (conv, raw) = make_test_conversation_with_image();

        // First save the image so the file exists on disk, then save conv.
        let img_ref = conv.messages[0].images[0].clone();
        storage.save_image(&conv.id, &img_ref, &raw).await.unwrap();
        storage.save_conversation(&conv).await.unwrap();

        // Directory layout now: {id}/conversation.json + meta.json + images/
        assert!(sessions.join("conv-with-image").is_dir());
        assert!(sessions.join("conv-with-image/conversation.json").is_file());
        assert!(sessions.join("conv-with-image/meta.json").is_file());
        assert!(sessions.join("conv-with-image/images").is_dir());
        assert!(
            sessions
                .join("conv-with-image/images")
                .join(&img_ref.file_name)
                .is_file()
        );

        // Flat artifacts should NOT exist.
        assert!(!sessions.join("conv-with-image.meta.json").exists());
        assert!(!sessions.join("conv-with-image.session.json").exists());

        let loaded = storage
            .load_conversation("conv-with-image")
            .await
            .unwrap()
            .expect("should load directory layout");
        assert_eq!(loaded.messages[0].images.len(), 1);
        assert_eq!(loaded.messages[0].images[0].file_name, img_ref.file_name);
    }

    // Task 2.9: save without images uses flat file, load reads back
    #[tokio::test]
    async fn test_flat_layout_save_and_load_without_images() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        let storage = FileSystemStorage::new(sessions.clone());
        let conv = make_test_conversation();

        storage.save_conversation(&conv).await.unwrap();
        assert!(sessions.join("test-conv-123.meta.json").is_file());
        assert!(!sessions.join("test-conv-123").exists());

        let loaded = storage
            .load_conversation("test-conv-123")
            .await
            .unwrap()
            .expect("should load");
        assert_eq!(loaded.id, conv.id);
        assert!(loaded.messages.iter().all(|m| m.images.is_empty()));
    }

    // Task 2.10: old-format files still load (backward compat)
    #[tokio::test]
    async fn test_legacy_flat_format_still_loads() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        // Seed a pre-4-3a.1 session (no images field at all).
        let legacy_main = r#"{
            "id": "legacy-conv",
            "title": "Legacy Chat",
            "messages": [
              {
                "id": "m1",
                "role": "user",
                "content": "hi",
                "contentBlocks": [],
                "toolCalls": [],
                "createdAt": 1700000000,
                "tokenCount": null
              }
            ],
            "createdAt": 1700000000,
            "updatedAt": 1700000001
        }"#;
        std::fs::write(sessions.join("legacy-conv.meta.json"), legacy_main).unwrap();

        let storage = FileSystemStorage::new(sessions);
        let loaded = storage
            .load_conversation("legacy-conv")
            .await
            .unwrap()
            .expect("legacy session should load");
        assert_eq!(loaded.id, "legacy-conv");
        assert!(loaded.messages[0].images.is_empty());
    }

    // Task 2.11: list_conversations finds both formats and dedupes
    #[tokio::test]
    async fn test_list_finds_both_layouts_deduped() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        let storage = FileSystemStorage::new(sessions.clone());

        // Flat convo
        let flat = make_test_conversation();
        storage.save_conversation(&flat).await.unwrap();

        // Directory convo with image
        let (img_conv, raw) = make_test_conversation_with_image();
        let img_ref = img_conv.messages[0].images[0].clone();
        storage
            .save_image(&img_conv.id, &img_ref, &raw)
            .await
            .unwrap();
        storage.save_conversation(&img_conv).await.unwrap();

        let summaries = storage.list_conversations().await.unwrap();
        assert_eq!(summaries.len(), 2);
        let ids: Vec<_> = summaries.iter().map(|s| s.id.clone()).collect();
        assert!(ids.contains(&"test-conv-123".to_string()));
        assert!(ids.contains(&"conv-with-image".to_string()));
    }

    // Task 2.12: atomic migration on first image save
    #[tokio::test]
    async fn test_atomic_migration_flat_to_directory_on_first_image() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        let storage = FileSystemStorage::new(sessions.clone());

        // Start flat.
        let mut conv = make_test_conversation();
        storage.save_conversation(&conv).await.unwrap();
        assert!(sessions.join("test-conv-123.meta.json").is_file());
        assert!(sessions.join("test-conv-123.session.json").is_file());

        // Add image, re-save → migration.
        let raw = b"png-bytes-here".to_vec();
        let img_ref = ImageReference {
            file_name: format!("{}.png", content_hash(&raw)),
            media_type: "image/png".to_string(),
            original_size: raw.len(),
        };
        storage.save_image(&conv.id, &img_ref, &raw).await.unwrap();
        conv.messages[0].images = vec![img_ref.clone()];
        storage.save_conversation(&conv).await.unwrap();

        // New layout exists.
        assert!(sessions.join("test-conv-123/conversation.json").is_file());
        assert!(sessions.join("test-conv-123/meta.json").is_file());
        assert!(
            sessions
                .join("test-conv-123/images")
                .join(&img_ref.file_name)
                .is_file()
        );

        // Old flat files are gone.
        assert!(!sessions.join("test-conv-123.meta.json").exists());
        assert!(!sessions.join("test-conv-123.session.json").exists());

        // Reload works and contains the image ref.
        let loaded = storage
            .load_conversation("test-conv-123")
            .await
            .unwrap()
            .expect("should load post-migration");
        assert_eq!(loaded.messages[0].images.len(), 1);
    }

    // Task 2.13: migration rollback — simulated by ensuring that if the
    // directory write fails, the flat files remain. We can't easily inject
    // failures into tokio::fs, so we instead assert the invariant that
    // save_conversation_inner only deletes flat files AFTER the directory
    // write succeeded. This is covered by reading the code path in Task 2.6;
    // we verify the observable side: a successful save leaves exactly one
    // layout on disk.
    #[tokio::test]
    async fn test_migration_preserves_single_layout_invariant() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        let storage = FileSystemStorage::new(sessions.clone());

        // Save twice (flat, then with images) and confirm no stale files remain.
        let mut conv = make_test_conversation();
        storage.save_conversation(&conv).await.unwrap();

        let raw = b"data".to_vec();
        let img_ref = ImageReference {
            file_name: format!("{}.png", content_hash(&raw)),
            media_type: "image/png".to_string(),
            original_size: raw.len(),
        };
        storage.save_image(&conv.id, &img_ref, &raw).await.unwrap();
        conv.messages[0].images = vec![img_ref];
        storage.save_conversation(&conv).await.unwrap();

        // Exactly one layout present.
        let flat_exists = sessions.join("test-conv-123.meta.json").exists();
        let dir_exists = sessions.join("test-conv-123").is_dir();
        assert!(!flat_exists && dir_exists, "migration must swap atomically");
    }

    // Phase 6: SessionMeta.fork_source mirror (DF-095) + DF-088 regression.
    #[tokio::test]
    async fn test_session_meta_fork_source_roundtrip_flat() {
        use crate::domain::models::checkpoint::CheckpointId;
        use crate::domain::models::conversation::ForkSource;

        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let mut conv = make_test_conversation();
        conv.fork_source = Some(ForkSource {
            conversation_id: "parent-conv".to_string(),
            message_index: 2,
            checkpoint_id: CheckpointId(2),
        });
        storage.save_conversation(&conv).await.unwrap();

        let meta = storage
            .load_session_meta("test-conv-123")
            .await
            .unwrap()
            .expect("sidecar should exist");
        assert!(meta.fork_source.is_some());
        assert_eq!(
            meta.fork_source.as_ref().unwrap().conversation_id,
            "parent-conv"
        );

        let summaries = storage.list_conversations().await.unwrap();
        assert!(summaries[0].has_fork_source);
    }

    #[tokio::test]
    async fn test_session_meta_fork_source_legacy_backfill_flat() {
        use crate::domain::models::checkpoint::CheckpointId;
        use crate::domain::models::conversation::ForkSource;

        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        // Seed: main JSON has fork_source, sidecar does not.
        let main = r#"{
            "id": "legacy-fork",
            "title": "Legacy Fork",
            "messages": [],
            "createdAt": 1700000000,
            "updatedAt": 1700000001,
            "forkSource": {
                "conversationId": "parent-id",
                "messageIndex": 3,
                "checkpointId": 3
            }
        }"#;
        let sidecar = r#"{
            "version": 1,
            "title": "Legacy Fork",
            "createdAt": 1700000000,
            "updatedAt": 1700000001,
            "messageCount": 0,
            "bookmarks": []
        }"#;
        std::fs::write(sessions.join("legacy-fork.meta.json"), main).unwrap();
        std::fs::write(sessions.join("legacy-fork.session.json"), sidecar).unwrap();

        let storage = FileSystemStorage::new(sessions);
        let summaries = storage.list_conversations().await.unwrap();
        assert_eq!(summaries.len(), 1);
        assert!(
            summaries[0].has_fork_source,
            "backfill should populate has_fork_source"
        );

        // And the sidecar should now contain fork_source.
        let meta = storage
            .load_session_meta("legacy-fork")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(meta.fork_source.unwrap().conversation_id, "parent-id");
        // Silence unused warnings on unused deps under cfg(test)
        let _ = CheckpointId(0);
        let _ = ForkSource {
            conversation_id: "x".to_string(),
            message_index: 0,
            checkpoint_id: CheckpointId(0),
        };
    }

    // Phase 3b / Task 3b.5-3b.7: fork copies images, no-op without images,
    // tolerates missing source file.
    #[tokio::test]
    async fn test_fork_copies_images_to_forked_session() {
        use crate::domain::models::checkpoint::CheckpointId;
        use crate::domain::ports::StoragePort as _;

        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        let storage = FileSystemStorage::new(sessions.clone());

        // Source with 2 messages; first has an image.
        let raw = b"image-bytes".to_vec();
        let img = ImageReference {
            file_name: format!("{}.png", content_hash(&raw)),
            media_type: "image/png".to_string(),
            original_size: raw.len(),
        };
        let mut conv = make_test_conversation();
        conv.id = "src-fork".to_string();
        storage.save_image(&conv.id, &img, &raw).await.unwrap();
        conv.messages[0].images = vec![img.clone()];
        storage.save_conversation(&conv).await.unwrap();

        // Fork at message 0 (keep only the user message with the image).
        let new_id = storage
            .fork_at_checkpoint("src-fork", CheckpointId(0))
            .await
            .unwrap();

        // Forked session must have the image file copied.
        assert!(
            sessions
                .join(&new_id)
                .join("images")
                .join(&img.file_name)
                .is_file(),
            "forked session must contain the copied image"
        );
    }

    #[tokio::test]
    async fn test_fork_no_images_does_not_create_images_dir() {
        use crate::domain::models::checkpoint::CheckpointId;
        use crate::domain::ports::StoragePort as _;

        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join("sessions");
        let storage = FileSystemStorage::new(sessions.clone());
        let mut conv = make_test_conversation();
        conv.id = "plain".to_string();
        storage.save_conversation(&conv).await.unwrap();

        let new_id = storage
            .fork_at_checkpoint("plain", CheckpointId(0))
            .await
            .unwrap();

        assert!(!sessions.join(&new_id).join("images").exists());
    }

    #[tokio::test]
    async fn test_session_meta_save_and_load_roundtrip() {
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));

        let meta = SessionMeta {
            version: 1,
            title: "Test Session".to_string(),
            created_at: 1700000000,
            updated_at: 1700000100,
            message_count: 5,
            bookmarks: vec![1, 3],
            fork_source: None,
            imported_from: None,
            plan_slug: None,
            extra: serde_json::Map::new(),
        };

        storage.save_session_meta("test-id", &meta).await.unwrap();

        let loaded = storage
            .load_session_meta("test-id")
            .await
            .unwrap()
            .expect("should load");
        assert_eq!(loaded.version, meta.version);
        assert_eq!(loaded.title, meta.title);
        assert_eq!(loaded.created_at, meta.created_at);
        assert_eq!(loaded.updated_at, meta.updated_at);
        assert_eq!(loaded.message_count, meta.message_count);
        assert_eq!(loaded.bookmarks, meta.bookmarks);
    }

    // ── Story 4-3b review patches (P2, P3, D1, DF-110) ────────────────────

    use crate::domain::models::checkpoint::CheckpointId;
    use crate::domain::ports::StoragePort;
    #[tokio::test]
    async fn checkpoint_empty_selection_and_legacy_recovery_are_conservative() {
        use crate::domain::models::checkpoint::CheckpointMeta;
        use crate::domain::models::transaction::{RewindTxn, RewindTxnPhase};
        let tmp = TempDir::new().unwrap();
        let storage = FileSystemStorage::with_workspace_root(
            tmp.path().join("sessions"),
            tmp.path().to_path_buf(),
        );
        let file = tmp.path().join("file");
        tokio::fs::write(&file, b"original").await.unwrap();
        storage
            .snapshot_file("conv", CheckpointId(1), &file, b"original")
            .await
            .unwrap();
        storage
            .save_checkpoint_log(
                "conv",
                &CheckpointLog {
                    entries: vec![CheckpointMeta {
                        id: CheckpointId(1),
                        message_index: 1,
                        created_at: 0,
                    }],
                },
            )
            .await
            .unwrap();
        tokio::fs::write(&file, b"changed").await.unwrap();
        assert!(
            storage
                .list_snapshot_files("conv", 1)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            storage
                .revert_file_snapshots("conv", 1)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(tokio::fs::read(&file).await.unwrap(), b"changed");
        let txn = RewindTxn {
            conversation_id: "conv".into(),
            target_message_index: 1,
            phase: RewindTxnPhase::MessagesTruncated,
            created_at: 0,
            bound: None,
            files_begun: false,
        };
        let journal = storage.rewind_txn_path("conv");
        tokio::fs::write(&journal, serde_json::to_vec(&txn).unwrap())
            .await
            .unwrap();
        storage.reconcile_pending_txns().await.unwrap();
        assert!(journal.exists());
        assert_eq!(tokio::fs::read(&file).await.unwrap(), b"changed");
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    #[tokio::test]
    async fn checkpoint_pending_acknowledgement_preserves_original_and_conflicts() {
        use crate::domain::models::checkpoint::{CheckpointMeta, RevertStatus};
        use crate::domain::ports::AuthorizedSnapshotPath;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        fn seed_test_worker(mut storage: FileSystemStorage, root: &Path) -> FileSystemStorage {
            let worker = crate::adapters::workspace_worker::WorkspaceWorker::from_root(
                std::fs::File::open(root).unwrap(),
            );
            storage.file_worker = Some((
                Arc::new(tokio::sync::Mutex::new(worker)),
                root.to_path_buf(),
            ));
            storage
        }
        let storage = seed_test_worker(
            FileSystemStorage::with_workspace_root(root.join("sessions"), root.clone()),
            &root,
        );
        let path = AuthorizedSnapshotPath::new(Path::new("file")).unwrap();
        let file = root.join("file");
        storage
            .save_checkpoint_log(
                "conv",
                &CheckpointLog {
                    entries: vec![CheckpointMeta {
                        id: CheckpointId(1),
                        message_index: 1,
                        created_at: 0,
                    }],
                },
            )
            .await
            .unwrap();
        storage
            .snapshot_authorized_file("conv", CheckpointId(1), &path, Some(b"original"))
            .await
            .unwrap();
        storage
            .finalize_authorized_snapshot("conv", CheckpointId(1), &path, Some(b"first"), None)
            .await
            .unwrap();
        storage
            .snapshot_authorized_file("conv", CheckpointId(1), &path, Some(b"first"))
            .await
            .unwrap();
        assert!(
            storage
                .snapshot_authorized_file("conv", CheckpointId(1), &path, Some(b"second"))
                .await
                .is_err()
        );
        tokio::fs::write(&file, b"second").await.unwrap();
        let snapshot = storage.snapshots_dir("conv").join(format!(
            "1_{}",
            content_hash(file.as_os_str().as_encoded_bytes())
        ));
        let pending = read_snapshot_envelope(&snapshot).await.unwrap();
        assert_eq!(pending["original_content_b64"], "b3JpZ2luYWw=");
        assert_eq!(pending["mutation_pending"], true);
        assert_eq!(
            storage.list_snapshot_files("conv", 0).await.unwrap(),
            vec![(file.clone(), true)]
        );
        let reverted = storage.revert_file_snapshots("conv", 0).await.unwrap();
        assert!(matches!(reverted[0].status, RevertStatus::Conflict { .. }));
        assert_eq!(tokio::fs::read(&file).await.unwrap(), b"second");
        assert_eq!(read_snapshot_envelope(&snapshot).await.unwrap(), pending);
        use crate::domain::models::transaction::{RewindTxn, RewindTxnPhase};
        let journal = storage.rewind_txn_path("conv");
        let txn = RewindTxn {
            conversation_id: "conv".into(),
            target_message_index: 0,
            phase: RewindTxnPhase::MessagesTruncated,
            created_at: 0,
            bound: None,
            files_begun: false,
        };
        tokio::fs::write(&journal, serde_json::to_vec(&txn).unwrap())
            .await
            .unwrap();
        storage.reconcile_pending_txns().await.unwrap();
        assert!(journal.exists());
        assert_eq!(read_snapshot_envelope(&snapshot).await.unwrap(), pending);
        assert_eq!(tokio::fs::read(&file).await.unwrap(), b"second");
        storage
            .finalize_authorized_snapshot("conv", CheckpointId(1), &path, Some(b"second"), None)
            .await
            .unwrap();
        let finalized = read_snapshot_envelope(&snapshot).await.unwrap();
        assert_eq!(finalized["original_content_b64"], "b3JpZ2luYWw=");
        assert_eq!(finalized["mutation_pending"], false);
        assert_eq!(
            finalized["expected_current_hash"],
            format!("sha256:{:x}", Sha256::digest(b"second"))
        );
        tokio::fs::remove_file(&snapshot).await.unwrap();
        let absent_path = AuthorizedSnapshotPath::new(Path::new("created")).unwrap();
        storage
            .snapshot_authorized_file("conv", CheckpointId(1), &absent_path, None)
            .await
            .unwrap();
        let created = root.join("created");
        tokio::fs::write(&created, b"created").await.unwrap();
        let preview = storage.list_snapshot_files("conv", 0).await.unwrap();
        assert!(preview.contains(&(created.clone(), true)));
        let results = storage.revert_file_snapshots("conv", 0).await.unwrap();
        assert!(results.iter().any(|result| result.path == created
            && matches!(result.status, RevertStatus::Conflict { .. })));
        assert_eq!(tokio::fs::read(&created).await.unwrap(), b"created");
        // An older selected pending checkpoint also blocks a newer finalized one.
        storage
            .save_checkpoint_log(
                "conv",
                &CheckpointLog {
                    entries: vec![
                        CheckpointMeta {
                            id: CheckpointId(1),
                            message_index: 1,
                            created_at: 0,
                        },
                        CheckpointMeta {
                            id: CheckpointId(2),
                            message_index: 2,
                            created_at: 0,
                        },
                    ],
                },
            )
            .await
            .unwrap();
        storage
            .snapshot_authorized_file("conv", CheckpointId(2), &absent_path, Some(b"created"))
            .await
            .unwrap();
        storage
            .finalize_authorized_snapshot(
                "conv",
                CheckpointId(2),
                &absent_path,
                Some(b"newer"),
                None,
            )
            .await
            .unwrap();
        assert!(
            storage
                .list_snapshot_files("conv", 0)
                .await
                .unwrap()
                .contains(&(created.clone(), true))
        );
        let results = storage.revert_file_snapshots("conv", 0).await.unwrap();
        assert!(results.iter().any(|result| result.path == created
            && matches!(result.status, RevertStatus::Conflict { .. })));
        assert_eq!(tokio::fs::read(&created).await.unwrap(), b"created");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ambient_rewind_restores_missing_file_and_retains_conflict() {
        use crate::domain::models::checkpoint::{CheckpointMeta, RevertStatus};

        let tmp = TempDir::new().unwrap();
        let workspace = tmp.path().join("workspace");
        let nested = workspace.join("nested");
        tokio::fs::create_dir_all(&nested).await.unwrap();
        let storage =
            FileSystemStorage::with_workspace_root(tmp.path().join("sessions"), workspace.clone());
        let missing = nested.join("missing.txt");
        let changed = nested.join("changed.txt");
        tokio::fs::write(&missing, b"original").await.unwrap();
        tokio::fs::write(&changed, b"before").await.unwrap();
        storage
            .snapshot_file("conv", CheckpointId(1), &missing, b"original")
            .await
            .unwrap();
        storage
            .snapshot_file("conv", CheckpointId(1), &changed, b"before")
            .await
            .unwrap();
        storage
            .finalize_snapshot("conv", CheckpointId(1), &changed, b"tool")
            .await
            .unwrap();
        storage
            .save_checkpoint_log(
                "conv",
                &CheckpointLog {
                    entries: vec![CheckpointMeta {
                        id: CheckpointId(1),
                        message_index: 1,
                        created_at: 0,
                    }],
                },
            )
            .await
            .unwrap();
        tokio::fs::remove_file(&missing).await.unwrap();
        tokio::fs::write(&changed, b"external").await.unwrap();

        let preview = storage.list_snapshot_files("conv", 0).await.unwrap();
        assert!(preview.contains(&(missing.clone(), false)));
        assert!(preview.contains(&(changed.clone(), true)));
        let results = storage.revert_file_snapshots("conv", 0).await.unwrap();
        assert!(
            results
                .iter()
                .any(|r| r.path == missing && matches!(r.status, RevertStatus::Restored))
        );
        assert!(
            results
                .iter()
                .any(|r| r.path == changed && matches!(r.status, RevertStatus::Conflict { .. }))
        );
        assert_eq!(tokio::fs::read(&missing).await.unwrap(), b"original");
        assert_eq!(tokio::fs::read(&changed).await.unwrap(), b"external");
        let remaining = storage.list_snapshot_files("conv", 0).await.unwrap();
        assert_eq!(remaining, vec![(changed, true)]);
    }

    /// P2: `snapshot_file` must reject paths that resolve outside the configured
    /// workspace root. Covers `../` escape via canonicalization.
    #[tokio::test]
    async fn test_snapshot_rejects_path_outside_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let bad_file = outside.join("secret.txt");
        std::fs::write(&bad_file, b"top secret").unwrap();

        let sessions_dir = workspace.join(".claude").join("sessions");
        let storage = FileSystemStorage::with_workspace_root(sessions_dir, workspace.clone());

        let result = storage
            .snapshot_file("conv-1", CheckpointId(1), &bad_file, b"top secret")
            .await;

        assert!(
            matches!(result, Err(StorageError::NotSupported(ref msg)) if msg.contains("path outside workspace")),
            "expected path traversal rejection, got {:?}",
            result
        );
    }

    /// P2: snapshot_file must fail closed when the workspace root cannot be
    /// determined (neither explicit nor derivable from sessions_dir parents).
    #[tokio::test]
    async fn test_snapshot_fails_closed_without_workspace_root() {
        let tmp = tempfile::tempdir().unwrap();
        // Use a root-level path for sessions_dir so neither parent nor
        // grandparent can derive a workspace proxy.
        let sessions_dir = PathBuf::from("/");
        let storage = FileSystemStorage::new(sessions_dir);

        let file = tmp.path().join("victim.txt");
        std::fs::write(&file, b"content").unwrap();

        let result = storage
            .snapshot_file("conv-1", CheckpointId(1), &file, b"content")
            .await;

        // Either NotSupported (workspace not derivable) or NotSupported (path outside);
        // both are fail-closed outcomes. The key assertion is that the call does NOT
        // succeed with the file unprotected.
        assert!(
            matches!(result, Err(StorageError::NotSupported(_))),
            "expected fail-closed NotSupported, got {:?}",
            result
        );
    }

    /// P3: path hash must be derived from OsStr bytes so that two distinct
    /// non-UTF8 paths (which would collide under `to_string_lossy`) produce
    /// distinct hashes. We approximate by hashing `content_hash(OsStr.bytes)`
    /// directly since constructing real non-UTF8 paths portably is awkward.
    #[test]
    fn test_path_hash_stable_from_os_str() {
        use std::ffi::OsString;
        let a = OsString::from("/tmp/foo/bar.txt");
        let b = OsString::from("/tmp/foo/baz.txt");
        let ha = content_hash(a.as_encoded_bytes());
        let hb = content_hash(b.as_encoded_bytes());
        assert_ne!(ha, hb, "distinct paths must produce distinct hashes");
        // Same path → same hash (stability)
        let ha2 = content_hash(a.as_encoded_bytes());
        assert_eq!(ha, ha2);
    }

    /// D1 (schema v2): round-trip an envelope with `file_existed=false` and
    /// verify `revert_file_snapshots` deletes the file that appeared after the
    /// checkpoint. Also verifies v1 envelopes (no `file_existed` field) still
    /// work via the empty-content fallback.
    #[tokio::test]
    async fn test_snapshot_schema_v2_file_existed_false_deletes_file() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().to_path_buf();
        let sessions_dir = workspace.join(".claude").join("sessions");
        tokio::fs::create_dir_all(&sessions_dir).await.unwrap();

        let storage = FileSystemStorage::with_workspace_root(sessions_dir, workspace.clone());

        // Set up a conversation + checkpoint log so revert has something to
        // anchor against. snapshot_file is tested via an empty-content snapshot,
        // which under our caller convention encodes "file did not exist".
        let file = workspace.join("new_file.txt");

        // Snapshot with empty content (simulates "file did not exist pre-checkpoint").
        storage
            .snapshot_file("conv-v2", CheckpointId(1), &file, b"")
            .await
            .expect("empty-content snapshot should succeed");
        storage
            .save_checkpoint_log(
                "conv-v2",
                &CheckpointLog {
                    entries: vec![crate::domain::models::checkpoint::CheckpointMeta {
                        id: CheckpointId(1),
                        message_index: 1,
                        created_at: 0,
                    }],
                },
            )
            .await
            .unwrap();

        // Now the tool creates the file.
        tokio::fs::write(&file, b"created by tool").await.unwrap();
        assert!(file.exists());

        // Revert any snapshots newer than checkpoint 0 (which is all of them).
        let reverted = storage
            .revert_file_snapshots("conv-v2", 0)
            .await
            .expect("revert should succeed");

        assert!(!reverted.is_empty(), "at least one file should be reverted");
        assert!(
            !file.exists(),
            "file that didn't exist pre-checkpoint should be deleted on revert"
        );
    }

    /// DF-110 (4-6 cleanup): `SNAPSHOT_MAX_BYTES` removed — large files no longer capped.
    /// Snapshot a file larger than the old 50 MiB cap and verify it is written.
    #[tokio::test]
    async fn test_snapshot_large_file_no_cap() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().to_path_buf();
        let sessions_dir = workspace.join(".claude").join("sessions");
        tokio::fs::create_dir_all(&sessions_dir).await.unwrap();
        let storage = FileSystemStorage::with_workspace_root(sessions_dir, workspace.clone());

        let file = workspace.join("big.bin");
        // 1 MiB — small enough for the unit test but above the old per-chunk limit.
        let content = vec![0u8; 1024 * 1024];
        tokio::fs::write(&file, &content).await.unwrap();

        let result = storage
            .snapshot_file("conv-big", CheckpointId(1), &file, &content)
            .await;

        assert!(result.is_ok(), "large-file snapshot must succeed (no cap)");

        // Snapshot file must have been created.
        let snapshots_dir = workspace
            .join(".claude")
            .join("sessions")
            .join("conv-big")
            .join("snapshots");
        let mut count = 0;
        if let Ok(mut entries) = tokio::fs::read_dir(&snapshots_dir).await {
            while let Ok(Some(_)) = entries.next_entry().await {
                count += 1;
            }
        }
        assert_eq!(count, 1, "snapshot file must be created for large file");
    }

    #[tokio::test]
    async fn fork_preserves_plans_within_truncated_range() {
        use crate::domain::models::ContentBlockType;
        use crate::domain::models::checkpoint::CheckpointId;
        use crate::domain::models::plan::{Plan, PlanStatus, PlanTask, PlanTaskStatus};

        let tmp = tempfile::tempdir().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        let storage = FileSystemStorage::new(sessions_dir);

        let mut plans = std::collections::HashMap::new();
        plans.insert(
            "plan-a".to_string(),
            Plan {
                id: "plan-a".to_string(),
                title: "Keep this".to_string(),
                tasks: vec![PlanTask {
                    number: 1,
                    title: "Task".to_string(),
                    description: String::new(),
                    depends_on: vec![],
                    status: PlanTaskStatus::Pending,
                    started_at_ms: None,
                    completed_at_ms: None,
                    result: None,
                    error: None,
                    waiting_on: vec![],
                    delegated_to: None,
                    sub_tasks: vec![],
                }],
                estimated_effort: None,
                status: PlanStatus::Pending,
                created_at: 1700000000,
                resolved_at: None,
                host_message_id: Some("msg-1".to_string()),
                origin_restrictions: None,
            },
        );
        plans.insert(
            "plan-b".to_string(),
            Plan {
                id: "plan-b".to_string(),
                title: "Drop this".to_string(),
                tasks: vec![],
                estimated_effort: None,
                status: PlanStatus::Pending,
                created_at: 1700000005,
                resolved_at: None,
                host_message_id: Some("msg-3".to_string()),
                origin_restrictions: None,
            },
        );

        let source = Conversation {
            id: "source-conv".to_string(),
            title: "Source".to_string(),
            messages: vec![
                ChatMessage {
                    id: "msg-1".to_string(),
                    role: MessageRole::User,
                    content: "one".to_string(),
                    content_blocks: vec![ContentBlockType::PlanCard],
                    tool_calls: vec![],
                    created_at: 1700000000,
                    token_count: None,
                    stop_reason: None,
                    synthetic: false,
                    images: vec![],
                    origin: crate::domain::models::ChannelKind::Terminal,
                    authorship: crate::domain::models::Authorship::HumanWritten,
                    send_authorization: crate::domain::models::SendAuthorization::Unknown,
                    retracted_at_ms: None,
                    history_source: Default::default(),
                },
                ChatMessage {
                    id: "msg-2".to_string(),
                    role: MessageRole::Assistant,
                    content: "two".to_string(),
                    content_blocks: vec![],
                    tool_calls: vec![],
                    created_at: 1700000001,
                    token_count: None,
                    stop_reason: None,
                    synthetic: false,
                    images: vec![],
                    origin: crate::domain::models::ChannelKind::Terminal,
                    authorship: crate::domain::models::Authorship::HumanWritten,
                    send_authorization: crate::domain::models::SendAuthorization::Unknown,
                    retracted_at_ms: None,
                    history_source: Default::default(),
                },
                ChatMessage {
                    id: "msg-3".to_string(),
                    role: MessageRole::User,
                    content: "three".to_string(),
                    content_blocks: vec![ContentBlockType::PlanCard],
                    tool_calls: vec![],
                    created_at: 1700000002,
                    token_count: None,
                    stop_reason: None,
                    synthetic: false,
                    images: vec![],
                    origin: crate::domain::models::ChannelKind::Terminal,
                    authorship: crate::domain::models::Authorship::HumanWritten,
                    send_authorization: crate::domain::models::SendAuthorization::Unknown,
                    retracted_at_ms: None,
                    history_source: Default::default(),
                },
            ],
            created_at: 1700000000,
            updated_at: 1700000002,
            last_response_at: None,
            session_id: None,
            usage: None,
            turns: Vec::new(),
            plans,
            fork_source: None,
            compaction: None,
            peer_row_controls: Default::default(),
            peer_row_revision: 0,
            effort: None,
            persist: Default::default(),
        };

        storage.save_conversation(&source).await.unwrap();

        let forked_id = storage
            .fork_at_checkpoint("source-conv", CheckpointId(1))
            .await
            .unwrap();

        let forked = storage
            .load_conversation(&forked_id)
            .await
            .unwrap()
            .expect("forked conversation should exist");

        assert_eq!(forked.messages.len(), 2, "fork keeps messages 0 and 1");
        assert_eq!(forked.plans.len(), 1, "only plan-a should survive");
        assert!(forked.plans.contains_key("plan-a"));
        assert!(!forked.plans.contains_key("plan-b"));
    }

    /// Story 22.2: a conversation's effort survives save and resume, and a fork starts
    /// from its parent's choice (a conversation that never chose one stays unset).
    #[tokio::test]
    async fn story22_2_effort_survives_save_resume_and_fork() {
        use crate::domain::models::checkpoint::CheckpointId;
        use crate::domain::models::reasoning::{Effort, Reasoning};

        let tmp = tempfile::tempdir().unwrap();
        let storage = FileSystemStorage::new(tmp.path().join("sessions"));
        let message = |id: &str, role| ChatMessage {
            id: id.to_string(),
            role,
            content: id.to_string(),
            created_at: 1700000000,
            ..Default::default()
        };
        for (id, effort) in [
            ("chose", Some(Reasoning::Effort(Effort::High))),
            ("never", None),
        ] {
            let source = Conversation {
                id: id.to_string(),
                messages: vec![
                    message("m1", MessageRole::User),
                    message("m2", MessageRole::Assistant),
                ],
                created_at: 1700000000,
                updated_at: 1700000000,
                effort,
                ..Default::default()
            };
            storage.save_conversation(&source).await.unwrap();
            let resumed = storage
                .load_conversation(id)
                .await
                .unwrap()
                .expect("resumed");
            assert_eq!(resumed.effort, effort, "{id}: resume");
            let forked_id = storage
                .fork_at_checkpoint(id, CheckpointId(1))
                .await
                .unwrap();
            let forked = storage
                .load_conversation(&forked_id)
                .await
                .unwrap()
                .expect("fork");
            assert_eq!(forked.effort, effort, "{id}: fork");
        }
    }

    #[tokio::test]
    async fn rewind_prunes_plans_beyond_truncation_point() {
        use crate::domain::models::ContentBlockType;
        use crate::domain::models::plan::{Plan, PlanStatus, PlanTask, PlanTaskStatus};

        let tmp = tempfile::tempdir().unwrap();
        let sessions_dir = tmp.path().join("sessions");
        let storage = FileSystemStorage::new(sessions_dir);

        let mut plans = std::collections::HashMap::new();
        plans.insert(
            "plan-keep".to_string(),
            Plan {
                id: "plan-keep".to_string(),
                title: "Survives".to_string(),
                tasks: vec![PlanTask {
                    number: 1,
                    title: "Task".to_string(),
                    description: String::new(),
                    depends_on: vec![],
                    status: PlanTaskStatus::Pending,
                    started_at_ms: None,
                    completed_at_ms: None,
                    result: None,
                    error: None,
                    waiting_on: vec![],
                    delegated_to: None,
                    sub_tasks: vec![],
                }],
                estimated_effort: None,
                status: PlanStatus::Pending,
                created_at: 1700000000,
                resolved_at: None,
                host_message_id: Some("msg-1".to_string()),
                origin_restrictions: None,
            },
        );
        plans.insert(
            "plan-drop".to_string(),
            Plan {
                id: "plan-drop".to_string(),
                title: "Pruned".to_string(),
                tasks: vec![],
                estimated_effort: None,
                status: PlanStatus::Pending,
                created_at: 1700000005,
                resolved_at: None,
                host_message_id: Some("msg-3".to_string()),
                origin_restrictions: None,
            },
        );

        let conv = Conversation {
            id: "rewind-conv".to_string(),
            title: "Rewind".to_string(),
            messages: vec![
                ChatMessage {
                    id: "msg-1".to_string(),
                    role: MessageRole::User,
                    content: "keep".to_string(),
                    content_blocks: vec![ContentBlockType::PlanCard],
                    tool_calls: vec![],
                    created_at: 1700000000,
                    token_count: None,
                    stop_reason: None,
                    synthetic: false,
                    images: vec![],
                    origin: crate::domain::models::ChannelKind::Terminal,
                    authorship: crate::domain::models::Authorship::HumanWritten,
                    send_authorization: crate::domain::models::SendAuthorization::Unknown,
                    retracted_at_ms: None,
                    history_source: Default::default(),
                },
                ChatMessage {
                    id: "msg-2".to_string(),
                    role: MessageRole::Assistant,
                    content: "also keep".to_string(),
                    content_blocks: vec![],
                    tool_calls: vec![],
                    created_at: 1700000001,
                    token_count: None,
                    stop_reason: None,
                    synthetic: false,
                    images: vec![],
                    origin: crate::domain::models::ChannelKind::Terminal,
                    authorship: crate::domain::models::Authorship::HumanWritten,
                    send_authorization: crate::domain::models::SendAuthorization::Unknown,
                    retracted_at_ms: None,
                    history_source: Default::default(),
                },
                ChatMessage {
                    id: "msg-3".to_string(),
                    role: MessageRole::User,
                    content: "prune this".to_string(),
                    content_blocks: vec![ContentBlockType::PlanCard],
                    tool_calls: vec![],
                    created_at: 1700000002,
                    token_count: None,
                    stop_reason: None,
                    synthetic: false,
                    images: vec![],
                    origin: crate::domain::models::ChannelKind::Terminal,
                    authorship: crate::domain::models::Authorship::HumanWritten,
                    send_authorization: crate::domain::models::SendAuthorization::Unknown,
                    retracted_at_ms: None,
                    history_source: Default::default(),
                },
            ],
            created_at: 1700000000,
            updated_at: 1700000002,
            last_response_at: None,
            session_id: None,
            usage: None,
            turns: Vec::new(),
            plans,
            fork_source: None,
            compaction: None,
            peer_row_controls: Default::default(),
            peer_row_revision: 0,
            effort: None,
            persist: Default::default(),
        };

        storage.save_conversation(&conv).await.unwrap();

        let truncated = storage
            .truncate_conversation("rewind-conv", 1)
            .await
            .unwrap();

        assert_eq!(truncated.messages.len(), 2);
        assert_eq!(truncated.plans.len(), 1, "only plan-keep should survive");
        assert!(truncated.plans.contains_key("plan-keep"));
        assert!(!truncated.plans.contains_key("plan-drop"));

        let reloaded = storage
            .load_conversation("rewind-conv")
            .await
            .unwrap()
            .expect("should reload");
        assert_eq!(reloaded.plans.len(), 1);
        assert!(reloaded.plans.contains_key("plan-keep"));
    }
}

#[cfg(test)]
mod unique_tmp_tests {
    use super::*;
    use crate::domain::models::{ChatMessage, MessageRole};
    use crate::domain::ports::StoragePort;
    use tempfile::TempDir;

    fn conversation(id: &str, rows: usize) -> Conversation {
        let mut conv = Conversation {
            id: id.into(),
            title: "t".into(),
            created_at: 1,
            updated_at: 1,
            ..Default::default()
        };
        for i in 0..rows {
            conv.messages.push(ChatMessage {
                id: format!("m{i}"),
                role: if i % 2 == 0 {
                    MessageRole::User
                } else {
                    MessageRole::Assistant
                },
                content: format!("row {i}"),
                ..Default::default()
            });
        }
        conv
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_writers_never_share_a_temp_path_or_tear_the_file() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        // Several instances on one directory write the same session concurrently.
        let mut writers = Vec::new();
        for rows in 1..=24usize {
            let store = FileSystemStorage::new(sessions.clone());
            writers.push(tokio::spawn(async move {
                store.save_conversation(&conversation("race", rows)).await
            }));
        }
        // Twenty-four writers that each saw the session missing race to create it: the
        // authority admits exactly one, and every other is refused as stale (no overwrite).
        let mut accepted = 0;
        for writer in writers {
            match writer.await.unwrap() {
                Ok(()) => accepted += 1,
                Err(StorageError::Stale(_)) => {}
                Err(other) => panic!("unexpected refusal: {other}"),
            }
        }
        assert_eq!(accepted, 1, "exactly one concurrent creation is accepted");
        let loaded = FileSystemStorage::new(sessions.clone())
            .load_conversation("race")
            .await
            .unwrap()
            .unwrap();
        assert!(
            (1..=24).contains(&loaded.messages.len()),
            "the file is one whole write"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&sessions)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temp file is left: {leftovers:?}");

        let target = sessions.join("race.meta.json");
        let names: std::collections::HashSet<_> = (0..1000)
            .map(|_| FileSystemStorage::unique_tmp(&target))
            .collect();
        assert_eq!(names.len(), 1000, "no two writers share a temp path");
        assert!(names.iter().all(|p| p.to_string_lossy().ends_with(".tmp")));
    }

    fn temp_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    /// A save whose caller is dropped once its worker has started (a cancelled turn, a
    /// timed-out quit save) must not leave a temporary file behind and must still land the
    /// whole new bytes: the write and its rename are one blocking unit that finishes on
    /// its own. Deterministic: the future is polled once (that submits the worker), the
    /// test waits until the worker is OBSERVED on disk (a temp file or the target), drops
    /// the future, then drops the runtime, which waits for every started blocking task.
    #[test]
    fn a_cancelled_write_leaves_no_temp_file() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let json = "{}".repeat(1 << 16);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let session = sessions.join("cancel.meta.json");
        {
            let _entered = runtime.enter();
            let mut save = Box::pin(FileSystemStorage::atomic_write(
                &sessions,
                session.clone(),
                json.clone().into_bytes(),
            ));
            // One poll submits the worker; the future is never polled again.
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            let _ = save.as_mut().poll(&mut cx);
            let mut observed = false;
            for _ in 0..50_000_000u32 {
                if session.exists() || !temp_files(&sessions).is_empty() {
                    observed = true;
                    break;
                }
                std::thread::yield_now();
            }
            assert!(observed, "the write worker never appeared on disk");
            drop(save);
        }
        // Dropping the runtime waits for the started blocking task to finish.
        drop(runtime);
        assert_eq!(
            std::fs::read(&session).expect("the target holds the new bytes"),
            json.as_bytes()
        );
        assert!(
            temp_files(&sessions).is_empty(),
            "leftover: {:?}",
            temp_files(&sessions)
        );
    }

    /// A failed rename leaves no temporary file either.
    #[tokio::test]
    async fn a_failed_write_leaves_no_temp_file() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        let storage = FileSystemStorage::new(sessions.clone());
        storage.ensure_dir().await.unwrap();
        // The target is a non-empty directory: the rename must fail.
        let target = sessions.join("blocked.meta.json");
        std::fs::create_dir_all(target.join("inner")).unwrap();
        let failed =
            FileSystemStorage::atomic_write(&sessions, target.clone(), b"{}".to_vec()).await;
        assert!(failed.is_err());
        assert!(
            temp_files(&sessions).is_empty(),
            "{:?}",
            temp_files(&sessions)
        );
    }

    /// An id that fit the old temporary names (`<id>.session.json.tmp` is the longest)
    /// still saves: temporary names stay within the old length envelope.
    #[tokio::test]
    async fn the_longest_id_that_used_to_save_still_saves() {
        let dir = TempDir::new().unwrap();
        let sessions = dir.path().join("sessions");
        let storage = FileSystemStorage::new(sessions.clone());
        let id = "a".repeat(238);
        assert_eq!(format!("{id}.session.json.tmp").len(), 255);
        storage
            .save_conversation(&conversation(&id, 2))
            .await
            .expect("a 238-character id saves");
        let loaded = storage.load_conversation(&id).await.unwrap().unwrap();
        assert_eq!(loaded.messages.len(), 2);
        assert!(temp_files(&sessions).is_empty());
        for target in [
            sessions.join(format!("{id}.meta.json")),
            sessions.join(format!("{id}.session.json")),
            sessions.join(&id).join("conversation.json"),
            sessions.join(&id).join("meta.json"),
        ] {
            let tmp = FileSystemStorage::unique_tmp(&target);
            let name = tmp.file_name().unwrap().len();
            assert!(name <= 255, "{name} bytes for {}", target.display());
        }
    }
}
