use async_trait::async_trait;

/// The last bytes a background task has written, read by whoever settles that task.
///
/// The subagent spool implements it; the plan runtime only needs this one question
/// answered when a delegated plan task reaches a terminal state.
#[async_trait]
pub trait OutputTail: Send + Sync {
    /// The last `max_bytes` of the task's output as text (lossy UTF-8). Empty when
    /// `max_bytes` is zero or the task wrote nothing.
    async fn read_tail(&self, task_id: &str, max_bytes: usize) -> Result<String, std::io::Error>;
}
