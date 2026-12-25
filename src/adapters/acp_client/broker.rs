//! The local authority broker of one external ACP attempt (Story 24.5, ADR-24-5-01 decision 4).
//!
//! The peer is untrusted and its OS process cannot touch the spoke's brokered workspace, so
//! every effect it can have is a request this broker answers *with host authority*:
//!
//! * **Permission** is its own request. The presented operation is mapped conservatively to a
//!   local tool (read, write, command); an operation that cannot be verified, names a path the
//!   local security policy refuses or a blocked command, or needs a capability the profile did
//!   not grant never reaches the operator and is answered with a refusal. Otherwise the local
//!   approval runtime decides, bound to this attempt, this session and this pending request.
//!   Only a one-use `AllowOnce` option is ever returned (never `AllowAlways`); a cancellation,
//!   an unknown option, a denial, a missing approval route, a timeout, a revocation or a
//!   closed attempt answers with a refusal or the cancelled outcome, never a grant. The
//!   answer grants nothing by itself: an actual file or terminal request below runs the full
//!   local pipeline again, at the time of the action.
//! * **Files** go through the spoke's own scheduler (approval rules, hooks, the confined
//!   worker rooted at the spoke's own checkout). Reads return the selected text of the same
//!   authorized read (one-based start line, line limit), never the numbered display form;
//!   a refused read discloses no content and a refused write changes nothing.
//! * **Terminals** run as the local `Bash` tool (approval, sandbox, clean environment,
//!   deadline) under a bounded per-attempt handle. Handles are opaque, owned by the creating
//!   attempt and checked against it on every use; a foreign or released handle does nothing.
//!   Every terminal is stopped when the attempt closes, whether or not the peer released it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol as acp;
use async_trait::async_trait;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use super::driver::Broker;
use super::registry::Grants;
use crate::domain::models::tool_call::{ApprovalSource, ToolCall, ToolCallRequest};
use crate::domain::models::{
    AgentId, ApprovalOutcome, CapabilityFlag, CapabilityToken, FileOperation, ProvenanceTag,
    ToolPolicy, ToolRisk,
};
use crate::domain::ports::{AuthorityProvider, SecurityPort};
use crate::domain::services::approval_runtime::{ApprovalRuntime, CancelReason};
use crate::domain::services::tool_scheduler::ToolScheduler;

/// The most a file read returns (the frame limit's order of magnitude), and the default and
/// ceiling of a terminal's retained output.
pub const MAX_READ_BYTES: usize = 1 << 20;
pub const DEFAULT_TERMINAL_OUTPUT: usize = 16 * 1024;
pub const MAX_TERMINAL_OUTPUT: usize = 256 * 1024;
/// The most terminals one attempt may hold at once.
pub const MAX_TERMINALS: usize = 8;
/// How long an operator decision may stay pending before it is a refusal.
pub const DEFAULT_APPROVAL_WAIT: Duration = Duration::from_secs(300);

/// Who an attempt is, as the host knows it. Never taken from the peer.
#[derive(Clone, Debug)]
pub struct AttemptIdentity {
    /// The spoke's agent id (the node in the team).
    pub agent_id: AgentId,
    /// Where every approval of this attempt is raised and cancelled from.
    pub source: ApprovalSource,
}

fn refused() -> acp::Error {
    acp::Error::invalid_params().data("refused by the local authority")
}

/// One terminal of one attempt.
struct Terminal {
    owner: String,
    stop: CancellationToken,
    done: Arc<Notify>,
    state: Arc<parking_lot::Mutex<TerminalState>>,
    limit: usize,
}

#[derive(Default)]
struct TerminalState {
    finished: bool,
    /// The command's process group could not be proved empty.
    unproved: bool,
    killed: bool,
    success: bool,
    output: String,
    truncated: bool,
}

/// The shared table of live terminals. A handle is an unguessable opaque id plus its owner:
/// every lookup checks the owner, so a sibling attempt that learned an id still reaches
/// nothing.
#[derive(Default)]
pub struct TerminalRegistry {
    terminals: parking_lot::Mutex<HashMap<String, Terminal>>,
}

