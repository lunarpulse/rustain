//! Local TUI producer ownership and source-captured stream admission.
//!
//! The registry is deliberately runtime-local: neither daemon/ACP protocols nor
//! persisted turns carry a generation. Retire admission before cancelling tasks.

use std::collections::HashMap;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::domain::clock::Clock;
use crate::domain::events::AppEvent;
use crate::domain::models::{Conversation, StopReason, StreamChunk, StreamingState};
use crate::domain::services::reducer::ReducerState;
#[cfg(feature = "session-visit")]
use crate::infrastructure::subagent::session_history::SessionHistory;

/// Largest steering text one producer will hold, in bytes.
const MAX_STEERING_BYTES: usize = 32 * 1024;

tokio::task_local! {
    /// Scoped around exactly one producer task (the local TUI's, or the daemon's terminal
    /// turn, Story 23.9); never process-global and not inherited by spawned tasks.
    pub(crate) static STEERING: SteeringMailbox;
}

/// A peer conversation block taken for exactly one provider request (Story 26.3).
pub struct ConversationInjection {
    /// The receiver's own handle for this take.
    pub id: u64,
    /// The discrete, origin-labelled model-context block.
    pub block: String,
    /// A printable, unguessable token inside `block`'s header. The provider adapter
    /// binds an exchange to the item only when the request's final message holds the
    /// whole `block`, so neither this token nor a peer's text can stand in for it.
    pub marker: String,
    /// The block is exactly the staged group of the operator's own owned children's results:
    /// nothing a peer, a session or a room wrote.
    pub own_results: bool,
}

/// The receiving session's side of the paired conversation as the turn runtime
/// sees it (ADR-26-3-01 §§4-5). It is separate from [`SteeringMailbox`]: the local
/// `/steer` slot, its consent and its text are unchanged, and nothing here can
/// answer a permission or consent prompt. A turn without a scoped hook never
/// reaches any of it.
pub trait ConversationRequestHook: Send + Sync {
    /// A new step (one provider call and its tools) of the outermost turn began.
    fn step_began(&self);
    /// That step ended, however it ended.
    fn step_ended(&self);
    /// A step result is in and the next request of this generation is being
    /// admitted. `can_prove_acceptance` is whether the destination adapter reports
    /// acceptance of the exact request; a hook never hands out a block when it is
    /// `false` and refuses what would have been eligible.
    fn take(&self, can_prove_acceptance: bool) -> Option<ConversationInjection>;
    /// The last decision before a taken block goes on a provider request: whether the
    /// authority each item was admitted under still stands, decided afresh. Blocking
    /// (a fresh cross-process decision), so the turn runs it on a blocking worker. A
    /// `false` settles the block's items and nothing of it may be sent.
    fn confirm(&self, id: u64) -> bool;
    /// Whether the scheduler has staged work for the next request of a turn it is
    /// starting itself (idle, turn end or an authorized interrupt). Such a block
    /// rides that turn's *first* request instead of waiting for a step result.
    fn staged(&self) -> bool {
        false
    }
    /// The taken block did not ride a request (fit check, cancellation).
    fn unsent(&self, id: u64);
    /// The adapter's witness for the request that carried the block advanced.
    fn witness(&self, id: u64, witness: crate::adapters::provider::request_evidence::Witness);
    /// The provider call ended with `witness` as its final evidence.
    fn settled(&self, id: u64, witness: crate::adapters::provider::request_evidence::Witness);
}

tokio::task_local! {
    /// Scoped, like [`STEERING`], around exactly one producer task by the
    /// composition that owns a receiving session; unset everywhere else.
    pub static CONVERSATION: std::sync::Arc<dyn ConversationRequestHook>;
}

/// A block taken from the hook and not yet on a request. Dropping it unused (a fit
/// refusal, a cancelled turn, a dropped call) tells the hook it never rode one, so
/// no taken item is left waiting.
pub(crate) struct TakenBlock {
    hook: std::sync::Arc<dyn ConversationRequestHook>,
    injection: Option<ConversationInjection>,
}

impl TakenBlock {
    pub(crate) fn new(
        hook: &std::sync::Arc<dyn ConversationRequestHook>,
        injection: ConversationInjection,
    ) -> Self {
        Self {
            hook: std::sync::Arc::clone(hook),
            injection: Some(injection),
        }
    }

    /// Whether the block holds only the operator's own owned children's results.
    pub(crate) fn own_results(&self) -> bool {
        self.injection
            .as_ref()
            .is_some_and(|taken| taken.own_results)
    }

    /// The id of the taken block.
    pub(crate) fn id(&self) -> Option<u64> {
        self.injection.as_ref().map(|taken| taken.id)
    }

    /// Decide again, immediately before the block goes on a request, whether the
    /// authority it was admitted under still stands. A block that no longer stands is
    /// dropped by the caller (the hook has already settled its items).
    pub(crate) async fn confirmed(&self) -> bool {
        let Some(id) = self.id() else { return false };
        let hook = std::sync::Arc::clone(&self.hook);
        tokio::task::spawn_blocking(move || hook.confirm(id))
            .await
            .unwrap_or(false)
    }

    pub(crate) fn tokens(&self) -> usize {
        self.injection
            .as_ref()
            .map_or(0, |taken| taken.block.len().div_ceil(4) + 1)
    }

    /// Put the block on a request: the returned guard owns its evidence.
    pub(crate) fn onto_request(
        &mut self,
        tail: &mut crate::domain::models::Message,
    ) -> Option<CarriedRequest> {
        let taken = self.injection.take()?;
        if !tail.content.is_empty() {
            tail.content.push_str("\n\n");
        }
        tail.content.push_str(&taken.block);
        Some(CarriedRequest::new(&self.hook, &taken))
    }
}

impl Drop for TakenBlock {
    fn drop(&mut self) {
        if let Some(taken) = self.injection.take() {
            self.hook.unsent(taken.id);
        }
    }
}

/// One step of the outermost turn; the hook sees it end however the step exits.
pub(crate) struct ConversationStep(std::sync::Arc<dyn ConversationRequestHook>);

impl ConversationStep {
    pub(crate) fn begin(hook: &std::sync::Arc<dyn ConversationRequestHook>) -> Self {
        hook.step_began();
        Self(std::sync::Arc::clone(hook))
    }
}

