use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol as acp;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::domain::events::AppEvent;
use crate::domain::models::agent_node::AgentMetrics;
use crate::domain::models::session_meta::now_unix;
use crate::domain::models::{
    AgentId, AppConfig, CapabilityTokenId, ChatMessage, CompletionOptions, FileContextProvenance,
    FileOperation, ImageAttachment, MessageRole, NodeState, Op, SkillActivationSet, SkillSource,
    StopReason as DomainStopReason, StreamChunk, ToolCallInfo, ToolResultInfo, TurnOrigin,
};
use crate::domain::ports::{
    AuthStorePort, PersonaPort, SecurityPort, StoragePort, StreamingProvider, ToolSetPort,
    UsageLedgerPort,
};
use crate::domain::services::approval_runtime::ApprovalRuntime;
use crate::domain::services::message_builder;
use crate::domain::services::model_router::{ModelResolutionRequest, resolve_effective_model};
use crate::domain::services::tool_scheduler::ToolScheduler;
use crate::infrastructure::composition::{AcpCore, CliCore};
use crate::infrastructure::runtime::turn;
use crate::infrastructure::subagent::node_tree::{AgentHandle, MailboxBudget, NodeTree};

use super::translate::{
    approval_request_to_acp, mcp_servers_from_acp, message_to_replay_updates,
    permission_response_to_outcome, skill_trust_request_to_acp, skill_trust_response_allows,
    stop_reason_to_acp, stream_chunk_to_session_update,
};

/// The Agent Client Protocol revision `initialize` answers with; the `--version`
/// block reads the same constant.
pub const ACP_PROTOCOL_VERSION: acp::ProtocolVersion = acp::ProtocolVersion::V1;

pub type CoreFactory =
    Rc<dyn Fn(&Path, &[crate::domain::models::McpServerSpec]) -> acp::Result<CliCore>>;
pub type AcpCoreFactory =
    Rc<dyn Fn(&Path, &[crate::domain::models::McpServerSpec]) -> acp::Result<AcpCore>>;

/// Delay before emitting the post-`session/new` `available_commands_update`.
///
/// Zed's async session layer needs a beat after the `NewSessionResponse` to
/// finish registering the session before it will accept the advertisement into
/// its command list; emitting it immediately makes Zed drop the update and
/// report "Available commands: none". Mirrors codex's proven 200 ms
/// spawned-task deferral. Exposed so tests can pin the deferral against an
/// immediate fire-and-forget regression (Story 14-8b).
pub const SKILL_ADVERTISEMENT_DELAY: Duration = Duration::from_millis(200);

/// Fixed page size for `session/list` pagination (codex `SESSION_LIST_PAGE_SIZE`).
/// An opaque cursor encodes the last-seen `(updated_at, id)` so a client can
/// resume. Eventual consistency is accepted for R1 (a concurrent write
/// mid-pagination may repeat/skip a row — no MVCC; the client re-lists).
const SESSION_LIST_PAGE_SIZE: usize = 25;

pub(crate) struct SessionNotify {
    pub notification: acp::SessionNotification,
    pub ack: oneshot::Sender<acp::Result<()>>,
}

pub(crate) struct PermissionAsk {
    pub request: acp::RequestPermissionRequest,
    pub ack: oneshot::Sender<acp::Result<acp::RequestPermissionResponse>>,
}

pub(crate) struct SessionCore {
    provider: Arc<dyn StreamingProvider>,
    security: Arc<dyn SecurityPort>,
    pub(crate) tools: Arc<dyn ToolSetPort>,
    mcp_start_on_admission: bool,
    tool_scheduler: Arc<ToolScheduler>,
    pub(crate) approval: Arc<ApprovalRuntime>,
    storage: Arc<dyn StoragePort>,
    session_store_activation: Option<crate::infrastructure::composition::SessionStoreActivation>,
    ledger: Arc<dyn UsageLedgerPort>,
    registry: Arc<crate::adapters::provider::ProviderRegistry>,
    router: Arc<crate::adapters::provider::ProviderRouter>,
    skill_activator: Arc<crate::adapters::skill_activation::SkillActivator>,
    skill_exposure: Option<Arc<dyn crate::domain::ports::SkillExposurePort>>,
    persona: Arc<dyn crate::domain::ports::PersonaPort>,
    mcp_event_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<AppEvent>>>,
    hooks: Option<crate::infrastructure::hooks::HookHost>,
}

impl From<AcpCore> for SessionCore {
    fn from(core: AcpCore) -> Self {
        let AcpCore {
            provider,
            security,
            tools,
            mcp_start_on_admission,
            tool_scheduler,
            approval,
            storage,
            session_store_activation,
            event_rx,
            ledger,
            registry,
            router,
            skill_activator,
            skill_exposure,
            persona,
            hooks,
            ..
        } = core;
        Self {
            provider,
            security,
            tools,
            mcp_start_on_admission,
            tool_scheduler,
            approval,
            storage,
            session_store_activation,
            ledger,
            registry,
            router,
            mcp_event_rx: Arc::new(tokio::sync::Mutex::new(event_rx)),
            skill_activator,
            skill_exposure,
            persona,
            hooks,
        }
    }
}

pub(crate) struct SessionState {
    pub cwd: PathBuf,
    pub conversation_id: String,
    pub cancel: CancellationToken,
    owner: mpsc::Sender<Op>,
    pub core: SessionCore,
    pub selected: Option<(String, String)>,
    /// Story 22.5: the effort this session chose (`None` follows the configured
    /// default). In memory; a restored session starts from its stored conversation.
    pub effort: Option<crate::domain::models::reasoning::Reasoning>,
}

pub(crate) type SharedSessions = Rc<RefCell<HashMap<String, SessionState>>>;

#[derive(Default)]
pub(crate) struct AdmissionCleanup {
    pending: std::cell::Cell<usize>,
    changed: tokio::sync::Notify,
}

impl AdmissionCleanup {
    pub(crate) async fn wait(&self) {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.pending.get() == 0 {
                return;
            }
            notified.await;
        }
    }
}

struct AdmissionGuard {
    tree: NodeTree,
    id: AgentId,
    owner: mpsc::Sender<Op>,
    cleanup: Rc<AdmissionCleanup>,
    committed: bool,
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if !self.committed {
            let tree = self.tree.clone();
            let id = self.id.clone();
            let owner = self.owner.clone();
            let cleanup = self.cleanup.clone();
            cleanup.pending.set(cleanup.pending.get() + 1);
            tokio::task::spawn_local(async move {
                tree.deregister_self_session_if(&id, &owner).await;
                cleanup.pending.set(cleanup.pending.get() - 1);
                cleanup.changed.notify_waiters();
            });
        }
    }
}

pub(crate) struct RustainAcpAgent {
    app_config: AppConfig,
    core_factory: AcpCoreFactory,
    model_override: Option<String>,
    default_workspace: PathBuf,
    /// Canonical local policy root pinned at construction. `None` is a
    /// fail-closed startup state; request handling never re-resolves the policy
    /// path and therefore cannot be retargeted by symlink replacement.
    allowed_workspace: Option<PathBuf>,
    session_updates: mpsc::UnboundedSender<SessionNotify>,
    permission_requests: mpsc::UnboundedSender<PermissionAsk>,
    sessions: SharedSessions,
    restore_locks: RefCell<HashMap<String, std::rc::Weak<tokio::sync::Mutex<()>>>>,
    id_source: Rc<dyn Fn() -> String>,
    node_tree: NodeTree,
    child_cleanup: crate::adapters::stop_signal::ChildCleanupBarrier,
    admission_cleanup: Rc<AdmissionCleanup>,
    mcp_owners: Rc<super::run::McpOwners>,
    auth_store: Arc<dyn AuthStorePort>,
    /// Local provider-trace capability for directly admitted `session/prompt`
    /// turns only; `None` on every route that was not explicitly given one.
    trace_recorder: Option<crate::domain::ports::local_trace::TraceRecorder>,
}

fn canonical_remote_cwd(requested: &Path, allowed_root: &Path) -> Result<PathBuf, &'static str> {
    if allowed_root.as_os_str().is_empty() || !allowed_root.is_dir() {
        return Err("local ACP workspace is unavailable");
    }
    let gate = crate::adapters::security_adapter::SecurityAdapter::new(allowed_root.to_path_buf());
    gate.check_workspace_access_with_provenance(
        requested,
        FileOperation::Read,
        FileContextProvenance::RemoteProvided,
    )
    .map_err(|_| "remote ACP cwd must resolve within the local workspace")?;
    let cwd = std::fs::canonicalize(requested)
        .map_err(|_| "remote ACP cwd must exist and be canonicalizable")?;
    if !cwd.is_dir() {
        return Err("remote ACP cwd must be a directory within the local workspace");
    }
    Ok(cwd)
}

impl RustainAcpAgent {
    pub(crate) fn new(
        app_config: AppConfig,
        core_factory: AcpCoreFactory,
        model_override: Option<String>,
        default_workspace: PathBuf,
        session_updates: mpsc::UnboundedSender<SessionNotify>,
        permission_requests: mpsc::UnboundedSender<PermissionAsk>,
        sessions: SharedSessions,
        node_tree: NodeTree,
        auth_store: Arc<dyn AuthStorePort>,
        child_cleanup: crate::adapters::stop_signal::ChildCleanupBarrier,
        admission_cleanup: Rc<AdmissionCleanup>,
        mcp_owners: Rc<super::run::McpOwners>,
        id_source: Rc<dyn Fn() -> String>,
        trace_recorder: Option<crate::domain::ports::local_trace::TraceRecorder>,
    ) -> Self {
        let allowed_workspace = std::fs::canonicalize(&default_workspace)
            .ok()
            .filter(|path| path.is_dir());
        Self {
            app_config,
            core_factory,
            model_override,
            default_workspace,
            allowed_workspace,
            session_updates,
            permission_requests,
            sessions,
            restore_locks: RefCell::new(HashMap::new()),
            id_source,
            child_cleanup,
            admission_cleanup,
            mcp_owners,
            node_tree,
            auth_store,
            trace_recorder,
        }
    }

