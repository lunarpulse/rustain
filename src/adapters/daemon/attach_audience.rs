//! Story C-3 (AD-12) — who may see which attach frames.
//!
//! The daemon fans every bus event with a raw projection out to both audiences,
//! TrustedLocal and Peer. MCP connection status carries connection error text
//! (a spawn failure names the configured command), so those frames go to
//! TrustedLocal attachments only. The channel adapter's link state (Story C-12
//! AC4) is operator health, not peer business, so it is withheld the same way.
//! Lives in its own module, with the frame variant name helper moved out of
//! `server.rs`, so the A-15 ratchet (`server.rs` never grows) holds.

use super::protocol::DaemonFrame;
use crate::infrastructure::runtime::event_bus::RawEventKind;

/// Whether `frame` must NOT be sent to a Peer-tier attachment: exactly the
/// `McpConnectionStateChanged`, `McpCatalogChanged` and `ChannelLinkChanged`
/// events.
pub(super) fn withheld_from_peer(frame: &DaemonFrame) -> bool {
    matches!(
        frame,
        DaemonFrame::Event(event)
            if matches!(
                event.kind,
                RawEventKind::McpConnectionStateChanged { .. }
                    | RawEventKind::McpCatalogChanged { .. }
                    | RawEventKind::ChannelLinkChanged { .. }
            )
    )
}

/// Whether `event` is a lifecycle or status change of a subagent node (it names the agent).
pub(super) fn is_subagent_capability(event: &crate::domain::events::CapabilityEvent) -> bool {
    use crate::domain::events::CapabilityEvent;
    match event {
        CapabilityEvent::Registered { capability }
        | CapabilityEvent::Deregistered { capability } => capability.protocol == "subagent",
        CapabilityEvent::Updated { new, .. } => new.protocol == "subagent",
    }
}

/// Room events a read-only mirror or a Peer may see: the peer-interaction family (envelopes,
/// disclosure, consent, admission, recipient items, replies). `RawEvent::from_app_event` already
/// projects them for these audiences (sender-local authorship and authorization facts, reply
/// bodies and story selections are stripped, the sender-local team-send records are dropped), and
/// shipped mirror and Peer features read them. Orchestration events that name a local agent
/// (node lifecycle, waves, approvals, patches, tickets, roles, engagement, visits) are the
/// writer's alone. The match is exhaustive: a new `RoomEvent` must be classified here.
fn room_event_for_restricted(event: &crate::domain::models::RoomEvent) -> bool {
    use crate::domain::models::RoomEvent;
    match event {
        RoomEvent::RemoteEnvelopeDispatched { .. }
        | RoomEvent::RemoteEnvelopeAccepted { .. }
        | RoomEvent::RemoteEnvelopeRejected { .. }
        | RoomEvent::PeerFrameAttempted { .. }
        | RoomEvent::PeerDisclosure { .. }
        | RoomEvent::AutoResponseRetracted { .. }
        | RoomEvent::PeerDraftResolved { .. }
        | RoomEvent::PeerInteractionSurfaced { .. }
        | RoomEvent::PeerDigestFlushed { .. }
        | RoomEvent::ConsentGranted { .. }
        | RoomEvent::ConsentRevoked { .. }
        | RoomEvent::PeerAdmissionRecorded { .. }
        | RoomEvent::PeerEquivocated { .. }
        | RoomEvent::PeerTopicHandlesReceived { .. }
        | RoomEvent::RecipientItemReceived { .. }
        | RoomEvent::RecipientItemAcknowledged { .. }
        | RoomEvent::RecipientItemRemoved { .. }
        | RoomEvent::RecipientItemRetracted { .. }
        | RoomEvent::RecipientItemReplied { .. }
        | RoomEvent::PeerReplyObserved { .. }
        | RoomEvent::Unrecognized => true,
        RoomEvent::NodeRegistered { .. }
        | RoomEvent::NodeStateChanged { .. }
        | RoomEvent::WaveStarted { .. }
        | RoomEvent::WaveCompleted { .. }
        | RoomEvent::AdmissionDeferred { .. }
        | RoomEvent::ArtifactCreated { .. }
        | RoomEvent::ApprovalRequested { .. }
        | RoomEvent::ApprovalResolved { .. }
        | RoomEvent::PatchCaptured { .. }
        | RoomEvent::PatchReviewed { .. }
        | RoomEvent::HostBoundUnavailable { .. }
        | RoomEvent::McpTaskBound { .. }
        | RoomEvent::TicketAssigned { .. }
        | RoomEvent::TicketResolved { .. }
        | RoomEvent::RoomRoleGranted { .. }
        | RoomEvent::RoomRoleRevoked { .. }
        | RoomEvent::PatchApplyStarted { .. }
        | RoomEvent::PatchApplyResolved { .. }
        | RoomEvent::PatchApplyInspected { .. }
        | RoomEvent::TeamSendActionRecorded { .. }
        | RoomEvent::TeamSendRecipientSettled { .. }
        | RoomEvent::VisitTurnRecorded { .. }
        | RoomEvent::VisitLinked { .. }
        | RoomEvent::LocalEngagement { .. }
        | RoomEvent::ObligationUncertain { .. } => false,
    }
}