impl TerminalRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Terminals currently held by `owner` (a test and cleanup seam).
    pub fn held_by(&self, owner: &str) -> usize {
        self.terminals
            .lock()
            .values()
            .filter(|terminal| terminal.owner == owner)
            .count()
    }

    fn insert(&self, owner: &str, terminal: Terminal) -> Option<String> {
        let mut terminals = self.terminals.lock();
        if terminals.values().filter(|t| t.owner == owner).count() >= MAX_TERMINALS {
            return None;
        }
        let id = format!("term-{}", nanoid::nanoid!(24));
        terminals.insert(id.clone(), terminal);
        Some(id)
    }

    /// The handle's pieces, only for its owner.
    #[allow(clippy::type_complexity)]
    fn lookup(
        &self,
        owner: &str,
        id: &str,
    ) -> Option<(
        CancellationToken,
        Arc<Notify>,
        Arc<parking_lot::Mutex<TerminalState>>,
        usize,
    )> {
        let terminals = self.terminals.lock();
        let terminal = terminals.get(id)?;
        (terminal.owner == owner).then(|| {
            (
                terminal.stop.clone(),
                terminal.done.clone(),
                terminal.state.clone(),
                terminal.limit,
            )
        })
    }

    fn remove(&self, owner: &str, id: &str) -> bool {
        let mut terminals = self.terminals.lock();
        match terminals.get(id) {
            Some(terminal) if terminal.owner == owner => terminals.remove(id).is_some(),
            _ => false,
        }
    }

    #[allow(clippy::type_complexity)]
    fn drain_owner(
        &self,
        owner: &str,
    ) -> Vec<(
        CancellationToken,
        Arc<Notify>,
        Arc<parking_lot::Mutex<TerminalState>>,
    )> {
        let mut terminals = self.terminals.lock();
        let ids: Vec<String> = terminals
            .iter()
            .filter(|(_, terminal)| terminal.owner == owner)
            .map(|(id, _)| id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| terminals.remove(&id))
            .map(|terminal| (terminal.stop, terminal.done, terminal.state))
            .collect()
    }
}

/// What the host gives one attempt's broker.
pub struct BrokerDeps {
    pub identity: AttemptIdentity,
    pub grants: Grants,
    /// The attempt's terminal ceilings, shared with its tool set (never part of a tool call).
    pub ceilings: Arc<super::guard::TerminalCeilings>,
    /// The spoke's own checkout: the only workspace this broker serves.
    pub workspace: PathBuf,
    pub scheduler: Arc<ToolScheduler>,
    pub approval: Arc<ApprovalRuntime>,
    /// The tree that holds the attempt's node: its taint is the provenance of every call.
    pub tree: Arc<crate::infrastructure::subagent::node_tree::NodeTree>,
    pub security: Arc<dyn SecurityPort>,
    pub authority: Arc<dyn AuthorityProvider>,
    pub token: CapabilityToken,
    pub terminals: Arc<TerminalRegistry>,
    /// Cancelled by the host to end the attempt (operator, wave, deadline).
    pub cancel: CancellationToken,
    /// Bound on one pending operator decision.
    pub approval_wait: Duration,
    /// The attempt's remaining wall-clock allowance, for terminal deadlines.
    pub deadline: Duration,
    /// How long a stop of a terminal may take before it is reported unproved.
    pub release_bound: Duration,
}

pub struct LocalBroker {
    deps: BrokerDeps,
    session: parking_lot::Mutex<Option<String>>,
    closed: CancellationToken,
    /// Some terminal could not be proved stopped when the attempt closed.
    unproved: std::sync::atomic::AtomicBool,
    source: ApprovalSource,
    restriction: crate::domain::models::AgentToolRestriction,
}

