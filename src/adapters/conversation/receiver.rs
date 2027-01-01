// ---- Story 26.3: the receiving session's conversation front door -----------------------
//
// Story 27.2 (owned groups): a wake is claimed by the triple
// `(principal, wake_id, incarnation)`. Read it with `ConversationReceiver::staged_wake_claim`,
// re-check it under a turn lock with `staged_wake_for`, read the owned group staged under
// exactly that claim with `staged_owned`, and withdraw exactly that
// claim with `unstage_claim`. `submit_owned` is the one door an owned group enters by.

use super::policy::{Accept, ConversationPolicy};
use super::scheduler::RunningTurn;
use crate::adapters::rap::VerifiedPeerConsent;
use crate::domain::models::PeerId;
use crate::domain::models::conversation_delivery::{
    AskAddressee, AskHandle, ConversationItem, Cursor, DecisionError, DecisionOutcome,
    DeliveryIntent, DeliveryMode, DeliveryReceipt, DestinationBinding, GrantId, GroupId,
    HeldDecision, ItemKey, ItemParts, LastConfirmed, LocalAuthor, LocalPrincipal, MessageId,
    NotSentReason, Origin, OwnedGroup, Principal, PrincipalKey, ReadHandle, RefusalReason,
    SendHandle, SessionIncarnation, ThreadId, VerifiedItem, WatchResult, WriterLease,
};
use crate::domain::ports::conversation_delivery::{GrantAuthority, QualifiedGrant, SubmitError};
pub use crate::domain::services::conversation_mailbox::SessionError;
use crate::domain::services::conversation_mailbox::{
    Boundary, ConversationMailbox, IngestOutcome, IngestPolicy, Startup, StepToken,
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
    /// The receiver grant the sender signed for. Admission decides again, after any
    /// wait, that it is still this receiver's qualified grant for the peer.
    pub grant: GrantId,
    pub body: String,
    /// How long the sender signed the item to live, counted from `arrived` (not the
    /// frame's own validity). Admission cuts it to the receiver's cap for the mode.
    pub valid_for_ms: u64,
    /// When it arrived. The horizon is fixed from this instant, not from whenever the
    /// mailbox is reached.
    pub arrived: std::time::Instant,
}

/// How long a local session's item stays valid, however long its sender asked: the
/// horizon of the item, of the ask it opens and of the sender's record (ADR-27-1-01).
pub const LOCAL_ITEM_LIFETIME_MS: u64 = 3_600_000;

/// What a local session's frame asks for. The reply names only the ask it answers;
/// `admit_local` completes the parent handle, so a frame never says who asked or who
/// was asked.
#[derive(Clone, Debug)]
pub enum LocalIntent {
    Text,
    Ask(AskAddressee),
    Reply {
        thread: ThreadId,
        message: MessageId,
        /// This session's incarnation when it asked.
        asker_incarnation: SessionIncarnation,
        /// The answering session's incarnation as the ask named it.
        addressee_incarnation: SessionIncarnation,
    },
}

/// What the local-session adapter verified about one arrival: the principal it proved
/// for the sender (kernel credentials, pinned key, stable scope), never a frame field,
/// and the signed fields. The display ID is the label the writer sees.
#[derive(Clone, Debug)]
pub struct LocalArrival {
    pub source: LocalPrincipal,
    pub display_id: String,
    pub thread: ThreadId,
    pub message: MessageId,
    pub mode: DeliveryMode,
    pub source_incarnation: SessionIncarnation,
    /// The receiving incarnation the sender addressed. It must be this session's.
    pub destination_incarnation: SessionIncarnation,
    pub body: String,
    /// How long the sender asks the item to stay valid; capped at
    /// [`LOCAL_ITEM_LIFETIME_MS`].
    pub lifetime_ms: u64,
    /// When it arrived. The horizon is fixed from this instant.
    pub arrived: std::time::Instant,
    pub intent: LocalIntent,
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

/// Which turn a staged wake may ride. Staging fixes this; nothing else can claim it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WakeBinding {
    /// A wake turn the scheduler starts for this work: only that turn's first request.
    Wake,
    /// A steer for the turn that was running when it was staged (its generation): only
    /// a step result of exactly that turn. If that turn ends first it becomes a wake.
    Turn(u64),
}

struct Staged {
    injection: ConversationInjection,
    binding: WakeBinding,
    /// The owned group this wake carries; `None` for any other wake.
    owned: Option<StagedOwned>,
}

/// What an owned group's staged wake is, read under the lock of the claim that names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedOwned {
    pub group: GroupId,
    /// Names the delegation lineage the group belongs to.
    pub lineage_ref: String,
    /// The marked block exactly as it will ride the request.
    pub block: String,
    /// The owned children's names, in declared order.
    pub children: Vec<String>,
}

/// What one turn is, as the hook serving it sees it: the daemon's turn generation and,
/// for the wake turn the scheduler started, whose work it carries. An operator turn
/// (or any other) has no `wake_for` and can never take a wake staged for another turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnScope {
    pub generation: u64,
    pub wake_for: Option<PrincipalKey>,
    /// The exact staged wake (its injection id) this turn was started for.
    pub wake_id: Option<u64>,
}

/// How many retired items wait for their publisher. Past it the oldest are dropped: that
/// sender is not told, and meets the stale-incarnation refusal on its next frame.
pub const MAX_RETIRED: usize = 1024;

/// An item a session replacement retired, with what a publisher needs to tell its sender.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetiredItem {
    pub key: ItemKey,
    pub thread: ThreadId,
    /// The sender's incarnation.
    pub source_incarnation: SessionIncarnation,
    /// The receiving incarnation that ended.
    pub destination_incarnation: SessionIncarnation,
    /// The grant the item was admitted under; a local session's has none.
    pub grant: Option<GrantId>,
    /// `Refused(StaleIncarnation)`, or `Unknown` for an item whose block was already
    /// confirmed onto a request, which may have been sent.
    pub receipt: DeliveryReceipt,
}

struct ReceiverState {
    mailbox: ConversationMailbox,
    /// Takes whose block was confirmed onto a provider request. Only an unconfirmed take
    /// can still be withdrawn (a refusal, a replacement).
    confirmed: std::collections::HashSet<u64>,
    /// Items the last replacements retired, until [`ConversationReceiver::take_retired`].
    retired: std::collections::VecDeque<RetiredItem>,
    /// Highest revoked pair generation per peer.
    revoked: std::collections::HashMap<PeerId, u64>,
    step: Option<StepToken>,
    /// The daemon turn generation the current step belongs to, when a scoped hook
    /// reported it. A cancel is only ever fired against the turn that owns the step.
    step_generation: Option<u64>,
    /// Highest turn generation known to have ended.
    finished_generation: u64,
    next_take: u64,
    taken: std::collections::HashMap<u64, Vec<ItemKey>>,
    /// Work the scheduler activated; at most one wake is staged at a time and it is
    /// bound to the one turn that may carry it.
    staged: Option<Staged>,
    /// An interrupt cancelled a running turn and its cleanup is not yet proved: the
    /// staged replacement (this injection id) may not start.
    cleanup_pending: Option<u64>,
    /// The qualified grant each held item was admitted under. An item whose grant is
    /// no longer the peer's current one is refused wherever it waits.
    grants: std::collections::HashMap<ItemKey, Bound>,
    /// The writer's policy for unsolicited content from local sessions. Hold until set.
    session_policy: Accept,
    /// The sessions this one's agent may send to, each bound to the incarnation the
    /// writer selected.
    targets: std::collections::HashSet<(LocalPrincipal, SessionIncarnation)>,
}

/// The grant one item was admitted under, and which item that was: a later item that
/// takes the same key (after the first expired) is another, with its own binding.
#[derive(Clone, Debug)]
struct Bound {
    grant: GrantId,
    serial: u64,
}

/// What one decision about a peer's pairing speaks for: the work and the asks that
/// existed when the decision began (before its authority read), each item with the
/// grant it was admitted under. Anything that appears afterwards (a re-paired
/// successor's first frame, say) is not covered and is never retired by it.
struct Cover {
    peer: PeerId,
    items: Vec<CoveredItem>,
    asks: Vec<AskHandle>,
}

struct CoveredItem {
    key: ItemKey,
    serial: u64,
    /// `None`: no grant is recorded for this item, which is never a match.
    bound: Option<GrantId>,
}

