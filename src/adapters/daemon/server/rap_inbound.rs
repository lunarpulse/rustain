//! RAP is a one-way message rail: admission is shared, replies are not.
use super::*;
use std::sync::Weak;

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
    ) -> Result<crate::adapters::rap::VerifiedPeerConsent, String> {
        let server = self
            .server
            .upgrade()
            .ok_or_else(|| "daemon peer consumer is shutting down".to_string())?;
        if !crate::domain::ports::InboundPeerRuntime::enforces_sender_consent(server.as_ref()) {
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
        self.consent_for(peer, preview).await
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
        self.consent_for(peer_id, &content.content).await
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

// ---- Story 26.3: the receiving session's conversation front door -----------------------

use super::conversation_policy::ConversationPolicy;
use crate::adapters::rap::VerifiedPeerConsent;
use crate::domain::models::conversation_delivery::{
    ConversationItem, DecisionError, DecisionOutcome, DeliveryIntent, DeliveryMode,
    DeliveryReceipt, DestinationBinding, HeldDecision, ItemKey, ItemParts, LastConfirmed,
    LocalPrincipal, MessageId, Origin, Principal, PrincipalKey, RefusalReason, SessionIncarnation,
    ThreadId, VerifiedItem, WriterLease,
};
use crate::domain::services::conversation_mailbox::{
    Boundary, ConversationMailbox, IngestOutcome, Startup, StepToken,
};
use crate::infrastructure::runtime::tui_turn_lifecycle::{
    ConversationInjection, ConversationRequestHook,
};

/// The enforced sender-consent route for conversation content: the same writer
/// consent card every RAP frame uses. Peer text never reaches it as an answer.
#[async_trait::async_trait]
pub trait SenderConsent: Send + Sync {
    async fn conversation_consent(
        &self,
        peer: &PeerId,
        preview: &str,
    ) -> Result<VerifiedPeerConsent, String>;
}

/// What the authenticating adapter verified about one arrival: who sent it on
/// the verified channel, under which pairing generation, and the signed fields.
/// The alias is the local pin roster's label for that peer, never read from the
/// message. This is the only place an item's [`Origin`] is built.
#[derive(Clone, Debug)]
pub struct VerifiedArrival {
    pub peer: PeerId,
    pub alias: String,
    pub pair_generation: u64,
    pub intent: DeliveryIntent,
    pub thread: ThreadId,
    pub message: MessageId,
    pub mode: DeliveryMode,
    pub source_incarnation: SessionIncarnation,
    pub body: String,
    /// How long, on this host's monotonic clock, the signed envelope stays valid.
    pub valid_for_ms: u64,
}

/// What became of one arrival at the front door.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    /// The mailbox decided (queued, held, duplicate or refused).
    Decided(IngestOutcome),
    /// Conversation is off, or the operator refuses this peer: refused with no
    /// prompt and no mailbox effect.
    NotAccepted,
    /// The pairing was revoked (at this or a later generation): refused.
    Revoked,
    /// Consent could not be obtained; nothing was admitted and nothing is known
    /// about the sender's view.
    ConsentUnavailable(String),
    /// The item itself was malformed (empty, too large, reply outside its thread).
    Malformed,
}

struct ReceiverState {
    mailbox: ConversationMailbox,
    /// Highest revoked pair generation per peer.
    revoked: std::collections::HashMap<PeerId, u64>,
    step: Option<StepToken>,
    next_take: u64,
    taken: std::collections::HashMap<u64, Vec<ItemKey>>,
}

/// One receiving session: operator-owned policy in front of the mailbox, and the
/// turn runtime's conversation hook behind it. Slices 3 and 4 give it its wire
/// and scheduler; nothing constructs it by default, so nothing is received.
pub struct ConversationReceiver {
    state: parking_lot::Mutex<ReceiverState>,
    policy: ConversationPolicy,
    local: LocalPrincipal,
    incarnation: SessionIncarnation,
    now_ms: std::sync::Arc<dyn Fn() -> u64 + Send + Sync>,
}

/// A monotonic millisecond source for production use.
#[must_use]
pub fn monotonic_ms() -> std::sync::Arc<dyn Fn() -> u64 + Send + Sync> {
    let origin = std::time::Instant::now();
    std::sync::Arc::new(move || u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX))
}

