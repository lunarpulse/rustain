use thiserror::Error;

#[non_exhaustive]
#[derive(Error, Debug)]
pub enum SubagentError {
    #[error("spawn limit exceeded: {kind:?} limit={limit} attempted={attempted}")]
    SpawnLimitExceeded {
        kind: SpawnLimitKind,
        limit: usize,
        attempted: usize,
    },

    #[error("sandbox policy widens parent: dimension={dimension}")]
    PolicyWidensParent {
        dimension: String,
        child_request: String,
        parent_ceiling: String,
    },

    #[error("parent context budget exceeded: used={used} ceiling={ceiling}")]
    ParentContextBudgetExceeded { used: u32, ceiling: u32 }, // reserved for Story 10.7; do not construct here

    #[error("runner panicked: {0}")]
    Panicked(String),

    /// Story 23.7 (AC7): the runner's live-child admission refused the launch
    /// before any resource, provider call or tool existed. Content-free: the
    /// cap that bound, its value and the refused attempt's identity only.
    #[error("fan-out cap reached: {scope} limit={limit} (refused attempt {attempt})")]
    FanOutRefused {
        scope: &'static str,
        limit: usize,
        attempt: String,
    },

    #[error("cancelled")]
    Cancelled,

    #[error("nested non-isolated launch refused from isolated parent")]
    NonIsolatedNestedLaunchRefused,

    #[error("internal: {0}")]
    Internal(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnLimitKind {
    Depth,
    Children,
}