impl Drop for ConversationStep {
    fn drop(&mut self) {
        self.0.step_ended();
    }
}

/// A block that rides one provider request. The adapter reports into `sink`; the
/// hook sees every advance and, when the call ends or is dropped, the final one.
pub(crate) struct CarriedRequest {
    hook: std::sync::Arc<dyn ConversationRequestHook>,
    id: u64,
    sink: std::sync::Arc<crate::adapters::provider::request_evidence::RequestEvidence>,
}

impl CarriedRequest {
    pub(crate) fn new(
        hook: &std::sync::Arc<dyn ConversationRequestHook>,
        injection: &ConversationInjection,
    ) -> Self {
        let observer = std::sync::Arc::clone(hook);
        let id = injection.id;
        Self {
            hook: std::sync::Arc::clone(hook),
            id,
            sink: crate::adapters::provider::request_evidence::RequestEvidence::new(
                &injection.block,
                move |witness| observer.witness(id, witness),
            ),
        }
    }

    pub(crate) fn sink(
        &self,
    ) -> std::sync::Arc<crate::adapters::provider::request_evidence::RequestEvidence> {
        std::sync::Arc::clone(&self.sink)
    }
}

impl Drop for CarriedRequest {
    fn drop(&mut self) {
        self.hook.settled(self.id, self.sink.witness());
    }
}

/// Why a steering offer was not taken. The texts are the local TUI's own, body-free.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SteerRefusal {
    Empty,
    TooLong,
    Closed,
    Occupied,
}

impl SteerRefusal {
    pub(crate) const fn text(self) -> &'static str {
        match self {
            Self::Empty => "Steering needs some text.",
            Self::TooLong => "Steering text is too long.",
            Self::Closed => "This turn can no longer be steered.",
            Self::Occupied => "A steering message is already waiting for this turn.",
        }
    }
}

/// What became of a taken or dropped steering text, for a remote (daemon) owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SteerSettled {
    /// Joined an admitted provider request.
    Sent { ordinal: u32 },
    /// Discarded unadmitted (turn ended, cancelled, owner gone).
    NotSent { ordinal: u32 },
}

/// Where a mailbox reports `Sent` / `NotSent`.
enum SteerSink {
    /// The local TUI's domain channel (weak: the mailbox must not keep it open).
    Local(mpsc::WeakUnboundedSender<AppEvent>),
    /// A daemon turn's owner, answered to the originating connection alone.
    Remote(mpsc::UnboundedSender<SteerSettled>),
}

struct SteeringSlot {
    /// The pending text with the ordinal of the `/steer` command that submitted it.
    pending: Option<(String, u32)>,
    /// Ordinal of the text most recently taken for admission.
    taken: u32,
    closed: bool,
}

struct SteeringInner {
    conversation_id: String,
    sink: SteerSink,
    /// Synchronous lock: microsecond sections reached from sync code (`queue_steering`, `retire`,
    /// `Drop`) and the async admission block, never held across `.await`; a tokio blocking lock
    /// would panic inside the runtime.
    slot: parking_lot::Mutex<SteeringSlot>,
    /// The first `run_turn` in the scoped task owns the mailbox; a nested turn never steals it.
    claimed: std::sync::atomic::AtomicBool,
    /// The model that answers once a failover switched this turn; `None` while the
    /// resolved model is still the one in use (Story 23.6).
    answering: parking_lot::Mutex<Option<String>>,
}

/// One pending steering slot owned by exactly one live producer.
#[derive(Clone)]
pub(crate) struct SteeringMailbox {
    inner: std::sync::Arc<SteeringInner>,
}

impl SteeringMailbox {
    fn new(conversation_id: String, domain_tx: &mpsc::UnboundedSender<AppEvent>) -> Self {
        Self::build(conversation_id, SteerSink::Local(domain_tx.downgrade()))
    }

    fn build(conversation_id: String, sink: SteerSink) -> Self {
        Self {
            inner: std::sync::Arc::new(SteeringInner {
                conversation_id,
                sink,
                slot: parking_lot::Mutex::new(SteeringSlot {
                    pending: None,
                    taken: 0,
                    closed: false,
                }),
                claimed: std::sync::atomic::AtomicBool::new(false),
                answering: parking_lot::Mutex::new(None),
            }),
        }
    }

    /// A mailbox whose outcomes go to a daemon turn's owner (Story 23.9) instead of the
    /// local notice channel.
    pub(crate) fn remote(
        conversation_id: String,
        settled: mpsc::UnboundedSender<SteerSettled>,
    ) -> Self {
        Self::build(conversation_id, SteerSink::Remote(settled))
    }