fn key_of(item: &ConversationItem) -> ItemKey {
    ItemKey {
        principal: item.origin().principal().key(),
        message: item.message().clone(),
    }
}

impl ConversationReceiver {
    /// `startup` must be `Continuation` whenever a fresh session cannot be proven.
    #[must_use]
    pub fn new(
        local: LocalPrincipal,
        incarnation: SessionIncarnation,
        policy: ConversationPolicy,
        startup: Startup,
        now_ms: std::sync::Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> Self {
        let mailbox = ConversationMailbox::new(incarnation, policy.limits(), startup, now_ms());
        Self {
            state: parking_lot::Mutex::new(ReceiverState {
                mailbox,
                revoked: std::collections::HashMap::new(),
                step: None,
                next_take: 0,
                taken: std::collections::HashMap::new(),
            }),
            policy,
            local,
            incarnation,
            now_ms,
        }
    }

    /// Read or drive the mailbox directly (observation, writer-surface adapters).
    pub fn with_mailbox<R>(&self, f: impl FnOnce(&mut ConversationMailbox) -> R) -> R {
        f(&mut self.state.lock().mailbox)
    }

    /// The only way verified content enters: policy, revocation, enforced sender
    /// consent, then the mailbox. A consent decline and an operator refusal win
    /// over everything, an expected reply included; consent allowing is not a
    /// release, so unsolicited content still holds unless the operator allows the
    /// peer. No prompt is ever answered from the text.
    pub async fn admit(&self, consent: &dyn SenderConsent, arrival: VerifiedArrival) -> Admission {
        let Some(mut verdict) = self.policy.ingest_policy(&arrival.peer) else {
            return Admission::NotAccepted;
        };
        if self
            .state
            .lock()
            .revoked
            .get(&arrival.peer)
            .is_some_and(|revoked| arrival.pair_generation <= *revoked)
        {
            return Admission::Revoked;
        }
        let item = match ConversationItem::new(ItemParts {
            intent: arrival.intent,
            thread: arrival.thread,
            message: arrival.message,
            mode: arrival.mode,
            origin: Origin::peer(
                &arrival.alias,
                Principal::Paired {
                    peer: arrival.peer.clone(),
                    pair_generation: arrival.pair_generation,
                },
            ),
            source_incarnation: arrival.source_incarnation,
            destination: DestinationBinding {
                principal: Principal::Local(self.local.clone()),
                incarnation: self.incarnation,
            },
            body: arrival.body,
        }) {
            Ok(item) => item,
            Err(_) => return Admission::Malformed,
        };
        match consent
            .conversation_consent(&arrival.peer, item.body())
            .await
        {
            Ok(VerifiedPeerConsent::Accept) => {}
            Ok(VerifiedPeerConsent::Decline) => verdict.deny = true,
            Err(reason) => return Admission::ConsentUnavailable(reason),
        }
        let now = (self.now_ms)();
        let mut state = self.state.lock();
        // A revocation that landed while the consent card was open still wins.
        if state
            .revoked
            .get(&arrival.peer)
            .is_some_and(|revoked| arrival.pair_generation <= *revoked)
        {
            return Admission::Revoked;
        }
        let verified = VerifiedItem {
            item,
            valid_until_ms: now.saturating_add(arrival.valid_for_ms),
        };
        Admission::Decided(state.mailbox.ingest(verified, &verdict, now))
    }

    /// The pairing with `peer` was revoked at `generation`: refuse its pending
    /// work now and everything of that generation or older later.
    pub fn revoke(&self, peer: &PeerId, generation: u64) -> Vec<ItemKey> {
        let mut state = self.state.lock();
        let entry = state.revoked.entry(peer.clone()).or_insert(generation);
        *entry = (*entry).max(generation);
        state
            .mailbox
            .revoke_principal(&PrincipalKey::Peer(peer.clone()))
    }

    /// A writer decision on one held item. Every authority is rechecked here, at
    /// release time: the lease epoch and item generation (in the mailbox), that the
    /// pairing is still live, and the interrupt permission as it stands now. A
    /// release is a human act: it spends no wake allowance and cannot name another
    /// step or another item.
    pub fn decide_held(
        &self,
        key: &ItemKey,
        expected_generation: u64,
        decision: HeldDecision,
        lease: &WriterLease,
    ) -> Result<DecisionOutcome, DecisionError> {
        // A revoked pairing's items were retired by `revoke`, under this same lock, so a
        // release after revocation finds nothing to release.
        let can_interrupt = self.policy.can_interrupt(&key.principal);
        self.state.lock().mailbox.decide_held(
            key,
            expected_generation,
            decision,
            lease,
            can_interrupt,
        )
    }
}

impl ConversationRequestHook for ConversationReceiver {
    fn step_began(&self) {
        let mut state = self.state.lock();
        let token = state.mailbox.begin_step();
        state.step = Some(token);
    }

