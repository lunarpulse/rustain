use async_trait::async_trait;

use crate::domain::models::hooks::{HookOutcome, HookPhase, HookRequest};

/// A turn's check could not be proved stopped and joined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HookUnsettled {
    /// Owned runs that had not settled when the bound passed.
    pub outstanding: usize,
}

/// The confined runner of the operator's fixed quality checks (FR183; Story 23.2a).
///
/// One runner serves exactly one turn: its admission, its owned processes and its
/// `stop_and_join` are scoped to that turn, never to a connection, a tool name or
/// a process-global registry, and it never touches another turn's work.
///
/// A phase carries no program: the executable and literal argument vector are
/// registered by the operator in operator-owned configuration, validated as objects
/// and run under an enforcing isolation backend (no credentials, no network, no
/// other session). A check that cannot actually be confined is not run
/// ([`HookOutcome::Refused`]).
#[async_trait]
pub trait HookRunner: Send + Sync {
    /// Whether the operator registered a check for `phase`.
    fn is_registered(&self, phase: HookPhase) -> bool;

    /// Admit and run one check, returning only when it has settled: the leader and
    /// every descendant stopped, output drained, the verdict (if any) read. A
    /// dropped future cancels the run; the runner's owner still completes cleanup.
    async fn run(&self, request: HookRequest) -> HookOutcome;

    /// Close admission, cancel any run, and await the settlement of every owned
    /// run. `Err` says cleanup has *not* happened; it is never a quiet success.
    async fn stop_and_join(&self) -> Result<(), HookUnsettled>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trait_object_safe() {
        fn _assert(_: &dyn HookRunner) {}
    }
}
