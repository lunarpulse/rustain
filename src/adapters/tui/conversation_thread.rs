//! S-THREAD · peer conversation (Story 26.3, slice 5): the host-neutral read model and the
//! compose state of one paired conversation.
//!
//! Nothing here sends anything, opens a socket or reads a file. The read model consumes the
//! typed [`WatchResult`] a scoped `ReadHandle` yields (a reset snapshot, then newer events) and
//! the operator's own sends, and projects chronological turns labelled by *verified origin*
//! (`you`, `<host> agent`, `<peer> (peer, unverified)`): a label is built from the typed
//! [`Origin`], never from body text. The compose state keeps one draft per peer, the Delivery
//! row, the selected ask and the writer-lease state, and its `send` only *plans*: the
//! host that holds a `SendHandle` carries the plan out and reports back, so a refusal keeps the
//! draft (never overwriting a newer edit) and a lost lease turns the field read-only.
//!
//! The wire words are the epic's R3 words (CC-6): queued, admitted, answered, held, refused,
//! not sent, unknown. [`receipt_words`] is the one place a receipt becomes text.

use std::collections::{BTreeMap, BTreeSet};

use crate::domain::models::conversation_delivery::{
    AskAddressee, AskHandle, ConversationEvent, ConversationItem, Cursor, DeliveryIntent,
    DeliveryMode, DeliveryReceipt, EventKind, HeldReason, ItemKey, LastConfirmed, LocalAuthor,
    MessageId, NotSentReason, Origin, PrincipalKey, QuotaScope, RefusalReason, Snapshot, ThreadId,
    WatchRefusal, WatchResult,
};

/// Peer-supplied rows kept per thread view; older ones are counted, never silently lost.
pub const MAX_TURNS: usize = 256;
/// Draft text bound (the delivery seam's own message bound).
pub const MAX_DRAFT_BYTES: usize = crate::domain::models::conversation_delivery::MAX_BODY_BYTES;
/// Distinct peers whose drafts are parked.
const MAX_PARKED_DRAFTS: usize = 32;

/// Who said a turn, as the turn's *typed* origin says it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Speaker {
    /// The operator at this control centre.
    You,
    /// This host's own agent (a model's tool call).
    HqAgent(String),
    /// An owned child of this host.
    OwnedChild(String),
    /// The paired peer. The thread does not claim to know whether its operator or its agent
    /// wrote it.
    Peer(String),
}

impl Speaker {
    /// The label drawn outside the escaped body.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::You => "you".to_owned(),
            Self::HqAgent(host) => format!("{host} agent"),
            Self::OwnedChild(child) => format!("{child} (owned child)"),
            Self::Peer(alias) => format!("{alias} (peer, unverified)"),
        }
    }

    fn from_origin(origin: &Origin) -> Self {
        match origin {
            Origin::Peer { alias, .. } => Self::Peer(alias.clone()),
            Origin::Local {
                author: LocalAuthor::Writer,
                ..
            } => Self::You,
            Origin::Local {
                author: LocalAuthor::Agent,
                principal,
            } => Self::HqAgent(principal.as_str().to_owned()),
            Origin::Local {
                author: LocalAuthor::OwnedChild(child),
                ..
            } => Self::OwnedChild(child.clone()),
        }
    }
}

/// One turn of the exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Turn {
    /// Position in the order turns were observed (oldest first).
    pub order: u64,
    pub thread: ThreadId,
    pub message: MessageId,
    pub speaker: Speaker,
    /// The verified sender of a peer turn. A message id is unique only per sender, so a
    /// receipt event is applied to the turn whose sender *and* id it names.
    pub principal: Option<PrincipalKey>,
    /// The peer this turn is to or from.
    pub peer: String,
    pub mode: DeliveryMode,
    /// What is known about its delivery. `None` until the first evidence.
    pub receipt: Option<DeliveryReceipt>,
    /// The text, exactly as sent or received. Painted escaped inside `│ ` rows.
    pub body: String,
    /// Host-clock milliseconds when this view first saw the turn.
    pub seen_ms: u64,
    /// This turn is an ask still waiting for this side's reply.
    pub asks_you: Option<AskAddressee>,
    /// The ask a reply turn answers.
    pub in_reply_to: Option<MessageId>,
}

