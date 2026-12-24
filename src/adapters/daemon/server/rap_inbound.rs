//! RAP is a one-way message rail: admission is shared, replies are not.
use super::*;
use std::sync::Weak;

use async_trait::async_trait;

use crate::adapters::conversation::receiver::{
    Admission, ConversationReceiver, SenderConsent, VerifiedArrival,
};
use crate::adapters::conversation::scheduler::{
    ConversationScheduler, ConversationTurnPort, RunningTurn,
};
use crate::domain::models::conversation_delivery::{
    AskAddressee, AskHandle, Cursor, DeliveryReceipt, GrantId, LocalPrincipal, ReadHandle,
    RefusalReason, SessionIncarnation, WatchResult,
};
use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant};
use crate::domain::services::conversation_mailbox::{Boundary, IngestOutcome};

pub(super) struct DaemonPeerConsumer {
    server: Weak<AttachServer>,
}

impl DaemonPeerConsumer {
    pub(super) fn new(server: Weak<AttachServer>) -> Self {
        Self { server }
    }

    /// Enforced sender consent for `peer`: the writer's own consent card, nothing
    /// derived from the text it shows.
    async fn consent_for(
        &self,
        peer_id: &PeerId,
        preview: &str,
        require_enforcement: bool,
    ) -> Result<crate::adapters::rap::VerifiedPeerConsent, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "daemon peer consumer is shutting down".to_string())?;
        if !crate::domain::ports::InboundPeerRuntime::enforces_sender_consent(server.as_ref()) {
            // The legacy one-way message keeps its own behaviour when no consent
            // manager exists. Conversation content never does: an absent manager is
            // not a grant, so nothing is admitted without an enforced decision.
            if require_enforcement {
                return Err("sender consent cannot be enforced on this host".to_owned());
            }
            return Ok(crate::adapters::rap::VerifiedPeerConsent::Accept);
        }
        let ticket = crate::domain::ports::InboundPeerRuntime::request_admission_approval(
            server.as_ref(),
            &PolicyPrincipal::rap(peer_id.clone()),
            preview,
        )
        .await
        .map_err(|error| error.to_string())?;
        match ticket.decision.await {
            Ok(crate::domain::ports::InboundApprovalDecision::AllowOnce)
            | Ok(crate::domain::ports::InboundApprovalDecision::AllowAlways) => {
                Ok(crate::adapters::rap::VerifiedPeerConsent::Accept)
            }
            Ok(crate::domain::ports::InboundApprovalDecision::Decline) | Err(_) => {
                Ok(crate::adapters::rap::VerifiedPeerConsent::Decline)
            }
            Ok(crate::domain::ports::InboundApprovalDecision::RuntimeShutdown) => {
                Err("daemon peer consumer is shutting down".to_owned())
            }
        }
    }
}

#[async_trait::async_trait]
impl SenderConsent for DaemonPeerConsumer {
    async fn conversation_consent(
        &self,
        peer: &PeerId,
        preview: &str,
    ) -> Result<crate::adapters::rap::VerifiedPeerConsent, String> {
        self.consent_for(peer, preview, true).await
    }
}

#[async_trait::async_trait]
impl crate::adapters::rap::VerifiedPeerConsumer for DaemonPeerConsumer {
    async fn consent(
        &self,
        _recipient: &AgentId,
        content: &AgentMessage,
        peer_id: &PeerId,
    ) -> Result<crate::adapters::rap::VerifiedPeerConsent, String> {
        self.consent_for(peer_id, &content.content, false).await
    }

    async fn ingest(
        &self,
        recipient: &AgentId,
        content: AgentMessage,
        peer_id: &PeerId,
    ) -> Result<(), String> {
        self.ingest_with_policy(
            recipient,
            content,
            peer_id,
            crate::domain::ports::PeerResponsePolicy::default(),
        )
        .await
    }

    async fn ingest_with_policy(
        &self,
        recipient: &AgentId,
        content: AgentMessage,
        peer_id: &PeerId,
        response_policy: crate::domain::ports::PeerResponsePolicy,
    ) -> Result<(), String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "daemon peer consumer is shutting down".to_string())?;
        server
            .notify_rap_message(
                recipient.clone(),
                content.content,
                peer_id.clone(),
                response_policy,
            )
            .await
    }
}

impl AttachServer {
    async fn notify_rap_message(
        &self,
        recipient: AgentId,
        text: String,
        peer_id: PeerId,
        response_policy: crate::domain::ports::PeerResponsePolicy,
    ) -> Result<(), String> {
        commit_peer_rows(
            &self.peer_row_serial,
            &self.conversation,
            &self.registry,
            self.core.storage.as_ref(),
            vec![
                PeerRowMutation::Upsert {
                    message: peer_transcript_message(&text, &peer_id, &response_policy.provenance),
                    control: None,
                },
                PeerRowMutation::Upsert {
                    message: ChatMessage {
                        id: generate_message_id(),
                        role: MessageRole::Assistant,
                        content: crate::adapters::daemon::response_modes::rap_one_way_notice(
                            response_policy.mode,
                        ),
                        created_at: crate::domain::models::session_meta::now_unix(),
                        synthetic: true,
                        ..Default::default()
                    },
                    control: Some(peer_row_control(
                        &recipient,
                        None,
                        None,
                        None,
                        &response_policy.provenance,
                        peer_id.as_str(),
                        PeerRowStage::Settled,
                        false,
                    )),
                },
            ],
        )
        .await
    }
}

