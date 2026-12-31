pub mod provenance;
pub use provenance::{Authorship, SendAuthorization};
pub mod a2a_peer_spec;
pub mod adapter_health;
pub mod agent;
pub mod agent_envelope;
pub mod agent_id;
pub mod agent_message;
pub mod agent_node;
pub mod agent_thread;
pub mod approval;
pub mod artifact;
pub mod assembled_context;
pub mod auth_policy;
pub mod autocomplete;
pub mod budget;
pub mod capability;
pub mod capability_id;
pub mod capability_kind;
pub mod capability_registry;
pub mod capability_token;
pub mod catalog_delta;
pub mod channel_kind;
pub mod channel_turn_request;
pub mod checkpoint;
mod completion;
mod config;
mod content;
pub mod context_bundle;
pub mod context_ref;
pub mod conversation;
pub mod conversation_delivery;
pub mod credential;
pub mod cron_config;
pub mod daemon_crash;
pub mod delegation_restrictions;
pub mod diff;
pub mod doc_key;
pub mod execution_sandbox;
pub mod failover;
pub mod filtered_catalog;
pub mod filtered_skill_catalog;
mod focus;
pub mod hooks;
pub mod invocation_fingerprint;
pub mod isolation;
pub mod launch_spec;
pub mod local_trace;
pub mod mcp_server_spec;
pub mod mcp_server_state;
pub mod memory_entry;
pub mod memory_fact;
mod message;
pub mod node_journal;
pub mod node_state;
mod notice;
pub mod orchestration;
pub mod orchestration_room;
pub mod owned_work;
pub mod p2p_peer_spec;
pub mod pair_view;
pub mod palette;
pub mod peer_frame;
pub mod peer_identity;
pub mod peer_reach;
pub mod peer_ticket;
mod permission;
pub mod persist_fence;
pub mod persona_config;
pub mod plan;
pub mod policy_principal;
pub mod pricing;
pub mod profile;
pub mod project_context;
pub mod provider;
pub mod provider_capabilities;
pub mod reasoning;
pub mod recipient_item;
pub mod redacted_url;
pub mod redaction;
pub mod relay;
pub mod retro_contribution;
pub mod room_role;
pub mod roster;
pub mod router;
pub mod sandbox;
pub mod search_hit;
pub mod secret;
pub mod semantic_message_type;
pub mod session;
pub mod session_boundary;
pub mod session_meta;
pub mod session_queue;
mod skill;
pub mod skill_catalog_delta;
pub mod skill_exposure;
pub mod skill_metadata;
mod skill_restriction;
pub mod status_statement;
pub mod story_manifest;
mod stream;
pub mod subagent_envelope;
pub mod subagent_error;
mod subagent_status;
pub mod subagent_view;
pub mod tab;
pub mod taint;
pub mod task_handle;
pub mod team_policy;
pub mod team_proposal;
pub mod team_send;
pub mod ticket_addressee;
pub mod tool_call;
pub mod tool_descriptor;
pub mod tool_exposure;
pub mod tool_output;
pub mod tool_policy;
mod tools;
pub mod trace_context;
pub mod transaction;
pub mod turn;
pub mod turn_group;
pub mod usage;
pub mod view_state;
#[allow(dead_code)]
pub mod visual;
pub mod waiting_hazard;
pub mod work_receipt;
pub mod work_record;
// Persisted private event shapes must decode even when the Visit candidate is off.
pub mod worker_report;

