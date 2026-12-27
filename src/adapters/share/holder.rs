//! The holder's side of a guest link (Story 26.4, ADR-26-4-01 §2 and §5): what the host that
//! claimed a link keeps of it and decides about each frame the issuer sends.
//!
//! A [`Holder`] does no I/O. It is told what happened (a reply, a frame, a break, the time)
//! and answers with a [`Step`]: the events the reader shows next and at most one operation to
//! send. The host owns the transport, the clock and the writer lease; the holder owns the
//! rules:
//!
//! - **One proof per writer.** The holder proof is drawn when the reader is opened by the
//!   writer's connection and goes nowhere else; the link's secret leaves with the claim.
//! - **Credit is the cursor.** The stream is one numbered run of items: the snapshot's chunks,
//!   then the live entries. The holder asks for item `n` by pulling with a cursor of `n` items
//!   held, and sends one pull for each item it takes, so there is one item in flight. A repeat
//!   of an item it has, or an item from beyond the next, is dropped and creates no credit.
//! - **The first load has a deadline.** [`FIRST_LOAD_DEADLINE`] after an attempt began, on the
//!   attempt's own clock, a first load that is not complete fails with its cause. Nothing a
//!   trickle of chunks does moves it.
//! - **Bounds.** The assembled first load is at most `MAX_SNAPSHOT_BYTES`; an open live row
//!   grows to [`MAX_OPEN_ROW_BYTES`]; the tools it remembers to name are [`MAX_KNOWN_TOOLS`].
//! - **A break is not an end.** A lost connection is `Disconnected` (or, during the first
//!   load, a retry inside its deadline); only the issuer's `End` or the person's own close
//!   ends a reader.
//!
//! The rows it hands the reader are the projection's, converted: a row is prose and a tool's
//! name, never an input or a result.

use std::collections::VecDeque;
use std::time::Duration;

use super::clock::Tick;
use super::grant::Role;
use super::link::{HolderProof, LinkId, LinkSecret, ShareLink};
use super::projection::{PeerDelta, PeerRow, decode_delta, decode_snapshot};
use super::wire::{
    ChunkBody, ClaimBody, CountsBody, Cursor, DecideBody, Decision, DeltaBody, EndBody, EndReason,
    GrantFacts, MAX_SNAPSHOT_BYTES, OfferBody, OfferKind, PullBody, ResumeBody, RevokeBody,
    ShareOp, ShareRefusal, StopBody, TurnBody, WithdrawBody,
};
use crate::adapters::daemon::protocol::{
    GuestDecisionRef, ReaderEvent, ReaderOffer, ReaderRow, ReaderState, ReaderTool,
};
use crate::domain::models::PeerId;

/// How long a first load may take, from the start of the attempt that asked for it.
pub const FIRST_LOAD_DEADLINE: Duration = Duration::from_secs(20);
/// The longest wait between two attempts to reach the issuer again.
pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(30);
/// How often a live reader asks for the next entry again, so that a break nobody was talking
/// across is found within this and the send's own wait, not at the next entry.
pub const KEEPALIVE: Duration = Duration::from_secs(15);
/// Bytes of the one live row that words are still being added to.
pub const MAX_OPEN_ROW_BYTES: usize = 64 * 1024;
/// Tool rows remembered so that their ending can be named.
pub const MAX_KNOWN_TOOLS: usize = 256;

const NO_CLOCK: &str = "This host's clock cannot be read, so a first load cannot be timed.";

/// Where the reader stands.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    /// Waiting for the issuer's first answer.
    Connecting,
    /// The issuer accepted; the first load is arriving.
    Loading,
    Live,
    /// The connection broke after the first load; the rows already shown stay.
    Disconnected,
    Failed(String),
    Ended(EndReason),
    /// The person closed it.
    Closed,
}

/// What one input to the holder made: the events to show and the one operation to send.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Step {
    pub events: Vec<ReaderEvent>,
    pub send: Option<ShareOp>,
}

impl Step {
    fn state(state: ReaderState) -> Self {
        Self {
            events: vec![ReaderEvent::State(state)],
            send: None,
        }
    }
}

/// The operation a reply answers: the holder decides what each reply means from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    Claim,
    Resume,
    Pull,
    Revoke,
}

