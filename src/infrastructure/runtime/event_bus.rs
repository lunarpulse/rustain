//! Dual-channel EventBus: mpsc for the event loop, broadcast for observers.
//!
//! # Invariant
//!
//! Never write to `domain_tx` directly from outside `emit_domain`. All event
//! production MUST go through `EventBus::emit_domain` so that the broadcast
//! tail stays in sync with the mpsc stream. Raw subscribers (daemon, wire log,
//! metrics) observe the same event order as the event loop.
//!
//! Consumers of `raw_tx` use `subscribe_raw()` + `tokio::time::timeout`:
//!
//! ```ignore
//! let mut rx = event_bus.subscribe_raw();
//! loop {
//!     match tokio::time::timeout(Duration::from_secs(30), rx.recv()).await {
//!         Ok(Ok(raw)) => handle(raw),
//!         Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
//!             tracing::warn!(missed = n, "raw event subscriber lagged");
//!             continue;
//!         }
//!         Ok(Err(broadcast::error::RecvError::Closed)) => break,
//!         Err(_elapsed) => continue,
//!     }
//! }
//! ```

use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};

use crate::domain::events::AppEvent;
use crate::domain::models::{NoticeLevel, PermissionMode, StreamChunk, ToolCallTransition};

/// `Deserialize` (Story 12.2b): `RawEvent` is the single `AppEvent → wire`
/// projection (`from_app_event`). The daemon attach protocol reuses it verbatim
/// as [`crate::adapters::daemon::protocol::ClientEvent`] (a type alias) so the
/// client can deserialize the same events the broadcast bus serializes — one
/// projection, one place (AC2). Every nested payload already derived
/// `Deserialize`; only `RawEvent`/`RawEventKind` + `ApprovalRuntimeEvent` +
/// `CapabilityEvent`/`RegisteredCapability` needed it added.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RawEvent {
    pub conversation_id: Option<String>,
    pub timestamp_ms: i64,
    pub kind: RawEventKind,
}

#[non_exhaustive]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RawEventKind {
    Provider(StreamChunk),
    /// Same permitted live display, with host-owned peer-history lineage.
    PeerProvider(StreamChunk),
    PeerSystemNotice {
        level: NoticeLevel,
        message: String,
    },
    ModeChanged(PermissionMode),
    SystemNotice {
        level: NoticeLevel,
        message: String,
    },
    Tool(ToolCallTransition),
    /// Durable-room event or transparency journal failure forwarded to attached
    /// clients. Unlike `AppEvent`, this payload has no runtime-only handles and
    /// is safe to serialize on the daemon IPC wire.
    DomainEvent(crate::domain::events::DomainEventPayload),
    Approval(crate::domain::services::approval_runtime::ApprovalRuntimeEvent),
    /// Story 8.1 AC-10 — config reload result for daemon/telemetry subscribers.
    ConfigReloaded {
        success: bool,
        error: Option<String>,
    },
    /// Story 9.1 — MCP server connection state changed.
    McpConnectionStateChanged {
        server_id: String,
        state: crate::domain::models::McpConnectionState,
        source_profile: Option<String>,
    },
    /// Story 9.2 — MCP tool catalog changed for a server.
    McpCatalogChanged {
        server_id: String,
        tool_count: usize,
    },
    /// Story 17.4a — A2A AgentCard inventory changed for one peer.
    #[cfg(feature = "a2a")]
    A2aCatalogChanged {
        peer_id: String,
        skill_count: usize,
    },
    /// Story C-12 AC4 (FR68, NFR60) — the daemon channel adapter's redacted link
    /// state. TrustedLocal attachments only (`attach_audience::withheld_from_peer`);
    /// an older v16 client skips the unknown kind (attach forward-compat).
    ChannelLinkChanged {
        adapter: String,
        state: crate::domain::models::ChannelLinkState,
    },
    /// Story 26.5 AC6 — the daemon's own agent roster, built from the daemon's registry and
    /// never from the attaching client's working directory. TrustedLocal attachments only:
    /// the writer receives the rows, a read-only mirror the counts. Not produced by
    /// [`RawEvent::from_app_event`]; the attach server publishes it.
    AgentRoster(crate::domain::models::subagent_view::AgentRosterView),
    /// Story 9.3a — Capability lifecycle event from the CapabilityRegistry.
    Capability(crate::domain::events::CapabilityEvent),
    /// Story 14.4 — attributed child→parent subagent event.
    Subagent(crate::domain::models::SubagentEnvelope),
}

pub struct EventBus {
    pub domain_tx: mpsc::UnboundedSender<AppEvent>,
    pub raw_tx: broadcast::Sender<RawEvent>,
}

impl crate::domain::ports::EventEmitter for EventBus {
    fn emit(&self, event: AppEvent) {
        // Story 14-4a (F10): emit_domain now surfaces the domain-send result;
        // ignore it here (trait contract returns ()).
        let _ = self.emit_domain(event);
    }
}

/// [`EventEmitter`](crate::domain::ports::EventEmitter) over a bare domain
/// sender, for composition sites that hold the channel rather than the bus —
/// the daemon's A2A wiring passes `domain_tx` down, not `Arc<EventBus>`.
///
/// Lives in `event_bus.rs` deliberately: this file is the canonical channel
/// and the one place a direct `domain_tx.send` is sanctioned. Anywhere else it
/// would be an `emit_domain` bypass.
pub struct ChannelEmitter(mpsc::UnboundedSender<AppEvent>);

impl ChannelEmitter {
    #[must_use]
    pub fn new(domain_tx: mpsc::UnboundedSender<AppEvent>) -> Self {
        Self(domain_tx)
    }
}

impl crate::domain::ports::EventEmitter for ChannelEmitter {
    fn emit(&self, event: AppEvent) {
        let _ = self.0.send(event);
    }
}

impl EventBus {
    pub fn new(raw_capacity: usize) -> (Self, mpsc::UnboundedReceiver<AppEvent>) {
        assert!(raw_capacity > 0, "raw_capacity must be > 0");
        let (domain_tx, domain_rx) = mpsc::unbounded_channel();
        let (raw_tx, _) = broadcast::channel(raw_capacity);
        (Self { domain_tx, raw_tx }, domain_rx)
    }