impl CoveredItem {
    /// A positive match: the item has a recorded grant and the pairing stands at that
    /// very grant. Absent on both sides is a refusal, never a match.
    fn qualifies(&self, current: Option<&GrantId>) -> bool {
        matches!((&self.bound, current), (Some(bound), Some(current)) if bound == current)
    }
}

/// The outcome of one fence: what it refused, and the items its decision found still
/// qualified. A scheduling decision acts on those and on nothing else.
#[derive(Debug, Default)]
pub struct Fenced {
    pub retired: Vec<ItemKey>,
    verified: std::collections::HashSet<(ItemKey, u64)>,
}

impl Fenced {
    fn covers(&self, key: &ItemKey, serial: u64) -> bool {
        // A local principal has no pairing to decide.
        matches!(key.principal, PrincipalKey::Local(_))
            || self.verified.contains(&(key.clone(), serial))
    }
}

/// An interrupt's cancellation that is selected, with its replacement staged behind the
/// cleanup gate, but not yet fired: the exact item's grant is decided afresh first
/// ([`ConversationReceiver::commit_cancel`]).
#[derive(Clone, Debug)]
pub struct PendingCancel {
    key: ItemKey,
    serial: u64,
    replacement: u64,
    step: StepToken,
    /// The turn (its daemon generation) whose token this is.
    generation: u64,
    token: tokio_util::sync::CancellationToken,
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
    /// The staged replacement an interrupt's cancel is waiting on: judge its cleanup
    /// with [`ConversationReceiver::cleanup_settled`].
    pub replacement: Option<u64>,
    /// A fenced schedule selected an interrupt's cancellation but fired nothing: the
    /// exact item's grant is decided afresh and the cancel committed by
    /// [`ConversationReceiver::commit_cancel`].
    pub pending_cancel: Option<PendingCancel>,
}

/// One receiving session: operator-owned policy in front of the mailbox, and the
/// turn runtime's conversation hook behind it. Slices 3 and 4 give it its wire
/// and scheduler; nothing constructs it by default, so nothing is received.
pub struct ConversationReceiver {
    state: parking_lot::Mutex<ReceiverState>,
    policy: ConversationPolicy,
    /// Where a fresh decision about a peer's pairing comes from. Blocking; never
    /// called with `state` held.
    authority: std::sync::Arc<dyn GrantAuthority>,
    /// Woken after every change to the mailbox's state, so the receipt publisher follows
    /// the read stream without polling on a timer.
    changed: std::sync::Arc<tokio::sync::Notify>,
    /// Woken on the same changes for the scheduler's deadline timer. A `Notify` hands one
    /// waiter its wake-up, so the timer cannot share the follower's.
    deadlines: std::sync::Arc<tokio::sync::Notify>,
    local: LocalPrincipal,
    /// This session's own principal for local-session traffic, bound once.
    session: std::sync::OnceLock<LocalPrincipal>,
    now_ms: std::sync::Arc<dyn Fn() -> u64 + Send + Sync>,
}

/// Wakes whoever follows the mailbox (the receipt follower, the deadline timer) when the
/// method that holds it returns, after every lock of that method has been released.
struct Wake<'a>(&'a tokio::sync::Notify, &'a tokio::sync::Notify);

impl Drop for Wake<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
        self.1.notify_one();
    }
}

/// The session's end wakes the deadline timer, which then ends with it.
impl Drop for ConversationReceiver {
    fn drop(&mut self) {
        self.deadlines.notify_one();
    }
}

