//! The hub's agent and Adapters sources and effects (Story 21.7 7-C): the subagent roster the
//! Agents tab and the agent window follow, the one pause/resume op, the kill confirmation and
//! the Adapters snapshot. The event loop only calls these; every rule lives here so a test
//! drives the same function the loop does.
//!
//! The roster is event-driven, never polled: `refresh_roster` runs on the subagent
//! `CapabilityEvent`s the loop already handles (and when a surface opens), and every refresh
//! rebuilds the tab's rows and refreshes an open agent window from the same cache.

use std::sync::Arc;
#[cfg(feature = "session-visit")]
use tokio_util::sync::CancellationToken;

use crate::adapters::tui::decision_queue;
use crate::adapters::tui::mission_control::agents;
use crate::adapters::tui::notifications::{self, NoticeSource};
#[cfg(feature = "session-visit")]
use crate::adapters::tui::session_visit;
use crate::adapters::tui::state::TuiState;
use crate::adapters::tui::widgets::agent_panel;
#[cfg(feature = "local-engage")]
use crate::adapters::tui::{agent_engagement, agent_window, presentation};
use crate::domain::models::subagent_view::AgentRowView;
use crate::domain::models::{AgentId, NodeState, Op};
#[cfg(feature = "session-visit")]
use crate::domain::models::{
    Conversation, MessageRole, Turn, TurnPart, conversation::HistorySource,
    orchestration_room::MainVisitKey, worker_report,
};
#[cfg(feature = "local-engage")]
use crate::domain::models::{CorrelationId, OwnershipKind, tab::TabState};
use crate::infrastructure::runtime::agent_core::AgentCore;
use crate::infrastructure::runtime::app_state::AppState;
#[cfg(feature = "session-visit")]
use crate::infrastructure::subagent::session_history::{SessionHistory, VisitRead, hash_body};
#[cfg(feature = "local-engage")]
use crate::infrastructure::subagent::session_history::{VisitBacking, VisitError};
#[cfg(feature = "local-engage")]
use crate::infrastructure::subagent::{
    LocalEngageCommand, LocalEngageRefusal, LocalEngageReply, LocalEngageStatus, LocalEngageTarget,
    NodeHandle,
};
use crate::infrastructure::subagent::{NodeTree, SubagentSpool};

/// The warning a mutation on a read-only (subagent output) tab gets.
pub const READ_ONLY: &str = "This tab shows subagent output and is read-only. Switch to a conversation tab to make changes.";

/// Bytes of an agent's spool the cache keeps (a transcript is its tail).
const TAIL_READ_BYTES: usize = crate::adapters::tui::agent_window::TAIL_BYTES;

pub fn get_subagent_provider(
    agent_core: &AgentCore,
) -> Option<Arc<crate::adapters::subagent::SubagentProvider>> {
    let tools_arc = agent_core.tools.load_full();
    let any_ref: &dyn std::any::Any = (*tools_arc).as_any();
    let composite = any_ref
        .downcast_ref::<crate::adapters::composite_toolset_adapter::CompositeToolsetAdapter>()?;
    composite.subagent_provider().cloned()
}

#[cfg(feature = "session-visit")]
pub(super) fn session_history(agent_core: &AgentCore) -> Option<Arc<SessionHistory>> {
    get_subagent_provider(agent_core)?
        .session_history()
        .cloned()
}

/// Remove the authenticated handoff while preserving the literal task result.
/// Only one canonical result in an admitted local Main turn may claim its link.
#[cfg(feature = "session-visit")]
pub(super) async fn commit_turn_reports(
    agent_core: &AgentCore,
    conversation: &Conversation,
    local_allowed: bool,
    turn: &mut Turn,
) {
    if turn.role != MessageRole::Assistant {
        return;
    }
    let local = local_allowed && turn.history_source == HistorySource::Local;
    let part_id = |part: &TurnPart| match part {
        TurnPart::Prose { id, .. }
        | TurnPart::ToolInvocation { id, .. }
        | TurnPart::ToolResult { id, .. }
        | TurnPart::Reasoning { id, .. }
        | TurnPart::ProviderReplay { id, .. } => *id,
    };
    for index in 0..turn.parts.len() {
        let TurnPart::ToolResult { id, refs, output } = &turn.parts[index] else {
            continue;
        };
        let Some((_, literal, link)) = worker_report::split_committed(&output.content) else {
            continue;
        };
        let (id, refs) = (*id, *refs);
        let mut parents = turn.parts.iter().filter(|part| part_id(part) == refs);
        let unique = matches!(parents.next(), Some(TurnPart::ToolInvocation { tool, .. }) if tool == "task")
            && parents.next().is_none()
            && turn.parts.iter().filter(|part| {
                part_id(part) == id
                    || matches!(part, TurnPart::ToolResult { refs: parent, .. } if *parent == refs)
            }).count() == 1
            && !conversation.turns.iter().any(|committed| committed.id == turn.id);
        let key = (local && unique && !output.is_error && link.is_some()).then(|| MainVisitKey {
            conversation_id: conversation.id.clone(),
            turn_id: turn.id.clone(),
            invocation: refs,
            result: id,
            revision: hash_body(literal),
        });
        let prefix_len = output.content.len() - literal.len();
        if let TurnPart::ToolResult { output, .. } = &mut turn.parts[index] {
            drop(output.content.drain(..prefix_len));
        }
        let Some((key, link)) = key.zip(link) else {
            continue;
        };
        let Some(history) = session_history(agent_core) else {
            continue;
        };
        match history.commit_link(key, link.into_attempt()).await {
            Ok(report) => {
                if let Some(deadline) = report.expires_at_ms {
                    turn.visit_deadlines.insert(id, deadline);
                }
            }
            Err(error) => {
                tracing::debug!(%error, "exact session visit link was not committed");
            }
        }
    }
}