/// Why a stop is not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopRefused {
    /// The link grants no control.
    ViewOnly,
    /// The reader is not following the session now.
    Detached,
    /// That is not the turn the issuer last said is running.
    Finished,
}

impl StopRefused {
    /// The sentence a person reads.
    #[must_use]
    pub fn words(self) -> &'static str {
        match self {
            Self::ViewOnly => "This is a view-only link. Ask srv's operator for a control link.",
            Self::Detached => "The reader is not following the session right now.",
            Self::Finished => "That turn is no longer running. Nothing was stopped.",
        }
    }
}

/// Why an answer to an offered dialog is not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecideRefused {
    /// The link grants no deciding: not control, or without the dialogs option.
    NotGranted,
    /// The reader is not following the session now.
    Detached,
    /// That dialog is not open here: decided, withdrawn, or never offered.
    Closed,
    /// The answer is not one this dialog takes.
    NotOffered,
}

impl DecideRefused {
    /// The sentence a person reads.
    #[must_use]
    pub fn words(self) -> &'static str {
        match self {
            Self::NotGranted => "This link does not let you decide dialogs.",
            Self::Detached => "The reader is not following the session right now.",
            Self::Closed => "That dialog is no longer open. Nothing was decided.",
            Self::NotOffered => "That is not an answer this dialog offers. Nothing was decided.",
        }
    }
}

/// The event that shows one open offer.
fn offer_event(body: &OfferBody) -> ReaderEvent {
    ReaderEvent::Offer(ReaderOffer {
        decision: GuestDecisionRef {
            request_id: body.request.clone(),
            offer_id: body.offer.clone(),
        },
        kind: body.kind,
        text: body.text.clone(),
        choices: body.choices.clone(),
    })
}

/// Offers one holder keeps open at once (the issuer offers no more than this to a link).
const MAX_OPEN_OFFERS: usize = 16;

/// An open live text row.
struct OpenRow {
    speaker: String,
    id: String,
    text: String,
}

/// The state of one open reader of a link.
pub struct Holder {
    link: LinkId,
    issuer: PeerId,
    proof: HolderProof,
    /// Held until the claim is written; never again.
    secret: Option<LinkSecret>,
    phase: Phase,
    /// When the attempt now running began.
    started: Tick,
    /// What a first load failing says when its deadline arrives.
    cause: &'static str,
    /// The connection generation the issuer last granted.
    generation: u64,
    facts: Option<GrantFacts>,
    /// The snapshot being assembled or followed (0: none yet).
    snapshot: u64,
    loaded: Vec<u8>,
    /// Items held contiguously: the chunks of the snapshot, then the live entries.
    items: u64,
    chunks: u64,
    last_delta: Option<u64>,
    /// The cursor of the last pull sent, so a repeat is not a second credit.
    pulled: Option<Cursor>,
    /// The newest connection generation this holder has offered, answered or not: a resume
    /// whose answer was lost must not be offered again under the same number.
    offered: u64,
    /// A new snapshot began for a reader that had loaded one: its deadline starts afresh at the
    /// next tick.
    reloading: bool,
    /// When the live reader last asked (or first looked) for the next entry.
    probed: Option<Tick>,
    /// A claim or a resume has been produced and not yet answered.
    awaiting: bool,
    /// Another attempt is owed at `retry_at`.
    redo: bool,
    retry_at: Option<Tick>,
    failures: u32,
    open_row: Option<OpenRow>,
    tools: VecDeque<(String, String)>,
    /// The turn the issuer last said the watched agent is running.
    turn: Option<u64>,
    /// The dialogs offered to this holder and not yet decided or withdrawn, as offered.
    offers: Vec<OfferBody>,
}

impl std::fmt::Debug for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Holder")
            .field("link", &self.link)
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

/// Why a reader cannot be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NoClock;

impl std::fmt::Display for NoClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(NO_CLOCK)
    }
}