impl LocalBroker {
    pub fn new(deps: BrokerDeps) -> Arc<Self> {
        let mut tools = std::collections::BTreeSet::new();
        if deps.grants.fs_read {
            tools.insert("Read".to_owned());
        }
        if deps.grants.fs_write {
            tools.insert("Write".to_owned());
        }
        if deps.grants.terminal {
            tools.insert("Bash".to_owned());
        }
        let restriction = crate::domain::models::AgentToolRestriction {
            agent_name: "acp".to_owned(),
            policy: ToolPolicy::Allowlist {
                tools: tools.clone(),
            },
            declared_items: tools,
        };
        let source = deps.identity.source.clone();
        Arc::new(Self {
            deps,
            session: parking_lot::Mutex::new(None),
            closed: CancellationToken::new(),
            unproved: std::sync::atomic::AtomicBool::new(false),
            source,
            restriction,
        })
    }

    fn owner(&self) -> &str {
        self.deps.identity.agent_id.as_str()
    }

    fn live(&self) -> bool {
        !self.closed.is_cancelled() && !self.deps.cancel.is_cancelled()
    }

    /// A callback carries exactly the session this broker serves.
    fn check_session(&self, session: &acp::SessionId) -> Result<(), acp::Error> {
        match self.session.lock().as_deref() {
            Some(bound) if bound == session.0.as_ref() => Ok(()),
            _ => Err(acp::Error::invalid_params().data("unknown session")),
        }
    }

    /// The attempt's own authority, re-read at the time of the action: a revoked, expired or
    /// narrowed token refuses it.
    async fn authorize(&self, flag: CapabilityFlag) -> Result<(), acp::Error> {
        if !self.live() {
            return Err(refused());
        }
        self.deps
            .authority
            .validate(&self.deps.token, &flag, &self.deps.identity.agent_id)
            .await
            .map_err(|_| refused())
    }

    /// Resolve a peer path against THIS spoke's workspace (never the process cwd): it must be
    /// absolute and lie inside the checkout.
    fn confined(&self, path: &Path) -> Result<String, acp::Error> {
        if !path.is_absolute() || !path.starts_with(&self.deps.workspace) {
            return Err(refused());
        }
        Ok(path.to_string_lossy().into_owned())
    }

    /// The owning node's real provenance, read at the time of the call: an operator's own turn
    /// keeps its auto approval, a tainted owner (another party's text reached it) asks.
    async fn tainted(&self) -> bool {
        self.deps
            .tree
            .is_tainted(&self.deps.identity.agent_id)
            .await
    }

    fn provenance(tainted: bool) -> ProvenanceTag {
        if tainted {
            ProvenanceTag::SelfOriginated
        } else {
            ProvenanceTag::UserOriginated
        }
    }

    /// Run one tool call through the spoke's scheduler (approval, hooks, confined worker).
    async fn run_tool(&self, tool: &str, input: serde_json::Value) -> Result<String, acp::Error> {
        let request = ToolCallRequest {
            id: format!("acp-{}", nanoid::nanoid!(16)),
            tool_name: tool.to_owned(),
            input,
        };
        let provenance = Self::provenance(self.tainted().await);
        let calls = self
            .deps
            .scheduler
            .clone()
            .schedule_with_provenance_and_restriction(
                self.source.clone(),
                vec![request],
                self.deps.cancel.child_token(),
                None,
                Some(&self.restriction),
                provenance,
                Some(crate::domain::models::turn::TurnRoute::Subagent),
            )
            .await;
        match calls.into_iter().next() {
            Some(ToolCall::Success { result, .. }) if !result.is_error => Ok(result.output),
            _ => Err(refused()),
        }
    }
}

/// The local operation a permission request presents, mapped conservatively.
struct Presented {
    tool: &'static str,
    risk: ToolRisk,
    input: serde_json::Value,
    path_hint: Option<String>,
}

