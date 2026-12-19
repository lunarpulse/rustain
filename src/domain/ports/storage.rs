#![allow(dead_code)]
use std::path::Path;

use async_trait::async_trait;

use crate::domain::errors::StorageError;
use crate::domain::models::checkpoint::{CheckpointId, CheckpointMeta, RevertedFile};
use crate::domain::models::tool_output::{
    OffloadHandle, OffloadPage, OffloadReadError, OffloadRequest,
};
use crate::domain::models::transaction::{RewindTxn, RewindTxnPhase};
use crate::domain::models::{Conversation, ConversationSummary, SessionMeta};

/// A validated logical path beneath the workspace authority.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AuthorizedSnapshotPath(std::path::PathBuf);

impl AuthorizedSnapshotPath {
    pub fn new(relative_workspace_path: &Path) -> Result<Self, StorageError> {
        use std::path::Component;
        if relative_workspace_path.as_os_str().is_empty()
            || !relative_workspace_path
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(StorageError::NotSupported(
                "invalid workspace-relative snapshot path".into(),
            ));
        }
        Ok(Self(relative_workspace_path.components().collect()))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// The checkpoint store's answer to [`StoragePort::finalized_file_revision`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRevisionProof {
    /// The file's newest surviving mutation is finalized and changed it.
    Finalized {
        checkpoint: CheckpointId,
        /// Lowercase hex SHA-256 of the post-image the mutation recorded.
        post_sha256: String,
        /// The identity token of the file object that mutation produced.
        object_token: String,
    },
    /// No proof; the reason is deliberately not distinguished.
    NoProof,
}

/// A rewind applied by a store: the installed conversation and the file reversions.
pub struct Rewound {
    pub conversation: Conversation,
    pub reverted: Vec<RevertedFile>,
}

/// Where a store-owned rewind stopped, for the caller's failure surface.
#[derive(Debug)]
pub enum RewindStep {
    /// Before any journal, workspace or transcript effect.
    Begin(StorageError),
    /// After the journal began: truncation or its settlement failed.
    Truncate(StorageError),
}

/// Persistence for conversations and settings.
///
/// Claudian equivalent: `src/core/persistence/conversationPersistence.ts`
#[async_trait]
pub trait StoragePort: Send + Sync {
    async fn save_conversation(&self, conv: &Conversation) -> Result<(), StorageError>;
    /// Explicitly create a conversation. A fencing store admits this over a deleted session
    /// of the same id (a new incarnation); a plain save of a conversation that was never
    /// accepted is refused there. Default: [`Self::save_conversation`].
    async fn create_conversation(&self, conv: &Conversation) -> Result<(), StorageError> {
        self.save_conversation(conv).await
    }
    async fn load_conversation(&self, id: &str) -> Result<Option<Conversation>, StorageError>;
    /// Inspect a conversation without creating or recovering storage state.
    /// Stores must explicitly support this guarantee; a normal load may write.
    async fn inspect_conversation(&self, _id: &str) -> Result<Option<Conversation>, StorageError> {
        Err(StorageError::NotSupported("inspect_conversation".into()))
    }
    async fn list_conversations(&self) -> Result<Vec<ConversationSummary>, StorageError>;
    /// List conversation summaries without performing any migration or repair writes.
    ///
    /// Default behavior reuses `list_conversations()`. Adapters with legacy
    /// backfill-on-read behavior should override this to provide a strictly
    /// read-only listing path for CLI flows that promise no writes.
    async fn list_conversations_read_only(&self) -> Result<Vec<ConversationSummary>, StorageError> {
        self.list_conversations().await
    }

    /// Delete a conversation and its metadata.
    /// Default implementation returns NotSupported error.
    async fn delete_conversation(&self, _id: &str) -> Result<(), StorageError> {
        Err(StorageError::NotSupported(
            "delete_conversation".to_string(),
        ))
    }

    /// Save session metadata sidecar file.
    /// Default implementation returns NotSupported error.
    async fn save_session_meta(&self, _id: &str, _meta: &SessionMeta) -> Result<(), StorageError> {
        Err(StorageError::NotSupported("save_session_meta".to_string()))
    }