    fn slot(&self) -> parking_lot::MutexGuard<'_, SteeringSlot> {
        self.inner.slot.lock()
    }

    fn notice(&self, level: crate::domain::models::NoticeLevel, message: &str) {
        let SteerSink::Local(domain_tx) = &self.inner.sink else {
            return;
        };
        let Some(domain_tx) = domain_tx.upgrade() else {
            return;
        };
        let _ = domain_tx.send(AppEvent::SystemNotice {
            conversation_id: Some(self.inner.conversation_id.clone()),
            level,
            message: message.to_string(),
        });
    }

    pub(crate) fn offer(&self, text: String, ordinal: u32) -> Result<(), SteerRefusal> {
        if text.trim().is_empty() {
            return Err(SteerRefusal::Empty);
        }
        if text.len() > MAX_STEERING_BYTES {
            return Err(SteerRefusal::TooLong);
        }
        let mut slot = self.slot();
        if slot.closed {
            return Err(SteerRefusal::Closed);
        }
        if slot.pending.is_some() {
            return Err(SteerRefusal::Occupied);
        }
        slot.pending = Some((text, ordinal));
        Ok(())
    }

    /// Claim the mailbox for the turn that owns this scoped task, once.
    pub(super) fn claim(&self, conversation_id: &str) -> bool {
        self.inner.conversation_id == conversation_id
            && !self
                .inner
                .claimed
                .swap(true, std::sync::atomic::Ordering::AcqRel)
    }

    /// Record the model a failover switched this turn to, so the turn that is
    /// persisted names the model that answered, not the one that failed.
    pub(super) fn set_answering_model(&self, model: &str) {
        *self.inner.answering.lock() = Some(model.to_owned());
    }

    fn answering_model(&self) -> Option<String> {
        self.inner.answering.lock().clone()
    }

    /// Consume the pending text for the provider request about to be admitted.
    pub(super) fn take(&self) -> Option<String> {
        let mut slot = self.slot();
        if slot.closed {
            return None;
        }
        let (text, ordinal) = slot.pending.take()?;
        slot.taken = ordinal;
        Some(text)
    }

    /// Body-free disclosure that a taken payload joined an admitted request.
    pub(super) fn sent(&self) {
        let ordinal = self.slot().taken;
        if let SteerSink::Remote(settled) = &self.inner.sink {
            let _ = settled.send(SteerSettled::Sent { ordinal });
            return;
        }
        self.notice(
            crate::domain::models::NoticeLevel::Info,
            &if ordinal <= 1 {
                "Steering sent".to_string()
            } else {
                format!("Steering sent ({ordinal})")
            },
        );
    }

    /// A taken payload that left before any request carried it (a pre-dispatch exit) is
    /// disclosed as not sent, like a pending one the slot dropped.
    pub(super) fn unsent(&self) {
        let ordinal = self.slot().taken;
        if let SteerSink::Remote(settled) = &self.inner.sink {
            let _ = settled.send(SteerSettled::NotSent { ordinal });
            return;
        }
        self.notice(
            crate::domain::models::NoticeLevel::Advisory,
            &if ordinal <= 1 {
                "Steering was not sent".to_string()
            } else {
                format!("Steering ({ordinal}) was not sent")
            },
        );
    }

    /// Retire the slot; an accepted-but-never-admitted payload is dropped and disclosed.
    pub(crate) fn close(&self) {
        let dropped = {
            let mut slot = self.slot();
            slot.closed = true;
            slot.pending.take().map(|(_, ordinal)| ordinal)
        };
        if let Some(ordinal) = dropped {
            if let SteerSink::Remote(settled) = &self.inner.sink {
                let _ = settled.send(SteerSettled::NotSent { ordinal });
                return;
            }
            self.notice(
                crate::domain::models::NoticeLevel::Advisory,
                &if ordinal <= 1 {
                    "Steering was not sent".to_string()
                } else {
                    format!("Steering ({ordinal}) was not sent")
                },
            );
        }
    }
}

struct Producer {
    identity: u64,
    cancel: CancellationToken,
    model: String,
    /// One-shot model fallback may retry this producer's failure. Cleared on a replacement.
    fallback_allowed: bool,
    task: Option<JoinHandle<()>>,
    task_abort: Option<tokio::task::AbortHandle>,
    forwarder: Option<JoinHandle<()>>,
    /// Sticky: an `Error` chunk was admitted from this producer.
    failed: bool,
    /// Per-turn barrier for the turn's direct OS children (Bash).
    children: Option<crate::adapters::stop_signal::ChildCleanupBarrier>,
    /// The operator's hook state of this turn (Story 23.2b, 2br), when one was resolved.
    hooks: Option<std::sync::Arc<crate::domain::services::tool_scheduler::TurnHooks>>,
    steering: SteeringMailbox,
}

#[derive(Default)]
pub struct TuiTurnLifecycle {
    next_identity: u64,
    producers: HashMap<String, Producer>,
    /// Whether the producer settled by the last `admit` had failed earlier.
    settled_failed: bool,
    /// `/steer` commands submitted per conversation for the life of the process, across turns
    /// and producers. Owned by the single-threaded event loop (`&mut self`); no lock.
    steer_commands: HashMap<String, u32>,
    /// The unacknowledged outcome of each conversation's last admitted turn, for the
    /// terminal status report. Fed only by admitted chunks of the live producer.
    outcomes: HashMap<String, crate::adapters::tui::terminal_status::OutcomeTracker>,
    /// Outcome bookkeeping is opt-in with the terminal status gate (off: no allocation).
    track_outcomes: bool,
    #[cfg(feature = "session-visit")]
    visit_history: Option<std::sync::Arc<SessionHistory>>,
}

impl TuiTurnLifecycle {
    /// Turn outcome bookkeeping on or off for this session (the host passes whether terminal
    /// status reporting is armed). Off, no outcome is ever recorded.
    pub fn track_outcomes(&mut self, on: bool) {
        self.track_outcomes = on;
        if !on {
            self.outcomes.clear();
        }
    }

    /// The unacknowledged outcome of this conversation's last turn and its generation.
    pub fn outcome(
        &self,
        conversation_id: &str,
    ) -> Option<(crate::adapters::tui::terminal_status::Outcome, u64)> {
        self.outcomes.get(conversation_id)?.outcome()
    }

    /// A live local producer owns this conversation's turn.
    pub fn owns(&self, conversation_id: &str) -> bool {
        self.producers.contains_key(conversation_id)
    }

    /// The live producer has admitted an `Error` chunk this turn.
    pub fn failed(&self, conversation_id: &str) -> bool {
        self.producers
            .get(conversation_id)
            .is_some_and(|p| p.failed)
    }

    /// Read after `admit`: the producer it just settled had admitted an `Error`.
    pub fn settled_failed(&self) -> bool {
        self.settled_failed
    }

    #[cfg(feature = "session-visit")]
    pub(super) fn set_visit_history(&mut self, history: Option<std::sync::Arc<SessionHistory>>) {
        self.visit_history = history;
    }

    /// Close custody only for this producer root, after any successful drain.
    #[cfg(feature = "session-visit")]
    pub(super) fn discard_visit_offers(&self, root: &str) {
        if let Some(history) = self.visit_history.as_ref() {
            history.discard_offers(root);
        }
    }

    pub fn is_live(&self, conversation_id: &str) -> bool {
        self.producers.contains_key(conversation_id)
    }

    /// The ordinal of the next `/steer` command submitted in this conversation (1, 2, ...,
    /// saturating). Call exactly once per submitted command.
    pub fn next_steer_ordinal(&mut self, conversation_id: &str) -> u32 {
        let count = self
            .steer_commands
            .entry(conversation_id.to_string())
            .or_insert(0);
        *count = count.saturating_add(1);
        *count
    }