/// Restore availability only from authorized host metadata, never report bodies.
#[cfg(feature = "session-visit")]
pub(super) async fn load_visit_deadlines(
    agent_core: &AgentCore,
    conversation: &mut Conversation,
    local_allowed: bool,
) {
    if conversation.turns.is_empty() {
        return;
    }
    if local_allowed && let Some(history) = session_history(agent_core) {
        history
            .load_visit_deadlines(conversation, local_allowed)
            .await;
    } else {
        for turn in &mut conversation.turns {
            turn.visit_deadlines.clear();
        }
    }
}

#[cfg(feature = "session-visit")]
pub(super) fn visit_unavailable(state: &mut TuiState, read: VisitRead) {
    let message = match read {
        VisitRead::Missing => "No readable retained session for this exact source.",
        VisitRead::Denied => "Session Visit is not allowed for this source.",
        VisitRead::Expired => "The retained session for this exact source expired.",
        VisitRead::Changed => "The exact Session Visit source changed.",
        VisitRead::Available(_) | VisitRead::Partial(_) => return,
    };
    notifications::warning(state, NoticeSource::Session, message);
}

/// Check live host authority at every async transition and explicit reader effect.
/// Revocation also scrubs a reader covered by another surface.
#[cfg(feature = "session-visit")]
pub(super) fn session_visit_access_allowed(
    state: &mut TuiState,
    local_allowed: bool,
    session_cancel: &CancellationToken,
) -> bool {
    if local_allowed && !session_cancel.is_cancelled() {
        return true;
    }
    session_visit::refresh_visit(state, VisitRead::Denied);
    false
}

/// Recheck source and metadata before every paint and key, including covered
/// readers. Copy and search use this checked lease; explicit opens resolve anew.
#[cfg(feature = "session-visit")]
pub(super) fn reauthorize_session_visit(
    state: &mut TuiState,
    agent_core: &AgentCore,
    conversation: &Conversation,
    local_allowed: bool,
) {
    reauthorize_with(
        state,
        session_history(agent_core).as_deref(),
        conversation,
        local_allowed,
    );
}

/// The recheck against an explicit history: the loop passes the agent core's, the
/// conformance witness the one it seeded.
#[cfg(feature = "session-visit")]
pub fn reauthorize_with(
    state: &mut TuiState,
    history: Option<&SessionHistory>,
    conversation: &Conversation,
    local_allowed: bool,
) {
    let Some(cursor) = session_visit::visit_cursor(state) else {
        return;
    };
    let failure = match history {
        Some(history) => history
            .check_source(&cursor.key, conversation, local_allowed)
            .or_else(|| {
                cursor.backing.as_ref().and_then(|backing| {
                    SessionHistory::check_expiry(cursor.expires_at_ms)
                        .or_else(|| SessionHistory::check_backing(backing))
                })
            }),
        None => Some(VisitRead::Denied),
    };
    if let Some(failure) = failure {
        session_visit::refresh_visit(state, failure);
    }
}

/// Retention expires even while the reader is idle, without reading bodies.
#[cfg(feature = "session-visit")]
pub(super) fn expire_session_visit(state: &mut TuiState) {
    let expired = session_visit::visit_cursor(state)
        .filter(|cursor| cursor.backing.is_some())
        .and_then(|cursor| SessionHistory::check_expiry(cursor.expires_at_ms));
    if let Some(expired) = expired {
        session_visit::refresh_visit(state, expired);
    }
}