/// An ask the operator may select as the reply target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenAsk {
    pub handle: AskHandle,
    pub addressee: AskAddressee,
    pub seen_ms: u64,
}

/// What applying a watch result did to the view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    /// A reset snapshot replaced the view (the first read, an aged or foreign cursor, a
    /// restart). `omitted` events were no longer retained.
    Reset { omitted: u64 },
    /// `n` newer events were applied, none twice.
    Events(usize),
    /// The handle is stale or the cursor foreign: nothing changed; read again from scratch.
    Refused(WatchRefusal),
}

/// The read model of one peer's conversation.
#[derive(Clone, Debug)]
pub struct ThreadModel {
    peer: String,
    host: String,
    turns: Vec<Turn>,
    next_order: u64,
    /// Turns that scrolled out of the bounded view (counted, never dropped silently).
    dropped_from_view: u64,
    /// Events the receiver no longer retained when the last reset was taken.
    omitted: u64,
    cursor: Option<Cursor>,
    asks: Vec<OpenAsk>,
    /// Sends this process composed, whose bodies only this view holds (the sender's own
    /// attempt record is body-free by design).
    sent: BTreeMap<MessageId, ThreadId>,
    last_heard_ms: Option<u64>,
}

impl ThreadModel {
    #[must_use]
    pub fn new(host: &str, peer: &str) -> Self {
        Self {
            peer: peer.to_owned(),
            host: host.to_owned(),
            turns: Vec::new(),
            next_order: 0,
            dropped_from_view: 0,
            omitted: 0,
            cursor: None,
            asks: Vec::new(),
            sent: BTreeMap::new(),
            last_heard_ms: None,
        }
    }

    #[must_use]
    pub fn peer(&self) -> &str {
        &self.peer
    }

    #[must_use]
    pub fn turns(&self) -> &[Turn] {
        &self.turns
    }

    /// Where the next read continues, for the scoped read handle. `None` reads a reset.
    #[must_use]
    pub fn cursor(&self) -> Option<&Cursor> {
        self.cursor.as_ref()
    }

    /// The next read starts from a reset: the view's cursor is no longer served.
    pub fn forget_cursor(&mut self) {
        self.cursor = None;
    }

    #[must_use]
    pub fn omitted(&self) -> u64 {
        self.omitted + self.dropped_from_view
    }

    #[must_use]
    pub fn open_asks(&self) -> &[OpenAsk] {
        &self.asks
    }

    #[must_use]
    pub fn last_heard_ms(&self) -> Option<u64> {
        self.last_heard_ms
    }

    fn push(&mut self, mut turn: Turn) {
        turn.order = self.next_order;
        self.next_order += 1;
        self.turns.push(turn);
        if self.turns.len() > MAX_TURNS {
            let excess = self.turns.len() - MAX_TURNS;
            self.turns.drain(..excess);
            self.dropped_from_view += excess as u64;
        }
    }

    fn turn_from_item(
        &self,
        item: &ConversationItem,
        receipt: Option<DeliveryReceipt>,
        now: u64,
    ) -> Turn {
        let intent_reply = match item.intent() {
            DeliveryIntent::Reply(parent) => Some(parent.message.clone()),
            _ => None,
        };
        Turn {
            order: 0,
            thread: item.thread().clone(),
            message: item.message().clone(),
            speaker: Speaker::from_origin(item.origin()),
            principal: matches!(item.origin(), Origin::Peer { .. })
                .then(|| item.origin().principal().key()),
            peer: self.peer.clone(),
            mode: item.mode(),
            receipt,
            body: item.body().to_owned(),
            seen_ms: now,
            asks_you: None,
            in_reply_to: intent_reply,
        }
    }

    /// Apply what a read of this thread's scope returned. A reset replaces the view; events
    /// extend it. Events at or before what the view already holds are ignored (no
    /// double count), so replaying an overlapping page is harmless. A refused read changes
    /// nothing.
    pub fn apply(&mut self, result: WatchResult, now_ms: u64) -> Applied {
        match result {
            WatchResult::Refused(reason) => Applied::Refused(reason),
            WatchResult::Reset { snapshot, next } => {
                self.apply_reset(&snapshot, now_ms);
                self.cursor = Some(next);
                Applied::Reset {
                    omitted: snapshot.omitted,
                }
            }
            WatchResult::Events { events, next } => {
                let floor = self.cursor.as_ref().map_or(0, |cursor| cursor.seq);
                let fresh: Vec<&ConversationEvent> =
                    events.iter().filter(|event| event.seq > floor).collect();
                let count = fresh.len();
                for event in fresh {
                    self.apply_event(event, now_ms);
                }
                self.cursor = Some(next);
                Applied::Events(count)
            }
        }
    }