/// Whether an event of this kind may reach a read-only mirror or a Peer: only the kinds on
/// this list, which name no local agent (no label, no agent id, no delivery receipt of one).
/// The match is exhaustive on purpose: a new `RawEventKind` does not compile until someone
/// decides which audience may see it, and the default for a restricted audience is no.
///
/// What the restricted audiences rely on today and keeps: the streamed conversation
/// (`Provider`, `PeerProvider`, `PeerSystemNotice`, `SystemNotice`, `Tool`), the permission
/// mode, config reload results, MCP and A2A catalogue/connection state, the channel link
/// state, the peer-interaction room events (see [`room_event_for_restricted`]) and
/// `TransparencyJournalFailed`. Peers additionally lose the
/// operator-health kinds through [`withheld_from_peer`].
fn identity_free(kind: &RawEventKind) -> bool {
    use crate::domain::events::DomainEventPayload;
    match kind {
        RawEventKind::Provider(_)
        | RawEventKind::PeerProvider(_)
        | RawEventKind::PeerSystemNotice { .. }
        | RawEventKind::ModeChanged(_)
        | RawEventKind::SystemNotice { .. }
        | RawEventKind::Tool(_)
        | RawEventKind::ConfigReloaded { .. }
        | RawEventKind::McpConnectionStateChanged { .. }
        | RawEventKind::McpCatalogChanged { .. }
        | RawEventKind::ChannelLinkChanged { .. } => true,
        #[cfg(feature = "a2a")]
        RawEventKind::A2aCatalogChanged { .. } => true,
        RawEventKind::DomainEvent(DomainEventPayload::Room(room)) => {
            room_event_for_restricted(room)
        }
        RawEventKind::DomainEvent(DomainEventPayload::TransparencyJournalFailed { .. }) => true,
        // Agent identities: the registry's capability events, the child-to-parent envelopes
        // and delivery receipts (sender and recipient agent ids), the roster frame (which
        // the roster publisher addresses by mode itself) and approval runtime events.
        RawEventKind::Capability(_)
        | RawEventKind::Subagent(_)
        | RawEventKind::AgentRoster(_)
        | RawEventKind::Approval(_) => false,
    }
}

/// Story 26.5: an event frame that may name a local agent is the writer's alone. A read-only
/// mirror and a Peer are told the roster counts (or nothing) by the roster frame instead.
/// Non-event frames are decided elsewhere.
pub(super) fn writer_only(frame: &DaemonFrame) -> bool {
    match frame {
        DaemonFrame::Event(event) => {
            !identity_free(&event.kind)
                // A delegated worker's answer may quote what the operator told it in private
                // (Story 26.11): the stream carries it to the writer only.
                || matches!(&event.kind, RawEventKind::Provider(chunk) if chunk.is_writer_only())
        }
        _ => false,
    }
}