/// Why the open agent window is not a local, writable engagement source right now.
#[cfg(feature = "local-engage")]
fn local_engagement_agent<'a>(
    state: &'a TuiState,
    app: &AppState,
    tab: &TabState,
) -> Result<&'a AgentId, &'static str> {
    if !agent_window::is_top(state) || presentation::too_small(state) {
        return Err("Agent window is not active");
    }
    if tab.read_only || app.session_cancel.is_cancelled() {
        return Err("This tab is not the local writer");
    }
    if tab.id != state.active_tab_id {
        return Err("Active tab changed");
    }
    state
        .agent_window
        .as_ref()
        .filter(|window| window.agent_id.is_local())
        .map(|window| &window.agent_id)
        .ok_or("Exact local attempt unavailable")
}

#[cfg(feature = "local-engage")]
async fn local_attempt_admission(
    history: &SessionHistory,
    tree: &NodeTree,
    target: &LocalEngageTarget,
) -> Result<(), &'static str> {
    let unavailable = "Exact local attempt unavailable";
    let node = tree
        .delivery_target(&target.attempt)
        .await
        .ok_or(unavailable)?;
    if node.ownership != OwnershipKind::Owned || node.awaiting_resume {
        return Err(unavailable);
    }
    match node.state {
        NodeState::Cancelled => return Err("Attempt was cancelled"),
        NodeState::Suspended => return Err("Attempt is suspended"),
        status if status.is_terminal() => return Err("Attempt is terminal"),
        NodeState::Running => {}
        _ => return Err("Attempt is not running"),
    }
    match node.handle {
        NodeHandle::Local { cancel_token, .. } if cancel_token.is_cancelled() => {
            return Err("Attempt was cancelled");
        }
        NodeHandle::Local { command_tx, .. }
            if !command_tx.is_closed() && history.engage_live(target) => {}
        _ => return Err(unavailable),
    }
    Ok(())
}

/// Runtime-local view cache; authority stays with the current tab, history and registry.
#[cfg(feature = "local-engage")]
#[derive(Default)]
pub(super) struct LocalEngagementView {
    target: Option<LocalEngageTarget>,
    reply: Option<EngagementReplyBacking>,
}

#[cfg(feature = "local-engage")]
struct EngagementReplyBacking {
    correlation: CorrelationId,
    backing: VisitBacking,
    expires_at_ms: Option<i64>,
}

#[cfg(feature = "local-engage")]
impl LocalEngagementView {
    fn revoke(&mut self, state: &mut TuiState, reason: &'static str) {
        self.target = None;
        self.reply = None;
        agent_engagement::sync_source(state, None, Err(reason));
    }

    pub(super) async fn sync(
        &mut self,
        state: &mut TuiState,
        app: &AppState,
        tab: &TabState,
        conversation: &Conversation,
    ) {
        let agent = match local_engagement_agent(state, app, tab) {
            Ok(agent) => agent,
            Err(reason) => return self.revoke(state, reason),
        };
        let Some(provider) = get_subagent_provider(&app.agent_core) else {
            return self.revoke(state, "Local attempt registry unavailable");
        };
        let Some(history) = provider.session_history() else {
            return self.revoke(state, "Local attempt history unavailable");
        };
        // The standalone loop owns the live Stage conversation; TabState's
        // saved conversation is a snapshot used when switching tabs.
        if self
            .target
            .as_ref()
            .is_none_or(|target| target.root != conversation.id || &target.attempt != agent)
        {
            self.reply = None;
            self.target = Some(LocalEngageTarget {
                root: conversation.id.clone(),
                attempt: agent.clone(),
            });
        }
        let Some(target) = self.target.as_ref() else {
            return;
        };
        let admission = local_attempt_admission(history, provider.registry(), target).await;
        if app.session_cancel.is_cancelled() {
            return self.revoke(state, "This tab is not the local writer");
        }
        // Exact cached receipts remain readable when a child settles and then
        // terminalizes. They do not make an ended attempt writable.
        let observed_status = agent_engagement::receipt_id(state, target)
            .and_then(|correlation| history.engage_cached_status(target, correlation));
        let exact = (admission.is_ok() || history.engage_live(target) || observed_status.is_some())
            .then_some(target);
        agent_engagement::sync_source(state, exact, admission);
        let Some(status) = observed_status else {
            if let Some(reply) = self.reply.take() {
                agent_engagement::set_reply(state, target, &reply.correlation, None);
            }
            return;
        };
        let Some((_, correlation)) =
            agent_engagement::observed(state).filter(|(observed, _)| *observed == target)
        else {
            self.reply = None;
            return;
        };
        let replied = matches!(&status, LocalEngageStatus::Replied { .. });
        // Apply only to this operation. Clone the key only on a transition that
        // needs to mutate the adapter or verify a body.
        if agent_engagement::status(state) != Some(&status) {
            let correlation = correlation.clone();
            if agent_engagement::set_status(state, target, &correlation, status) {
                self.reply = None;
            }
        }
        if !replied || !agent_engagement::editing(state) {
            if let Some(reply) = self.reply.take() {
                agent_engagement::set_reply(state, target, &reply.correlation, None);
            }
            return;
        }
        // A stale backing (a later journal revision, an expiry) scrubs the text at once and
        // re-arms exactly one re-resolve below against the new revision.
        if let Some(reply) = &self.reply
            && (SessionHistory::check_expiry(reply.expires_at_ms).is_some()
                || SessionHistory::check_backing(&reply.backing).is_some())
        {
            agent_engagement::invalidate_reply(state, target, &reply.correlation);
            self.reply = None;
        }
        if !agent_engagement::needs_reply(state) {
            return;
        }
        let Some((_, correlation)) = agent_engagement::observed(state) else {
            return;
        };
        let correlation = correlation.clone();
        let read = read_reply(|| history.engage_reply_detail(target, &correlation)).await;
        if app.session_cancel.is_cancelled() {
            return self.revoke(state, "This tab is not the local writer");
        }
        match read {
            ReplyRead::Verified(reply) => {
                agent_engagement::set_reply(state, target, &correlation, Some(&reply.text));
                self.reply = Some(EngagementReplyBacking {
                    correlation,
                    backing: reply.backing,
                    expires_at_ms: reply.expires_at_ms,
                });
            }
            ReplyRead::Changed => {
                agent_engagement::set_reply_changed(state, target, &correlation);
                self.reply = None;
            }
            ReplyRead::Unavailable => {
                agent_engagement::set_reply(state, target, &correlation, None);
                self.reply = None;
            }
        }
    }
}