    /// Queue one steering text, submitted as command `ordinal`, for this conversation's live,
    /// uncancelled producer. Refusals are static and never contain the text.
    pub fn queue_steering(
        &self,
        conversation_id: &str,
        text: String,
        ordinal: u32,
    ) -> Result<(), &'static str> {
        let Some(producer) = self.producers.get(conversation_id) else {
            return Err("No active turn to steer.");
        };
        if producer.cancel.is_cancelled() || producer.failed {
            return Err("This turn is ending and can no longer be steered.");
        }
        producer
            .steering
            .offer(text, ordinal)
            .map_err(SteerRefusal::text)
    }

    /// The mailbox of exactly this live producer identity, for its task scope.
    pub(super) fn steering(&self, conversation_id: &str, identity: u64) -> Option<SteeringMailbox> {
        self.producers
            .get(conversation_id)
            .filter(|p| p.identity == identity)
            .map(|p| p.steering.clone())
    }

    /// The admitted resolved model of this conversation's LIVE producer when its open failure
    /// may arm the one-shot model fallback; `None` once disabled or when no producer is live.
    pub fn fallback_pin(&self, conversation_id: &str) -> Option<String> {
        self.producers
            .get(conversation_id)
            .filter(|producer| producer.fallback_allowed)
            .map(|producer| producer.model.clone())
    }

    /// Mark the live producer as a fallback replacement: its own failure never falls back.
    pub fn disable_fallback(&mut self, conversation_id: &str) {
        if let Some(producer) = self.producers.get_mut(conversation_id) {
            producer.fallback_allowed = false;
        }
    }

    /// Attach the turn's child-cleanup barrier to exactly this producer.
    pub(crate) fn set_child_cleanup(
        &mut self,
        conversation_id: &str,
        identity: u64,
        children: crate::adapters::stop_signal::ChildCleanupBarrier,
    ) {
        let producer = self
            .producers
            .get_mut(conversation_id)
            .expect("registered producer");
        assert_eq!(producer.identity, identity);
        producer.children = Some(children);
    }

    /// Attach the turn's hook state to exactly this producer: retiring the producer stops and
    /// joins its checks before the interruption is acknowledged.
    pub(crate) fn set_hooks(
        &mut self,
        conversation_id: &str,
        identity: u64,
        hooks: std::sync::Arc<crate::domain::services::tool_scheduler::TurnHooks>,
    ) {
        let producer = self
            .producers
            .get_mut(conversation_id)
            .expect("registered producer");
        assert_eq!(producer.identity, identity);
        producer.hooks = Some(hooks);
    }

    /// The live producer's child-cleanup barrier, only while it is `identity`.
    pub(crate) fn child_cleanup(
        &self,
        conversation_id: &str,
        identity: u64,
    ) -> Option<crate::adapters::stop_signal::ChildCleanupBarrier> {
        self.producers
            .get(conversation_id)
            .filter(|p| p.identity == identity)
            .and_then(|p| p.children.clone())
    }

    /// Identity of the conversation's live producer, if any.
    pub fn producer_identity(&self, conversation_id: &str) -> Option<u64> {
        self.producers.get(conversation_id).map(|p| p.identity)
    }

    /// Register before spawning `run_turn`. Every chunk is attributed at its
    /// originating sender, never by looking up a turn when a queued event lands.
    pub fn register(
        &mut self,
        conversation_id: String,
        cancel: CancellationToken,
        model: String,
        domain_tx: mpsc::UnboundedSender<AppEvent>,
    ) -> (u64, mpsc::UnboundedSender<AppEvent>) {
        assert!(
            !self.is_live(&conversation_id),
            "previous conversation producer must be stopped before replacement"
        );
        self.next_identity = self
            .next_identity
            .checked_add(1)
            .expect("producer identity exhausted");
        let identity = self.next_identity;
        // Outcome bookkeeping exists only while terminal status reporting is armed, and only
        // for conversations that still hold a live producer or an unacknowledged outcome.
        if self.track_outcomes {
            self.outcomes
                .entry(conversation_id.clone())
                .or_default()
                .begin_turn();
            let producers = &self.producers;
            self.outcomes.retain(|id, tracker| {
                *id == conversation_id || producers.contains_key(id) || tracker.outcome().is_some()
            });
        }
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let owner = conversation_id.clone();
        let steering = SteeringMailbox::new(owner.clone(), &domain_tx);
        let forwarding_cancel = cancel.clone();
        #[cfg(feature = "session-visit")]
        let close_visit_on_eof = self.visit_history.is_some();
        let forwarder = tokio::spawn(async move {
            let mut closing = false;
            let mut terminal_seen = false;
            let mut buffered_success = None;
            loop {
                let event = tokio::select! {
                    biased;
                    _ = forwarding_cancel.cancelled(), if !closing => {
                        // Stop new ingress but drain events already emitted, in
                        // order. Retired chunks are fenced; unrelated events are
                        // not lost by aborting this forwarding task.
                        receiver.close();
                        closing = true;
                        continue;
                    }
                    event = receiver.recv() => event,
                };
                let Some(event) = event else {
                    // Natural producer EOF is the accounting boundary. Some
                    // adapters emit Usage after a normal terminal; completion
                    // effects must observe that usage before saving/retitling.
                    let stop_reason = buffered_success;
                    // Only a buffered provider terminal is explicit; the
                    // terminal-less EOF below is the runtime's own inference.
                    let explicit_terminal = stop_reason.is_some();
                    #[cfg(feature = "session-visit")]
                    let stop_reason = stop_reason.or_else(|| {
                        // Attribute a fatal provider's terminal-less EOF to its
                        // producer, never whichever tab receives its notice.
                        (close_visit_on_eof && !terminal_seen).then_some(StopReason::Cancelled)
                    });
                    if !closing
                        && !forwarding_cancel.is_cancelled()
                        && let Some(stop_reason) = stop_reason
                    {
                        let _ = domain_tx.send(AppEvent::LocalProviderChunk {
                            conversation_id: owner.clone(),
                            producer_id: identity,
                            chunk: StreamChunk::TurnComplete {
                                stop_reason,
                                explicit_terminal,
                            },
                        });
                    }
                    break;
                };
                let event = match event {
                    AppEvent::ProviderChunk {
                        conversation_id,
                        chunk,
                    } => {
                        // A submission cannot admit chunks for another conversation.
                        if conversation_id != owner {
                            continue;
                        }
                        match &chunk {
                            StreamChunk::TurnComplete {
                                stop_reason: StopReason::EndTurn | StopReason::MaxTokens,
                                explicit_terminal: true,
                            } => {
                                if !terminal_seen {
                                    terminal_seen = true;
                                    if let StreamChunk::TurnComplete { stop_reason, .. } = chunk {
                                        buffered_success = Some(stop_reason);
                                    }
                                }
                                continue;
                            }
                            StreamChunk::TurnComplete {
                                stop_reason: StopReason::Cancelled,
                                ..
                            } => {
                                // A cancelled producer never publishes a prior
                                // buffered success, even if its sender closes.
                                if terminal_seen && buffered_success.is_none() {
                                    continue;
                                }
                                terminal_seen = true;
                                buffered_success = None;
                            }
                            StreamChunk::Usage { .. } => {}
                            _ if terminal_seen => continue,
                            _ => {}
                        }
                        AppEvent::LocalProviderChunk {
                            conversation_id,
                            producer_id: identity,
                            chunk,
                        }
                    }
                    AppEvent::SystemNotice {
                        conversation_id: Some(conversation_id),
                        level: crate::domain::models::NoticeLevel::Error,
                        message,
                    } if conversation_id == owner => AppEvent::LocalProviderOpenFailure {
                        conversation_id,
                        producer_id: identity,
                        message,
                    },
                    other => other,
                };
                if domain_tx.send(event).is_err() {
                    break;
                }
            }
        });
        self.producers.insert(
            conversation_id,
            Producer {
                identity,
                cancel,
                model,
                fallback_allowed: true,
                task: None,
                task_abort: None,
                forwarder: Some(forwarder),
                failed: false,
                children: None,
                hooks: None,
                steering,
            },
        );
        (identity, sender)
    }

    pub fn install_task(&mut self, conversation_id: &str, identity: u64, task: JoinHandle<()>) {
        let producer = self
            .producers
            .get_mut(conversation_id)
            .expect("registered producer");
        assert_eq!(producer.identity, identity);
        assert!(producer.task.is_none(), "producer task already installed");
        producer.task_abort = Some(task.abort_handle());
        producer.task = Some(task);
    }
    /// Join the producer and ordered forwarding tail while retaining admission
    /// and abort ownership. Used by embedders that await a submitted turn.
    pub fn take_task(&mut self, conversation_id: &str) -> Option<JoinHandle<()>> {
        let producer = self.producers.get_mut(conversation_id)?;
        let task = producer.task.take()?;
        let forwarder = producer.forwarder.take()?;
        Some(tokio::spawn(async move {
            task.await.expect("local producer task failed");
            forwarder.await.expect("local producer forwarding failed");
        }))
    }

    pub fn retire(&mut self, conversation_id: &str) {
        if let Some(producer) = self.producers.remove(conversation_id) {
            if let Some(tracker) = self.outcomes.get_mut(conversation_id) {
                tracker.retired();
            }
            producer.steering.close();
            // Read before the task is dropped: which checks this interruption reached.
            let reached = producer
                .hooks
                .as_ref()
                .map(|hooks| hooks.in_flight())
                .unwrap_or_default();
            producer.cancel.cancel();
            if let Some(task) = producer.task_abort {
                task.abort();
            }
            if let Some(hooks) = &producer.hooks {
                settle_hooks(hooks, &producer.steering, &reached);
            }
            #[cfg(feature = "session-visit")]
            self.discard_visit_offers(conversation_id);
        }
    }

    /// The sole ingress fence, before reduction, mirror/usage/model updates or
    /// completion effects. A stale normal terminal cannot close a replacement.
    /// Unrelated bus events are forwarded intact, without draining the bus.
    pub fn admit(&mut self, event: AppEvent) -> Option<(AppEvent, Option<String>)> {
        self.settled_failed = false;
        match event {
            AppEvent::LocalProviderChunk {
                conversation_id,
                producer_id,
                chunk,
            } => {
                if !self
                    .producers
                    .get(&conversation_id)
                    .is_some_and(|producer| producer.identity == producer_id)
                {
                    return None;
                }
                if matches!(&chunk, StreamChunk::Error { .. })
                    && let Some(producer) = self.producers.get_mut(&conversation_id)
                {
                    producer.failed = true;
                }
                if let Some(tracker) = self.outcomes.get_mut(&conversation_id) {
                    tracker.observe(&chunk);
                }
                let terminal = matches!(
                    &chunk,
                    StreamChunk::TurnComplete {
                        stop_reason: StopReason::EndTurn | StopReason::MaxTokens,
                        explicit_terminal: true,
                    }
                );
                let model = if terminal {
                    // Detach finished tasks; do not abort their already-admitted
                    // completion/accounting tail. Old chunks remain fenced.
                    self.producers.remove(&conversation_id).map(|producer| {
                        producer.steering.close();
                        self.settled_failed = producer.failed;
                        producer
                            .steering
                            .answering_model()
                            .unwrap_or(producer.model)
                    })
                } else {
                    None
                };
                Some((
                    AppEvent::ProviderChunk {
                        conversation_id,
                        chunk,
                    },
                    model,
                ))
            }
            AppEvent::LocalProviderOpenFailure {
                conversation_id,
                producer_id,
                message,
            } => {
                let live = self
                    .producers
                    .get(&conversation_id)
                    .is_some_and(|producer| producer.identity == producer_id);
                if live && let Some(tracker) = self.outcomes.get_mut(&conversation_id) {
                    tracker.open_failed();
                }
                live.then_some((
                    AppEvent::LocalProviderOpenFailure {
                        conversation_id,
                        producer_id,
                        message,
                    },
                    None,
                ))
            }
            other => Some((other, None)),
        }
    }

    /// Shared interruption front door for cancel, quit, NewTab and provider
    /// cancellation. Task retirement precedes the synchronous reducer close.
    pub fn interrupt(
        &mut self,
        streaming: &mut StreamingState,
        conversation: &mut Conversation,
        reducer: &mut ReducerState,
        clock: &dyn Clock,
        pending_model: &mut Option<String>,
    ) {
        self.retire(&conversation.id);
        crate::adapters::tui::handlers::turn_finalize::finalize_streaming_turn(
            streaming,
            conversation,
            reducer,
            clock,
        );
        pending_model.take();
    }

    pub fn interrupt_active(
        &mut self,
        tabs: &mut crate::domain::models::tab::TabManager,
        conversation: &mut Conversation,
        streaming: &mut StreamingState,
        pending_model: &mut Option<String>,
    ) {
        let tab = tabs.active_tab_mut();
        self.interrupt(
            streaming,
            conversation,
            &mut tab.reducer,
            &*tab.clock,
            pending_model,
        );
    }

    /// All owned tabs close before any shutdown save, including background work.
    pub fn interrupt_all(
        &mut self,
        tabs: &mut crate::domain::models::tab::TabManager,
        conversation: &mut Conversation,
        streaming: &mut StreamingState,
        pending_model: &mut Option<String>,
    ) {
        self.interrupt_active(tabs, conversation, streaming, pending_model);
        for tab in tabs.tabs_mut() {
            if tab.conversation.id != conversation.id {
                self.interrupt(
                    &mut tab.streaming,
                    &mut tab.conversation,
                    &mut tab.reducer,
                    &*tab.clock,
                    &mut None,
                );
            }
        }
    }
}