    fn apply_reset(&mut self, snapshot: &Snapshot, now_ms: u64) {
        // Inbound items come from the snapshot; this process's own sends are kept (their
        // bodies exist nowhere else) and re-joined to the attempt milestones.
        let own: Vec<Turn> = self
            .turns
            .iter()
            .filter(|turn| !matches!(turn.speaker, Speaker::Peer(_)))
            .cloned()
            .collect();
        // A peer turn this view already showed keeps the moment it was first seen, so its age
        // is its own and a periodic re-read does not make it new again.
        let known: BTreeMap<MessageId, u64> = self
            .turns
            .iter()
            .filter(|turn| matches!(turn.speaker, Speaker::Peer(_)))
            .map(|turn| (turn.message.clone(), turn.seen_ms))
            .collect();
        self.turns.clear();
        self.dropped_from_view = 0;
        self.omitted = snapshot.omitted;
        self.asks.clear();
        for held in &snapshot.items {
            let mut turn = self.turn_from_item(&held.item, Some(held.receipt.clone()), now_ms);
            if let Some(seen) = known.get(&turn.message) {
                turn.seen_ms = *seen;
            }
            if known.is_empty() || !known.contains_key(&turn.message) {
                self.last_heard_ms = Some(now_ms);
            }
            self.push(turn);
        }
        for turn in own {
            let order = self.next_order;
            self.next_order += 1;
            self.turns.push(Turn { order, ..turn });
        }
        for attempt in &snapshot.attempts {
            self.note_attempt(&attempt.message, attempt.receipt.clone());
        }
    }

    fn apply_event(&mut self, event: &ConversationEvent, now_ms: u64) {
        match &event.kind {
            EventKind::Arrived(item) => {
                let arrived = Self::turn_key(item);
                if self.turns.iter().any(|turn| Self::is_item(turn, &arrived)) {
                    return;
                }
                let turn = self.turn_from_item(item, None, now_ms);
                self.push(turn);
                self.last_heard_ms = Some(now_ms);
            }
            EventKind::Item { key, receipt } => {
                if let Some(turn) = self.turns.iter_mut().find(|turn| Self::is_item(turn, key)) {
                    turn.receipt = Some(receipt.clone());
                }
            }
            EventKind::Attempt {
                message, receipt, ..
            } => self.note_attempt(message, receipt.clone()),
        }
    }

    fn turn_key(item: &ConversationItem) -> ItemKey {
        ItemKey {
            principal: item.origin().principal().key(),
            message: item.message().clone(),
        }
    }

    /// Whether `turn` is the peer item `key` names (sender and id).
    fn is_item(turn: &Turn, key: &ItemKey) -> bool {
        matches!(turn.speaker, Speaker::Peer(_))
            && turn.message == key.message
            && turn.principal.as_ref() == Some(&key.principal)
    }

    fn note_attempt(&mut self, message: &MessageId, receipt: DeliveryReceipt) {
        if let Some(turn) = self
            .turns
            .iter_mut()
            .find(|turn| turn.message == *message && !matches!(turn.speaker, Speaker::Peer(_)))
        {
            turn.receipt = Some(receipt);
        }
    }

    /// The label of this host's own agent in `<host> agent` turns, as the daemon names it.
    pub fn set_host(&mut self, host: &str) {
        if self.host != host {
            host.clone_into(&mut self.host);
        }
    }

    /// What the sender's own record now says about a message this view composed.
    pub fn note_receipt(&mut self, message: &MessageId, receipt: DeliveryReceipt) {
        self.note_attempt(message, receipt);
    }