impl Holder {
    /// A reader for `link`, with a fresh proof, whose first attempt begins at `now`.
    ///
    /// # Errors
    /// [`NoClock`] when `now` is not a real reading: no deadline could be kept.
    pub fn open(link: &ShareLink, now: Tick) -> Result<Self, NoClock> {
        if !now.is_readable() {
            return Err(NoClock);
        }
        Ok(Self {
            link: link.link(),
            issuer: link.origin().clone(),
            proof: HolderProof::random(),
            secret: Some(link.secret().clone()),
            phase: Phase::Connecting,
            started: now,
            cause: "srv did not answer.",
            generation: 0,
            facts: None,
            snapshot: 0,
            loaded: Vec::new(),
            items: 0,
            chunks: 0,
            last_delta: None,
            pulled: None,
            probed: None,
            offered: 0,
            reloading: false,
            awaiting: false,
            redo: false,
            retry_at: None,
            failures: 0,
            open_row: None,
            tools: VecDeque::new(),
            turn: None,
            offers: Vec::new(),
        })
    }

    /// The host that issued the link: the only one whose frames this holder takes.
    #[must_use]
    pub fn issuer(&self) -> &PeerId {
        &self.issuer
    }

    #[must_use]
    pub fn link(&self) -> LinkId {
        self.link
    }

    /// What the claim granted, once it has.
    #[must_use]
    pub fn facts(&self) -> Option<GrantFacts> {
        self.facts
    }

    /// Whether this reader is over for good (ended by the issuer, closed, failed).
    #[must_use]
    pub fn is_over(&self) -> bool {
        matches!(self.phase, Phase::Ended(_) | Phase::Closed)
    }

    /// Whether the issuer is serving this reader now (loading or live), the only time what
    /// the reader sends can reach anything.
    #[must_use]
    pub fn is_following(&self) -> bool {
        matches!(self.phase, Phase::Loading | Phase::Live)
    }

    /// What the reader shows now.
    #[must_use]
    pub fn state(&self, now: Tick) -> ReaderState {
        match &self.phase {
            Phase::Connecting => ReaderState::Connecting {
                waited_ms: self.waited_ms(now),
            },
            Phase::Loading => ReaderState::Loading {
                received: self.loaded.len() as u64,
            },
            Phase::Live => ReaderState::Live,
            Phase::Disconnected => ReaderState::Disconnected,
            Phase::Failed(cause) => ReaderState::Failed {
                cause: cause.clone(),
            },
            Phase::Ended(why) => ReaderState::Ended { why: *why },
            Phase::Closed => ReaderState::Ended {
                why: EndReason::LinkRevoked,
            },
        }
    }

    fn waited_ms(&self, now: Tick) -> u64 {
        self.started.until(now).map_or(0, |waited| {
            u64::try_from(waited.as_millis()).unwrap_or(u64::MAX)
        })
    }

    fn pull_op(&mut self) -> ShareOp {
        let cursor = self.cursor();
        self.pulled = Some(cursor);
        ShareOp::Pull(PullBody {
            link: self.link,
            proof: self.proof.clone(),
            generation: self.generation,
            cursor,
        })
    }

    fn cursor(&self) -> Cursor {
        Cursor {
            snapshot: self.snapshot,
            seq: self.items,
        }
    }

    /// The claim to send, once: it carries the secret, which this holder then forgets. A
    /// claim whose answer is lost is recovered by [`Self::resume`], by proof.
    pub fn claim(&mut self, now: Tick) -> Option<ShareOp> {
        let secret = self.secret.take()?;
        self.started = now;
        self.awaiting = true;
        Some(ShareOp::Claim(ClaimBody {
            link: self.link,
            secret,
            proof: self.proof.clone(),
        }))
    }

    /// Begin another attempt over a new connection: the same proof, a newer generation, and the
    /// cursor of what is already held. `None` when the reader is over.
    pub fn resume(&mut self) -> Option<ShareOp> {
        if self.is_over() || self.secret.is_some() || self.awaiting {
            return None;
        }
        self.begin_attempt();
        Some(ShareOp::Resume(ResumeBody {
            link: self.link,
            proof: self.proof.clone(),
            generation: self.next_generation(),
            cursor: self.cursor(),
        }))
    }

