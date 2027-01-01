//! The receiving side of the paired conversation (Story 26.3, ADR-26-3-01).
//!
//! One mailbox per receiving session incarnation. It is a pure, deterministic
//! state machine over an injected monotonic clock (`now_ms`), so every bound is
//! proven with a counter, never a sleep. The caller serializes access (a
//! `Mutex`), which is what makes the dual wake quota and the cap decisions
//! atomic: each is one `&mut self` call.
//!
//! What it decides, in the order the ADR fixes: the envelope's incarnation and
//! validity, duplicates and conflicting reuse, the policy verdict (deny wins
//! even over an expected reply), typed reply correlation (a held reply
//! *reserves* its parent, only an accepted one consumes it), bounded pending
//! storage per peer and per session, step-bound interrupts, and the two rolling
//! wake meters reserved together before anything starts or is cancelled.
//!
//! What it never does: touch the network, a provider, a terminal or a consent
//! prompt. It cannot answer a permission, and text in a body never reaches an
//! authority field: origin comes in with the [`VerifiedItem`].

use std::collections::{HashMap, HashSet, VecDeque};

use crate::domain::models::conversation_delivery::{
    AnswerSettled, AskAddressee, AskHandle, AttemptMilestone, ConversationEvent, ConversationItem,
    Cursor, DecisionError, DecisionOutcome, DeliveryIntent, DeliveryMode, DeliveryReceipt,
    EventKind, GroupId, GroupMember, GroupOutcome, GroupSubmission, HeldDecision, HeldReason,
    ItemKey, MessageId, OwnedGroup, Principal, PrincipalKey, QuotaScope, ReadHandle, ReadScope,
    RefusalReason, SessionIncarnation, Snapshot, SnapshotItem, SupervisorFact, ThreadId,
    VerifiedItem, WatchRefusal, WatchResult, WriterLease,
};

/// ADR §4 defaults.
#[derive(Clone, Debug)]
pub struct MailboxLimits {
    pub peer_pending: usize,
    pub session_pending: usize,
    pub peer_wakes: usize,
    pub session_wakes: usize,
    pub window_ms: u64,
    pub max_batch: usize,
    pub max_tombstones: usize,
    pub max_events: usize,
    pub max_asks: usize,
    pub max_attempts: usize,
    /// How long, on the mailbox clock, an ask addressed to this side stays
    /// answerable (its reply-wanted marker lives this long).
    pub ask_ttl_ms: u64,
}

impl Default for MailboxLimits {
    fn default() -> Self {
        Self {
            peer_pending: 32,
            session_pending: 128,
            peer_wakes: 5,
            session_wakes: 20,
            window_ms: 60_000,
            max_batch: 8,
            // A tombstone lives as long as its item (up to an hour, D-186), so this is
            // 60 times the 4096 that covered a minute: the same sustained arrival rate
            // fills it, and a refused id is never forgotten for space.
            max_tombstones: 4096 * 60,
            max_events: 256,
            max_asks: 256,
            max_attempts: 256,
            ask_ttl_ms: 3_600_000,
        }
    }
}

/// Whether the elapsed-time record proves a genuinely fresh session. A
/// continuation (a restart of a session that was running, or any doubt) blocks
/// automatic activations for one full window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Startup {
    ProvenFresh,
    Continuation,
}

/// The local, operator-owned verdict for one arrival. The mailbox never
/// derives consent from content.
#[derive(Clone, Copy, Debug, Default)]
pub struct IngestPolicy {
    /// A per-peer allow for unsolicited content.
    pub allow_unsolicited: bool,
    /// Explicit deny: wins even over an expected reply.
    pub deny: bool,
    /// The receiver-owned, default-off `CanInterrupt(peer, session)`.
    pub can_interrupt: bool,
    /// Hold an expected reply too, reserving its ask until the writer releases it. Set
    /// only for a local session under hold (ADR-27-1-01 §4); a paired reply is never held
    /// for being expected.
    pub hold_expected: bool,
}

/// Why a closed mailbox could not be opened again.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("the session is already open")]
    AlreadyOpen,
    #[error("that incarnation was this session's before; a replacement needs a fresh one")]
    Reused,
}

/// An entry the mailbox retired when its session was closed, with the receipt it was
/// retired under.
#[derive(Clone, Debug)]
pub struct RetiredEntry {
    pub key: ItemKey,
    /// The serial the entry was admitted with: tells it from a later item of the same key.
    pub serial: u64,
    pub item: ConversationItem,
    pub receipt: DeliveryReceipt,
}

/// Where the scheduler stands when it asks for work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Boundary {
    Idle,
    /// A step's result is in; the next request of this generation is open.
    StepResult,
    /// The whole turn ended.
    TurnEnd,
}

/// The concrete active step observed at receipt; a stale one never matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepToken {
    incarnation: SessionIncarnation,
    seq: u64,
}

impl StepToken {
    /// The session incarnation this step belongs to.
    #[must_use]
    pub fn incarnation(&self) -> SessionIncarnation {
        self.incarnation
    }
}