    /// Load session metadata sidecar file.
    /// Default implementation returns NotSupported error.
    async fn load_session_meta(&self, _id: &str) -> Result<Option<SessionMeta>, StorageError> {
        Err(StorageError::NotSupported("load_session_meta".to_string()))
    }

    /// Fork conversation at a given checkpoint into a new conversation.
    /// Returns the new conversation's ID. Original is unchanged.
    /// Default implementation returns NotSupported error.
    async fn fork_at_checkpoint(
        &self,
        _source_conversation_id: &str,
        _checkpoint: CheckpointId,
    ) -> Result<String, StorageError> {
        Err(StorageError::NotSupported("fork".into()))
    }

    // ── Checkpoint Protocol (Amendment 1, Story 4-3b) ─────────────────────────────
    //
    // One checkpoint per tool-executing turn. `create_checkpoint` is called BEFORE
    // any tool in that turn runs, and `snapshot_file` is called once per file-writing
    // tool within that turn. `revert_to_checkpoint` truncates the conversation and
    // `revert_file_snapshots` restores files.
    //
    // All methods have default `NotSupported` implementations so that existing adapters
    // (NoOpStorageAdapter) compile unchanged. Only FileSystemStorage implements them.

    /// Create a checkpoint for the given conversation BEFORE tool dispatch.
    /// Returns a monotonically increasing `CheckpointId` persisted in `checkpoints.json`.
    ///
    /// Default: `Err(StorageError::NotSupported("checkpoints"))`.
    async fn create_checkpoint(
        &self,
        _conversation_id: &str,
    ) -> Result<CheckpointId, StorageError> {
        Err(StorageError::NotSupported("checkpoints".to_string()))
    }

    /// Return all checkpoints for a conversation, sorted by id ascending.
    ///
    /// Default: `Err(StorageError::NotSupported("list_checkpoints"))`.
    async fn list_checkpoints(
        &self,
        _conversation_id: &str,
    ) -> Result<Vec<CheckpointMeta>, StorageError> {
        Err(StorageError::NotSupported("list_checkpoints".to_string()))
    }

    /// Truncate the conversation to the messages at or before the given checkpoint.
    /// Also atomically updates `meta.json` and prunes the checkpoint log.
    ///
    /// Default: `Err(StorageError::NotSupported("revert"))`.
    async fn revert_to_checkpoint(
        &self,
        _conversation_id: &str,
        _checkpoint: CheckpointId,
    ) -> Result<Conversation, StorageError> {
        Err(StorageError::NotSupported("revert".to_string()))
    }

    /// Create a checkpoint bound to the accepted history `conv` was captured from (D-24).
    /// A store that fences writes refuses a stale capture before any effect. Default:
    /// the unbound id-only [`Self::create_checkpoint`].
    async fn create_checkpoint_for(
        &self,
        conv: &Conversation,
    ) -> Result<CheckpointId, StorageError> {
        self.create_checkpoint(&conv.id).await
    }

    /// Truncate the conversation to `conv.messages[0..=target_message_index]`,
    /// regardless of whether a checkpoint exists at that boundary.
    ///
    /// This is the message-level truncation primitive for rewind: unlike
    /// `revert_to_checkpoint`, it is keyed on the user's *selected message
    /// index* (from the chat pane navigation), not on a checkpoint id. This
    /// allows text-only conversations (no tool calls → no checkpoints) to be
    /// rewound, and prevents rewind from over-truncating to the nearest
    /// earlier checkpoint's message index.
    ///
    /// Also atomically updates `meta.json` (message_count, updated_at,
    /// preserving the DF-088 `extra` flatten map) and prunes the checkpoint
    /// log to entries with `message_index <= target_message_index`.
    ///
    /// File-snapshot reversal is a separate concern — callers must invoke
    /// `revert_file_snapshots` explicitly with the appropriate checkpoint
    /// floor.
    ///
    /// Default: `Err(StorageError::NotSupported("truncate_conversation"))`.
    async fn truncate_conversation(
        &self,
        _conversation_id: &str,
        _target_message_index: usize,
    ) -> Result<Conversation, StorageError> {
        Err(StorageError::NotSupported(
            "truncate_conversation".to_string(),
        ))
    }