    /// The operator (or this host's agent) composed and handed over a message. Its body is
    /// kept here because the sender's own record is body-free; its receipts arrive as
    /// attempt milestones.
    pub fn note_sent(
        &mut self,
        thread: &ThreadId,
        message: &MessageId,
        author: LocalAuthor,
        mode: DeliveryMode,
        body: &str,
        in_reply_to: Option<MessageId>,
        now_ms: u64,
    ) {
        if self.sent.contains_key(message) {
            return;
        }
        self.sent.insert(message.clone(), thread.clone());
        let speaker = match author {
            LocalAuthor::Writer => Speaker::You,
            LocalAuthor::Agent => Speaker::HqAgent(self.host.clone()),
            LocalAuthor::OwnedChild(child) => Speaker::OwnedChild(child),
        };
        self.push(Turn {
            order: 0,
            thread: thread.clone(),
            message: message.clone(),
            speaker,
            principal: None,
            peer: self.peer.clone(),
            mode,
            receipt: None,
            body: body.to_owned(),
            seen_ms: now_ms,
            asks_you: None,
            in_reply_to,
        });
    }

    /// The asks this side still owes a reply to, as the host's mailbox reports them.
    /// A turn is marked `asks you` only while its ask is open; a reply settles only the
    /// ask it names.
    pub fn set_open_asks(&mut self, asks: Vec<(AskHandle, AskAddressee)>, now_ms: u64) {
        let open: BTreeMap<&MessageId, AskAddressee> = asks
            .iter()
            .map(|(handle, addressee)| (&handle.message, *addressee))
            .collect();
        for turn in &mut self.turns {
            turn.asks_you = match &turn.speaker {
                Speaker::Peer(_) => open.get(&turn.message).copied(),
                _ => None,
            };
        }
        self.asks = asks
            .into_iter()
            .map(|(handle, addressee)| {
                let seen_ms = self
                    .turns
                    .iter()
                    .find(|turn| turn.message == handle.message)
                    .map_or(now_ms, |turn| turn.seen_ms);
                OpenAsk {
                    handle,
                    addressee,
                    seen_ms,
                }
            })
            .collect();
    }

    /// The reply target `Enter` on an `asks you` turn selects, by the turn's message.
    #[must_use]
    pub fn ask_of(&self, message: &MessageId) -> Option<&OpenAsk> {
        self.asks.iter().find(|ask| &ask.handle.message == message)
    }
}

// ---- words ---------------------------------------------------------------------------------

/// The one place a receipt becomes words (CC-6; AC7's wording). It states only what the
/// receipt proves: `unknown` names the last confirmed milestone and offers no resend.
#[must_use]
pub fn receipt_words(receipt: &DeliveryReceipt) -> String {
    match receipt {
        DeliveryReceipt::Queued => "queued".to_owned(),
        DeliveryReceipt::Held(reason) => format!("held: {}", held_words(reason)),
        DeliveryReceipt::Admitted => "admitted".to_owned(),
        DeliveryReceipt::Answered(_) => "answered".to_owned(),
        DeliveryReceipt::Refused(reason) => format!("refused: {}", refusal_words(*reason)),
        DeliveryReceipt::NotSent(reason) => format!("not sent: {}", not_sent_words(*reason)),
        DeliveryReceipt::Unknown(last) => format!("unknown({})", milestone_word(*last)),
    }
}

/// The sentence under an `unknown` turn: no resend, ever.
pub const UNKNOWN_SENTENCE: &str = "unknown: may have reached srv. Do not resend blindly.";

fn milestone_word(last: LastConfirmed) -> &'static str {
    match last {
        LastConfirmed::Nothing => "nothing confirmed",
        LastConfirmed::Queued => "queued",
        LastConfirmed::Held => "held",
        LastConfirmed::Admitted => "admitted",
    }
}

fn held_words(reason: &HeldReason) -> String {
    match reason {
        HeldReason::UnsolicitedDefault => "sent on its own, waits for the operator".to_owned(),
        HeldReason::ExplicitHold => "hold mode, waits for the operator".to_owned(),
        HeldReason::WakeLimit {
            scope,
            limit,
            window_secs,
        } => {
            let who = match scope {
                QuotaScope::Peer => "",
                QuotaScope::Session => "session ",
            };
            format!("wake limit {who}{limit} per {window_secs} s")
        }
        HeldReason::ColdStart => "starting up, waits for the operator".to_owned(),
    }
}

