use std::collections::HashMap;
use std::path::PathBuf;

pub mod authority_trust;
pub mod child_budget;
pub mod daily_funding;
pub mod live_children;
#[cfg(feature = "local-engage")]
pub mod local_engagement;
pub mod node_handle;
pub mod node_journal;
pub mod node_recovery;
pub mod node_tree;
pub mod owned_funding;
pub mod park_slot;
pub mod protected_ids;
pub mod registry;
#[cfg(feature = "session-visit")]
pub mod session_history;
pub mod spool;

pub use child_budget::{BudgetStop, ChildBudgetPolicy, ChildSpend, Reservation};
pub use daily_funding::{DailyFunding, DailyGrant, DailyStop};
pub use live_children::{
    DEFAULT_GLOBAL_LIVE_CHILDREN, DEFAULT_PARENT_LIVE_CHILDREN, FanOutRefusal, FanOutScope,
    LiveChildLimiter, LiveChildPermit,
};
#[cfg(feature = "local-engage")]
pub use local_engagement::{
    ENGAGE_SETTLE_HEADROOM, EngageRegistry, LocalEngageCommand, LocalEngageRefusal,
    LocalEngageReply, LocalEngageStatus, LocalEngageTarget,
};
pub use node_handle::{NodeHandle, NodeHandleError};
pub use node_journal::{
    JournalArtifactSink, JournalError, NodeJournal, NodeRoomJournal, RecoveryError,
    WorkspaceJournalReader,
};
pub use node_recovery::{
    DaemonSingletonLock, NodeRecovery, RecoveredPark, RecoveryReport, current_host_binding,
    current_host_id, fold_parked_records,
};
#[cfg(feature = "local-engage")]
pub use node_tree::OperatorDispatchGate;
pub use node_tree::{
    AgentHandle, CascadeKillError, LocalMessageBus, MAILBOX_CAP, MAX_CHILDREN, MAX_DEPTH,
    MailboxBudget, NodeTree, OwnerCommandError, RegistryEntry,
};
pub use spool::{SpoolMeta, SubagentSpool};