    /// After a failed first load: start again from a new snapshot, over a new connection.
    pub fn retry(&mut self, now: Tick) -> Option<ShareOp> {
        if !matches!(self.phase, Phase::Failed(_)) || self.secret.is_some() {
            return None;
        }
        self.discard_load();
        self.begin_attempt();
        self.started = now;
        self.phase = Phase::Connecting;
        Some(ShareOp::Resume(ResumeBody {
            link: self.link,
            proof: self.proof.clone(),
            generation: self.next_generation(),
            cursor: self.cursor(),
        }))
    }

    /// The generation to offer next: above everything offered or granted so far.
    fn next_generation(&mut self) -> u64 {
        self.offered = self.offered.max(self.generation).saturating_add(1);
        self.offered
    }

    /// Another connection for the same load. The deadline is the first attempt's: only a
    /// claim or a person's retry moves it.
    fn begin_attempt(&mut self) {
        self.awaiting = true;
        self.redo = false;
        self.retry_at = None;
        self.pulled = None;
    }

    fn discard_load(&mut self) {
        self.snapshot = 0;
        self.loaded.clear();
        self.items = 0;
        self.chunks = 0;
        self.last_delta = None;
        self.open_row = None;
    }

    /// The issuer answered a claim or a resume with what it granted: the load goes on from
    /// this holder's cursor.
    pub fn granted(&mut self, facts: GrantFacts) -> Step {
        if self.is_over() {
            return Step::default();
        }
        self.awaiting = false;
        self.cause = "The first load did not finish.";
        self.facts = Some(facts);
        self.generation = facts.generation;
        self.failures = 0;
        let live = self.chunks > 0 && self.items >= self.chunks;
        self.phase = if live { Phase::Live } else { Phase::Loading };
        // What the link grants is said before anything else the reader shows.
        let mut step = Step {
            events: vec![ReaderEvent::Granted {
                role: facts.role,
                dialogs: facts.dialogs,
            }],
            send: None,
        };
        if self.turn.is_some() {
            step.events.push(ReaderEvent::Turn {
                generation: self.turn,
            });
        }
        step.events.push(ReaderEvent::State(match self.phase {
            Phase::Live => ReaderState::Live,
            _ => ReaderState::Loading {
                received: self.loaded.len() as u64,
            },
        }));
        // A resumed reader shows again the dialogs that are still open: the issuer offered
        // them once, and a break took the cards away.
        step.events.extend(self.offers.iter().map(offer_event));
        // A resumed load may already have been served (and pulled on) before this answer
        // was read: a pull for the same cursor again would be a second credit.
        if self.pulled != Some(self.cursor()) {
            step.send = Some(self.pull_op());
        }
        step
    }

    /// The issuer refused a claim, a resume or a pull, with its one word.
    pub fn refused(&mut self, why: ShareRefusal) -> Step {
        self.awaiting = false;
        if self.is_over() {
            return Step::default();
        }
        let cause = match why {
            ShareRefusal::Off => "Sharing is off on srv.",
            ShareRefusal::Expired => "That link no longer opens anything. Ask srv for a new one.",
            ShareRefusal::NotAudience => "That link is not for this host.",
            ShareRefusal::Fenced => "srv's session changed. Ask srv for a new link.",
            ShareRefusal::Superseded => "Another connection of this reader is current.",
            ShareRefusal::NotPermitted => "srv does not serve that.",
            ShareRefusal::Stale => "That turn is no longer running.",
            ShareRefusal::Overflow => "srv refused the request as too large.",
            ShareRefusal::Malformed | ShareRefusal::Unsupported => {
                "srv does not speak this version of sharing."
            }
        };
        self.fail(cause.to_owned())
    }

    fn fail(&mut self, cause: String) -> Step {
        self.phase = Phase::Failed(cause.clone());
        self.awaiting = false;
        self.redo = false;
        let mut events = self.close_all_offers();
        events.push(ReaderEvent::State(ReaderState::Failed { cause }));
        Step { events, send: None }
    }

    /// Every open offer is over (the reader ended or failed): the events that close the cards.
    fn close_all_offers(&mut self) -> Vec<ReaderEvent> {
        std::mem::take(&mut self.offers)
            .into_iter()
            .map(|open| ReaderEvent::OfferClosed {
                decision: GuestDecisionRef {
                    request_id: open.request,
                    offer_id: open.offer,
                },
            })
            .collect()
    }