    /// Truncate the history `conv` was captured from; refused when that history is no
    /// longer the accepted one. Default: the unbound [`Self::truncate_conversation`].
    async fn truncate_conversation_for(
        &self,
        conv: &Conversation,
        target_message_index: usize,
    ) -> Result<Conversation, StorageError> {
        self.truncate_conversation(&conv.id, target_message_index)
            .await
    }

    /// Fork the accepted history `source` was captured from at a durable message index.
    /// Returns the new conversation's ID. Default: the unbound [`Self::fork_at_checkpoint`].
    async fn fork_conversation(
        &self,
        source: &Conversation,
        message_index: usize,
    ) -> Result<String, StorageError> {
        self.fork_at_checkpoint(&source.id, CheckpointId(message_index as u64))
            .await
    }

    /// Rewind the accepted history `conv` was captured from to `target_message_index`:
    /// journal, file reversion, inclusive truncation, journal removal, as one operation that
    /// owns the session throughout. Default: the unbound journal sequence.
    async fn rewind_conversation(
        &self,
        conv: &Conversation,
        target_message_index: usize,
    ) -> Result<Rewound, RewindStep> {
        self.begin_rewind_txn(&conv.id, target_message_index)
            .await
            .map_err(RewindStep::Begin)?;
        let reverted = self
            .revert_file_snapshots(&conv.id, target_message_index)
            .await
            .unwrap_or_default();
        let conversation = self
            .truncate_conversation_for(conv, target_message_index)
            .await
            .map_err(RewindStep::Truncate)?;
        if let Err(error) = self.commit_rewind_txn(&conv.id).await {
            tracing::warn!("commit_rewind_txn failed (non-fatal): {}", error);
        }
        Ok(Rewound {
            conversation,
            reverted,
        })
    }

    /// Update the session metadata sidecar in place: the store reads the current sidecar and
    /// writes the result as one step, so concurrent writers' other fields survive.
    /// Default: load, apply, save.
    async fn update_session_meta(
        &self,
        id: &str,
        update: &(dyn Fn(SessionMeta) -> SessionMeta + Send + Sync),
    ) -> Result<(), StorageError> {
        let meta = self
            .load_session_meta(id)
            .await?
            .ok_or_else(|| StorageError::NotFound(format!("session metadata: {id}")))?;
        self.save_session_meta(id, &update(meta)).await
    }

    /// Snapshot the **original** content of `path` under the given checkpoint.
    /// The snapshot is written to `{session_dir}/snapshots/{cp_id}_{path_hash}`.
    /// Idempotent: if a snapshot already exists for this (checkpoint, path) pair,
    /// the first snapshot wins (preserves the pre-modification content).
    ///
    /// Default: `Err(StorageError::NotSupported("snapshot_file"))`.
    async fn snapshot_file(
        &self,
        _conversation_id: &str,
        _checkpoint: CheckpointId,
        _path: &Path,
        _content: &[u8],
    ) -> Result<(), StorageError> {
        Err(StorageError::NotSupported("snapshot_file".to_string()))
    }

    /// Durably stage a pending mutation immediately before invoking the authorized tool.
    /// `None` means absent. Preserve the first original for this checkpoint and path;
    /// reject an already-pending mutation. Cancellation before this boundary must not
    /// disturb an earlier finalized snapshot. After staging, an unknown outcome remains
    /// pending and is a rewind conflict, not a legacy hash fallback.
    async fn snapshot_authorized_file(
        &self,
        _conversation_id: &str,
        _checkpoint: CheckpointId,
        _path: &AuthorizedSnapshotPath,
        _original: Option<&[u8]>,
    ) -> Result<(), StorageError> {
        Err(StorageError::NotSupported(
            "snapshot_authorized_file".into(),
        ))
    }