fn refusal_words(reason: RefusalReason) -> &'static str {
    match reason {
        RefusalReason::ConsentDeclined => "declined by the receiving operator",
        RefusalReason::StaleIncarnation => "that session no longer exists",
        RefusalReason::Expired => "expired before it was taken",
        RefusalReason::ConflictingReuse => "message id reused with other content",
        RefusalReason::InterruptNotPermitted => "interrupt is not permitted for this peer",
        RefusalReason::StaleStep => "the step it named was gone",
        RefusalReason::UnknownParent => "no such ask",
        RefusalReason::ForeignParent => "not an ask of this peer",
        RefusalReason::ParentReserved => "another reply to that ask is waiting",
        RefusalReason::ParentConsumed => "that ask was already answered",
        RefusalReason::MailboxFull => "mailbox full",
        RefusalReason::Dropped => "dropped, mailbox full",
        RefusalReason::WriterDiscarded => "discarded by the receiving operator",
        RefusalReason::Revoked => "pairing revoked",
        RefusalReason::ProviderRefused => "the provider refused the request",
        RefusalReason::NotDispatched => "never reached a model",
        RefusalReason::NotAdmitted => "not admitted",
        RefusalReason::GroupRetired => "its group was retired before admission",
    }
}

fn not_sent_words(reason: NotSentReason) -> &'static str {
    match reason {
        NotSentReason::StoreUnavailable => "the send record cannot be written",
        NotSentReason::StoreFull => "the send record is full",
        NotSentReason::NotAuthorized => "no permission to send to this peer",
        NotSentReason::Preflight => "nothing could be written",
    }
}

/// `3s`, `14m`, `2h`: age words for the Stage line and the thread.
#[must_use]
pub fn age_words(elapsed_ms: u64) -> String {
    let secs = elapsed_ms / 1_000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3_599 => format!("{}m", secs / 60),
        _ => format!("{}h", secs / 3_600),
    }
}

/// The Stage's one-line receipt for a send: `-> srv [steer] queued 3s`. A fact about
/// delivery, not a transcript turn; it ends at `answered`, `refused`, `not sent` or
/// `unknown`. The state is its headline word only (`held`, not `held: unsolicited messages
/// wait ...`): the status row is narrow and clips on the right, so a long reason would push
/// the state and the age out of sight; the thread carries the reason.
#[must_use]
pub fn stage_line(
    peer: &str,
    mode: DeliveryMode,
    receipt: Option<&DeliveryReceipt>,
    age_ms: u64,
) -> String {
    let state = match receipt {
        None => "sending".to_owned(),
        Some(DeliveryReceipt::Held(_)) => "held".to_owned(),
        Some(DeliveryReceipt::Refused(_)) => "refused".to_owned(),
        Some(DeliveryReceipt::NotSent(_)) => "not sent".to_owned(),
        Some(other) => receipt_words(other),
    };
    format!(
        "-> {peer} [{}] {state} {}",
        mode_word(mode),
        age_words(age_ms)
    )
}

#[must_use]
pub fn mode_word(mode: DeliveryMode) -> &'static str {
    match mode {
        DeliveryMode::Steer => "steer",
        DeliveryMode::Queue => "queue",
        DeliveryMode::Interrupt => "interrupt",
        DeliveryMode::Hold => "hold",
    }
}

/// The Delivery row's explanation. It always ends in `(<peer>'s policy decides)`; when the
/// peer is idle the modes collapse, except `hold`, which still waits for release.
#[must_use]
pub fn delivery_caveat(peer: &str, mode: DeliveryMode, peer_idle: bool) -> String {
    let text = match mode {
        // Gated in this build (RR-263-36): refused whether the peer is busy or idle.
        DeliveryMode::Interrupt => {
            format!("{peer} refuses it: no peer can stop a step in this build")
        }
        DeliveryMode::Steer | DeliveryMode::Queue if peer_idle => {
            format!("{peer} is idle: eligible messages start at once; hold still waits for release")
        }
        DeliveryMode::Steer => format!("joins {peer}'s current work at its next step"),
        DeliveryMode::Queue => format!("waits until {peer}'s whole current turn ends"),
        DeliveryMode::Hold => format!("waits for {peer}'s operator to release it"),
    };
    format!("{text} ({peer}'s policy decides)")
}

