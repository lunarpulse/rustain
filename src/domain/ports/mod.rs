// Port traits — used by adapters (noop.rs, future real adapters) and services.
// Suppress unused warnings: traits are consumed by adapter impls, not by domain code.
#[allow(unused_imports)]
mod agent_message_bus;
#[allow(unused_imports)]
mod agent_transport;
#[allow(unused_imports)]
mod approval_persistence;
#[allow(unused_imports)]
mod artifact_sink;
#[allow(unused_imports)]
mod artifact_store;
mod auth_store;
#[allow(unused_imports)]
mod authority_provider;
mod authority_trust;
#[allow(unused_imports)]
mod capability_provider;
#[allow(unused_imports)]
mod catalog_observer;
mod channel;
#[allow(unused_imports)]
mod clipboard;
mod config_store;
#[allow(unused_imports)]
mod consent_projection;
#[allow(unused_imports)]
mod context;
#[allow(unused_imports)]
mod context_assembler;
pub mod conversation_delivery;
#[allow(unused_imports)]
mod event_emitter;
#[allow(unused_imports)]
mod execution_sandbox;
mod hook_runner;
#[allow(unused_imports)]
mod inbound_peer_runtime;
#[allow(unused_imports)]
mod isolation_provider;
mod launch_gate;
mod ledger_journal_sink;
pub mod local_trace;
#[allow(unused_imports)]
mod memory;
#[allow(unused_imports)]
mod node_orchestrator;
#[allow(unused_imports)]
mod oauth_refresh;
mod output_tail;
#[allow(unused_imports)]
mod patch_applier;
#[allow(unused_imports)]
mod patch_apply_executor;
#[allow(unused_imports)]
mod patch_apply_resolver;
#[allow(unused_imports)]
mod patch_review_recorder;
#[allow(unused_imports)]
mod peer_interaction_recorder;
#[allow(unused_imports)]
mod peer_transport;
#[allow(unused_imports)]
mod persona;
#[allow(unused_imports)]
mod profile_resolver;
#[allow(unused_imports)]
mod provider;
#[allow(unused_imports)]
mod provider_info;
#[allow(unused_imports)]
mod recall_provider;
#[allow(unused_imports)]
mod room_journal;
#[allow(unused_imports)]
mod room_role_projection;
#[allow(unused_imports)]
mod sandbox;
#[allow(unused_imports)]
mod scheduler;
#[allow(unused_imports)]
mod security;
#[cfg(feature = "self-update")]
pub mod self_update;
#[allow(unused_imports)]
mod session_holder;
mod session_port;
#[allow(unused_imports)]
mod skill_exposure;
#[allow(unused_imports)]
mod storage;
#[allow(unused_imports)]
mod subagent_runner;
mod supervised_nodes;
mod task_nodes;
mod team_proposal;
#[allow(unused_imports)]
mod tool_exposure;
#[allow(unused_imports)]
mod toolset;
#[allow(unused_imports)]
mod usage_ledger;
#[allow(unused_imports)]
pub mod wave_handle;
mod work_record;
#[allow(unused_imports)]
mod workspace_registry;
#[cfg(feature = "self-update")]
pub use self_update::{BinaryReplacerPort, SelfUpdatePort};