    /// The operation `sent` could not be delivered or answered: the connection broke. Never an
    /// end. Inside a first load another attempt follows within its deadline; after it the
    /// reader is `Disconnected` and tries again with a growing wait.
    pub fn broken(&mut self, sent: Sent, now: Tick) -> Step {
        if self.is_over() || matches!(self.phase, Phase::Failed(_)) {
            return Step::default();
        }
        if matches!(sent, Sent::Revoke) {
            return Step::default();
        }
        if matches!(sent, Sent::Claim | Sent::Resume) {
            self.awaiting = false;
        }
        self.cause = "srv could not be reached.";
        self.redo = true;
        self.failures = self.failures.saturating_add(1);
        let wait = Duration::from_secs(1)
            .saturating_mul(1u32 << self.failures.saturating_sub(1).min(5))
            .min(MAX_RETRY_WAIT);
        self.retry_at = now.plus(wait);
        if self.first_load_done() {
            self.phase = Phase::Disconnected;
            Step::state(ReaderState::Disconnected)
        } else {
            Step::default()
        }
    }

    fn first_load_done(&self) -> bool {
        self.chunks > 0 && self.items >= self.chunks
    }

    /// Time passed. Fails a first load past its deadline, shows the wait of one still running
    /// and, when another attempt is owed and due, sends it.
    pub fn tick(&mut self, now: Tick) -> Step {
        if self.is_over() {
            return Step::default();
        }
        if std::mem::take(&mut self.reloading) {
            self.started = now;
        }
        let first_load = matches!(self.phase, Phase::Connecting | Phase::Loading);
        if first_load
            && self
                .started
                .until(now)
                .is_none_or(|waited| waited >= FIRST_LOAD_DEADLINE)
        {
            return self.fail(format!("Could not open the session. {}", self.cause));
        }
        let mut step = Step::default();
        if self.redo
            && self.retry_at.is_none_or(|due| !now.is_before(due))
            && let Some(op) = self.resume()
        {
            step.send = Some(op);
        }
        if matches!(self.phase, Phase::Connecting) {
            step.events.push(ReaderEvent::State(self.state(now)));
        }
        if matches!(self.phase, Phase::Live) && !self.awaiting && step.send.is_none() {
            let due = match self.probed {
                None => {
                    self.probed = Some(now);
                    false
                }
                Some(last) => last.until(now).is_some_and(|idle| idle >= KEEPALIVE),
            };
            if due {
                self.probed = Some(now);
                step.send = Some(self.pull_op());
            }
        }
        step
    }

    /// One chunk of the first load. `Err` when it is not this holder's to take.
    ///
    /// # Errors
    /// The refusal word the issuer is answered with.
    pub fn apply_chunk(&mut self, body: &ChunkBody) -> Result<Step, ShareRefusal> {
        self.owns(body.link)?;
        if !self.takes_frames() {
            return Err(ShareRefusal::NotPermitted);
        }
        if body.snapshot != self.snapshot {
            if body.index != 0 {
                // Part of a load this holder never started: ask again from the start.
                return Ok(self.repull_if_new(Cursor {
                    snapshot: 0,
                    seq: 0,
                }));
            }
            // A new first load, inside the same session: what was shown is replaced, and it
            // has its own deadline.
            self.reloading = self.chunks > 0;
            self.discard_load();
            self.snapshot = body.snapshot;
            self.pulled = None;
            self.phase = Phase::Loading;
        }
        let index = u64::from(body.index);
        if index < self.items {
            // Already held: no new credit.
            return Ok(Step::default());
        }
        if index > self.items || self.first_load_done() {
            return Ok(self.repull_if_new(self.cursor()));
        }
        let bytes = body.data.as_bytes();
        if self.loaded.len() + bytes.len() > MAX_SNAPSHOT_BYTES {
            self.discard_load();
            return Ok(self.fail("The first load is larger than a reader holds.".to_owned()));
        }
        self.loaded.extend_from_slice(bytes);
        self.items += 1;
        if !body.last {
            let mut step = Step::state(ReaderState::Loading {
                received: self.loaded.len() as u64,
            });
            step.send = Some(self.pull_op());
            self.phase = Phase::Loading;
            return Ok(step);
        }
        self.chunks = self.items;
        let assembled = std::mem::take(&mut self.loaded);
        let Ok(data) = decode_snapshot(&assembled) else {
            self.discard_load();
            return Ok(self.fail("srv sent a first load this reader cannot read.".to_owned()));
        };
        self.phase = Phase::Live;
        self.cause = "srv could not be reached.";
        let rows = data.rows.into_iter().map(reader_row).collect();
        let mut step = Step {
            events: vec![
                ReaderEvent::Rows {
                    reset: true,
                    omitted_before: data.omitted_before,
                    rows,
                },
                ReaderEvent::State(ReaderState::Live),
            ],
            send: None,
        };
        step.send = Some(self.pull_op());
        Ok(step)
    }