impl Drop for TuiTurnLifecycle {
    fn drop(&mut self) {
        #[cfg(feature = "session-visit")]
        let history = self.visit_history.as_deref();
        let mut aborted = false;
        for (_root, producer) in self.producers.drain() {
            producer.steering.close();
            let reached = producer
                .hooks
                .as_ref()
                .map(|hooks| hooks.in_flight())
                .unwrap_or_default();
            producer.cancel.cancel();
            if let Some(task) = producer.task_abort {
                task.abort();
                aborted = true;
            }
            if let Some(hooks) = &producer.hooks {
                settle_hooks(hooks, &producer.steering, &reached);
            }
            #[cfg(feature = "session-visit")]
            if let Some(history) = history {
                history.discard_offers(&_root);
            }
        }
        // An aborted producer's admitted call settles its receipt from a detached
        // task: shutdown waits for it (bounded) so the row is not lost to exit.
        if aborted
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
            && runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            let settled =
                tokio::task::block_in_place(|| runtime.block_on(await_outstanding_receipts()));
            if !settled {
                tracing::error!(
                    "Usage receipts of interrupted calls were not all settled at shutdown"
                );
            }
        }
    }
}

/// Stop and join every check of an interrupted turn before the interruption is acknowledged
/// (Story 23.2b, 2br AC6): the caller finalizes the view only after this returns, so the
/// transcript never says "stopped" while a check's process tree can still be running. The
/// operator is told honestly what the interruption reached: a check stopped mid-run is neither a
/// pass nor a failure, and a tree that could not be proved gone is an error, never a quiet stop.
///
/// Blocks the calling worker (bounded by the runner's join bound) on a multi-thread runtime,
/// which is what the TUI runs on. On a current-thread runtime nothing can be waited for
/// synchronously, so the join runs detached and reports only a failure.
fn settle_hooks(
    hooks: &std::sync::Arc<crate::domain::services::tool_scheduler::TurnHooks>,
    steering: &SteeringMailbox,
    reached: &[crate::domain::models::hooks::HookPhase],
) {
    use crate::domain::models::NoticeLevel;
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    if runtime.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        let (hooks, steering) = (std::sync::Arc::clone(hooks), steering.clone());
        runtime.spawn(async move {
            if let Err(unsettled) = hooks.runner().stop_and_join().await {
                steering.notice(NoticeLevel::Error, &unsettled_text(unsettled.outstanding));
            }
        });
        return;
    }
    let joined = tokio::task::block_in_place(|| runtime.block_on(hooks.runner().stop_and_join()));
    match joined {
        Err(unsettled) => {
            steering.notice(NoticeLevel::Error, &unsettled_text(unsettled.outstanding))
        }
        Ok(()) if !reached.is_empty() => {
            let names: Vec<_> = reached.iter().map(|phase| phase.name()).collect();
            steering.notice(
                NoticeLevel::Advisory,
                &format!(
                    "Interrupted while the {} check was running: it was stopped and its process tree is gone. It counts as neither passed nor failed.",
                    names.join(" and ")
                ),
            );
        }
        Ok(()) => {}
    }
}