/// Reads of a settled reply tried while the journal keeps changing under them.
#[cfg(feature = "local-engage")]
const REPLY_READ_ATTEMPTS: usize = 3;

/// What a bounded read of a settled reply produced.
#[cfg(feature = "local-engage")]
#[derive(Debug)]
enum ReplyRead {
    /// The text with a backing that was still current when the read returned.
    Verified(LocalEngageReply),
    /// The journal changed under every read; nothing was verified, and a later read may.
    Changed,
    /// Not readable (not settled, expired, or failed verification): the text stays hidden.
    Unavailable,
}

/// Reads the reply with `read`, again (at most [`REPLY_READ_ATTEMPTS`] times in all) only when
/// it reports that the journal changed while it was read, a normal event whenever the worker
/// appends a checkpoint at the same time. Every other failure ends the read at once.
#[cfg(feature = "local-engage")]
async fn read_reply<F, Fut>(mut read: F) -> ReplyRead
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Option<LocalEngageReply>, VisitError>>,
{
    for _ in 0..REPLY_READ_ATTEMPTS {
        match read().await {
            Ok(Some(reply)) if SessionHistory::check_expiry(reply.expires_at_ms).is_none() => {
                if SessionHistory::check_backing(&reply.backing).is_none() {
                    return ReplyRead::Verified(reply);
                }
            }
            Err(VisitError::Changed) => {}
            _ => return ReplyRead::Unavailable,
        }
    }
    ReplyRead::Changed
}

/// The only standalone dispatch for the editor's explicit Send. The host
/// chooses the bus; SessionHistory stamps the local operator, never the input.
#[cfg(feature = "local-engage")]
pub(super) async fn submit_local_engagement(
    state: &mut TuiState,
    app: &AppState,
    tab: &TabState,
    conversation: &Conversation,
    command: LocalEngageCommand,
) {
    if !agent_engagement::issued(state, &command) {
        return;
    }
    let target = command.target.clone();
    let correlation = command.correlation.clone();
    let unavailable = LocalEngageStatus::Refused {
        reason: LocalEngageRefusal::Unavailable,
    };
    let status = 'submit: {
        match local_engagement_agent(state, app, tab) {
            Ok(agent)
                if agent == &target.attempt
                    && target.root == conversation.id
                    && state.pending_leader.is_none()
                    && agent_engagement::editing(state)
                    && agent_engagement::observed(state) == Some((&target, &correlation)) => {}
            _ => break 'submit unavailable,
        }
        let Some(provider) = get_subagent_provider(&app.agent_core) else {
            break 'submit unavailable;
        };
        let Some(history) = provider.session_history() else {
            break 'submit unavailable;
        };
        let bus = app.agent_core.agent_message_bus.load_full();
        // SessionHistory resolves an exact prior receipt before testing live
        // admission, and fences the final handoff with the original writer token.
        match history
            .engage_submit(
                command,
                provider.registry(),
                bus.as_ref().as_ref(),
                &app.session_cancel,
            )
            .await
        {
            Ok(status) => status,
            Err(VisitError::Denied | VisitError::Capacity | VisitError::Changed) => unavailable,
            // A storage failure may have happened after the intent write.
            // Never imply it is safe to reissue this correlation.
            Err(VisitError::Storage(_)) => LocalEngageStatus::Unknown,
        }
    };
    agent_engagement::set_status(state, &target, &correlation, status);
}