// ---- compose -------------------------------------------------------------------------------

/// Which field of the compose area has the keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Reply,
    Delivery,
}

/// Whether this tab may send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lease {
    Writer,
    /// An observer, or a writer whose lease was lost: the field is read-only.
    Observer,
}

/// The sentence shown when the lease is gone; the draft stays.
pub const READ_ONLY_SENTENCE: &str = "Read-only: writer permission lost. Draft retained.";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Draft {
    text: String,
    mode: DeliveryMode,
    /// The ask a reply answers; typed, never inferred from the text.
    reply_to: Option<AskHandle>,
    /// Bumped by every edit, so a failed send can tell whether the operator kept typing.
    edits: u64,
}

impl Draft {
    fn fresh() -> Self {
        Self {
            text: String::new(),
            mode: DeliveryMode::Steer,
            reply_to: None,
            edits: 0,
        }
    }
}

/// What `send` asks the host to do. Pure data: nothing has been written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendPlan {
    pub peer: String,
    pub mode: DeliveryMode,
    pub body: String,
    /// `Some` only for a reply to a selected ask.
    pub reply_to: Option<AskHandle>,
    /// Identifies this attempt to [`Compose::finish_send`].
    pub token: u64,
}

/// Why a send was not planned. None of these wrote anything.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposeRefusal {
    /// The tab is an observer (or lost its lease).
    ReadOnly,
    /// Nothing but whitespace.
    Empty,
    TooLong,
    /// No peer is open.
    NoPeer,
    /// The ask the reply named is no longer open.
    AskGone,
}

impl ComposeRefusal {
    #[must_use]
    pub fn words(&self) -> &'static str {
        match self {
            Self::ReadOnly => READ_ONLY_SENTENCE,
            Self::Empty => "Type a message first.",
            Self::TooLong => "That message is too long.",
            Self::NoPeer => "Open a peer's conversation first.",
            Self::AskGone => "That ask is no longer waiting for a reply.",
        }
    }
}

/// What the host reports after carrying out a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendResult {
    /// The send was handed over: the receipt line takes it from here.
    Handed,
    /// Nothing was sent (a refusal, a lost lease): the text comes back.
    Refused,
}

/// All drafts, the Delivery row and the lease. The shared Stage composer is not part of it
/// and is never touched.
#[derive(Clone, Debug)]
pub struct Compose {
    drafts: BTreeMap<String, Draft>,
    active: Option<String>,
    field: Field,
    lease: Lease,
    next_token: u64,
    /// plan token -> what was taken out of the field, kept until the host reports back
    in_flight: BTreeMap<u64, InFlight>,
}

/// A planned send whose outcome the host has not reported yet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InFlight {
    peer: String,
    /// The draft's edit count when the text was taken.
    edits: u64,
    body: String,
    reply_to: Option<AskHandle>,
}

/// Plans awaiting a host report; the oldest is forgotten past this (its text stays with
/// the host, which carried it out or not).
const MAX_IN_FLIGHT: usize = 8;

impl Default for Compose {
    fn default() -> Self {
        Self::new(Lease::Writer)
    }
}

impl Compose {
    #[must_use]
    pub fn new(lease: Lease) -> Self {
        Self {
            drafts: BTreeMap::new(),
            active: None,
            field: Field::Reply,
            lease,
            next_token: 1,
            in_flight: BTreeMap::new(),
        }
    }

    fn draft_mut(&mut self) -> Option<&mut Draft> {
        let peer = self.active.clone()?;
        Some(self.drafts.entry(peer).or_insert_with(Draft::fresh))
    }

    #[must_use]
    pub fn active_peer(&self) -> Option<&str> {
        self.active.as_deref()
    }

    #[must_use]
    pub fn field(&self) -> Field {
        self.field
    }

    #[must_use]
    pub fn lease(&self) -> Lease {
        self.lease
    }

    /// The draft of `peer` (empty when there is none).
    #[must_use]
    pub fn text(&self, peer: &str) -> &str {
        self.drafts
            .get(peer)
            .map_or("", |draft| draft.text.as_str())
    }

