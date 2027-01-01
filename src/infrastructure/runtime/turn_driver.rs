//! # Turn-driving seam (Story 12.2a)
//!
//! This module factors the *turn-origination* side out of the TUI event loop.
//!
//! `event_loop::run` historically fused three concerns into one 11k-line
//! function: **producing** turns (assembling the API message list and spawning
//! `run_turn`), **consuming** their `AppEvent`s (`reduce` → view state), and
//! **rendering**. The consumer (`reduce`, `reducer.rs:269`) and the inner
//! producer (`run_turn`, `turn.rs:33`) were already clean; the fusion lived in
//! the 26-argument free function `start_turn` / `start_turn_inner`, called from
//! 18 sites inside `run()`.
//!
//! [`LocalTurnDriver`] is the producer half behind a stable seam:
//!
//! - **Local mode (today, and after this story):**
//!   `input → LocalTurnDriver::submit → run_turn → domain_tx → reduce → render`.
//! - **Attach mode (Story 12.2c, future):**
//!   `input → socket` … `[daemon: run_turn → AppEvent → socket]` …
//!   `client: socket recv → reduce → render`. Same consumer/renderer; a
//!   different driver (`SocketTurnDriver`) and a different event source.
//!
//! ## Design choice: concrete struct first, trait later (Rule of Three)
//!
//! No `TurnDriver` *trait* is introduced here. Per the project's
//! Rule-of-Three-after-the-seam discipline (`architecture.md:1191`), the trait
//! is extracted in Story 12.2b once `SocketTurnDriver` provides the second
//! impl. The seam today is the *single method* [`LocalTurnDriver::submit`] —
//! the one origination door (party-mode Q3).
//!
//! ## Q7 — the seam does not bake in eager-live-deps
//!
//! `LocalTurnDriver` happens to hold already-constructed live `Arc<dyn …>`
//! handles because the interactive TUI is always active. But the *contract* is
//! a single `async fn submit(...)` — it says nothing about *when* the agent
//! runtime is built. Story 12.2b's `SocketTurnDriver` can build its runtime
//! lazily on first `submit(...)` (a `TurnRuntimeFactory` + `OnceCell`) so an
//! idle daemon holds no live provider (NFR46). The seam is about *originating a
//! turn*, not *holding live handles*.

use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::adapters::filesystem::FileSystemStorage;
use crate::adapters::tui::handlers;
use crate::adapters::tui::state::TuiState;
use crate::domain::events::AppEvent;
use crate::domain::models::conversation_delivery::SessionIncarnation;
use crate::domain::models::tab::{ConversationId, TabId};
use crate::domain::models::{
    ActiveAgent, AppConfig, ChatMessage, CompletionOptions, Conversation, ImageAttachment, Message,
    MessageRole, PermissionMode, SessionManager, SkillActivationSet, StatusState, StreamingState,
    TurnOrigin, generate_conversation_id,
};
use crate::domain::ports::{
    ContextAssemblerPort, ContextPort, OwnerKey, PersonaPort, SecurityPort, SkillExposurePort,
    StoragePort, StreamingProvider, ToolSetPort, UsageLedgerPort, WorkOrigin,
};
use crate::domain::services::message_builder;
use crate::domain::services::plan_mode_injector::{DefaultPlanInjector, PlanModeInjector};
use crate::domain::services::tool_scheduler::ToolScheduler;
use crate::infrastructure::runtime::event_loop::{
    persist_image_attachments, rehydrate_historical_images,
};
use crate::infrastructure::runtime::failover::{TurnRoute, model_window};
use crate::infrastructure::runtime::turn::{self, fit_destination};
use crate::infrastructure::telemetry::ActiveRatioWindow;

/// The warning when the agent's and the skill's tool lists share no tool.
const TOOL_FILTERS_DISJOINT: &str = "Active agent and skill tool filters are disjoint, so no tools are available for this turn. Change the active agent or skill so their tool lists overlap.";

/// One user (or synthetic) turn submission — the per-call inputs that vary
/// between the 18 origination sites. Everything *stable* (the agent-side
/// dependencies) is owned by [`LocalTurnDriver`] instead of threaded here.
pub struct UserSubmission {
    /// The user-visible turn text.
    pub text: String,
    /// Fresh image attachments for this turn (empty for synthetic/auto turns).
    pub images: Vec<ImageAttachment>,
    /// `true` for system-originated turns (plan approval/rejection, agent
    /// hand-off) whose user `ChatMessage` is marked `synthetic`.
    pub synthetic: bool,
    /// Per-turn skill activation snapshot (`None` outside an activation flow).
    pub activation_set: Option<SkillActivationSet>,
    /// Per-turn active-agent snapshot (`None`, the live snapshot, or an
    /// explicit fallback agent depending on the call site).
    pub agent_snapshot: Option<ActiveAgent>,
    /// Cancellation token for this turn (minted by the tab manager).
    pub turn_cancel: CancellationToken,
}

/// The TUI view-state bundle the driver mutates while originating a turn.
///
/// Held as one `&mut` group so the call sites stay short and so the
/// view/driver boundary is explicit. Passed **by value** (the call site
/// reborrows its locals into it) — this keeps the relocated body byte-identical
/// (`conversation`, `streaming`, `state`, … unrenamed) and sidesteps the nested
/// `&mut &mut` reborrow gymnastics a `&mut TurnViewState` parameter would force.
///
/// See the per-mutation classification table in the Story 12.2a Dev Notes for
/// which of these mutations a remote (attach) driver replicates locally vs.
/// receives over the wire.
pub struct TurnViewState<'a> {
    pub conversation: &'a mut Conversation,
    pub streaming: &'a mut StreamingState,
    pub state: &'a mut TuiState,
    pub lifecycle: &'a mut super::tui_turn_lifecycle::TuiTurnLifecycle,
    pub session_manager: &'a mut SessionManager,
}

/// What starts a wake turn instead of an operator turn (see [`LocalTurnDriver::submit_wake`]).
pub(super) struct WakeStart {
    /// The turn's origin: the host's, never [`TurnOrigin::Interactive`].
    pub origin: TurnOrigin,
    /// The receiving session's hook for exactly this turn.
    pub hook: Arc<dyn super::tui_turn_lifecycle::ConversationRequestHook>,
}

/// The host's record of the sessions that own background work in the writable tabs: one
/// session per tab and conversation (an owner key, its incarnation and its cancellation token),
/// and the origin of the latest operator-started turn of each conversation.
///
/// Only the interactive event loop builds one, from the grant its composition root holds for
/// delegation; with no grant it mints nothing, so no turn describes an owned call.
pub(super) struct OwnedSessions {
    grant: Option<crate::domain::models::CapabilityToken>,
    sessions: std::collections::HashMap<TabId, OwnedSession>,
    origins: std::collections::HashMap<ConversationId, WorkOrigin>,
}

struct OwnedSession {
    owner: OwnerKey,
    cancel: CancellationToken,
}

impl OwnedSessions {
    pub(super) fn new(grant: Option<crate::domain::models::CapabilityToken>) -> Self {
        Self {
            grant,
            sessions: std::collections::HashMap::new(),
            origins: std::collections::HashMap::new(),
        }
    }

    /// The origin retained for the latest operator-started turn of `conversation`.
    pub(super) fn origin_of(&self, conversation: &str) -> Option<&WorkOrigin> {
        self.origins.get(conversation)
    }

    /// The session a tab's background work currently belongs to.
    pub(super) fn owner_of_tab(&self, tab: TabId) -> Option<&OwnerKey> {
        self.sessions.get(&tab).map(|session| &session.owner)
    }

    /// The operator turn of `conversation` ended. Its origin ends with it once a launch
    /// seeded its lineage: a later start in this conversation, whoever starts it, can never
    /// run under that origin again, so nothing seeds or renews a lineage by running late.
    /// An origin nothing seeded stays, for the retry or approval that may still use it.
    pub(super) fn turn_ended(&mut self, conversation: &str) {
        if matches!(
            self.origins.get(conversation),
            Some(WorkOrigin::Operator(cell)) if cell.get().is_some()
        ) {
            self.origins.remove(conversation);
        }
    }

    /// The facts for a wake turn the host starts for the group whose lineage is `lineage`.
    /// A wake is result-driven work: its origin carries that lineage (or none, and then no
    /// launch of the turn can start), and starting it ends the operator origin it follows.
    /// `None` when the tab has no session of its own.
    pub(super) fn wake_scope(
        &mut self,
        tab: TabId,
        conversation: &str,
        lineage: Option<crate::domain::models::owned_work::LineageSet>,
    ) -> Option<turn::OwnedTurnScope> {
        let grant = self.grant.clone()?;
        self.origins.remove(conversation);
        let session = self.sessions.get(&tab)?;
        (session.owner.conversation == conversation).then(|| turn::OwnedTurnScope {
            owner: session.owner.clone(),
            grant,
            session_cancel: session.cancel.clone(),
            origin: WorkOrigin::Result(lineage),
        })
    }