    fn step_ended(&self) {
        let mut state = self.state.lock();
        if let Some(token) = state.step.take() {
            state.mailbox.end_step(token);
        }
    }

    fn take(&self, can_prove_acceptance: bool) -> Option<ConversationInjection> {
        let now = (self.now_ms)();
        let mut state = self.state.lock();
        if !can_prove_acceptance {
            state
                .mailbox
                .refuse_eligible(Boundary::StepResult, RefusalReason::NotDispatched);
            return None;
        }
        let policy = &self.policy;
        let activation = state
            .mailbox
            .activate_with(Boundary::StepResult, now, &|peer| {
                policy.can_interrupt(peer)
            });
        let wake = activation.wake?;
        if wake.cancel.is_some() {
            // Cancelling a running step is the scheduler's act; this request boundary
            // never executes one and never downgrades the interrupt to a steer.
            for item in &wake.items {
                let _ = state.mailbox.settle(
                    &key_of(item),
                    DeliveryReceipt::Refused(RefusalReason::StaleStep),
                );
            }
            return None;
        }
        state.next_take += 1;
        let id = state.next_take;
        let marker = format!("conv.{id}");
        let mut block = format!("[conversation delivery {marker}]\n");
        block.push_str(
            &wake
                .items
                .iter()
                .map(ConversationItem::model_block)
                .collect::<Vec<_>>()
                .join("\n\n"),
        );
        state
            .taken
            .insert(id, wake.items.iter().map(key_of).collect());
        Some(ConversationInjection { id, block, marker })
    }

    fn unsent(&self, id: u64) {
        let mut state = self.state.lock();
        for key in state.taken.remove(&id).unwrap_or_default() {
            let _ = state
                .mailbox
                .settle(&key, DeliveryReceipt::Refused(RefusalReason::NotDispatched));
        }
    }

    fn witness(&self, id: u64, witness: crate::adapters::provider::request_evidence::Witness) {
        use crate::adapters::provider::request_evidence::Witness;
        let receipt = match witness {
            Witness::Accepted => DeliveryReceipt::Admitted,
            Witness::NotWritten => DeliveryReceipt::Refused(RefusalReason::ProviderRefused),
            Witness::Written | Witness::Unknown => return,
        };
        let mut state = self.state.lock();
        let keys = state.taken.get(&id).cloned().unwrap_or_default();
        for key in keys {
            let _ = state.mailbox.settle(&key, receipt.clone());
        }
    }

    fn settled(&self, id: u64, witness: crate::adapters::provider::request_evidence::Witness) {
        use crate::adapters::provider::request_evidence::Witness;
        let receipt = match witness {
            Witness::Accepted => DeliveryReceipt::Admitted,
            Witness::NotWritten => DeliveryReceipt::Refused(RefusalReason::ProviderRefused),
            // Possibly delivered, or nothing proven: never retried, never admitted.
            Witness::Written | Witness::Unknown => DeliveryReceipt::Unknown(LastConfirmed::Queued),
        };
        let mut state = self.state.lock();
        for key in state.taken.remove(&id).unwrap_or_default() {
            // Already settled by an earlier witness: the mailbox refuses a second one.
            let _ = state.mailbox.settle(&key, receipt.clone());
        }
    }
}