    /// Clear the pending acknowledgement and record the authorized post-operation state;
    /// `None` means absent. Call only after the operation's outcome is definite.
    ///
    /// `object_token` is the identity of the file object the committing worker wrote, read
    /// from the worker's own descriptor, and is persisted in this same step as the post-image
    /// hash (Story 23.12). Without one the revision has no diagnostics proof.
    async fn finalize_authorized_snapshot(
        &self,
        _conversation_id: &str,
        _checkpoint: CheckpointId,
        _path: &AuthorizedSnapshotPath,
        _post: Option<&[u8]>,
        _object_token: Option<&str>,
    ) -> Result<(), StorageError> {
        Err(StorageError::NotSupported(
            "finalize_authorized_snapshot".into(),
        ))
    }

    /// What the checkpoint store proves about `path` in `conversation_id` (Story 23.12): the
    /// newest surviving checkpoint mutation of this file that is finalized, definite and
    /// changed it, and the SHA-256 of its post-image. Everything else — a pending, unresolved
    /// or in-flight-rewind mutation, a deletion, a no-op, a checkpoint no longer in the log, a
    /// store without authorized snapshots, no mutation at all — is [`FileRevisionProof::NoProof`].
    /// The store looks only at this conversation; it never reveals another one.
    async fn finalized_file_revision(
        &self,
        _conversation_id: &str,
        _path: &AuthorizedSnapshotPath,
    ) -> Result<FileRevisionProof, StorageError> {
        Ok(FileRevisionProof::NoProof)
    }

    /// Revert all file snapshots associated with messages *after* `target_message_index`.
    ///
    /// Loads the checkpoint log, collects every checkpoint whose `message_index` is
    /// strictly greater than `target_message_index`, and reverts all snapshots filed
    /// under those checkpoints.  This decouples file reversion from checkpoint-ID
    /// resolution — the caller supplies the user-facing message boundary directly.
    ///
    /// Returns a `Vec<RevertedFile>` describing the outcome for each file.
    /// Consumed snapshot files are deleted to prevent re-application.
    ///
    /// Default: `Err(StorageError::NotSupported("revert_file_snapshots"))`.
    async fn revert_file_snapshots(
        &self,
        _conversation_id: &str,
        _target_message_index: usize,
    ) -> Result<Vec<RevertedFile>, StorageError> {
        Err(StorageError::NotSupported(
            "revert_file_snapshots".to_string(),
        ))
    }

    /// Read-only preview: list files that would be reverted if `revert_file_snapshots`
    /// were called with `target_message_index`. Returns `(path, is_conflict)` pairs where
    /// `is_conflict` is true if the file's current content differs from the stored hash
    /// (same detection logic as `revert_file_snapshots`, but no files are modified).
    ///
    /// Default: `Ok(vec![])` — preview degrades gracefully when storage doesn't support it.
    async fn list_snapshot_files(
        &self,
        _conversation_id: &str,
        _target_message_index: usize,
    ) -> Result<Vec<(std::path::PathBuf, bool)>, StorageError> {
        Ok(vec![])
    }

    /// Finalize a snapshot after the Write/Edit tool completes (DF-111, AC5, schema v3).
    ///
    /// Records `expected_current_hash` (hash of post-write content) in the snapshot
    /// envelope. At revert time, this distinguishes "tool-modified" (→ Restore) from
    /// "externally-modified since tool write" (→ Conflict).
    ///
    /// Called by the toolset adapter after each successful Write/Edit operation.
    /// Default: `Ok(())` — no-op (degrades gracefully when storage doesn't support it).
    async fn finalize_snapshot(
        &self,
        _conversation_id: &str,
        _checkpoint: CheckpointId,
        _path: &Path,
        _post_write_content: &[u8],
    ) -> Result<(), StorageError> {
        Ok(()) // no-op is safe — degrades to v2 semantics
    }