    /// The owner facts for a turn the host is about to start in the active `tab`, or `None`.
    ///
    /// Only a writable tab of a host that holds a grant gets one. `operator_input` is the
    /// host's own knowledge that the turn answers direct operator input: that seeds one fresh
    /// lineage cell. Every other start (a retry, an approval, a fallback, a skill or plan turn)
    /// reuses the cell of the operator turn it continues and, with none, gets no facts at all:
    /// a missing context never seeds a lineage. `session_root` is the application's token.
    pub(super) fn scope_for(
        &mut self,
        tab: TabId,
        conversation: &str,
        writable: bool,
        operator_input: bool,
        session_root: &CancellationToken,
    ) -> Option<turn::OwnedTurnScope> {
        let grant = self.grant.as_ref()?;
        if !writable {
            return None;
        }
        if self
            .sessions
            .get(&tab)
            .is_some_and(|session| session.owner.conversation != conversation)
        {
            // `reconcile` retires a replaced conversation's session before a turn starts;
            // a mismatch here means it did not, and no facts are better than another's.
            return None;
        }
        let origin = if operator_input {
            let origin = WorkOrigin::operator();
            self.origins.insert(conversation.to_owned(), origin.clone());
            origin
        } else {
            self.origins.get(conversation)?.clone()
        };
        let session = self.sessions.entry(tab).or_insert_with(|| {
            let mut incarnation = [0u8; 16];
            rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut incarnation);
            OwnedSession {
                owner: OwnerKey {
                    tab,
                    conversation: conversation.to_owned(),
                    incarnation: SessionIncarnation::from_bytes(incarnation),
                },
                cancel: session_root.child_token(),
            }
        });
        Some(turn::OwnedTurnScope {
            owner: session.owner.clone(),
            grant: grant.clone(),
            session_cancel: session.cancel.clone(),
            origin,
        })
    }

    /// End the session of every tab that was closed, and of every tab whose conversation is
    /// no longer the one the session was opened for (loaded from disk, replaced, reset): cancel
    /// its token and wait for its children to be drained. A turn's end never reaches here.
    /// `active` is the active tab and its live conversation, which the tab list may not hold yet.
    pub(super) async fn reconcile(
        &mut self,
        tabs: &crate::domain::models::TabManager,
        active: (TabId, &str),
        provider: impl FnOnce() -> Option<Arc<crate::adapters::subagent::SubagentProvider>>,
    ) {
        let live = |tab: TabId, conversation: &str| {
            tabs.tabs().iter().any(|candidate| {
                candidate.id == tab
                    && if tab == active.0 {
                        conversation == active.1
                    } else {
                        conversation == candidate.conversation.id
                    }
            })
        };
        let stale: Vec<TabId> = self
            .sessions
            .iter()
            .filter(|(tab, session)| !live(**tab, &session.owner.conversation))
            .map(|(tab, _)| *tab)
            .collect();
        if stale.is_empty() {
            return;
        }
        let provider = provider();
        let mut ended = Vec::with_capacity(stale.len());
        for tab in stale {
            if let Some(session) = self.sessions.remove(&tab) {
                self.origins.remove(&session.owner.conversation);
                ended.push(session);
            }
        }
        end_sessions(ended, provider.as_deref()).await;
    }

    /// End every session (the application is leaving).
    pub(super) async fn close_all(
        &mut self,
        provider: impl FnOnce() -> Option<Arc<crate::adapters::subagent::SubagentProvider>>,
    ) {
        if self.sessions.is_empty() {
            return;
        }
        let provider = provider();
        self.origins.clear();
        let ended: Vec<OwnedSession> = self.sessions.drain().map(|(_, session)| session).collect();
        end_sessions(ended, provider.as_deref()).await;
    }
}

/// The longest the loop waits, in all, for the children of every session it is ending. A
/// little more than the supervisor's own bound on one owner's drain, so the supervisor
/// aborts children that ignored their cancel before this wait gives up on it.
const END_BOUND: std::time::Duration = std::time::Duration::from_secs(35);

/// End `sessions` together: every token is cancelled first, then every owner's children are
/// drained at once under one bound, so closing or quitting with many live children waits for
/// the slowest of them (at most [`END_BOUND`]), never for each in turn.
async fn end_sessions(
    sessions: Vec<OwnedSession>,
    provider: Option<&crate::adapters::subagent::SubagentProvider>,
) {
    for session in &sessions {
        session.cancel.cancel();
    }
    let Some(provider) = provider else { return };
    let drains = sessions
        .iter()
        .map(|session| provider.shutdown(&session.owner));
    let _ = tokio::time::timeout(END_BOUND, futures::future::join_all(drains)).await;
}

/// The turn-origination seam (Story 12.2b — Rule-of-Three extraction).
///
/// One method: originate a turn from a [`UserSubmission`] + the caller's
/// [`TurnViewState`]. Two impls:
/// - [`LocalTurnDriver`] (impl #1) — the interactive local TUI (today).
/// - `SocketTurnDriver` (impl #2, Story 12.2c) — the **attach client's** TUI,
///   whose `submit` forwards the submission over the socket instead of spawning
///   `run_turn`. It legitimately has a `TurnViewState` (it renders locally).
///
/// The **headless daemon is deliberately NOT a `TurnDriver` impl** — it has no
/// `StreamingState`/`TuiState`/`SessionManager`. It owns
/// [`DaemonTurnRuntime`](crate::adapters::daemon::runtime::DaemonTurnRuntime),
/// which reuses the shared origination *primitives* (`build_api_messages` +
/// `run_turn`) directly over its per-process conversation. See the Story 12.2b
/// Dev Notes "Seam-shape reconciliation" (settled: factor-core / daemon-owns-runtime).
#[async_trait::async_trait]
pub trait TurnDriver {
    /// Originate one turn. See [`LocalTurnDriver::submit`].
    async fn submit(&self, sub: UserSubmission, view: TurnViewState<'_>);
}

/// Local turn driver: owns every agent-side dependency and originates a turn
/// via [`submit`](Self::submit). This is the producer half of the event loop,
/// extracted from the former `start_turn` / `start_turn_inner` free functions.
pub struct LocalTurnDriver {
    provider: Arc<dyn StreamingProvider>,
    /// Held as the live `ArcSwap` slot (not a snapshot) and read with
    /// `load_full()` at submit time, mirroring the `context` slot pattern, so a
    /// `/config reload` between turns is seen. Config only changes on explicit
    /// reload, which has no in-flight turn — byte-identical to passing the
    /// `run()`-held snapshot.
    app_config: Arc<ArcSwap<AppConfig>>,
    domain_tx: mpsc::UnboundedSender<AppEvent>,
    security: Arc<dyn SecurityPort>,
    tools: Arc<dyn ToolSetPort>,
    tool_scheduler: Arc<ToolScheduler>,
    skill_activator: Arc<crate::adapters::skill_activation::SkillActivator>,
    persona: Arc<ArcSwap<Arc<dyn PersonaPort>>>,
    context: Arc<ArcSwap<Arc<dyn ContextPort>>>,
    context_assembler: Arc<ArcSwap<Option<Arc<dyn ContextAssemblerPort>>>>,
    /// The Tier-1 skill catalog's exposure port (FR41); a live slot read with
    /// `load_full()` at submit, like `context_assembler`. `None` = no catalog.
    skill_exposure: Arc<ArcSwap<Option<Arc<dyn SkillExposurePort>>>>,
    workspace_path: PathBuf,
    fs_storage: Arc<FileSystemStorage>,
    storage: Arc<dyn StoragePort>,
    plan_injector: Arc<DefaultPlanInjector>,
    usage_ledger: Arc<dyn UsageLedgerPort>,
    telemetry: Arc<ActiveRatioWindow>,
    /// The `[provider.*]` table the router was built from (captured at
    /// construction, as JSON). A reload publishes a new `app_config` but never
    /// rebuilds the router, so a failover route is honoured only while the
    /// entries it names are still exactly these.
    dispatch_providers: Option<serde_json::Value>,
    /// Where the operator's hooks are resolved from (Story 23.2b, 2br). `None`: this driver
    /// never runs a hook (the default for every embedder that did not ask).
    hook_host: Option<crate::infrastructure::hooks::HookHost>,
}

impl LocalTurnDriver {
    /// Construct the driver from the agent-side dependencies `run()` already
    /// holds. All `Arc`s are clones (cheap refcount bumps); `workspace_path` is
    /// cloned once at startup.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn StreamingProvider>,
        app_config: Arc<ArcSwap<AppConfig>>,
        domain_tx: mpsc::UnboundedSender<AppEvent>,
        security: Arc<dyn SecurityPort>,
        tools: Arc<dyn ToolSetPort>,
        tool_scheduler: Arc<ToolScheduler>,
        skill_activator: Arc<crate::adapters::skill_activation::SkillActivator>,
        persona: Arc<ArcSwap<Arc<dyn PersonaPort>>>,
        context: Arc<ArcSwap<Arc<dyn ContextPort>>>,
        context_assembler: Arc<ArcSwap<Option<Arc<dyn ContextAssemblerPort>>>>,
        skill_exposure: Arc<ArcSwap<Option<Arc<dyn SkillExposurePort>>>>,
        workspace_path: PathBuf,
        fs_storage: Arc<FileSystemStorage>,
        storage: Arc<dyn StoragePort>,
        plan_injector: Arc<DefaultPlanInjector>,
        usage_ledger: Arc<dyn UsageLedgerPort>,
        telemetry: Arc<ActiveRatioWindow>,
    ) -> Self {
        let dispatch_providers = serde_json::to_value(&app_config.load().provider).ok();
        Self {
            hook_host: None,
            dispatch_providers,
            provider,
            app_config,
            domain_tx,
            security,
            tools,
            tool_scheduler,
            skill_activator,
            persona,
            context,
            context_assembler,
            skill_exposure,
            workspace_path,
            fs_storage,
            storage,
            plan_injector,
            usage_ledger,
            telemetry,
        }
    }

    /// Run the operator's registered hooks (if any) around the turns this driver originates.
    /// The registration is resolved afresh for every turn; with none registered a turn is
    /// exactly the ordinary one.
    pub fn with_hook_host(mut self, host: crate::infrastructure::hooks::HookHost) -> Self {
        self.hook_host = Some(host);
        self
    }