fn unsettled_text(outstanding: usize) -> String {
    format!(
        "{outstanding} hook check(s) could not be proved stopped; the turn is not reported as stopped cleanly."
    )
}

/// How long a turn's final save and settlement may take before the surface stops waiting.
const FINAL_SAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Story 23.3r: the TUI's final save of a finished or interrupted turn, then the settlement of
/// the tool output that turn issued. The settlement runs once the save has *resolved* (accepted
/// or refused: a refused save retains the pairs, because the live conversation still shows their excerpts) and never after a save
/// that outran its bound, whose outcome is unknown. The task is the one pending save of the
/// surface; [`fence_final_save`] joins it before any later turn may start, so no producer
/// can hold unadopted output while this settlement runs. A failure to establish what accepted
/// history owns is shown to the operator and nothing is deleted.
pub async fn spawn_final_save(
    pending: &mut Option<JoinHandle<()>>,
    storage: &std::sync::Arc<dyn crate::domain::ports::StoragePort>,
    conversation: Conversation,
    bus: &std::sync::Arc<crate::infrastructure::runtime::event_bus::EventBus>,
) {
    fence_final_save(pending).await;
    let (storage, bus) = (storage.clone(), bus.clone());
    *pending = Some(tokio::spawn(async move {
        let id = conversation.id.clone();
        match tokio::time::timeout(FINAL_SAVE_TIMEOUT, storage.save_conversation(&conversation))
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                // The live conversation still shows this turn's excerpts: collecting their
                // objects now could leave an excerpt whose body is gone once writes return.
                // The pairs stay until a later save accepts them (or recovery proves them dead).
                tracing::error!(
                    "Failed to persist session; its tool output is retained: {}",
                    e
                );
                return;
            }
            Err(_) => {
                tracing::warn!("Final session save timed out; its tool output is not settled");
                return;
            }
        }
        if let Err(e) = storage.settle_tool_outputs(&id).await {
            tracing::error!("Tool-output settlement failed: {e}");
            let _ = bus.emit_domain(AppEvent::SystemNotice {
                conversation_id: Some(id),
                level: crate::domain::models::NoticeLevel::Error,
                message: format!(
                    "Tool-output settlement failed ({e}); stored output is retained for recovery."
                ),
            });
        }
    }));
}