fn presented(
    fields: &acp::ToolCallUpdateFields,
    grants: Grants,
    workspace: &Path,
    security: &dyn SecurityPort,
) -> Option<Presented> {
    use acp::ToolKind as K;
    let first_location = || {
        fields
            .locations
            .as_ref()
            .and_then(|locations| locations.first())
            .map(|location| location.path.clone())
    };
    let confined = |path: &Path, op: FileOperation| {
        path.is_absolute()
            && path.starts_with(workspace)
            && security.check_workspace_access(path, op).is_ok()
    };
    match fields.kind? {
        K::Read | K::Search if grants.fs_read => {
            let path = first_location()?;
            confined(&path, FileOperation::Read).then(|| Presented {
                tool: "Read",
                risk: ToolRisk::Safe,
                input: serde_json::json!({ "file_path": path }),
                path_hint: Some(path.to_string_lossy().into_owned()),
            })
        }
        K::Edit | K::Delete | K::Move if grants.fs_write => {
            let path = first_location()?;
            confined(&path, FileOperation::Write).then(|| Presented {
                tool: "Write",
                risk: ToolRisk::Standard,
                input: serde_json::json!({ "file_path": path }),
                path_hint: Some(path.to_string_lossy().into_owned()),
            })
        }
        K::Execute if grants.terminal => {
            let command = fields
                .raw_input
                .as_ref()?
                .get("command")?
                .as_str()?
                .to_owned();
            security.check_blocklist(&command).ok()?;
            Some(Presented {
                tool: "Bash",
                risk: ToolRisk::Elevated,
                input: serde_json::json!({ "command": command }),
                path_hint: None,
            })
        }
        _ => None,
    }
}

fn option_of(
    options: &[acp::PermissionOption],
    kind: acp::PermissionOptionKind,
) -> Option<acp::PermissionOptionId> {
    options
        .iter()
        .find(|option| option.kind == kind)
        .map(|option| option.option_id.clone())
}

fn selected(id: Option<acp::PermissionOptionId>) -> acp::RequestPermissionOutcome {
    match id {
        Some(option_id) => {
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(option_id))
        }
        None => acp::RequestPermissionOutcome::Cancelled,
    }
}

#[async_trait]
impl Broker for LocalBroker {
    async fn request_permission(
        &self,
        request: acp::RequestPermissionRequest,
    ) -> Result<acp::RequestPermissionResponse, acp::Error> {
        self.check_session(&request.session_id)?;
        let respond = |outcome| Ok(acp::RequestPermissionResponse::new(outcome));
        let allow = option_of(&request.options, acp::PermissionOptionKind::AllowOnce);
        let reject = option_of(&request.options, acp::PermissionOptionKind::RejectOnce);
        if !self.live() {
            return respond(acp::RequestPermissionOutcome::Cancelled);
        }
        // An operation that cannot be verified, or that local policy refuses outright, never
        // reaches the operator and is never granted.
        let Some(presented) = presented(
            &request.tool_call.fields,
            self.deps.grants,
            &self.deps.workspace,
            self.deps.security.as_ref(),
        ) else {
            return respond(selected(reject));
        };
        let tainted = self.tainted().await;
        let (_id, decision) = self
            .deps
            .approval
            .request_tainted(
                self.source.clone(),
                presented.tool.to_owned(),
                presented.input,
                presented.risk,
                None,
                presented.path_hint.as_deref(),
                tainted,
            )
            .await;
        let resolved = tokio::select! {
            biased;
            _ = self.closed.cancelled() => None,
            _ = self.deps.cancel.cancelled() => None,
            _ = tokio::time::sleep(self.deps.approval_wait) => None,
            resolved = decision => resolved.ok(),
        };
        // Authority is read again now: an approval given before a revocation grants nothing.
        let still_authorized = match presented.tool {
            "Read" => self.authorize(CapabilityFlag::ReadFs).await.is_ok(),
            "Write" => self.authorize(CapabilityFlag::WriteFs).await.is_ok(),
            _ => self.authorize(CapabilityFlag::WriteFs).await.is_ok(),
        };
        let Some(resolved) = resolved else {
            self.deps
                .approval
                .cancel_by_source(&self.source, CancelReason::SourceAborted)
                .await;
            return respond(acp::RequestPermissionOutcome::Cancelled);
        };
        if !still_authorized {
            return respond(acp::RequestPermissionOutcome::Cancelled);
        }
        match resolved.outcome {
            // Every allowing outcome is mapped to the one-use option: no persistent grant is
            // ever returned to the peer.
            ApprovalOutcome::Once
            | ApprovalOutcome::AlwaysTool { .. }
            | ApprovalOutcome::AlwaysServer { .. }
            | ApprovalOutcome::AlwaysAndSave { .. } => respond(selected(allow)),
            ApprovalOutcome::Reject { .. } => respond(selected(reject)),
            ApprovalOutcome::Cancel => respond(acp::RequestPermissionOutcome::Cancelled),
        }
    }