    /// Read back the **original** (pre-write) content snapshotted for `path`
    /// under the given checkpoint (Story 19.1 A3 — display-only channel).
    ///
    /// Returns `Ok(Some(original))` when a snapshot exists — including the
    /// empty original of a new-file Write (the snapshot for a file that did
    /// not exist holds empty bytes). Returns `Ok(None)` when no snapshot
    /// backs the key.
    ///
    /// ⛔ Deliberately has NO default body. Story 19.1 code review: a
    /// defaulted `Ok(None)` let any implementor — present or future — opt out
    /// silently, degrading every Write diff to the fallback line with no
    /// compile error. `path` MUST be the same absolute path the writer passed
    /// to `snapshot_file`, or the key cannot be reproduced.
    async fn read_snapshot(
        &self,
        conversation_id: &str,
        checkpoint: CheckpointId,
        path: &Path,
    ) -> Result<Option<Vec<u8>>, StorageError>;

    // ── Rewind Transaction Journal (DF-109, AC3) ─────────────────────────────
    //
    // A transaction journal is written atomically before each phase of a rewind
    // so that a crash mid-operation can be detected and completed or aborted on
    // next startup.  All methods have default `NotSupported` or no-op
    // implementations so that `NoOpStorageAdapter` compiles unchanged.

    /// Write the initial `Pending` transaction journal for a rewind operation.
    ///
    /// Must be called BEFORE `truncate_conversation` or `revert_file_snapshots`.
    ///
    /// Default: `Err(StorageError::NotSupported("begin_rewind_txn"))`.
    async fn begin_rewind_txn(
        &self,
        _conversation_id: &str,
        _target_message_index: usize,
    ) -> Result<(), StorageError> {
        Err(StorageError::NotSupported("begin_rewind_txn".to_string()))
    }

    /// Advance the transaction journal to the given phase.
    ///
    /// Called after each phase completes (e.g., advance to `MessagesTruncated`
    /// after `truncate_conversation` returns `Ok`).
    ///
    /// Default: `Err(StorageError::NotSupported("write_rewind_phase"))`.
    async fn write_rewind_phase(
        &self,
        _conversation_id: &str,
        _phase: RewindTxnPhase,
    ) -> Result<(), StorageError> {
        Err(StorageError::NotSupported("write_rewind_phase".to_string()))
    }

    /// Mark the transaction committed and remove the journal file.
    ///
    /// Default: `Err(StorageError::NotSupported("commit_rewind_txn"))`.
    async fn commit_rewind_txn(&self, _conversation_id: &str) -> Result<(), StorageError> {
        Err(StorageError::NotSupported("commit_rewind_txn".to_string()))
    }

    /// Load the active transaction journal for a conversation, if any.
    ///
    /// Returns `None` if no journal exists (normal state).
    ///
    /// Default: `Ok(None)`.
    async fn load_rewind_txn(
        &self,
        _conversation_id: &str,
    ) -> Result<Option<RewindTxn>, StorageError> {
        Ok(None)
    }

    /// Scan all conversations for incomplete rewind journals and either complete
    /// or abort them.  Called once at storage adapter initialisation.
    ///
    /// - `Pending` journal → no operations started → delete journal (no-op).
    /// - `MessagesTruncated` journal → truncation completed but files not reverted
    ///   → run `revert_file_snapshots`, then delete journal.
    /// - `FilesReverted` journal → files reverted but messages not truncated
    ///   → run `truncate_conversation`, then delete journal.
    /// - `Committed` journal → already finished → delete stale journal.
    ///
    /// Logs results at `INFO` level.  Best-effort: individual failures are logged
    /// and skipped rather than aborting the entire reconciliation sweep.
    ///
    /// Default: `Ok(())` — no-op (degrades gracefully).
    async fn reconcile_pending_txns(&self) -> Result<(), StorageError> {
        Ok(())
    }

    /// Startup sweep of abandoned session-write scratch (D-24 B): remove only the exact
    /// temporary files a writer that died after creating them left in the sessions root or in a
    /// session directory, and only when the adapter can prove no live writer owns them.
    ///
    /// Called by each writable startup entry (standalone TUI, daemon foreground, ACP session
    /// open, writable `ask`, accepted `migrate`, confirmed `session delete`) before recovery or
    /// its first session write, never by a read-only or preview path. Best-effort: failures
    /// and retained candidates are logged, never returned.
    ///
    /// Default: no-op (a store without scratch files).
    async fn sweep_session_scratch(&self) {}