    /// Whether every provider entry the failover table names is, now, exactly
    /// the entry the router dispatches from.
    fn route_entries_match_dispatch(&self, config: &AppConfig) -> bool {
        let Some(built) = self
            .dispatch_providers
            .as_ref()
            .and_then(serde_json::Value::as_object)
        else {
            return false;
        };
        config.failover.provider_ids().into_iter().all(|id| {
            match (built.get(id), config.provider.get(id)) {
                (Some(built), Some(now)) => {
                    serde_json::to_value(now).is_ok_and(|now| &now == built)
                }
                _ => false,
            }
        })
    }

    /// Originate one turn: assemble the API message list, decorate it
    /// (history/plan/context-tier injection, image attach/rehydrate), spawn
    /// `run_turn`, and mark the view-state as streaming.
    ///
    /// This is the relocated body of the former `start_turn_inner`, preserved
    /// verbatim — `run_turn` (`turn.rs:33`) is called unchanged (AC6).
    pub async fn submit(&self, sub: UserSubmission, view: TurnViewState<'_>) {
        self.submit_with(sub, view, None, false, None).await
    }

    /// [`submit`](Self::submit) with the two per-turn grants the TUI event loop
    /// stamps (`submit_turn!`).
    ///
    /// `recording` is `Some` only when a direct trusted input handler
    /// originated the turn (`submit_turn!(local_input(..); ..)`); every other
    /// caller gets `None`. The driver never derives it from `synthetic`, mode
    /// or origin, and never stores it: it is moved into this turn's
    /// `run_turn_recorded` task only.
    ///
    /// `track_child_cleanup` is set only for typed plan task submissions: the
    /// turn then runs inside a per-turn child-cleanup barrier registered on its
    /// lifecycle producer, so plan cancellation can wait for its Bash children.
    ///
    /// `owned` is the owner facts of background work, `Some` only when the host of a writable
    /// interactive tab minted them for this one turn. Like `recording` it is moved into this
    /// turn's task and never stored; `submit` and every other caller pass `None`.
    pub(super) async fn submit_with(
        &self,
        sub: UserSubmission,
        view: TurnViewState<'_>,
        recording: Option<crate::domain::ports::local_trace::TraceRecorder>,
        track_child_cleanup: bool,
        owned: Option<turn::OwnedTurnScope>,
    ) {
        self.submit_inner(sub, view, recording, track_child_cleanup, owned, None)
            .await;
    }

    /// Whether the provider this driver dispatches to now can prove that it accepted an exact
    /// request (a router answers for its active delegate): the condition for a wake turn to
    /// carry its result at all.
    pub(super) fn proves_acceptance(&self) -> bool {
        crate::adapters::provider::request_evidence::supports(&self.provider)
    }

    /// Originate the turn that carries a staged wake (Story 27.2): the host's own, never the
    /// operator's. Its origin is `wake.origin`, its row is the fixed notice with no human
    /// author, its whole input counts as foreign material, and the receiving session's
    /// request hook rides every request of it. It starts no recording and no plan task.
    pub(super) async fn submit_wake(
        &self,
        sub: UserSubmission,
        view: TurnViewState<'_>,
        owned: Option<turn::OwnedTurnScope>,
        wake: WakeStart,
    ) {
        self.submit_inner(sub, view, None, false, owned, Some(wake))
            .await;
    }

