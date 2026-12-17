//! Durable work-record sink (Story 24.3, ADR-24-3-01): where one task's encoded frames land.
//!
//! The frame schema, chain and bounds live in `domain::models::work_record`; this port only
//! moves exact line bytes into an append-only object of the session's trusted bucket and keeps
//! the per-task and per-session capacity honest.

use std::sync::Arc;

use async_trait::async_trait;
use thiserror::Error;

use crate::domain::models::work_record::H16;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WorkRecordError {
    /// The session holds no persisted state this record could live beside (a nonpersisting
    /// invocation): nothing is recorded, and that is not a failure.
    #[error("the session is not persisted, so its work is not recorded")]
    NotPersisted,
    /// A non-terminal frame was refused by a bound (frames per task, bytes per session).
    #[error("the work record is at its capacity")]
    Capped,
    /// The terminal reserve of a new task could not be taken from the session quota.
    #[error("the session's work-record quota has no room for another task")]
    NoReserve,
    #[error("work record write failed: {0}")]
    Io(String),
}

/// One open task file. Appends are single `write(2)` calls of whole lines; `sync` makes
/// everything written so far durable.
pub trait TaskSink: Send + Sync {
    /// Append one complete encoded line. A terminal line draws on the reserve taken at open and
    /// is never refused for a bound; any other line is refused with [`WorkRecordError::Capped`]
    /// when it would eat into a reserve.
    fn append(&self, line: &[u8], terminal: bool) -> Result<(), WorkRecordError>;

    /// Whether a non-terminal line of `len` bytes would be admitted now.
    fn admits(&self, len: usize) -> bool;

    /// Make every appended line durable. Blocks on the disk: call it from a blocking context.
    fn sync(&self) -> Result<(), WorkRecordError>;

    /// Cut the last appended line off again (an `end` that could not be made durable). `false`
    /// when the cut failed: the line may still be in the file.
    fn retract_last(&self) -> bool;

    /// Give back the unspent terminal reserve (idempotent). Called when the task is over.
    fn release(&self);
}

#[async_trait]
pub trait WorkRecordPort: Send + Sync {
    /// Create `<session>/work-record/<task>.jsonl` under the session authority, take the task's
    /// terminal reserve from the session quota, write `begin_line` and make it durable.
    ///
    /// `closing_line` is the `interrupted` `end` that follows `begin_line` in the chain. The
    /// returned sink owns the file: if it is dropped before any terminal line was appended (the
    /// turn awaiting this call was cancelled while the file was being made, or the recorder
    /// vanished), the sink appends `closing_line` and syncs it, so no record stays open for a
    /// task nobody is running.
    async fn open_task(
        &self,
        session_id: &str,
        task: &H16,
        begin_line: &[u8],
        closing_line: &[u8],
    ) -> Result<Arc<dyn TaskSink>, WorkRecordError>;
}

/// What the recorder of the current task is told by code that does not own it (the hook
/// runner's wrapper, the tool scheduler, the ask limits, the subagent runner). Carried in the
/// [`WORK_EVENTS`] task-local for code on the task's own future, and in `TaskCallContext` for a
/// spawned delegated child. Implementations never fail the caller and never block it on I/O.
pub trait WorkEvents: Send + Sync + std::fmt::Debug {
    /// One settled hook check. The text of its evidence is digested here and dropped.
    fn hook(
        &self,
        phase: crate::domain::models::hooks::HookPhase,
        outcome: &crate::domain::models::hooks::HookOutcome,
        call_id: Option<&str>,
    );

    /// One resolved tool approval. `channel` is the sender as digest and length only.
    fn decision(
        &self,
        tool: &str,
        risk: crate::domain::models::ToolRisk,
        outcome: &crate::domain::models::ApprovalOutcome,
        resolution: crate::domain::models::PermissionResolution,
        channel: Option<&crate::domain::models::work_record::ChannelRef>,
    );

    /// One settled delegated child attempt.
    fn child(&self, child: ChildSettlement);

    /// The ask limits stopped the task (`max_turns` or another limit).
    fn limit(&self, max_turns: bool);
}

/// A delegated child attempt as it settled: references and counts only.
#[derive(Clone, Debug)]
pub struct ChildSettlement {
    pub child_id: String,
    pub token: crate::domain::models::CapabilityTokenId,
    pub outcome: crate::domain::models::work_record::ChildOutcome,
    /// The model the child's last request was served by.
    pub model: String,
    /// The counts of the child's usage report, priced by the recorder with a ledger row's
    /// arithmetic.
    pub usage: crate::domain::models::TokenUsage,
}

/// Tasks that run under a capability token, by that token: a child delegated from it reports
/// its settlement to the task's record. Weak: a finished task unregisters by dropping.
static TASKS_BY_TOKEN: std::sync::LazyLock<
    parking_lot::Mutex<
        std::collections::HashMap<
            crate::domain::models::CapabilityTokenId,
            std::sync::Weak<dyn WorkEvents>,
        >,
    >,
> = std::sync::LazyLock::new(Default::default);

/// Link `task` to the token it runs under.
pub fn register_task_token(
    token: crate::domain::models::CapabilityTokenId,
    task: &std::sync::Arc<dyn WorkEvents>,
) {
    TASKS_BY_TOKEN
        .lock()
        .insert(token, std::sync::Arc::downgrade(task));
}

/// Forget the task linked to `token`.
pub fn unregister_task_token(token: &crate::domain::models::CapabilityTokenId) {
    TASKS_BY_TOKEN.lock().remove(token);
}

/// A child delegated from `parent` settled: link it into the task running under `parent`, if
/// there is one. Never blocks and never fails the caller.
pub fn settle_child(parent: &crate::domain::models::CapabilityTokenId, child: ChildSettlement) {
    let task = TASKS_BY_TOKEN
        .lock()
        .get(parent)
        .and_then(std::sync::Weak::upgrade);
    if let Some(task) = task {
        task.child(child);
    }
}

tokio::task_local! {
    /// The recorder of the task whose future is running, scoped by `run_turn_recorded`. A
    /// spawned task does not inherit it.
    pub static WORK_EVENTS: std::sync::Arc<dyn WorkEvents>;
}

/// The current task's recorder, when its future is the one running.
pub fn work_events() -> Option<std::sync::Arc<dyn WorkEvents>> {
    WORK_EVENTS.try_with(Clone::clone).ok()
}