    async fn read_text_file(
        &self,
        request: acp::ReadTextFileRequest,
    ) -> Result<acp::ReadTextFileResponse, acp::Error> {
        self.check_session(&request.session_id)?;
        if !self.deps.grants.fs_read {
            return Err(acp::Error::method_not_found());
        }
        self.authorize(CapabilityFlag::ReadFs).await?;
        let file_path = self.confined(&request.path)?;
        // ACP lines are one-based; the tool's offset is zero-based. `raw_text` asks the same
        // authorized read for the selected text itself, not the numbered display form.
        let offset = u64::from(request.line.unwrap_or(1).max(1)) - 1;
        let mut input = serde_json::json!({
            "file_path": file_path,
            "offset": offset,
            "raw_text": true,
        });
        // No limit asked: the whole file (an oversized selection is an explicit error).
        if let Some(limit) = request.limit {
            input["limit"] = serde_json::json!(limit);
        }
        let content = self.run_tool("Read", input).await?;
        if content.len() > MAX_READ_BYTES {
            return Err(acp::Error::invalid_params().data("the selected text is too large"));
        }
        // The decision above was taken for a live attempt; it may have ended while waiting.
        if !self.live() {
            return Err(refused());
        }
        Ok(acp::ReadTextFileResponse::new(content))
    }

    async fn write_text_file(
        &self,
        request: acp::WriteTextFileRequest,
    ) -> Result<acp::WriteTextFileResponse, acp::Error> {
        self.check_session(&request.session_id)?;
        if !self.deps.grants.fs_write {
            return Err(acp::Error::method_not_found());
        }
        self.authorize(CapabilityFlag::WriteFs).await?;
        let file_path = self.confined(&request.path)?;
        self.run_tool(
            "Write",
            serde_json::json!({ "file_path": file_path, "content": request.content }),
        )
        .await?;
        Ok(acp::WriteTextFileResponse::new())
    }