    /// One live entry, strictly after the first load and strictly in order.
    ///
    /// # Errors
    /// The refusal word the issuer is answered with.
    pub fn apply_delta(&mut self, body: &DeltaBody) -> Result<Step, ShareRefusal> {
        self.owns(body.link)?;
        if !self.takes_frames() {
            return Err(ShareRefusal::NotPermitted);
        }
        if body.snapshot != self.snapshot || !self.first_load_done() {
            return Err(ShareRefusal::NotPermitted);
        }
        if let Some(last) = self.last_delta {
            if body.seq <= last {
                // Already taken: no new credit.
                return Ok(Step::default());
            }
            if body.seq != last + 1 {
                return Ok(self.repull_if_new(self.cursor()));
            }
        }
        let Ok(delta) = decode_delta(body.data.as_bytes()) else {
            return Err(ShareRefusal::Malformed);
        };
        self.last_delta = Some(body.seq);
        self.items += 1;
        self.phase = Phase::Live;
        let rows = self.reduce(&delta, body.snapshot, body.seq);
        let mut step = Step::default();
        if !rows.is_empty() {
            step.events.push(ReaderEvent::Rows {
                reset: false,
                omitted_before: false,
                rows,
            });
        }
        step.send = Some(self.pull_op());
        Ok(step)
    }

    /// The counts of decisions waiting on the issuer, by kind.
    ///
    /// # Errors
    /// The refusal word the issuer is answered with.
    pub fn apply_counts(&mut self, body: &CountsBody) -> Result<Step, ShareRefusal> {
        self.owns(body.link)?;
        if !self.takes_frames() {
            return Err(ShareRefusal::NotPermitted);
        }
        Ok(Step {
            events: vec![ReaderEvent::Counts {
                ordinary: body.ordinary,
                elevated: body.elevated,
                consent: body.consent,
            }],
            send: None,
        })
    }

    /// Whether this link was granted the right to decide dialogs.
    fn may_decide(&self) -> bool {
        self.facts
            .is_some_and(|facts| facts.role == Role::Control && facts.dialogs)
    }

    /// A dialog the issuer offers this holder. Taken only from a link that was granted
    /// deciding: an offer on any other is the issuer's fault and is refused.
    ///
    /// # Errors
    /// The refusal word the issuer is answered with.
    pub fn apply_offer(&mut self, body: &OfferBody) -> Result<Step, ShareRefusal> {
        self.owns(body.link)?;
        if !self.takes_frames() || !self.may_decide() {
            return Err(ShareRefusal::NotPermitted);
        }
        let known = self.offers.iter().any(|open| open.offer == body.offer);
        if !known && self.offers.len() >= MAX_OPEN_OFFERS {
            return Err(ShareRefusal::Overflow);
        }
        if !known {
            self.offers.push(body.clone());
        }
        Ok(Step {
            events: vec![offer_event(body)],
            send: None,
        })
    }

    /// The issuer closed an offer: decided elsewhere, gone, or fenced.
    ///
    /// # Errors
    /// The refusal word the issuer is answered with.
    pub fn apply_withdraw(&mut self, body: &WithdrawBody) -> Result<Step, ShareRefusal> {
        self.owns(body.link)?;
        if !self.takes_frames() {
            return Err(ShareRefusal::NotPermitted);
        }
        Ok(Step {
            events: self
                .close_offer(&body.request, &body.offer)
                .into_iter()
                .collect(),
            send: None,
        })
    }