/// Join the surface's pending final save (and its settlement) before a new turn starts.
pub async fn fence_final_save(pending: &mut Option<JoinHandle<()>>) {
    if let Some(previous) = pending.take() {
        let _ = previous.await;
    }
}

/// Wait, bounded, for the usage receipts of calls that were interrupted or
/// aborted (a TUI interrupt or quit retires the producer task) to be appended.
/// Quit and shutdown paths call this before the process exits; the first yield
/// and short pause let an aborted producer's own drop start its settlement.
pub async fn await_outstanding_receipts() -> bool {
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let settled = super::turn::await_receipt_settlements(std::time::Duration::from_secs(3)).await;
    if !settled {
        // Loud, not silent: the caller reports it at quit (usage rows may be missing).
        tracing::error!("Usage receipts of interrupted calls were not all settled before quit");
    }
    settled
}

#[cfg(all(test, feature = "session-visit"))]
mod visit_custody_tests {
    use super::*;
    use crate::adapters::artifact::FileSystemArtifactStore;
    use crate::domain::models::AgentId;
    use crate::domain::models::orchestration_room::{HostBinding, MainVisitKey, VisitReport};
    use crate::domain::models::turn::{PartId, TurnId};
    use crate::infrastructure::subagent::NodeJournal;
    use crate::infrastructure::subagent::session_history::hash_body;
    use std::sync::Arc;

    fn key(root: &str) -> MainVisitKey {
        MainVisitKey {
            conversation_id: root.into(),
            turn_id: TurnId("turn".into()),
            invocation: PartId(1),
            result: PartId(2),
            revision: hash_body("original"),
        }
    }

    fn offered(history: &SessionHistory, root: &str) -> AgentId {
        let attempt = AgentId::new();
        history.begin(root, &attempt).unwrap();
        let report = VisitReport {
            report: None,
            unstructured: true,
            attempt: Some(attempt.clone()),
            expires_at_ms: None,
        };
        history.offer(root, &attempt, "original", report).unwrap();
        attempt
    }

    /// AC2 (c): the lifecycle's `Drop` is a production revocation path that cannot `.await`, so
    /// it must discard exactly the dropped producers' offers through the synchronous custody lock.
    #[tokio::test]
    async fn dropping_the_lifecycle_discards_only_its_producers_unconsumed_offers() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(NodeJournal::open_workspace(dir.path()).await.unwrap());
        let store = Arc::new(FileSystemArtifactStore::new(dir.path()));
        let history = Arc::new(SessionHistory::new(
            journal,
            store,
            HostBinding::new("host", "workspace"),
        ));
        let owned = offered(&history, "root-a");
        let other = offered(&history, "root-b");

        let mut lifecycle = TuiTurnLifecycle::default();
        lifecycle.set_visit_history(Some(history.clone()));
        let (events, _unused) = mpsc::unbounded_channel();
        lifecycle.register(
            "root-a".into(),
            CancellationToken::new(),
            "m".into(),
            events,
        );
        drop(lifecycle);

        assert!(
            !history.admits(&owned),
            "the dropped producer keeps no live grant"
        );
        assert!(history.commit_link(key("root-a"), owned).await.is_err());
        assert!(history.admits(&other), "another root's grant is untouched");
        assert!(history.commit_link(key("root-b"), other).await.is_ok());
    }
}

#[cfg(test)]
mod fallback_eligibility_tests {
    use super::*;
    use crate::domain::models::NoticeLevel;

    fn notice(conversation: Option<&str>, level: NoticeLevel) -> AppEvent {
        AppEvent::SystemNotice {
            conversation_id: conversation.map(str::to_owned),
            level,
            message: "The model m does not exist".into(),
        }
    }

    /// Only the live producer's own Error notice for its conversation becomes a typed open
    /// failure; global, other-conversation and non-Error notices stay generic notices.
    #[tokio::test]
    async fn only_the_producers_own_error_notice_becomes_an_open_failure() {
        let mut lifecycle = TuiTurnLifecycle::default();
        let (domain_tx, mut domain_rx) = mpsc::unbounded_channel();
        let (_id, producer_tx) = lifecycle.register(
            "c1".into(),
            CancellationToken::new(),
            "pinned".into(),
            domain_tx,
        );
        for event in [
            notice(None, NoticeLevel::Error),
            notice(Some("c1"), NoticeLevel::Warning),
            notice(Some("other"), NoticeLevel::Error),
            notice(Some("c1"), NoticeLevel::Error),
        ] {
            producer_tx.send(event).unwrap();
        }
        drop(producer_tx);
        let mut seen = Vec::new();
        while let Some(event) = domain_rx.recv().await {
            seen.push(event);
        }
        assert!(matches!(
            seen[0],
            AppEvent::SystemNotice {
                conversation_id: None,
                ..
            }
        ));
        assert!(matches!(
            seen[1],
            AppEvent::SystemNotice {
                level: NoticeLevel::Warning,
                ..
            }
        ));
        assert!(matches!(seen[2], AppEvent::SystemNotice { .. }));
        assert!(matches!(seen[3], AppEvent::LocalProviderOpenFailure { .. }));
        // A generic notice is forwarded intact and carries no fallback eligibility.
        assert!(matches!(
            lifecycle.admit(notice(Some("c1"), NoticeLevel::Error)),
            Some((AppEvent::SystemNotice { .. }, None))
        ));
    }

    async fn forwarded(chunks: Vec<StreamChunk>) -> Vec<StreamChunk> {
        let mut lifecycle = TuiTurnLifecycle::default();
        let (domain_tx, mut domain_rx) = mpsc::unbounded_channel();
        let (_id, producer_tx) = lifecycle.register(
            "c1".into(),
            CancellationToken::new(),
            "pinned".into(),
            domain_tx,
        );
        for chunk in chunks {
            producer_tx
                .send(AppEvent::ProviderChunk {
                    conversation_id: "c1".into(),
                    chunk,
                })
                .unwrap();
        }
        drop(producer_tx);
        let mut seen = Vec::new();
        while let Some(event) = domain_rx.recv().await {
            if let AppEvent::LocalProviderChunk { chunk, .. } = event {
                seen.push(chunk);
            }
        }
        seen
    }

