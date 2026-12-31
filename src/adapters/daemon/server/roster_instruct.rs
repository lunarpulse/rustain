//! The writer's instruction to one running local child (Story 26.5, protocol 30).
//!
//! The act is the one the standalone terminal's instruction editor performs, with the same
//! authority the daemon applies to every other writer act: the connection must be
//! trusted-local, read-write and hold the writer lease at the moment of the effect (a read-only
//! mirror, a peer connection or a connection that lost the lease is refused before the registry
//! is touched), and the daemon resolves the child itself. Only a running node of the daemon's
//! own that this host owns is instructed; a paired peer's node, a node that has settled and a
//! name the registry does not know are each refused in words the operator sees, and nothing is
//! sent. The text travels private: it is never printed, logged or kept here.

use super::{AttachMode, AttachServer, ConnectionTier};
use crate::adapters::daemon::protocol::DaemonFrame;
use crate::adapters::daemon::roster_wire::{
    INSTRUCT_MAX_BYTES, INSTRUCT_MAX_CORRELATION, InstructOutcome, NOT_WRITER_WORDS, PEER_WORDS,
};
use crate::adapters::share::PrivateText;
use crate::domain::models::subagent_view::OwnershipKind;
use crate::domain::models::{
    AgentId, AgentMessage, CorrelationId, Envelope, MessageHeader, MessageKind, NodeState,
};
use crate::infrastructure::subagent::NodeHandle;

/// The sentence for a child the registry does not know.
pub const UNKNOWN_WORDS: &str = "That agent is not running here. Nothing was sent.";
/// The sentence for a child that has settled (finished, failed or cancelled).
pub const SETTLED_WORDS: &str = "That agent has finished. Nothing was sent.";
/// The sentence for a node this host does not own (a paired peer's).
pub const NOT_OWNED_WORDS: &str = "That agent is not one of this daemon's own. Nothing was sent.";
/// The sentence for a child that is alive but not running (waiting, suspended or resuming).
pub const NOT_RUNNING_WORDS: &str = "That agent is not running right now. Nothing was sent.";
/// The sentence for an instruction the daemon will not carry (empty or too long).
pub const BAD_TEXT_WORDS: &str = "The instruction is empty or too long. Nothing was sent.";
/// The sentence for a child whose mailbox refused the hand-over.
pub const NOT_TAKEN_WORDS: &str = "That agent did not take the instruction. Nothing was sent.";

fn refused(reason: &str) -> InstructOutcome {
    InstructOutcome::Refused {
        reason: reason.to_owned(),
    }
}

impl AttachServer {
    /// Serve one `ClientFrame::InstructChild` and answer it to its own connection.
    pub(super) async fn instruct_frame(
        &self,
        conn_id: u64,
        request: u32,
        correlation: String,
        agent_id: AgentId,
        text: PrivateText,
    ) {
        let outcome = self
            .instruct_child(conn_id, &correlation, &agent_id, &text)
            .await;
        self.send_to(
            conn_id,
            DaemonFrame::InstructResult {
                request,
                correlation,
                outcome,
            },
        )
        .await;
    }

    /// One instruction to a child, from connection `conn_id`.
    pub async fn instruct_child(
        &self,
        conn_id: u64,
        correlation: &str,
        agent_id: &AgentId,
        text: &PrivateText,
    ) -> InstructOutcome {
        let Some((mode, tier)) = self.conn_standing(conn_id).await else {
            return refused(NOT_WRITER_WORDS);
        };
        if tier != ConnectionTier::TrustedLocal {
            return refused(PEER_WORDS);
        }
        if mode != AttachMode::ReadWrite || !self.writer_lease_live(conn_id) {
            return refused(NOT_WRITER_WORDS);
        }
        let body = text.expose();
        if body.trim().is_empty()
            || body.len() > INSTRUCT_MAX_BYTES
            || correlation.is_empty()
            || correlation.len() > INSTRUCT_MAX_CORRELATION
        {
            return refused(BAD_TEXT_WORDS);
        }
        let Some(target) = self.node_tree.delivery_target(agent_id).await else {
            return refused(UNKNOWN_WORDS);
        };
        if target.ownership != OwnershipKind::Owned
            || !matches!(target.handle, NodeHandle::Local { .. })
        {
            return refused(NOT_OWNED_WORDS);
        }
        if target.state.is_terminal() {
            return refused(SETTLED_WORDS);
        }
        if target.state != NodeState::Running || target.awaiting_resume {
            return refused(NOT_RUNNING_WORDS);
        }
        // The final check, immediately before the instruction leaves.
        if !self.writer_lease_live(conn_id) {
            return refused(NOT_WRITER_WORDS);
        }
        let envelope = Envelope::new(
            MessageHeader {
                sender: AgentId::local_operator(),
                recipient: agent_id.clone(),
                correlation_id: CorrelationId::new(correlation),
                kind: MessageKind::PeerMessage,
                message_type: Default::default(),
                sequence: None,
                verified_peer_id: None,
            },
            AgentMessage::new(body),
        );
        let bus = self.peer_bus.load_full();
        match bus.deliver(agent_id, envelope).await {
            Ok(_) => InstructOutcome::Accepted,
            Err(crate::domain::ports::DeliveryError::NotFound(_)) => refused(UNKNOWN_WORDS),
            Err(crate::domain::ports::DeliveryError::Refused(
                crate::domain::models::RefuseReason::TerminalState,
            )) => refused(SETTLED_WORDS),
            Err(_) => refused(NOT_TAKEN_WORDS),
        }
    }
}

#[cfg(test)]
#[path = "roster_instruct_tests.rs"]
mod tests;