    /// The Delivery selection of the active peer (default steer).
    #[must_use]
    pub fn mode(&self) -> DeliveryMode {
        self.active
            .as_ref()
            .and_then(|peer| self.drafts.get(peer))
            .map_or(DeliveryMode::Steer, |draft| draft.mode)
    }

    #[must_use]
    pub fn reply_target(&self) -> Option<&AskHandle> {
        self.active
            .as_ref()
            .and_then(|peer| self.drafts.get(peer))
            .and_then(|draft| draft.reply_to.as_ref())
    }

    /// Open `peer`'s conversation. The previous peer's draft is parked untouched; this peer's
    /// own draft (and Delivery choice) comes back as it was left. Focus starts in the reply
    /// field. Returns whether a draft had to be refused a slot (too many parked peers).
    pub fn switch_peer(&mut self, peer: &str) -> bool {
        if !self.drafts.contains_key(peer) && self.drafts.len() >= MAX_PARKED_DRAFTS {
            // Parked drafts that hold no text are free to drop; the rest are the operator's.
            let empty: Vec<String> = self
                .drafts
                .iter()
                .filter(|(name, draft)| {
                    draft.text.is_empty() && Some(name.as_str()) != self.active.as_deref()
                })
                .map(|(name, _)| name.clone())
                .collect();
            if empty.is_empty() {
                return false;
            }
            for name in empty {
                self.drafts.remove(&name);
            }
        }
        self.drafts
            .entry(peer.to_owned())
            .or_insert_with(Draft::fresh);
        self.active = Some(peer.to_owned());
        self.field = Field::Reply;
        true
    }

    /// `Esc`: park the draft and return to reading. Nothing is cleared.
    pub fn park(&mut self) {
        self.field = Field::Reply;
        self.active = None;
    }

    /// The lease changed (a writer lost it, an observer was promoted). The draft is kept
    /// either way.
    pub fn set_lease(&mut self, lease: Lease) {
        self.lease = lease;
    }

    /// `Tab`: move between Reply and Delivery.
    pub fn toggle_field(&mut self) {
        self.field = match self.field {
            Field::Reply => Field::Delivery,
            Field::Delivery => Field::Reply,
        };
    }

    /// `Left`/`Right` on the Delivery row (wraps); no effect elsewhere or read-only.
    pub fn choose(&mut self, forward: bool) {
        if self.field != Field::Delivery || self.lease != Lease::Writer {
            return;
        }
        const ORDER: [DeliveryMode; 4] = [
            DeliveryMode::Steer,
            DeliveryMode::Queue,
            DeliveryMode::Interrupt,
            DeliveryMode::Hold,
        ];
        if let Some(draft) = self.draft_mut() {
            let at = ORDER
                .iter()
                .position(|mode| *mode == draft.mode)
                .unwrap_or(0);
            let next = if forward {
                (at + 1) % ORDER.len()
            } else {
                (at + ORDER.len() - 1) % ORDER.len()
            };
            draft.mode = ORDER[next];
        }
    }

    /// Printable text typed into the Reply field. Read-only tabs and the Delivery row take
    /// none; text is never a command. Returns whether it was taken.
    pub fn type_text(&mut self, text: &str) -> bool {
        if self.field != Field::Reply || self.lease != Lease::Writer {
            return false;
        }
        let Some(draft) = self.draft_mut() else {
            return false;
        };
        if draft.text.len().saturating_add(text.len()) > MAX_DRAFT_BYTES {
            return false;
        }
        draft.text.push_str(text);
        draft.edits += 1;
        true
    }

    /// `Enter` is a newline, never a send (RU-19: send is `^X Enter`).
    pub fn newline(&mut self) -> bool {
        self.type_text("\n")
    }

    /// Delete the last character.
    pub fn backspace(&mut self) -> bool {
        if self.field != Field::Reply || self.lease != Lease::Writer {
            return false;
        }
        let Some(draft) = self.draft_mut() else {
            return false;
        };
        if draft.text.pop().is_some() {
            draft.edits += 1;
            true
        } else {
            false
        }
    }