    /// The TUI producer forwards the provider's own end of turn as an explicit terminal, and a
    /// failed or cut-off turn as an error plus an inferred cancellation: the loop never receives
    /// a terminal that reads as a completed reply for a failure.
    #[tokio::test]
    async fn a_failed_turn_reaches_the_tui_loop_as_an_error_and_never_as_a_completed_reply() {
        let text = || StreamChunk::Text {
            content: "partial".into(),
            parent_tool_use_id: None,
        };
        let done = forwarded(vec![
            text(),
            StreamChunk::provider_terminal(StopReason::EndTurn),
        ])
        .await;
        assert!(
            done.last().is_some_and(StreamChunk::completes_reply),
            "{done:?}"
        );

        let failed = forwarded(vec![
            text(),
            StreamChunk::Error {
                content: "Stream disconnected unexpectedly".into(),
            },
            StreamChunk::inferred_terminal(StopReason::Cancelled),
        ])
        .await;
        assert!(
            failed
                .iter()
                .any(|c| matches!(c, StreamChunk::Error { .. })),
            "{failed:?}"
        );
        assert!(
            !failed.iter().any(StreamChunk::completes_reply),
            "{failed:?}"
        );
        assert!(matches!(
            failed.last(),
            Some(StreamChunk::TurnComplete {
                stop_reason: StopReason::Cancelled,
                explicit_terminal: false
            })
        ));
    }

    /// An obsolete producer's failure is fenced; a replacement producer is ineligible
    /// once disabled, independent of the model it resolved to.
    #[tokio::test]
    async fn obsolete_and_replacement_producers_are_not_fallback_eligible() {
        let mut lifecycle = TuiTurnLifecycle::default();
        let (tx, _rx) = mpsc::unbounded_channel();
        let (old, _old_tx) = lifecycle.register(
            "c1".into(),
            CancellationToken::new(),
            "pinned".into(),
            tx.clone(),
        );
        assert_eq!(lifecycle.fallback_pin("c1").as_deref(), Some("pinned"));
        lifecycle.retire("c1");
        assert_eq!(
            lifecycle.fallback_pin("c1"),
            None,
            "no live producer, no eligibility"
        );
        let (new, _new_tx) =
            lifecycle.register("c1".into(), CancellationToken::new(), "pinned".into(), tx);
        let failure = |producer_id| AppEvent::LocalProviderOpenFailure {
            conversation_id: "c1".into(),
            producer_id,
            message: "x".into(),
        };
        assert!(
            lifecycle.admit(failure(old)).is_none(),
            "stale failure never reaches the loop"
        );
        assert!(lifecycle.admit(failure(new)).is_some());
        // Same model as the pin, yet disabled: the replacement can never re-enter fallback.
        lifecycle.disable_fallback("c1");
        assert_eq!(lifecycle.fallback_pin("c1"), None);
    }
}

#[cfg(test)]
mod steering_ordinal_tests {
    use super::*;

    fn message(event: AppEvent) -> String {
        match event {
            AppEvent::SystemNotice { message, .. } => message,
            _ => panic!("expected a system notice"),
        }
    }

    /// The count is per conversation, spans producers, and a second conversation starts at 1.
    #[test]
    fn steer_ordinals_count_per_conversation_across_producers() {
        let mut lifecycle = TuiTurnLifecycle::default();
        assert_eq!(lifecycle.next_steer_ordinal("c1"), 1);
        assert_eq!(lifecycle.next_steer_ordinal("c2"), 1);
        assert_eq!(lifecycle.next_steer_ordinal("c1"), 2);
        assert_eq!(lifecycle.next_steer_ordinal("c1"), 3);
    }

    #[tokio::test]
    async fn steer_ordinal_survives_producer_replacement() {
        let mut lifecycle = TuiTurnLifecycle::default();
        let (domain_tx, _domain_rx) = mpsc::unbounded_channel();
        assert_eq!(lifecycle.next_steer_ordinal("c1"), 1);
        lifecycle.register(
            "c1".into(),
            CancellationToken::new(),
            "m".into(),
            domain_tx.clone(),
        );
        lifecycle.retire("c1");
        lifecycle.register("c1".into(), CancellationToken::new(), "m".into(), domain_tx);
        assert_eq!(lifecycle.next_steer_ordinal("c1"), 2);
        assert_eq!(lifecycle.queue_steering("c1", "t".into(), 2), Ok(()));
        assert_eq!(
            lifecycle.queue_steering("c1", "u".into(), 3),
            Err("A steering message is already waiting for this turn.")
        );
        assert_eq!(
            lifecycle.queue_steering("other", "t".into(), 1),
            Err("No active turn to steer.")
        );
    }

    #[test]
    fn steer_ordinal_saturates_instead_of_wrapping() {
        let mut lifecycle = TuiTurnLifecycle::default();
        lifecycle.steer_commands.insert("c1".into(), u32::MAX);
        assert_eq!(lifecycle.next_steer_ordinal("c1"), u32::MAX);
    }

    #[test]
    fn mailbox_reports_the_pending_commands_own_ordinal() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mailbox = SteeringMailbox::new("c1".into(), &tx);
        mailbox.offer("a".into(), 1).unwrap();
        assert_eq!(mailbox.take().as_deref(), Some("a"));
        mailbox.sent();
        assert_eq!(message(rx.try_recv().unwrap()), "Steering sent");

        mailbox.offer("b".into(), 2).unwrap();
        assert_eq!(mailbox.take().as_deref(), Some("b"));
        mailbox.sent();
        assert_eq!(message(rx.try_recv().unwrap()), "Steering sent (2)");

        mailbox.offer("c".into(), 2).unwrap();
        mailbox.close();
        assert_eq!(message(rx.try_recv().unwrap()), "Steering (2) was not sent");
    }

    /// Story 23.9: a taken text that never reached a request is settled as not sent, once.
    #[test]
    fn story23_9_a_taken_text_that_never_dispatched_is_settled_not_sent() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mailbox = SteeringMailbox::remote("c1".into(), tx);
        mailbox.offer("x".into(), 4).unwrap();
        assert!(mailbox.take().is_some());
        mailbox.unsent();
        assert_eq!(rx.try_recv().unwrap(), SteerSettled::NotSent { ordinal: 4 });
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn first_command_not_sent_report_is_unsuffixed() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mailbox = SteeringMailbox::new("c1".into(), &tx);
        mailbox.offer("a".into(), 1).unwrap();
        mailbox.close();
        assert_eq!(message(rx.try_recv().unwrap()), "Steering was not sent");
    }
}