    #[allow(clippy::result_large_err)]
    pub fn emit_domain(&self, event: AppEvent) -> Result<(), mpsc::error::SendError<AppEvent>> {
        if let Some(raw) = RawEvent::from_app_event(&event) {
            let _ = self.raw_tx.send(raw);
        }
        // Story 14-4a (F10) — surface the domain-channel send result so that
        // receipt emitters can log at warn when the event-loop receiver is
        // gone. Without this, a sender silently believes its receipt landed
        // (the recipient never learns of a refusal). The internal trace log is
        // kept for continuity; callers that care branch on the Result.
        let result = self.domain_tx.send(event);
        if result.is_err() {
            tracing::trace!("event loop receiver dropped — emit_domain discarded");
        }
        result
    }

    #[allow(dead_code)]
    pub fn subscribe_raw(&self) -> broadcast::Receiver<RawEvent> {
        self.raw_tx.subscribe()
    }
}

/// Keep the retained transcript intact while projecting only public tools and
/// never the operator-private provider replay state (Story 20.1d1b), response
/// spans, provider call ids or result images (Story 20.1d4a T3).
pub(crate) fn public_transcript_message(
    message: &crate::domain::models::ChatMessage,
) -> crate::domain::models::ChatMessage {
    use crate::domain::models::{ContentBlockType, SpanSegment};
    let is_public_call = |tool: &crate::domain::models::ToolCallInfo| {
        tool.name != crate::domain::models::team_proposal::TEAM_PROPOSAL_TOOL_NAME
    };
    // Story 22.0c: the arrival order of the row's runs, as lengths of the text the
    // observer already receives; a withheld proposal call leaves no step behind.
    let timeline = crate::domain::models::turn::stored_timeline(message).map(|order| {
        let mut stored = message.tool_calls.iter();
        order
            .into_iter()
            .filter(|segment| match segment {
                SpanSegment::Call => stored.next().is_some_and(is_public_call),
                _ => true,
            })
            .collect::<Vec<_>>()
    });
    crate::domain::models::ChatMessage {
        id: message.id.clone(),
        role: message.role,
        content: message.content.clone(),
        content_blocks: message
            .content_blocks
            .iter()
            .filter(|block| {
                !matches!(
                    block,
                    ContentBlockType::ProviderReplay(_)
                        | ContentBlockType::ResponseSpan(_)
                        | ContentBlockType::Timeline(_)
                        | ContentBlockType::EphemeralDisplay
                        | ContentBlockType::OperatorPrivateTurn
                        | ContentBlockType::AcpNotice { .. }
                )
            })
            .cloned()
            .chain(timeline.map(ContentBlockType::Timeline))
            .collect(),
        tool_calls: message
            .tool_calls
            .iter()
            .filter(|tool| is_public_call(tool))
            .map(|tool| {
                let mut tool = tool.clone();
                tool.provider_id = None;
                #[cfg(feature = "session-visit")]
                let task = tool.name == "task";
                if let Some(result) = &mut tool.result {
                    result.images = Vec::new();
                    #[cfg(feature = "session-visit")]
                    if task {
                        let header = result.content.len() - public_tool_text(&result.content).len();
                        drop(result.content.drain(..header));
                    }
                }
                tool
            })
            .collect(),
        created_at: message.created_at,
        token_count: message.token_count,
        history_source: message.history_source,
        stop_reason: message.stop_reason.clone(),
        synthetic: message.synthetic,
        images: message.images.clone(),
        origin: message.origin,
        authorship: message.authorship,
        send_authorization: message.send_authorization,
        retracted_at_ms: message.retracted_at_ms,
    }
}

/// The row as one attach audience may read it: the writer's own is the public projection; for
/// anyone else a row marked [`ContentBlockType::OperatorPrivateTurn`] keeps its place (history
/// paging counts rows) and role but none of its words, calls or results.
pub(crate) fn audience_transcript_message(
    message: &crate::domain::models::ChatMessage,
    writer: bool,
) -> crate::domain::models::ChatMessage {
    use crate::domain::models::ContentBlockType;
    let mut projected = public_transcript_message(message);
    if !writer
        && message
            .content_blocks
            .contains(&ContentBlockType::OperatorPrivateTurn)
    {
        projected.content = "[Part of this turn is private to the operator.]".to_owned();
        projected.content_blocks.clear();
        projected.tool_calls.clear();
        projected.images.clear();
    }
    projected
}

/// Authenticated local task handoffs never become observer history.
fn public_tool_text(content: &str) -> &str {
    #[cfg(feature = "session-visit")]
    if let Some((_, original)) = crate::domain::models::worker_report::split(content) {
        return original;
    }
    content
}

/// Result images stay in the operator's own history: every observer event
/// carries the chunk without them (Story 20.1d4a T3).
fn public_chunk(chunk: &StreamChunk) -> StreamChunk {
    match chunk {
        StreamChunk::ToolResult {
            id,
            content,
            is_error,
            operator_private,
            writer_only,
            diff,
            images: _,
        } => StreamChunk::ToolResult {
            id: id.clone(),
            content: public_tool_text(content).to_owned(),
            is_error: *is_error,
            operator_private: *operator_private,
            writer_only: *writer_only,
            diff: diff.clone(),
            images: Vec::new(),
        },
        other => other.clone(),
    }
}

/// The runtime-only result images of a tool transition never reach an
/// observer either (Story 20.1d4a T3).
fn public_transition(
    transition: &crate::domain::models::ToolCallTransition,
) -> crate::domain::models::ToolCallTransition {
    use crate::domain::models::{ToolCall, ToolCallResult};
    let call = match &transition.call {
        ToolCall::Success {
            id,
            request,
            result,
        } => ToolCall::Success {
            id: id.clone(),
            request: request.clone(),
            result: ToolCallResult {
                output: {
                    #[cfg(feature = "session-visit")]
                    let output = if request.tool_name == "task" {
                        public_tool_text(&result.output)
                    } else {
                        &result.output
                    };
                    #[cfg(not(feature = "session-visit"))]
                    let output = &result.output;
                    output.to_owned()
                },
                is_error: result.is_error,
                duration_ms: result.duration_ms,
                images: Vec::new(),
            },
        },
        other => other.clone(),
    };
    crate::domain::models::ToolCallTransition {
        conversation_id: transition.conversation_id.clone(),
        call,
    }
}