/// The workspace's own pairing authority as the conversation sees it: every call is the
/// typed union decision of the corrected 26.2 boundary (`peer_authority::standing`),
/// fresh under the stable cross-process roster lock. A conflict, a held migration
/// entry, an owed revoke or a route that is not the pairing's exact one is "not
/// qualified", and an operator-only pin never is.
pub struct WorkspaceGrantAuthority {
    workspace: std::path::PathBuf,
}

impl WorkspaceGrantAuthority {
    #[must_use]
    pub fn new(workspace: std::path::PathBuf) -> Self {
        Self { workspace }
    }
}

/// The grant identifier of one exact authority tuple: a digest of every field of the
/// tuple (ceremony, generation, alias, peer, relay, route revision), so a re-pairing,
/// a replaced route or another peer under the same alias is a different grant.
#[must_use]
pub fn grant_id(tuple: &crate::domain::services::pairing::AuthorityTuple) -> GrantId {
    use sha2::{Digest, Sha256};
    let canonical = serde_json::to_vec(tuple).unwrap_or_default();
    let digest = Sha256::digest(&canonical);
    GrantId::parse(hex::encode(digest)).expect("a sha-256 digest is a valid identifier")
}

impl GrantAuthority for WorkspaceGrantAuthority {
    fn qualified(&self, peer: &PeerId) -> Option<QualifiedGrant> {
        match crate::adapters::peer_authority::standing(&self.workspace, peer) {
            crate::adapters::peer_authority::Standing::Pairing { alias, tuple } => {
                Some(QualifiedGrant {
                    alias,
                    generation: tuple.generation,
                    grant: grant_id(&tuple),
                })
            }
            _ => None,
        }
    }
}

/// The conversation capability of this daemon as the wire sees it: the receiver and
/// the writer's consent route; who is a confirmed pairing is the receiver's grant
/// authority. Nothing in the default composition constructs one.
pub struct DaemonConversationHost {
    receiver: std::sync::Arc<ConversationReceiver>,
    consent: std::sync::Arc<dyn SenderConsent>,
    /// The session scheduler, once the daemon has bound one: an accepted arrival
    /// nudges it (idle work starts, an interrupt acts) without waiting for a turn end.
    scheduler: std::sync::OnceLock<std::sync::Arc<ConversationScheduler>>,
}

impl DaemonConversationHost {
    /// Let accepted arrivals nudge this scheduler. Once.
    pub fn bind_scheduler(&self, scheduler: std::sync::Arc<ConversationScheduler>) -> bool {
        self.scheduler.set(scheduler).is_ok()
    }

    #[must_use]
    pub fn new(
        receiver: std::sync::Arc<ConversationReceiver>,
        consent: std::sync::Arc<dyn SenderConsent>,
    ) -> Self {
        Self {
            receiver,
            consent,
            scheduler: std::sync::OnceLock::new(),
        }
    }
}

#[async_trait::async_trait]
impl crate::adapters::rap::ConversationHost for DaemonConversationHost {
    fn local(&self) -> LocalPrincipal {
        self.receiver.local().clone()
    }

    fn incarnation(&self) -> SessionIncarnation {
        self.receiver.incarnation()
    }

    async fn paired(&self, peer: &PeerId) -> Option<crate::adapters::rap::PairedPeer> {
        // The typed union decision, never a read of the journal alone: a conflict, a
        // held migration entry, an owed revoke or a route that is not the pairing's
        // exact one answers "not paired", and an operator-only pin never is.
        self.receiver
            .current_grant(peer)
            .await
            .map(|q| crate::adapters::rap::PairedPeer {
                alias: q.alias,
                generation: q.generation,
                grant: q.grant,
            })
    }

    fn receives_from(&self, peer: &PeerId) -> bool {
        self.receiver.policy().ingest_policy(peer).is_some()
    }

    fn sends_to(&self, peer: &PeerId) -> bool {
        self.receiver.policy().rule(peer).is_some()
    }

    fn agent_may_send(&self, peer: &PeerId) -> bool {
        self.receiver
            .policy()
            .rule(peer)
            .is_some_and(|rule| rule.agent_sends)
    }