    // ── Tool-output offload (Epic 23 R5, ADR-23-3-01) ────────────────────────────
    //
    // Only a store that keeps oversized originals under trusted session protection
    // (D-44) enables these; every other store leaves results inline.

    /// The byte limit above which this store keeps a text result, or `None` when it does
    /// not offload. Default: `None`.
    fn tool_output_threshold(&self) -> Option<usize> {
        None
    }

    /// Durably keep `request.body` for `conversation_id` and return its issued reference.
    /// The reference exists only after the body and its receipt are both committed; any
    /// failure leaves no usable reference. `Ok(None)`: this session cannot hold one (not
    /// persisted, or the store does not offload), so the caller keeps the result inline.
    /// Default: `Ok(None)`.
    async fn offload_tool_output(
        &self,
        _conversation_id: &str,
        _request: OffloadRequest<'_>,
    ) -> Result<Option<OffloadHandle>, StorageError> {
        Ok(None)
    }

    /// A live turn of `conversation_id` starts on the accepted base it was authorized against:
    /// output it issues later is refused if the session was deleted or recreated since.
    /// Default: no-op.
    async fn begin_tool_output_turn(&self, _conversation_id: &str) {}

    /// The turn is over and its history decision made: delete the stored output of this session
    /// that accepted history does not carry. Only references this process issued for the session
    /// are deleted: another process's or turn's issuance is never touched.
    /// `Err` when the accepted history's issuances cannot be read (nothing is deleted and no
    /// empty history is inferred; the caller reports it and the next settlement recovers) or
    /// when the deletion itself failed. Default: no-op.
    async fn settle_tool_outputs(&self, _conversation_id: &str) -> Result<(), StorageError> {
        Ok(())
    }

    /// Whether this process issued tool output for `conversation_id` that its finalization
    /// has not yet settled. Default: `false`.
    fn tool_output_owed(&self, _conversation_id: &str) -> bool {
        false
    }

    /// Crash backstop before a turn's first provider call: delete this session's stored output
    /// that accepted history does not carry and no live turn of this process holds (what a
    /// process killed before its own settlement left). Default: no-op.
    async fn recover_tool_outputs(&self, _conversation_id: &str) -> Result<(), StorageError> {
        Ok(())
    }

    /// Retire a reference issued by a call that was cancelled while committing. Default: no-op.
    async fn withdraw_tool_output(&self, _conversation_id: &str, _reference: &str) {}

    /// The live turn of `conversation_id` ended (completed, failed or cancelled): references it
    /// issued that accepted history does not show stop authorizing reads. Default: no-op.
    fn retire_provisional_tool_outputs(&self, _conversation_id: &str) {}

    /// The initial persistence of an intended durable session was refused: output of this
    /// session must be withheld, not inlined, until a save succeeds. Default: no-op.
    fn note_persistence_refused(&self, _conversation_id: &str) {}

    /// One bounded page of an issued reference, authorized against the *calling* session's
    /// current view on every call. Default: nothing is readable.
    async fn read_offloaded_tool_output(
        &self,
        _conversation_id: &str,
        _reference: &str,
        _offset: u64,
        _max_bytes: usize,
    ) -> Result<OffloadPage, OffloadReadError> {
        Err(OffloadReadError::Denied)
    }

    /// The authenticated classification of the call that produced `reference`: `Some(true)`
    /// when it raised the context taint, `Some(false)` when verified ordinary, `None` when
    /// it cannot be established (callers treat that as tainted). Default: `None`.
    async fn tool_output_taint(&self, _conversation_id: &str, _reference: &str) -> Option<bool> {
        None
    }

    // ── Durable work record (Story 24.3, ADR-24-3-01) ────────────────────────────

    /// The sink this store keeps per-task work records in, or `None` when it keeps none (a
    /// store with no external session bucket, or one that does not persist). Default: `None`.
    fn work_records(&self) -> Option<std::sync::Arc<dyn super::WorkRecordPort>> {
        None
    }
}