    async fn create_terminal(
        &self,
        request: acp::CreateTerminalRequest,
    ) -> Result<acp::CreateTerminalResponse, acp::Error> {
        self.check_session(&request.session_id)?;
        if !self.deps.grants.terminal {
            return Err(acp::Error::method_not_found());
        }
        // A terminal is a command in the spoke's checkout: it needs the same live authority
        // as a write.
        self.authorize(CapabilityFlag::WriteFs).await?;
        // The command runs in the spoke's checkout with the local clean environment: a peer
        // cannot choose another directory or inject variables.
        if !request.env.is_empty()
            || request
                .cwd
                .as_deref()
                .is_some_and(|cwd| cwd != self.deps.workspace)
        {
            return Err(refused());
        }
        let mut words = Vec::with_capacity(request.args.len() + 1);
        words.push(request.command.clone());
        words.extend(request.args.iter().cloned());
        let command = shell_words::join(words);
        if self.deps.security.check_blocklist(&command).is_err() {
            return Err(refused());
        }
        let limit = usize::try_from(request.output_byte_limit.unwrap_or(0))
            .ok()
            .filter(|limit| *limit > 0)
            .unwrap_or(DEFAULT_TERMINAL_OUTPUT)
            .min(MAX_TERMINAL_OUTPUT);
        let stop = self.deps.cancel.child_token();
        let done = Arc::new(Notify::new());
        let state = Arc::new(parking_lot::Mutex::new(TerminalState::default()));
        let terminal_id = self
            .deps
            .terminals
            .insert(
                self.owner(),
                Terminal {
                    owner: self.owner().to_owned(),
                    stop: stop.clone(),
                    done: done.clone(),
                    state: state.clone(),
                    limit,
                },
            )
            .ok_or_else(|| acp::Error::invalid_params().data("too many terminals"))?;

        // The call id is the handle of this one run; its transitions tell `create` whether
        // the local pipeline admitted it (executing) or refused it (denied before exec).
        let call_id = format!("acp-term-{}", nanoid::nanoid!(16));
        // The command's ceilings reach the tool set through the host's own table, keyed by
        // this call; the output bound leaves room to detect truncation.
        self.deps.ceilings.register(&call_id, limit + 4);
        let mut transitions = self.deps.scheduler.subscribe();
        let timeout_ms = u64::try_from(self.deps.deadline.as_millis())
            .unwrap_or(u64::MAX)
            .clamp(1_000, 600_000);
        let batch = vec![ToolCallRequest {
            id: call_id.clone(),
            tool_name: "Bash".to_owned(),
            input: serde_json::json!({
                "command": command,
                "timeout": timeout_ms,
            }),
        }];
        let scheduler = self.deps.scheduler.clone();
        let source = self.source.clone();
        let restriction = self.restriction.clone();
        let (admitted_tx, admitted_rx) = tokio::sync::oneshot::channel::<bool>();
        let run_state = state.clone();
        let run_done = done.clone();
        let run_stop = stop.clone();
        let events = crate::domain::ports::work_events();
        let provenance = Self::provenance(self.tainted().await);
        let terminal_run = async move {
            let calls = scheduler
                .schedule_with_provenance_and_restriction(
                    source,
                    batch,
                    run_stop.clone(),
                    None,
                    Some(&restriction),
                    provenance,
                    Some(crate::domain::models::turn::TurnRoute::Subagent),
                )
                .await;
            let mut state = run_state.lock();
            let ran = match calls.into_iter().next() {
                Some(ToolCall::Success { result, .. }) => {
                    state.success = !result.is_error;
                    let mut output = result.output;
                    if output.len() > limit {
                        // Truncate from the beginning, at a character boundary.
                        let mut cut = output.len() - limit;
                        while !output.is_char_boundary(cut) {
                            cut += 1;
                        }
                        output.drain(..cut);
                        state.truncated = true;
                    }
                    state.output = output;
                    true
                }
                Some(ToolCall::Error { ref error, .. })
                    if error.contains(crate::domain::ports::CONTAINMENT_UNPROVED) =>
                {
                    state.unproved = true;
                    false
                }
                _ => false,
            };
            state.killed = run_stop.is_cancelled();
            state.finished = true;
            drop(state);
            let _ = admitted_tx.send(ran);
            run_done.notify_waiters();
        };
        // The terminal runs on its own task: it carries the attempt's recorder with it.
        match events {
            Some(events) => {
                tokio::spawn(crate::domain::ports::WORK_EVENTS.scope(events, terminal_run));
            }
            None => {
                tokio::spawn(terminal_run);
            }
        }

        let admitted = tokio::time::timeout(self.deps.approval_wait, async {
            loop {
                match transitions.recv().await {
                    Ok(transition) if transition.call.id() == call_id => match transition.call {
                        ToolCall::Executing { .. } => return true,
                        ToolCall::Error { .. } | ToolCall::Cancelled { .. } => return false,
                        _ => {}
                    },
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
                }
            }
        })
        .await
        .unwrap_or(false);
        if !admitted {
            // Denied, cancelled or never approved: nothing runs and no handle survives.
            stop.cancel();
            self.deps.terminals.remove(self.owner(), &terminal_id);
            let _ = admitted_rx.await;
            // The call will never execute: its ceiling entry goes with it.
            self.deps.ceilings.forget(&call_id);
            return Err(refused());
        }
        Ok(acp::CreateTerminalResponse::new(terminal_id))
    }

    async fn terminal_output(
        &self,
        request: acp::TerminalOutputRequest,
    ) -> Result<acp::TerminalOutputResponse, acp::Error> {
        self.check_session(&request.session_id)?;
        // Captured output is disclosed only to a live attempt whose grant still stands
        // (kill and release stay possible after a revocation: they only end things).
        self.authorize(CapabilityFlag::WriteFs).await?;
        let (_, _, state, _) = self
            .deps
            .terminals
            .lookup(self.owner(), request.terminal_id.0.as_ref())
            .ok_or_else(refused)?;
        let state = state.lock();
        let mut response = acp::TerminalOutputResponse::new(state.output.clone(), state.truncated);
        if state.finished {
            response.exit_status = Some(exit_status(&state));
        }
        Ok(response)
    }