#[cfg(all(test, feature = "session-visit"))]
mod visit_authority_tests {
    use super::*;
    use crate::adapters::tui::{
        artifact_window::ArtifactBody,
        presentation::{Surface, reducer},
        session_visit::VisitWindowState,
        tool_inspector::ToolTarget,
    };
    use crate::domain::models::turn::{PartId, TurnId};
    use crate::infrastructure::subagent::session_history::{VisitBacking, VisitBody, VisitTurn};

    #[test]
    fn live_cancellation_at_transition_scrubs_active_and_covered_readers() {
        for covered in [false, true] {
            let mut state = TuiState::new(60, 16);
            let session_cancel = CancellationToken::new();
            reducer::open_tool(
                &mut state,
                ToolTarget {
                    conversation_id: "main".into(),
                    tool_call_id: "selected".into(),
                },
                "Tool · task #1".into(),
                8,
            );
            session_visit::open_visit(
                &mut state,
                VisitWindowState::prepare(
                    MainVisitKey {
                        conversation_id: "main".into(),
                        turn_id: TurnId("turn".into()),
                        invocation: PartId(1),
                        result: PartId(2),
                        revision: hash_body("literal"),
                    },
                    VisitRead::Available(VisitBody {
                        attempt: AgentId::new(),
                        previous: None,
                        next: None,
                        report: None,
                        expires_at_ms: None,
                        backing: VisitBacking::default(),
                        turns: vec![VisitTurn {
                            ordinal: 1,
                            tool_names: Vec::new(),
                            public_text: "retained secret".into(),
                        }],
                    }),
                    None,
                ),
            );
            if covered {
                reducer::open(&mut state, Surface::Help);
            }
            assert!(session_visit_access_allowed(
                &mut state,
                true,
                &session_cancel
            ));
            assert!(state.session_visit.as_ref().unwrap().text.has_source());

            // Model a read completing after an independently owned shutdown token
            // cancels, or cancellation between refresh and the copy/search effect.
            session_cancel.clone().cancel();
            assert!(!session_visit_access_allowed(
                &mut state,
                true,
                &session_cancel
            ));
            let visit = state.session_visit.as_ref().unwrap();
            assert!(
                matches!(&visit.text.body, ArtifactBody::Unavailable(label) if label == "Denied")
            );
            assert!(visit.cursor.backing.is_none());
            assert!(visit.title().contains("Denied"));
        }
    }

    /// A read-only tab (`local_allowed == false`) is denied at the same transition even though
    /// the session token is live: the first test only ever varies the token.
    #[test]
    fn read_only_tab_at_transition_scrubs_the_reader_without_any_cancellation() {
        let mut state = TuiState::new(60, 16);
        let session_cancel = CancellationToken::new();
        reducer::open_tool(
            &mut state,
            ToolTarget {
                conversation_id: "main".into(),
                tool_call_id: "selected".into(),
            },
            "Tool · task #1".into(),
            8,
        );
        session_visit::open_visit(
            &mut state,
            VisitWindowState::prepare(
                MainVisitKey {
                    conversation_id: "main".into(),
                    turn_id: TurnId("turn".into()),
                    invocation: PartId(1),
                    result: PartId(2),
                    revision: hash_body("literal"),
                },
                VisitRead::Available(VisitBody {
                    attempt: AgentId::new(),
                    previous: None,
                    next: None,
                    report: None,
                    expires_at_ms: None,
                    backing: VisitBacking::default(),
                    turns: vec![VisitTurn {
                        ordinal: 1,
                        tool_names: Vec::new(),
                        public_text: "retained secret".into(),
                    }],
                }),
                None,
            ),
        );
        assert!(session_visit_access_allowed(
            &mut state,
            true,
            &session_cancel
        ));
        assert!(state.session_visit.as_ref().unwrap().text.has_source());

        assert!(!session_visit_access_allowed(
            &mut state,
            false,
            &session_cancel
        ));
        assert!(
            !session_cancel.is_cancelled(),
            "control: only the read-only tab denied access"
        );
        let visit = state.session_visit.as_ref().unwrap();
        assert!(matches!(&visit.text.body, ArtifactBody::Unavailable(label) if label == "Denied"));
        assert!(visit.cursor.backing.is_none());
        assert!(visit.title().contains("Denied"));
    }
}