    async fn submit_inner(
        &self,
        sub: UserSubmission,
        view: TurnViewState<'_>,
        recording: Option<crate::domain::ports::local_trace::TraceRecorder>,
        track_child_cleanup: bool,
        owned: Option<turn::OwnedTurnScope>,
        wake: Option<WakeStart>,
    ) {
        // Per-call inputs.
        let UserSubmission {
            text,
            images,
            synthetic,
            activation_set,
            agent_snapshot,
            turn_cancel,
        } = sub;

        // View-state &mut bundle — unrenamed so the relocated body stays verbatim.
        let TurnViewState {
            conversation,
            streaming,
            state,
            lifecycle,
            session_manager,
        } = view;

        // Driver-owned dependencies, rebound to the original local names so the
        // relocated body below is byte-identical to the former `start_turn_inner`.
        let config_arc = self.app_config.load_full();
        let config: &AppConfig = &config_arc;
        let provider = &self.provider;
        let domain_tx = &self.domain_tx;
        let security = &self.security;
        let tools = &self.tools;
        let tool_scheduler = &self.tool_scheduler;
        let skill_activator = &self.skill_activator;
        // Story C-2 (AD-12): the live slot, loaded per turn like `context`, so a
        // profile switch, `/config reload` or `/persona` reaches the next turn.
        let persona = self.persona.load_full();
        let context = &self.context;
        let context_assembler = &self.context_assembler;
        let workspace_path: &std::path::Path = &self.workspace_path;
        let fs_storage: &FileSystemStorage = &self.fs_storage;
        let storage = &self.storage;
        let plan_injector = &self.plan_injector;
        let usage_ledger = self.usage_ledger.clone();
        let telemetry = self.telemetry.clone();

        // ----- relocated body (was `start_turn_inner`, event_loop.rs:8589-8918) -----
        tracing::debug!(
            "LocalTurnDriver::submit: synthetic={synthetic} text_len={}",
            text.len()
        );
        // Persist any image attachments and collect their references. These are
        // attached to the user ChatMessage so they survive a session reload
        // (Story 4-3a.1 AC3 / DF-067).
        let persisted_refs = if images.is_empty() {
            Vec::new()
        } else {
            persist_image_attachments(&conversation.id, fs_storage, &images)
        };

        // Add user ChatMessage to conversation
        conversation.messages.push(ChatMessage {
            id: generate_conversation_id(),
            role: MessageRole::User,
            content: text.clone(),
            content_blocks: vec![],
            tool_calls: vec![],
            created_at: crate::domain::models::session_meta::now_unix(),
            token_count: None,
            stop_reason: None,
            synthetic,
            images: persisted_refs,
            origin: crate::domain::models::ChannelKind::Terminal,
            // A wake's row says nothing a human wrote.
            authorship: if wake.is_some() {
                crate::domain::models::Authorship::Unknown
            } else {
                crate::domain::models::Authorship::HumanWritten
            },
            send_authorization: crate::domain::models::SendAuthorization::Unknown,
            retracted_at_ms: None,
            history_source: Default::default(),
        });

        // --- Model resolution (Story 7.1c) ---
        // Resolved BEFORE assembly (Story 23.6 AC5, DF-FR41-TURN-WINDOW-FROM-SELECTED-MODEL):
        // the request is budgeted by the window of the model that will actually
        // receive it, not of the model the status bar shows as selected.
        let retry_count = state.retry_state.as_ref().map_or(0, |r| r.attempt as u32);
        let input_tokens = conversation.usage.as_ref().map_or(0, |u| u.prompt_tokens());
        let explicit_override = agent_snapshot
            .as_ref()
            .and_then(|a| {
                let m = a.model.as_ref()?;
                if m.is_empty() { None } else { Some(m.clone()) }
            })
            .or_else(|| state.selected_model.clone());
        let req = crate::domain::services::model_router::ModelResolutionRequest {
            explicit_override,
            tier_hint: None,
            step_kind: None,
            retry_count,
            input_tokens,
            fallback_model: config.model.clone(),
        };
        let resolved =
            crate::domain::services::model_router::resolve_effective_model(&req, &config.router);
        if resolved.escalation_reason != crate::domain::models::EscalationReason::None {
            tracing::info!(
                target: "router",
                "tier escalated: reason={:?} model={}",
                resolved.escalation_reason,
                resolved.model
            );
        }
        // Story 23.6: the operator-owned failover route keyed by the dispatching
        // provider and this model, if any. Resolved before any request.
        // The route is resolved twice, both before any request: now without a
        // tool requirement, only to learn the primary's window for assembly; and
        // again once the turn's EFFECTIVE tool offer (after agent and skill
        // filters) is known, which is the route the turn dispatches.
        let resolve_route = |tools_needed: bool| {
            let route = TurnRoute::resolve(
                &config.failover,
                provider.as_ref(),
                &resolved.model,
                tools_needed,
            );
            // A reload publishes a new config but never rebuilds the router: the
            // route is honoured only against the provider entries that dispatch it.
            let route = match route {
                TurnRoute::Failover(_) if !self.route_entries_match_dispatch(config) => {
                    TurnRoute::Refused(format!(
                        "{}: the provider entries of this route changed after startup (config reload); restart to apply them.",
                        crate::domain::models::failover::REFUSAL_NOTICE_PREFIX
                    ))
                }
                other => other,
            };
            // No daily-limit enforcement on this surface: never admit a replacement.
            let route = if config.budget.daily_limit_usd.is_some() {
                route.pinned()
            } else {
                route
            };
            // The PRIMARY's own window budgets the request (a replacement gets its
            // own assembly below): an unknown one refuses a routed turn.
            match route {
                TurnRoute::Failover(plan)
                    if plan
                        .targets()
                        .first()
                        .and_then(|target| target.context_window)
                        .is_none() =>
                {
                    TurnRoute::Refused(format!(
                        "{}: the context window of the primary model cannot be established.",
                        crate::domain::models::failover::REFUSAL_NOTICE_PREFIX
                    ))
                }
                other => other,
            }
        };
        let window_route = resolve_route(false);
        let primary_window = match &window_route {
            TurnRoute::Failover(plan) => plan.targets().first().and_then(|t| t.context_window),
            TurnRoute::Single | TurnRoute::Refused(_) => provider
                .delegate(None)
                .and_then(|active| model_window(active.as_ref(), &resolved.model)),
        };
        let dispatch_window = primary_window.unwrap_or_else(|| {
            if resolved.model == state.selected_model.as_deref().unwrap_or(&config.model) {
                state.active_context_window
            } else {
                0
            }
        });

        // Build messages list for provider via the Story 11.0a Message-tier assembler
        // (ADR-10-4). `StaticPassthroughAssembler` is byte-identical to the legacy
        // inline `build_api_messages` and ignores the budget; Story 11.6's
        // `WindowingAssembler` trims to it. The budget is the model's FULL context
        // window (Story 11.6 Q2 — NOT the compaction `*7/10` headroom; windowing and
        // compaction are independent stages). `0`/unknown → `usize::MAX` (no trim).
        // `None` is the reserved eval/replay bypass → fall back to
        // `build_api_messages`. Everything below this line is post-assembly
        // decoration and stays inline.
        let assembly_budget = if dispatch_window == 0 {
            usize::MAX
        } else {
            dispatch_window as usize
        };
        let mut messages = match context_assembler.load().as_ref() {
            Some(assembler) => {
                let assembled = assembler.assemble(
                    conversation,
                    crate::domain::models::AssemblyBudget {
                        max_tokens: assembly_budget,
                    },
                );
                // Story 11.6 Task 7 — capture Message-tier diagnostics for `/context
                // show` group info (kept separate from the Content-tier bundle).
                state.last_assembler_diagnostics = Some(assembled.diagnostics);
                assembled.messages
            }
            None => message_builder::build_api_messages(conversation),
        };

        // Request-local additions, recorded as data so a replacement
        // destination replays them on its own assembly (Story 23.6).
        let mut decorations: Vec<Decoration> = Vec::new();
        // Story 7.4 AC7: reshape messages when compaction is present
        crate::domain::services::compaction::shape_compacted_messages(conversation, &mut messages);
        // The undecorated history, kept only when the primary's window is known:
        // an oversized request is trimmed from it and the decorations replayed
        // on the survivors, so required context is never trimmed away.
        let base_messages = primary_window.map(|_| messages.clone());

        // Plan mode reminder injection (Story 6-0d AC2/AC8)
        let mut told_plan_file = None;
        if security.current_mode() == PermissionMode::Plan
            && let Some(ref plan_path) = state.plan_file_path
        {
            let existing_plan = if plan_injector.reentry_pending() {
                crate::adapters::plan_manager::read_existing_plan(plan_path).await
            } else {
                None
            };
            if let Some(reminder) =
                plan_injector.pre_turn(conversation, plan_path, existing_plan.as_deref())
            {
                if let Some(first_user_msg) =
                    messages.iter_mut().find(|m| m.role == MessageRole::User)
                {
                    decorations.push(Decoration::FirstUserPrefix(reminder.clone()));
                    first_user_msg.context_prefix =
                        Some(crate::domain::services::compaction::compose_context_prefix(
                            first_user_msg.context_prefix.take(),
                            reminder,
                        ));
                }
                let assistant_turns = conversation
                    .messages
                    .iter()
                    .filter(|message| !message.is_ephemeral_display())
                    .filter(|m| m.role == MessageRole::Assistant)
                    .count() as u32;
                state.pending_plan_reminder_at_turn = Some(assistant_turns);
            } else {
                state.pending_plan_reminder_at_turn = None;
            }
            told_plan_file = plan_injector.told(&conversation.id);
        } else {
            // Outside Plan mode, or the turn of an approved plan, whose mode change is still queued.
            plan_injector.forget(&conversation.id);
        }

        // Attach images to the last user message in the API request
        // Covers: FR112 (AC1, AC2)
        if !images.is_empty() {
            if let Some(last_user_msg) = messages
                .iter_mut()
                .rev()
                .find(|m| m.role == MessageRole::User && m.content == text)
            {
                decorations.push(Decoration::Images(images.clone()));
                last_user_msg.images = images;
            }
        }

        // Rehydrate historical images from disk so the provider sees the same
        // visual context on every subsequent turn (Story 4-3a.1 Addendum 2 /
        // multi-turn image rehydration). `build_api_messages` is a pure domain
        // function and cannot touch disk, so rehydration happens here — after
        // the fresh-turn attachment above, so the just-submitted message is
        // skipped (its `images` vec is already populated with the raw base64
        // and we don't need to re-read it from disk).
        rehydrate_historical_images(conversation, &mut messages, fs_storage);
        decorations.push(Decoration::Rehydrate);

        // If session manager indicates history rebuild needed, prepend context
        if session_manager.needs_history_rebuild() {
            use crate::domain::services::history_rebuild;
            let context = history_rebuild::build_history_context(
                &conversation.messages[..conversation.messages.len().saturating_sub(1)],
            );
            decorations.push(Decoration::MatchingOrLastPrefix(context.clone()));
            // Attach context_prefix to the actual user input message (matching `text`),
            // not to a synthetic tool-result message that build_api_messages may have appended.
            if let Some(target_msg) = messages
                .iter_mut()
                .rev()
                .find(|m| m.role == MessageRole::User && m.content == text)
            {
                target_msg.context_prefix =
                    Some(crate::domain::services::compaction::compose_context_prefix(
                        target_msg.context_prefix.take(),
                        context,
                    ));
            } else if let Some(last_msg) = messages.last_mut() {
                // Fallback: attach to last message if exact match not found
                last_msg.context_prefix =
                    Some(crate::domain::services::compaction::compose_context_prefix(
                        last_msg.context_prefix.take(),
                        context,
                    ));
            }
            let new_session_id = generate_conversation_id();
            conversation.session_id = Some(new_session_id.clone());
            session_manager.mark_active(new_session_id);
            let msg_count = conversation
                .messages
                .iter()
                .take(conversation.messages.len().saturating_sub(1))
                .filter(|message| !message.is_ephemeral_display())
                .count();
            domain_tx.send(AppEvent::SystemNotice {
                conversation_id: Some(conversation.id.clone()),
                level: crate::domain::models::NoticeLevel::Info,
                message: format!(
                    "\u{2139}\u{fe0f} Session restarted with your conversation history ({} messages).",
                    msg_count
                ),
            }).ok();
        }

        // Story 7.4 AC11: consume pending context carryover on first turn of new conversation
        if let Some(carry) = state.pending_context_carryover.take() {
            let summary = format!("<conversation-summary>\n{}\n</conversation-summary>", carry);
            if let Some(first_user) = messages.iter_mut().find(|m| m.role == MessageRole::User) {
                decorations.push(Decoration::FirstUserPrefix(summary.clone()));
                first_user.context_prefix =
                    Some(crate::domain::services::compaction::compose_context_prefix(
                        first_user.context_prefix.take(),
                        summary,
                    ));
            }
        }

        // Story 11.4 — Content-tier memory/context injection (AC1, AC3). Logic lives
        // in the handler to respect the event_loop line budget; it short-circuits when
        // the session toggle is OFF (AC7).
        handlers::context_command::inject_assembled_context(state, context, &text, &mut messages)
            .await;
        // The handler leaves the bundle it just assembled (cleared on failure) in
        // the state: its prefix is what it composed onto the last user message.
        if state.context_injection_on
            && let Some(prefix) = state
                .last_context_bundle
                .as_ref()
                .and_then(|bundle| bundle.to_prefix())
        {
            decorations.push(Decoration::LastUserPrefix(prefix));
        }
        // Story 18.4a (FR151) — the taint bridge. The bundle the front door just
        // cached is the only place that knows whether this turn is carrying a
        // teammate's assertions, and `has_peer_origin` recomputes the bit from
        // each entry's `ContextSource`. ⛔ Never read from a peer-supplied field:
        // there is none, which is what makes 17.1b's Vex rule — *"a peer must
        // not assert `tainted:false` to clear its own taint"* — structural here.
        //
        // ⚑ Gated on the injection toggle (code-review P7): the front door
        // early-returns when injection is off WITHOUT clearing the cached
        // bundle, so an unguarded read would keep every later turn tainted by
        // a bundle that was never injected into it.
        // A wake's input is the foreign material itself: the whole turn is self-originated.
        // The wake of the operator's own background task is the one exception here: its input
        // is its owned children's results, which the turn itself judges (`foreign_taint`).
        let context_tainted = wake.as_ref().is_some_and(|wake| {
            !matches!(
                &wake.origin,
                TurnOrigin::LocalSession { principal } if principal.is_owned()
            )
        }) || context_taint_for_turn(state);

        let all_tool_defs = tools.available_tools();
        let persona_prompt = persona.system_prompt(workspace_path);
        let empty_set = crate::domain::models::SkillActivationSet::new();
        let activation = activation_set.as_ref().unwrap_or(&empty_set);
        let agent_body = agent_snapshot.as_ref().map(|a| a.body.as_str());
        let all_tool_names: Vec<String> = all_tool_defs.iter().map(|t| t.name.clone()).collect();
        let agent_filter = agent_snapshot
            .as_ref()
            .and_then(|a| a.effective_tool_filter(&all_tool_names));
        let agent_restriction = agent_snapshot
            .as_ref()
            .and_then(|agent| agent.tool_restriction(&all_tool_names));
        let skill_filter = activation.effective_allowed_tools(&all_tool_names);
        let combined: Option<std::collections::HashSet<String>> = match (agent_filter, skill_filter)
        {
            (None, None) => None,
            (Some(a), None) => Some(a),
            (None, Some(s)) => Some(s),
            (Some(a), Some(s)) => Some(a.intersection(&s).cloned().collect()),
        };
        if let Some(allowed) = &combined {
            if allowed.is_empty() {
                domain_tx
                    .send(AppEvent::SystemNotice {
                        conversation_id: Some(conversation.id.clone()),
                        level: crate::domain::models::NoticeLevel::Warning,
                        message: TOOL_FILTERS_DISJOINT.to_string(),
                    })
                    .ok();
            } else {
                // Story 19.2 (FR42-a): a tool restriction this build cannot
                // honour is disclosed on the turn it bites — never dropped
                // silently. An item that matches no tool in THIS turn's
                // catalogue (a pattern this build does not expand, a typo, an
                // MCP tool whose server is down) is named.
                //
                // ⚑ Code review (19.2): computed over the DECLARED items, not
                // over `combined`. An agent that declares only `exclude-tools`
                // yields a catalogue-derived filter, so intersecting it with a
                // skill's pattern item DROPPED that item before it could be
                // disclosed — FR42-a's silence, one layer down. `BTreeSet`
                // gives dedup + deterministic order in one step.
                // ⚑ `activate_skill` is excluded: the driver force-adds it
                // below when the catalogue omits it, so naming it "unavailable"
                // would contradict the same turn's own offer.
                let mut unmatched: std::collections::BTreeSet<&str> =
                    std::collections::BTreeSet::new();
                for item in activation
                    .active_skills()
                    .iter()
                    .filter_map(|skill| skill.allowed_tools.as_ref())
                    .flatten()
                    .map(String::as_str)
                {
                    if item != "activate_skill"
                        && !all_tool_names.iter().any(|tool_name| {
                            crate::domain::services::skill_tool_pattern::allowed_item_matches_tool(
                                item, tool_name,
                            )
                        })
                    {
                        unmatched.insert(item);
                    }
                }
                if let Some(agent) = agent_snapshot.as_ref() {
                    if let Some(agent_allowed) = agent.allowed_tools.as_ref() {
                        unmatched.extend(
                            agent_allowed
                                .iter()
                                .map(String::as_str)
                                .filter(|item| *item != "activate_skill")
                                .filter(|item| {
                                    !all_tool_names.iter().any(|tool_name| {
                                        crate::domain::services::skill_tool_pattern::allowed_item_matches_tool(
                                            item, tool_name,
                                        )
                                    })
                                }),
                        );
                    }
                    if let Some(agent_excluded) = agent.exclude_tools.as_ref() {
                        unmatched
                            .extend(agent_excluded.iter().map(String::as_str).filter(|item| {
                            crate::domain::services::skill_tool_pattern::parse_allowed_tool_pattern(
                                item,
                            )
                            .is_none_or(|pattern| {
                                pattern.specifier.is_some()
                                    || !all_tool_names
                                        .iter()
                                        .any(|tool_name| tool_name == pattern.tool_name)
                            })
                        }));
                    }
                }
                let unmatched: Vec<&str> = unmatched.into_iter().collect();
                if !unmatched.is_empty() {
                    let constrained_skill_names: Vec<&str> = activation
                        .active_skills()
                        .iter()
                        .filter(|s| s.allowed_tools.is_some())
                        .map(|s| s.name.as_str())
                        .collect();
                    let verb = if unmatched.len() == 1 { "is" } else { "are" };
                    let message = if constrained_skill_names.is_empty() {
                        format!(
                            "Active tool restriction cannot be honoured in full: [{}] {} unavailable for this turn.",
                            unmatched.join(", "),
                            verb
                        )
                    } else {
                        let noun = if constrained_skill_names.len() == 1 {
                            "skill"
                        } else {
                            "skills"
                        };
                        format!(
                            "Tool restriction from {} '{}' cannot be honoured in full: [{}] {} unavailable for this turn.",
                            noun,
                            constrained_skill_names.join(", "),
                            unmatched.join(", "),
                            verb
                        )
                    };
                    // `Advisory`, NOT `Warning`: this discloses something about a
                    // turn that is still valid. A `Warning` would make the TUI
                    // consumer abort the very turn being described.
                    domain_tx
                        .send(AppEvent::SystemNotice {
                            conversation_id: Some(conversation.id.clone()),
                            level: crate::domain::models::NoticeLevel::Advisory,
                            message,
                        })
                        .ok();
                }
                // Story 19.28 code review (P5) — ✅ owner-ruled 2026-09-13:
                // FR42-a also covers a restriction this build honours only
                // per-origin. When BOTH origins declare command specifiers for
                // the same tool and share no declared item, the bare tool is
                // still offered (each origin admits it on its own) but every
                // command must satisfy BOTH specifier sets — so the conjunction
                // admits nothing the operator can predict from either
                // declaration. Before the agent axis honoured patterns, this
                // configuration surfaced as the empty-`combined` Warning above;
                // pattern-aware filters made `combined` non-empty and the
                // conflict silent until the model tripped over a run of
                // per-command denials.
                //
                // Equality is raw declared-item comparison — the same semantics
                // `check_allowed_tools` and `SkillActivationSet::effective_allowed_tools`
                // already use to compose multiple origins (A14: raw item
                // intersection, fail-closed and precedented). It errs LOUD:
                // `Bash(kube:*)` vs `Bash(kubectl:*)` is reported even though
                // some commands satisfy both. That is the direction FR42-a's
                // ⛔ "never treats an unmatchable restriction as no restriction"
                // points, and it never suppresses a tool or a command.
                if let Some(agent) = agent_snapshot.as_ref() {
                    let agent_items: Vec<&str> = agent
                        .allowed_tools
                        .as_deref()
                        .unwrap_or_default()
                        .iter()
                        .map(String::as_str)
                        .collect();
                    let skill_items: Vec<&str> = activation
                        .active_skills()
                        .iter()
                        .filter_map(|skill| skill.allowed_tools.as_ref())
                        .flatten()
                        .map(String::as_str)
                        .collect();
                    let mut conflicts: Vec<String> = Vec::new();
                    for tool_name in all_tool_names.iter().map(String::as_str) {
                        let agent_specs = specifier_items_for(&agent_items, tool_name);
                        let skill_specs = specifier_items_for(&skill_items, tool_name);
                        if agent_specs.is_empty()
                            || skill_specs.is_empty()
                            || agent_specs.iter().any(|item| skill_specs.contains(item))
                        {
                            continue;
                        }
                        conflicts.push(format!(
                            "{} (agent declares [{}], skill declares [{}])",
                            tool_name,
                            agent_specs.join(", "),
                            skill_specs.join(", ")
                        ));
                    }
                    if !conflicts.is_empty() {
                        domain_tx
                            .send(AppEvent::SystemNotice {
                                conversation_id: Some(conversation.id.clone()),
                                level: crate::domain::models::NoticeLevel::Advisory,
                                message: format!(
                                    "Agent and skill command restrictions cannot both be honoured for {}. The tool stays offered, and every command must satisfy both restrictions — a command admitted by only one of them is denied.",
                                    conflicts.join("; ")
                                ),
                            })
                            .ok();
                    }
                }
            }
        }
        let tool_defs = match combined {
            Some(allowed) => {
                let mut filtered: Vec<_> = all_tool_defs
                    .into_iter()
                    .filter(|t| {
                        tool_survives_allowlist(&t.name, &allowed)
                            && !agent_excludes_by_name(agent_snapshot.as_ref(), &t.name)
                    })
                    .collect();
                if !filtered.iter().any(|t| t.name == "activate_skill")
                    && !agent_excludes_by_name(agent_snapshot.as_ref(), "activate_skill")
                {
                    let act_tool = crate::domain::models::ToolDefinition {
                        name: "activate_skill".to_string(),
                        description: "Activate an Agent Skill to gain its procedural instructions and tool restrictions. Arg: name of the skill to activate (must match a discovered skill).".to_string(),
                        input_schema: serde_json::json!({
                            "type": "object",
                            "properties": {
                                "name": { "type": "string", "description": "Skill name (exact match, case-sensitive)" },
                                "arguments": { "type": "string", "description": "Optional trailing arguments passed to the skill" }
                            },
                            "required": ["name"]
                        }),
                        parallel_safe: true,
                    };
                    filtered.push(act_tool);
                }
                filtered
            }
            None => all_tool_defs,
        };
        let mut route = resolve_route(!tool_defs.is_empty());
        // Story 9.5 — emit telemetry after tool list is built (AC-9-5-7).
        {
            use crate::infrastructure::telemetry::{ProviderId, emit_tool_after_render};
            let provider_id = ProviderId::Anthropic;
            let catalog_len = tool_defs.len();
            let diagnostics = crate::domain::models::tool_exposure::RenderDiagnostics::clean();
            emit_tool_after_render(provider_id, catalog_len, &diagnostics, &telemetry).await;
        }
        // FR41 — Tier-1 skill catalog + system prompt. Composed after the final
        // tool list so the `activate_skill` gate sees what the model is offered.
        let skill_exposure = self.skill_exposure.load_full();
        let skill_catalog =
            crate::infrastructure::runtime::skill_catalog::render_turn_skill_catalog(
                skill_exposure.as_ref().as_ref().map(|exposure| {
                    crate::infrastructure::runtime::skill_catalog::SkillCatalogSource {
                        exposure: exposure.as_ref(),
                        activator: skill_activator,
                        conversation_id: &conversation.id,
                        context_window: dispatch_window,
                    }
                }),
                activation,
                &tool_defs,
            )
            .await;
        if let Some(d) = &skill_catalog.diagnostics {
            crate::infrastructure::telemetry::emit_skill_after_render(
                crate::infrastructure::telemetry::ProviderId::Anthropic,
                d,
                &telemetry,
            )
            .await;
        }
        let system_prompt =
            crate::domain::services::skill_context::assemble_system_prompt_with_agent(
                &persona_prompt,
                agent_body,
                skill_catalog.block.as_deref(),
                activation,
                workspace_path,
            );
        // The PRIMARY's own request is fit to its own window too: trim history
        // first, then attach the decorations to what survived; a routed turn
        // whose required material cannot fit is refused before any request.
        let mut primary_max_tokens = 8192u32;
        if let (Some(window), Some(base)) = (primary_window, base_messages) {
            let probe = CompletionOptions {
                reasoning: Default::default(),
                session_id: None,
                model: String::new(),
                max_tokens: 0,
                system_prompt: system_prompt.clone(),
                temperature: None,
                tools: tool_defs.clone(),
            };
            let extra = decoration_tokens(&decorations, conversation);
            let (fitted, reserve, trimmed) = fit_destination(base, &probe, window, 8192, extra);
            if trimmed {
                messages = fitted;
                replay_decorations(&mut messages, &decorations, &text, conversation, fs_storage);
            }
            // The FINAL decorated request (rehydrated images included) must fit;
            // otherwise the turn is refused before any request, on any route.
            let fits = crate::infrastructure::runtime::failover::estimated_request_tokens(
                &messages, &probe,
            ) + reserve as usize
                <= window as usize;
            if !fits {
                if !matches!(route, TurnRoute::Refused(_)) {
                    route = TurnRoute::Refused(format!(
                        "{}: the request does not fit the primary model's context window.",
                        crate::domain::models::failover::REFUSAL_NOTICE_PREFIX
                    ));
                }
            } else {
                primary_max_tokens = reserve;
            }
        }
        // Each replacement destination's own request material, assembled now from
        // the same canonical turn: history trimmed to ITS window, the recorded
        // decorations replayed, the skill catalog capped to ITS window.
        let mut destinations: Vec<Option<turn::DestinationRequest>> = Vec::new();
        if let TurnRoute::Failover(plan) = &route {
            for planned in plan.targets().iter().skip(1) {
                let Some(window) = planned.context_window else {
                    destinations.push(None);
                    continue;
                };
                let mut alternate = match context_assembler.load().as_ref() {
                    Some(assembler) => {
                        assembler
                            .assemble(
                                conversation,
                                crate::domain::models::AssemblyBudget {
                                    max_tokens: window as usize,
                                },
                            )
                            .messages
                    }
                    None => message_builder::build_api_messages(conversation),
                };
                crate::domain::services::compaction::shape_compacted_messages(
                    conversation,
                    &mut alternate,
                );
                let catalog =
                    crate::infrastructure::runtime::skill_catalog::render_turn_skill_catalog(
                        skill_exposure.as_ref().as_ref().map(|exposure| {
                            crate::infrastructure::runtime::skill_catalog::SkillCatalogSource {
                                exposure: exposure.as_ref(),
                                activator: skill_activator,
                                conversation_id: &conversation.id,
                                context_window: window,
                            }
                        }),
                        activation,
                        &tool_defs,
                    )
                    .await;
                let system_prompt =
                    crate::domain::services::skill_context::assemble_system_prompt_with_agent(
                        &persona_prompt,
                        agent_body,
                        catalog.block.as_deref(),
                        activation,
                        workspace_path,
                    );
                let probe = CompletionOptions {
                    reasoning: Default::default(),
                    session_id: None,
                    model: String::new(),
                    max_tokens: 0,
                    system_prompt: system_prompt.clone(),
                    temperature: None,
                    tools: tool_defs.clone(),
                };
                let extra = decoration_tokens(&decorations, conversation);
                let (mut alternate, max_tokens, _) =
                    fit_destination(alternate, &probe, window, 8192, extra);
                replay_decorations(
                    &mut alternate,
                    &decorations,
                    &text,
                    conversation,
                    fs_storage,
                );
                destinations.push(Some(turn::DestinationRequest {
                    messages: alternate,
                    system_prompt,
                    max_tokens,
                }));
            }
        }
        // Story 7.5 AC1.5 — capture resolved model for Turn.model stamping on the
        // first subsequent TurnComplete (the reducer leaves Turn.model empty).
        state.pending_resolved_model = Some(resolved.model.clone());
        // Story 22.1a I3: the effort is resolved once here, for the turn's effective
        // model, and every request of the turn's tool loop carries this value.
        // Story 22.2: the conversation's own choice wins over the configured default;
        // the chip's `>` compares this turn's request with the next one's.
        let requested = conversation.effort.unwrap_or(config.effort);
        state.turn_effort.insert(conversation.id.clone(), requested);
        let effort = crate::domain::services::turn_reasoning::resolve_requested(
            requested,
            config,
            provider.as_ref(),
            &resolved.model,
        );
        if let Some(notice) = effort.notice() {
            let notice_event = AppEvent::ProviderChunk {
                conversation_id: conversation.id.clone(),
                chunk: crate::domain::models::StreamChunk::Notice { notice },
            };
            let _ = domain_tx.send(notice_event); // CONFORMANCE_EXCEPTION_EVENTBUS_BYPASS: 22-1a AC9 — the turn's effort notice rides the turn's own event channel, ahead of the producer's first chunk
        }
        let options = CompletionOptions {
            reasoning: effort.effective,
            session_id: Some(conversation.id.clone()),
            model: resolved.model.clone(),
            max_tokens: primary_max_tokens,
            system_prompt: system_prompt.clone(),
            temperature: None,
            tools: tool_defs,
        };

        let session_id = conversation
            .session_id
            .clone()
            .unwrap_or_else(|| conversation.id.clone());

        // Clear any stale buffers from a previous turn (e.g. after TurnContinuing or SystemNotice)
        streaming.current_text_buffer.clear();
        streaming.current_blocks.clear();
        streaming.active_tool_calls.clear();
        streaming.is_streaming = true;
        streaming.phase = crate::domain::models::StreamingPhase::AccumulatingText;

        // Story 10.7 — rough parent context token estimate (1 token ≈ 4 chars)
        let parent_ctx_tokens: u32 = conversation
            .messages
            .iter()
            .filter(|message| !message.is_ephemeral_display())
            .map(|m| m.content.len() as u32 / 4)
            .sum();

        // Story 10.7 — generate W3C Trace Context for subagent propagation.
        // AI-11.5 (Epic 11 retro): the prior `ts*31`/`ts*17` form was a pure function of
        // the millisecond clock, so two turns minted in the same millisecond produced
        // identical trace/span ids — a W3C uniqueness violation. Mix a per-process
        // monotonic counter (+ pid) into the ids so collisions are impossible within a
        // process and improbable across processes. No new dependency.
        let parent_trace = {
            use std::sync::atomic::{AtomicU64, Ordering};
            static TRACE_SEQ: AtomicU64 = AtomicU64::new(0);
            let ts = chrono::Utc::now().timestamp_millis() as u64;
            let seq = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id() as u64;
            // SplitMix64 odd-constant multiply is bijective over u64, so distinct
            // (seq, pid) pairs map to distinct `mixed` values — guaranteeing per-process
            // uniqueness regardless of clock resolution.
            let mixed = (seq ^ (pid << 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let trace_id = format!("{:016x}{:016x}", ts.wrapping_mul(31), mixed);
            let span_id = format!("{:016x}", ts.wrapping_mul(17) ^ mixed);
            crate::domain::models::TraceContext::new(trace_id, span_id, 1).ok()
        };

        // Story 23.2b (2br): hooks guard attended local turns only. A typed plan task's turn
        // (`track_child_cleanup`) is automation inside a plan: no hook runs there.
        let hook_scope = if track_child_cleanup {
            None
        } else {
            self.hook_host
                .as_ref()
                .and_then(crate::infrastructure::hooks::HookHost::scope_for_turn)
        };
        // Story 24.3: the task's durable work record, on this surface.
        let work_scope = self.hook_host.as_ref().map(|host| {
            host.work_scope(crate::domain::models::work_record::Surface::Tui, config)
                .with_agent(agent_snapshot.as_ref().map(|agent| agent.name.as_str()))
        });
        let (producer_id, producer_tx) = lifecycle.register(
            conversation.id.clone(),
            turn_cancel.clone(),
            resolved.model.clone(),
            domain_tx.clone(),
        );
        let steering = lifecycle
            .steering(&conversation.id, producer_id)
            .expect("registered producer");
        if let Some(turn::HookScope::Active(hooks)) = &hook_scope {
            lifecycle.set_hooks(&conversation.id, producer_id, std::sync::Arc::clone(hooks));
        }
        let (turn_origin, conversation_hook) = match wake {
            Some(WakeStart { origin, hook }) => (origin, Some(hook)),
            None => (TurnOrigin::Interactive, None),
        };
        let turn = turn::REQUESTED_EFFORT.scope(
            requested,
            turn::DESTINATIONS.scope(
                destinations,
                super::tui_turn_lifecycle::STEERING.scope(
                    steering,
                    super::work_record::with_work_record(
                        work_scope,
                        turn::with_owned_turn(
                            owned,
                            turn::with_plan_file(
                                told_plan_file,
                                turn::with_hooks(
                                    hook_scope,
                                    turn::run_turn_recorded(
                                        provider.clone(),
                                        messages,
                                        options,
                                        producer_tx,
                                        security.clone(),
                                        tools.clone(),
                                        tool_scheduler.clone(),
                                        conversation.id.clone(),
                                        storage.clone(),
                                        conversation.capture(),
                                        activation_set,
                                        agent_restriction,
                                        turn_cancel,
                                        usage_ledger.clone(),
                                        resolved,
                                        None,
                                        parent_ctx_tokens,
                                        parent_trace,
                                        session_id,
                                        turn_origin,
                                        context_tainted,
                                        Some(skill_activator.clone()),
                                        None,
                                        recording,
                                        route,
                                    ),
                                ),
                            ),
                        ),
                    ),
                ),
            ),
        );
        // The receiving session's hook, scoped around this producer task alone; a turn the
        // operator started has none.
        let turn = async move {
            match conversation_hook {
                Some(hook) => {
                    super::tui_turn_lifecycle::CONVERSATION
                        .scope(hook, turn)
                        .await
                }
                None => turn.await,
            }
        };
        let handle = if track_child_cleanup {
            let children = crate::adapters::stop_signal::ChildCleanupBarrier::default();
            lifecycle.set_child_cleanup(&conversation.id, producer_id, children.clone());
            tokio::spawn(crate::adapters::stop_signal::CHILD_CLEANUP.scope(children, turn))
        } else {
            tokio::spawn(turn)
        };
        lifecycle.install_task(&conversation.id, producer_id, handle);

        state.status = StatusState::Streaming;
        state.needs_redraw = true;
    }
}

/// Rough tokens the recorded decorations add to a request (four characters a
/// token, a fixed amount per image), so trimming leaves room for them. Rehydrated
/// historical images count at their persisted number (an upper bound: some may
/// be trimmed away with their history).
fn decoration_tokens(decorations: &[Decoration], conversation: &Conversation) -> usize {
    decorations
        .iter()
        .map(|decoration| match decoration {
            Decoration::FirstUserPrefix(text)
            | Decoration::MatchingOrLastPrefix(text)
            | Decoration::LastUserPrefix(text) => text.len().div_ceil(4) + 1,
            Decoration::Images(images) => images.len() * 1_600,
            Decoration::Rehydrate => {
                conversation
                    .messages
                    .iter()
                    .map(|message| message.images.len())
                    .sum::<usize>()
                    * 1_600
            }
        })
        .sum()
}

#[async_trait::async_trait]
impl TurnDriver for LocalTurnDriver {
    /// Delegates to the inherent [`LocalTurnDriver::submit`]. Method-call syntax
    /// resolves to the inherent method (inherent methods take precedence over
    /// trait methods), so this is delegation, NOT recursion — and the 18 hot
    /// call sites in `event_loop.rs` keep calling the inherent `submit` with zero
    /// boxing/byte-identical behavior (the 12.2a snapshot suite is untouched).
    async fn submit(&self, sub: UserSubmission, view: TurnViewState<'_>) {
        self.submit(sub, view).await
    }
}

/// A request-local addition to a request's messages, recorded as data when the
/// primary request is built so a replacement destination replays it, in order,
/// on its own assembly of the same canonical turn.
enum Decoration {
    /// Composed onto the first user message (plan reminder, context carryover).
    FirstUserPrefix(String),
    /// Attached to the last user message carrying the submitted text.
    Images(Vec<ImageAttachment>),
    /// Historical images re-read from disk.
    Rehydrate,
    /// The rebuilt-history context: the submitted-text message, else the last one.
    MatchingOrLastPrefix(String),
    /// The injected memory context: the last user message.
    LastUserPrefix(String),
}

fn replay_decorations(
    messages: &mut [Message],
    decorations: &[Decoration],
    text: &str,
    conversation: &Conversation,
    fs_storage: &FileSystemStorage,
) {
    use crate::domain::services::compaction::compose_context_prefix;
    for decoration in decorations {
        match decoration {
            Decoration::FirstUserPrefix(prefix) => {
                if let Some(target) = messages.iter_mut().find(|m| m.role == MessageRole::User) {
                    target.context_prefix = Some(compose_context_prefix(
                        target.context_prefix.take(),
                        prefix.clone(),
                    ));
                }
            }
            Decoration::Images(images) => {
                if let Some(target) = messages
                    .iter_mut()
                    .rev()
                    .find(|m| m.role == MessageRole::User && m.content == text)
                {
                    target.images = images.clone();
                }
            }
            Decoration::Rehydrate => {
                rehydrate_historical_images(conversation, messages, fs_storage)
            }
            Decoration::MatchingOrLastPrefix(prefix) => {
                let index = messages
                    .iter()
                    .rposition(|m| m.role == MessageRole::User && m.content == text)
                    .or_else(|| messages.len().checked_sub(1));
                if let Some(target) = index.and_then(|index| messages.get_mut(index)) {
                    target.context_prefix = Some(compose_context_prefix(
                        target.context_prefix.take(),
                        prefix.clone(),
                    ));
                }
            }
            Decoration::LastUserPrefix(prefix) => {
                if let Some(target) = messages
                    .iter_mut()
                    .rev()
                    .find(|m| m.role == MessageRole::User)
                {
                    target.context_prefix = Some(compose_context_prefix(
                        target.context_prefix.take(),
                        prefix.clone(),
                    ));
                }
            }
        }
    }
}

/// Whether a tool survives the merged agent/skill allowlist. The driver reads
/// the union of the per-origin carve-outs; execution reads each origin's list.
pub(crate) fn tool_survives_allowlist(
    name: &str,
    allowed: &std::collections::HashSet<String>,
) -> bool {
    allowed.contains(name) || crate::domain::models::is_any_allowlist_carve_out(name)
}

/// Whether the active agent NAMES this tool in `exclude-tools`.
///
/// `tool_survives_allowlist`'s carve-out union exempts a tool from an allowlist
/// it was never named in. ⛔ It must not resurrect a tool the operator
/// explicitly excluded — `exclude-tools: [task]` offering `task` anyway was the
/// offer-side half of the Story 19.28 code review's P2 fail-open, and the
/// `activate_skill` back-fill below it was a second route to the same place.
pub(crate) fn agent_excludes_by_name(
    agent: Option<&crate::domain::models::ActiveAgent>,
    tool_name: &str,
) -> bool {
    agent.is_some_and(|agent| {
        agent.exclude_tools.as_ref().is_some_and(|items| {
            items
                .iter()
                .any(|item| crate::domain::models::agent::excluded_item_names_tool(item, tool_name))
        })
    })
}

/// The specifier-bearing declared items in `items` that name `tool_name`.
///
/// Bare items (`Read`, `Bash`) are excluded: they carry no command specifier,
/// so they cannot conflict with another origin's specifier — they simply admit
/// the whole tool. Only `Tool(specifier)` items participate (Story 19.28 code
/// review, P5).
fn specifier_items_for<'a>(items: &[&'a str], tool_name: &str) -> Vec<&'a str> {
    items
        .iter()
        .copied()
        .filter(|item| {
            crate::domain::services::skill_tool_pattern::parse_allowed_tool_pattern(item)
                .is_some_and(|pattern| {
                    pattern.tool_name == tool_name && pattern.specifier.is_some()
                })
        })
        .collect()
}