    async fn release_terminal(
        &self,
        request: acp::ReleaseTerminalRequest,
    ) -> Result<acp::ReleaseTerminalResponse, acp::Error> {
        self.check_session(&request.session_id)?;
        let id = request.terminal_id.0.as_ref();
        let (stop, done, state, _) = self
            .deps
            .terminals
            .lookup(self.owner(), id)
            .ok_or_else(refused)?;
        stop.cancel();
        // The handle is dropped only once the run is proved finished: a command that could not
        // be stopped keeps its handle (and the attempt's close keeps trying).
        if !finished(&done, &state, self.deps.release_bound).await || state.lock().unproved {
            return Err(acp::Error::internal_error().data("the terminal could not be stopped"));
        }
        self.deps.terminals.remove(self.owner(), id);
        Ok(acp::ReleaseTerminalResponse::new())
    }

    async fn wait_for_terminal_exit(
        &self,
        request: acp::WaitForTerminalExitRequest,
    ) -> Result<acp::WaitForTerminalExitResponse, acp::Error> {
        self.check_session(&request.session_id)?;
        let (_, done, state, _) = self
            .deps
            .terminals
            .lookup(self.owner(), request.terminal_id.0.as_ref())
            .ok_or_else(refused)?;
        loop {
            let notified = done.notified();
            tokio::pin!(notified);
            // Registered before the state is read: a finish between the two is not lost.
            notified.as_mut().enable();
            {
                let state = state.lock();
                if state.finished {
                    return Ok(acp::WaitForTerminalExitResponse::new(exit_status(&state)));
                }
            }
            tokio::select! {
                biased;
                _ = self.closed.cancelled() => return Err(refused()),
                _ = &mut notified => {}
            }
        }
    }

    async fn kill_terminal(
        &self,
        request: acp::KillTerminalRequest,
    ) -> Result<acp::KillTerminalResponse, acp::Error> {
        self.check_session(&request.session_id)?;
        let (stop, ..) = self
            .deps
            .terminals
            .lookup(self.owner(), request.terminal_id.0.as_ref())
            .ok_or_else(refused)?;
        stop.cancel();
        Ok(acp::KillTerminalResponse::new())
    }

    fn bind_session(&self, session: &str) {
        let mut bound = self.session.lock();
        if bound.is_none() {
            *bound = Some(session.to_owned());
        }
    }

    async fn close(&self) -> bool {
        let first = !self.closed.is_cancelled();
        self.closed.cancel();
        // Pending decisions of this attempt are settled as cancelled: a late reply finds no
        // record and grants nothing.
        self.deps
            .approval
            .cancel_by_source(&self.source, CancelReason::SourceAborted)
            .await;
        self.deps.ceilings.clear();
        let owned = self.deps.terminals.drain_owner(self.owner());
        for (stop, _, _) in &owned {
            stop.cancel();
        }
        if first {
            for (_, done, state) in owned {
                let stopped = finished(&done, &state, self.deps.release_bound).await
                    && !state.lock().unproved;
                if !stopped {
                    self.unproved
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        }
        !self.unproved.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// Wait (bounded) until a terminal's run has finished.
async fn finished(
    done: &Notify,
    state: &parking_lot::Mutex<TerminalState>,
    bound: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + bound;
    loop {
        let notified = done.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if state.lock().finished {
            return true;
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return state.lock().finished;
        }
    }
}

fn exit_status(state: &TerminalState) -> acp::TerminalExitStatus {
    let mut status = acp::TerminalExitStatus::new();
    if state.killed {
        status.signal = Some("SIGKILL".to_owned());
    } else if state.success {
        status.exit_code = Some(0);
    }
    // A non-zero exit is reported without a code: the local command tool reports only
    // whether it succeeded.
    status
}
