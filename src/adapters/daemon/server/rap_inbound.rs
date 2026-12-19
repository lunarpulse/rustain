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
    AskAddressee, AskHandle, ConversationItem, Cursor, DecisionError, DecisionOutcome,
    DeliveryIntent, DeliveryMode, DeliveryReceipt, DestinationBinding, HeldDecision, ItemKey,
    ItemParts, LastConfirmed, LocalPrincipal, MessageId, Origin, Principal, PrincipalKey,
    ReadHandle, RefusalReason, SessionIncarnation, ThreadId, VerifiedItem, WatchResult,
    WriterLease,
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
    /// The receiving incarnation the sender signed. It must be this session's: a
    /// frame signed for an earlier one is refused before consent, hold or wake.
    pub destination_incarnation: SessionIncarnation,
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
    /// Work the scheduler activated for a turn it is starting itself; at most one wake
    /// is staged at a time, and it rides that turn's first request.
    staged: Option<ConversationInjection>,
}

/// What one scheduling decision did (Story 26.3, slice 4). Everything in it already
/// happened under one lock: the wake meters were reserved and the step compared
/// before anything was cancelled or staged.
#[derive(Debug, Default)]
pub struct Scheduled {
    /// A wake was activated and staged: the session must start a turn for it.
    pub staged: bool,
    /// An authorized interrupt fired the running turn's token against the exact step
    /// it was bound to. The replacement waits for that turn's cleanup.
    pub cancelled: bool,
    /// Items parked by a wake limit instead of starting (nothing was cancelled).
    pub held: Vec<crate::domain::services::conversation_mailbox::NewlyHeld>,
    /// Items refused before delivery (stale step, permission withdrawn).
    pub refused: Vec<(ItemKey, RefusalReason)>,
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
                staged: None,
            }),
            policy,
            local,
            incarnation,
            now_ms,
        }
    }

    /// This session's local principal.
    #[must_use]
    pub fn local(&self) -> &LocalPrincipal {
        &self.local
    }

    /// The incarnation this session issues to peers.
    #[must_use]
    pub fn incarnation(&self) -> SessionIncarnation {
        self.incarnation
    }

    /// The operator's policy this receiver enforces.
    #[must_use]
    pub fn policy(&self) -> &ConversationPolicy {
        &self.policy
    }

    /// This receiver's monotonic millisecond clock.
    #[must_use]
    pub fn now_ms(&self) -> u64 {
        (self.now_ms)()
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
        // The signed incarnation is checked first: stale content never opens a
        // consent card, holds, wakes or cancels anything (ADR §2).
        if arrival.destination_incarnation != self.incarnation {
            return Admission::Decided(IngestOutcome::Refused(RefusalReason::StaleIncarnation));
        }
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

    /// One scheduling decision at `boundary` (idle, or the end of a turn). The wake
    /// meters of the peer and of the whole session are reserved, the interrupt gate
    /// re-judged, and — only for an authorized interrupt — `running` is fired against
    /// the step the interrupt was bound to, all under the one lock that also orders
    /// step begin and end. A step that is gone or changed refuses the request and
    /// never touches a successor; a quota that cannot be reserved holds the work
    /// before anything is cancelled or started. At most one wake is staged at a time.
    pub fn schedule(
        &self,
        boundary: Boundary,
        running: Option<&tokio_util::sync::CancellationToken>,
    ) -> Scheduled {
        let now = (self.now_ms)();
        let mut state = self.state.lock();
        if state.staged.is_some() {
            return Scheduled::default();
        }
        let policy = &self.policy;
        let activation = state
            .mailbox
            .activate_with(boundary, now, &|peer| policy.can_interrupt(peer));
        let mut out = Scheduled {
            held: activation.held,
            refused: activation.refused,
            ..Scheduled::default()
        };
        let Some(wake) = activation.wake else {
            return out;
        };
        if let Some(step) = wake.cancel {
            match running {
                Some(turn) if state.mailbox.current_step() == Some(step) => {
                    turn.cancel();
                    out.cancelled = true;
                }
                _ => {
                    for item in &wake.items {
                        let _ = state.mailbox.settle(
                            &key_of(item),
                            DeliveryReceipt::Refused(RefusalReason::StaleStep),
                        );
                        out.refused.push((key_of(item), RefusalReason::StaleStep));
                    }
                    return out;
                }
            }
        }
        let injection = Self::injection_for(&mut state, &wake.items);
        state.staged = Some(injection);
        out.staged = true;
        out
    }

    /// Who the staged wake is from, so the turn that carries it runs as that peer.
    #[must_use]
    pub fn staged_principal(&self) -> Option<PrincipalKey> {
        let state = self.state.lock();
        let staged = state.staged.as_ref()?;
        state
            .taken
            .get(&staged.id)?
            .first()
            .map(|key| key.principal.clone())
    }

    /// The staged wake never rode a request (the turn could not start or never
    /// reached a request): refuse its items as never dispatched.
    pub fn unstage(&self) -> usize {
        let mut state = self.state.lock();
        let Some(staged) = state.staged.take() else {
            return 0;
        };
        let keys = state.taken.remove(&staged.id).unwrap_or_default();
        for key in &keys {
            let _ = state
                .mailbox
                .settle(key, DeliveryReceipt::Refused(RefusalReason::NotDispatched));
        }
        keys.len()
    }

    fn injection_for(
        state: &mut ReceiverState,
        items: &[ConversationItem],
    ) -> ConversationInjection {
        state.next_take += 1;
        let id = state.next_take;
        let marker = format!("conv.{id}");
        let mut block = format!("[conversation delivery {marker}]\n");
        block.push_str(
            &items
                .iter()
                .map(ConversationItem::model_block)
                .collect::<Vec<_>>()
                .join("\n\n"),
        );
        state.taken.insert(id, items.iter().map(key_of).collect());
        ConversationInjection { id, block, marker }
    }

    /// The pairing with `peer` was revoked at `generation`: refuse its pending
    /// work now and everything of that generation or older later.
    pub fn revoke(&self, peer: &PeerId, generation: u64) -> Vec<ItemKey> {
        let mut state = self.state.lock();
        let entry = state.revoked.entry(peer.clone()).or_insert(generation);
        *entry = (*entry).max(generation);
        let principal = PrincipalKey::Peer(peer.clone());
        let mut retired = state.mailbox.revoke_principal(&principal);
        // A wake already staged for this peer has not reached a request yet: it goes no
        // further, so a revoked peer's text never enters a model.
        let staged_id = state.staged.as_ref().map(|staged| staged.id);
        if let Some(id) = staged_id
            && state
                .taken
                .get(&id)
                .is_some_and(|keys| keys.iter().any(|key| key.principal == principal))
        {
            state.staged = None;
            for key in state.taken.remove(&id).unwrap_or_default() {
                let _ = state
                    .mailbox
                    .settle(&key, DeliveryReceipt::Refused(RefusalReason::Revoked));
                retired.push(key);
            }
        }
        retired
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

/// The conversation capability of this daemon as the wire sees it: the receiver,
/// the writer's consent route and the workspace whose pairing journal says who is
/// a confirmed pairing. Nothing in the default composition constructs one.
pub struct DaemonConversationHost {
    receiver: std::sync::Arc<ConversationReceiver>,
    consent: std::sync::Arc<dyn SenderConsent>,
    workspace: std::path::PathBuf,
    /// Highest pair generation this session has seen per peer, so a revoke can fence
    /// exactly what it has handled (a later re-pairing records a higher one).
    seen: parking_lot::Mutex<std::collections::HashMap<PeerId, u64>>,
    /// The session scheduler, once the daemon has bound one: an accepted arrival
    /// nudges it (idle work starts, an interrupt acts) without waiting for a turn end.
    scheduler:
        std::sync::OnceLock<std::sync::Arc<super::conversation_scheduler::ConversationScheduler>>,
}

impl DaemonConversationHost {
    /// Let accepted arrivals nudge this scheduler. Once.
    pub fn bind_scheduler(
        &self,
        scheduler: std::sync::Arc<super::conversation_scheduler::ConversationScheduler>,
    ) -> bool {
        self.scheduler.set(scheduler).is_ok()
    }

    #[must_use]
    pub fn new(
        receiver: std::sync::Arc<ConversationReceiver>,
        consent: std::sync::Arc<dyn SenderConsent>,
        workspace: std::path::PathBuf,
    ) -> Self {
        Self {
            receiver,
            consent,
            workspace,
            seen: parking_lot::Mutex::new(std::collections::HashMap::new()),
            scheduler: std::sync::OnceLock::new(),
        }
    }

    fn note_generation(&self, peer: &PeerId, generation: u64) {
        let mut seen = self.seen.lock();
        let entry = seen.entry(peer.clone()).or_insert(generation);
        *entry = (*entry).max(generation);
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
        let workspace = self.workspace.clone();
        let peer = peer.clone();
        tokio::task::spawn_blocking(move || {
            crate::adapters::pair_journal::PairJournal::for_workspace(&workspace)
                .paired_with(&peer)
                .map(|(alias, generation)| crate::adapters::rap::PairedPeer { alias, generation })
        })
        .await
        .ok()
        .flatten()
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
        self.note_generation(&arrival.peer, arrival.paired.generation);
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
                    body: arrival.body,
                    valid_for_ms: arrival.valid_for_ms,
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

    fn peer_revoked(&self, peer: &PeerId) {
        let generation = self.seen.lock().get(peer).copied().unwrap_or(0);
        self.receiver.revoke(peer, generation);
    }

    fn register_ask(&self, handle: AskHandle, ttl_ms: u64) -> Result<(), RefusalReason> {
        if let Principal::Paired {
            peer,
            pair_generation,
        } = &handle.addressee
        {
            self.note_generation(peer, *pair_generation);
        }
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

    fn staged(&self) -> bool {
        self.state.lock().staged.is_some()
    }

    fn take(&self, can_prove_acceptance: bool) -> Option<ConversationInjection> {
        let now = (self.now_ms)();
        let mut state = self.state.lock();
        // Work the scheduler already activated (its meters are spent) goes first, and
        // never to a destination that cannot prove acceptance.
        if let Some(staged) = state.staged.take() {
            if can_prove_acceptance {
                return Some(staged);
            }
            for key in state.taken.remove(&staged.id).unwrap_or_default() {
                let _ = state
                    .mailbox
                    .settle(&key, DeliveryReceipt::Refused(RefusalReason::NotDispatched));
            }
            return None;
        }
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
        Some(Self::injection_for(&mut state, &wake.items))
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