    /// Drop the open offer `offer` of `request`; the event that closes its card, if it was open.
    pub fn close_offer(&mut self, request: &str, offer: &str) -> Option<ReaderEvent> {
        let at = self
            .offers
            .iter()
            .position(|open| open.request == request && open.offer == offer)?;
        let closed = self.offers.remove(at);
        Some(ReaderEvent::OfferClosed {
            decision: GuestDecisionRef {
                request_id: closed.request,
                offer_id: closed.offer,
            },
        })
    }

    /// The answer to an open dialog, to send. The offer stays open until the issuer's answer
    /// is known: a decision that did not arrive is not a decision that was made.
    ///
    /// # Errors
    /// Why nothing is to be sent.
    pub fn decide(
        &mut self,
        decision: &GuestDecisionRef,
        outcome: &Decision,
    ) -> Result<ShareOp, DecideRefused> {
        if !self.may_decide() {
            return Err(DecideRefused::NotGranted);
        }
        if !self.is_following() {
            return Err(DecideRefused::Detached);
        }
        let open = self
            .offers
            .iter()
            .find(|open| open.request == decision.request_id && open.offer == decision.offer_id)
            .ok_or(DecideRefused::Closed)?;
        let shaped = match (open.kind, outcome) {
            (OfferKind::Tool, Decision::AllowOnce | Decision::Deny) => true,
            (OfferKind::Question, Decision::Choose(id)) => {
                open.choices.iter().any(|choice| &choice.id == id)
            }
            _ => false,
        };
        if !shaped {
            return Err(DecideRefused::NotOffered);
        }
        Ok(ShareOp::Decide(DecideBody {
            link: self.link,
            proof: self.proof.clone(),
            generation: self.generation,
            request: decision.request_id.clone(),
            offer: decision.offer_id.clone(),
            decision: outcome.clone(),
        }))
    }

    /// The turn the watched agent is running now, or none.
    ///
    /// # Errors
    /// The refusal word the issuer is answered with.
    pub fn apply_turn(&mut self, body: &TurnBody) -> Result<Step, ShareRefusal> {
        self.owns(body.link)?;
        if matches!(self.phase, Phase::Failed(_)) {
            return Err(ShareRefusal::NotPermitted);
        }
        self.turn = body.generation;
        // The issuer says it with the claim's answer still on its way: it is kept, and shown
        // once the grant is, so the reader never shows a turn before what the link may do.
        let events = if self.facts.is_some() {
            vec![ReaderEvent::Turn {
                generation: body.generation,
            }]
        } else {
            Vec::new()
        };
        Ok(Step { events, send: None })
    }

    /// The stop of `turn`, to send. Only a control link stops anything, only the turn the
    /// issuer last named is stopped (a confirmation of an older one stops nothing), and only
    /// while the reader is following the session.
    ///
    /// # Errors
    /// Why nothing is to be sent.
    pub fn stop(&mut self, turn: u64) -> Result<ShareOp, StopRefused> {
        if self.facts.is_none_or(|facts| facts.role != Role::Control) {
            return Err(StopRefused::ViewOnly);
        }
        if !self.is_following() {
            return Err(StopRefused::Detached);
        }
        if self.turn != Some(turn) {
            return Err(StopRefused::Finished);
        }
        Ok(ShareOp::Stop(StopBody {
            link: self.link,
            proof: self.proof.clone(),
            generation: self.generation,
            turn,
        }))
    }

    /// The issuer ended the grant. Final: the proof is destroyed and the link opens nothing.
    ///
    /// # Errors
    /// The refusal word the issuer is answered with.
    pub fn apply_end(&mut self, body: &EndBody) -> Result<Step, ShareRefusal> {
        self.owns(body.link)?;
        if self.is_over() {
            return Ok(Step::default());
        }
        let mut events = self.close_all_offers();
        self.finish(Phase::Ended(body.why));
        events.push(ReaderEvent::State(ReaderState::Ended { why: body.why }));
        Ok(Step { events, send: None })
    }