/// Whether the context actually injected into this turn carries peer-origin
/// material. The toggle is part of the predicate: `inject_assembled_context`
/// intentionally returns early while OFF and retains the prior bundle for
/// `/context show`; that cache must not taint a turn it never entered
/// (code-review P7).
fn context_taint_for_turn(state: &TuiState) -> bool {
    state.context_injection_on
        && state
            .last_context_bundle
            .as_ref()
            .is_some_and(crate::domain::models::ContextBundle::has_peer_origin)
}

#[cfg(test)]
mod turn_driver_allowlist_tests {
    #[test]
    fn disjoint_tool_filters_say_what_to_change() {
        assert_eq!(
            TOOL_FILTERS_DISJOINT,
            "Active agent and skill tool filters are disjoint, so no tools are available for this turn. Change the active agent or skill so their tool lists overlap."
        );
    }

    use std::collections::HashSet;
    use std::sync::Arc;

    use super::{TOOL_FILTERS_DISJOINT, context_taint_for_turn, tool_survives_allowlist};
    use crate::adapters::tui::state::TuiState;
    use crate::domain::models::{
        ContextBundle, ContextSource, PeerId, ProvenancedEntry, Relevance, RetrievalMethod,
    };

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// 10.7.1-INT-006 · P1 · ADR-10-5 S3: an active agent whose `allowed-tools`
    /// omits `task` must still be able to delegate — `task` survives via the carve-out.
    #[test]
    fn task_survives_agent_allowlist_that_omits_it() {
        let allowed = set(&["Read"]);
        assert!(tool_survives_allowlist("task", &allowed));
    }