    fn session_lock(&self, key: &str) -> Rc<tokio::sync::Mutex<()>> {
        let mut locks = self.restore_locks.borrow_mut();
        locks.retain(|_, lock| lock.strong_count() != 0);
        if let Some(lock) = locks.get(key).and_then(std::rc::Weak::upgrade) {
            return lock;
        }
        let lock = Rc::new(tokio::sync::Mutex::new(()));
        locks.insert(key.to_owned(), Rc::downgrade(&lock));
        lock
    }

    fn start_session_mcp(&self, key: &str) {
        #[cfg(feature = "mcp")]
        if let Some(state) = self.sessions.borrow().get(key) {
            if state.core.mcp_start_on_admission {
                if let Some(composite) = state.core.tools.as_any().downcast_ref::<
                    crate::adapters::composite_toolset_adapter::CompositeToolsetAdapter,
                >() {
                    composite.start_mcp_connections();
                }
            }
        }
        #[cfg(not(feature = "mcp"))]
        let _ = key;
    }

    async fn admit_session(
        &self,
        id: AgentId,
        cancel: CancellationToken,
    ) -> acp::Result<AdmissionGuard> {
        // Each handle owns a fresh command channel. Tokio's same_channel
        // compares the underlying channel identity, including across clones.
        let handle = Self::dummy_handle(id.clone(), cancel);
        let owner = handle.command_tx.clone();
        self.node_tree
            .register_self_session(id.clone(), handle)
            .await
            .map_err(|_| acp::Error::internal_error())?;
        Ok(AdmissionGuard {
            tree: self.node_tree.clone(),
            id,
            owner,
            cleanup: self.admission_cleanup.clone(),
            committed: false,
        })
    }

    /// Canonicalize a peer-controlled ACP cwd against the executor's local
    /// workspace before any node registration or adapter composition.
    fn validate_remote_cwd(&self, requested: &Path) -> acp::Result<PathBuf> {
        canonical_remote_cwd(
            requested,
            self.allowed_workspace
                .as_deref()
                .unwrap_or_else(|| Path::new("")),
        )
        .map_err(|message| acp::Error::invalid_params().data(message))
    }

    async fn send_session_update(
        &self,
        session_id: acp::SessionId,
        update: acp::SessionUpdate,
    ) -> acp::Result<()> {
        let (ack, rx) = oneshot::channel();
        self.session_updates
            .send(SessionNotify {
                notification: acp::SessionNotification::new(session_id, update),
                ack,
            })
            .map_err(|_| acp::Error::internal_error())?;
        rx.await.map_err(|_| acp::Error::internal_error())?
    }

    async fn request_permission(
        &self,
        request: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        let (ack, rx) = oneshot::channel();
        self.permission_requests
            .send(PermissionAsk { request, ack })
            .map_err(|_| acp::Error::internal_error())?;
        rx.await.map_err(|_| acp::Error::internal_error())?
    }