/// Replace the roster the surfaces read: kill confirmations whose agent left are moot, a tail
/// of an agent that left is dropped, and the tab and the open window follow.
pub fn apply_roster(state: &mut TuiState, entries: Vec<AgentRowView>) {
    // What an agent's own accounting said goes with the agent; an inspected failure is only
    // that attempt's, so an agent that is not failed any more (attached again, running) starts
    // its next failure unsettled.
    let panel = &mut state.agent_panel_state;
    panel
        .usage
        .retain(|id, _| entries.iter().any(|entry| entry.agent_id == *id));
    panel
        .parent_finished
        .retain(|id| entries.iter().any(|entry| entry.agent_id == *id));
    state.attention.retain_failed(&entries);
    state.agent_panel_state.cached_entries = entries;
    retain_roster_tails(&mut state.agent_panel_state);
    decision_queue::withdraw_gone_agent_kills(state);
    agents::sync(state);
}

/// Read the roster from the registry and apply it.
pub async fn refresh_roster_from(state: &mut TuiState, registry: &NodeTree) {
    state.agent_panel_state.usage = registry.roster_usage().await;
    state.agent_panel_state.parent_finished = registry
        .terminal_attempts()
        .await
        .into_iter()
        .filter(|attempt| attempt.parent_finished)
        .map(|attempt| attempt.row.agent_id)
        .collect();
    apply_roster(state, registry.roster_views().await);
}

/// Refresh the roster the surfaces read and recompute the Agents tab's peer-thread offers
/// (story `agents-thread`: every refresh site goes through here, so an offer never outlives
/// the roster it was computed from).
pub async fn refresh_roster(state: &mut TuiState, app_state: &AppState) {
    match get_subagent_provider(&app_state.agent_core) {
        Some(provider) => refresh_roster_from(state, provider.registry()).await,
        None => apply_roster(state, Vec::new()),
    }
    super::agents_thread::refresh_offers(state, app_state).await;
}

/// The tail of an agent's spool as text: the last [`TAIL_READ_BYTES`] bytes, cut at a character
/// boundary (up to three orphaned continuation bytes of a split scalar are dropped, never
/// replaced by U+FFFD), and `true` when what remains is still not valid UTF-8 (the text is then
/// a lossy rendering for display only; its window refuses to copy it as the original).
#[must_use]
pub fn tail_text(bytes: &[u8]) -> (String, bool) {
    let start = bytes.len().saturating_sub(TAIL_READ_BYTES);
    let mut slice = &bytes[start..];
    let orphans = slice
        .iter()
        .take(3)
        .take_while(|byte| **byte & 0xC0 == 0x80)
        .count();
    slice = &slice[orphans..];
    match std::str::from_utf8(slice) {
        Ok(text) => (text.to_owned(), false),
        Err(_) => (String::from_utf8_lossy(slice).into_owned(), true),
    }
}

/// Re-read one agent's spooled tail into the cache (bounded: the last [`TAIL_READ_BYTES`]).
pub async fn refresh_spool_tail_from(state: &mut TuiState, spool: &SubagentSpool, task_id: &str) {
    let (tail, lossy) = tail_text(&spool.tail(task_id).await);
    let agent_id = AgentId::from_validated(task_id.to_owned());
    let panel = &mut state.agent_panel_state;
    if lossy {
        panel.lossy_tails.insert(agent_id.clone());
    } else {
        panel.lossy_tails.remove(&agent_id);
    }
    panel.spool_tail_cache.insert(agent_id, tail);
    retain_roster_tails(panel);
    agents::sync(state);
}

/// Drop the cached tails (and lossy marks) of agents that left the roster.
fn retain_roster_tails(panel: &mut crate::adapters::tui::state::AgentPanelState) {
    let roster = &panel.cached_entries;
    panel
        .spool_tail_cache
        .retain(|id, _| roster.iter().any(|entry| &entry.agent_id == id));
    panel
        .lossy_tails
        .retain(|id| roster.iter().any(|entry| &entry.agent_id == id));
}

pub async fn refresh_spool_tail(state: &mut TuiState, agent_core: &AgentCore, task_id: &str) {
    if let Some(provider) = get_subagent_provider(agent_core) {
        refresh_spool_tail_from(state, provider.spool(), task_id).await;
    }
}

/// The Agents tab opened (a chord or `Left`/`Right`): the registry's roster and every listed
/// agent's tail, once.
pub async fn open_agents_tab_from(
    state: &mut TuiState,
    registry: &NodeTree,
    spool: &SubagentSpool,
) {
    refresh_roster_from(state, registry).await;
    let ids: Vec<String> = state
        .agent_panel_state
        .cached_entries
        .iter()
        .map(|entry| entry.agent_id.as_str().to_owned())
        .collect();
    for id in ids {
        refresh_spool_tail_from(state, spool, &id).await;
    }
}