    #[test]
    fn activate_skill_carve_out_preserved() {
        let allowed = set(&["Read"]);
        assert!(tool_survives_allowlist("activate_skill", &allowed));
    }

    #[test]
    fn offer_carve_outs_are_derived_from_every_origin_list() {
        let allowed = HashSet::new();
        for origin in [
            crate::domain::models::ToolRestrictionOrigin::Skill,
            crate::domain::models::ToolRestrictionOrigin::Agent,
        ] {
            for name in crate::domain::models::allowlist_carve_outs(origin) {
                assert!(tool_survives_allowlist(name, &allowed));
            }
        }
    }

    #[test]
    fn non_carved_out_tool_filtered_out() {
        let allowed = set(&["Read"]);
        assert!(!tool_survives_allowlist("Bash", &allowed));
    }

    #[test]
    fn explicitly_allowed_tool_survives() {
        let allowed = set(&["Read", "Bash"]);
        assert!(tool_survives_allowlist("Bash", &allowed));
    }

    /// Story 19.2 AC2(a): a scalar `allowed-tools: Read Grep` restricts the
    /// offer-time set to the honoured items plus BOTH carve-outs
    /// (`activate_skill`, `task` — A6); `Bash` is filtered out. The allowed
    /// set is derived through the real parser, so reverting the scalar branch
    /// (A2) turns this RED too, not only the parse tests.
    #[test]
    fn scalar_allowlist_filters_offer_time_exactly() {
        let parsed = crate::domain::services::frontmatter::extract_list_field(
            "allowed-tools: Read Grep",
            "allowed-tools",
        )
        .expect("scalar form must parse");
        let allowed: HashSet<String> = parsed.into_iter().collect();
        for offered in ["Read", "Grep", "activate_skill", "task"] {
            assert!(
                tool_survives_allowlist(offered, &allowed),
                "{offered} must survive a scalar Read Grep allowlist"
            );
        }
        assert!(
            !tool_survives_allowlist("Bash", &allowed),
            "Bash must be filtered out at offer time"
        );
    }