    fn prompt_parts(blocks: &[acp::ContentBlock]) -> (String, Vec<ImageAttachment>) {
        let mut out = String::new();
        let mut images = Vec::new();
        for block in blocks {
            match block {
                acp::ContentBlock::Text(text) => {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&text.text);
                }
                acp::ContentBlock::Image(image) => {
                    // Only inline base64 image data is supported (rustain
                    // forwards bytes to the provider). A URI-only image (empty
                    // `data`) cannot be resolved here, so warn and skip rather
                    // than forward an empty attachment the provider would treat
                    // as a broken image.
                    if image.data.is_empty() {
                        match image.uri.as_deref() {
                            Some(uri) => tracing::warn!(
                                uri = %uri,
                                "ACP image block carried a URI but no inline data; \
                                 rustain supports inline base64 images only — dropping"
                            ),
                            None => {
                                tracing::warn!("ACP image block has no data and no URI; dropping")
                            }
                        }
                    } else {
                        images.push(ImageAttachment {
                            media_type: image.mime_type.clone(),
                            data: image.data.clone(),
                        });
                    }
                }
                acp::ContentBlock::ResourceLink(resource) => {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&resource.uri);
                }
                // Audio and embedded Resource blocks require capabilities
                // rustain does NOT advertise (`audio`, `embeddedContext`), so
                // they are dropped — but loudly, mirroring the Http/Sse MCP
                // drop, so a spec-violating client gets a signal instead of
                // silent data loss. (If such a block is the only block, the
                // prompt text stays empty and `run_prompt` short-circuits to
                // `EndTurn`.)
                acp::ContentBlock::Audio(_) => {
                    tracing::warn!(
                        "ACP prompt contained an Audio content block, which \
                         rustain does not support (no `audio` capability \
                         advertised); dropping"
                    );
                }
                acp::ContentBlock::Resource(_) => {
                    tracing::warn!(
                        "ACP prompt contained an embedded Resource content \
                         block, which rustain does not support (no \
                         `embeddedContext` capability advertised); dropping"
                    );
                }
                _ => {
                    tracing::warn!(
                        block = ?block,
                        "ACP prompt contained an unsupported content block type; dropping"
                    );
                }
            }
        }
        (out, images)
    }

    fn initial_model_selection(
        provider: &Arc<dyn StreamingProvider>,
        model_override: Option<&str>,
    ) -> Option<(String, String)> {
        let models = provider.list_models();
        if models.is_empty() {
            return None;
        }

        if let Some(override_model) = model_override {
            if let Some(model) = models.iter().find(|model| model.model_id == override_model) {
                return Some((model.provider_id.clone(), model.model_id.clone()));
            }
            return Some((provider.provider_id(), override_model.to_string()));
        }

        models
            .first()
            .map(|model| (model.provider_id.clone(), model.model_id.clone()))
    }

    /// The model option plus, when a model is selected, its `thought_level` option.
    fn session_config_options(
        &self,
        provider: &Arc<dyn StreamingProvider>,
        selected: Option<(&str, &str)>,
        effort: Option<crate::domain::models::reasoning::Reasoning>,
    ) -> Option<Vec<acp::SessionConfigOption>> {
        let mut options = Self::model_config_options(provider, selected)?;
        let model = selected.map(|(_, model)| model.to_owned()).or_else(|| {
            provider
                .list_models()
                .first()
                .map(|model| model.model_id.clone())
        });
        if let Some(model) = model {
            options.push(super::translate::thought_level_option(
                &self.app_config,
                provider,
                &model,
                effort,
            ));
        }
        Some(options)
    }

    fn model_config_options(
        provider: &Arc<dyn StreamingProvider>,
        selected: Option<(&str, &str)>,
    ) -> Option<Vec<acp::SessionConfigOption>> {
        let models = provider.list_models();
        if models.is_empty() {
            return None;
        }

        let mut options: Vec<acp::SessionConfigSelectOption> = models
            .iter()
            .map(|model| {
                acp::SessionConfigSelectOption::new(
                    format!("{}:{}", model.provider_id, model.model_id),
                    model.display_name.clone(),
                )
            })
            .collect();

        let current_value = selected
            .map(|(provider_id, model_id)| format!("{provider_id}:{model_id}"))
            .unwrap_or_else(|| {
                let model = models.first().expect("models is non-empty");
                format!("{}:{}", model.provider_id, model.model_id)
            });

        if !options
            .iter()
            .any(|option| option.value.0.as_ref() == current_value)
        {
            options.push(acp::SessionConfigSelectOption::new(
                current_value.clone(),
                current_value.clone(),
            ));
        }

        Some(vec![
            acp::SessionConfigOption::select("model", "Model", current_value, options)
                .category(acp::SessionConfigOptionCategory::Model),
        ])
    }

    fn builtin_commands() -> Vec<acp::AvailableCommand> {
        vec![acp::AvailableCommand::new(
            "init",
            "create a context file with instructions for rustain.",
        )]
    }

    fn builtin_init_prompt(args: &str) -> String {
        let mut prompt = String::from(
            "Analyze this repository and create or update a concise context file with instructions for future rustain sessions. Include repository purpose, architecture, key commands, test strategy, coding conventions, safety constraints, and any project-specific workflow rules.",
        );
        if !args.trim().is_empty() {
            prompt.push_str("\n\nAdditional user instructions: ");
            prompt.push_str(args.trim());
        }
        prompt
    }

    fn dispatch_builtin_prompt(prompt: &str) -> Option<String> {
        // Only the DIRECT `/init` form is a builtin. This deliberately does NOT
        // reuse `parse_skill_prompt`: that helper re-parses `/skill init` into
        // `("init", "")`, which would let this builtin swallow the explicit
        // skill-activation form — shadowing a user/workspace skill named `init`
        // and making it advertised-but-unreachable (a 14-8b-class false
        // surface). Parsing the bare form here leaves `/skill <name>` for the
        // skill-lookup branch in `run_prompt`, restoring `/skill init` as the
        // escape hatch for a colliding skill name.
        let trimmed = prompt.trim_start();
        let without_slash = trimmed.strip_prefix('/')?;
        let mut split = without_slash.splitn(2, char::is_whitespace);
        let name = split.next()?.trim();
        if name != "init" {
            return None;
        }
        let args = split.next().unwrap_or("").trim();
        Some(Self::builtin_init_prompt(args))
    }

    async fn available_skill_commands(
        skill_activator: &crate::adapters::skill_activation::SkillActivator,
    ) -> Vec<acp::AvailableCommand> {
        let mut commands = Vec::new();
        for name in skill_activator.discovered_skill_names().await {
            if let Some(def) = skill_activator.lookup_skill(&name).await {
                commands.push(acp::AvailableCommand::new(def.name, def.description).input(
                    acp::AvailableCommandInput::Unstructured(acp::UnstructuredCommandInput::new(
                        "Arguments for this skill",
                    )),
                ));
            }
        }
        commands
    }

    fn auth_methods() -> Vec<acp::AuthMethod> {
        crate::adapters::cli::auth::providers::all_providers()
            .iter()
            .filter(|provider| provider.requires_key)
            .map(|provider| {
                acp::AuthMethod::Agent(
                    acp::AuthMethodAgent::new(provider.id, provider.display_name).description(
                        format!(
                            "Set {} or run `rustain auth login {}`",
                            provider.api_key_env, provider.id
                        ),
                    ),
                )
            })
            .collect()
    }

    async fn has_credential_for(
        &self,
        provider: &crate::adapters::cli::auth::providers::ProviderMeta,
    ) -> acp::Result<bool> {
        let (snapshot, _) = crate::adapters::cli::auth::snapshot_or_warn(&self.auth_store).await;
        Ok(crate::adapters::cli::auth::source_for_configured(
            provider.id,
            provider.api_key_env,
            &self.app_config.provider,
            &snapshot,
            &crate::infrastructure::utils::env_var_trimmed,
        )
        .is_some())
    }

    fn parse_skill_prompt(prompt: &str) -> Option<(&str, &str)> {
        let trimmed = prompt.trim_start();
        let without_slash = trimmed.strip_prefix('/')?;
        let mut split = without_slash.splitn(2, char::is_whitespace);
        let name = split.next()?.trim();
        if name.is_empty() {
            return None;
        }
        let args = split.next().unwrap_or("").trim();
        if name == "skill" {
            let mut args_split = args.splitn(2, char::is_whitespace);
            let skill_name = args_split.next()?.trim();
            if skill_name.is_empty() {
                return None;
            }
            return Some((skill_name, args_split.next().unwrap_or("").trim()));
        }
        Some((name, args))
    }

    fn dummy_handle(agent_id: AgentId, cancel: CancellationToken) -> AgentHandle {
        let (command_tx, _command_rx) = mpsc::channel(1);
        let (status_tx, _status_rx) = watch::channel(crate::domain::models::NodeState::Created);
        let (_metrics_tx, metrics_rx) = watch::channel(AgentMetrics::default());
        AgentHandle {
            agent_id,
            token: CapabilityTokenId::nil(),
            command_tx,
            cancel_token: cancel,
            depth: 1,
            subagent_type: String::from("acp"),
            spawned_at: 0,
            status: status_tx,
            metrics: metrics_rx,
            isolated: false,
            mailbox_budget: MailboxBudget::new(),
        }
    }

    /// One provider response as one assistant row (F0), with its reasoning,
    /// replay items and response span (Stories 20.1d1b, 20.1d4a).
    fn assistant_message(
        content: String,
        tool_calls: Vec<ToolCallInfo>,
        stop_reason: DomainStopReason,
        provider_replay: Vec<crate::domain::models::ProviderReplayItem>,
        span: crate::domain::models::ResponseSpan,
        notices: Vec<crate::domain::models::ContentBlockType>,
    ) -> ChatMessage {
        use crate::domain::models::ContentBlockType;
        let mut content_blocks = Vec::with_capacity(provider_replay.len() + notices.len() + 2);
        if let Some(reasoning) = &span.reasoning {
            content_blocks.push(ContentBlockType::Thinking(reasoning.clone()));
        }
        content_blocks.extend(
            provider_replay
                .into_iter()
                .map(ContentBlockType::ProviderReplay),
        );
        content_blocks.push(ContentBlockType::ResponseSpan(span));
        content_blocks.extend(notices);
        ChatMessage {
            id: crate::domain::models::conversation::generate_message_id(),
            role: MessageRole::Assistant,
            content,
            content_blocks,
            tool_calls,
            created_at: now_unix(),
            token_count: None,
            stop_reason: Some(stop_reason),
            synthetic: false,
            images: vec![],
            origin: crate::domain::models::ChannelKind::Terminal,
            authorship: crate::domain::models::Authorship::HumanWritten,
            send_authorization: crate::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        }
    }

    fn tool_result_boundary_message() -> ChatMessage {
        ChatMessage {
            id: crate::domain::models::conversation::generate_message_id(),
            role: MessageRole::User,
            content: String::new(),
            content_blocks: vec![],
            tool_calls: vec![],
            created_at: now_unix(),
            token_count: None,
            stop_reason: None,
            synthetic: true,
            images: vec![],
            origin: crate::domain::models::ChannelKind::Terminal,
            authorship: crate::domain::models::Authorship::HumanWritten,
            send_authorization: crate::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        }
    }

    async fn run_prompt(
        &self,
        session_id: acp::SessionId,
        mut prompt: String,
        images: Vec<ImageAttachment>,
    ) -> acp::Result<acp::StopReason> {
        let session_key = session_id.0.to_string();
        if !self.sessions.borrow().contains_key(&session_key) {
            return Err(acp::Error::invalid_params());
        }

        if prompt.trim().is_empty() {
            return Ok(acp::StopReason::EndTurn);
        }

        let (
            cwd,
            conversation_id,
            turn_cancel,
            provider,
            security,
            tools,
            tool_scheduler,
            approval,
            storage,
            ledger,
            selected_model,
            mcp_event_rx,
            skill_activator,
            registry,
            router,
            skill_exposure,
            persona,
            hooks,
            session_effort,
        ) = {
            let sessions = self.sessions.borrow();
            let state = sessions
                .get(&session_key)
                .ok_or_else(acp::Error::invalid_params)?;
            (
                state.cwd.clone(),
                state.conversation_id.clone(),
                state.cancel.clone(),
                state.core.provider.clone(),
                state.core.security.clone(),
                state.core.tools.clone(),
                state.core.tool_scheduler.clone(),
                state.core.approval.clone(),
                state.core.storage.clone(),
                state.core.ledger.clone(),
                state.selected.clone().map(|(_, model_id)| model_id),
                state.core.mcp_event_rx.clone(),
                state.core.skill_activator.clone(),
                state.core.registry.clone(),
                state.core.router.clone(),
                state.core.skill_exposure.clone(),
                state.core.persona.clone(),
                state.core.hooks.clone(),
                state.effort,
            )
        };

        // The delegate this turn runs on, captured in the same step as the selected
        // model: a mid-turn `set_session_config_option` re-points the router, but
        // this turn's effort is resolved against, and its requests sent to, this one.
        let pinned = provider.delegate(None);
        if let Some(expanded) = Self::dispatch_builtin_prompt(&prompt) {
            prompt = expanded;
        } else if let Some((skill_name, skill_args)) = Self::parse_skill_prompt(&prompt) {
            if let Some(def) = skill_activator.lookup_skill(skill_name).await {
                let needs_trust = def.source != SkillSource::GlobalAgents
                    && !skill_activator
                        .is_trusted(&conversation_id, &def.file)
                        .await;
                let trusted = if needs_trust {
                    let request = skill_trust_request_to_acp(
                        session_id.clone(),
                        &def.name,
                        &format!("{:?}", def.source),
                        &def.file,
                    );
                    match tokio::time::timeout(
                        Duration::from_secs(30),
                        self.request_permission(request),
                    )
                    .await
                    {
                        Ok(Ok(response)) => {
                            if skill_trust_response_allows(response) {
                                skill_activator
                                    .mark_trusted(&conversation_id, def.file.clone())
                                    .await;
                                true
                            } else {
                                false
                            }
                        }
                        _ => false,
                    }
                } else {
                    true
                };
                if trusted {
                    if let Ok(active) = skill_activator
                        .activate(&def, skill_args.to_string(), &conversation_id, 0)
                        .await
                    {
                        security.add_active_skill_dir(active.directory.clone());
                        prompt = format!("ARGUMENTS: {}", skill_args.trim());
                    }
                }
            }
        }

        let (event_tx, mut event_rx) = mpsc::unbounded_channel::<AppEvent>();
        let mut mcp_event_rx = mcp_event_rx.lock().await;
        let mut mcp_events_open = true;
        let now = now_unix();
        let mut conversation = match storage.load_conversation(&conversation_id).await {
            Ok(Some(conv)) => conv,
            _ => {
                // First turn (or storage error) — start a fresh conversation.
                crate::domain::models::Conversation {
                    id: conversation_id.clone(),
                    title: String::new(),
                    messages: vec![],
                    turns: vec![],
                    created_at: now,
                    updated_at: now,
                    last_response_at: None,
                    session_id: Some(session_key.clone()),
                    usage: None,
                    plans: Default::default(),
                    fork_source: None,
                    compaction: None,
                    peer_row_controls: Default::default(),
                    peer_row_revision: 0,
                    effort: None,
                    persist: Default::default(),
                }
            }
        };
        conversation.messages.push(ChatMessage {
            id: crate::domain::models::conversation::generate_message_id(),
            role: MessageRole::User,
            content: prompt,
            content_blocks: vec![],
            tool_calls: vec![],
            created_at: now_unix(),
            token_count: None,
            stop_reason: None,
            synthetic: false,
            images: vec![],
            origin: crate::domain::models::ChannelKind::Terminal,
            authorship: crate::domain::models::Authorship::HumanWritten,
            send_authorization: crate::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        });

        let mut messages = message_builder::build_api_messages(&conversation);
        if !images.is_empty() {
            if let Some(last_user) = messages
                .iter_mut()
                .rev()
                .find(|message| message.role == MessageRole::User)
            {
                last_user.images = images;
            }
        }
        let persona_prompt = persona.system_prompt(&cwd);
        let empty_set = SkillActivationSet::new();
        let activation_set = skill_activator.snapshot_for_turn(&conversation_id).await;
        let resolved = resolve_effective_model(
            &ModelResolutionRequest {
                explicit_override: selected_model.or_else(|| self.model_override.clone()),
                tier_hint: None,
                step_kind: None,
                retry_count: 0,
                input_tokens: 0,
                fallback_model: self.app_config.model.clone(),
            },
            &self.app_config.router,
        );
        // FR41 — Tier-1 skill catalog, composed from the final offered tools and
        // the resolved model's window on the active delegate (D4).
        let tools_offered = tools.available_tools();
        let skill_catalog = crate::infrastructure::runtime::skill_catalog::render_turn_skill_catalog(
            skill_exposure.as_deref().map(|exposure| {
                crate::infrastructure::runtime::skill_catalog::SkillCatalogSource {
                    exposure,
                    activator: &skill_activator,
                    conversation_id: &conversation_id,
                    context_window:
                        crate::infrastructure::runtime::skill_catalog::active_delegate_context_window(
                            &registry,
                            &router,
                            &resolved.model,
                        ),
                }
            }),
            activation_set.as_ref().unwrap_or(&empty_set),
            &tools_offered,
        )
        .await;
        let system_prompt =
            crate::domain::services::skill_context::assemble_system_prompt_with_agent(
                &persona_prompt,
                None,
                skill_catalog.block.as_deref(),
                activation_set.as_ref().unwrap_or(&empty_set),
                &cwd,
            );
        // Story 22.5: the session's own choice (the `thought_level` option) over the default.
        let requested_effort = session_effort.unwrap_or(self.app_config.effort);
        let effort = crate::domain::services::turn_reasoning::resolve_requested(
            requested_effort,
            &self.app_config,
            pinned.as_ref().unwrap_or(&provider).as_ref(),
            &resolved.model,
        );
        let options = CompletionOptions {
            reasoning: effort.effective,
            session_id: Some(conversation.id.clone()),
            model: resolved.model.clone(),
            max_tokens: 8192,
            system_prompt,
            temperature: None,
            tools: tools_offered,
        };
        // Story 23.6: the operator-owned route keyed by this turn's provider and
        // model, resolved before any request.
        let route = crate::infrastructure::runtime::failover::TurnRoute::resolve(
            &self.app_config.failover,
            provider.as_ref(),
            &options.model,
            !options.tools.is_empty(),
        );
        // No daily-limit enforcement on this surface: never admit a replacement.
        let route = if self.app_config.budget.daily_limit_usd.is_some() {
            route.pinned()
        } else {
            route
        };
        // A route pins its own targets; without one the turn is sent to the
        // delegate its effort was resolved against, not to whatever is active later.
        let provider = match (&route, pinned) {
            (crate::infrastructure::runtime::failover::TurnRoute::Single, Some(pinned)) => pinned,
            _ => provider,
        };

        // Already-canceled turns never reach the provider, so they must not
        // carry the recorder either.
        let recording = if turn_cancel.is_cancelled() {
            None
        } else {
            self.trace_recorder.clone()
        };
        if let Some(notice) = effort.notice() {
            let notice_event = AppEvent::ProviderChunk {
                conversation_id: conversation.id.clone(),
                chunk: StreamChunk::Notice { notice },
            };
            let _ = event_tx.send(notice_event); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 22-1a AC9 — the turn's effort notice rides the turn's own event channel, ahead of the producer's first chunk
        }
        let mut approval_rx = approval.subscribe();
        // Story 23.2b (2br): the operator's registered hooks (default-off), resolved afresh for this
        // prompt and confined by the session's own sandbox. The client's cancellation of the prompt
        // is this turn's own token, so it stops a running check before the prompt is answered.
        let hook_scope = hooks
            .as_ref()
            .and_then(crate::infrastructure::hooks::HookHost::scope_for_turn);
        let hook_gated = matches!(hook_scope, Some(turn::HookScope::Active(_)));
        // Story 24.3: the task's durable work record, on this surface.
        let work_scope = hooks.as_ref().map(|host| {
            host.work_scope(
                crate::domain::models::work_record::Surface::Acp,
                &self.app_config,
            )
        });
        let mut turn_handle = tokio::spawn(crate::adapters::stop_signal::CHILD_CLEANUP.scope(
            self.child_cleanup.clone(),
            turn::REQUESTED_EFFORT.scope(
                requested_effort,
                crate::infrastructure::runtime::work_record::with_work_record(
                    work_scope,
                    turn::with_hooks(
                        hook_scope,
                        turn::run_turn_recorded(
                            provider,
                            messages,
                            options,
                            event_tx,
                            security,
                            tools.clone(),
                            tool_scheduler.clone(),
                            conversation.id.clone(),
                            storage.clone(),
                            conversation.capture(),
                            activation_set,
                            // Story 19.28 AC5 / A16 item 1 — proven-correct `None`, stated
                            // rather than left silent. Measured at implementation and
                            // re-measured at the 2026-09-13 code review: `grep -n
                            // "ActiveAgent\|agent_snapshot\|active_agent" adapters/acp/agent.rs`
                            // returns ZERO hits — this surface constructs no `ActiveAgent` and
                            // exposes no field through which a client could supply one, so
                            // there is no restriction to thread. ⛔ Not an oversight — the
                            // absence is structural. Load-bearing-ness is proved by mutant
                            // AC5(b), not by this comment: a fabricated `Some([Read])` here
                            // turns this surface's existing suite RED.
                            None,
                            turn_cancel.clone(),
                            ledger,
                            resolved,
                            None,
                            0,
                            None,
                            session_key.clone(),
                            TurnOrigin::Acp {
                                session_id: session_key.clone(),
                            },
                            // Story 18.4a scope boundary, ⚑ stated rather than left silent: the
                            // ACP surface holds **no** `ContextPort` reference at all, so no
                            // peer-origin context can enter an ACP turn and there is no bundle
                            // to derive a taint bit from. ⛔ Not an oversight — peer context
                            // injects on the local operator's interactive turn and nowhere
                            // else, which is what FR151 asks for.
                            false,
                            Some(skill_activator),
                            None,
                            recording,
                            route,
                        ),
                    ),
                ),
            ),
        ));
        drop(tools);
        drop(tool_scheduler);

        let mut stop_reason: Option<acp::StopReason> = None;
        // F0 (AC1/AC7): accumulate assistant output as it streams so it can be
        // persisted AFTER the turn. Tool-use iterations are split into
        // assistant/tool-result-boundary/final-assistant messages so reload
        // preserves provider role ordering instead of replaying tool results
        // after the next user prompt.
        let mut assistant_text = String::new();
        let mut assistant_tool_calls: Vec<ToolCallInfo> = Vec::new();
        let mut assistant_messages: Vec<ChatMessage> = Vec::new();
        // Story 20.1d1b: persisted for replay on the next prompt, never sent as an update.
        let mut assistant_replay = Vec::new();
        let mut assistant_notices = Vec::new();
        // The response's provider-only text, reasoning, call and replay counts.
        let mut assistant_span = crate::domain::models::ResponseSpanBuilder::default();
        let mut assistant_stop_reason = DomainStopReason::EndTurn;
        // An in-stream error or error notice already decided the turn's stop reason.
        let mut stream_failed = false;
        let pumped: acp::Result<()> = async {
        loop {
            match mcp_event_rx.try_recv() {
                Ok(AppEvent::SystemNotice {
                    level: crate::domain::models::NoticeLevel::Warning,
                    message,
                    ..
                }) => {
                    let rendered = format!("Warning: {message}");
                    self.send_session_update(
                        session_id.clone(),
                        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                            acp::ContentBlock::from(rendered.clone()),
                        )),
                    )
                    .await?;
                    assistant_notices.push(crate::domain::models::ContentBlockType::AcpNotice {
                        text: rendered,
                        after_text_bytes: assistant_text.len(),
                    });
                }
                Ok(_) => {}
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    mcp_events_open = false;
                    break;
                }
            }
        }
        loop {
            tokio::select! {
                mcp_event = mcp_event_rx.recv(), if mcp_events_open => {
                    match mcp_event {
                        Some(AppEvent::SystemNotice {
                            level: crate::domain::models::NoticeLevel::Warning,
                            message,
                            ..
                        }) => {
                            let rendered = format!("Warning: {message}");
                            self.send_session_update(
                                session_id.clone(),
                                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                                    acp::ContentBlock::from(rendered.clone()),
                                )),
                            ).await?;
                            assistant_notices.push(crate::domain::models::ContentBlockType::AcpNotice {
                                text: rendered,
                                after_text_bytes: assistant_text.len(),
                            });
                        }
                        Some(_) => {}
                        None => mcp_events_open = false,
                    }
                }
                event = event_rx.recv() => {
                    let Some(event) = event else { break; };
                    match event {
                        AppEvent::ProviderChunk { chunk, .. } => match chunk {
                            StreamChunk::TurnComplete { stop_reason: reason, explicit_terminal } => {
                                // An inferred terminal is never a completed reply.
                                let reason = reason.when_explicit(explicit_terminal);
                                if !stream_failed {
                                    assistant_stop_reason = reason.clone();
                                }
                                let has_provider_payload = !assistant_text.is_empty()
                                    || !assistant_tool_calls.is_empty()
                                    || !assistant_span.is_empty()
                                    || !assistant_replay.is_empty();
                                if matches!(reason, DomainStopReason::ToolUse)
                                    && (has_provider_payload || !assistant_notices.is_empty())
                                {
                                    assistant_messages.push(Self::assistant_message(
                                        std::mem::take(&mut assistant_text),
                                        std::mem::take(&mut assistant_tool_calls),
                                        DomainStopReason::ToolUse,
                                        std::mem::take(&mut assistant_replay),
                                        assistant_span.finish(),
                                        std::mem::take(&mut assistant_notices),
                                    ));
                                    if has_provider_payload {
                                        assistant_messages.push(Self::tool_result_boundary_message());
                                    }
                                }
                                // A failed stream keeps its error stop reason: the
                                // runtime's closing cancellation must not read as a user cancel.
                                if !stream_failed {
                                    stop_reason = Some(stop_reason_to_acp(&reason));
                                }
                            }
                            StreamChunk::Notice { notice } => {
                                // Story 22.1a AC9: the adjustment, as an ACP notice.
                                let rendered = super::translate::effort_notice_text(&notice);
                                self.send_session_update(
                                    session_id.clone(),
                                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                                        acp::ContentBlock::from(rendered.clone()),
                                    )),
                                )
                                .await?;
                                assistant_notices.push(crate::domain::models::ContentBlockType::AcpNotice {
                                    text: rendered,
                                    after_text_bytes: assistant_text.len(),
                                });
                            }
                            StreamChunk::Error { content } => {
                                let error_text = if content.is_empty() {
                                    "Unknown error"
                                } else {
                                    content.as_str()
                                };
                                let rendered = format!("Error: {error_text}");
                                self.send_session_update(
                                    session_id.clone(),
                                    acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                                        acp::ContentBlock::from(rendered.clone()),
                                    )),
                                )
                                .await?;
                                assistant_notices.push(crate::domain::models::ContentBlockType::AcpNotice {
                                    text: rendered,
                                    after_text_bytes: assistant_text.len(),
                                });
                                assistant_stop_reason = DomainStopReason::Cancelled;
                                stop_reason = Some(acp::StopReason::Refusal);
                                stream_failed = true;
                            }
                            other => {
                                // F0: capture the assistant text + tool calls for
                                // post-turn persistence (see the commit below). The
                                // chunk is STILL forwarded to the client unchanged.
                                match &other {
                                    StreamChunk::Text { content, .. } => {
                                        assistant_text.push_str(content);
                                        assistant_span.text(content);
                                    }
                                    StreamChunk::Thinking { content, .. } => {
                                        assistant_span.reasoning(content);
                                    }
                                    StreamChunk::ToolUse { id, name, input } => {
                                        assistant_tool_calls.push(ToolCallInfo {
                                            id: id.clone(),
                                            name: name.clone(),
                                            input: input.clone(),
                                            result: None,
                                            started_at_ms: None,
                                            completed_at_ms: None,
                                            status: None,
                                            provider_id: Some(id.clone()),
                                        });
                                        assistant_span.call();
                                    }
                                    StreamChunk::ToolResult {
                                        id,
                                        content,
                                        is_error,
                                        images,
                                        ..
                                    } => {
                                        let result = ToolResultInfo {
                                            content: content.clone(),
                                            is_error: *is_error,
                                            images: images.clone(),
                                            diff: crate::domain::models::WriteDiffState::NotAWrite,
                                        };
                                        let status =
                                            Some(if *is_error { "✗ Error" } else { "✓ Success" }.to_string());
                                        // The latest unanswered call of that provider id.
                                        let unanswered = |tc: &&mut ToolCallInfo| {
                                            tc.wire_id() == id.as_str() && tc.result.is_none()
                                        };
                                        let call = match assistant_tool_calls
                                            .iter_mut()
                                            .rev()
                                            .find(unanswered)
                                        {
                                            Some(call) => Some(call),
                                            None => assistant_messages
                                                .iter_mut()
                                                .rev()
                                                .flat_map(|message| message.tool_calls.iter_mut().rev())
                                                .find(unanswered),
                                        };
                                        if let Some(call) = call {
                                            call.result = Some(result);
                                            call.completed_at_ms = Some((now_unix().max(0) as u64) * 1000);
                                            call.status = status;
                                        }
                                    }
                                    StreamChunk::ProviderReplay { item } => {
                                        assistant_replay.push(item.clone());
                                        assistant_span.replay();
                                    }
                                    _ => {}
                                }
                                if let Some(update) = stream_chunk_to_session_update(&other, &cwd) {
                                    self.send_session_update(session_id.clone(), update).await?;
                                }
                            }
                        },
                        // Story 23.2b (2br): the turn's end-of-turn check failed an assertion; its producer
                        // asks this history owner to fold the response so far and the labelled, untrusted
                        // feedback, durably, before its one repair request. A request whose turn was already
                        // stopped (the producer dropped its receiver) folds nothing. A failed save leaves
                        // the first response in the history (it was said) but no feedback row.
                        AppEvent::HookRepair { feedback, ack, .. } => {
                            if ack.is_closed() {
                                continue;
                            }
                            if !assistant_text.is_empty()
                                || !assistant_tool_calls.is_empty()
                                || !assistant_span.is_empty()
                                || !assistant_replay.is_empty()
                                || !assistant_notices.is_empty()
                            {
                                assistant_messages.push(Self::assistant_message(
                                    std::mem::take(&mut assistant_text),
                                    std::mem::take(&mut assistant_tool_calls),
                                    DomainStopReason::EndTurn,
                                    std::mem::take(&mut assistant_replay),
                                    assistant_span.finish(),
                                    std::mem::take(&mut assistant_notices),
                                ));
                                assistant_span = Default::default();
                            }
                            let mut row = Self::tool_result_boundary_message();
                            row.content = feedback;
                            let mut staged = conversation.clone();
                            staged.messages.extend(assistant_messages.iter().cloned());
                            staged.messages.push(row.clone());
                            staged.updated_at = now_unix();
                            let saved = tokio::select! {
                                biased;
                                _ = turn_cancel.cancelled() => Err(()),
                                saved = storage.save_conversation(&staged) => saved.map_err(|_| ()),
                            };
                            if saved.is_ok() {
                                assistant_messages.push(row);
                                let rendered = "Notice: The end-of-turn check did not pass: asking the agent to repair it once (the check's report is in the history as a labelled, untrusted entry).".to_owned();
                                self.send_session_update(
                                    session_id.clone(),
                                    acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(
                                        acp::ContentBlock::from(rendered),
                                    )),
                                )
                                .await?;
                            }
                            let _ = ack.send(saved);
                        }
                        AppEvent::SystemNotice { level, message, .. } => {
                            if level == crate::domain::models::NoticeLevel::Error {
                                let rendered = format!("Error: {message}");
                                // A failover refusal/stop/accounting notice is not answer content.
                                let content = acp::ContentChunk::new(acp::ContentBlock::from(
                                    rendered.clone(),
                                ));
                                let update = if crate::domain::models::failover::is_failover_notice(&message) {
                                    acp::SessionUpdate::AgentThoughtChunk(content)
                                } else {
                                    acp::SessionUpdate::AgentMessageChunk(content)
                                };
                                self.send_session_update(session_id.clone(), update).await?;
                                assistant_notices.push(crate::domain::models::ContentBlockType::AcpNotice {
                                    text: rendered,
                                    after_text_bytes: assistant_text.len(),
                                });
                                assistant_stop_reason = DomainStopReason::Cancelled;
                                stop_reason = Some(acp::StopReason::Refusal);
                                stream_failed = true;
                            } else if crate::domain::models::failover::is_failover_notice(&message)
                                || message.starts_with(crate::domain::models::hooks::NOTICE_PREFIX)
                                || message.starts_with(crate::domain::models::work_record::NOTICE_PREFIX)
                            {
                                // Story 23.6 AC8: the same client-facing channel as every
                                // other notice; recorded as a notice, never as answer text.
                                // Story 23.2b (2br): an operator hook report (a failed after-tool
                                // check) rides the same channel, beside the result it concerns.
                                let rendered = format!("Notice: {message}");
                                self.send_session_update(
                                    session_id.clone(),
                                    acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(
                                        acp::ContentBlock::from(rendered.clone()),
                                    )),
                                ).await?;
                                assistant_notices.push(crate::domain::models::ContentBlockType::AcpNotice {
                                    text: rendered,
                                    after_text_bytes: assistant_text.len(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
                approval_event = approval_rx.recv() => {
                    match approval_event {
                        Ok(event) => {
                            let crate::domain::services::approval_runtime::ApprovalRuntimeEvent::Requested { id: requested_id, .. } = &event else {
                                continue;
                            };
                            let review = approval
                                .pending_review(
                                    requested_id,
                                    crate::domain::services::approval_runtime::ReviewScope::AcpSession(&session_id.0),
                                )
                                .await;
                            let Some(review) = review else {
                                #[cfg(feature = "test-instrumentation")]
                                super::run::permission_test_probe::reviewed(&session_id.0, false);
                                continue;
                            };
                            #[cfg(feature = "test-instrumentation")]
                            super::run::permission_test_probe::reviewed(&session_id.0, true);
                            let request = approval_request_to_acp(session_id.clone(), &review);
                            let tool_name = review.tool.clone();
                            let response = tokio::select! {
                                biased;
                                // Story 19.20c: no reading deadline. Dropping the
                                // permission future closes its ack receiver, retiring
                                // the pump's SDK request. The scheduler owns source
                                // cancellation and settles the pending approval.
                                _ = turn_cancel.cancelled() => continue,
                                response = self.request_permission(request) => response,
                            };
                            let response = match response {
                                Ok(response) => response,
                                Err(error) => {
                                    // P-3: reject before propagating an RPC error.
                                    approval.resolve(&review.id, crate::domain::models::ApprovalOutcome::Reject { feedback: None }, crate::domain::models::PermissionResolution::Policy).await;
                                    return Err(error);
                                }
                            };
                            approval.resolve(&review.id, permission_response_to_outcome(response, &tool_name), crate::domain::models::PermissionResolution::Operator).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!("ACP approval broadcast lagged {n} events");
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
        }
        .await;
        if let Err(error) = pumped {
            // A failed `session/update` (or permission request) must not leave the producer running
            // or its checks unjoined: cancel the turn and join it before returning.
            turn_cancel.cancel();
            // Bounded: a provider stream that never yields must not hold the error forever.
            if tokio::time::timeout(Duration::from_secs(15), &mut turn_handle)
                .await
                .is_err()
            {
                turn_handle.abort();
                tracing::error!(
                    "ACP: the cancelled turn producer did not stop within 15 s; aborted"
                );
            }
            // The producer is joined: its unadopted tool output is settled against what is
            // accepted. The prompt's own failure stays the answer.
            if let Err(e) = storage.settle_tool_outputs(&conversation_id).await {
                tracing::error!("ACP: tool-output settlement failed: {e}");
            }
            return Err(error);
        }
        if let Err(join_err) = turn_handle.await {
            tracing::error!("ACP run_turn task panicked: {join_err}");
            if assistant_text.is_empty() && assistant_notices.is_empty() {
                assistant_notices.push(crate::domain::models::ContentBlockType::AcpNotice {
                    text: "Error: ACP turn task panicked".into(),
                    after_text_bytes: 0,
                });
            }
            assistant_stop_reason = DomainStopReason::Cancelled;
            stop_reason = Some(acp::StopReason::Refusal);
        }

        // F0: persist the assistant response (text + tool calls/results) now
        // that the turn's event pump has drained. Error/cancel/refusal paths
        // still save the timestamp advance and any client-visible error text so
        // reload does not resurrect a dangling user-only turn.
        if turn_cancel.is_cancelled() {
            assistant_stop_reason = DomainStopReason::Cancelled;
        }
        if !assistant_text.is_empty()
            || !assistant_tool_calls.is_empty()
            || !assistant_span.is_empty()
            || !assistant_replay.is_empty()
            || !assistant_notices.is_empty()
        {
            assistant_messages.push(Self::assistant_message(
                std::mem::take(&mut assistant_text),
                std::mem::take(&mut assistant_tool_calls),
                assistant_stop_reason.clone(),
                std::mem::take(&mut assistant_replay),
                assistant_span.finish(),
                std::mem::take(&mut assistant_notices),
            ));
        }
        let should_save =
            !assistant_messages.is_empty() || stop_reason.is_some() || turn_cancel.is_cancelled();
        if should_save {
            // The turn's own admitted history (not a fresh reload) takes the reply: if another
            // writer was accepted since, this save is refused instead of appending output
            // derived from older history to newer history.
            let now = now_unix();
            let mut conv = conversation;
            conv.messages.extend(assistant_messages);
            conv.updated_at = now;
            conv.last_response_at = Some(now);
            if let Err(e) = storage.save_conversation(&conv).await {
                tracing::warn!(error = %e, "ACP: persisting assistant turn failed");
            }
        }
        // Story 23.3r: the producer is drained and the save decision is made, so whatever
        // accepted history does not carry is settled before the prompt is answered. A history
        // whose issuances cannot be read deletes nothing and is reported to the client.
        if let Err(e) = storage.settle_tool_outputs(&conversation_id).await {
            tracing::error!("ACP: tool-output settlement failed: {e}");
            self.send_session_update(
                session_id.clone(),
                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                    acp::ContentBlock::from(format!(
                        "Error: tool-output settlement failed ({e}); stored output is retained for recovery"
                    )),
                )),
            )
            .await?;
        }

        if turn_cancel.is_cancelled() {
            Ok(acp::StopReason::Cancelled)
        } else {
            // A hook-gated turn is answered `end_turn` only on an affirmative completion.
            Ok(stop_reason.unwrap_or(if hook_gated {
                acp::StopReason::Refusal
            } else {
                acp::StopReason::EndTurn
            }))
        }
    }
    /// Shared reconstruction for `session/load` and `session/resume` (Tasks 2/3).
    ///
    /// Both rebuild `SessionState` from the persisted conversation rooted at the
    /// REQUEST cwd; the ONLY difference is whether history is re-streamed to the
    /// client (`load` replays it, `resume` does not — model-side context is
    /// restored either way via `load_conversation` populating the in-memory
    /// `Conversation` the next `prompt` reads). Returns the session
    /// `config_options` (best-effort model, AI-14.9-1) for the response.
    async fn restore_session(
        &self,
        session_id: &acp::SessionId,
        request_cwd: PathBuf,
        mcp_servers: Vec<acp::McpServer>,
        replay_history: bool,
    ) -> acp::Result<Option<Vec<acp::SessionConfigOption>>> {
        let request_cwd = self.validate_remote_cwd(&request_cwd)?;
        let session_key = session_id.0.to_string();
        // Serialize replacement of this session without blocking restores of
        // other sessions. A cancelled waiter drops its lock normally.
        let restore_lock = self.session_lock(&session_key);
        let _restore_guard = restore_lock.lock().await;
        self.admission_cleanup.wait().await;
        // DD-2: resolve the durable conversation id from the wire session id
        // (prefix strip). A non-`acp-` id is an orphan → fail-closed (AC8).
        let conversation_id = super::conversation_id_from_acp_session_id(&session_key)
            .ok_or_else(|| acp::Error::resource_not_found(None))?
            .to_string();
        let agent_id = AgentId::from_validated(session_key.clone());
        let cancel = CancellationToken::new();
        let old_owner = {
            let sessions = self.sessions.borrow();
            match sessions.get(&session_key) {
                Some(state) if state.cwd != request_cwd => {
                    return Err(acp::Error::resource_not_found(None));
                }
                Some(state) => Some(state.owner.clone()),
                None => None,
            }
        };
        let mut admission = if let Some(previous) = &old_owner {
            if !self.node_tree.owns_self_session(&agent_id, previous).await {
                return Err(acp::Error::internal_error());
            }
            None
        } else {
            Some(self.admit_session(agent_id.clone(), cancel.clone()).await?)
        };

        // Rebuild from the gated request cwd, using its external session store;
        // the store read below is the same cwd the request is authorized against.
        // Composition also reconstructs SecurityAdapter/SkillRegistry/tools against request_cwd,
        // so a loaded cwd/tool set that would not pass a fresh `new_session`
        // trust posture is likewise not trusted resumed (AC6 fail-closed).
        // Skill trust (SkillActivator.conversation_sets) starts empty after a
        // restart ⇒ workspace-tier skills fail-closed by construction.
        let forwarded_mcp_servers = mcp_servers_from_acp(mcp_servers);
        let core =
            (self.core_factory)(&request_cwd, &forwarded_mcp_servers).map(SessionCore::from)?;

        // Inspection must not settle a predecessor: replay can still fail. The returned
        // conversation carries the accepted persistence fence when one exists.
        let conversation = match core.storage.inspect_conversation(&conversation_id).await {
            Ok(Some(conv)) => conv,
            Ok(None) => return Err(acp::Error::resource_not_found(None)),
            Err(_) => return Err(acp::Error::internal_error()),
        };
        // A missing or cross-cwd session returns without publishing or sweeping.

        // best-effort model selection (AI-14.9-1: non-blocking). Reintroducing
        // a binding record just to remember a dropdown is rejected; recover
        // from the configured/first model. Set the router if registered.
        let selected =
            Self::initial_model_selection(&core.provider, self.model_override.as_deref());
        if let Some((provider_id, _)) = selected.as_ref() {
            if core
                .registry
                .list_providers()
                .iter()
                .any(|p| p.provider_id == *provider_id)
            {
                let _ = core.router.set_active(provider_id);
            }
        }
        let effort = conversation.effort;
        let config_options = self.session_config_options(
            &core.provider,
            selected
                .as_ref()
                .map(|(provider_id, model_id)| (provider_id.as_str(), model_id.as_str())),
            effort,
        );

        // Capture replay data BEFORE moving `core` into the live map.
        let replay_messages = if replay_history {
            conversation.messages.clone()
        } else {
            Vec::new()
        };

        // Replay only after this session owns an admission; a failed replay
        // rolls back a new admission and leaves an existing session intact.
        if replay_history {
            for message in &replay_messages {
                for update in message_to_replay_updates(message, &request_cwd) {
                    self.send_session_update(session_id.clone(), update).await?;
                }
            }
        }
        // Replay failure must leave the store untouched.
        core.storage.sweep_session_scratch().await;
        let owner = if let Some(previous) = &old_owner {
            let handle = Self::dummy_handle(agent_id.clone(), cancel.clone());
            let owner = handle.command_tx.clone();
            if !self
                .node_tree
                .replace_self_session(&agent_id, previous, handle)
                .await
            {
                return Err(acp::Error::internal_error());
            }
            owner
        } else {
            admission.as_ref().expect("new admission").owner.clone()
        };
        let new_tools = Arc::clone(&core.tools);
        let old_state = self.sessions.borrow_mut().insert(
            session_key.clone(),
            SessionState {
                cwd: request_cwd,
                conversation_id,
                cancel,
                owner,
                core,
                selected,
                effort,
            },
        );
        if let Some(admission) = &mut admission {
            admission.committed = true;
        }
        self.start_session_mcp(&session_key);
        if let Some(old_state) = old_state {
            let tools = Arc::clone(&old_state.core.tools);
            drop(old_state);
            if !Arc::ptr_eq(&tools, &new_tools) {
                self.mcp_owners.stop(&tools).await;
            }
        }

        Ok(config_options)
    }

    /// Build the `session/list` response for a target cwd (Task 4).
    ///
    /// The external store for `cwd` IS the cwd filter — every
    /// conversation under it belongs to `cwd` (DD-1 dissolved). `SessionInfo.cwd`
    /// is the request cwd echoed back, never read from a per-session field.
    /// Sorted `updated_at` desc; opaque cursor = `{updated_at}:{id}` of the
    /// last emitted row (R1 eventual consistency accepted).
    async fn list_sessions_for_cwd(
        &self,
        cwd: Option<PathBuf>,
        cursor: Option<String>,
    ) -> acp::Result<acp::ListSessionsResponse> {
        let requested = cwd.as_deref().unwrap_or(&self.default_workspace);
        let cwd = self.validate_remote_cwd(requested)?;
        let core = (self.core_factory)(&cwd, &[]).map(SessionCore::from)?;
        let all_summaries = core
            .storage
            .list_conversations_read_only()
            .await
            .map_err(|_| acp::Error::internal_error())?;
        let mut summaries = Vec::with_capacity(all_summaries.len());
        for summary in all_summaries {
            let Some(conversation) = core
                .storage
                .inspect_conversation(&summary.id)
                .await
                .map_err(|_| acp::Error::internal_error())?
            else {
                continue;
            };
            if conversation.session_id.as_deref()
                == Some(super::format_acp_session_id(&conversation.id).as_str())
            {
                summaries.push(summary);
            }
        }
        // Stable order for pagination: newest first, id as ascending tiebreak.
        summaries.sort_by(|a, b| b.updated_at.cmp(&a.updated_at).then(a.id.cmp(&b.id)));

        // Decode the opaque cursor to skip already-emitted rows. Malformed
        // cursors are client errors; silently treating them as "no cursor"
        // causes duplicate first pages and infinite pagination loops.
        let after: Option<(i64, String)> = match cursor {
            Some(c) => {
                let (ts, id) = c.split_once(':').ok_or_else(acp::Error::invalid_params)?;
                let ts = ts
                    .parse::<i64>()
                    .map_err(|_| acp::Error::invalid_params())?;
                Some((ts, id.to_string()))
            }
            None => None,
        };
        let mut filtered: Vec<_> = summaries
            .into_iter()
            .filter(|s| match &after {
                Some((ts, id)) => {
                    s.updated_at < *ts || (s.updated_at == *ts && s.id.as_str() > id.as_str())
                }
                None => true,
            })
            .collect();

        let take = filtered.len().min(SESSION_LIST_PAGE_SIZE);
        let page: Vec<_> = filtered.drain(..take).collect();
        let next_cursor = if filtered.is_empty() {
            None
        } else {
            page.last().map(|s| format!("{}:{}", s.updated_at, s.id))
        };
        let sessions = page
            .into_iter()
            .map(|s| {
                acp::SessionInfo::new(super::format_acp_session_id(&s.id), cwd.clone())
                    .title(if s.title.is_empty() {
                        None
                    } else {
                        Some(s.title)
                    })
                    .updated_at(
                        chrono::DateTime::<chrono::Utc>::from_timestamp(s.updated_at, 0)
                            .map(|dt| dt.to_rfc3339()),
                    )
            })
            .collect();
        Ok(acp::ListSessionsResponse::new(sessions).next_cursor(next_cursor))
    }
}

#[async_trait::async_trait(?Send)]
impl acp::Agent for RustainAcpAgent {
    async fn initialize(
        &self,
        _args: acp::InitializeRequest,
    ) -> Result<acp::InitializeResponse, acp::Error> {
        let version = ACP_PROTOCOL_VERSION;
        // Task 7: advertise the four lifecycle capabilities so a compliant
        // client (Zed) actually invokes load/resume/list/close. `load_session`
        // is top-level; list/resume/close nest under `session_capabilities`.
        // Honest advertisement — ONLY what this story implements (14.10 owns
        // the broader MCP/auth surface). This is the deliberate, diff-verified
        // `initialize` re-baseline (AC9).
        let caps = acp::AgentCapabilities::new()
            .load_session(true)
            .session_capabilities(
                acp::SessionCapabilities::new()
                    .list(Some(acp::SessionListCapabilities::default()))
                    .resume(Some(acp::SessionResumeCapabilities::default()))
                    .close(Some(acp::SessionCloseCapabilities::default())),
            )
            .prompt_capabilities(acp::PromptCapabilities::new().image(true))
            // Story 9.9: an ACP client only offers `McpServer::Http` when the
            // agent advertises it, so forwarding HTTP in `mcp_servers_from_acp`
            // without this line would be a mechanism no client can trigger.
            // ⛔ `sse` stays false — permanently rejected (ADR-06-08).
            .mcp_capabilities(acp::McpCapabilities::new().http(true).sse(false));
        Ok(acp::InitializeResponse::new(version)
            .agent_info(acp::Implementation::new(
                "rustain",
                env!("CARGO_PKG_VERSION"),
            ))
            .agent_capabilities(caps)
            .auth_methods(Self::auth_methods()))
    }

    async fn authenticate(
        &self,
        args: acp::AuthenticateRequest,
    ) -> Result<acp::AuthenticateResponse, acp::Error> {
        let provider_id = args.method_id.0.as_ref();
        let Some(provider) = crate::adapters::cli::auth::providers::lookup(provider_id)
            .filter(|provider| provider.requires_key)
        else {
            return Err(acp::Error::invalid_params().data(format!(
                "Unknown ACP auth method `{provider_id}`. Supported methods: {}",
                crate::adapters::cli::auth::providers::all_providers()
                    .iter()
                    .filter(|provider| provider.requires_key)
                    .map(|provider| provider.id)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        };
        if self.has_credential_for(provider).await? {
            return Ok(acp::AuthenticateResponse::new());
        }
        Err(acp::Error::auth_required().data(format!(
            "Missing credential for {}. Set {} or run `rustain auth login {}`.",
            provider.display_name, provider.api_key_env, provider.id
        )))
    }

    async fn new_session(
        &self,
        args: acp::NewSessionRequest,
    ) -> Result<acp::NewSessionResponse, acp::Error> {
        // DD-2: an ACP session IS a conversation. The durable conversation id
        // (unique nanoid in production; an injectable counter in tests for
        // deterministic goldens) is the on-disk file key, and the wire
        // `SessionId` is `acp-{conversation_id}` — bijective by construction,
        // no persisted index, survives restart. The old per-process `Cell<u64>`
        // counter is deleted (it modeled a distinction that doesn't exist).
        let conversation_id = (self.id_source)();
        let session_id = super::format_acp_session_id(&conversation_id);
        let cancel = CancellationToken::new();
        let agent_id = AgentId::from_validated(session_id.clone());
        let cwd = self.validate_remote_cwd(&args.cwd)?;
        let lock = self.session_lock(&session_id);
        let _guard = lock.lock().await;
        self.admission_cleanup.wait().await;
        let mut admission = self.admit_session(agent_id, cancel.clone()).await?;
        let forwarded_mcp_servers = mcp_servers_from_acp(args.mcp_servers);
        let core = (self.core_factory)(&cwd, &forwarded_mcp_servers).map(SessionCore::from)?;
        if let Some(activate) = &core.session_store_activation {
            activate().map_err(|error| {
                acp::Error::internal_error().data(serde_json::json!({
                    "session_store": format!("{error:#}")
                }))
            })?;
        }
        let storage = core.storage.clone();
        let selected =
            Self::initial_model_selection(&core.provider, self.model_override.as_deref());
        if let Some((provider_id, _)) = selected.as_ref() {
            if core
                .registry
                .list_providers()
                .iter()
                .any(|p| p.provider_id == *provider_id)
            {
                let _ = core.router.set_active(provider_id);
            }
        }
        let config_options = self.session_config_options(
            &core.provider,
            selected
                .as_ref()
                .map(|(provider_id, model_id)| (provider_id.as_str(), model_id.as_str())),
            None,
        );
        let skill_activator = core.skill_activator.clone();
        self.sessions.borrow_mut().insert(
            session_id.clone(),
            SessionState {
                cwd,
                conversation_id,
                cancel,
                owner: admission.owner.clone(),
                core,
                selected,
                effort: None,
            },
        );
        admission.committed = true;
        self.start_session_mcp(&session_id);
        // D-24 B: reclaim the request-cwd root's abandoned write scratch before the response
        // tells the client the session id, so a prompt that follows it cannot persist first.
        // The session is registered before this await on purpose: tests (and any client that
        // pipelines `session/new` with a deterministic id) send the prompt without waiting, and
        // a yield before registration would make that prompt unknown. The sweep is proof-based,
        // so a write that did start concurrently is safe either way.
        storage.sweep_session_scratch().await;
        let mut response = acp::NewSessionResponse::new(session_id.clone());
        if let Some(config_options) = config_options {
            response = response.config_options(config_options);
        }
        let mut commands = Self::builtin_commands();
        commands.extend(Self::available_skill_commands(&skill_activator).await);
        if !commands.is_empty() {
            // Story 14-8b host-smoke (2026-07-06): wire order alone is
            // NECESSARY but NOT SUFFICIENT for real async editors. Zed
            // receives `available_commands_update` but reports "Available
            // commands: none" when it lands immediately after the response —
            // Zed's session layer has not finished registering the session,
            // so it drops the update. codex (proven in Zed) defers via a
            // spawned task + 200 ms delay (thread.rs:2826-2833); mirror that
            // exactly. This REVERSES DD-1 (immediate fire-and-forget) on
            // evidence: the in-process harness modeled a synchronous client;
            // Zed is async and needs a beat to register the session before it
            // will accept the update into its command list. The task is
            // bounded + fire-and-forget: a closed connection makes the send
            // error harmlessly; the LocalSet drops it on EOF (no teardown
            // race — there is no ack to await and the send is best-effort).
            let tx = self.session_updates.clone();
            let sid: acp::SessionId = session_id.into();
            let notification = acp::SessionNotification::new(
                sid,
                acp::SessionUpdate::AvailableCommandsUpdate(acp::AvailableCommandsUpdate::new(
                    commands,
                )),
            );
            tokio::task::spawn_local(async move {
                tokio::time::sleep(SKILL_ADVERTISEMENT_DELAY).await;
                let (ack, _rx) = oneshot::channel();
                let _ = tx.send(SessionNotify { notification, ack });
            });
        }
        Ok(response)
    }

    async fn prompt(&self, args: acp::PromptRequest) -> Result<acp::PromptResponse, acp::Error> {
        let (text, images) = Self::prompt_parts(&args.prompt);
        let stop_reason = self.run_prompt(args.session_id, text, images).await?;
        Ok(acp::PromptResponse::new(stop_reason))
    }

    async fn set_session_config_option(
        &self,
        args: acp::SetSessionConfigOptionRequest,
    ) -> Result<acp::SetSessionConfigOptionResponse, acp::Error> {
        let requested = args.value.0.as_ref();
        if args.config_id.0.as_ref() == "thought_level" {
            // Story 22.5: only a value the selected model offers (D9); anything else is invalid.
            let mut sessions = self.sessions.borrow_mut();
            let state = sessions
                .get_mut(args.session_id.0.as_ref())
                .ok_or_else(acp::Error::invalid_params)?;
            let value: crate::domain::models::reasoning::Reasoning = requested
                .parse()
                .map_err(|_| acp::Error::invalid_params())?;
            let model = state
                .selected
                .as_ref()
                .map(|(_, model)| model.clone())
                .or_else(|| {
                    state
                        .core
                        .provider
                        .list_models()
                        .first()
                        .map(|model| model.model_id.clone())
                })
                .ok_or_else(acp::Error::invalid_params)?;
            let delegate = state.core.provider.delegate(None);
            let serving: &dyn StreamingProvider =
                delegate.as_deref().unwrap_or(state.core.provider.as_ref());
            let offered = crate::domain::services::turn_reasoning::effort_options(
                &self.app_config,
                serving,
                &model,
            );
            if !offered.levels.contains(&value) {
                return Err(acp::Error::invalid_params());
            }
            state.effort = Some(value);
            let selected = state.selected.clone();
            let config_options = self
                .session_config_options(
                    &state.core.provider,
                    selected.as_ref().map(|(p, m)| (p.as_str(), m.as_str())),
                    state.effort,
                )
                .ok_or_else(acp::Error::invalid_params)?;
            return Ok(acp::SetSessionConfigOptionResponse::new(config_options));
        }
        if args.config_id.0.as_ref() != "model" {
            return Err(acp::Error::invalid_params());
        }

        let Some((provider_id, model_id)) = requested.split_once(':') else {
            return Err(acp::Error::invalid_params());
        };
        if provider_id.is_empty() || model_id.is_empty() {
            return Err(acp::Error::invalid_params());
        }

        let mut sessions = self.sessions.borrow_mut();
        let state = sessions
            .get_mut(args.session_id.0.as_ref())
            .ok_or_else(acp::Error::invalid_params)?;

        if state
            .core
            .registry
            .get_model(provider_id, model_id)
            .is_none()
        {
            return Err(acp::Error::invalid_params());
        }
        state
            .core
            .router
            .set_active(provider_id)
            .map_err(|_| acp::Error::invalid_params())?;

        state.selected = Some((provider_id.to_string(), model_id.to_string()));
        let config_options = self
            .session_config_options(
                &state.core.provider,
                Some((provider_id, model_id)),
                state.effort,
            )
            .ok_or_else(acp::Error::invalid_params)?;

        Ok(acp::SetSessionConfigOptionResponse::new(config_options))
    }

    async fn cancel(&self, args: acp::CancelNotification) -> Result<(), acp::Error> {
        let session_id = args.session_id.0.to_string();
        if let Some(state) = self.sessions.borrow().get(&session_id) {
            state.cancel.cancel();
        }
        Ok(())
    }
    async fn load_session(
        &self,
        args: acp::LoadSessionRequest,
    ) -> Result<acp::LoadSessionResponse, acp::Error> {
        let cwd = args.cwd.clone();
        // load = restore + replay history to the client (AC2); restore gates
        // the requested cwd before looking up or admitting the session.
        let config_options = self
            .restore_session(&args.session_id, cwd, args.mcp_servers, true)
            .await?;
        let mut response = acp::LoadSessionResponse::new();
        if let Some(co) = config_options {
            response = response.config_options(co);
        }
        Ok(response)
    }

    async fn resume_session(
        &self,
        args: acp::ResumeSessionRequest,
    ) -> Result<acp::ResumeSessionResponse, acp::Error> {
        let cwd = args.cwd.clone();
        // resume = restore WITHOUT client replay (AC3). Model-side context is
        // still fully reconstructed (load_conversation populates the in-memory
        // Conversation the next prompt reads); only the session/update
        // re-stream is skipped.
        let config_options = self
            .restore_session(&args.session_id, cwd, args.mcp_servers, false)
            .await?;
        let mut response = acp::ResumeSessionResponse::new();
        if let Some(co) = config_options {
            response = response.config_options(co);
        }
        Ok(response)
    }

    async fn list_sessions(
        &self,
        args: acp::ListSessionsRequest,
    ) -> Result<acp::ListSessionsResponse, acp::Error> {
        self.list_sessions_for_cwd(args.cwd, args.cursor).await
    }

    async fn close_session(
        &self,
        args: acp::CloseSessionRequest,
    ) -> Result<acp::CloseSessionResponse, acp::Error> {
        let session_id = args.session_id.0.to_string();
        let lock = self.session_lock(&session_id);
        let _guard = lock.lock().await;
        let agent_id = AgentId::parse(&session_id)
            .map_err(|error| acp::Error::invalid_params().data(error.to_string()))?;
        let (cancel, was_cancelled, tools) = {
            let sessions = self.sessions.borrow();
            let state = sessions
                .get(&session_id)
                .ok_or_else(|| acp::Error::resource_not_found(None))?;
            (
                state.cancel.clone(),
                state.cancel.is_cancelled(),
                Arc::clone(&state.core.tools),
            )
        };
        // Teardown order (Task 4): fire cancel → set terminal state → deregister
        // → reap MCP children → evict the map entry. The MCP reap runs AFTER the
        // node is terminal + deregistered (and is itself time-bounded), so a
        // hung child shutdown can never leave a non-terminal registered node.
        // The persisted conversation is RETAINED — close is teardown, not
        // archival; the session stays listable/resumable (AC5).
        cancel.cancel();
        let terminal = if was_cancelled {
            NodeState::Cancelled
        } else {
            NodeState::Completed
        };
        self.node_tree.set_state(&agent_id, terminal).await;
        self.node_tree.deregister(&agent_id).await;
        self.mcp_owners.stop(&tools).await;
        self.sessions.borrow_mut().remove(&session_id);
        Ok(acp::CloseSessionResponse::new())
    }
}

#[cfg(test)]
mod cwd_tests {
    use super::canonical_remote_cwd;

    #[test]
    fn remote_cwd_is_canonical_and_scoped_to_local_root() {
        let root = tempfile::tempdir().expect("local workspace");
        let child = root.path().join("child");
        std::fs::create_dir(&child).unwrap();
        let canonical = canonical_remote_cwd(&child, root.path()).expect("in-root cwd");
        assert_eq!(canonical, std::fs::canonicalize(&child).unwrap());

        let outside = tempfile::tempdir().expect("outside");
        assert!(canonical_remote_cwd(outside.path(), root.path()).is_err());
        assert!(canonical_remote_cwd(&root.path().join("missing"), root.path()).is_err());
        assert!(canonical_remote_cwd(&child, std::path::Path::new("")).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn remote_cwd_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("local workspace");
        let outside = tempfile::tempdir().expect("outside");
        let escape = root.path().join("escape");
        symlink(outside.path(), &escape).unwrap();

        assert!(canonical_remote_cwd(&escape, root.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn pinned_workspace_root_cannot_be_retargeted_by_symlink_replacement() {
        use std::os::unix::fs::symlink;

        let holder = tempfile::tempdir().expect("root holder");
        let original = tempfile::tempdir().expect("original workspace");
        let replacement = tempfile::tempdir().expect("replacement workspace");
        let link = holder.path().join("workspace");
        symlink(original.path(), &link).unwrap();
        let pinned = std::fs::canonicalize(&link).unwrap();

        std::fs::remove_file(&link).unwrap();
        symlink(replacement.path(), &link).unwrap();
        assert!(
            canonical_remote_cwd(replacement.path(), &pinned).is_err(),
            "replacing the configured symlink must not retarget the pinned policy root"
        );
        assert!(canonical_remote_cwd(original.path(), &pinned).is_ok());
    }
}