/// A Peer attachment is sent the delivery or refusal receipt of its own envelope: the receipt
/// whose recipient lies in the attaching peer's own identity namespace (the namespace rule the
/// front door enforces on every frame it admits). No other peer, and no mirror, is sent it.
pub(super) fn own_receipt(
    frame: &DaemonFrame,
    principal: Option<&crate::domain::models::PeerId>,
) -> bool {
    use crate::domain::models::SubagentEvent;
    let (DaemonFrame::Event(event), Some(principal)) = (frame, principal) else {
        return false;
    };
    let RawEventKind::Subagent(envelope) = &event.kind else {
        return false;
    };
    matches!(
        envelope.event,
        SubagentEvent::MessageDelivered { .. } | SubagentEvent::MessageRefused { .. }
    ) && crate::adapters::rap::recipient_rooted_at(&envelope.agent_id, principal)
}

pub(super) fn frame_variant_name(frame: &DaemonFrame) -> &'static str {
    match frame {
        DaemonFrame::AttachChallenge { .. } => "AttachChallenge",
        DaemonFrame::AttachAck { .. } => "AttachAck",
        DaemonFrame::Event(_) => "Event",
        DaemonFrame::ToolEventWithheld { .. } => "ToolEventWithheld",
        DaemonFrame::FrameTooLarge { .. } => "FrameTooLarge",
        DaemonFrame::PeerRowOperation(_) => "PeerRowOperation",
        DaemonFrame::History { .. } => "History",
        DaemonFrame::ApprovalRequest { .. } => "ApprovalRequest",
        DaemonFrame::ApprovalInputChunk { .. } => "ApprovalInputChunk",
        DaemonFrame::ApprovalInputComplete { .. } => "ApprovalInputComplete",
        DaemonFrame::ApprovalRefused { .. } => "ApprovalRefused",
        DaemonFrame::ApprovalClosed { .. } => "ApprovalClosed",
        DaemonFrame::ConsolidationProposed { .. } => "ConsolidationProposed",
        DaemonFrame::PeerAccepted { .. } => "PeerAccepted",
        DaemonFrame::PeerShareResult { .. } => "PeerShareResult",
        DaemonFrame::PeerOwnerResult { .. } => "PeerOwnerResult",
        DaemonFrame::HeldPeerMessages { .. } => "HeldPeerMessages",
        DaemonFrame::CreateRoomResult { .. } => "CreateRoomResult",
        DaemonFrame::RoomResult { .. } => "RoomResult",
        DaemonFrame::RoomBody { .. } => "RoomBody",
        DaemonFrame::RoomInviteResult { .. } => "RoomInviteResult",
        DaemonFrame::RoomsSwitchResult { .. } => "RoomsSwitchResult",
        DaemonFrame::FallbackReview { .. } => "FallbackReview",
        DaemonFrame::FallbackAnswered { .. } => "FallbackAnswered",
        DaemonFrame::RoomInvites { .. } => "RoomInvites",
        DaemonFrame::RoomInviteNotice { .. } => "RoomInviteNotice",
        DaemonFrame::RoomNotice { .. } => "RoomNotice",
        DaemonFrame::SessionsResult { .. } => "SessionsResult",
        DaemonFrame::ShareResult { .. } => "ShareResult",
        DaemonFrame::Roster { .. } => "Roster",
        DaemonFrame::RosterResult { .. } => "RosterResult",
        DaemonFrame::InstructResult { .. } => "InstructResult",
        DaemonFrame::ShareReader { .. } => "ShareReader",
        DaemonFrame::PairState { .. } => "PairState",
        DaemonFrame::PairNotice { .. } => "PairNotice",
        DaemonFrame::RecipientActionResult { .. } => "RecipientActionResult",
        DaemonFrame::RecipientContextState { .. } => "RecipientContextState",
        DaemonFrame::TeamProposal { .. } => "TeamProposal",
        DaemonFrame::TeamProposalClosed { .. } => "TeamProposalClosed",
        DaemonFrame::TeamSendStarted { .. } => "TeamSendStarted",
        DaemonFrame::TeamSendSettled { .. } => "TeamSendSettled",
        DaemonFrame::TeamViewChunk { .. } => "TeamViewChunk",
        DaemonFrame::TeamViewDone { .. } => "TeamViewDone",
        DaemonFrame::TeamRetractPreviewed { .. } => "TeamRetractPreviewed",
        DaemonFrame::TeamRetractAnswered { .. } => "TeamRetractAnswered",
        DaemonFrame::TeamStatusResult { .. } => "TeamStatusResult",
        DaemonFrame::SenderConsentRevoked { .. } => "SenderConsentRevoked",
        DaemonFrame::ActiveTurn { .. } => "ActiveTurn",
        DaemonFrame::InterruptResult { .. } => "InterruptResult",
        DaemonFrame::EffortResult { .. } => "EffortResult",
        DaemonFrame::SteerOutcome { .. } => "SteerOutcome",
        DaemonFrame::Detached => "Detached",
        DaemonFrame::Error(_) => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{ChannelLinkState, McpConnectionState, NoticeLevel, StreamChunk};
    use crate::infrastructure::runtime::event_bus::RawEvent;

    fn event(kind: RawEventKind) -> DaemonFrame {
        DaemonFrame::Event(RawEvent {
            conversation_id: None,
            timestamp_ms: 1,
            kind,
        })
    }

    #[test]
    fn story26_5_a_restricted_audience_is_sent_only_the_identity_free_kinds() {
        use crate::domain::models::{AgentId, MessageKind, SubagentEnvelope, SubagentEvent};
        // Allowed: the streamed conversation and operator-visible state.
        for kind in [
            RawEventKind::SystemNotice {
                level: NoticeLevel::Info,
                message: "m".into(),
            },
            RawEventKind::ChannelLinkChanged {
                adapter: "slack".into(),
                state: ChannelLinkState::Connected,
            },
        ] {
            assert!(!writer_only(&event(kind)));
        }
        // Denied: anything that names an agent, including a peer delivery receipt.
        let receipt = SubagentEnvelope::new(
            "parent",
            AgentId::parse("peer/recipient").expect("id"),
            MessageKind::PeerMessage,
            SubagentEvent::MessageDelivered {
                correlation_id: crate::domain::models::CorrelationId::new("c"),
            },
        );
        assert!(writer_only(&event(RawEventKind::Subagent(receipt))));
        // A frame that is not an event is decided elsewhere.
        assert!(!writer_only(&DaemonFrame::Detached));
    }

    #[test]
    fn operator_health_events_are_withheld_from_peers_and_nothing_else_is() {
        assert!(withheld_from_peer(&event(
            RawEventKind::McpConnectionStateChanged {
                server_id: "s".into(),
                state: McpConnectionState::NotConnected,
                source_profile: None,
            }
        )));
        assert!(withheld_from_peer(&event(
            RawEventKind::McpCatalogChanged {
                server_id: "s".into(),
                tool_count: 2,
            }
        )));
        for state in [
            ChannelLinkState::Connecting,
            ChannelLinkState::Connected,
            ChannelLinkState::Reconnecting,
            ChannelLinkState::Offline,
        ] {
            assert!(withheld_from_peer(&event(
                RawEventKind::ChannelLinkChanged {
                    adapter: "slack".into(),
                    state,
                }
            )));
        }
        assert!(!withheld_from_peer(&event(RawEventKind::Provider(
            StreamChunk::Text {
                content: "hi".into(),
                parent_tool_use_id: None,
            }
        ))));
        assert!(!withheld_from_peer(&event(RawEventKind::SystemNotice {
            level: NoticeLevel::Info,
            message: "note".into(),
        })));
        assert!(!withheld_from_peer(&DaemonFrame::Detached));
    }
}