    #[test]
    fn context_toggle_off_ignores_a_stale_peer_bundle() {
        // Code-review P7: `/context off` short-circuits assembly and leaves the
        // prior cached bundle available for `/context show`; that old bundle
        // must not prompt a destructive dispatch on the current, un-injected
        // turn.
        let peer = PeerId::from_public_key(&[7u8; 32]).expect("valid peer");
        let bundle = ContextBundle {
            entries: vec![ProvenancedEntry {
                source: ContextSource::Peer(peer),
                content: Arc::from("peer claim"),
                timestamp: 0,
                retrieval_method: RetrievalMethod::Structural,
                relevance: Relevance::Unscored,
            }],
            diagnostics: Default::default(),
        };
        let mut state = TuiState::new(80, 24);
        state.last_context_bundle = Some(bundle);
        assert!(
            context_taint_for_turn(&state),
            "the injected peer bundle taints"
        );
        state.context_injection_on = false;
        assert!(
            !context_taint_for_turn(&state),
            "the cached bundle is not the current turn's context while injection is off"
        );
    }
}

#[cfg(test)]
mod fit_tests {
    use super::*;

    fn message(role: MessageRole, content: String) -> Message {
        Message {
            role,
            content,
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }
    }

    fn probe() -> CompletionOptions {
        CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: String::new(),
            max_tokens: 0,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        }
    }

    #[test]
    fn history_is_trimmed_first_and_the_latest_prompt_survives_for_the_decorations() {
        let history = vec![
            message(MessageRole::User, "first".into()),
            message(MessageRole::Assistant, "x".repeat(48_000)),
            message(MessageRole::User, "latest".into()),
        ];
        let (fitted, reserve, trimmed) = fit_destination(history, &probe(), 8192, 8192, 100);
        assert!(trimmed);
        assert_eq!(reserve, 2048);
        assert_eq!(fitted.len(), 1);
        assert_eq!(fitted[0].content, "latest");
        // The surviving first user message is where the replayed decorations land.
        assert_eq!(fitted[0].role, MessageRole::User);
    }

    #[test]
    fn a_request_that_fits_is_untouched_and_decorations_are_budgeted() {
        let history = vec![message(MessageRole::User, "hi".into())];
        let (fitted, reserve, trimmed) = fit_destination(history, &probe(), 200_000, 8192, 0);
        assert_eq!((fitted.len(), reserve, trimmed), (1, 8192, false));
        let decorations = [
            Decoration::FirstUserPrefix("a".repeat(400)),
            Decoration::Images(vec![]),
        ];
        assert_eq!(
            decoration_tokens(&decorations, &Conversation::default()),
            101
        );
        assert_eq!(
            decoration_tokens(&[Decoration::Rehydrate], &Conversation::default()),
            0,
            "no persisted images, no rehydrated cost"
        );
    }
}