pub use agent_message_bus::{
    AgentMessageBus, DeliveryError, DeliveryPolicy, EffectiveDeliveryPolicy, PeerResponsePolicy,
    RelationshipDeliveryPolicy,
};
pub use agent_transport::{AgentTransport, AgentTransportError};
pub use approval_persistence::ApprovalPersistencePort;
pub use artifact_sink::{ArtifactSink, ArtifactSinkError};
pub use artifact_store::{ArtifactError, ArtifactStore};
pub use auth_store::{AuthStorePort, RefreshLease};
pub use authority_provider::{AuthorityError, AuthorityProvider};
pub use authority_trust::{AuthorityAnchor, AuthorityTrust, AuthorityTrustError};
pub use capability_provider::CapabilityProvider;
pub use catalog_observer::CatalogObserver;
pub use catalog_observer::{ObserverError, SubscriptionHandle, SubscriptionId};
pub use channel::{ChannelPort, ChannelReplyRouter};
pub use clipboard::ClipboardPort;
pub use config_store::ConfigStorePort;
pub use consent_projection::{
    ConsentProjectionQuery, ConsentSlot, ConsentState, peer_consent_state,
};
pub use context::ContextPort;
pub use context_assembler::ContextAssemblerPort;
pub use event_emitter::EventEmitter;
pub use execution_sandbox::{ExecutionSandbox, ExecutionSandboxError};
pub use hook_runner::{HookRunner, HookUnsettled};
pub use inbound_peer_runtime::{
    InboundApprovalDecision, InboundApprovalTicket, InboundPeerError, InboundPeerRuntime,
    InboundPeerTask, StagedPeerResult,
};
pub use isolation_provider::IsolationProvider;
pub use launch_gate::{
    CALL_CONTEXT, CallContext, LAUNCH_FACTS, LAUNCH_LABEL, LAUNCH_TAINTED, LaunchClaim,
    LaunchFacts, LaunchGate, LaunchRefusal, LaunchStage,
};
pub use ledger_journal_sink::{LedgerJournalError, LedgerJournalSink};
pub use memory::MemoryPort;
pub use node_orchestrator::{DispatchGroup, ForkJoinRequest, Orchestrator};
pub use oauth_refresh::{OAuthRefreshPort, RefreshFailure, RefreshedTokens};
pub use output_tail::OutputTail;
pub use patch_applier::{PatchApplier, PatchApplyError};
pub use patch_apply_executor::{PatchApplyExecutor, PatchApplyPortError};
pub use patch_apply_resolver::{PatchApplyResolver, PatchResolvePortError};
pub use patch_review_recorder::{PatchReviewError, PatchReviewRecorder};
pub use peer_interaction_recorder::{
    PeerDeliveryOutcome, PeerDeliveryRecord, PeerInteractionRecorder, TransportRefusalRecord,
};
pub use peer_transport::{
    FrameResponder, InboundFrame, PeerAddress, PeerTransport, PeerTransportError,
};
pub use persona::PersonaPort;
pub use profile_resolver::ProfileResolver;
pub use provider::{ProbeOutcome, StreamingProvider};
pub use provider_info::ProviderInfoPort;
pub use recall_provider::RecallProviderPort;
pub use room_journal::{RoomJournal, RoomJournalError, RoomJournalReader};
pub use room_role_projection::{RoomRoleProjectionQuery, RoomRoleState};
pub use sandbox::{SandboxManager, WorkspaceAuthority};
pub use scheduler::SchedulerPort;
pub use security::SecurityPort;
pub use session_holder::{HeldSession, HolderState, SessionHolderPort};
pub use session_port::SessionPort;
pub use subagent_runner::{
    BackgroundHost, CAPTURE_DEADLINE, LAUNCH_ORIGIN, LAUNCH_PARENT, LaunchContext, OwnedCall,
    OwnerKey, ParentRoute, SubagentRunner, WorkOrigin, scope_launch, take_launch,
};
pub use supervised_nodes::{SupervisedNodes, SupervisedNodesError};
pub use task_nodes::{TaskNodeHandle, TaskNodes, TaskNodesError};
pub use team_proposal::TeamProposalSink;
pub use wave_handle::{DrillBody, RerunOutcome, WaveHandle, WaveSnapshot};
pub mod search;
pub use search::{IndexableItem, MetaSearchEngine, MetaSearchError};
pub use skill_exposure::SkillExposurePort;
pub use storage::{AuthorizedSnapshotPath, FileRevisionProof, RewindStep, Rewound, StoragePort};
pub use tool_exposure::ToolExposurePort;
pub use toolset::{CONTAINMENT_UNPROVED, CommandCeilings, ToolSetPort};
pub use usage_ledger::{LedgerReadMode, UsageLedgerPort};
pub use work_record::{
    ChildSettlement, ChildTurnEnd, ChildTurnFacts, ChildTurnRecord, DISPATCH_TASK,
    DispatchAdmission, DispatchAdmitter, DispatchTask, TaskSink, WORK_EVENTS, WorkEvents,
    WorkRecordError, WorkRecordPort, register_task_token, settle_child, unregister_task_token,
    work_events,
};
pub use workspace_registry::{
    WorkspaceEntry, WorkspaceRegistrarPort, WorkspaceRegistryError, WorkspaceRegistryReaderPort,
};