pub async fn open_agents_tab(state: &mut TuiState, app_state: &AppState) {
    match get_subagent_provider(&app_state.agent_core) {
        Some(provider) => {
            open_agents_tab_from(state, provider.registry(), provider.spool()).await;
        }
        None => apply_roster(state, Vec::new()),
    }
    super::agents_thread::refresh_offers(state, app_state).await;
}

/// `Enter` on an Agents row: the agent's window, opened on a fresh roster and tail.
pub async fn open_agent_window_from(
    state: &mut TuiState,
    registry: &NodeTree,
    spool: &SubagentSpool,
    agent_id: AgentId,
) {
    refresh_roster_from(state, registry).await;
    refresh_spool_tail_from(state, spool, agent_id.as_str()).await;
    crate::adapters::tui::agent_window::open(state, agent_id);
}

/// `Ctrl+X j` on `agent_id`, from the registry the roster is read from.
///
/// Every await comes first and the last one is a fresh roster read; the target is then checked
/// and opened without another await, so what opens is what needs the operator now. A target
/// that no longer does (answered, settled, gone) opens nothing and the jump cursor stays. A
/// failed attempt opens its window (which settles it); an ask opens the decision that answers
/// it, and one whose decision is not in the queue has no surface and opens nothing. The cursor
/// moves on only after an open.
pub async fn jump_attention_from(
    state: &mut TuiState,
    registry: &NodeTree,
    spool: &SubagentSpool,
    agent_id: AgentId,
) {
    use crate::adapters::tui::mission_control::attention::{self, Group};
    refresh_roster_from(state, registry).await;
    let failed = state
        .agent_panel_state
        .cached_entries
        .iter()
        .any(|entry| entry.agent_id == agent_id && entry.current_status == NodeState::Failed);
    if failed {
        refresh_spool_tail_from(state, spool, agent_id.as_str()).await;
    }
    refresh_roster_from(state, registry).await;
    // No await below this line.
    let target = state
        .agent_panel_state
        .cached_entries
        .iter()
        .find(|entry| entry.agent_id == agent_id)
        .map(|entry| {
            (
                attention::group_of(entry, state.attention.settled()) == Group::NeedsYou,
                entry.current_status == NodeState::Failed,
            )
        });
    match target {
        Some((true, true)) => crate::adapters::tui::agent_window::open(state, agent_id.clone()),
        Some((true, false)) => {
            if !crate::adapters::tui::decision_queue::open_list_at_agent(state, &agent_id) {
                notifications::info(
                    state,
                    NoticeSource::Chord,
                    "That agent's ask is not waiting in the queue",
                );
                return;
            }
        }
        _ => {
            notifications::info(state, NoticeSource::Chord, "That agent no longer needs you");
            return;
        }
    }
    attention::note_jump(state, &agent_id);
}

pub async fn jump_attention(state: &mut TuiState, app_state: &AppState, agent_id: AgentId) {
    match get_subagent_provider(&app_state.agent_core) {
        Some(provider) => {
            jump_attention_from(state, provider.registry(), provider.spool(), agent_id).await;
        }
        None => {
            apply_roster(state, Vec::new());
            notifications::info(state, NoticeSource::Chord, "That agent no longer needs you");
        }
    }
    super::agents_thread::refresh_offers(state, app_state).await;
}

pub async fn open_agent_window(state: &mut TuiState, app_state: &AppState, agent_id: AgentId) {
    match get_subagent_provider(&app_state.agent_core) {
        Some(provider) => {
            open_agent_window_from(state, provider.registry(), provider.spool(), agent_id).await;
        }
        None => {
            apply_roster(state, Vec::new());
            crate::adapters::tui::agent_window::open(state, agent_id);
        }
    }
    super::agents_thread::refresh_offers(state, app_state).await;
}

fn refuse_read_only(state: &mut TuiState) {
    notifications::warning(state, NoticeSource::Tabs, READ_ONLY);
    state.needs_redraw = true;
}