#[cfg(test)]
mod owned_sessions_tests {
    use super::*;
    use crate::domain::models::owned_work::LineageSet;
    use crate::domain::models::{AgentId, CapabilityToken, TabManager};

    fn grant() -> Option<CapabilityToken> {
        Some(CapabilityToken::r1_root(AgentId::root()))
    }

    fn cell(origin: &WorkOrigin) -> &std::sync::Arc<std::sync::OnceLock<LineageSet>> {
        match origin {
            WorkOrigin::Operator(cell) => cell,
            WorkOrigin::Result(_) => panic!("the host mints only operator origins"),
        }
    }

    #[test]
    fn an_operator_turn_seeds_one_cell_that_a_retry_and_an_approval_reuse() {
        let root = CancellationToken::new();
        let mut sessions = OwnedSessions::new(grant());
        let first = sessions
            .scope_for(0, "conv", true, true, &root)
            .expect("a writable tab with a grant");
        cell(&first.origin)
            .set(LineageSet::seed(2))
            .expect("the launch seeds the cell once");
        let retry = sessions
            .scope_for(0, "conv", true, false, &root)
            .expect("retry");
        let approval = sessions
            .scope_for(0, "conv", true, false, &root)
            .expect("approval");
        assert!(Arc::ptr_eq(cell(&first.origin), cell(&retry.origin)));
        assert!(Arc::ptr_eq(cell(&first.origin), cell(&approval.origin)));
        assert_eq!(
            first.owner, retry.owner,
            "one session across the turn's restarts"
        );

        let next = sessions
            .scope_for(0, "conv", true, true, &root)
            .expect("next message");
        assert!(
            !Arc::ptr_eq(cell(&first.origin), cell(&next.origin)),
            "a new operator message starts a fresh lineage"
        );
        assert!(cell(&next.origin).get().is_none());
    }

    #[test]
    fn a_start_with_no_operator_turn_behind_it_describes_nothing() {
        let root = CancellationToken::new();
        let mut sessions = OwnedSessions::new(grant());
        assert!(sessions.scope_for(0, "conv", true, false, &root).is_none());
        assert!(sessions.origin_of("conv").is_none());
        assert!(
            sessions.scope_for(1, "conv", false, true, &root).is_none(),
            "a read-only tab"
        );
        assert!(
            OwnedSessions::new(None)
                .scope_for(0, "conv", true, true, &root)
                .is_none(),
            "a host with no delegation grant"
        );
    }

    #[tokio::test]
    async fn a_replaced_conversation_ends_its_session_and_a_turn_end_does_not() {
        let root = CancellationToken::new();
        let tabs = TabManager::new(root.clone());
        let tab = tabs.active_tab_id();
        let conversation = tabs.active_tab().conversation.id.clone();
        let mut sessions = OwnedSessions::new(grant());
        let scope = sessions
            .scope_for(tab, &conversation, true, true, &root)
            .expect("scope");

        sessions
            .reconcile(&tabs, (tab, &conversation), || None)
            .await;
        assert!(
            !scope.session_cancel.is_cancelled(),
            "the same conversation lives on"
        );

        sessions
            .reconcile(&tabs, (tab, "another-conversation"), || None)
            .await;
        assert!(scope.session_cancel.is_cancelled());
        assert!(sessions.origin_of(&conversation).is_none());
        let fresh = sessions
            .scope_for(tab, "another-conversation", true, true, &root)
            .expect("the replacement opens its own session");
        assert_ne!(fresh.owner.incarnation, scope.owner.incarnation);
        assert!(!fresh.session_cancel.is_cancelled());
    }

    #[test]
    fn a_seeded_operator_origin_ends_with_its_turn_and_a_late_start_gets_no_facts() {
        let root = CancellationToken::new();
        let mut sessions = OwnedSessions::new(grant());
        let first = sessions
            .scope_for(0, "conv", true, true, &root)
            .expect("operator turn");

        sessions.turn_ended("conv");
        assert!(
            sessions.scope_for(0, "conv", true, false, &root).is_some(),
            "an origin nothing seeded stays for a retry that may still use it"
        );

        cell(&first.origin)
            .set(LineageSet::seed(2))
            .expect("a launch seeds the cell");
        sessions.turn_ended("conv");
        assert!(
            sessions.origin_of("conv").is_none(),
            "a seeded origin ends with its turn"
        );
        assert!(
            sessions.scope_for(0, "conv", true, false, &root).is_none(),
            "a host-started turn after it can neither reuse nor reseed a lineage"
        );
    }

    #[test]
    fn a_wake_turn_runs_result_driven_under_the_lineage_of_its_group_and_ends_the_operator_origin()
    {
        let root = CancellationToken::new();
        let mut sessions = OwnedSessions::new(grant());
        let operator = sessions
            .scope_for(0, "conv", true, true, &root)
            .expect("operator turn");

        let lineage = LineageSet::seed(1);
        let wake = sessions
            .wake_scope(0, "conv", Some(lineage.clone()))
            .expect("the tab has a session");
        assert_eq!(
            wake.owner, operator.owner,
            "the same session owns the woken turn"
        );
        match &wake.origin {
            WorkOrigin::Result(Some(carried)) => {
                assert_eq!(carried.remaining(), lineage.remaining())
            }
            other => panic!("a wake is result-driven with its group's lineage, got {other:?}"),
        }
        assert!(sessions.origin_of("conv").is_none());
        assert!(
            sessions.wake_scope(0, "another", None).is_none(),
            "a wake for a conversation the session was not opened for gets no facts"
        );
        let unknown = sessions.wake_scope(0, "conv", None).expect("session");
        assert!(matches!(unknown.origin, WorkOrigin::Result(None)));
    }

    #[tokio::test]
    async fn closing_the_application_ends_every_session() {
        let root = CancellationToken::new();
        let mut sessions = OwnedSessions::new(grant());
        let one = sessions.scope_for(0, "a", true, true, &root).expect("a");
        let two = sessions.scope_for(1, "b", true, true, &root).expect("b");
        sessions.close_all(|| None).await;
        assert!(one.session_cancel.is_cancelled() && two.session_cancel.is_cancelled());
    }
}