    async fn arrival(
        &self,
        arrival: crate::adapters::rap::ContentArrival,
    ) -> crate::adapters::rap::ArrivalVerdict {
        use crate::adapters::rap::ArrivalVerdict;
        let admission = self
            .receiver
            .admit(
                self.consent.as_ref(),
                VerifiedArrival {
                    peer: arrival.peer,
                    alias: arrival.paired.alias,
                    pair_generation: arrival.paired.generation,
                    intent: arrival.intent,
                    thread: arrival.thread,
                    message: arrival.message,
                    mode: arrival.mode,
                    source_incarnation: arrival.source_incarnation,
                    destination_incarnation: arrival.destination_incarnation,
                    grant: arrival.grant,
                    body: arrival.body,
                    valid_for_ms: arrival.valid_for_ms,
                    arrived: arrival.arrived,
                },
            )
            .await;
        if matches!(
            admission,
            Admission::Decided(IngestOutcome::Accepted { .. })
        ) && let Some(scheduler) = self.scheduler.get()
        {
            let scheduler = std::sync::Arc::clone(scheduler);
            tokio::spawn(async move {
                scheduler.run(Boundary::Idle).await;
            });
        }
        match admission {
            Admission::Decided(IngestOutcome::Accepted {
                receipt, answered, ..
            }) => ArrivalVerdict::Decided {
                receipt,
                answered: answered.map(|settled| {
                    (
                        settled.ask.thread.clone(),
                        settled.ask.message.clone(),
                        settled.reply,
                    )
                }),
            },
            Admission::Decided(IngestOutcome::Duplicate(receipt)) => match receipt {
                DeliveryReceipt::Refused(reason) => ArrivalVerdict::Refused(reason),
                receipt @ (DeliveryReceipt::Queued
                | DeliveryReceipt::Held(_)
                | DeliveryReceipt::Admitted) => ArrivalVerdict::Decided {
                    receipt,
                    answered: None,
                },
                _ => ArrivalVerdict::Unavailable,
            },
            Admission::Decided(IngestOutcome::Refused(reason)) => ArrivalVerdict::Refused(reason),
            Admission::NotAccepted => ArrivalVerdict::Refused(RefusalReason::ConsentDeclined),
            Admission::Revoked => ArrivalVerdict::Refused(RefusalReason::Revoked),
            Admission::ConsentUnavailable(_) => ArrivalVerdict::Unavailable,
            Admission::Malformed => ArrivalVerdict::Malformed,
        }
    }

    async fn peer_revoked(&self, peer: &PeerId) {
        // A fresh decision, never a generation remembered in memory: what the pairing
        // in force no longer covers is refused, a re-paired successor's work is not.
        let receiver = std::sync::Arc::clone(&self.receiver);
        let peer = peer.clone();
        let _ = tokio::task::spawn_blocking(move || receiver.revoke_stale(&peer)).await;
    }

    fn reply_accepted(&self, ask: &AskHandle) {
        self.receiver.with_mailbox(|mailbox| {
            mailbox.clear_reply_wanted(ask);
        });
    }

    fn register_ask(&self, handle: AskHandle, ttl_ms: u64) -> Result<(), RefusalReason> {
        let now = self.receiver.now_ms();
        self.receiver.with_mailbox(|mailbox| {
            mailbox.register_outbound_ask(handle, now.saturating_add(ttl_ms), now)
        })
    }

    fn reply_wanted(&self) -> Vec<(AskHandle, AskAddressee)> {
        self.receiver.with_mailbox(|mailbox| mailbox.reply_wanted())
    }

    fn watch(&self, handle: &ReadHandle, cursor: Option<&Cursor>) -> WatchResult {
        self.receiver
            .with_mailbox(|mailbox| mailbox.watch(handle, cursor))
    }
}

/// The daemon session's own turns, as the scheduler drives them: the one
/// conversation's `turn_serial`, active-turn slot and wake turn. Holds the server
/// weakly so a scheduler never keeps a shut-down daemon alive.
pub struct DaemonSessionTurns {
    server: std::sync::Weak<super::AttachServer>,
}

impl DaemonSessionTurns {
    #[must_use]
    pub fn new(server: std::sync::Weak<super::AttachServer>) -> Self {
        Self { server }
    }
}

#[async_trait]
impl ConversationTurnPort for DaemonSessionTurns {
    fn idle(&self) -> bool {
        self.server.upgrade().is_some_and(|server| {
            !server
                .operator_turn_active
                .load(std::sync::atomic::Ordering::Acquire)
                && server.turn_serial.try_lock().is_ok()
        })
    }

    async fn running_turn(&self) -> Option<RunningTurn> {
        self.server.upgrade()?.running_conversation_turn().await
    }

    async fn turn_ended(&self, generation: u64) -> bool {
        let Some(server) = self.server.upgrade() else {
            return false;
        };
        // The turn lock is held until the turn has settled; what it says about
        // cleanup is the outcome the cancelled generation itself recorded.
        drop(server.turn_serial.lock().await);
        !server.cleanup_unproved(generation)
    }

    async fn start_turn(&self) -> bool {
        match self.server.upgrade() {
            Some(server) => server.drive_wake_turn().await,
            None => false,
        }
    }
}