/// `p`: pause a running agent, resume a suspended one: exactly one `Op` through the registry,
/// decided on the roster as it is NOW (not as it was painted). A read-only tab refuses with
/// the existing warning and sends nothing; any other state is told, not sent.
pub async fn pause_resume(
    state: &mut TuiState,
    registry: &NodeTree,
    read_only: bool,
    agent_id: &AgentId,
) {
    if read_only {
        refuse_read_only(state);
        return;
    }
    refresh_roster_from(state, registry).await;
    let status = state
        .agent_panel_state
        .cached_entries
        .iter()
        .find(|entry| &entry.agent_id == agent_id)
        .map(|entry| entry.current_status);
    let op = match status {
        None => return,
        Some(NodeState::Running) => Op::Pause,
        Some(NodeState::Suspended) => Op::Resume,
        Some(other) => {
            notifications::info(
                state,
                NoticeSource::Task,
                format!("Cannot pause/resume agent in {other:?} state"),
            );
            state.needs_redraw = true;
            return;
        }
    };
    let _ = registry.send_op(agent_id, op).await;
    refresh_roster_from(state, registry).await;
    state.needs_redraw = true;
}

pub async fn pause_resume_agent(
    state: &mut TuiState,
    agent_core: &AgentCore,
    read_only: bool,
    agent_id: &AgentId,
) {
    match get_subagent_provider(agent_core) {
        Some(provider) => pause_resume(state, provider.registry(), read_only, agent_id).await,
        None if read_only => refuse_read_only(state),
        None => {}
    }
}

/// `x`: raise the kill confirmation of `agent_id` (a decision frame: nothing is sent until the
/// operator confirms). A read-only tab refuses with the existing warning and raises nothing.
pub fn kill(state: &mut TuiState, conversation_id: &str, read_only: bool, agent_id: AgentId) {
    if read_only {
        refuse_read_only(state);
        return;
    }
    let Some(row) = state
        .agent_panel_state
        .cached_entries
        .iter()
        .find(|entry| entry.agent_id == agent_id)
    else {
        return;
    };
    // Nothing to kill once the agent finished.
    if !agent_panel::can_kill(row) {
        return;
    }
    let label = row.subagent_type.clone();
    decision_queue::raise_agent_kill(state, conversation_id, agent_id, label);
    state.needs_redraw = true;
}

/// `Ctrl+X a` / the palette: the Adapters window on a fresh health snapshot.
pub fn open_adapters(state: &mut TuiState, agent_core: &AgentCore) {
    let rows = crate::adapters::tui::widgets::adapter_status_panel::snapshot(
        agent_core,
        &state.session_overrides,
    );
    crate::adapters::tui::adapters_window::open(state, rows);
}

#[cfg(all(test, feature = "local-engage"))]
mod reply_read_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// A reply that verifies: a current (empty) backing and a deadline inside its retention.
    fn verified() -> LocalEngageReply {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        LocalEngageReply {
            text: "reply".into(),
            backing: VisitBacking::default(),
            expires_at_ms: Some(now + 30 * 24 * 60 * 60 * 1000 - 60_000),
        }
    }

    /// Runs `read_reply` over scripted outcomes; returns its result and how many reads it made.
    async fn scripted(
        outcomes: Vec<Result<Option<LocalEngageReply>, VisitError>>,
    ) -> (ReplyRead, usize) {
        let reads = AtomicUsize::new(0);
        let outcomes = std::sync::Mutex::new(outcomes.into_iter()); // CONFORMANCE_EXCEPTION_STD_SYNC_LOCK: test double, short critical section, never held across .await (process-architecture 1.2)
        let result = read_reply(|| {
            reads.fetch_add(1, Ordering::SeqCst);
            let next = outcomes.lock().unwrap().next().expect("an unscripted read");
            std::future::ready(next)
        })
        .await;
        (result, reads.load(Ordering::SeqCst))
    }

    /// R2: a journal change during the read is retried within a fixed bound and then reported
    /// as its own result (never folded into "unavailable"); every other outcome ends at once.
    #[tokio::test]
    async fn a_changed_reply_read_is_retried_within_its_bound_then_reported_as_changed() {
        let changed = || Err(VisitError::Changed);
        let (read, reads) = scripted(vec![changed(), changed(), Ok(Some(verified()))]).await;
        assert!(matches!(read, ReplyRead::Verified(_)), "{read:?}");
        assert_eq!(reads, 3);

        let (read, reads) = scripted(vec![changed(), changed(), changed()]).await;
        assert!(matches!(read, ReplyRead::Changed), "{read:?}");
        assert_eq!(reads, REPLY_READ_ATTEMPTS);

        for (outcome, label) in [
            (Err(VisitError::Denied), "denied"),
            (Err(VisitError::Storage("io".into())), "storage"),
            (Ok(None), "not settled"),
            (
                Ok(Some(LocalEngageReply {
                    expires_at_ms: None,
                    ..verified()
                })),
                "expired",
            ),
        ] {
            let (read, reads) = scripted(vec![outcome]).await;
            assert!(matches!(read, ReplyRead::Unavailable), "{label}: {read:?}");
            assert_eq!(reads, 1, "{label}");
        }
    }
}