impl RawEvent {
    pub fn from_app_event(ev: &AppEvent) -> Option<Self> {
        match ev {
            AppEvent::ProviderChunk { chunk, .. } | AppEvent::PeerProviderChunk { chunk, .. }
                if chunk.is_operator_private() =>
            {
                return None;
            }
            AppEvent::ToolCallTransitionBridged { transition, .. }
                if transition.call.request().tool_name
                    == crate::domain::models::team_proposal::TEAM_PROPOSAL_TOOL_NAME =>
            {
                return None;
            }
            _ => {}
        }
        let now = chrono::Utc::now().timestamp_millis();
        Some(match ev {
            AppEvent::ProviderChunk {
                conversation_id,
                chunk,
            } => RawEvent {
                conversation_id: Some(conversation_id.clone()),
                timestamp_ms: now,
                kind: RawEventKind::Provider(public_chunk(chunk)),
            },
            AppEvent::PeerProviderChunk {
                conversation_id,
                chunk,
                ..
            } => RawEvent {
                conversation_id: Some(conversation_id.clone()),
                timestamp_ms: now,
                kind: RawEventKind::PeerProvider(public_chunk(chunk)),
            },
            AppEvent::PeerTurnClosed {
                conversation_id, ..
            } => RawEvent {
                conversation_id: Some(conversation_id.clone()),
                timestamp_ms: now,
                kind: RawEventKind::PeerProvider(StreamChunk::inferred_terminal(
                    crate::domain::models::StopReason::Cancelled,
                )),
            },
            AppEvent::PeerSystemNotice {
                conversation_id,
                level,
                message,
                ..
            } => RawEvent {
                conversation_id: conversation_id.clone(),
                timestamp_ms: now,
                kind: RawEventKind::PeerSystemNotice {
                    level: *level,
                    message: message.clone(),
                },
            },
            AppEvent::SetPermissionMode(mode) => RawEvent {
                conversation_id: None,
                timestamp_ms: now,
                kind: RawEventKind::ModeChanged(*mode),
            },
            AppEvent::SystemNotice {
                conversation_id,
                level,
                message,
            } => RawEvent {
                conversation_id: conversation_id.clone(),
                timestamp_ms: now,
                kind: RawEventKind::SystemNotice {
                    level: *level,
                    message: message.clone(),
                },
            },
            AppEvent::ToolCallTransitionBridged {
                conversation_id,
                transition,
            } => RawEvent {
                conversation_id: Some(conversation_id.clone()),
                timestamp_ms: now,
                kind: RawEventKind::Tool(public_transition(transition)),
            },
            AppEvent::ApprovalRuntimeEventBridged { .. } => return None,
            AppEvent::ConfigReloaded { success, error } => RawEvent {
                conversation_id: None,
                timestamp_ms: now,
                kind: RawEventKind::ConfigReloaded {
                    success: *success,
                    error: error.clone(),
                },
            },
            AppEvent::McpConnectionStateChanged {
                server_id,
                state,
                source_profile,
            } => RawEvent {
                conversation_id: None,
                timestamp_ms: now,
                kind: RawEventKind::McpConnectionStateChanged {
                    server_id: server_id.clone(),
                    state: state.clone(),
                    source_profile: source_profile.clone(),
                },
            },
            AppEvent::McpCatalogChanged {
                server_id,
                tool_count,
            } => RawEvent {
                conversation_id: None,
                timestamp_ms: now,
                kind: RawEventKind::McpCatalogChanged {
                    server_id: server_id.clone(),
                    tool_count: *tool_count,
                },
            },
            #[cfg(feature = "a2a")]
            AppEvent::A2aCatalogChanged {
                peer_id,
                skill_count,
            } => RawEvent {
                conversation_id: None,
                timestamp_ms: now,
                kind: RawEventKind::A2aCatalogChanged {
                    peer_id: peer_id.clone(),
                    skill_count: *skill_count,
                },
            },
            AppEvent::ChannelLinkChanged { adapter, state } => RawEvent {
                conversation_id: None,
                timestamp_ms: now,
                kind: RawEventKind::ChannelLinkChanged {
                    adapter: adapter.clone(),
                    state: *state,
                },
            },
            AppEvent::CapabilityEvent(event) => RawEvent {
                conversation_id: None,
                timestamp_ms: now,
                kind: RawEventKind::Capability(event.clone()),
            },
            AppEvent::Subagent(envelope) => RawEvent {
                conversation_id: None,
                timestamp_ms: now,
                kind: RawEventKind::Subagent(envelope.clone()),
            },
            AppEvent::DomainEvent(payload) => {
                if matches!(
                    payload,
                    crate::domain::events::DomainEventPayload::Room(
                        crate::domain::models::RoomEvent::TeamSendActionRecorded { .. }
                            | crate::domain::models::RoomEvent::TeamSendRecipientSettled { .. }
                    )
                ) {
                    return None;
                }
                let mut payload = payload.clone();
                match &mut payload {
                    crate::domain::events::DomainEventPayload::Room(
                        crate::domain::models::RoomEvent::RemoteEnvelopeDispatched {
                            action,
                            authorship,
                            send_authorization,
                            ..
                        },
                    ) => {
                        *action = None;
                        *authorship = crate::domain::models::Authorship::Unknown;
                        *send_authorization = crate::domain::models::SendAuthorization::Unknown;
                    }
                    crate::domain::events::DomainEventPayload::Room(
                        crate::domain::models::RoomEvent::PeerDisclosure {
                            authorship,
                            send_authorization,
                            ..
                        },
                    ) => {
                        *authorship = crate::domain::models::Authorship::Unknown;
                        *send_authorization = crate::domain::models::SendAuthorization::Unknown;
                    }
                    crate::domain::events::DomainEventPayload::Room(
                        crate::domain::models::RoomEvent::RecipientItemReceived {
                            authorship,
                            send_authorization,
                            stories,
                            selected_for,
                            ..
                        },
                    ) => {
                        *authorship = crate::domain::models::Authorship::Unknown;
                        *send_authorization = crate::domain::models::SendAuthorization::Unknown;
                        *stories = None;
                        *selected_for = None;
                    }
                    crate::domain::events::DomainEventPayload::Room(
                        crate::domain::models::RoomEvent::RecipientItemReplied {
                            send_authorization,
                            ..
                        },
                    ) => {
                        *send_authorization = crate::domain::models::SendAuthorization::Unknown;
                    }
                    // Story 19.21c: journaled peer reply bodies are private to
                    // the explicit origin-only thread view, never raw fanout.
                    crate::domain::events::DomainEventPayload::Room(
                        crate::domain::models::RoomEvent::PeerReplyObserved { content, .. },
                    ) => *content = None,
                    _ => {}
                }
                RawEvent {
                    conversation_id: None,
                    timestamp_ms: now,
                    kind: RawEventKind::DomainEvent(payload),
                }
            }
            #[cfg(feature = "a2a")]
            AppEvent::TeamProposalReady { .. } => return None,
            AppEvent::Tick
            | AppEvent::ConfigReload
            | AppEvent::Resize(..)
            | AppEvent::InputEvent(..) => return None,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_private_turn_row_keeps_its_place_but_only_the_writer_reads_it() {
        use crate::domain::models::{ChatMessage, ContentBlockType, MessageRole};
        let row = ChatMessage {
            id: "m".into(),
            role: MessageRole::Assistant,
            content: "quoted: SECRET".into(),
            content_blocks: vec![ContentBlockType::OperatorPrivateTurn],
            ..Default::default()
        };
        let writer = audience_transcript_message(&row, true);
        assert_eq!(writer.content, "quoted: SECRET");
        assert!(
            !writer
                .content_blocks
                .contains(&ContentBlockType::OperatorPrivateTurn)
        );
        let other = audience_transcript_message(&row, false);
        assert_eq!(
            (other.id.as_str(), other.role),
            ("m", MessageRole::Assistant)
        );
        assert!(!other.content.contains("SECRET") && other.content_blocks.is_empty());
        let plain = ChatMessage {
            content_blocks: vec![],
            ..row
        };
        assert_eq!(
            audience_transcript_message(&plain, false).content,
            "quoted: SECRET"
        );
    }

    use super::*;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn cancellation_token_parent_cancels_child() {
        let parent = CancellationToken::new();
        let child = parent.child_token();
        assert!(!parent.is_cancelled());
        assert!(!child.is_cancelled());
        parent.cancel();
        assert!(parent.is_cancelled());
        assert!(child.is_cancelled());
    }

    #[test]
    fn cancellation_token_child_does_not_cancel_parent() {
        let parent = CancellationToken::new();
        let child = parent.child_token();
        child.cancel();
        assert!(!parent.is_cancelled());
        assert!(child.is_cancelled());
    }

    #[test]
    fn cancellation_token_siblings_independent() {
        let parent = CancellationToken::new();
        let child_a = parent.child_token();
        let child_b = parent.child_token();
        child_a.cancel();
        assert!(child_a.is_cancelled());
        assert!(!child_b.is_cancelled());
        assert!(!parent.is_cancelled());
    }

    #[tokio::test]
    async fn emit_domain_writes_both_channels() {
        let (bus, mut domain_rx) = EventBus::new(16);
        let mut raw_rx = bus.subscribe_raw();

        let _ = bus.emit_domain(AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Info,
            message: "test".to_string(),
        });

        let ev = tokio::time::timeout(std::time::Duration::from_millis(100), domain_rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");
        assert!(matches!(ev, AppEvent::SystemNotice { .. }));

        let raw = tokio::time::timeout(std::time::Duration::from_millis(100), raw_rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");
        assert!(matches!(raw.kind, RawEventKind::SystemNotice { .. }));
    }

    #[tokio::test]
    async fn emit_domain_tick_not_broadcast() {
        let (bus, mut domain_rx) = EventBus::new(16);
        let mut raw_rx = bus.subscribe_raw();

        let _ = bus.emit_domain(AppEvent::Tick);

        let ev = tokio::time::timeout(std::time::Duration::from_millis(50), domain_rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");
        assert!(matches!(ev, AppEvent::Tick));

        let result =
            tokio::time::timeout(std::time::Duration::from_millis(50), raw_rx.recv()).await;
        assert!(result.is_err(), "Tick should not appear on raw channel");
    }

    #[tokio::test]
    async fn subscribe_raw_receives_from_tail() {
        let (bus, _) = EventBus::new(16);

        let notice = AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Info,
            message: "a".to_string(),
        };
        let _ = bus.emit_domain(notice);
        let notice2 = AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Info,
            message: "b".to_string(),
        };
        let _ = bus.emit_domain(notice2);

        let mut raw_rx = bus.subscribe_raw();

        let notice3 = AppEvent::SystemNotice {
            conversation_id: None,
            level: NoticeLevel::Info,
            message: "c".to_string(),
        };
        let _ = bus.emit_domain(notice3);

        let raw = tokio::time::timeout(std::time::Duration::from_millis(100), raw_rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");
        assert!(matches!(raw.kind, RawEventKind::SystemNotice { .. }));
    }

    #[test]
    fn from_app_event_provider_chunk() {
        let chunk = StreamChunk::Text {
            content: "hello".to_string(),
            parent_tool_use_id: None,
        };
        let ev = AppEvent::ProviderChunk {
            conversation_id: "conv-1".to_string(),
            chunk,
        };
        let raw = RawEvent::from_app_event(&ev).unwrap();
        assert_eq!(raw.conversation_id.as_deref(), Some("conv-1"));
        assert!(matches!(raw.kind, RawEventKind::Provider(_)));
    }

    #[test]
    fn from_app_event_set_permission_mode() {
        let ev = AppEvent::SetPermissionMode(PermissionMode::Normal);
        let raw = RawEvent::from_app_event(&ev).unwrap();
        assert!(raw.conversation_id.is_none());
        assert!(matches!(
            raw.kind,
            RawEventKind::ModeChanged(PermissionMode::Normal)
        ));
    }

    #[test]
    fn from_app_event_system_notice() {
        let ev = AppEvent::SystemNotice {
            conversation_id: Some("conv-2".to_string()),
            level: NoticeLevel::Warning,
            message: "disk low".to_string(),
        };
        let raw = RawEvent::from_app_event(&ev).unwrap();
        assert_eq!(raw.conversation_id.as_deref(), Some("conv-2"));
        match &raw.kind {
            RawEventKind::SystemNotice { level, message } => {
                assert_eq!(*level, NoticeLevel::Warning);
                assert_eq!(message, "disk low");
            }
            other => panic!("expected SystemNotice, got {:?}", other),
        }
    }

    #[test]
    fn domain_event_projects_to_serializable_raw_ipc() {
        let event = AppEvent::DomainEvent(
            crate::domain::events::DomainEventPayload::TransparencyJournalFailed {
                failures: 2,
                detail: "journal fsync failed".to_owned(),
            },
        );

        let raw = RawEvent::from_app_event(&event).expect("domain event is forwarded");
        let decoded: RawEvent =
            serde_json::from_str(&serde_json::to_string(&raw).expect("serialize raw event"))
                .expect("deserialize raw event");

        assert!(matches!(
            decoded.kind,
            RawEventKind::DomainEvent(
                crate::domain::events::DomainEventPayload::TransparencyJournalFailed {
                    failures: 2,
                    ref detail
                }
            ) if detail == "journal fsync failed"
        ));
    }

    /// Story C-12 AC4: the link state reaches the wire as exactly the adapter's
    /// catalog name and the state word; nothing else rides along.
    #[test]
    fn channel_link_projects_to_a_redacted_wire_event() {
        use crate::domain::models::ChannelLinkState;
        for (state, word) in [
            (ChannelLinkState::Connecting, "connecting"),
            (ChannelLinkState::Connected, "connected"),
            (ChannelLinkState::Reconnecting, "reconnecting"),
            (ChannelLinkState::Offline, "offline"),
        ] {
            let event = AppEvent::ChannelLinkChanged {
                adapter: "slack".to_owned(),
                state,
            };
            let raw = RawEvent::from_app_event(&event).expect("link state is forwarded");
            assert!(raw.conversation_id.is_none());
            let wire = serde_json::to_value(&raw.kind).expect("serialize kind");
            assert_eq!(
                wire,
                serde_json::json!({ "ChannelLinkChanged": { "adapter": "slack", "state": word } })
            );
            let decoded: RawEvent =
                serde_json::from_str(&serde_json::to_string(&raw).expect("serialize raw event"))
                    .expect("deserialize raw event");
            assert!(matches!(
                decoded.kind,
                RawEventKind::ChannelLinkChanged { ref adapter, state: got }
                    if adapter == "slack" && got == state
            ));
        }
    }

    #[test]
    fn from_app_event_tick_returns_none() {
        assert!(RawEvent::from_app_event(&AppEvent::Tick).is_none());
    }

    #[test]
    fn from_app_event_resize_returns_none() {
        assert!(RawEvent::from_app_event(&AppEvent::Resize(80, 24)).is_none());
    }

    #[test]
    fn from_app_event_unknown_returns_none() {
        let ev = AppEvent::ToolResult(crate::domain::events::ToolResultEvent {
            result: crate::domain::models::ToolResult {
                tool_use_id: String::new(),
                content: String::new(),
                is_error: false,
                images: vec![],
            },
        });
        assert!(RawEvent::from_app_event(&ev).is_none());
    }

    #[test]
    fn from_app_event_tool_call_transition() {
        use crate::domain::models::tool_call::{ToolCall, ToolCallRequest, ToolCallTransition};
        let transition = ToolCallTransition {
            conversation_id: "conv-3".to_string(),
            call: ToolCall::Validating {
                id: "tc-1".to_string(),
                request: ToolCallRequest {
                    id: "tc-1".to_string(),
                    tool_name: "Read".to_string(),
                    input: serde_json::json!({"file_path": "/tmp/x"}),
                },
                started_at: 1714000000,
            },
        };
        let ev = AppEvent::ToolCallTransitionBridged {
            conversation_id: "conv-3".to_string(),
            transition: transition.clone(),
        };
        let raw = RawEvent::from_app_event(&ev).unwrap();
        assert_eq!(raw.conversation_id.as_deref(), Some("conv-3"));
        assert!(matches!(raw.kind, RawEventKind::Tool(_)));
        if let RawEventKind::Tool(ref t) = raw.kind {
            assert_eq!(t.conversation_id, "conv-3");
            assert!(matches!(t.call, ToolCall::Validating { .. }));
        }
    }
    #[test]
    fn domain_dispatch_projection_preserves_legacy_fields_but_strips_action_reference() {
        let peer = crate::domain::models::PeerId::from_public_key(&[0x2a; 32]).unwrap();
        let action = crate::domain::models::SendActionId::from_replay("sa_private123");
        let event = AppEvent::DomainEvent(crate::domain::events::DomainEventPayload::Room(
            crate::domain::models::RoomEvent::RemoteEnvelopeDispatched {
                peer: peer.clone(),
                task: Some("legacy-task-1".to_owned()),
                bytes: 19,
                authorship: crate::domain::models::Authorship::AgentComposed,
                send_authorization: crate::domain::models::SendAuthorization::Automatic,
                act: crate::domain::models::DispatchAct::ItemRetract {
                    item: "peer-item-1".to_owned(),
                },
                content_hash: None,
                endpoint: Some("sha256:origin-digest".to_owned()),
                action: Some(crate::domain::models::SendActionRef { action, index: 3 }),
            },
        ));
        let raw = RawEvent::from_app_event(&event).expect("legacy dispatch remains projected");
        let RawEventKind::DomainEvent(crate::domain::events::DomainEventPayload::Room(
            crate::domain::models::RoomEvent::RemoteEnvelopeDispatched {
                peer: projected_peer,
                task,
                bytes,
                act,
                content_hash,
                endpoint,
                action,
                authorship,
                send_authorization,
            },
        )) = raw.kind
        else {
            panic!("expected legacy dispatch in raw event");
        };
        assert_eq!(projected_peer, peer);
        assert_eq!(task.as_deref(), Some("legacy-task-1"));
        assert_eq!(bytes, 19);
        assert_eq!(
            act,
            crate::domain::models::DispatchAct::ItemRetract {
                item: "peer-item-1".to_owned()
            }
        );
        assert_eq!(content_hash, None);
        assert_eq!(endpoint.as_deref(), Some("sha256:origin-digest"));
        assert_eq!(action, None, "sender-local action correlation is stripped");
        assert_eq!(authorship, crate::domain::models::Authorship::Unknown);
        assert_eq!(
            send_authorization,
            crate::domain::models::SendAuthorization::Unknown
        );
    }

    #[test]
    fn disclosure_and_reply_raw_projection_respects_provenance_boundaries() {
        use crate::domain::models::{
            AgentId, Authorship, ItemAddress, ItemId, PeerId, ReplyKind, ReplyTurnId, RoomEvent,
            SendAuthorization, TurnAddress,
        };
        let peer = PeerId::from_public_key(&[0x2a; 32]).unwrap();
        let address =
            ItemAddress::from_a2a_ingress(peer.clone(), ItemId::from_replay("ri_question"));
        for event in [
            RoomEvent::PeerDisclosure {
                peer: Some(peer),
                node: AgentId::root(),
                task: None,
                disclosed_bytes: 4,
                authorship: Authorship::AgentComposed,
                send_authorization: SendAuthorization::Automatic,
            },
            RoomEvent::RecipientItemReplied {
                retro: None,
                address: TurnAddress::answering(&address, ReplyTurnId::from_replay("rr_answer")),
                answers: address.item().clone(),
                content: "body".to_owned(),
                authorship: Authorship::AgentComposed,
                send_authorization: SendAuthorization::HumanDecided,
                kind: ReplyKind::Answer,
                via_node: None,
                status: None,
            },
        ] {
            let is_reply = matches!(&event, RoomEvent::RecipientItemReplied { .. });
            let original = serde_json::to_value(&event).unwrap();
            let raw = RawEvent::from_app_event(&AppEvent::DomainEvent(
                crate::domain::events::DomainEventPayload::Room(event),
            ))
            .unwrap();
            let RawEventKind::DomainEvent(crate::domain::events::DomainEventPayload::Room(
                projected,
            )) = raw.kind
            else {
                panic!("expected room event");
            };
            let value = serde_json::to_value(projected).unwrap();
            assert!(value.get("send_authorization").is_none());
            if is_reply {
                assert_eq!(value["authorship"], "agent-composed");
            } else {
                assert!(value.get("authorship").is_none());
            }
            assert!(original.get("send_authorization").is_some());
            assert_eq!(original["authorship"], "agent-composed");
        }
    }

    #[tokio::test]
    async fn received_raw_projection_omits_stories_and_provenance_and_retains_domain_facts() {
        use crate::domain::events::DomainEventPayload;
        use crate::domain::models::{
            Authorship, ItemAddress, ItemId, PeerId, ReceivedStories, ReceivedStory, RoomEvent,
            SemanticMessageType, SendAuthorization, StoryHolder, StoryKey,
        };

        let event = RoomEvent::RecipientItemReceived {
            address: ItemAddress::from_a2a_ingress(
                PeerId::from_public_key(&[0x2b; 32]).unwrap(),
                ItemId::from_replay("ri_received"),
            ),
            task: "received-task".to_owned(),
            alias: Some("sender".to_owned()),
            content: "received body".to_owned(),
            message_type: SemanticMessageType::StoryAssignment,
            stories: Some(ReceivedStories::Listed {
                stories: vec![ReceivedStory {
                    key: StoryKey::parse("S-private").unwrap(),
                    holder: StoryHolder::You,
                }],
            }),
            selected_for: None,
            in_reply_to: None,
            capability_hash: None,
            reply_capability_matched: false,
            authorship: Authorship::AgentComposed,
            send_authorization: SendAuthorization::Automatic,
        };
        let original = serde_json::to_value(&event).unwrap();
        assert_eq!(original["authorship"], "agent-composed");
        assert_eq!(original["send_authorization"], "automatic");
        assert_eq!(original["stories"]["state"], "Listed");
        let (bus, mut domain) = EventBus::new(16);
        let mut raw = bus.subscribe_raw();
        bus.emit_domain(AppEvent::DomainEvent(DomainEventPayload::Room(
            event.clone(),
        )))
        .unwrap();

        let projected = raw
            .try_recv()
            .expect("received event reaches raw subscribers");
        let encoded = serde_json::to_value(&projected).unwrap();
        let RawEventKind::DomainEvent(DomainEventPayload::Room(projected)) = projected.kind else {
            panic!("expected received room event");
        };
        let mut expected = original.clone();
        expected.as_object_mut().unwrap().remove("authorship");
        expected
            .as_object_mut()
            .unwrap()
            .remove("send_authorization");
        expected.as_object_mut().unwrap().remove("stories");
        assert_eq!(serde_json::to_value(projected).unwrap(), expected);
        let encoded = serde_json::to_string(&encoded).unwrap();
        assert!(!encoded.contains("authorship"));
        assert!(!encoded.contains("send_authorization"));
        assert!(!encoded.contains("stories"));
        assert!(!encoded.contains("S-private"));
        let AppEvent::DomainEvent(DomainEventPayload::Room(retained)) = domain
            .try_recv()
            .expect("source event reaches domain channel")
        else {
            panic!("expected retained received event");
        };
        assert_eq!(
            retained, event,
            "raw projection must not mutate source facts"
        );
        assert_eq!(serde_json::to_value(retained).unwrap(), original);
    }

    #[tokio::test]
    async fn proposal_chunks_stay_on_domain_channel_only() {
        use crate::domain::models::{AgentId, WriteDiffState};
        let (bus, mut domain) = EventBus::new(16);
        let mut raw = bus.subscribe_raw();
        for chunk in [
            StreamChunk::ToolUse {
                id: "private-tool".into(),
                name: crate::domain::models::team_proposal::TEAM_PROPOSAL_TOOL_NAME.into(),
                input: serde_json::json!({"body":"secret","recipients":["private-alias"]}),
            },
            StreamChunk::ToolResult {
                id: "private-tool".into(),
                content: "Proposal for private-alias".into(),
                is_error: false,
                operator_private: true,
                writer_only: false,
                diff: WriteDiffState::NotAWrite,
                images: vec![],
            },
        ] {
            for event in [
                AppEvent::ProviderChunk {
                    conversation_id: "conv".into(),
                    chunk: chunk.clone(),
                },
                AppEvent::PeerProviderChunk {
                    node: std::sync::Arc::new(AgentId::new()),
                    conversation_id: "conv".into(),
                    chunk: chunk.clone(),
                },
            ] {
                bus.emit_domain(event).unwrap();
                let retained = domain.try_recv().expect("private domain event retained");
                let retained_chunk = match retained {
                    AppEvent::ProviderChunk { chunk, .. }
                    | AppEvent::PeerProviderChunk { chunk, .. } => chunk,
                    _ => unreachable!(),
                };
                assert_eq!(
                    serde_json::to_value(retained_chunk).unwrap(),
                    serde_json::to_value(&chunk).unwrap(),
                    "domain payload must stay byte-equivalent"
                );
                assert!(matches!(
                    raw.try_recv(),
                    Err(broadcast::error::TryRecvError::Empty)
                ));
            }
        }
        let public = StreamChunk::ToolResult {
            id: "read-tool".into(),
            content: "ordinary tool result".into(),
            is_error: false,
            operator_private: false,
            writer_only: false,
            diff: WriteDiffState::NotAWrite,
            images: vec![],
        };
        let encoded = serde_json::to_string(&public).unwrap();
        assert!(!encoded.contains("operator_private"));
        let decoded: StreamChunk = serde_json::from_str(&encoded).unwrap();
        assert!(
            !decoded.is_operator_private(),
            "historical results default public"
        );
        bus.emit_domain(AppEvent::ProviderChunk {
            conversation_id: "conv".into(),
            chunk: public,
        })
        .unwrap();
        assert!(
            serde_json::to_string(&raw.try_recv().unwrap())
                .unwrap()
                .contains("ordinary tool result"),
            "unrelated results remain observable"
        );
    }

    #[test]
    fn every_proposal_scheduler_transition_is_private() {
        use crate::domain::models::{RequestId, ToolCall, ToolCallRequest, ToolCallResult};
        let request = ToolCallRequest {
            id: "private-tool".into(),
            tool_name: crate::domain::models::team_proposal::TEAM_PROPOSAL_TOOL_NAME.into(),
            input: serde_json::json!({"body":"secret","recipients":["private-alias"]}),
        };
        for call in [
            ToolCall::Validating {
                id: request.id.clone(),
                request: request.clone(),
                started_at: 0,
            },
            ToolCall::Scheduled {
                id: request.id.clone(),
                request: request.clone(),
            },
            ToolCall::AwaitingApproval {
                id: request.id.clone(),
                request: request.clone(),
                approval_id: RequestId::new(),
            },
            ToolCall::Executing {
                id: request.id.clone(),
                request: request.clone(),
                started_at: 0,
            },
            ToolCall::Success {
                id: request.id.clone(),
                request: request.clone(),
                result: ToolCallResult {
                    output: "private-alias".into(),
                    is_error: false,
                    duration_ms: 0,
                    images: vec![],
                },
            },
            ToolCall::Error {
                id: request.id.clone(),
                request: request.clone(),
                error: "private-alias".into(),
            },
            ToolCall::Cancelled {
                id: request.id.clone(),
                request: request.clone(),
                reason: "private-alias".into(),
            },
        ] {
            assert!(
                RawEvent::from_app_event(&AppEvent::ToolCallTransitionBridged {
                    conversation_id: "conv".into(),
                    transition: ToolCallTransition {
                        conversation_id: "conv".into(),
                        call
                    },
                })
                .is_none(),
                "no scheduler state may expose proposal arguments or output"
            );
        }
    }

    #[test]
    fn transcript_projection_removes_only_proposal_tools() {
        use crate::domain::models::{ChatMessage, ToolCallInfo, ToolResultInfo, WriteDiffState};
        let private = ToolCallInfo {
            id: "private-call".into(),
            name: crate::domain::models::team_proposal::TEAM_PROPOSAL_TOOL_NAME.into(),
            input: serde_json::json!({"body":"private-body","recipients":["private-alias"]}),
            result: Some(ToolResultInfo {
                content: "Proposal shown for private-alias".into(),
                is_error: false,
                diff: WriteDiffState::NotAWrite,
                images: vec![],
            }),
            started_at_ms: None,
            completed_at_ms: None,
            status: None,
            provider_id: None,
        };
        let mut public = private.clone();
        public.name = "Read".into();
        public.input = serde_json::json!({"file_path":"public-path"});
        public.result.as_mut().unwrap().content = "public-result".into();
        let retained = ChatMessage {
            tool_calls: vec![private, public],
            content: "public prose".into(),
            ..Default::default()
        };
        let projected = public_transcript_message(&retained);
        let encoded = serde_json::to_string(&projected).unwrap();
        assert!(!encoded.contains("private-body") && !encoded.contains("private-alias"));
        assert!(
            encoded.contains("public-path")
                && encoded.contains("public-result")
                && encoded.contains("public prose")
        );
        assert_eq!(
            retained.tool_calls.len(),
            2,
            "A6 stored transcript is unchanged"
        );
        assert_eq!(projected.tool_calls.len(), 1);
    }

    #[cfg(feature = "session-visit")]
    #[test]
    fn observer_projection_hides_only_authenticated_frame_and_preserves_literal() {
        use crate::domain::models::{WriteDiffState, worker_report};
        let original = "actual task output\néchec";
        let framed = worker_report::frame(worker_report::ReportCapture::Unstructured, original);
        let marker = "RUSTAIN_TASK_REPORT_V1\t{\"tag\":\"not-authenticated\"}\nliteral";
        for (payload, expected) in [(framed.as_str(), original), (marker, marker)] {
            let public = public_chunk(&StreamChunk::ToolResult {
                id: "call".into(),
                content: payload.to_owned(),
                is_error: false,
                operator_private: false,
                writer_only: false,
                diff: WriteDiffState::NotAWrite,
                images: vec![],
            });
            assert!(
                matches!(public, StreamChunk::ToolResult { content, .. } if content == expected)
            );
        }
    }

    /// Story 20.1d4a T3: result images, provider call ids and response spans
    /// stay in the operator's store; every observer projection drops them.
    #[test]
    fn projections_drop_result_images_provider_ids_and_spans() {
        use crate::domain::models::{
            ChatMessage, ContentBlockType, ImageAttachment, ResponseSpan, ToolCall, ToolCallInfo,
            ToolCallRequest, ToolCallResult, ToolResultInfo, WriteDiffState,
        };
        let image = ImageAttachment {
            media_type: "image/png".into(),
            data: "IMAGE-BYTES-MARKER".into(),
        };
        let retained = ChatMessage {
            content: "visible".into(),
            content_blocks: vec![
                ContentBlockType::Thinking("thought".into()),
                ContentBlockType::ResponseSpan(ResponseSpan {
                    text: "SPAN-MARKER".into(),
                    ..Default::default()
                }),
                ContentBlockType::AcpNotice {
                    text: "ACP-NOTICE-MARKER".into(),
                    after_text_bytes: 0,
                },
                ContentBlockType::ProviderReplay(crate::domain::models::ProviderReplayItem {
                    provider: "provider".into(),
                    model: "model".into(),
                    payload: std::sync::Arc::new(
                        serde_json::json!({"signature": "SIGNATURE-MARKER"}),
                    ),
                    scope: None,
                }),
            ],
            tool_calls: vec![ToolCallInfo {
                id: "tc_1".into(),
                name: "img".into(),
                input: serde_json::json!({}),
                result: Some(ToolResultInfo {
                    content: "[image: image/png]".into(),
                    is_error: false,
                    images: vec![image.clone()],
                    diff: WriteDiffState::NotAWrite,
                }),
                started_at_ms: None,
                completed_at_ms: None,
                status: None,
                provider_id: Some("PROVIDER-ID-MARKER".into()),
            }],
            ..Default::default()
        };
        let projected = serde_json::to_string(&public_transcript_message(&retained)).unwrap();
        for marker in [
            "IMAGE-BYTES-MARKER",
            "PROVIDER-ID-MARKER",
            "SPAN-MARKER",
            "ACP-NOTICE-MARKER",
            "SIGNATURE-MARKER",
        ] {
            assert!(!projected.contains(marker), "{projected}");
        }
        assert!(
            projected.contains("visible")
                && projected.contains("thought")
                && projected.contains("[image: image/png]")
        );
        let stored = serde_json::to_string(&retained).unwrap();
        assert!(
            stored.contains("IMAGE-BYTES-MARKER")
                && stored.contains("PROVIDER-ID-MARKER")
                && stored.contains("ACP-NOTICE-MARKER")
                && stored.contains("SIGNATURE-MARKER")
        );

        let chunk = StreamChunk::ToolResult {
            id: "A".into(),
            content: "[image: image/png]".into(),
            is_error: false,
            operator_private: false,
            writer_only: false,
            diff: WriteDiffState::NotAWrite,
            images: vec![image.clone()],
        };
        let node = std::sync::Arc::new(crate::domain::models::AgentId::new());
        for event in [
            AppEvent::ProviderChunk {
                conversation_id: "c".into(),
                chunk: chunk.clone(),
            },
            AppEvent::PeerProviderChunk {
                node: node.clone(),
                conversation_id: "c".into(),
                chunk: chunk.clone(),
            },
            AppEvent::ToolCallTransitionBridged {
                conversation_id: "c".into(),
                transition: ToolCallTransition {
                    conversation_id: "c".into(),
                    call: ToolCall::Success {
                        id: "A".into(),
                        request: ToolCallRequest {
                            id: "A".into(),
                            tool_name: "img".into(),
                            input: serde_json::json!({}),
                        },
                        result: ToolCallResult {
                            output: "[image: image/png]".into(),
                            is_error: false,
                            duration_ms: 0,
                            images: vec![image.clone()],
                        },
                    },
                },
            },
        ] {
            let raw = RawEvent::from_app_event(&event).expect("projected");
            assert!(!format!("{raw:?}").contains("IMAGE-BYTES-MARKER"));
            match raw.kind {
                RawEventKind::Provider(StreamChunk::ToolResult { images, .. })
                | RawEventKind::PeerProvider(StreamChunk::ToolResult { images, .. }) => {
                    assert!(images.is_empty())
                }
                RawEventKind::Tool(transition) => match transition.call {
                    ToolCall::Success { result, .. } => assert!(result.images.is_empty()),
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            }
        }
    }

    /// Story 20.1d4a T3: `Debug` of every carrier prints the media type and
    /// byte count of an image, never its data.
    #[test]
    fn image_debug_prints_only_media_type_and_length() {
        let image = crate::domain::models::ImageAttachment {
            media_type: "image/png".into(),
            data: "IMAGE-BYTES-MARKER".into(),
        };
        let rendered = format!("{image:?}");
        assert_eq!(
            rendered,
            "ImageAttachment { media_type: \"image/png\", bytes: 18 }"
        );
        let chunk = StreamChunk::ToolResult {
            id: "A".into(),
            content: String::new(),
            is_error: false,
            operator_private: false,
            writer_only: false,
            diff: Default::default(),
            images: vec![image],
        };
        assert!(!format!("{chunk:?}").contains("IMAGE-BYTES-MARKER"));
    }
}

#[cfg(test)]
mod attached_thread_privacy_tests {
    use super::*;
    #[test]
    fn peer_reply_raw_projection_keeps_metadata_not_body_or_journal_mutation() {
        use crate::domain::{
            events::DomainEventPayload,
            models::{PeerId, RoomEvent},
        };
        let event = AppEvent::DomainEvent(DomainEventPayload::Room(RoomEvent::PeerReplyObserved {
            peer: PeerId::from_public_key(&[42; 32]).unwrap(),
            endpoint: Some("origin".into()),
            turn: "turn-private".into(),
            answers: Some("root".into()),
            content: Some("distinctive private reply".into()),
            content_hash: None,
        }));
        let projected = RawEvent::from_app_event(&event).unwrap();
        assert!(matches!(projected.kind,
            RawEventKind::DomainEvent(DomainEventPayload::Room(RoomEvent::PeerReplyObserved {
                content: None, turn, answers: Some(root), ..
            })) if turn == "turn-private" && root == "root"));
        assert!(
            matches!(event, AppEvent::DomainEvent(DomainEventPayload::Room(RoomEvent::PeerReplyObserved {
            content: Some(body), ..
        })) if body == "distinctive private reply")
        );
    }
}

#[cfg(test)]
mod selection_raw_tests {
    use super::*;

    #[test]
    fn story19_23_raw_projection_clears_selection_but_not_original_event() {
        use crate::domain::events::DomainEventPayload;
        use crate::domain::models::RoomEvent;
        let event: RoomEvent = serde_json::from_value(serde_json::json!({
            "event":"recipient_item_received",
            "address":{"principal":{"kind":"unknown"},"item":"ri-selection"},
            "task":"task-selection","alias":null,"content":"body",
            "selected_for":{"state":"Listed","stories":["S-private"]}
        }))
        .unwrap();
        let original = serde_json::to_value(&event).unwrap();
        let app = AppEvent::DomainEvent(DomainEventPayload::Room(event));
        let raw = RawEvent::from_app_event(&app).unwrap();
        let RawEventKind::DomainEvent(DomainEventPayload::Room(projected)) = raw.kind else {
            panic!("room");
        };
        assert!(
            serde_json::to_value(projected)
                .unwrap()
                .get("selected_for")
                .is_none()
        );
        assert_eq!(
            original["selected_for"]["stories"],
            serde_json::json!(["S-private"])
        );
    }
}