/// What an arrival saw of the session's steps at the moment it was verified: the step
/// then running and how many steps had ever begun. The count is what separates "idle,
/// then" from "idle again after a whole turn came and went".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StepObservation {
    step: Option<StepToken>,
    epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DroppedItem {
    pub key: ItemKey,
    pub thread: ThreadId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IngestOutcome {
    /// `Queued` or `Held`. `dropped` are the oldest pending items of the same
    /// peer displaced by the cap (each already refused); `answered` is set when
    /// an accepted reply consumed its parent ask.
    Accepted {
        receipt: DeliveryReceipt,
        dropped: Vec<DroppedItem>,
        answered: Option<AnswerSettled>,
    },
    /// The same signed item again: nothing is scheduled, the prior receipt stands.
    Duplicate(DeliveryReceipt),
    Refused(RefusalReason),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wake {
    pub items: Vec<ConversationItem>,
    /// The exact step to cancel and clean up before the replacement request.
    pub cancel: Option<StepToken>,
    /// Set when `items` are exactly one owned group, with the host lines of its facts.
    pub group: Option<GroupWake>,
}

/// One member of a group wake, in declared order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeMember {
    /// The item at this index of [`Wake::items`].
    Item(usize),
    Fact(SupervisorFact),
}

/// The group a wake carries: every item and every supervisor fact, in declared order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupWake {
    pub id: GroupId,
    pub lineage_ref: String,
    pub layout: Vec<WakeMember>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewlyHeld {
    pub key: ItemKey,
    pub reason: HeldReason,
    /// First hold of this episode for this scope: show one warning.
    pub warn: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Activation {
    pub wake: Option<Wake>,
    pub held: Vec<NewlyHeld>,
    pub refused: Vec<(ItemKey, RefusalReason)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EntryState {
    Queued,
    Held(HeldReason),
    Delivering,
}

#[derive(Clone, Debug)]
struct Entry {
    key: ItemKey,
    item: ConversationItem,
    digest: [u8; 32],
    state: EntryState,
    /// Names this entry's current state. Drawn from the mailbox-wide counter, so no value
    /// is ever issued twice: a decision prepared against one state, or against an earlier
    /// item that had this key, can never match a later one.
    generation: u64,
    /// The generation this entry was admitted with. Never reused: tells an item from a
    /// later one that was given the same key after the first expired.
    serial: u64,
    /// The owned group this item belongs to. A group member is held, woken, expired and
    /// retired with the rest of its group.
    group: Option<GroupId>,
    bound_step: Option<StepToken>,
    /// A local writer deliberately released it: a human action, not an
    /// automatic activation (it neither spends nor resets a meter).
    released: bool,
    /// An accepted reply that already consumed its parent is never a drop victim.
    consumed_parent: bool,
    valid_until_ms: u64,
}

/// The least time a content id stays fenced once it is decided, from the decision. An item
/// may be signed to live for less than its frame is valid (`lifetime_ms` below the frame's
/// validity, up to twice 60 s), and a fence that ends with the item would let a copy of that
/// same submission, still within its frame validity, start a second life. Twice the frame
/// validity a receiver accepts.
const MIN_ID_FENCE_MS: u64 = 120_000;

struct Tomb {
    digest: [u8; 32],
    receipt: DeliveryReceipt,
    until_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AskState {
    Open,
    Reserved(ItemKey),
    Consumed(ItemKey),
}

struct OutboundAsk {
    state: AskState,
    until_ms: u64,
}

/// An ask addressed to this side, waiting for our reply until `until_ms`. A local
/// session's ask lasts exactly as long as its item; a paired one has its own window.
struct InboundAsk {
    addressee: AskAddressee,
    until_ms: u64,
}

/// How many local-session principals the mailbox remembers having first seen. A
/// principal dropped for space is a newcomer again, never freer than before.
const MAX_FIRST_SEEN: usize = 1024;

fn is_session(principal: &PrincipalKey) -> bool {
    matches!(principal, PrincipalKey::Local(local) if local.is_session())
}

/// Rolling activation meters: one per peer, one per session, reserved together.
///
/// Every local-session principal first seen within the last window also draws on
/// `newcomers`, one allowance they all share; a principal has only its own meter once a
/// full window has passed since it was first seen.
struct WakeQuota {
    window_ms: u64,
    peer_limit: usize,
    session_limit: usize,
    session: VecDeque<u64>,
    peers: HashMap<PrincipalKey, VecDeque<u64>>,
    newcomers: VecDeque<u64>,
    first_seen: HashMap<PrincipalKey, u64>,
    first_seen_order: VecDeque<PrincipalKey>,
    blocked_until_ms: u64,
    last_now_ms: u64,
    episodes: HashSet<Option<PrincipalKey>>,
    /// The shared newcomer meter has limited since it last let a wake through, and said
    /// so once. One flag for every newcomer: it never grows with the sessions refused.
    newcomer_warned: bool,
}

impl WakeQuota {
    fn new(limits: &MailboxLimits, startup: Startup, now_ms: u64) -> Self {
        Self {
            window_ms: limits.window_ms,
            peer_limit: limits.peer_wakes,
            session_limit: limits.session_wakes,
            session: VecDeque::new(),
            peers: HashMap::new(),
            newcomers: VecDeque::new(),
            first_seen: HashMap::new(),
            first_seen_order: VecDeque::new(),
            blocked_until_ms: match startup {
                Startup::ProvenFresh => 0,
                Startup::Continuation => now_ms.saturating_add(limits.window_ms),
            },
            last_now_ms: now_ms,
            episodes: HashSet::new(),
            newcomer_warned: false,
        }
    }

    fn observe(&mut self, now_ms: u64) {
        if now_ms < self.last_now_ms {
            // Elapsed-time continuity is lost: spend is unknowable, so block a
            // full window rather than replenish.
            self.blocked_until_ms = now_ms.saturating_add(self.window_ms);
        }
        self.last_now_ms = now_ms;
        let window = self.window_ms;
        let live = |t: &u64| now_ms.saturating_sub(*t) < window;
        self.session.retain(live);
        self.newcomers.retain(live);
        self.peers.retain(|_, stamps| {
            stamps.retain(live);
            !stamps.is_empty()
        });
    }

    /// Record the first time a local-session principal is seen. A later sighting never
    /// moves it.
    fn note_seen(&mut self, principal: &PrincipalKey, now_ms: u64) {
        if !is_session(principal) || self.first_seen.contains_key(principal) {
            return;
        }
        if self.first_seen.len() >= MAX_FIRST_SEEN
            && let Some(oldest) = self.first_seen_order.pop_front()
        {
            self.first_seen.remove(&oldest);
        }
        self.first_seen.insert(principal.clone(), now_ms);
        self.first_seen_order.push_back(principal.clone());
    }

    /// A local-session principal with no first-seen record, or first seen less than a
    /// full window ago, shares the newcomers' one allowance.
    fn is_newcomer(&self, principal: &PrincipalKey, now_ms: u64) -> bool {
        is_session(principal)
            && self
                .first_seen
                .get(principal)
                .is_none_or(|seen| now_ms.saturating_sub(*seen) < self.window_ms)
    }

    /// Reserve one activation against every meter that applies, or none.
    fn reserve(&mut self, peer: &PrincipalKey, now_ms: u64) -> Result<(), HeldReason> {
        self.observe(now_ms);
        if now_ms < self.blocked_until_ms {
            return Err(HeldReason::ColdStart);
        }
        let window_secs = self.window_ms / 1000;
        let newcomer = self.is_newcomer(peer, now_ms);
        if self
            .peers
            .get(peer)
            .is_some_and(|s| s.len() >= self.peer_limit)
            || (newcomer && self.newcomers.len() >= self.peer_limit)
        {
            return Err(HeldReason::WakeLimit {
                scope: QuotaScope::Peer,
                limit: u32::try_from(self.peer_limit).unwrap_or(u32::MAX),
                window_secs,
            });
        }
        if self.session.len() >= self.session_limit {
            return Err(HeldReason::WakeLimit {
                scope: QuotaScope::Session,
                limit: u32::try_from(self.session_limit).unwrap_or(u32::MAX),
                window_secs,
            });
        }
        self.session.push_back(now_ms);
        if newcomer {
            self.newcomers.push_back(now_ms);
            self.newcomer_warned = false;
        }
        self.peers
            .entry(peer.clone())
            .or_default()
            .push_back(now_ms);
        self.episodes.remove(&Some(peer.clone()));
        self.episodes.remove(&None);
        Ok(())
    }

    /// True the first time this scope limits in the current episode. The shared newcomer
    /// meter is one scope with one episode, whichever newcomer it refuses, until it lets
    /// a wake through again.
    fn warn_once(&mut self, reason: &HeldReason, peer: &PrincipalKey) -> bool {
        match reason {
            HeldReason::WakeLimit {
                scope: QuotaScope::Peer,
                ..
            } => {
                if self
                    .peers
                    .get(peer)
                    .is_some_and(|stamps| stamps.len() >= self.peer_limit)
                {
                    self.episodes.insert(Some(peer.clone()))
                } else {
                    !std::mem::replace(&mut self.newcomer_warned, true)
                }
            }
            HeldReason::WakeLimit {
                scope: QuotaScope::Session,
                ..
            } => self.episodes.insert(None),
            _ => false,
        }
    }
}

/// One slot of a group, in declared order.
#[derive(Clone, Debug)]
enum Slot {
    Item(ItemKey),
    Fact(SupervisorFact),
}

/// What the mailbox keeps of a live owned group.
struct GroupRec {
    lineage_ref: String,
    digest: [u8; 32],
    layout: Vec<Slot>,
    /// The items the writer released. A held group starts only when every item is.
    released: HashSet<ItemKey>,
    /// Both wake meters were reserved for this group's one wake. A wake that was withdrawn
    /// before it reached a request keeps that reservation: starting it later charges
    /// nothing again.
    charged: bool,
}

impl GroupRec {
    fn items(&self) -> Vec<ItemKey> {
        self.layout
            .iter()
            .filter_map(|slot| match slot {
                Slot::Item(key) => Some(key.clone()),
                Slot::Fact(_) => None,
            })
            .collect()
    }
}

fn group_outcome(receipt: Option<&DeliveryReceipt>) -> GroupOutcome {
    match receipt {
        Some(DeliveryReceipt::Held(reason)) => GroupOutcome::Held(reason.clone()),
        Some(DeliveryReceipt::Refused(reason)) => GroupOutcome::Refused(*reason),
        _ => GroupOutcome::Queued,
    }
}

fn refused_group(id: GroupId, messages: Vec<MessageId>, reason: RefusalReason) -> GroupSubmission {
    GroupSubmission {
        group: id,
        outcome: GroupOutcome::Refused(reason),
        items: messages
            .into_iter()
            .map(|message| (message, DeliveryReceipt::Refused(reason)))
            .collect(),
    }
}

pub struct ConversationMailbox {
    incarnation: SessionIncarnation,
    /// Closed between a session's replacement and its successor: nothing is admitted, and
    /// `incarnation` is the dead one.
    open: bool,
    limits: MailboxLimits,
    entries: Vec<Entry>,
    groups: HashMap<GroupId, GroupRec>,
    tombs: HashMap<ItemKey, Tomb>,
    out_asks: HashMap<AskHandle, OutboundAsk>,
    in_asks: HashMap<AskHandle, InboundAsk>,
    /// The latest time any timed call observed; release decisions judge validity
    /// against it (the caller reports the clock with [`Self::observe_clock`]).
    clock_ms: u64,
    quota: WakeQuota,
    step: Option<StepToken>,
    step_seq: u64,
    writer_epoch: Option<u64>,
    /// The last version issued (see [`Entry::generation`]).
    versions: u64,
    events: VecDeque<ConversationEvent>,
    next_seq: u64,
    evicted: u64,
    attempts: VecDeque<AttemptMilestone>,
}

/// The key of an ask this side sent: its own principal and message.
fn ask_key(ask: &AskHandle) -> ItemKey {
    ItemKey {
        principal: ask.asker.key(),
        message: ask.message.clone(),
    }
}

fn key_of(item: &ConversationItem) -> ItemKey {
    ItemKey {
        principal: item.origin().principal().key(),
        message: item.message().clone(),
    }
}

impl ConversationMailbox {
    /// A new receiving session. The incarnation is fresh and never restored; a
    /// restart is a new mailbox, so nothing from an earlier one can run.
    #[must_use]
    pub fn new(
        incarnation: SessionIncarnation,
        limits: MailboxLimits,
        startup: Startup,
        now_ms: u64,
    ) -> Self {
        let quota = WakeQuota::new(&limits, startup, now_ms);
        Self {
            incarnation,
            open: true,
            limits,
            entries: Vec::new(),
            groups: HashMap::new(),
            tombs: HashMap::new(),
            out_asks: HashMap::new(),
            in_asks: HashMap::new(),
            clock_ms: now_ms,
            quota,
            step: None,
            step_seq: 0,
            writer_epoch: None,
            versions: 0,
            events: VecDeque::new(),
            next_seq: 1,
            evicted: 0,
            attempts: VecDeque::new(),
        }
    }

    /// The current incarnation; while closed, the one that ended.
    #[must_use]
    pub fn incarnation(&self) -> SessionIncarnation {
        self.incarnation
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// End this session: stop ingress and retire every entry, each under the receipt
    /// `receipt_for` names. Asks in both directions, tombstones, the read stream, the
    /// step and the writer epoch are forgotten. The wake meters, their stamps, the
    /// newcomer table, the clock and the version counter are kept: replacing a session
    /// never buys new wakes, and a version is never issued twice.
    pub fn close(
        &mut self,
        receipt_for: &dyn Fn(&ItemKey) -> DeliveryReceipt,
    ) -> Vec<RetiredEntry> {
        self.open = false;
        let retired = std::mem::take(&mut self.entries)
            .into_iter()
            .map(|entry| RetiredEntry {
                receipt: receipt_for(&entry.key),
                key: entry.key,
                serial: entry.serial,
                item: entry.item,
            })
            .collect();
        self.forget_session_state();
        retired
    }

    /// Open ingress again under a fresh incarnation.
    ///
    /// # Errors
    /// [`SessionError::AlreadyOpen`] when the session is open;
    /// [`SessionError::Reused`] when `incarnation` is the one that ended.
    pub fn open(&mut self, incarnation: SessionIncarnation) -> Result<(), SessionError> {
        if self.open {
            return Err(SessionError::AlreadyOpen);
        }
        if incarnation == self.incarnation {
            return Err(SessionError::Reused);
        }
        self.forget_session_state();
        self.incarnation = incarnation;
        self.open = true;
        Ok(())
    }

    fn forget_session_state(&mut self) {
        self.groups.clear();
        self.tombs.clear();
        self.out_asks.clear();
        self.in_asks.clear();
        self.step = None;
        self.writer_epoch = None;
        self.events.clear();
        self.evicted = 0;
        self.attempts.clear();
    }

    /// The next version: unique within this mailbox, never reused.
    fn next_version(&mut self) -> u64 {
        self.versions += 1;
        self.versions
    }

    // ---- steps and writer lease --------------------------------------------------

    pub fn begin_step(&mut self) -> StepToken {
        self.step_seq += 1;
        let token = StepToken {
            incarnation: self.incarnation,
            seq: self.step_seq,
        };
        self.step = Some(token);
        token
    }

    /// Clears the step only if `token` is still the current one.
    pub fn end_step(&mut self, token: StepToken) -> bool {
        let current = self.step == Some(token);
        if current {
            self.step = None;
        }
        current
    }

    #[must_use]
    pub fn current_step(&self) -> Option<StepToken> {
        self.step
    }

    /// Observe the steps now, for [`Self::ingest_at_step`].
    #[must_use]
    pub fn observe_step(&self) -> StepObservation {
        StepObservation {
            step: self.step,
            epoch: self.step_seq,
        }
    }

    /// The signed validity horizon of an item still held by the mailbox.
    #[must_use]
    pub fn valid_until(&self, key: &ItemKey) -> Option<u64> {
        self.position(key).map(|at| self.entries[at].valid_until_ms)
    }

    /// Retire, as expired, the waiting items whose validity has run out at `now_ms`, and
    /// nothing else: no activation, no wake, no release. Returns them.
    pub fn expire(&mut self, now_ms: u64) -> Vec<ItemKey> {
        self.observe_clock(now_ms);
        self.expire_stale(now_ms)
    }

    /// When the first item that waits (held or queued, not one already handed to a
    /// request) runs out of validity. `None` when nothing waits.
    #[must_use]
    pub fn next_expiry(&self) -> Option<u64> {
        self.entries
            .iter()
            .filter(|e| e.state != EntryState::Delivering)
            .map(|e| e.valid_until_ms)
            .min()
    }

    /// The writer front door installs the authenticated lease epoch; `None`
    /// withdraws it. Decisions recheck it themselves.
    pub fn set_writer_epoch(&mut self, epoch: Option<u64>) {
        self.writer_epoch = epoch;
    }

    // ---- asks --------------------------------------------------------------------

    /// Register an ask this side sent so its typed reply can be matched.
    pub fn register_outbound_ask(
        &mut self,
        handle: AskHandle,
        until_ms: u64,
        now_ms: u64,
    ) -> Result<(), RefusalReason> {
        self.observe_clock(now_ms);
        self.purge(now_ms);
        if !self.open || handle.asker_incarnation != self.incarnation {
            return Err(RefusalReason::StaleIncarnation);
        }
        if self.out_asks.len() >= self.limits.max_asks {
            return Err(RefusalReason::MailboxFull);
        }
        self.out_asks.insert(
            handle,
            OutboundAsk {
                state: AskState::Open,
                until_ms,
            },
        );
        Ok(())
    }

    #[must_use]
    pub fn outbound_ask_state(&self, handle: &AskHandle) -> Option<AskState> {
        self.out_asks.get(handle).map(|a| a.state.clone())
    }

    /// Asks addressed to this side still waiting for our reply, each typed and
    /// independent. An intervening steer or another ask's reply clears none. An ask past
    /// its horizon at `now_ms` is not wanted, whether or not anything has since swept it
    /// out: an idle mailbox must not offer a reply the asking side will refuse.
    #[must_use]
    pub fn reply_wanted(&self, now_ms: u64) -> Vec<(AskHandle, AskAddressee)> {
        let mut wanted: Vec<_> = self
            .in_asks
            .iter()
            .filter(|(_, a)| a.until_ms > now_ms)
            .map(|(h, a)| (h.clone(), a.addressee))
            .collect();
        wanted.sort_by(|a, b| a.0.message.cmp(&b.0.message));
        wanted
    }

    /// Call when our reply to `ask` is accepted by the asker: clears exactly that
    /// ask's marker and no other.
    pub fn clear_reply_wanted(&mut self, ask: &AskHandle) -> bool {
        self.in_asks.remove(ask).is_some()
    }

    /// Report the caller's monotonic clock. Time never runs backwards here: a
    /// release decision is judged against the latest time any call has seen.
    pub fn observe_clock(&mut self, now_ms: u64) {
        self.clock_ms = self.clock_ms.max(now_ms);
    }

    // ---- ingest ------------------------------------------------------------------

    fn purge(&mut self, now_ms: u64) {
        self.tombs.retain(|_, t| t.until_ms > now_ms);
        self.out_asks.retain(|_, a| a.until_ms > now_ms);
        self.in_asks.retain(|_, a| a.until_ms > now_ms);
    }

    /// Retire, as expired, every pending item whose signed validity has run out.
    /// Nothing wakes, releases or answers on an authority the sender no longer
    /// signed for. An item already handed to a request is beyond this.
    fn expire_stale(&mut self, now_ms: u64) -> Vec<ItemKey> {
        let stale: Vec<ItemKey> = self
            .entries
            .iter()
            .filter(|e| e.state != EntryState::Delivering && e.valid_until_ms <= now_ms)
            .map(|e| e.key.clone())
            .collect();
        for key in &stale {
            self.retire_group(key, DeliveryReceipt::Refused(RefusalReason::Expired));
        }
        stale
    }

    /// Retire `key`; a member of a group that is not yet handed to a request takes every
    /// other waiting member with it, each as expired if its own horizon has passed and
    /// otherwise as retired with its group. A group is never kept in part.
    fn retire_group(&mut self, key: &ItemKey, receipt: DeliveryReceipt) {
        let siblings: Vec<ItemKey> = match self.position(key).map(|at| &self.entries[at]) {
            Some(entry)
                if entry.state != EntryState::Delivering
                    && matches!(receipt, DeliveryReceipt::Refused(_)) =>
            {
                entry
                    .group
                    .as_ref()
                    .map(|group| {
                        self.entries
                            .iter()
                            .filter(|e| {
                                e.group.as_ref() == Some(group)
                                    && e.state != EntryState::Delivering
                                    && e.key != *key
                            })
                            .map(|e| e.key.clone())
                            .collect()
                    })
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        self.retire(key, receipt);
        for sibling in siblings {
            let reason = match self.valid_until(&sibling) {
                Some(until) if until <= self.clock_ms => RefusalReason::Expired,
                _ => RefusalReason::GroupRetired,
            };
            self.retire(&sibling, DeliveryReceipt::Refused(reason));
        }
    }

    fn position(&self, key: &ItemKey) -> Option<usize> {
        self.entries.iter().position(|e| &e.key == key)
    }

    fn emit(&mut self, thread: ThreadId, kind: EventKind) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.events
            .push_back(ConversationEvent { seq, thread, kind });
        while self.events.len() > self.limits.max_events {
            self.events.pop_front();
            self.evicted += 1;
        }
    }

    fn receipt_of_entry(entry: &Entry) -> DeliveryReceipt {
        match &entry.state {
            EntryState::Held(reason) => DeliveryReceipt::Held(reason.clone()),
            EntryState::Queued | EntryState::Delivering => DeliveryReceipt::Queued,
        }
    }

    /// The current receipt this mailbox holds for an item.
    #[must_use]
    pub fn receipt_of(&self, key: &ItemKey) -> Option<DeliveryReceipt> {
        self.position(key)
            .map(|i| Self::receipt_of_entry(&self.entries[i]))
            .or_else(|| self.tombs.get(key).map(|t| t.receipt.clone()))
    }

    fn refuse_new(
        &mut self,
        item: &ConversationItem,
        digest: [u8; 32],
        reason: RefusalReason,
        until_ms: u64,
    ) -> IngestOutcome {
        let receipt = DeliveryReceipt::Refused(reason);
        if self.tombs.len() < self.limits.max_tombstones {
            self.tombs.insert(
                key_of(item),
                Tomb {
                    digest,
                    receipt: receipt.clone(),
                    until_ms: until_ms.max(self.clock_ms.saturating_add(MIN_ID_FENCE_MS)),
                },
            );
        }
        self.emit(
            item.thread().clone(),
            EventKind::Item {
                key: key_of(item),
                receipt,
            },
        );
        IngestOutcome::Refused(reason)
    }

    /// Remove `key` from the pending set with a final receipt, releasing a
    /// reply's reservation and a refused ask's marker.
    fn retire(&mut self, key: &ItemKey, receipt: DeliveryReceipt) {
        let Some(at) = self.position(key) else { return };
        let entry = self.entries.remove(at);
        if let Some(group) = &entry.group
            && !self.entries.iter().any(|e| e.group.as_ref() == Some(group))
        {
            self.groups.remove(group);
        }
        let refused = matches!(receipt, DeliveryReceipt::Refused(_));
        if refused {
            if let Some(ask) = entry.item.ask_handle() {
                self.in_asks.remove(&ask);
            }
            if let DeliveryIntent::Reply(parent) = entry.item.intent() {
                if let Some(ask) = self.out_asks.get_mut(parent) {
                    if ask.state == AskState::Reserved(key.clone()) {
                        ask.state = AskState::Open;
                    }
                }
            }
        }
        self.tombs.insert(
            key.clone(),
            Tomb {
                digest: entry.digest,
                receipt: receipt.clone(),
                until_ms: entry
                    .valid_until_ms
                    .max(self.clock_ms.saturating_add(MIN_ID_FENCE_MS)),
            },
        );
        self.emit(
            entry.item.thread().clone(),
            EventKind::Item {
                key: key.clone(),
                receipt,
            },
        );
    }

    /// Accept or refuse one verified arrival. Nothing schedules, cancels or
    /// reaches a model here: it only decides queued, held or refused.
    pub fn ingest(
        &mut self,
        verified: VerifiedItem,
        policy: &IngestPolicy,
        now_ms: u64,
    ) -> IngestOutcome {
        let seen = self.observe_step();
        self.ingest_at_step(verified, policy, now_ms, seen)
    }

    /// [`Self::ingest`] for an arrival whose step was observed when it was
    /// *verified*, before any await (a consent card). An interrupt binds to that
    /// observed step, never to whatever step runs when the decision finally lands,
    /// and is refused as stale if the step moved in between.
    pub fn ingest_at_step(
        &mut self,
        verified: VerifiedItem,
        policy: &IngestPolicy,
        now_ms: u64,
        seen: StepObservation,
    ) -> IngestOutcome {
        self.observe_clock(now_ms);
        self.purge(now_ms);
        let VerifiedItem {
            item,
            valid_until_ms,
        } = verified;
        if !self.open || item.destination().incarnation != self.incarnation {
            return IngestOutcome::Refused(RefusalReason::StaleIncarnation);
        }
        let key = key_of(&item);
        self.quota.note_seen(&key.principal, now_ms);
        let digest = item.digest();
        let prior = self
            .position(&key)
            .map(|i| {
                (
                    self.entries[i].digest,
                    Self::receipt_of_entry(&self.entries[i]),
                )
            })
            .or_else(|| self.tombs.get(&key).map(|t| (t.digest, t.receipt.clone())));
        if let Some((seen, receipt)) = prior {
            return if seen == digest {
                IngestOutcome::Duplicate(receipt)
            } else {
                IngestOutcome::Refused(RefusalReason::ConflictingReuse)
            };
        }
        // Already past its horizon on arrival: refused, and the id is fenced like any other
        // decided one. Asked after the prior lookup, so a repeat still gets its own answer.
        if now_ms >= valid_until_ms {
            return self.refuse_new(&item, digest, RefusalReason::Expired, valid_until_ms);
        }
        if self.tombs.len() >= self.limits.max_tombstones {
            // Safe expiry is uncertain: reject new work rather than forget an id.
            return IngestOutcome::Refused(RefusalReason::MailboxFull);
        }
        if policy.deny {
            return self.refuse_new(
                &item,
                digest,
                RefusalReason::ConsentDeclined,
                valid_until_ms,
            );
        }
        if item.mode() == DeliveryMode::Interrupt && !policy.can_interrupt {
            return self.refuse_new(
                &item,
                digest,
                RefusalReason::InterruptNotPermitted,
                valid_until_ms,
            );
        }
        if item.mode() == DeliveryMode::Interrupt && seen != self.observe_step() {
            return self.refuse_new(&item, digest, RefusalReason::StaleStep, valid_until_ms);
        }
        let expected = match self.match_reply(&item) {
            Ok(parent) => parent,
            Err(reason) => return self.refuse_new(&item, digest, reason, valid_until_ms),
        };
        let hold = if item.mode() == DeliveryMode::Hold {
            Some(HeldReason::ExplicitHold)
        } else if (expected.is_none() && !policy.allow_unsolicited)
            || (expected.is_some() && policy.hold_expected)
        {
            Some(HeldReason::UnsolicitedDefault)
        } else {
            None
        };

        let ask_full = matches!(item.intent(), DeliveryIntent::Ask(_))
            && self.in_asks.len() >= self.limits.max_asks;
        let victims = match self.make_room(&key.principal, ask_full) {
            Ok(victims) => victims,
            Err(reason) => return self.refuse_new(&item, digest, reason, valid_until_ms),
        };
        let mut dropped = Vec::with_capacity(victims.len());
        for victim in victims {
            if let Some(i) = self.position(&victim) {
                let thread = self.entries[i].item.thread().clone();
                self.retire(&victim, DeliveryReceipt::Refused(RefusalReason::Dropped));
                dropped.push(DroppedItem {
                    key: victim,
                    thread,
                });
            }
        }

        let state = hold.map_or(EntryState::Queued, EntryState::Held);
        let receipt = match &state {
            EntryState::Held(reason) => DeliveryReceipt::Held(reason.clone()),
            _ => DeliveryReceipt::Queued,
        };
        let held = matches!(state, EntryState::Held(_));
        let mut answered = None;
        if let Some(parent) = &expected {
            let ask = self.out_asks.get_mut(parent).expect("matched above");
            if held {
                ask.state = AskState::Reserved(key.clone());
            } else {
                ask.state = AskState::Consumed(key.clone());
                answered = Some(AnswerSettled {
                    ask: parent.clone(),
                    reply: key.message.clone(),
                });
            }
        }
        let ask_until_ms = now_ms.saturating_add(self.limits.ask_ttl_ms);
        if let Some(ask) = item.ask_handle() {
            if let DeliveryIntent::Ask(addressee) = item.intent() {
                self.in_asks.insert(
                    ask,
                    InboundAsk {
                        addressee: *addressee,
                        until_ms: if is_session(&key.principal) {
                            valid_until_ms
                        } else {
                            ask_until_ms
                        },
                    },
                );
            }
        }
        let version = self.next_version();
        self.entries.push(Entry {
            key: key.clone(),
            item: item.clone(),
            digest,
            state,
            generation: version,
            serial: version,
            group: None,
            bound_step: (item.mode() == DeliveryMode::Interrupt)
                .then_some(seen.step)
                .flatten(),
            released: false,
            consumed_parent: answered.is_some(),
            valid_until_ms,
        });
        let thread = item.thread().clone();
        self.emit(thread.clone(), EventKind::Arrived(Box::new(item)));
        self.emit(
            thread.clone(),
            EventKind::Item {
                key,
                receipt: receipt.clone(),
            },
        );
        if let Some(settled) = &answered {
            // The ask is this side's own item (it asked), not the peer's.
            self.emit(
                settled.ask.thread.clone(),
                EventKind::Item {
                    key: ask_key(&settled.ask),
                    receipt: DeliveryReceipt::Answered(settled.reply.clone()),
                },
            );
        }
        IngestOutcome::Accepted {
            receipt,
            dropped,
            answered,
        }
    }

    /// The open ask a reply targets, or why it is rejected (never rerouted as
    /// unsolicited). Non-replies match nothing.
    fn match_reply(&self, item: &ConversationItem) -> Result<Option<AskHandle>, RefusalReason> {
        let DeliveryIntent::Reply(parent) = item.intent() else {
            return Ok(None);
        };
        let from_addressee = parent.asker_incarnation == self.incarnation
            && parent.addressee == item.origin().principal()
            && parent.addressee_incarnation == item.source_incarnation();
        if !from_addressee {
            return Err(RefusalReason::ForeignParent);
        }
        match self.out_asks.get(parent).map(|a| &a.state) {
            None => Err(RefusalReason::UnknownParent),
            Some(AskState::Reserved(_)) => Err(RefusalReason::ParentReserved),
            Some(AskState::Consumed(_)) => Err(RefusalReason::ParentConsumed),
            Some(AskState::Open) => Ok(Some(parent.clone())),
        }
    }

    /// Choose the pending items to drop so one more fits. Over the peer cap the
    /// peer's own oldest pending go; at the session cap another peer's work is
    /// never evicted. Nothing changes if the arrival must be refused.
    fn make_room(
        &self,
        peer: &PrincipalKey,
        ask_full: bool,
    ) -> Result<Vec<ItemKey>, RefusalReason> {
        let pending = |e: &&Entry| !matches!(e.state, EntryState::Delivering);
        let mut peer_n = self
            .entries
            .iter()
            .filter(pending)
            .filter(|e| &e.key.principal == peer)
            .count();
        let mut total = self.entries.iter().filter(pending).count();
        let mut own = self
            .entries
            .iter()
            .filter(pending)
            .filter(|e| &e.key.principal == peer && !e.consumed_parent && e.group.is_none())
            .map(|e| e.key.clone());
        let mut victims = Vec::new();
        while peer_n >= self.limits.peer_pending || total >= self.limits.session_pending {
            let victim = own.next().ok_or(RefusalReason::MailboxFull)?;
            victims.push(victim);
            peer_n -= 1;
            total -= 1;
        }
        if ask_full {
            return Err(RefusalReason::MailboxFull);
        }
        Ok(victims)
    }

    // ---- owned groups ------------------------------------------------------------

    /// Admit one owned group, or refuse all of it. Under the caller's one lock: the
    /// incarnation, the shape (owned principal, owned-child items, no duplicate member),
    /// every item's horizon, a repeat of the same group, and room for *every* item
    /// within the batch, per-principal and session pending limits. Nothing is evicted to
    /// make room and nothing is admitted in part: the group is queued whole, or every
    /// item is refused for one reason. A group is never merged into another group or
    /// into a single item.
    pub fn ingest_group(&mut self, group: OwnedGroup, now_ms: u64) -> GroupSubmission {
        self.observe_clock(now_ms);
        self.purge(now_ms);
        let id = group.id.clone();
        let messages: Vec<MessageId> = group
            .items()
            .map(|verified| verified.item.message().clone())
            .collect();
        if !self.open || group.destination.incarnation != self.incarnation {
            return refused_group(id, messages, RefusalReason::StaleIncarnation);
        }
        if group.check().is_err() {
            return refused_group(id, messages, RefusalReason::NotAdmitted);
        }
        if group
            .items()
            .any(|verified| now_ms >= verified.valid_until_ms)
        {
            return refused_group(id, messages, RefusalReason::Expired);
        }
        let digest = group.digest();
        let principal = PrincipalKey::Local(group.principal.clone());
        let keys: Vec<ItemKey> = messages
            .iter()
            .map(|message| ItemKey {
                principal: principal.clone(),
                message: message.clone(),
            })
            .collect();
        let again = |this: &Self| GroupSubmission {
            group: id.clone(),
            outcome: group_outcome(keys.first().and_then(|key| this.receipt_of(key)).as_ref()),
            items: messages
                .iter()
                .zip(&keys)
                .map(|(message, key)| {
                    (
                        message.clone(),
                        this.receipt_of(key).unwrap_or(DeliveryReceipt::Queued),
                    )
                })
                .collect(),
        };
        if let Some(live) = self.groups.get(&id) {
            return if live.digest == digest {
                again(self)
            } else {
                refused_group(
                    id.clone(),
                    messages.clone(),
                    RefusalReason::ConflictingReuse,
                )
            };
        }
        let prior = |this: &Self, key: &ItemKey| {
            this.position(key)
                .map(|at| this.entries[at].digest)
                .or_else(|| this.tombs.get(key).map(|tomb| tomb.digest))
        };
        let known = keys.iter().filter(|key| prior(self, key).is_some()).count();
        if known > 0 {
            let same = group
                .items()
                .zip(&keys)
                .all(|(verified, key)| prior(self, key) == Some(verified.item.digest()));
            return if same && known == keys.len() {
                again(self)
            } else {
                refused_group(
                    id.clone(),
                    messages.clone(),
                    RefusalReason::ConflictingReuse,
                )
            };
        }
        let count = keys.len();
        let pending = |e: &&Entry| !matches!(e.state, EntryState::Delivering);
        let peer_pending = self
            .entries
            .iter()
            .filter(pending)
            .filter(|e| e.key.principal == principal)
            .count();
        let total_pending = self.entries.iter().filter(pending).count();
        if count > self.limits.max_batch
            || self.tombs.len().saturating_add(count) > self.limits.max_tombstones
            || peer_pending.saturating_add(count) > self.limits.peer_pending
            || total_pending.saturating_add(count) > self.limits.session_pending
        {
            return refused_group(id, messages, RefusalReason::MailboxFull);
        }

        let mut layout = Vec::with_capacity(group.members.len());
        for member in group.members {
            match member {
                GroupMember::Fact(fact) => layout.push(Slot::Fact(fact)),
                GroupMember::Item(VerifiedItem {
                    item,
                    valid_until_ms,
                }) => {
                    let key = key_of(&item);
                    let version = self.next_version();
                    self.entries.push(Entry {
                        key: key.clone(),
                        item: item.clone(),
                        digest: item.digest(),
                        state: EntryState::Queued,
                        generation: version,
                        serial: version,
                        group: Some(id.clone()),
                        bound_step: None,
                        released: false,
                        consumed_parent: false,
                        valid_until_ms,
                    });
                    let thread = item.thread().clone();
                    self.emit(thread.clone(), EventKind::Arrived(Box::new(item)));
                    self.emit(
                        thread,
                        EventKind::Item {
                            key: key.clone(),
                            receipt: DeliveryReceipt::Queued,
                        },
                    );
                    layout.push(Slot::Item(key));
                }
            }
        }
        self.groups.insert(
            id.clone(),
            GroupRec {
                lineage_ref: group.lineage_ref,
                digest,
                layout,
                released: HashSet::new(),
                charged: false,
            },
        );
        GroupSubmission {
            group: id,
            outcome: GroupOutcome::Queued,
            items: messages
                .into_iter()
                .map(|message| (message, DeliveryReceipt::Queued))
                .collect(),
        }
    }

    /// One whole group at its turn: reserve both meters once (a writer's release is a
    /// human act and spends none) and hand every item over together, or hold every item.
    fn activate_group(
        &mut self,
        id: &GroupId,
        peer: &PrincipalKey,
        human: bool,
        now_ms: u64,
    ) -> (Vec<NewlyHeld>, Option<Wake>) {
        let Some(rec) = self.groups.get(id) else {
            return (Vec::new(), None);
        };
        let members = rec.items();
        let lineage_ref = rec.lineage_ref.clone();
        let layout = rec.layout.clone();
        let charged = rec.charged;
        if !human
            && !charged
            && let Err(reason) = self.quota.reserve(peer, now_ms)
        {
            let mut held = Vec::with_capacity(members.len());
            for key in members {
                let warn = self.quota.warn_once(&reason, peer);
                self.set_state(&key, EntryState::Held(reason.clone()));
                self.emit_item_receipt(&key, DeliveryReceipt::Held(reason.clone()));
                held.push(NewlyHeld {
                    key,
                    reason: reason.clone(),
                    warn,
                });
            }
            return (held, None);
        }
        if let Some(rec) = self.groups.get_mut(id) {
            rec.charged = true;
        }
        let mut items = Vec::with_capacity(members.len());
        for key in &members {
            items.push(self.set_state(key, EntryState::Delivering).item.clone());
        }
        let layout = layout
            .into_iter()
            .map(|slot| match slot {
                Slot::Item(key) => WakeMember::Item(
                    members
                        .iter()
                        .position(|member| *member == key)
                        .unwrap_or_default(),
                ),
                Slot::Fact(fact) => WakeMember::Fact(fact),
            })
            .collect();
        let wake = Wake {
            items,
            cancel: None,
            group: Some(GroupWake {
                id: id.clone(),
                lineage_ref,
                layout,
            }),
        };
        (Vec::new(), Some(wake))
    }

    /// Take a group's wake back before it reached a request: every member is queued again
    /// at its place, its reservation kept (the meters stay charged exactly once) and its
    /// horizon still running. `false`, changing nothing, unless `keys` are exactly the
    /// members of one group that are all being handed over.
    pub fn requeue_taken(&mut self, keys: &[ItemKey]) -> bool {
        let Some(group) = keys
            .first()
            .and_then(|key| self.position(key))
            .and_then(|at| self.entries[at].group.clone())
        else {
            return false;
        };
        let Some(members) = self.groups.get(&group).map(GroupRec::items) else {
            return false;
        };
        let handed_over = members.len() == keys.len()
            && members.iter().all(|member| {
                keys.contains(member)
                    && self
                        .position(member)
                        .is_some_and(|at| self.entries[at].state == EntryState::Delivering)
            });
        if !handed_over {
            return false;
        }
        for member in &members {
            self.set_state(member, EntryState::Queued);
            self.emit_item_receipt(member, DeliveryReceipt::Queued);
        }
        true
    }

    /// The writer released one held item of a group. The group starts only when every
    /// item has been released; until then the released item stays held, its version moved
    /// on so the decision that released it cannot be replayed against it.
    fn release_group_member(&mut self, key: &ItemKey, group: &GroupId) -> DecisionOutcome {
        let released = DecisionOutcome::Released { answered: None };
        let Some(rec) = self.groups.get_mut(group) else {
            return released;
        };
        if !rec.released.insert(key.clone()) {
            return released;
        }
        let members = rec.items();
        let all = members.iter().all(|member| rec.released.contains(member));
        if all {
            for member in &members {
                let version = self.next_version();
                if let Some(at) = self.position(member) {
                    let entry = &mut self.entries[at];
                    entry.state = EntryState::Queued;
                    entry.generation = version;
                    entry.released = true;
                }
            }
            for member in &members {
                self.emit_item_receipt(member, DeliveryReceipt::Queued);
            }
        } else {
            let version = self.next_version();
            if let Some(at) = self.position(key) {
                self.entries[at].generation = version;
            }
        }
        released
    }

    // ---- scheduling --------------------------------------------------------------

    fn eligible(entry: &Entry, boundary: Boundary) -> bool {
        entry.state == EntryState::Queued
            && match entry.item.mode() {
                DeliveryMode::Steer | DeliveryMode::Interrupt => true,
                DeliveryMode::Queue => boundary != Boundary::StepResult,
                DeliveryMode::Hold => entry.released && boundary != Boundary::StepResult,
            }
    }

    /// Ask for the next wake. Interrupts are checked against the *current* step
    /// and permission first (stale ones refused undelivered, never retargeted);
    /// then one principal's eligible items start under a single reservation of
    /// both meters, or are held without any cancel or provider call.
    pub fn activate(&mut self, boundary: Boundary, now_ms: u64, can_interrupt: bool) -> Activation {
        self.activate_with(boundary, now_ms, &|_| can_interrupt)
    }

    /// [`Self::activate`] with the receiver-owned interrupt permission looked up
    /// per sending principal at the moment of execution.
    pub fn activate_with(
        &mut self,
        boundary: Boundary,
        now_ms: u64,
        can_interrupt: &dyn Fn(&PrincipalKey) -> bool,
    ) -> Activation {
        self.activate_among(boundary, now_ms, can_interrupt, &|_, _| true)
    }

    /// [`Self::activate_with`] over only the items `covered` names (key and serial):
    /// the ones a caller's own authority decision was about. An item that arrived or
    /// changed after that decision is left exactly where it is, for the next one.
    pub fn activate_among(
        &mut self,
        boundary: Boundary,
        now_ms: u64,
        can_interrupt: &dyn Fn(&PrincipalKey) -> bool,
        covered: &dyn Fn(&ItemKey, u64) -> bool,
    ) -> Activation {
        let eligible = |e: &Entry| Self::eligible(e, boundary) && covered(&e.key, e.serial);
        self.observe_clock(now_ms);
        let mut out = Activation::default();
        for key in self.expire_stale(now_ms) {
            out.refused.push((key, RefusalReason::Expired));
        }
        let stale: Vec<(ItemKey, RefusalReason)> = self
            .entries
            .iter()
            .filter(|e| e.state == EntryState::Queued && e.item.mode() == DeliveryMode::Interrupt)
            .filter_map(|e| {
                let reason = match e.bound_step {
                    None => (boundary != Boundary::Idle).then_some(RefusalReason::StaleStep),
                    Some(bound) if self.step != Some(bound) => Some(RefusalReason::StaleStep),
                    Some(_) => (!can_interrupt(&e.key.principal))
                        .then_some(RefusalReason::InterruptNotPermitted),
                };
                reason.map(|r| (e.key.clone(), r))
            })
            .collect();
        for (key, reason) in stale {
            self.retire(&key, DeliveryReceipt::Refused(reason));
            out.refused.push((key, reason));
        }

        while let Some(first) = self.entries.iter().find(|e| eligible(e)) {
            let peer = first.key.principal.clone();
            if let Some(group) = first.group.clone() {
                // A group is one unit: its own wake, never sharing one with another
                // group or a single item.
                let human = first.released;
                let (held, wake) = self.activate_group(&group, &peer, human, now_ms);
                out.held.extend(held);
                if wake.is_some() {
                    out.wake = wake;
                    break;
                }
                continue;
            }
            let solo = first.released || first.item.mode() == DeliveryMode::Interrupt;
            let first_key = first.key.clone();
            let human = first.released;
            let cancel = first
                .bound_step
                .filter(|_| first.item.mode() == DeliveryMode::Interrupt);
            let group: Vec<ItemKey> = if solo {
                vec![first_key]
            } else {
                self.entries
                    .iter()
                    .filter(|e| {
                        eligible(e)
                            && e.key.principal == peer
                            && !e.released
                            && e.group.is_none()
                            && e.item.mode() != DeliveryMode::Interrupt
                    })
                    .map(|e| e.key.clone())
                    .collect()
            };
            if !human {
                if let Err(reason) = self.quota.reserve(&peer, now_ms) {
                    for key in group {
                        let warn = self.quota.warn_once(&reason, &peer);
                        self.set_state(&key, EntryState::Held(reason.clone()));
                        self.emit_item_receipt(&key, DeliveryReceipt::Held(reason.clone()));
                        out.held.push(NewlyHeld {
                            key,
                            reason: reason.clone(),
                            warn,
                        });
                    }
                    continue;
                }
            }
            let mut items = Vec::new();
            for key in group.into_iter().take(self.limits.max_batch) {
                items.push(self.set_state(&key, EntryState::Delivering).item.clone());
            }
            out.wake = Some(Wake {
                items,
                cancel,
                group: None,
            });
            break;
        }
        out
    }

    /// Refuse, without spending either wake meter, every item that would be
    /// eligible at `boundary`: used when the destination cannot carry it.
    pub fn refuse_eligible(&mut self, boundary: Boundary, reason: RefusalReason) -> Vec<ItemKey> {
        let keys: Vec<ItemKey> = self
            .entries
            .iter()
            .filter(|e| Self::eligible(e, boundary))
            .map(|e| e.key.clone())
            .collect();
        for key in &keys {
            self.retire(key, DeliveryReceipt::Refused(reason));
        }
        keys
    }

    fn set_state(&mut self, key: &ItemKey, state: EntryState) -> &Entry {
        let at = self.position(key).expect("scheduled item exists");
        let version = self.next_version();
        let entry = &mut self.entries[at];
        entry.state = state;
        entry.generation = version;
        entry
    }

    fn emit_item_receipt(&mut self, key: &ItemKey, receipt: DeliveryReceipt) {
        if let Some(at) = self.position(key) {
            let thread = self.entries[at].item.thread().clone();
            self.emit(
                thread,
                EventKind::Item {
                    key: key.clone(),
                    receipt,
                },
            );
        }
    }

    /// The scheduler or provider adapter reports what happened to an item that
    /// left the mailbox: `Admitted` (acceptance evidence), a definite `Refused`
    /// (no provider request carried it) or `Unknown` (it may have been sent and
    /// nothing proved the outcome; never retried).
    pub fn settle(&mut self, key: &ItemKey, receipt: DeliveryReceipt) -> Result<(), DecisionError> {
        let at = self.position(key).ok_or(DecisionError::NoSuchItem)?;
        let delivering = self.entries[at].state == EntryState::Delivering;
        let allowed = matches!(
            receipt,
            DeliveryReceipt::Admitted | DeliveryReceipt::Refused(_) | DeliveryReceipt::Unknown(_)
        );
        if !delivering || !allowed {
            return Err(DecisionError::BadSettlement);
        }
        self.retire(key, receipt);
        Ok(())
    }

    // ---- held decisions ----------------------------------------------------------

    /// A writer releases or discards exactly one held item at the generation
    /// the decision was prepared against. Release never resets a meter, never
    /// releases a sibling and never selects a replacement for a changed item.
    pub fn decide_held(
        &mut self,
        key: &ItemKey,
        expected_generation: u64,
        decision: HeldDecision,
        lease: &WriterLease,
        can_interrupt: bool,
    ) -> Result<DecisionOutcome, DecisionError> {
        if self.writer_epoch != Some(lease.epoch()) {
            return Err(DecisionError::WriterLeaseStale);
        }
        let at = self.position(key).ok_or(DecisionError::NoSuchItem)?;
        let entry = &self.entries[at];
        if !matches!(entry.state, EntryState::Held(_)) {
            return Err(DecisionError::NotHeld);
        }
        if entry.generation != expected_generation {
            return Err(DecisionError::StaleGeneration);
        }
        if decision == HeldDecision::Discard {
            // A member of a group takes the rest of its group with it.
            self.retire_group(
                key,
                DeliveryReceipt::Refused(RefusalReason::WriterDiscarded),
            );
            return Ok(DecisionOutcome::Discarded);
        }
        // A release is judged on the authority that still stands: the item's signed
        // validity, and for a reply the exact reservation it holds on its parent.
        if entry.valid_until_ms <= self.clock_ms {
            self.retire_group(key, DeliveryReceipt::Refused(RefusalReason::Expired));
            return Ok(DecisionOutcome::RefusedOnRelease(RefusalReason::Expired));
        }
        if let Some(group) = entry.group.clone() {
            return Ok(self.release_group_member(key, &group));
        }
        if let DeliveryIntent::Reply(parent) = entry.item.intent() {
            let reason = match self.out_asks.get(parent) {
                None => Some(RefusalReason::UnknownParent),
                // A parent whose own horizon has passed is gone, purged or not yet.
                Some(ask) if ask.until_ms <= self.clock_ms => Some(RefusalReason::UnknownParent),
                Some(ask) => match &ask.state {
                    AskState::Reserved(holder) if holder == key => None,
                    AskState::Open => Some(RefusalReason::UnknownParent),
                    AskState::Reserved(_) => Some(RefusalReason::ParentReserved),
                    AskState::Consumed(_) => Some(RefusalReason::ParentConsumed),
                },
            };
            if let Some(reason) = reason {
                self.retire(key, DeliveryReceipt::Refused(reason));
                return Ok(DecisionOutcome::RefusedOnRelease(reason));
            }
        }
        if entry.item.mode() == DeliveryMode::Interrupt {
            let still_valid = match entry.bound_step {
                None => self.step.is_none(),
                Some(bound) => self.step == Some(bound) && can_interrupt,
            };
            if !still_valid {
                let reason = if can_interrupt {
                    RefusalReason::StaleStep
                } else {
                    RefusalReason::InterruptNotPermitted
                };
                self.retire(key, DeliveryReceipt::Refused(reason));
                return Ok(DecisionOutcome::RefusedOnRelease(reason));
            }
        }
        let reply_parent = match entry.item.intent() {
            DeliveryIntent::Reply(parent) => Some(parent.clone()),
            _ => None,
        };
        let version = self.next_version();
        let entry = &mut self.entries[at];
        entry.state = EntryState::Queued;
        entry.generation = version;
        entry.released = true;
        let mut answered = None;
        if let Some(parent) = reply_parent {
            if let Some(ask) = self.out_asks.get_mut(&parent) {
                if ask.state == AskState::Reserved(key.clone()) {
                    ask.state = AskState::Consumed(key.clone());
                    entry.consumed_parent = true;
                    answered = Some(AnswerSettled {
                        ask: parent.clone(),
                        reply: key.message.clone(),
                    });
                    let thread = parent.thread.clone();
                    let kind = EventKind::Item {
                        key: ask_key(&parent),
                        receipt: DeliveryReceipt::Answered(key.message.clone()),
                    };
                    self.emit(thread, kind);
                }
            }
        }
        self.emit_item_receipt(key, DeliveryReceipt::Queued);
        Ok(DecisionOutcome::Released { answered })
    }

    /// Forget exactly these asks (their pairing no longer exists). An ask this side
    /// registered or received afterwards, under a successor pairing, is another handle
    /// and stays.
    pub fn forget_asks(&mut self, asks: &[AskHandle]) {
        self.out_asks.retain(|h, _| !asks.contains(h));
        self.in_asks.retain(|h, _| !asks.contains(h));
    }

    /// Every ask to or from `peer` as it stands now.
    #[must_use]
    pub fn asks_of(&self, peer: &PrincipalKey) -> Vec<AskHandle> {
        self.out_asks
            .keys()
            .filter(|h| &h.addressee.key() == peer)
            .chain(self.in_asks.keys().filter(|h| &h.asker.key() == peer))
            .cloned()
            .collect()
    }

    /// Refuse exactly the named items (key and serial: an item that later took the same
    /// key is another one) that are not already being delivered, as revoked.
    /// Everything else (a successor grant's work included) is untouched.
    pub fn revoke_items(&mut self, items: &[(ItemKey, u64)]) -> Vec<ItemKey> {
        let retired: Vec<ItemKey> = self
            .entries
            .iter()
            .filter(|e| {
                e.state != EntryState::Delivering
                    && items
                        .iter()
                        .any(|(key, serial)| *key == e.key && *serial == e.serial)
            })
            .map(|e| e.key.clone())
            .collect();
        for key in &retired {
            self.retire(key, DeliveryReceipt::Refused(RefusalReason::Revoked));
        }
        retired
    }

    /// Refuse with `reason` every pending or held entry of a principal `matching` names.
    /// An item already being delivered is beyond this, as for [`Self::revoke_principal`].
    pub fn refuse_principals(
        &mut self,
        matching: &dyn Fn(&PrincipalKey) -> bool,
        reason: RefusalReason,
    ) -> Vec<ItemKey> {
        let keys: Vec<ItemKey> = self
            .entries
            .iter()
            .filter(|e| e.state != EntryState::Delivering && matching(&e.key.principal))
            .map(|e| e.key.clone())
            .collect();
        for key in &keys {
            self.retire(key, DeliveryReceipt::Refused(reason));
        }
        keys
    }

    /// The key and serial of every entry of `peer`, taken or not.
    #[must_use]
    pub fn items_of(&self, peer: &PrincipalKey) -> Vec<(ItemKey, u64)> {
        self.entries
            .iter()
            .filter(|e| &e.key.principal == peer)
            .map(|e| (e.key.clone(), e.serial))
            .collect()
    }

    /// Every principal that has an entry, taken or not.
    #[must_use]
    pub fn principals(&self) -> Vec<PrincipalKey> {
        let mut seen = HashSet::new();
        self.entries
            .iter()
            .filter(|e| seen.insert(e.key.principal.clone()))
            .map(|e| e.key.principal.clone())
            .collect()
    }

    /// The owned group the entry holding `key` belongs to; `None` for a single item or an
    /// item the mailbox no longer holds.
    #[must_use]
    pub fn group_of(&self, key: &ItemKey) -> Option<GroupId> {
        self.position(key)
            .and_then(|at| self.entries[at].group.clone())
    }

    /// The serial of the entry now holding `key`.
    #[must_use]
    pub fn serial_of(&self, key: &ItemKey) -> Option<u64> {
        self.position(key).map(|at| self.entries[at].serial)
    }

    /// The pair was revoked: refuse this peer's pending work and forget its asks.
    pub fn revoke_principal(&mut self, peer: &PrincipalKey) -> Vec<ItemKey> {
        let keys: Vec<ItemKey> = self
            .entries
            .iter()
            .filter(|e| &e.key.principal == peer && e.state != EntryState::Delivering)
            .map(|e| e.key.clone())
            .collect();
        for key in &keys {
            self.retire(key, DeliveryReceipt::Refused(RefusalReason::Revoked));
        }
        self.out_asks.retain(|h, _| &h.addressee.key() != peer);
        self.in_asks.retain(|h, _| &h.asker.key() != peer);
        keys
    }

    // ---- observation -------------------------------------------------------------

    /// Project a sender attempt's receipt into the read stream.
    pub fn note_attempt(&mut self, milestone: AttemptMilestone) {
        let (attempt, message, thread, receipt) = (
            milestone.attempt.clone(),
            milestone.message.clone(),
            milestone.thread.clone(),
            milestone.receipt.clone(),
        );
        self.attempts.retain(|a| a.attempt != attempt);
        self.attempts.push_back(milestone);
        while self.attempts.len() > self.limits.max_attempts {
            let at = self
                .attempts
                .iter()
                .position(|a| a.receipt.is_terminal())
                .unwrap_or(0);
            self.attempts.remove(at);
        }
        self.emit(
            thread,
            EventKind::Attempt {
                attempt,
                message,
                receipt,
            },
        );
    }

    fn in_scope(scope: &ReadScope, thread: &ThreadId) -> bool {
        match scope {
            ReadScope::Session => true,
            ReadScope::Thread(only) => only == thread,
        }
    }

    fn snapshot(&self, scope: &ReadScope) -> Snapshot {
        Snapshot {
            items: self
                .entries
                .iter()
                .filter(|e| Self::in_scope(scope, e.item.thread()))
                .map(|e| SnapshotItem {
                    item: e.item.clone(),
                    receipt: Self::receipt_of_entry(e),
                    generation: e.generation,
                })
                .collect(),
            attempts: self
                .attempts
                .iter()
                .filter(|a| Self::in_scope(scope, &a.thread))
                .cloned()
                .collect(),
            omitted: self.evicted,
            watermark: self.next_seq - 1,
        }
    }

    /// Follow a scope. The snapshot and its watermark come from one `&self`
    /// borrow, so no event falls between a reset and the delta after it.
    #[must_use]
    pub fn watch(&self, handle: &ReadHandle, cursor: Option<&Cursor>) -> WatchResult {
        if !self.open || handle.incarnation != self.incarnation {
            return WatchResult::Refused(WatchRefusal::StaleHandle);
        }
        let last = self.next_seq - 1;
        let next = |seq| Cursor {
            incarnation: self.incarnation,
            scope: handle.scope.clone(),
            seq,
        };
        let reset = || WatchResult::Reset {
            snapshot: self.snapshot(&handle.scope),
            next: next(last),
        };
        let Some(cursor) = cursor else { return reset() };
        if cursor.scope != handle.scope {
            return WatchResult::Refused(WatchRefusal::ForeignCursor);
        }
        if cursor.incarnation != self.incarnation {
            return reset();
        }
        let oldest = self.events.front().map_or(self.next_seq, |e| e.seq);
        if cursor.seq > last {
            return WatchResult::Refused(WatchRefusal::ForeignCursor);
        }
        if cursor.seq + 1 < oldest {
            return reset();
        }
        let events = self
            .events
            .iter()
            .filter(|e| e.seq > cursor.seq && Self::in_scope(&handle.scope, &e.thread))
            .cloned()
            .collect();
        WatchResult::Events {
            events,
            next: next(last),
        }
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;
    use crate::domain::models::conversation_delivery::{
        DestinationBinding, ItemParts, LocalAuthor, LocalPrincipal, Origin,
    };

    const HORIZON: u64 = 1_000_000;

    fn inc(n: u8) -> SessionIncarnation {
        SessionIncarnation::from_bytes([n; 16])
    }

    fn dest(n: u8) -> DestinationBinding {
        DestinationBinding {
            principal: Principal::Local(LocalPrincipal::parse("session-me").unwrap()),
            incarnation: inc(n),
            grant: None,
        }
    }

    fn owned() -> LocalPrincipal {
        LocalPrincipal::parse("owned-tab1").unwrap()
    }

    fn msg(text: &str) -> MessageId {
        MessageId::parse(text).unwrap()
    }

    fn key(text: &str) -> ItemKey {
        ItemKey {
            principal: PrincipalKey::Local(owned()),
            message: msg(text),
        }
    }

    fn child_at(n: u8, message: &str, body: &str, until: u64) -> VerifiedItem {
        VerifiedItem {
            item: ConversationItem::new(ItemParts {
                intent: DeliveryIntent::Text,
                thread: ThreadId::parse("launch-1").unwrap(),
                message: msg(message),
                mode: DeliveryMode::Queue,
                origin: Origin::local(LocalAuthor::OwnedChild("child-a".into()), owned()),
                source_incarnation: inc(n),
                destination: dest(n),
                body: body.into(),
            })
            .unwrap(),
            valid_until_ms: until,
        }
    }

    fn child(message: &str) -> GroupMember {
        GroupMember::Item(child_at(1, message, "result", HORIZON))
    }

    fn child_until(message: &str, until: u64) -> GroupMember {
        GroupMember::Item(child_at(1, message, "result", until))
    }

    fn refused_fact(member: &str) -> GroupMember {
        GroupMember::Fact(SupervisorFact::LaunchRefused {
            member: msg(member),
            reason: "no allowance".into(),
        })
    }

    fn group_at(n: u8, id: &str, members: Vec<GroupMember>) -> OwnedGroup {
        OwnedGroup {
            id: GroupId::parse(id).unwrap(),
            destination: dest(n),
            principal: owned(),
            lineage_ref: "lineage-1".into(),
            members,
        }
    }

    fn group(id: &str, members: Vec<GroupMember>) -> OwnedGroup {
        group_at(1, id, members)
    }

    fn mailbox(limits: MailboxLimits) -> ConversationMailbox {
        ConversationMailbox::new(inc(1), limits, Startup::ProvenFresh, 0)
    }

    fn one_wake(peer_wakes: usize) -> MailboxLimits {
        MailboxLimits {
            peer_wakes,
            ..MailboxLimits::default()
        }
    }

    fn messages(wake: &Wake) -> Vec<String> {
        wake.items
            .iter()
            .map(|item| item.message().as_str().to_owned())
            .collect()
    }

    /// A single owned-child item, as a caller of the per-item door would send it.
    fn single(message: &str) -> VerifiedItem {
        child_at(1, message, "single", HORIZON)
    }

    fn allow() -> IngestPolicy {
        IngestPolicy {
            allow_unsolicited: true,
            ..IngestPolicy::default()
        }
    }

    fn generation(mailbox: &ConversationMailbox, wanted: &ItemKey) -> u64 {
        let handle = ReadHandle::authorize(ReadScope::Session, mailbox.incarnation());
        match mailbox.watch(&handle, None) {
            WatchResult::Reset { snapshot, .. } => {
                snapshot
                    .items
                    .into_iter()
                    .find(|entry| key_of(&entry.item) == *wanted)
                    .expect("the item is held")
                    .generation
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_group_wakes_once_in_declared_order_with_its_facts_and_no_receipt_for_them() {
        let mut mb = mailbox(MailboxLimits::default());
        let submitted = mb.ingest_group(
            group("g1", vec![child("a"), refused_fact("b"), child("c")]),
            10,
        );
        assert_eq!(submitted.outcome, GroupOutcome::Queued);
        assert_eq!(
            submitted.items,
            vec![
                (msg("a"), DeliveryReceipt::Queued),
                (msg("c"), DeliveryReceipt::Queued)
            ],
            "only the items have receipts"
        );
        let wake = mb.activate(Boundary::Idle, 20, false).wake.expect("a wake");
        assert_eq!(messages(&wake), ["a", "c"]);
        let layout = wake.group.expect("a group wake").layout;
        assert_eq!(
            layout,
            vec![
                WakeMember::Item(0),
                WakeMember::Fact(SupervisorFact::LaunchRefused {
                    member: msg("b"),
                    reason: "no allowance".into()
                }),
                WakeMember::Item(1)
            ]
        );
    }

    #[test]
    fn a_group_of_many_charges_one_wake_not_one_per_item() {
        // One wake per principal per window: if each item were charged, the second
        // group would find the allowance spent after the first.
        let mut mb = mailbox(one_wake(2));
        mb.ingest_group(group("g1", vec![child("a"), child("b"), child("c")]), 10);
        assert!(mb.activate(Boundary::Idle, 20, false).wake.is_some());
        mb.ingest_group(group("g2", vec![child("d"), child("e")]), 30);
        assert!(
            mb.activate(Boundary::Idle, 40, false).wake.is_some(),
            "two groups, two charges"
        );
        mb.ingest_group(group("g3", vec![child("f")]), 50);
        let third = mb.activate(Boundary::Idle, 60, false);
        assert!(
            third.wake.is_none(),
            "the third group exceeds the limit of two"
        );
        assert_eq!(third.held.len(), 1);
    }

    #[test]
    fn a_group_over_the_wake_limit_is_held_whole_with_the_limiting_scope() {
        let mut mb = mailbox(one_wake(1));
        mb.ingest_group(group("g1", vec![child("a")]), 10);
        assert!(mb.activate(Boundary::Idle, 20, false).wake.is_some());
        mb.ingest_group(group("g2", vec![child("b"), child("c")]), 30);
        let held = mb.activate(Boundary::Idle, 40, false);
        assert!(held.wake.is_none());
        assert_eq!(held.held.len(), 2, "every member, not one");
        for member in ["b", "c"] {
            assert!(matches!(
                mb.receipt_of(&key(member)),
                Some(DeliveryReceipt::Held(HeldReason::WakeLimit {
                    scope: QuotaScope::Peer,
                    ..
                }))
            ));
        }
    }

    #[test]
    fn a_group_never_shares_a_wake_with_a_single_item_or_another_group() {
        let mut mb = mailbox(MailboxLimits::default());
        mb.ingest(single("s1"), &allow(), 5);
        mb.ingest_group(group("g1", vec![child("a"), child("b")]), 10);
        mb.ingest(single("s2"), &allow(), 11);
        mb.ingest_group(group("g2", vec![child("c")]), 12);

        let first = mb.activate(Boundary::Idle, 20, false).wake.expect("wake");
        assert_eq!(
            messages(&first),
            ["s1", "s2"],
            "singles batch only with singles"
        );
        assert!(first.group.is_none());
        let second = mb.activate(Boundary::Idle, 21, false).wake.expect("wake");
        assert_eq!(messages(&second), ["a", "b"], "one group, alone");
        assert_eq!(
            second.group.expect("group").id,
            GroupId::parse("g1").unwrap()
        );
        let third = mb.activate(Boundary::Idle, 22, false).wake.expect("wake");
        assert_eq!(messages(&third), ["c"]);
        assert_eq!(
            third.group.expect("group").id,
            GroupId::parse("g2").unwrap()
        );
    }

    #[test]
    fn a_group_refused_for_room_admits_nothing_and_evicts_nothing() {
        let mut mb = mailbox(MailboxLimits {
            peer_pending: 3,
            ..MailboxLimits::default()
        });
        mb.ingest_group(group("g1", vec![child("a"), child("b")]), 10);
        let refused = mb.ingest_group(group("g2", vec![child("c"), child("d")]), 11);
        assert_eq!(
            refused.outcome,
            GroupOutcome::Refused(RefusalReason::MailboxFull)
        );
        assert!(
            refused.items.iter().all(
                |(_, receipt)| *receipt == DeliveryReceipt::Refused(RefusalReason::MailboxFull)
            )
        );
        assert_eq!(mb.receipt_of(&key("c")), None, "no member was admitted");
        assert_eq!(
            mb.receipt_of(&key("a")),
            Some(DeliveryReceipt::Queued),
            "the group already held was not evicted for it"
        );
        let fits = mb.ingest_group(group("g3", vec![child("e")]), 12);
        assert_eq!(
            fits.outcome,
            GroupOutcome::Queued,
            "room for one more remained"
        );
    }

    #[test]
    fn a_single_arrival_never_evicts_a_member_of_a_group() {
        let mut mb = mailbox(MailboxLimits {
            peer_pending: 2,
            ..MailboxLimits::default()
        });
        mb.ingest_group(group("g1", vec![child("a"), child("b")]), 10);
        let outcome = mb.ingest(single("s1"), &allow(), 11);
        assert_eq!(outcome, IngestOutcome::Refused(RefusalReason::MailboxFull));
        assert_eq!(mb.receipt_of(&key("a")), Some(DeliveryReceipt::Queued));
        assert_eq!(mb.receipt_of(&key("b")), Some(DeliveryReceipt::Queued));
    }

    #[test]
    fn a_group_larger_than_one_wake_is_refused_whole() {
        let mut mb = mailbox(MailboxLimits {
            max_batch: 2,
            ..MailboxLimits::default()
        });
        let refused = mb.ingest_group(group("g1", vec![child("a"), child("b"), child("c")]), 10);
        assert_eq!(
            refused.outcome,
            GroupOutcome::Refused(RefusalReason::MailboxFull)
        );
        assert_eq!(mb.receipt_of(&key("a")), None);
    }

    #[test]
    fn a_group_for_another_incarnation_or_past_its_horizon_is_refused_whole() {
        let mut mb = mailbox(MailboxLimits::default());
        let stale = mb.ingest_group(
            group_at(
                9,
                "g1",
                vec![GroupMember::Item(child_at(9, "a", "r", HORIZON))],
            ),
            10,
        );
        assert_eq!(
            stale.outcome,
            GroupOutcome::Refused(RefusalReason::StaleIncarnation)
        );
        let late = mb.ingest_group(group("g2", vec![child("b"), child_until("c", 10)]), 10);
        assert_eq!(late.outcome, GroupOutcome::Refused(RefusalReason::Expired));
        assert_eq!(
            mb.receipt_of(&key("b")),
            None,
            "the live member was not kept"
        );
    }

    #[test]
    fn a_malformed_group_is_refused_whole() {
        let mut mb = mailbox(MailboxLimits::default());
        let mut session_principal = group("g1", vec![child("a")]);
        session_principal.principal = LocalPrincipal::parse("session-x").unwrap();
        for bad in [session_principal, group("g2", vec![refused_fact("a")])] {
            assert_eq!(
                mb.ingest_group(bad, 10).outcome,
                GroupOutcome::Refused(RefusalReason::NotAdmitted)
            );
        }
        assert_eq!(mb.next_expiry(), None);
    }

    #[test]
    fn the_same_group_again_adds_nothing_and_another_content_under_its_id_is_a_conflict() {
        let mut mb = mailbox(MailboxLimits::default());
        let first = mb.ingest_group(group("g1", vec![child("a"), child("b")]), 10);
        let again = mb.ingest_group(group("g1", vec![child("a"), child("b")]), 11);
        assert_eq!(again, first, "the prior receipts stand");
        assert_eq!(
            mb.items_of(&PrincipalKey::Local(owned())).len(),
            2,
            "no second copy"
        );
        let changed = mb.ingest_group(
            group(
                "g1",
                vec![
                    GroupMember::Item(child_at(1, "a", "other", HORIZON)),
                    child("b"),
                ],
            ),
            12,
        );
        assert_eq!(
            changed.outcome,
            GroupOutcome::Refused(RefusalReason::ConflictingReuse)
        );
        let reused = mb.ingest_group(
            group(
                "g2",
                vec![GroupMember::Item(child_at(1, "a", "other", HORIZON))],
            ),
            13,
        );
        assert_eq!(
            reused.outcome,
            GroupOutcome::Refused(RefusalReason::ConflictingReuse),
            "a message id reused for other text in another group"
        );
        assert_eq!(mb.receipt_of(&key("a")), Some(DeliveryReceipt::Queued));
    }

    #[test]
    fn expiry_retires_the_whole_group_and_the_deadline_sees_it() {
        let mut mb = mailbox(MailboxLimits::default());
        mb.ingest_group(
            group("g1", vec![child_until("a", 100), child_until("b", 5_000)]),
            10,
        );
        assert_eq!(
            mb.next_expiry(),
            Some(100),
            "the earliest member sets the deadline"
        );
        let acted = mb.activate(Boundary::StepResult, 100, false);
        assert_eq!(acted.refused, vec![(key("a"), RefusalReason::Expired)]);
        assert_eq!(
            mb.receipt_of(&key("a")),
            Some(DeliveryReceipt::Refused(RefusalReason::Expired))
        );
        assert_eq!(
            mb.receipt_of(&key("b")),
            Some(DeliveryReceipt::Refused(RefusalReason::GroupRetired)),
            "the sibling is retired with its group, not left to wake alone"
        );
        assert_eq!(mb.next_expiry(), None);
        assert!(mb.activate(Boundary::Idle, 101, false).wake.is_none());
    }

    #[test]
    fn a_group_handed_to_a_request_is_no_longer_waiting_for_a_deadline() {
        let mut mb = mailbox(MailboxLimits::default());
        mb.ingest_group(group("g1", vec![child_until("a", 300), child("b")]), 10);
        assert!(mb.activate(Boundary::Idle, 20, false).wake.is_some());
        assert_eq!(mb.next_expiry(), None);
        // Settling each member settles only that member.
        mb.settle(&key("a"), DeliveryReceipt::Admitted).unwrap();
        assert_eq!(mb.receipt_of(&key("a")), Some(DeliveryReceipt::Admitted));
        assert_eq!(mb.receipt_of(&key("b")), Some(DeliveryReceipt::Queued));
    }

    fn handed_over(wake: &Wake) -> Vec<ItemKey> {
        wake.items.iter().map(key_of).collect()
    }

    #[test]
    fn a_withdrawn_group_wake_keeps_its_reservation_and_its_horizon() {
        let mut mb = mailbox(one_wake(1));
        mb.ingest_group(group("g1", vec![child_until("a", 500), child("b")]), 10);
        let wake = mb.activate(Boundary::Idle, 20, false).wake.expect("a wake");
        assert!(mb.requeue_taken(&handed_over(&wake)));
        for member in ["a", "b"] {
            assert_eq!(mb.receipt_of(&key(member)), Some(DeliveryReceipt::Queued));
        }
        assert_eq!(mb.next_expiry(), Some(500), "the horizon is running again");

        // The one allowance of the window is spent, and starting again charges nothing.
        let again = mb
            .activate(Boundary::Idle, 30, false)
            .wake
            .expect("the group starts without a second charge");
        assert_eq!(messages(&again), ["a", "b"]);
        mb.ingest_group(group("g2", vec![child("c")]), 31);
        assert!(
            mb.activate(Boundary::Idle, 32, false).wake.is_none(),
            "and it was charged once: the next group meets the limit"
        );

        // Withdrawn again, a lapsed horizon retires the whole group.
        assert!(mb.requeue_taken(&handed_over(&again)));
        let late = mb.activate(Boundary::StepResult, 500, false);
        assert_eq!(late.refused, vec![(key("a"), RefusalReason::Expired)]);
        assert_eq!(
            mb.receipt_of(&key("b")),
            Some(DeliveryReceipt::Refused(RefusalReason::GroupRetired))
        );
    }

    #[test]
    fn only_a_whole_group_that_was_handed_over_can_be_taken_back() {
        let mut mb = mailbox(MailboxLimits::default());
        mb.ingest(single("s1"), &allow(), 5);
        let wake = mb.activate(Boundary::Idle, 6, false).wake.expect("wake");
        assert!(
            !mb.requeue_taken(&handed_over(&wake)),
            "a single item's wake is never requeued"
        );
        assert_eq!(mb.receipt_of(&key("s1")), Some(DeliveryReceipt::Queued));
        assert_eq!(mb.next_expiry(), None, "still handed over, not waiting");

        mb.ingest_group(group("g1", vec![child("a"), child("b")]), 10);
        let wake = mb.activate(Boundary::Idle, 20, false).wake.expect("wake");
        let keys = handed_over(&wake);
        assert!(!mb.requeue_taken(&keys[..1]), "not the whole group");
        mb.settle(&keys[0], DeliveryReceipt::Admitted).unwrap();
        assert!(!mb.requeue_taken(&keys), "one member already settled");
        assert_eq!(mb.receipt_of(&keys[1]), Some(DeliveryReceipt::Queued));
        assert_eq!(
            mb.next_expiry(),
            None,
            "the other member is still handed over"
        );
    }

    fn held_pair(mb: &mut ConversationMailbox) {
        mb.ingest_group(group("g1", vec![child("a")]), 10);
        assert!(mb.activate(Boundary::Idle, 20, false).wake.is_some());
        mb.ingest_group(group("g2", vec![child("x"), child("y")]), 30);
        assert!(mb.activate(Boundary::Idle, 40, false).wake.is_none());
        mb.set_writer_epoch(Some(1));
    }

    #[test]
    fn a_held_group_starts_only_when_every_member_is_released_and_spends_no_wake() {
        let mut mb = mailbox(one_wake(1));
        held_pair(&mut mb);
        let lease = WriterLease::authenticated(1);
        let first = generation(&mb, &key("x"));
        assert_eq!(
            mb.decide_held(&key("x"), first, HeldDecision::Release, &lease, false),
            Ok(DecisionOutcome::Released { answered: None })
        );
        assert!(
            matches!(mb.receipt_of(&key("x")), Some(DeliveryReceipt::Held(_))),
            "one released member does not start the group"
        );
        assert!(mb.activate(Boundary::Idle, 50, false).wake.is_none());
        assert_eq!(
            mb.decide_held(&key("x"), first, HeldDecision::Release, &lease, false),
            Err(DecisionError::StaleGeneration),
            "the decision that released it cannot be replayed"
        );

        let second = generation(&mb, &key("y"));
        mb.decide_held(&key("y"), second, HeldDecision::Release, &lease, false)
            .unwrap();
        for member in ["x", "y"] {
            assert_eq!(mb.receipt_of(&key(member)), Some(DeliveryReceipt::Queued));
        }
        let wake = mb
            .activate(Boundary::Idle, 60, false)
            .wake
            .expect("a released group starts although the automatic allowance is spent");
        assert_eq!(messages(&wake), ["x", "y"]);
    }

    #[test]
    fn discarding_one_member_retires_the_rest_with_their_own_reason_and_frees_the_room() {
        let mut mb = mailbox(MailboxLimits {
            peer_wakes: 1,
            peer_pending: 2,
            ..MailboxLimits::default()
        });
        held_pair(&mut mb);
        let lease = WriterLease::authenticated(1);
        let released = generation(&mb, &key("y"));
        mb.decide_held(&key("y"), released, HeldDecision::Release, &lease, false)
            .unwrap();
        let discarded = generation(&mb, &key("x"));
        assert_eq!(
            mb.decide_held(&key("x"), discarded, HeldDecision::Discard, &lease, false),
            Ok(DecisionOutcome::Discarded)
        );
        assert_eq!(
            mb.receipt_of(&key("x")),
            Some(DeliveryReceipt::Refused(RefusalReason::WriterDiscarded))
        );
        assert_eq!(
            mb.receipt_of(&key("y")),
            Some(DeliveryReceipt::Refused(RefusalReason::GroupRetired)),
            "never written down as the writer's discard of this item"
        );
        assert!(mb.activate(Boundary::Idle, 50, false).wake.is_none());
        assert_eq!(
            mb.decide_held(&key("y"), released, HeldDecision::Release, &lease, false),
            Err(DecisionError::NoSuchItem),
            "a stale release finds nothing"
        );
        let again = mb.ingest_group(group("g3", vec![child("p"), child("q")]), 60);
        assert_eq!(
            again.outcome,
            GroupOutcome::Queued,
            "the freed room is reusable"
        );
    }

    #[test]
    fn a_closed_session_retires_a_group_and_its_successor_starts_clean() {
        let mut mb = mailbox(MailboxLimits::default());
        mb.ingest_group(group("g1", vec![child("a"), child("b")]), 10);
        let retired = mb.close(&|_| DeliveryReceipt::Refused(RefusalReason::StaleIncarnation));
        assert_eq!(retired.len(), 2);
        assert!(retired.iter().all(
            |entry| entry.receipt == DeliveryReceipt::Refused(RefusalReason::StaleIncarnation)
        ));
        assert_eq!(
            mb.ingest_group(group("g2", vec![child("c")]), 11).outcome,
            GroupOutcome::Refused(RefusalReason::StaleIncarnation),
            "nothing is admitted while closed"
        );
        mb.open(inc(2)).unwrap();
        let successor = mb.ingest_group(
            group_at(
                2,
                "g1",
                vec![GroupMember::Item(child_at(2, "a", "again", HORIZON))],
            ),
            12,
        );
        assert_eq!(
            successor.outcome,
            GroupOutcome::Queued,
            "the old group id and message ids are free again"
        );
    }

    #[test]
    fn an_owned_principal_is_neither_a_session_nor_a_newcomer() {
        // The shared newcomer allowance is one wake here. If an owned group drew on it,
        // a first-seen session could no longer wake.
        let mut mb = mailbox(one_wake(1));
        mb.ingest_group(group("g1", vec![child("a")]), 10);
        assert!(mb.activate(Boundary::Idle, 20, false).wake.is_some());

        let session = ConversationItem::new(ItemParts {
            intent: DeliveryIntent::Text,
            thread: ThreadId::parse("t").unwrap(),
            message: msg("s1"),
            mode: DeliveryMode::Queue,
            origin: Origin::peer(
                "peer-b",
                Principal::Local(LocalPrincipal::parse("session-bbbb").unwrap()),
            ),
            source_incarnation: inc(2),
            destination: dest(1),
            body: "hello".into(),
        })
        .unwrap();
        mb.ingest(
            VerifiedItem {
                item: session,
                valid_until_ms: HORIZON,
            },
            &allow(),
            30,
        );
        assert!(
            mb.activate(Boundary::Idle, 40, false).wake.is_some(),
            "the session's own first wake is not spent by the owned group"
        );
    }
}