// Re-exports for all domain model types.
// Many are unused until later stories wire port implementations — suppress warnings.
#[allow(unused_imports)]
pub use a2a_peer_spec::{
    A2aPeerSource, A2aPeerSpec, A2aPeerSpecError, PinnedKey, PinnedKeyAlgorithm, TrustTier,
    alias_pseudonym,
};
pub use agent::{
    ActiveAgent, AgentDef, AgentToolRestriction, AgentValidationError, MAX_AGENT_FILE_SIZE,
    MAX_AGENT_SCAN_FILES, ToolRestrictionOrigin, allowlist_carve_outs, is_allowlist_carve_out,
    is_any_allowlist_carve_out, validate_agent_frontmatter,
};
#[allow(unused_imports)]
pub use agent_message::{
    AgentDelivery, AgentMessage, CorrelationId, DeliveryDisposition, DeliveryMode, DeliveryOutcome,
    Envelope, MessageHeader, MessageKind, RefuseReason, delivery_decision, may_consent_refuse,
    refusal_receipt, relationship_disposition,
};
#[allow(unused_imports)]
pub use agent_node::{
    AbandonmentAction, AgentMetrics, AgentNode, CheckpointTrust, NodeCheckpoint, NodeOrigin,
    abandonment_action,
};
pub use agent_thread::{AgentThreadOutcome, SentThreadOffer};
#[allow(unused_imports)]
pub use approval::{ApprovalOutcome, ApprovalScope, PermissionResolution};
#[allow(unused_imports)]
pub use artifact::{
    ArtifactId, ArtifactKind, ArtifactRef, ContentHash, ContentHashError, EvidenceArtifact,
    EvidenceArtifactDraft, ReviewStatus,
};
pub use auth_policy::AuthMethod;
#[allow(unused_imports)]
pub use capability_token::{
    Budget, CapabilityFlag, CapabilitySet, CapabilityToken, CapabilityTokenId, DelegateConstraint,
    DelegateRequest,
};
pub use channel_kind::ChannelKind;
pub use channel_turn_request::ChannelTurnRequest;
pub use checkpoint::{CheckpointId, CheckpointMeta, RevertStatus, RevertedFile};
#[allow(unused_imports)]
pub use completion::CompletionOptions;
pub use config::AppConfig;
pub use config::OperatorEffort;
#[allow(unused_imports)]
pub use config::RuntimeConfig;
pub use config::WorkRecordConfig;
#[allow(unused_imports)]
pub use config::{
    AuthHeaderScheme, AutoApprovePolicy, DaemonConfig, EffortDialect, MarkdownConfig, MouseConfig,
    NotificationTtlSecs, NotificationsConfig, OnboardingConfig, ProviderConfig, ReasoningDisplay,
    SandboxConfig, SearchConfig, SubTaskFailurePolicy, SubagentIsolation, SubagentsConfig,
    ToolProgressConfig,
};
pub use config::{RoomsConfig, RoomsSettingSource};
#[allow(unused_imports)]
pub use content::{
    ContentBlockType, MAX_TIMELINE_SEGMENTS, ResponseSpan, ResponseSpanBuilder, SpanSegment,
    timeline_fits,
};
pub use conversation::{
    ChatMessage, Conversation, ConversationSummary, ForkSource, HistorySource, ImageReference,
    PeerRowControl, PeerRowOperation, PeerRowStage, generate_conversation_id, generate_message_id,
};
#[allow(unused_imports)]
pub use credential::{
    AuthSnapshot, AuthSource, AuthStatus, CasOutcome, Credential, CredentialGeneration,
    CredentialId, CredentialIdentity, CredentialOrigin, CredentialRouting, CredentialStamp,
    OAuthCredential, ResolvedAuth, RowRemoval, SelectOutcome, StoredCredential,
};
pub use cron_config::{CronConfig, CronJob};
#[allow(unused_imports)]
pub use daemon_crash::{DaemonCrashRecord, LAST_N_CRASH_CAP};
pub use delegation_restrictions::{DelegationRestrictions, RailAxis, RailError};
#[cfg(test)]
pub use diff::display_diff;
pub use diff::{
    DIFF_MAX_LINES, DiffKind, DiffLine, DiffStat, NotCapturedReason, WriteDiffState, diff_stat,
};
#[allow(unused_imports)]
pub use execution_sandbox::{
    CapabilityGrant, ComponentRef, HostImport, PreopenGrant, ResourceCaps, SandboxInvocation,
    SandboxOutcome, TrapKind,
};
pub use focus::FocusState;
#[allow(unused_imports)]
pub use invocation_fingerprint::{FingerprintError, InvocationFingerprint};
#[allow(unused_imports)]
pub use isolation::{IsolationError, IsolationHandle, ProvisioningTier, UnifiedDiff};
#[allow(unused_imports)]
pub use message::{
    ImageAttachment, Message, MessageRole, ToolResultMessage, ToolUseMessage, UserMessage,
};
#[allow(unused_imports)]
pub use node_journal::{
    JournalEntry, JournalRecord, JournaledTerminalCheckpoint, LedgerConservationRecord,
    NODE_JOURNAL_SCHEMA_VERSION,
};
#[allow(unused_imports)]
pub use node_state::{NodeState, NodeStateError};
pub use notice::{
    FeedbackBlock, FeedbackLevel, LogVisitCandidate, NoticeLevel, RetryState, StatusState,
    next_delay,
};
#[allow(unused_imports)]
pub use orchestration::{
    CoverageLine, DrillBody, DrillId, FORK_JOIN_SPAWN_CAP, ForkJoinOutcome, ForkJoinSpec,
    OrchestrationError, SpokeCitation, SpokeResult, SpokeSpec, SynthesisView, WaitPolicy,
    WaitReason,
};
#[allow(unused_imports)]
pub use orchestration_room::{
    ApplyOutcome, ApplyState, ApprovalView, Direction, DispatchAct, HostBinding,
    MAX_SEND_ACTION_ID_LEN, NodeView, OperatorApplyFinding, OrchestrationRoom, OrchestrationRoomId,
    PeerAdmissionOutcome, PeerFrameAttemptOutcome, PeerRail, RejectReason, RemoteRejectionView,
    ReviewVerdict, RoomEvent, RoomIdError, SEND_ACTION_ID_PREFIX, SendActionId,
    SendActionRecipient, SendActionRef, SendSettlement, SettlementCause, SettlementCauseKind,
    TicketResolution, WaveId, WaveOutcome, WaveView,
};
#[allow(unused_imports)]
pub use p2p_peer_spec::{P2pConfigState, P2pPeerSpec};
pub use pair_view::{
    PairConversation, PairEnding, PairReceipt, PairStage, PairView, PasteKind, classify_paste,
};
#[allow(unused_imports)]
pub use palette::{PaletteAction, PaletteEntry, PaletteScope};
#[allow(unused_imports)]
pub use peer_frame::{
    FEED_ENTRY_HASH_BYTES, FeedPosition, FrameOutcome, FrameRefusal, FrameReply, FrameVerdict,
    MAX_FRAME_ANSWER_BYTES, MAX_GUIDED_SEQUENCE_JUMP, PathObservation,
};
pub use peer_identity::{Ed25519Sig, PeerId, PeerIdentity, PeerIdentityError};
#[allow(unused_imports)]
pub use peer_reach::{PEER_REACH_SCHEMA_VERSION, PeerReach, PeerReachState, PeerReachStore};
#[allow(unused_imports)]
pub use peer_ticket::{
    PEER_FINGERPRINT_COLUMNS, PEER_ID_MULTIHASH_PREFIX, PEER_TICKET_PREFIX, PeerTicket,
    PeerTicketError, peer_fingerprint, short_fingerprint,
};
#[allow(unused_imports)]
pub use permission::{
    FileContextProvenance, FileOperation, LIST_SESSIONS_TOOL_NAME, PathAccessType, PermissionMode,
    PlanApprovalOutcome, ROOM_TOOL_NAME, SEND_SESSION_MESSAGE_TOOL_NAME, ToolRisk, WORK_TOOL_NAME,
    risk_for_builtin,
};
#[allow(unused_imports)]
pub use plan::{
    DelegationInfo, EffortEstimate, Plan, PlanDecision, PlanStatus, PlanSubTask, PlanTask,
    PlanTaskStatus, TaskResult,
};
pub use policy_principal::{PinnedVia, PolicyPrincipal, PrincipalKind};
pub use reasoning::{Effort, Reasoning};
pub use recipient_item::{
    A2aIngressPrincipal, ItemAddress, ItemId, ItemIdCollision, ItemPrincipal, ItemScope,
    MAX_REPLY_BYTES, REPLY_TURN_ID_PREFIX, RecipientItemAllocator, RecipientItemState,
    RecipientItemView, ReplyKind, ReplyTurnId, ReplyTurnView, RetractOutcome, TurnAddress,
    claim_reply_turn_id, fresh_reply_turn_candidate,
};
pub use redacted_url::RedactedUrl;
#[allow(unused_imports)]
pub use relay::{MAX_CONFIGURED_RELAYS, RelayConfigState, RelayMode, RelaySet};
#[allow(unused_imports)]
pub use room_role::{RoomEditDecision, RoomEditKind, RoomRole};
pub use sandbox::{
    SandboxNotice, SandboxPolicy, SandboxProvenance, SandboxScope, SandboxSession, SandboxStatus,
    yolo_permitted,
};
pub use secret::SecretString;
#[allow(unused_imports)]
pub use session::{SessionId, SessionManager, SessionState};
pub use session_boundary::SessionBoundary;
#[allow(unused_imports)]
pub use session_meta::{
    ImportSource, SessionMeta, extract_title_from_first_message, now_unix, shorten_text,
};
pub use session_queue::{ConsolidationDueMarker, MemoryMdPurgeNotice, PURGE_NOTICE_PREVIEW_CAP};
#[allow(unused_imports)]
pub use skill::{
    ActiveSkill, MAX_SKILL_ACTIVATION_DEPTH, MAX_SKILL_FILE_SIZE, SkillActivationError,
    SkillActivationOutcome, SkillActivationSet, SkillDef, SkillSource, SkillTrustResponse,
    SkillValidationError, SkillValidationWarning, validate_skill_frontmatter,
};
pub use skill_catalog_delta::SkillCatalogDelta;
pub use skill_metadata::SkillMetadata;
pub use skill_restriction::SkillToolRestriction;
pub use story_manifest::{
    ReceivedSelection, ReceivedStories, ReceivedStory, RecordedStory, SelectedRecipient,
    SelectionRefusal, SelectionSummary, StoryEntry, StoryHolder, StoryKey, StoryManifest,
    StoryRefusal, StorySelection, StorySelector, StorySummary, VerdictOffer, carries_story_list,
    selection_line, story_summary,
};
#[allow(unused_imports)]
pub use stream::{ProviderReplayItem, StopReason, StreamChunk, StreamingPhase, StreamingState};
pub use subagent_error::{SpawnLimitKind, SubagentError};
pub use subagent_view::{AgentRowView, OwnershipKind, WireOwnershipKind};
pub use task_handle::{Op, TaskHandle};
pub use ticket_addressee::TicketAddressee;
pub use tool_policy::ToolPolicy;
pub use trace_context::TraceContext;
#[allow(unused_imports)]
pub use waiting_hazard::{WAITING_HAZARD_THRESHOLD_MS, WaitingHazard, waiting_hazard};
// TODO(S16.4): remove these upward re-exports once consumers migrate to domain::services::reducer
#[allow(unused_imports)]
pub use crate::domain::services::reducer::{
    LivenessSnapshot, ReducerState, reduce, update_streaming_mirror,
};
pub use adapter_health::{ChannelLinkState, HealthLevel, HealthSummary, McpHealthRow};
#[allow(unused_imports)]
pub use agent_envelope::{AgentEnvelope, AgentEnvelopeHeader, RapTaskState, RapTaskStateError};
pub use agent_id::{AgentId, AgentIdError};
#[allow(unused_imports)]
pub use assembled_context::{AssembledContext, AssemblyBudget};
#[allow(unused_imports)]
pub use budget::BudgetConfig;
pub use capability::{Capability, CapabilityError};
pub use capability_id::CapabilityId;
pub use capability_kind::CapabilityKind;
pub use capability_registry::{
    CapabilityRegistry, ProviderId, RegisterHandle, RegisteredCapability, RegistryError,
};
pub use catalog_delta::CatalogDelta;
#[allow(unused_imports)]
pub use context_bundle::{
    AssembleDiagnostics, ContextBudget, ContextBundle, ContextSource, ProvenancedEntry, Relevance,
    RetrievalMethod, estimate_tokens,
};
#[allow(unused_imports)]
pub use context_ref::{
    ContextRef, ContextRefError, ContextRefProvenance, ContextSummary, HeadVerdict,
    MAX_CONTEXT_SUMMARY_BYTES, TopicHead,
};
pub use doc_key::DocKey;
pub use failover::{FailoverConfig, ModelTarget};
pub use filtered_catalog::FilteredCatalog;
pub use filtered_skill_catalog::FilteredSkillCatalog;
pub use launch_spec::AgentLaunchSpec;
pub use mcp_server_spec::{
    FieldExpansion, McpServerSource, McpServerSpec, McpTransport, REFUSED_REFERENCE,
    expand_field_env_vars,
};
pub use mcp_server_state::McpConnectionState;
#[allow(unused_imports)]
pub use memory_entry::MemoryEntry;
#[allow(unused_imports)]
pub use memory_fact::MemoryFact;
#[allow(unused_imports)]
pub use pricing::PricingConfig;
#[allow(unused_imports)]
pub use profile::{
    ActiveProfileSnapshot, AdapterRef, PortDimension, ProfileDefinition, ProfileDescriptor,
    ProfileId, ProfileIdentityColor, ProfileSelection, ProfileSource, ResolvedProfile,
    TransitionState,
};
#[allow(unused_imports)]
pub use provider::{ModelCapability, ModelDescriptor, ProviderDescriptor};
pub use provider_capabilities::{NativeRetrievalKind, ProviderCapabilities, TransportKind};
#[allow(unused_imports)]
pub use redaction::{RedactionOp, RedactionRecord};
pub use retro_contribution::{
    NOT_SHARED_RETRO, RETRO_HONESTY_LINE, RETRO_REPLY_TEXT, RETRO_WINDOW_MS, RetroContribution,
    RetroField, RetroFieldSet, RetroPreview, RetroReport,
};
#[allow(unused_imports)]
pub use router::{EscalationReason, ModelTier, RouterConfig, StepKind};
pub use search_hit::SearchHit;
pub use semantic_message_type::{
    SemanticMessagePolicyCapabilities, SemanticMessageRecognition, SemanticMessageType,
    SemanticMessageTypeMetadata, semantic_message_type_metadata, semantic_message_type_tokens,
};
pub use status_statement::{
    HeldStory, NOT_SHARED, NothingBecause, ReceiptState, SharedStory, StatusDisclosure,
    StatusPreview, StatusStatement, StoryStatement, compose, held_stories, story_statements,
};
#[allow(unused_imports)]
pub use subagent_envelope::{SubagentEnvelope, SubagentEvent};
#[allow(unused_imports)]
pub use tab::{ConversationId, TabId, TabManager, TabState};
#[allow(unused_imports)]
pub use taint::{ProvenanceTag, TaintDecision};
#[allow(unused_imports)]
pub use team_policy::{
    DEFAULT_DIGEST_INTERVAL_MINUTES, EffectivePolicy, INDIVIDUAL_POLICY_FILE, IndividualDefaults,
    IndividualPolicy, InteractionPolicySnapshot, InvalidMessageTypeKey,
    InvalidMessageTypeKeyReason, MessageTypeOverride, NotificationUrgency, PolicySource, Resolved,
    ResponseMode, SenderBinding, SenderIdentity, SenderIdentityConflict, SenderOverride,
    SenderPolicy, SharingBreadth, TEAM_POLICY_FILE, TeamDefaults, TeamOverrides, TeamPolicy,
    TeamTransparency, TeamTypeOverride, TransparencyInvariant,
};
pub use team_proposal::{ProposalRaiseOutcome, TeamProposal, TeamProposalDecision};
pub use team_send::{RecipientOutcome, SendCause};
#[allow(unused_imports)]
pub use tool_call::{
    ApprovalSource, RequestId, ToolCall, ToolCallRequest, ToolCallResult, ToolCallTransition,
    status_chip,
};
pub use tool_descriptor::{ToolAnnotations, ToolDescriptor, ToolId};
pub use tools::{
    TaskCallContext, ToolCallInfo, ToolDefinition, ToolInvocation, ToolResult, ToolResultInfo,
};
#[allow(unused_imports)]
pub use turn::{
    InvocationStatus, PartId, ResponseMark, RoomPrincipal, ToolOutput, Turn, TurnId, TurnOrigin,
    TurnPart, TurnRoute, generate_turn_id, migrate_chat_message_to_turn, tool_call_id_for,
};
#[allow(unused_imports)]
pub use turn_group::{
    BoundaryRule, GroupId, GroupSignature, GroupingConfig, RoleCounts, TurnGroup, jaccard_distance,
    jaccard_similarity,
};
#[allow(unused_imports)]
pub use usage::{
    ChildAttribution, ModelInfo, TokenUsage, UsageInfo, UsageLedgerEntry, UsageProvenance,
};
#[allow(unused_imports)]
pub use view_state::{
    AnchorMode, AnchorRef, LayoutMetrics, ScrollDelta, SummaryTier, ViewEvent, ViewState,
};
#[allow(unused_imports)]
pub use visual::{BlockBorder, symbols};