    /// The person closes the reader. The operation returned ends the grant at the issuer, for
    /// a reader that was granted one; the proof is gone either way.
    pub fn close(&mut self) -> Option<ShareOp> {
        if self.is_over() {
            return None;
        }
        let revoke = self.facts.map(|_| {
            ShareOp::Revoke(RevokeBody {
                link: self.link,
                proof: self.proof.clone(),
                generation: self.generation,
            })
        });
        self.finish(Phase::Closed);
        revoke
    }

    fn finish(&mut self, phase: Phase) {
        self.phase = phase;
        self.offers.clear();
        self.secret = None;
        self.redo = false;
        self.loaded = Vec::new();
        self.open_row = None;
        self.tools.clear();
        self.turn = None;
    }

    /// Whether the issuer's content frames are taken now: once it has granted this holder
    /// anything (a resumed load can be served before its answer is read) and not after the
    /// reader failed or ended.
    fn takes_frames(&self) -> bool {
        match self.phase {
            Phase::Connecting => self.facts.is_some(),
            Phase::Loading | Phase::Live | Phase::Disconnected => true,
            Phase::Failed(_) | Phase::Ended(_) | Phase::Closed => false,
        }
    }

    fn owns(&self, link: LinkId) -> Result<(), ShareRefusal> {
        if link != self.link {
            return Err(ShareRefusal::Expired);
        }
        if self.is_over() {
            return Err(ShareRefusal::Expired);
        }
        Ok(())
    }

    /// A frame from beyond what was asked for: pull the cursor again, once per distinct
    /// cursor, so a burst of strays is one request and not a credit each.
    fn repull_if_new(&mut self, cursor: Cursor) -> Step {
        if self.pulled == Some(cursor) {
            return Step::default();
        }
        self.pulled = Some(cursor);
        Step {
            events: Vec::new(),
            send: Some(ShareOp::Pull(PullBody {
                link: self.link,
                proof: self.proof.clone(),
                generation: self.generation,
                cursor,
            })),
        }
    }

    /// Fold one live entry into the rows it changes.
    fn reduce(&mut self, delta: &PeerDelta, snapshot: u64, seq: u64) -> Vec<ReaderRow> {
        match delta {
            PeerDelta::Text { speaker, text } => {
                if !matches!(&self.open_row, Some(open) if open.speaker == *speaker) {
                    self.open_row = Some(OpenRow {
                        speaker: speaker.clone(),
                        id: format!("live-{snapshot}-{seq}"),
                        text: String::new(),
                    });
                }
                let Some(open) = self.open_row.as_mut() else {
                    return Vec::new();
                };
                let room = MAX_OPEN_ROW_BYTES.saturating_sub(open.text.len());
                let mut take = text.len().min(room);
                while !text.is_char_boundary(take) {
                    take -= 1;
                }
                open.text.push_str(&text[..take]);
                vec![ReaderRow {
                    id: open.id.clone(),
                    speaker: open.speaker.clone(),
                    text: open.text.clone(),
                    tool: None,
                }]
            }
            PeerDelta::ToolStart { call, name } => {
                self.open_row = None;
                if self.tools.len() == MAX_KNOWN_TOOLS {
                    self.tools.pop_front();
                }
                self.tools.push_back((call.clone(), name.clone()));
                vec![tool_row(call, name, false)]
            }
            PeerDelta::ToolDone { call, is_error } => self
                .tools
                .iter()
                .find(|(known, _)| known == call)
                .map(|(_, name)| tool_row(call, name, *is_error))
                .into_iter()
                .collect(),
            PeerDelta::TurnEnd => {
                self.open_row = None;
                Vec::new()
            }
        }
    }
}

fn tool_row(call: &str, name: &str, is_error: bool) -> ReaderRow {
    ReaderRow {
        id: format!("tool-{call}"),
        speaker: super::projection::AGENT.to_owned(),
        text: String::new(),
        tool: Some(ReaderTool {
            name: name.to_owned(),
            is_error,
        }),
    }
}

fn reader_row(row: PeerRow) -> ReaderRow {
    ReaderRow {
        id: row.id,
        speaker: row.speaker,
        text: row.text,
        tool: row.tool.map(|tool| ReaderTool {
            name: tool.name,
            is_error: tool.is_error,
        }),
    }
}

#[cfg(test)]
#[path = "holder_tests.rs"]
mod tests;