/// A new incarnation from the system CSPRNG: the identity of one session until it is
/// replaced.
#[must_use]
pub fn fresh_incarnation() -> SessionIncarnation {
    let mut incarnation = [0_u8; 16];
    rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut incarnation);
    SessionIncarnation::from_bytes(incarnation)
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
        authority: std::sync::Arc<dyn GrantAuthority>,
    ) -> Self {
        let mailbox = ConversationMailbox::new(incarnation, policy.limits(), startup, now_ms());
        Self {
            state: parking_lot::Mutex::new(ReceiverState {
                mailbox,
                confirmed: std::collections::HashSet::new(),
                retired: std::collections::VecDeque::new(),
                revoked: std::collections::HashMap::new(),
                step: None,
                step_generation: None,
                finished_generation: 0,
                next_take: 0,
                taken: std::collections::HashMap::new(),
                staged: None,
                cleanup_pending: None,
                grants: std::collections::HashMap::new(),
                session_policy: Accept::Hold,
                targets: std::collections::HashSet::new(),
            }),
            policy,
            authority,
            changed: std::sync::Arc::new(tokio::sync::Notify::new()),
            deadlines: std::sync::Arc::new(tokio::sync::Notify::new()),
            local,
            session: std::sync::OnceLock::new(),
            now_ms,
        }
    }

    /// Whether a hook (or, with `None`, any caller) bound to `incarnation` may act on this
    /// state: the session is open and it is the one the caller was started under.
    fn serves(state: &ReceiverState, incarnation: Option<SessionIncarnation>) -> bool {
        state.mailbox.is_open()
            && incarnation.is_none_or(|bound| bound == state.mailbox.incarnation())
    }

    /// The incarnation, while ingress is open.
    fn open_incarnation(&self) -> Option<SessionIncarnation> {
        let state = self.state.lock();
        state.mailbox.is_open().then(|| state.mailbox.incarnation())
    }

    /// End this session (ADR-27-1-02 §4). From this moment every admission, schedule,
    /// claim, hook take, confirm and writer decision for the old incarnation is refused.
    /// Every item is retired: pending, held and staged ones and takes not yet confirmed
    /// as refused with the stale-incarnation reason; the items of a block already
    /// confirmed onto a request as `Unknown`, because the request may have gone out. That
    /// block may finish, but its take is gone and take numbers are never reused, so its
    /// witness and settlement change nothing in the successor. Open asks in both
    /// directions, watches, the session policy and the allowed targets are forgotten.
    /// Both wake meters, their stamps, the newcomer table, the clock and a running
    /// cold-start hold are kept, as are pairing revocations. Idempotent while closed.
    pub fn close_session(&self) {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        if !state.mailbox.is_open() {
            return;
        }
        let confirmed: std::collections::HashSet<ItemKey> = state
            .confirmed
            .iter()
            .filter_map(|id| state.taken.get(id))
            .flatten()
            .cloned()
            .collect();
        let retired = state.mailbox.close(&|key| {
            if confirmed.contains(key) {
                DeliveryReceipt::Unknown(LastConfirmed::Queued)
            } else {
                DeliveryReceipt::Refused(RefusalReason::StaleIncarnation)
            }
        });
        let destination_incarnation = state.mailbox.incarnation();
        for entry in retired {
            let grant = state
                .grants
                .get(&entry.key)
                .filter(|bound| bound.serial == entry.serial)
                .map(|bound| bound.grant.clone());
            if state.retired.len() >= MAX_RETIRED {
                state.retired.pop_front();
            }
            state.retired.push_back(RetiredItem {
                thread: entry.item.thread().clone(),
                source_incarnation: entry.item.source_incarnation(),
                destination_incarnation,
                key: entry.key,
                grant,
                receipt: entry.receipt,
            });
        }
        state.grants.clear();
        state.taken.clear();
        state.confirmed.clear();
        state.staged = None;
        state.cleanup_pending = None;
        state.step = None;
        state.step_generation = None;
        state.session_policy = Accept::Hold;
        state.targets.clear();
    }

    /// Open ingress again under a fresh incarnation, after [`Self::close_session`].
    ///
    /// # Errors
    /// [`SessionError::AlreadyOpen`] when the session is open;
    /// [`SessionError::Reused`] when `incarnation` is the one that ended.
    pub fn open_session(&self, incarnation: SessionIncarnation) -> Result<(), SessionError> {
        let _wake = Wake(&self.changed, &self.deadlines);
        self.state.lock().mailbox.open(incarnation)
    }

    /// What the replacements since the last call retired, oldest first, for a publisher
    /// to tell each sender. At most [`MAX_RETIRED`] wait.
    pub fn take_retired(&self) -> Vec<RetiredItem> {
        self.state.lock().retired.drain(..).collect()
    }

    /// This session's local principal.
    #[must_use]
    pub fn local(&self) -> &LocalPrincipal {
        &self.local
    }

    /// The incarnation this session issues to peers; while the session is closed, the one
    /// that ended.
    #[must_use]
    pub fn incarnation(&self) -> SessionIncarnation {
        self.state.lock().mailbox.incarnation()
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

    /// The asks addressed to this side that are still open at this receiver's clock now:
    /// one past its horizon is not offered even if nothing has swept it out yet.
    #[must_use]
    pub fn reply_wanted(
        &self,
    ) -> Vec<(
        crate::domain::models::conversation_delivery::AskHandle,
        crate::domain::models::conversation_delivery::AskAddressee,
    )> {
        let now = (self.now_ms)();
        self.with_mailbox(|mailbox| mailbox.reply_wanted(now))
    }

    /// Read or drive the mailbox directly (observation, writer-surface adapters).
    pub fn with_mailbox<R>(&self, f: impl FnOnce(&mut ConversationMailbox) -> R) -> R {
        f(&mut self.state.lock().mailbox)
    }

    /// Notified after every change to the mailbox's state.
    #[must_use]
    pub fn change_notifier(&self) -> std::sync::Arc<tokio::sync::Notify> {
        std::sync::Arc::clone(&self.changed)
    }

    /// Notified after every change to the mailbox's state, for the one deadline timer.
    #[must_use]
    pub fn deadline_notifier(&self) -> std::sync::Arc<tokio::sync::Notify> {
        std::sync::Arc::clone(&self.deadlines)
    }

    /// Retire the waiting items that ran out of validity, and only those: the senders are
    /// told as for any retirement, whatever the session is doing (a staged wake included).
    /// Returns how many.
    pub fn retire_expired(&self) -> usize {
        let _wake = Wake(&self.changed, &self.deadlines);
        let now = (self.now_ms)();
        self.state.lock().mailbox.expire(now).len()
    }

    /// The time, on this receiver's clock, at which the first item that waits (held or
    /// queued) runs out of validity; `None` when nothing waits.
    #[must_use]
    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.state.lock().mailbox.next_expiry()
    }

    /// The local alias of `peer` while its pairing stands (a fresh decision, never a cache).
    #[must_use]
    pub fn alias_of(&self, peer: &PeerId) -> Option<String> {
        self.authority.qualified(peer).map(|grant| grant.alias)
    }

    /// The grant `key`'s item was admitted under, while it is still held.
    #[must_use]
    pub fn grant_of(&self, key: &ItemKey) -> Option<GrantId> {
        self.state
            .lock()
            .grants
            .get(key)
            .map(|bound| bound.grant.clone())
    }

    /// The only way verified content enters: policy, revocation, enforced sender
    /// consent, then the mailbox. A consent decline and an operator refusal win
    /// over everything, an expected reply included; consent allowing is not a
    /// release, so unsolicited content still holds unless the operator allows the
    /// peer. No prompt is ever answered from the text.
    pub async fn admit(&self, consent: &dyn SenderConsent, arrival: VerifiedArrival) -> Admission {
        let _wake = Wake(&self.changed, &self.deadlines);
        let Some(mut verdict) = self.policy.ingest_policy(&arrival.peer) else {
            return Admission::NotAccepted;
        };
        // The signed incarnation is checked first: stale content never opens a
        // consent card, holds, wakes or cancels anything (ADR §2). A session that is
        // closed has no incarnation to match.
        let Some(incarnation) = self.open_incarnation() else {
            return Admission::Decided(IngestOutcome::Refused(RefusalReason::StaleIncarnation));
        };
        if arrival.destination_incarnation != incarnation {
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
        // Everything that fixes what this arrival may do is pinned *now*, before the
        // first await: its validity horizon on the monotonic clock (the signed validity
        // less everything since the frame arrived) and the step it observed. A consent
        // card that stays open neither extends the first nor retargets an interrupt to
        // a later step.
        let valid_for = crate::adapters::rap::remaining_validity_ms(
            arrival
                .valid_for_ms
                .min(crate::adapters::rap::item_lifetime_cap_ms(arrival.mode)),
            arrival.arrived.elapsed(),
        );
        if valid_for == 0 {
            // Already past what the sender signed: no card, no hold, no wake.
            return Admission::Decided(IngestOutcome::Refused(RefusalReason::Expired));
        }
        let valid_until_ms = (self.now_ms)().saturating_add(valid_for);
        let seen = self.state.lock().mailbox.observe_step();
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
                incarnation,
                grant: None,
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
        // The consent card may have been open for a long time. Decide again, now, whether
        // the grant this content was signed for is still the peer's qualified one: a
        // fresh decision, immediately before the mailbox takes the item. What that
        // decision covers is what existed before it read.
        let cover = self.cover(&arrival.peer);
        let current = self.current_grant(&arrival.peer).await;
        if current.as_ref().map(|q| &q.grant) != Some(&arrival.grant) {
            self.retire_covered(&cover, current.as_ref().map(|q| &q.grant));
            return Admission::Revoked;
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
        let key = key_of(&item);
        let verified = VerifiedItem {
            item,
            valid_until_ms,
        };
        let outcome = state.mailbox.ingest_at_step(verified, &verdict, now, seen);
        if matches!(outcome, IngestOutcome::Accepted { .. }) {
            let state = &mut *state;
            let mailbox = &state.mailbox;
            state
                .grants
                .retain(|held, _| mailbox.valid_until(held).is_some());
            if let Some(serial) = mailbox.serial_of(&key) {
                state.grants.insert(
                    key,
                    Bound {
                        grant: arrival.grant,
                        serial,
                    },
                );
            }
        }
        Admission::Decided(outcome)
    }

    /// Bind this session's own principal for local-session traffic. Set once: the first
    /// call wins and a later one changes nothing (it returns `false`). Until it is
    /// bound, every local arrival is refused.
    pub fn bind_session(&self, principal: LocalPrincipal) -> bool {
        self.session.set(principal).is_ok()
    }

    /// The only way a local session's content enters: the adapter proved the source,
    /// and this decides under one lock. No consent card and no pairing grant exist
    /// here; the writer's session policy is the gate. The ask a reply answers is built
    /// here from this session and the verified source, never from the frame.
    pub fn admit_local(&self, arrival: LocalArrival) -> Admission {
        let _wake = Wake(&self.changed, &self.deadlines);
        let Some(session) = self.session.get() else {
            return Admission::NotAccepted;
        };
        if !arrival.source.is_session() || arrival.source == *session {
            return Admission::NotAccepted;
        }
        let mut state = self.state.lock();
        // Both time samples are taken under the lock, so a wait for it neither shortens
        // nor lengthens the item's horizon: it is the arrival's lifetime from the arrival.
        let now = (self.now_ms)();
        let allow_unsolicited = match state.session_policy {
            Accept::Refuse => return Admission::NotAccepted,
            Accept::Allow => true,
            Accept::Hold => false,
        };
        let hold_expected = state.session_policy == Accept::Hold;
        if !Self::serves(&state, Some(arrival.destination_incarnation)) {
            return Admission::Decided(IngestOutcome::Refused(RefusalReason::StaleIncarnation));
        }
        let incarnation = state.mailbox.incarnation();
        let valid_for = crate::adapters::rap::remaining_validity_ms(
            arrival.lifetime_ms.min(LOCAL_ITEM_LIFETIME_MS),
            arrival.arrived.elapsed(),
        );
        if valid_for == 0 {
            return Admission::Decided(IngestOutcome::Refused(RefusalReason::Expired));
        }
        let source = Principal::Local(arrival.source.clone());
        let intent = match arrival.intent {
            LocalIntent::Text => DeliveryIntent::Text,
            LocalIntent::Ask(addressee) => DeliveryIntent::Ask(addressee),
            LocalIntent::Reply {
                thread,
                message,
                asker_incarnation,
                addressee_incarnation,
            } => DeliveryIntent::Reply(AskHandle {
                asker: Principal::Local(session.clone()),
                asker_incarnation,
                addressee: source.clone(),
                addressee_incarnation,
                thread,
                message,
            }),
        };
        let Ok(item) = ConversationItem::new(ItemParts {
            intent,
            thread: arrival.thread,
            message: arrival.message,
            mode: arrival.mode,
            origin: Origin::peer(&arrival.display_id, source),
            source_incarnation: arrival.source_incarnation,
            destination: DestinationBinding {
                principal: Principal::Local(session.clone()),
                incarnation,
                grant: None,
            },
            body: arrival.body,
        }) else {
            return Admission::Malformed;
        };
        let verified = VerifiedItem {
            item,
            valid_until_ms: now.saturating_add(valid_for),
        };
        let verdict = IngestPolicy {
            allow_unsolicited,
            deny: false,
            can_interrupt: self
                .policy
                .can_interrupt(&PrincipalKey::Local(arrival.source)),
            hold_expected,
        };
        Admission::Decided(state.mailbox.ingest(verified, &verdict, now))
    }

    /// The writer's policy for content from local sessions. Under hold an expected
    /// reply is held too, its ask reserved until the writer releases it.
    #[must_use]
    pub fn session_policy(&self) -> Accept {
        self.state.lock().session_policy
    }

    /// Change the session policy under the lock admission takes. Allowing never
    /// releases what is held. Refusing retires every pending and held local-session
    /// item with a definitive refusal, and withdraws every take that carries one and was
    /// not yet confirmed onto a request (a staged wake, or a block taken and awaiting its
    /// confirmation): it goes no further, also after a change back to allow. A take
    /// already confirmed keeps its provider evidence. Paired items are untouched.
    /// Returns what was retired.
    pub fn set_session_policy(&self, accept: Accept) -> Vec<ItemKey> {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        state.session_policy = accept;
        if accept != Accept::Refuse {
            return Vec::new();
        }
        let is_session = |principal: &PrincipalKey| matches!(principal, PrincipalKey::Local(local) if local.is_session());
        let mut retired = state
            .mailbox
            .refuse_principals(&is_session, RefusalReason::ConsentDeclined);
        let withdrawn: Vec<u64> = state
            .taken
            .iter()
            .filter(|(id, keys)| {
                !state.confirmed.contains(*id) && keys.iter().any(|key| is_session(&key.principal))
            })
            .map(|(id, _)| *id)
            .collect();
        for id in withdrawn {
            if state
                .staged
                .as_ref()
                .is_some_and(|staged| staged.injection.id == id)
            {
                state.staged = None;
            }
            if state.cleanup_pending == Some(id) {
                state.cleanup_pending = None;
            }
            for key in state.taken.remove(&id).unwrap_or_default() {
                let reason = if is_session(&key.principal) {
                    RefusalReason::ConsentDeclined
                } else {
                    RefusalReason::NotDispatched
                };
                let _ = state.mailbox.settle(&key, DeliveryReceipt::Refused(reason));
                retired.push(key);
            }
        }
        retired
    }

    /// Let this session's agent send to `session` as it is now: bound to that
    /// incarnation, so a later occupant needs a fresh selection.
    pub fn allow_target(&self, session: LocalPrincipal, incarnation: SessionIncarnation) {
        self.state.lock().targets.insert((session, incarnation));
    }

    /// Whether the writer selected exactly this session incarnation as a send target.
    #[must_use]
    pub fn target_allowed(
        &self,
        session: &LocalPrincipal,
        incarnation: SessionIncarnation,
    ) -> bool {
        self.state
            .lock()
            .targets
            .contains(&(session.clone(), incarnation))
    }

    /// The send targets the writer selected, as they stand.
    #[must_use]
    pub fn allowed_targets(&self) -> Vec<(LocalPrincipal, SessionIncarnation)> {
        self.state.lock().targets.iter().cloned().collect()
    }

    /// Stop letting this session's agent send to `session` at `incarnation`. `true` when it
    /// was allowed.
    pub fn withdraw_target(
        &self,
        session: &LocalPrincipal,
        incarnation: SessionIncarnation,
    ) -> bool {
        self.state
            .lock()
            .targets
            .remove(&(session.clone(), incarnation))
    }

    /// One fresh decision about `peer`'s pairing, on a blocking worker: the stable
    /// cross-process lock, the current files, decided before it unlocks.
    pub(crate) async fn current_grant(&self, peer: &PeerId) -> Option<QualifiedGrant> {
        let authority = std::sync::Arc::clone(&self.authority);
        let peer = peer.clone();
        tokio::task::spawn_blocking(move || authority.qualified(&peer))
            .await
            .ok()
            .flatten()
    }

    /// What a decision about `peer` that starts now covers: its waiting and taken work
    /// with the grant each was admitted under, and its asks. Take it *before* reading
    /// the pairing authority, so whatever arrives during the read is not covered.
    fn cover(&self, peer: &PeerId) -> Cover {
        Self::cover_locked(&self.state.lock(), peer)
    }

    fn cover_locked(state: &ReceiverState, peer: &PeerId) -> Cover {
        let principal = PrincipalKey::Peer(peer.clone());
        Cover {
            peer: peer.clone(),
            items: state
                .mailbox
                .items_of(&principal)
                .into_iter()
                .map(|(key, serial)| {
                    let bound = state
                        .grants
                        .get(&key)
                        .filter(|bound| bound.serial == serial)
                        .map(|bound| bound.grant.clone());
                    CoveredItem { key, serial, bound }
                })
                .collect(),
            asks: state.mailbox.asks_of(&principal),
        }
    }

    /// Refuse (as revoked) the items `cover` covers whose grant is not `current`, and
    /// unstage a wake that carries one. A successor grant's work, and anything that
    /// arrived after the cover was taken, is untouched: the test is the exact grant and
    /// item each was bound to, never "whatever is there now".
    fn retire_covered(&self, cover: &Cover, current: Option<&GrantId>) -> Vec<ItemKey> {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        if current.is_none() {
            // Nothing of the pairing survives: the asks it covered go with its work.
            state.mailbox.forget_asks(&cover.asks);
        }
        let stale: Vec<(ItemKey, u64)> = cover
            .items
            .iter()
            .filter(|item| !item.qualifies(current))
            .map(|item| (item.key.clone(), item.serial))
            .collect();
        if stale.is_empty() {
            return Vec::new();
        }
        let mut retired = state.mailbox.revoke_items(&stale);
        for (key, serial) in &stale {
            if state
                .grants
                .get(key)
                .is_some_and(|bound| bound.serial == *serial)
            {
                state.grants.remove(key);
            }
        }
        // A staged wake that carries one of them has not reached a request: it goes no
        // further (its other items are refused as never dispatched, not as revoked).
        let covered_stale = |state: &ReceiverState, key: &ItemKey| {
            stale.iter().any(|(stale_key, serial)| {
                stale_key == key && state.mailbox.serial_of(key) == Some(*serial)
            })
        };
        if let Some(id) = state.staged.as_ref().map(|staged| staged.injection.id)
            && state
                .taken
                .get(&id)
                .is_some_and(|keys| keys.iter().any(|key| covered_stale(&state, key)))
        {
            let keys = state.taken.remove(&id).unwrap_or_default();
            state.staged = None;
            if state.cleanup_pending == Some(id) {
                state.cleanup_pending = None;
            }
            for key in keys {
                let reason = if covered_stale(&state, &key) {
                    RefusalReason::Revoked
                } else {
                    RefusalReason::NotDispatched
                };
                let _ = state.mailbox.settle(&key, DeliveryReceipt::Refused(reason));
                retired.push(key);
            }
        }
        retired
    }

    /// Decide again, for every peer that has waiting or staged work, whether the grant
    /// it was admitted under still qualifies. Blocking (fresh decisions); call it from a
    /// blocking worker, immediately before an effect that acts on that work. The result
    /// names what was refused and what was found qualified: only the latter may be
    /// activated on this decision's word.
    pub fn fence(&self) -> Fenced {
        let covers: Vec<Cover> = {
            let mut state = self.state.lock();
            let state = &mut *state;
            let mailbox = &state.mailbox;
            state
                .grants
                .retain(|key, _| mailbox.valid_until(key).is_some());
            mailbox
                .principals()
                .into_iter()
                .filter_map(|principal| match principal {
                    PrincipalKey::Peer(peer) => Some(Self::cover_locked(state, &peer)),
                    PrincipalKey::Local(_) => None,
                })
                .collect()
        };
        let mut fenced = Fenced::default();
        for cover in covers {
            let current = self.authority.qualified(&cover.peer);
            let current = current.as_ref().map(|q| &q.grant);
            fenced.retired.extend(self.retire_covered(&cover, current));
            fenced.verified.extend(
                cover
                    .items
                    .iter()
                    .filter(|item| item.qualifies(current))
                    .map(|item| (item.key.clone(), item.serial)),
            );
        }
        fenced
    }

    /// The 26.2 revoke (or replacement) of `peer` was observed: decide afresh which of
    /// its waiting work the pairing in force still covers, and refuse the rest. Retires
    /// only what an earlier grant bound and that existed before the decision read; a
    /// re-paired successor's work survives.
    pub fn revoke_stale(&self, peer: &PeerId) -> Vec<ItemKey> {
        let cover = self.cover(peer);
        let current = self.authority.qualified(peer);
        self.retire_covered(&cover, current.as_ref().map(|q| &q.grant))
    }

    /// The last decision before a taken block is put on a provider request: every item
    /// in take `id` must stand on a *positive* match, its recorded grant equal to the
    /// pairing's current one (absent on both sides is a refusal), and still inside its
    /// signed validity as of the end of the decision. A stale one stops the whole block
    /// (nothing of a revoked peer rides, and nothing else is silently dropped from a
    /// block it shared). Blocking. A block is confirmed only under the incarnation it was
    /// taken for, and once confirmed it is no longer withdrawn by a refusal.
    pub fn confirm_taken(&self, id: u64, incarnation: SessionIncarnation) -> bool {
        let (keys, covers) = {
            let state = self.state.lock();
            if !Self::serves(&state, Some(incarnation)) {
                return false;
            }
            let Some(keys) = state.taken.get(&id).cloned() else {
                // Already settled or never taken: nothing stands behind this block.
                return false;
            };
            let peers: std::collections::BTreeSet<PeerId> = keys
                .iter()
                .filter_map(|key| match &key.principal {
                    PrincipalKey::Peer(peer) => Some(peer.clone()),
                    PrincipalKey::Local(_) => None,
                })
                .collect();
            let covers: Vec<Cover> = peers
                .iter()
                .map(|peer| Self::cover_locked(&state, peer))
                .collect();
            (keys, covers)
        };
        let currents: Vec<(Cover, Option<GrantId>)> = covers
            .into_iter()
            .map(|cover| {
                let current = self.authority.qualified(&cover.peer).map(|q| q.grant);
                (cover, current)
            })
            .collect();
        // The clock is read after the blocking decisions: content that ran out while
        // they were being made is not sent.
        let now = (self.now_ms)();
        let reasons: Vec<(ItemKey, Option<RefusalReason>)> = {
            let mut state = self.state.lock();
            let reasons: Vec<(ItemKey, Option<RefusalReason>)> = keys
                .iter()
                .map(|key| {
                    // A local principal has no pairing to decide, only its validity.
                    let positive = match &key.principal {
                        PrincipalKey::Peer(peer) => {
                            let current = currents
                                .iter()
                                .find(|(cover, _)| &cover.peer == peer)
                                .and_then(|(_, current)| current.as_ref());
                            matches!(
                                (state.grants.get(key), current),
                                (Some(bound), Some(current)) if &bound.grant == current
                            )
                        }
                        PrincipalKey::Local(_) => true,
                    };
                    let live = state
                        .mailbox
                        .valid_until(key)
                        .is_some_and(|until| until > now);
                    let reason = if !positive {
                        Some(RefusalReason::Revoked)
                    } else if !live {
                        Some(RefusalReason::Expired)
                    } else {
                        None
                    };
                    (key.clone(), reason)
                })
                .collect();
            if state.taken.contains_key(&id)
                && Self::serves(&state, Some(incarnation))
                && reasons.iter().all(|(_, reason)| reason.is_none())
            {
                state.confirmed.insert(id);
                return true;
            }
            reasons
        };
        for (cover, current) in &currents {
            self.retire_covered(cover, current.as_ref());
        }
        // Items already `delivering` are not retired by the mailbox: the block is not
        // going out, so each is settled here, as the reason that stopped it for its own
        // item and as never dispatched when it merely shared the block.
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        for key in state.taken.remove(&id).unwrap_or_default() {
            let reason = reasons
                .iter()
                .find(|(held, _)| *held == key)
                .and_then(|(_, reason)| *reason)
                .unwrap_or(RefusalReason::NotDispatched);
            let _ = state.mailbox.settle(&key, DeliveryReceipt::Refused(reason));
        }
        false
    }

    /// One scheduling decision at `boundary` (idle, or the end of a turn). The wake
    /// meters of the peer and of the whole session are reserved, the interrupt gate
    /// re-judged, and — only for an authorized interrupt — `running` is fired against
    /// the step the interrupt was bound to, all under the one lock that also orders
    /// step begin and end. A step that is gone or changed refuses the request and
    /// never touches a successor; a quota that cannot be reserved holds the work
    /// before anything is cancelled or started. At most one wake is staged at a time.
    pub fn schedule(&self, boundary: Boundary, running: Option<&RunningTurn>) -> Scheduled {
        self.schedule_among(boundary, running, None)
    }

    /// [`Self::schedule`] on the word of one [`Self::fence`]: only the items that
    /// decision found qualified are activated (work that arrived, or changed, after it
    /// waits for the next), and an authorized interrupt's cancellation is selected but
    /// *not* fired: [`Self::commit_cancel`] fires it after a fresh decision about the
    /// exact item that was selected.
    pub fn schedule_fenced(
        &self,
        boundary: Boundary,
        running: Option<&RunningTurn>,
        fenced: &Fenced,
    ) -> Scheduled {
        self.schedule_among(boundary, running, Some(fenced))
    }

    fn schedule_among(
        &self,
        boundary: Boundary,
        running: Option<&RunningTurn>,
        fenced: Option<&Fenced>,
    ) -> Scheduled {
        let _wake = Wake(&self.changed, &self.deadlines);
        let now = (self.now_ms)();
        let mut state = self.state.lock();
        if !state.mailbox.is_open() || state.staged.is_some() {
            return Scheduled::default();
        }
        // A turn-end nudge is about the turn that ended. If a turn is running when it is
        // judged, a successor already started: `queue` work and released holds wait for
        // *that* turn's own end, and nothing may ride its tool-result request.
        if boundary == Boundary::TurnEnd && running.is_some() {
            return Scheduled::default();
        }
        let policy = &self.policy;
        let activation = state.mailbox.activate_among(
            boundary,
            now,
            &|peer| policy.can_interrupt(peer),
            &|key, serial| fenced.is_none_or(|fenced| fenced.covers(key, serial)),
        );
        let mut out = Scheduled {
            held: activation.held,
            refused: activation.refused,
            ..Scheduled::default()
        };
        let Some(wake) = activation.wake else {
            return out;
        };
        let mut gated = false;
        let mut binding = match running {
            // A steer rides the turn that was running when it was staged. A turn that
            // already ended (a stale sample) cannot carry it: it starts its own wake.
            Some(turn) if turn.generation > state.finished_generation => {
                WakeBinding::Turn(turn.generation)
            }
            _ => WakeBinding::Wake,
        };
        if let Some(step) = wake.cancel {
            match running {
                // The token and the step are one checked pair: the step must belong to
                // the very turn whose token is fired.
                Some(turn)
                    if state.mailbox.current_step() == Some(step)
                        && state
                            .step_generation
                            .is_none_or(|owner| owner == turn.generation)
                        && turn.token.is_some() =>
                {
                    if let Some(token) = &turn.token {
                        let selected = wake.items.first().map(key_of).and_then(|key| {
                            state.mailbox.serial_of(&key).map(|serial| (key, serial))
                        });
                        match (fenced.is_some(), selected) {
                            // The exact item and step are carried to the commit.
                            (true, Some((key, serial))) => {
                                out.pending_cancel = Some(PendingCancel {
                                    key,
                                    serial,
                                    replacement: 0,
                                    step,
                                    generation: turn.generation,
                                    token: token.clone(),
                                });
                            }
                            // Only an unfenced schedule fires at the selection itself.
                            (false, _) => {
                                token.cancel();
                                out.cancelled = true;
                            }
                            // A fenced schedule fires only through the commit's fresh
                            // decision about a readable item; one that cannot be read is
                            // refused as a stale step, never cancelled without the commit.
                            (true, None) => {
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
                    // The replacement is a wake turn of its own, and it may not start
                    // until the cancelled turn's cleanup is proved.
                    binding = WakeBinding::Wake;
                    gated = true;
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
        let injection = Self::injection_for(&mut state, &wake);
        let owned = wake.group.as_ref().map(|group| StagedOwned {
            group: group.id.clone(),
            lineage_ref: group.lineage_ref.clone(),
            block: injection.block.clone(),
            children: wake
                .items
                .iter()
                .filter_map(|item| match item.origin() {
                    Origin::Local {
                        author: LocalAuthor::OwnedChild(name),
                        ..
                    } => Some(name.clone()),
                    _ => None,
                })
                .collect(),
        });
        if gated {
            // Bound to this exact replacement from the instant the cancel fired (or, for a
            // fenced schedule, was selected).
            state.cleanup_pending = Some(injection.id);
            out.replacement = Some(injection.id);
            if let Some(pending) = out.pending_cancel.as_mut() {
                pending.replacement = injection.id;
            }
        }
        state.staged = Some(Staged {
            injection,
            binding,
            owned,
        });
        out.staged = true;
        out
    }

    /// Fire a selected cancellation, or refuse it, on a fresh decision about exactly the
    /// item that was selected: the pairing must still stand at the grant that item was
    /// admitted under, the item must still be the one being delivered, and its step and
    /// replacement must still be the ones the selection named. A revoke that completed
    /// since the selection leaves the protected step running and refuses the interrupt
    /// and its replacement. Blocking (a fresh authority read); returns whether the token
    /// was fired.
    pub fn commit_cancel(
        &self,
        pending: &PendingCancel,
        cleanup_bound: std::time::Duration,
    ) -> bool {
        let PrincipalKey::Peer(peer) = &pending.key.principal else {
            return self.commit_cancel_with(pending, None, cleanup_bound);
        };
        let current = self.authority.qualified(peer).map(|q| q.grant);
        self.commit_cancel_with(pending, Some(current), cleanup_bound)
    }

    /// `current`: the pairing's grant as just decided (`None` outside a pairing: a local
    /// principal has none to decide).
    fn commit_cancel_with(
        &self,
        pending: &PendingCancel,
        current: Option<Option<GrantId>>,
        cleanup_bound: std::time::Duration,
    ) -> bool {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        // The expiry half of the fresh decision: a wake whose item outlived its signed
        // validity since the selection, or whose validity does not outlast the cleanup the
        // cancellation must wait for, is retired as expired here. Cancelling would stop the
        // step and then lose the message that justified it.
        let margin = u64::try_from(cleanup_bound.as_millis()).unwrap_or(u64::MAX);
        self.drop_stale_staged(&mut state, margin);
        let intact = state
            .staged
            .as_ref()
            .is_some_and(|staged| staged.injection.id == pending.replacement)
            && state.mailbox.current_step() == Some(pending.step)
            && state
                .step_generation
                .is_none_or(|owner| owner == pending.generation)
            && state.mailbox.serial_of(&pending.key) == Some(pending.serial);
        let positive = match current {
            None => true,
            Some(current) => matches!(
                (state.grants.get(&pending.key), current),
                (Some(bound), Some(current))
                    if bound.serial == pending.serial && bound.grant == current
            ),
        };
        if intact && positive {
            pending.token.cancel();
            return true;
        }
        // Nothing was fired: the replacement goes no further.
        if state
            .staged
            .as_ref()
            .is_some_and(|staged| staged.injection.id == pending.replacement)
        {
            state.staged = None;
            if state.cleanup_pending == Some(pending.replacement) {
                state.cleanup_pending = None;
            }
            for key in state.taken.remove(&pending.replacement).unwrap_or_default() {
                let reason = if positive {
                    RefusalReason::StaleStep
                } else {
                    RefusalReason::Revoked
                };
                if !positive {
                    state.grants.remove(&key);
                }
                let _ = state.mailbox.settle(&key, DeliveryReceipt::Refused(reason));
            }
        }
        false
    }

    /// Retire a staged wake whose items have outlived their signed validity: an item
    /// past its horizon is refused as expired, the rest as never dispatched. A wake
    /// is only ever started or carried on authority the sender still signed for.
    fn drop_stale_staged(&self, state: &mut ReceiverState, margin_ms: u64) {
        let now = (self.now_ms)().saturating_add(margin_ms);
        let Some(staged) = state.staged.as_ref() else {
            return;
        };
        let id = staged.injection.id;
        let keys = state.taken.get(&id).cloned().unwrap_or_default();
        let stale = keys.iter().any(|key| {
            state
                .mailbox
                .valid_until(key)
                .is_some_and(|until| until <= now)
        });
        if !stale {
            return;
        }
        state.staged = None;
        state.taken.remove(&id);
        if state.cleanup_pending == Some(id) {
            state.cleanup_pending = None;
        }
        for key in keys {
            let expired = state
                .mailbox
                .valid_until(&key)
                .is_some_and(|until| until <= now);
            let reason = if expired {
                RefusalReason::Expired
            } else {
                RefusalReason::NotDispatched
            };
            let _ = state.mailbox.settle(&key, DeliveryReceipt::Refused(reason));
        }
    }

    /// The staged wake turn, if a wake (not a steer for a running turn) is staged and
    /// free to start: who it is for and its exact injection id.
    #[must_use]
    pub fn staged_wake(&self) -> Option<(PrincipalKey, u64)> {
        self.staged_wake_claim()
            .map(|(principal, id, _)| (principal, id))
    }

    /// [`Self::staged_wake`] with the incarnation it was staged under, read together.
    #[must_use]
    pub fn staged_wake_claim(&self) -> Option<(PrincipalKey, u64, SessionIncarnation)> {
        let mut state = self.state.lock();
        self.drop_stale_staged(&mut state, 0);
        Self::wake_principal(&state).map(|principal| {
            let id = state
                .staged
                .as_ref()
                .map_or(0, |staged| staged.injection.id);
            (principal, id, state.mailbox.incarnation())
        })
    }

    fn wake_principal(state: &ReceiverState) -> Option<PrincipalKey> {
        let staged = state.staged.as_ref()?;
        if staged.binding != WakeBinding::Wake || state.cleanup_pending.is_some() {
            return None;
        }
        state
            .taken
            .get(&staged.injection.id)?
            .first()
            .map(|key| key.principal.clone())
    }

    /// The owned group staged under exactly this claim, read under the same lock as the
    /// claim itself. `None` when the claim is stale (another wake, another incarnation, a
    /// replacement not yet cleaned up) or the wake is not an owned group.
    #[must_use]
    pub fn staged_owned(
        &self,
        principal: &PrincipalKey,
        wake_id: u64,
        incarnation: SessionIncarnation,
    ) -> Option<StagedOwned> {
        let mut state = self.state.lock();
        self.drop_stale_staged(&mut state, 0);
        let staged = state.staged.as_ref()?;
        (staged.injection.id == wake_id
            && state.mailbox.incarnation() == incarnation
            && Self::wake_principal(&state).as_ref() == Some(principal))
        .then(|| staged.owned.clone())
        .flatten()
    }

    /// Withdraw the wake staged under exactly this claim, refusing its items as never
    /// dispatched. A wake staged since (or already taken, or of another incarnation) is
    /// left alone: returns how many items were refused, none for a claim that is gone.
    pub fn unstage_claim(
        &self,
        principal: &PrincipalKey,
        wake_id: u64,
        incarnation: SessionIncarnation,
    ) -> usize {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        let ours = state.staged.as_ref().is_some_and(|staged| {
            staged.injection.id == wake_id
                && state.mailbox.incarnation() == incarnation
                && state
                    .taken
                    .get(&wake_id)
                    .and_then(|keys| keys.first())
                    .is_some_and(|key| key.principal == *principal)
        });
        if ours {
            Self::unstage_locked(&mut state)
        } else {
            0
        }
    }

    /// The turn port could not start the staged wake because another turn won (typed
    /// input, say): take the claim back without losing the work. An owned group goes back
    /// to its place as queued, its wake reservation kept and its horizon still running, and
    /// starts at the next eligible turn. `false`, with nothing changed, for any other wake
    /// (a peer's or a session's, which are unstaged as they always were), a claim that is
    /// gone, or a block already confirmed onto a request.
    pub fn requeue_claim(
        &self,
        principal: &PrincipalKey,
        wake_id: u64,
        incarnation: SessionIncarnation,
    ) -> bool {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        let keys = match state.staged.as_ref() {
            Some(staged)
                if staged.injection.id == wake_id
                    && staged.owned.is_some()
                    && state.mailbox.incarnation() == incarnation
                    && !state.confirmed.contains(&wake_id) =>
            {
                state.taken.get(&wake_id).cloned().unwrap_or_default()
            }
            _ => return false,
        };
        if keys.first().is_none_or(|key| key.principal != *principal)
            || !state.mailbox.requeue_taken(&keys)
        {
            return false;
        }
        state.staged = None;
        state.taken.remove(&wake_id);
        if state.cleanup_pending == Some(wake_id) {
            state.cleanup_pending = None;
        }
        true
    }

    /// Admit one owned group, or refuse all of it (see
    /// [`ConversationMailbox::ingest_group`]). The one door an owned group enters by: the
    /// group must be addressed to exactly the destination `handle` was authorized for and
    /// to this session's own principal, and its principal must be an owned-child one, which
    /// no local-session frame can prove. No policy, consent or pairing is consulted: these
    /// are this session's own children, and the wake meters bound how often they wake it.
    ///
    /// # Errors
    /// [`SubmitError::NotSent`] with `NotAuthorized` when nothing was admitted because the
    /// handle, the destination or the principal does not authorize it.
    pub fn submit_owned(
        &self,
        handle: &SendHandle,
        group: OwnedGroup,
    ) -> Result<crate::domain::models::conversation_delivery::GroupSubmission, SubmitError> {
        let _wake = Wake(&self.changed, &self.deadlines);
        let session = self
            .session
            .get()
            .ok_or(SubmitError::NotSent(NotSentReason::NotAuthorized))?;
        if !handle.authorizes_group(&group)
            || group.destination.principal != Principal::Local(session.clone())
            || !group.principal.is_owned()
            || group.principal.is_session()
        {
            return Err(SubmitError::NotSent(NotSentReason::NotAuthorized));
        }
        let mut state = self.state.lock();
        let now = (self.now_ms)();
        Ok(state.mailbox.ingest_group(group, now))
    }

    /// Whether a wake is staged and free to start a turn of its own.
    #[must_use]
    pub fn wake_staged(&self) -> bool {
        self.staged_wake().is_some()
    }

    /// Whether the wake staged now is exactly `(peer, id)` under `incarnation`, checked by
    /// the turn that would carry it *after* it holds the turn lock. A wake that waited for
    /// the lock while the session was replaced is not this one.
    #[must_use]
    pub fn staged_wake_for(
        &self,
        peer: &PrincipalKey,
        id: u64,
        incarnation: SessionIncarnation,
    ) -> bool {
        self.staged_wake_claim()
            .is_some_and(|(p, staged, bound)| &p == peer && staged == id && bound == incarnation)
    }

    /// Turn generation `generation` ended. A steer staged for it that never rode a
    /// request starts a turn of its own; and no later sample of it can bind new work.
    pub fn turn_finished(&self, generation: u64) {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        state.finished_generation = state.finished_generation.max(generation);
        if let Some(staged) = state.staged.as_mut()
            && let WakeBinding::Turn(bound) = staged.binding
            && bound <= generation
        {
            staged.binding = WakeBinding::Wake;
        }
    }

    /// The cancelled turn's cleanup was judged for exactly the replacement `id`: proved
    /// frees it to start; anything else refuses it as never dispatched. The gate and
    /// the refusal change under one lock, so no nudge can start the replacement in
    /// between, and a different staged wake is never touched.
    pub fn cleanup_settled(&self, id: u64, proved: bool) {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        if state.cleanup_pending == Some(id) {
            state.cleanup_pending = None;
        }
        if !proved && state.staged.as_ref().is_some_and(|s| s.injection.id == id) {
            Self::unstage_locked(&mut state);
        }
    }

    /// A hook for exactly one turn: it can only claim what was staged for that turn.
    #[must_use]
    pub fn scoped(self: &std::sync::Arc<Self>, scope: TurnScope) -> std::sync::Arc<ScopedHook> {
        std::sync::Arc::new(ScopedHook {
            receiver: std::sync::Arc::clone(self),
            incarnation: self.incarnation(),
            scope,
            expects_wake: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// The staged wake never rode a request (the turn could not start or never
    /// reached a request): refuse its items as never dispatched.
    pub fn unstage(&self) -> usize {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        Self::unstage_locked(&mut state)
    }

    fn unstage_locked(state: &mut ReceiverState) -> usize {
        let Some(staged) = state.staged.take() else {
            return 0;
        };
        if state.cleanup_pending == Some(staged.injection.id) {
            state.cleanup_pending = None;
        }
        let keys = state.taken.remove(&staged.injection.id).unwrap_or_default();
        for key in &keys {
            let _ = state
                .mailbox
                .settle(key, DeliveryReceipt::Refused(RefusalReason::NotDispatched));
        }
        keys.len()
    }

    fn injection_for(
        state: &mut ReceiverState,
        wake: &crate::domain::services::conversation_mailbox::Wake,
    ) -> ConversationInjection {
        use crate::domain::services::conversation_mailbox::WakeMember;
        let items = &wake.items;
        use rand_core::{OsRng, RngCore};
        state.next_take += 1;
        let id = state.next_take;
        // The counter is predictable; the nonce is not, so no peer text can name the
        // block that actually rides the request.
        let mut nonce = [0_u8; 8];
        OsRng.fill_bytes(&mut nonce);
        let marker = format!("conv.{id}.{}", hex::encode(nonce));
        let mut block = format!("[conversation delivery {marker}]\n");
        let parts: Vec<String> = match &wake.group {
            // A group reads in declared order: each child's own block, and the host's
            // own lines for what the supervisor decided, outside every child block.
            Some(group) => group
                .layout
                .iter()
                .filter_map(|member| match member {
                    WakeMember::Item(at) => items.get(*at).map(ConversationItem::model_block),
                    WakeMember::Fact(fact) => Some(fact.host_line()),
                })
                .collect(),
            None => items.iter().map(ConversationItem::model_block).collect(),
        };
        block.push_str(&parts.join("\n\n"));
        state.taken.insert(id, items.iter().map(key_of).collect());
        ConversationInjection {
            id,
            block,
            marker,
            own_results: false,
        }
    }

    /// The pairing with `peer` was revoked at `generation`: refuse its pending
    /// work now and everything of that generation or older later.
    pub fn revoke(&self, peer: &PeerId, generation: u64) -> Vec<ItemKey> {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        let entry = state.revoked.entry(peer.clone()).or_insert(generation);
        *entry = (*entry).max(generation);
        let principal = PrincipalKey::Peer(peer.clone());
        let mut retired = state.mailbox.revoke_principal(&principal);
        // A wake already staged for this peer has not reached a request yet: it goes no
        // further, so a revoked peer's text never enters a model.
        let staged_id = state.staged.as_ref().map(|staged| staged.injection.id);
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
    ///
    /// Blocking: before the writer's release counts, the pairing the item was admitted
    /// under is decided again; a grant that no longer qualifies refuses the item as
    /// revoked instead of releasing it. An async caller runs this on a blocking worker.
    pub fn decide_held(
        &self,
        key: &ItemKey,
        expected_generation: u64,
        decision: HeldDecision,
        lease: &WriterLease,
    ) -> Result<DecisionOutcome, DecisionError> {
        self.decide_held_inner(key, expected_generation, decision, lease, None)
    }

    /// [`Self::decide_held`] for the daemon's writer front door: `lease_live` is asked
    /// at the commit itself, under the lock that also commits the decision and after the
    /// blocking pairing decision, whether `lease` is still the writer's *now*. An
    /// evicted or replaced writer's decision that was already past the front door finds
    /// out here, and decides nothing.
    ///
    /// # Errors
    /// [`DecisionError::WriterLeaseStale`] when the lease is no longer the writer's.
    pub fn decide_held_live(
        &self,
        key: &ItemKey,
        expected_generation: u64,
        decision: HeldDecision,
        lease: &WriterLease,
        lease_live: &dyn Fn() -> bool,
    ) -> Result<DecisionOutcome, DecisionError> {
        self.decide_held_inner(key, expected_generation, decision, lease, Some(lease_live))
    }

    fn decide_held_inner(
        &self,
        key: &ItemKey,
        expected_generation: u64,
        decision: HeldDecision,
        lease: &WriterLease,
        lease_live: Option<&dyn Fn() -> bool>,
    ) -> Result<DecisionOutcome, DecisionError> {
        let _wake = Wake(&self.changed, &self.deadlines);
        if decision == HeldDecision::Release
            && let PrincipalKey::Peer(peer) = &key.principal
        {
            let cover = self.cover(peer);
            let current = self.authority.qualified(peer).map(|q| q.grant);
            // An item this mailbox no longer holds is the mailbox's own answer to give.
            let positive = cover
                .items
                .iter()
                .find(|item| item.key == *key)
                .is_none_or(|item| item.qualifies(current.as_ref()));
            if !positive {
                self.retire_covered(&cover, current.as_ref());
                return Ok(DecisionOutcome::RefusedOnRelease(RefusalReason::Revoked));
            }
        }
        let can_interrupt = self.policy.can_interrupt(&key.principal);
        let now = (self.now_ms)();
        let mut state = self.state.lock();
        if let Some(live) = lease_live {
            if !live() {
                return Err(DecisionError::WriterLeaseStale);
            }
            // The epoch the mailbox compares is the live lease's own, installed at the
            // moment it was proved live, never one sampled earlier.
            state.mailbox.set_writer_epoch(Some(lease.epoch()));
        }
        // The release is judged against the time it happens at, not the last arrival's.
        state.mailbox.observe_clock(now);
        state
            .mailbox
            .decide_held(key, expected_generation, decision, lease, can_interrupt)
    }

    /// The hook behind both the unscoped view (`ConversationRequestHook for
    /// ConversationReceiver`, used by direct controls) and a [`ScopedHook`]. A hook of a
    /// replaced session begins nothing.
    fn begin_step(&self, generation: Option<u64>, incarnation: Option<SessionIncarnation>) {
        let mut state = self.state.lock();
        if !Self::serves(&state, incarnation) {
            return;
        }
        let token = state.mailbox.begin_step();
        state.step = Some(token);
        state.step_generation = generation;
    }

    /// End the current step; a hook of a replaced session ends nothing of its successor.
    fn end_step(&self, incarnation: Option<SessionIncarnation>) {
        let mut state = self.state.lock();
        if !Self::serves(&state, incarnation) {
            return;
        }
        if let Some(token) = state.step.take() {
            state.mailbox.end_step(token);
        }
        state.step_generation = None;
    }

    /// `expects_wake`: the caller's own first-request check said a wake staged for its
    /// turn is waiting. If that wake is gone by now (it expired, was refused, was taken
    /// elsewhere) nothing else is served in its place: the first request of a wake turn
    /// never falls through to an unrelated steer.
    fn take_for(
        &self,
        scope: Option<&TurnScope>,
        incarnation: Option<SessionIncarnation>,
        can_prove_acceptance: bool,
        expects_wake: bool,
    ) -> Option<ConversationInjection> {
        let _wake = Wake(&self.changed, &self.deadlines);
        let now = (self.now_ms)();
        let mut state = self.state.lock();
        if !Self::serves(&state, incarnation) {
            return None;
        }
        self.drop_stale_staged(&mut state, 0);
        if expects_wake && state.staged.is_none() {
            return None;
        }
        // Work the scheduler already activated (its meters are spent) goes first, and
        // only to the turn it was bound to; never to a destination that cannot prove
        // acceptance. Another turn leaves it, and everything queued behind it, alone.
        if let Some(staged) = state.staged.as_ref() {
            if let Some(scope) = scope {
                let rides = match staged.binding {
                    WakeBinding::Turn(generation) => scope.generation == generation,
                    WakeBinding::Wake => {
                        state.cleanup_pending.is_none()
                            && scope.wake_id == Some(staged.injection.id)
                            && scope.wake_for.is_some()
                            && scope.wake_for == Self::wake_principal(&state)
                    }
                };
                // A steer bound to a turn is carried at a step result; a wake only on
                // its own turn's requests. Either way the binding is the whole test.
                if !rides {
                    return None;
                }
            }
            let staged = state.staged.take().expect("checked above");
            if can_prove_acceptance {
                return Some(ConversationInjection {
                    own_results: staged.owned.is_some(),
                    ..staged.injection
                });
            }
            for key in state.taken.remove(&staged.injection.id).unwrap_or_default() {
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
        Some(Self::injection_for(&mut state, &wake))
    }
}

/// The request hook of exactly one turn. It reports its steps under that turn's
/// generation and can claim only a wake staged for that turn.
pub struct ScopedHook {
    receiver: std::sync::Arc<ConversationReceiver>,
    /// The incarnation this turn was started under; a replaced session's hook serves
    /// nothing.
    incarnation: SessionIncarnation,
    scope: TurnScope,
    /// The last `staged()` answer was yes: the next `take` is that wake's, or nothing.
    expects_wake: std::sync::atomic::AtomicBool,
}

impl ConversationRequestHook for ScopedHook {
    fn step_began(&self) {
        self.receiver
            .begin_step(Some(self.scope.generation), Some(self.incarnation));
    }

    fn step_ended(&self) {
        self.receiver.end_step(Some(self.incarnation));
    }

    fn take(&self, can_prove_acceptance: bool) -> Option<ConversationInjection> {
        // The first-request check (`staged`) and this take are separate calls: the wake
        // that check saw may be gone by now, and then nothing else may be served.
        let expects_wake = self
            .expects_wake
            .swap(false, std::sync::atomic::Ordering::AcqRel);
        self.receiver.take_for(
            Some(&self.scope),
            Some(self.incarnation),
            can_prove_acceptance,
            expects_wake,
        )
    }

    fn confirm(&self, id: u64) -> bool {
        self.receiver.confirm_taken(id, self.incarnation)
    }

    fn staged(&self) -> bool {
        // Only this turn's own first request may take a wake: a steer bound to a
        // running turn waits for a step result, and another turn's wake is not ours.
        let mut state = self.receiver.state.lock();
        self.receiver.drop_stale_staged(&mut state, 0);
        let staged = ConversationReceiver::serves(&state, Some(self.incarnation))
            && self.scope.wake_for.is_some()
            && self.scope.wake_id == state.staged.as_ref().map(|staged| staged.injection.id)
            && self.scope.wake_for == ConversationReceiver::wake_principal(&state);
        self.expects_wake
            .store(staged, std::sync::atomic::Ordering::Release);
        staged
    }

    fn unsent(&self, id: u64) {
        self.receiver.unsent(id);
    }

    fn witness(&self, id: u64, witness: crate::adapters::provider::request_evidence::Witness) {
        self.receiver.witness(id, witness);
    }

    fn settled(&self, id: u64, witness: crate::adapters::provider::request_evidence::Witness) {
        self.receiver.settled(id, witness);
    }
}

/// The unscoped view of the receiver: it claims whatever is staged. The daemon never
/// scopes a turn with it (each turn gets a [`ScopedHook`]); it is the direct control
/// surface for the receiver's own tests.
impl ConversationRequestHook for ConversationReceiver {
    fn step_began(&self) {
        self.begin_step(None, None);
    }

    fn step_ended(&self) {
        self.end_step(None);
    }

    fn staged(&self) -> bool {
        self.state.lock().staged.is_some()
    }

    fn take(&self, can_prove_acceptance: bool) -> Option<ConversationInjection> {
        self.take_for(None, None, can_prove_acceptance, false)
    }

    fn confirm(&self, id: u64) -> bool {
        self.confirm_taken(id, self.incarnation())
    }

    fn unsent(&self, id: u64) {
        let _wake = Wake(&self.changed, &self.deadlines);
        let mut state = self.state.lock();
        state.confirmed.remove(&id);
        for key in state.taken.remove(&id).unwrap_or_default() {
            let _ = state
                .mailbox
                .settle(&key, DeliveryReceipt::Refused(RefusalReason::NotDispatched));
        }
    }

    fn witness(&self, id: u64, witness: crate::adapters::provider::request_evidence::Witness) {
        let _wake = Wake(&self.changed, &self.deadlines);
        use crate::adapters::provider::request_evidence::Witness;
        let receipt = match witness {
            Witness::Accepted => DeliveryReceipt::Admitted,
            // One physical attempt that never wrote is provisional: the provider call
            // may still retry and be accepted. Only the call's final witness
            // (`settled`) can refuse the item as never delivered.
            Witness::NotWritten | Witness::Written | Witness::Unknown => return,
        };
        let mut state = self.state.lock();
        let keys = state.taken.get(&id).cloned().unwrap_or_default();
        for key in keys {
            let _ = state.mailbox.settle(&key, receipt.clone());
        }
    }

    fn settled(&self, id: u64, witness: crate::adapters::provider::request_evidence::Witness) {
        let _wake = Wake(&self.changed, &self.deadlines);
        use crate::adapters::provider::request_evidence::Witness;
        let receipt = match witness {
            Witness::Accepted => DeliveryReceipt::Admitted,
            Witness::NotWritten => DeliveryReceipt::Refused(RefusalReason::ProviderRefused),
            // Possibly delivered, or nothing proven: never retried, never admitted.
            Witness::Written | Witness::Unknown => DeliveryReceipt::Unknown(LastConfirmed::Queued),
        };
        let mut state = self.state.lock();
        state.confirmed.remove(&id);
        for key in state.taken.remove(&id).unwrap_or_default() {
            // Already settled by an earlier witness: the mailbox refuses a second one.
            let _ = state.mailbox.settle(&key, receipt.clone());
        }
    }
}