    /// `Enter` on an `asks you` turn: the reply field now answers exactly that ask and takes
    /// focus. Only an ask that is still open can be selected.
    pub fn select_ask(&mut self, model: &ThreadModel, message: &MessageId) -> bool {
        let Some(ask) = model.ask_of(message) else {
            return false;
        };
        let handle = ask.handle.clone();
        if self.active.as_deref() != Some(model.peer()) {
            self.switch_peer(model.peer());
        }
        if let Some(draft) = self.draft_mut() {
            draft.reply_to = Some(handle);
        }
        self.field = Field::Reply;
        true
    }

    /// The label above the Reply field: it names the ask a reply settles.
    #[must_use]
    pub fn reply_label(&self, model: &ThreadModel) -> String {
        match self.reply_target() {
            Some(handle) => {
                let when = model
                    .ask_of(&handle.message)
                    .and_then(|ask| {
                        model
                            .turns()
                            .iter()
                            .find(|turn| turn.message == ask.handle.message)
                            .map(|turn| turn.seen_ms)
                    })
                    .map_or_else(|| handle.message.as_str().to_owned(), clock_words);
                format!("Reply to the ask from {when}:")
            }
            None => "Reply:".to_owned(),
        }
    }

    /// `^X Enter`: plan one send. The text is taken out of the field *now* (so a second
    /// press sends nothing) and comes back only through [`Self::finish_send`].
    ///
    /// # Errors
    /// A read-only tab, an empty or oversize draft, no open peer, or a reply whose ask is no
    /// longer open: nothing is planned and the draft is untouched.
    pub fn send(&mut self, model: &ThreadModel) -> Result<SendPlan, ComposeRefusal> {
        if self.lease != Lease::Writer {
            return Err(ComposeRefusal::ReadOnly);
        }
        let Some(peer) = self.active.clone() else {
            return Err(ComposeRefusal::NoPeer);
        };
        let draft = self.drafts.entry(peer.clone()).or_insert_with(Draft::fresh);
        if draft.text.trim().is_empty() {
            return Err(ComposeRefusal::Empty);
        }
        if draft.text.len() > MAX_DRAFT_BYTES {
            return Err(ComposeRefusal::TooLong);
        }
        if let Some(handle) = &draft.reply_to
            && model.ask_of(&handle.message).is_none()
        {
            return Err(ComposeRefusal::AskGone);
        }
        let token = self.next_token;
        self.next_token += 1;
        let body = std::mem::take(&mut draft.text);
        let reply_to = draft.reply_to.take();
        let plan = SendPlan {
            peer: peer.clone(),
            mode: draft.mode,
            body: body.clone(),
            reply_to: reply_to.clone(),
            token,
        };
        let edits = draft.edits;
        self.in_flight.insert(
            token,
            InFlight {
                peer,
                edits,
                body,
                reply_to,
            },
        );
        while self.in_flight.len() > MAX_IN_FLIGHT {
            self.in_flight.pop_first();
        }
        Ok(plan)
    }

    /// The host carried the plan out. A refused send gives the text back, and only if the
    /// operator has typed nothing since: a newer edit is never overwritten. (The reply target
    /// goes back with it, again only into an untouched draft.) A handed-over send is
    /// settled by receipts, not here.
    pub fn finish_send(&mut self, token: u64, result: &SendResult) {
        let Some(sent) = self.in_flight.remove(&token) else {
            return;
        };
        if *result == SendResult::Handed {
            return;
        }
        let draft = self.drafts.entry(sent.peer).or_insert_with(Draft::fresh);
        if draft.edits == sent.edits && draft.text.is_empty() {
            draft.text = sent.body;
            draft.edits += 1;
            if draft.reply_to.is_none() {
                draft.reply_to = sent.reply_to;
            }
        }
    }

    /// The peers that hold a non-empty parked draft, for a quiet indicator in the roster.
    #[must_use]
    pub fn peers_with_drafts(&self) -> BTreeSet<&str> {
        self.drafts
            .iter()
            .filter(|(_, draft)| !draft.text.is_empty())
            .map(|(peer, _)| peer.as_str())
            .collect()
    }
}

/// `HH:MM:SS` of a host-clock millisecond stamp (the stamp is the view's own clock, so the
/// words are only an ordering aid within one session).
fn clock_words(ms: u64) -> String {
    let secs = ms / 1_000;
    format!(
        "{:02}:{:02}:{:02}",
        (secs / 3_600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests;
