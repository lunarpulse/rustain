//! The invites this host holds, of both directions (AD-2804; Story 28.1, slice 5).
//!
//! One file per data directory, `<data_dir>/shared-rooms/invites.json`, beside the binding lock
//! that serialises every change to it. An invite a host received lives here and nowhere else
//! until the join is confirmed: there is no room directory, no feed and no record access for it.
//! An invite a host sent has its room entry in the record; the book holds what the record cannot:
//! the clock the invite is judged on and how far the conversation with the invitee has got.
//!
//! The book is bounded before anything is allocated for it: a file above [`MAX_BOOK_BYTES`] is
//! refused unread, a host keeps at most [`MAX_RECEIVED`] received invites (at most
//! [`MAX_RECEIVED_PER_PEER`] open ones from one peer) and [`MAX_SENT`] sent ones. A full book
//! refuses the next invite; it only ever forgets an invite that is already settled, oldest first,
//! and never one that still waits for an answer.
//!
//! Every change is read, judged and written back under the binding lock and replaced atomically,
//! so a crash leaves the file as it was or as it will be, never half. A file that cannot be read
//! safely closes the book: nothing is listed, accepted or sent from it.
//!
//! The deadline of a sent invite is a reading of the suspend-inclusive monotonic clock together
//! with the boot it belongs to. A reading of another boot cannot be compared with it, so after a
//! reboot the invite is expired; the wall clock never extends it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::binding::{BINDING_LOCK, lock};
use super::object::{Budget, EntryHash, MemberDescriptor, RoomId};
use super::store::{
    ROOMS_DIR, StoreError, check_dir_opt, create_private_dir, read_private, sync_dir,
};
use super::wire::{ChangedTerms, DeclineReason, JoinRefusal, RosterLine, Terms, VoidReason};
use crate::adapters::peer_authority::write_atomically;
use crate::domain::models::PeerId;
use crate::domain::services::pairing::{ClockReading, Hex};

pub(super) const INVITES_FILE: &str = "invites.json";
/// The book file, judged before it is read.
pub const MAX_BOOK_BYTES: u64 = 8 * 1024 * 1024;
/// Received invites kept in all.
pub const MAX_RECEIVED: usize = 12;
/// Received invites one peer may have open at once.
pub const MAX_RECEIVED_PER_PEER: usize = 3;
/// Sent invites kept in all.
pub const MAX_SENT: usize = 64;
/// Hand-over duties kept in all: one per join this host wrote that the record voids.
pub(super) const MAX_HANDS: usize = 1024;
const BOOK_VERSION: u16 = 1;

/// Why an invite was voided.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InviteVoid {
    TermsChanged,
    Archived,
    Ended,
}

/// Why the inviter's host refused an answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InviteRefusal {
    Expired,
    TermsChanged,
    Archived,
    Ended,
    NotAuthority,
    RoomFull,
    TooManyMemberships,
}

/// How an invitee said no.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InviteDecline {
    Declined,
    Unpriced,
}

impl From<VoidReason> for InviteVoid {
    fn from(reason: VoidReason) -> Self {
        match reason {
            VoidReason::TermsChanged => Self::TermsChanged,
            VoidReason::Archived => Self::Archived,
            VoidReason::Ended => Self::Ended,
        }
    }
}

impl From<InviteVoid> for VoidReason {
    fn from(reason: InviteVoid) -> Self {
        match reason {
            InviteVoid::TermsChanged => Self::TermsChanged,
            InviteVoid::Archived => Self::Archived,
            InviteVoid::Ended => Self::Ended,
        }
    }
}

impl From<JoinRefusal> for InviteRefusal {
    fn from(reason: JoinRefusal) -> Self {
        match reason {
            JoinRefusal::Expired => Self::Expired,
            JoinRefusal::TermsChanged => Self::TermsChanged,
            JoinRefusal::Archived => Self::Archived,
            JoinRefusal::Ended => Self::Ended,
            JoinRefusal::NotAuthority => Self::NotAuthority,
            JoinRefusal::RoomFull => Self::RoomFull,
            JoinRefusal::TooManyMemberships => Self::TooManyMemberships,
        }
    }
}

impl From<InviteRefusal> for JoinRefusal {
    fn from(reason: InviteRefusal) -> Self {
        match reason {
            InviteRefusal::Expired => Self::Expired,
            InviteRefusal::TermsChanged => Self::TermsChanged,
            InviteRefusal::Archived => Self::Archived,
            InviteRefusal::Ended => Self::Ended,
            InviteRefusal::NotAuthority => Self::NotAuthority,
            InviteRefusal::RoomFull => Self::RoomFull,
            InviteRefusal::TooManyMemberships => Self::TooManyMemberships,
        }
    }
}

impl From<DeclineReason> for InviteDecline {
    fn from(reason: DeclineReason) -> Self {
        match reason {
            DeclineReason::Declined => Self::Declined,
            DeclineReason::Unpriced => Self::Unpriced,
        }
    }
}

impl From<InviteDecline> for DeclineReason {
    fn from(reason: InviteDecline) -> Self {
        match reason {
            InviteDecline::Declined => Self::Declined,
            InviteDecline::Unpriced => Self::Unpriced,
        }
    }
}

/// Where a received invite stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ReceivedState {
    /// Shown, not answered.
    Open,
    /// Accepted; the inviter has not confirmed yet. There is no record access in this state.
    Waiting,
    Declined,
    /// The operator took an accepted answer back while it waited. The card ends and the
    /// session is free; a join the inviter confirms later is answered with a signed `leave`.
    Withdrawn,
    /// The inviter withdrew it: the terms changed.
    Voided(InviteVoid),
    /// The inviter's host refused the acceptance.
    Refused(InviteRefusal),
    /// The join is confirmed and verified; the room is held here.
    Joined,
}

impl ReceivedState {
    /// Still waiting for something: an answer or a confirmation.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        matches!(self, Self::Open | Self::Waiting)
    }
}

/// Where a sent invite stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SentState {
    /// Written to the record, not delivered yet; delivery retries on the backoff.
    Sending,
    /// Delivered; no answer yet.
    Offered,
    /// The invitee's host has rooms off.
    RoomsOff,
    Declined(InviteDecline),
    /// The join entry is in the record.
    Joined {
        join: EntryHash,
    },
    Refused(InviteRefusal),
    Voided(InviteVoid),
    /// The deadline passed, or its clock continuity was lost.
    Expired,
    /// The invitee's host runs a rustain too old for this room's version and said so
    /// (`unsupported_version`): final for this invite.
    NewerRustain,
}

impl SentState {
    /// Still waiting for delivery or for an answer.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        matches!(self, Self::Sending | Self::Offered)
    }
}

/// The 24 hours an invite lives, as a reading of this host's monotonic clock with its boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deadline {
    boot: Hex<16>,
    at_nanos: u64,
}

impl Deadline {
    /// An invite lives 24 hours.
    pub const LIFE: Duration = Duration::from_secs(24 * 60 * 60);

    /// The deadline of an invite issued at `now`. `None` when this host has no monotonic clock
    /// (its reading carries no boot): nothing is issued that could not be judged.
    #[must_use]
    pub fn after(now: &ClockReading) -> Option<Self> {
        let at_nanos = now
            .nanos
            .checked_add(u64::try_from(Self::LIFE.as_nanos()).ok()?)?;
        (now.boot != Hex([0; 16])).then_some(Self {
            boot: now.boot,
            at_nanos,
        })
    }

    /// Time left at `now`; `None` when `now` is another boot's reading, which cannot be
    /// compared with this deadline.
    #[must_use]
    pub fn remaining(&self, now: &ClockReading) -> Option<Duration> {
        (now.boot == self.boot)
            .then(|| Duration::from_nanos(self.at_nanos.saturating_sub(now.nanos)))
    }

    /// Passed, or no longer comparable: after a reboot the invite is expired. An answer at
    /// exactly the deadline is still inside it: it is accepted at 24 hours and refused after.
    #[must_use]
    pub fn expired(&self, now: &ClockReading) -> bool {
        self.rebooted(now) || self.passed(now)
    }

    /// The time ran out on the boot that set it. An answer at exactly the deadline is inside.
    #[must_use]
    pub fn passed(&self, now: &ClockReading) -> bool {
        now.boot == self.boot && now.nanos > self.at_nanos
    }

    /// `now` belongs to another boot: the two cannot be compared.
    #[must_use]
    pub fn rebooted(&self, now: &ClockReading) -> bool {
        now.boot != self.boot
    }
}

/// An invite this host received, as the card shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct ReceivedInvite {
    /// The invite entry's hash: what an answer is bound to.
    pub hash: EntryHash,
    pub from: PeerId,
    pub room: RoomId,
    pub terms: Terms,
    /// The inviter's own declaration of itself, from the genesis. Unverified text.
    pub inviter: MemberDescriptor,
    pub roster: Vec<RosterLine>,
    pub received_at_ms: u64,
    pub state: ReceivedState,
    /// Which terms the inviter says changed, on a card voided by a change of terms.
    pub changed: ChangedTerms,
    /// The room protocol version a room needs that this build does not implement. Such an
    /// invite was refused at the wire and nothing of it was decoded: `terms`, `inviter` and
    /// `roster` are empty, and it can be declined or left, never accepted.
    pub newer: Option<u32>,
}

/// An invite this host sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentInvite {
    pub hash: EntryHash,
    pub to: PeerId,
    pub deadline: Deadline,
    pub state: SentState,
    /// Wall milliseconds at which the invitee's answer (a decline, a refusal, "rooms off", "needs
    /// a newer rustain") or the void or expiry was recorded here; `None` while the invite is
    /// pending or joined.
    pub at_ms: Option<u64>,
}

/// Why the book could not be read or changed.
#[derive(Debug, Error)]
pub enum BookError {
    #[error("the invite book is full")]
    Full,
    #[error("the invite book could not be read safely and is closed")]
    Corrupt,
    #[error(transparent)]
    Store(#[from] StoreError),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredTerms {
    pub name: String,
    pub topic: String,
    pub budget: Budget,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredRoster {
    pub peer: PeerId,
    pub operator: String,
    pub agent: String,
}

/// What the invitee answered, kept before it is sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum StoredAnswer {
    /// The signed acceptance statement, base64url.
    Accept(String),
    Decline(InviteDecline),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredReceived {
    pub hash: EntryHash,
    pub from: PeerId,
    pub room: RoomId,
    pub version: u16,
    /// The genesis entry, base64url: the room is made from it once the join is verified.
    pub genesis: String,
    /// The invite entry, base64url.
    pub invite: String,
    pub terms: StoredTerms,
    pub inviter: MemberDescriptor,
    pub roster: Vec<StoredRoster>,
    pub received_at_ms: u64,
    pub state: ReceivedState,
    /// The session the acceptance binds to the room.
    pub session: Option<String>,
    pub answer: Option<StoredAnswer>,
    /// The inviter took the current answer.
    pub answered: bool,
    /// When this host stops waiting on this card: 24 hours from the receipt while it is open,
    /// from the acceptance while it waits, on the boot clock. `None` for a card written
    /// before this field existed.
    #[serde(default)]
    pub expires: Option<Deadline>,
    /// The signed `leave` this host owes the inviter for a join confirmed after the answer was
    /// withdrawn or expired, base64url.
    #[serde(default)]
    pub leave: Option<String>,
    /// The inviter took the `leave`.
    #[serde(default)]
    pub leave_sent: bool,
    /// The operator chose, on the card, to allow the approval fallback in the room this answer
    /// joins. Read once, when the join is confirmed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fallback: bool,
    /// The version of a room this build cannot serve: a card that only says so.
    #[serde(default)]
    pub newer: Option<u32>,
    /// Which terms the inviter says changed, when it voided this card.
    #[serde(default)]
    pub changed: ChangedTerms,
}

/// How far the duty to hand the invitee of a voided join what voided it has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum VoidHand {
    /// The record voids the join: the invalidator is owed to the invitee until it takes it.
    Owed,
    /// The invitee took the invalidator and its past.
    Taken,
}

/// What this host owes the invitee of a join it wrote that the record later voided (AD-2803):
/// the entry that voided it and what that entry rests on, since the invitee's own copy of the
/// room cannot see them and would show the join for good.
///
/// The duty is keyed by the join, not by the invite row: the row is card history that a full
/// book forgets, the join is what the record keeps. The duty is found again from the record
/// (a join this host wrote that it voids), so a row that was forgotten before the duty was
/// written down costs nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredHand {
    /// The voided join: the identity of the duty.
    pub join: EntryHash,
    /// The entry the record voids it by, when the duty was last judged.
    pub by: EntryHash,
    pub invite: EntryHash,
    pub room: RoomId,
    pub to: PeerId,
    pub version: u16,
    pub state: VoidHand,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredSent {
    pub hash: EntryHash,
    pub to: PeerId,
    pub room: RoomId,
    pub version: u16,
    pub deadline: Deadline,
    pub state: SentState,
    /// The invitee has been told of a void.
    pub notified: bool,
    /// When the row settled to a state that is not open or joined, wall milliseconds.
    #[serde(default)]
    pub at_ms: Option<u64>,
    /// The room's terms as this invite was issued on them: what a void is compared with.
    #[serde(default)]
    pub terms: Option<StoredTerms>,
    /// Which terms changed, once the invite is void.
    #[serde(default)]
    pub changed: ChangedTerms,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BookFile {
    v: u16,
    pub received: Vec<StoredReceived>,
    pub sent: Vec<StoredSent>,
    /// The hand-over duties of voided joins, oldest first.
    #[serde(default)]
    pub hands: Vec<StoredHand>,
}

impl Default for BookFile {
    fn default() -> Self {
        Self {
            v: BOOK_VERSION,
            received: Vec::new(),
            sent: Vec::new(),
            hands: Vec::new(),
        }
    }
}

impl BookFile {
    /// Add a received invite, forgetting the oldest settled one if the book is full.
    ///
    /// # Errors
    ///
    /// [`BookError::Full`]: the peer has its share open, or every kept invite still waits.
    pub(super) fn add_received(
        &mut self,
        invite: StoredReceived,
        now: &ClockReading,
    ) -> Result<(), BookError> {
        // A card whose time has run out never takes the place of the next invite.
        self.expire_received(now);
        let open_of_peer = self
            .received
            .iter()
            .filter(|held| held.from == invite.from && held.state.is_open())
            .count();
        if open_of_peer >= MAX_RECEIVED_PER_PEER {
            return Err(BookError::Full);
        }
        if self.received.len() >= MAX_RECEIVED {
            let settled = self.received.iter().position(|held| !held.state.is_open());
            self.received.remove(settled.ok_or(BookError::Full)?);
        }
        self.received.push(invite);
        Ok(())
    }

    /// Add a sent invite, forgetting the oldest settled one if the book is full.
    ///
    /// # Errors
    ///
    /// [`BookError::Full`]: every kept invite still waits.
    pub(super) fn add_sent(&mut self, invite: StoredSent) -> Result<(), BookError> {
        if self.sent.len() >= MAX_SENT {
            let settled = self.sent.iter().position(|held| !held.state.is_open());
            self.sent.remove(settled.ok_or(BookError::Full)?);
        }
        self.sent.push(invite);
        Ok(())
    }

    /// Write down that `duty.join` is voided by `duty.by`, and that its invitee is owed what
    /// voided it, unless the book already says so. `true` when the book changed. A duty not yet
    /// taken is never forgotten; a taken one is, oldest first, when the list is full.
    ///
    /// # Errors
    ///
    /// [`BookError::Full`]: every kept duty is still owed.
    pub(super) fn owe_hand(&mut self, duty: StoredHand) -> Result<bool, BookError> {
        if let Some(held) = self.hands.iter_mut().find(|held| held.join == duty.join) {
            // A different entry voids it now: what was taken is not what the record says.
            if held.by == duty.by {
                return Ok(false);
            }
            held.by = duty.by;
            held.state = VoidHand::Owed;
            return Ok(true);
        }
        if self.hands.len() >= MAX_HANDS {
            let taken = self
                .hands
                .iter()
                .position(|held| held.state == VoidHand::Taken);
            self.hands.remove(taken.ok_or(BookError::Full)?);
        }
        self.hands.push(duty);
        Ok(true)
    }

    /// End every received card that is still open and whose own time has run out: shown as
    /// refused as expired, and a waiting one frees its session. `true` when one ended.
    pub(super) fn expire_received(&mut self, now: &ClockReading) -> bool {
        let mut ended = false;
        for held in &mut self.received {
            if held.state.is_open() && held.lapse(now) == Lapse::Ended {
                ended = true;
            }
        }
        ended
    }

    pub(super) fn received_mut(&mut self, hash: &EntryHash) -> Option<&mut StoredReceived> {
        self.received.iter_mut().find(|held| held.hash == *hash)
    }

    pub(super) fn sent_mut(&mut self, hash: &EntryHash) -> Option<&mut StoredSent> {
        self.sent.iter_mut().find(|held| held.hash == *hash)
    }
}

/// What the passing of a received card's own time did to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lapse {
    /// Nothing ended: the time has not run out, or a reboot started it again.
    Held,
    /// An open card ran out of time and ended as expired.
    Ended,
    /// An answer the inviter never took was given up on, at the card's own deadline.
    GaveUp,
}

impl StoredReceived {
    /// Apply the card's own clock. This clock protects nobody but the invitee, so another boot
    /// starts a fresh 24 hours instead of ending the card or the answer. When the time does run
    /// out, an open card ends as expired; a waiting answer ends the same way but is then told
    /// to the inviter as the ordinary decline, for another 24 hours; an answer already ended
    /// that the inviter still has not taken is given up on.
    pub(super) fn lapse(&mut self, now: &ClockReading) -> Lapse {
        let Some(limit) = self.expires else {
            return Lapse::Held;
        };
        if limit.rebooted(now) {
            self.expires = Deadline::after(now);
            return Lapse::Held;
        }
        if !limit.passed(now) {
            return Lapse::Held;
        }
        if self.state.is_open() {
            if self.state == ReceivedState::Waiting {
                self.answered = false;
                self.expires = Deadline::after(now);
            }
            self.state = ReceivedState::Refused(InviteRefusal::Expired);
            Lapse::Ended
        } else {
            self.answered = true;
            Lapse::GaveUp
        }
    }

    pub(super) fn card(&self) -> ReceivedInvite {
        ReceivedInvite {
            hash: self.hash,
            from: self.from.clone(),
            room: self.room,
            terms: Terms {
                name: self.terms.name.clone(),
                topic: self.terms.topic.clone(),
                budget: self.terms.budget,
            },
            inviter: self.inviter.clone(),
            roster: self
                .roster
                .iter()
                .map(|line| RosterLine {
                    peer: line.peer.clone(),
                    operator_label: line.operator.clone(),
                    agent_name: line.agent.clone(),
                })
                .collect(),
            received_at_ms: self.received_at_ms,
            state: self.state,
            changed: self.changed,
            newer: self.newer,
        }
    }
}

impl StoredSent {
    pub(super) fn row(&self) -> SentInvite {
        SentInvite {
            hash: self.hash,
            to: self.to.clone(),
            deadline: self.deadline,
            state: self.state,
            at_ms: self.at_ms,
        }
    }
}

/// Read the book file under `rooms`, if there is one. No lock: the file is replaced whole, so
/// a read sees one state or the next.
fn read_book(rooms: &Path) -> Result<BookFile, BookError> {
    if !check_dir_opt(rooms)? {
        return Ok(BookFile::default());
    }
    let path = rooms.join(INVITES_FILE);
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BookFile::default());
        }
        Err(source) => {
            return Err(StoreError::Io {
                op: "reading the invite book",
                source,
            }
            .into());
        }
    }
    let bytes = read_private(&path, MAX_BOOK_BYTES)?;
    let book: BookFile = serde_json::from_slice(&bytes).map_err(|_| BookError::Corrupt)?;
    if book.v != BOOK_VERSION
        || book.received.len() > MAX_RECEIVED
        || book.sent.len() > MAX_SENT
        || book.hands.len() > MAX_HANDS
    {
        return Err(BookError::Corrupt);
    }
    Ok(book)
}

/// The sessions that accepted invites are waiting on, with the invite each waits on. Read while
/// the caller holds the binding lock: a session so reserved is bound as surely as one a room
/// names.
///
/// # Errors
///
/// The book cannot be read safely, so no session can be shown to be free.
pub(super) fn reserved_sessions(rooms: &Path) -> Result<Vec<(String, EntryHash)>, StoreError> {
    let book = read_book(rooms).map_err(|error| match error {
        BookError::Store(store) => store,
        _ => StoreError::Corrupt {
            file: INVITES_FILE.to_owned(),
            line: 0,
            reason: "not an invite book".to_owned(),
        },
    })?;
    Ok(book
        .received
        .into_iter()
        .filter(|held| held.state == ReceivedState::Waiting)
        .filter_map(|held| held.session.map(|session| (session, held.hash)))
        .collect())
}

/// Invites of both directions that this host holds. Durable; one file per data directory.
#[derive(Debug)]
pub struct InviteBook {
    data_dir: PathBuf,
}

impl InviteBook {
    /// The book of `data_dir`. A book that exists is read and judged first; a data directory
    /// that has none is left untouched until the first invite. The check takes no lock, so a
    /// busy book cannot hold the caller up: every read judges the file it reads, and a change
    /// that finds the lock taken is refused and tried again by its caller.
    ///
    /// # Errors
    ///
    /// The existing book cannot be read safely.
    pub fn open(data_dir: &Path) -> Result<Self, BookError> {
        let book = Self::at(data_dir);
        let rooms = book.rooms_dir();
        read_book(&rooms)?;
        Ok(book)
    }

    /// The book of `data_dir`, unjudged: for a read that needs no lock and no validation of
    /// its own, since every read judges the file it reads.
    pub(super) fn at(data_dir: &Path) -> Self {
        Self {
            data_dir: data_dir.to_owned(),
        }
    }

    /// The directory the book and the rooms live in.
    pub(super) fn rooms_dir(&self) -> PathBuf {
        self.data_dir.join(ROOMS_DIR)
    }

    /// Every received invite, oldest first. An unreadable book lists none.
    #[must_use]
    pub fn received(&self) -> Vec<ReceivedInvite> {
        self.read()
            .map(|book| book.received.iter().map(StoredReceived::card).collect())
            .unwrap_or_default()
    }

    /// The invites this host sent for `room`, oldest first. An unreadable book lists none.
    #[must_use]
    pub fn sent(&self, room: &RoomId) -> Vec<SentInvite> {
        self.read()
            .map(|book| {
                book.sent
                    .iter()
                    .filter(|held| held.room == *room)
                    .map(StoredSent::row)
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn read(&self) -> Result<BookFile, BookError> {
        read_book(&self.rooms_dir()).inspect_err(|error| {
            tracing::warn!(%error, "shared room: the invite book is closed");
        })
    }

    /// Change the book: `change` sees the whole file and says whether it altered it. The lock is
    /// held for file work only; `change` must not wait on anything else.
    ///
    /// # Errors
    ///
    /// The book cannot be read safely or written, or `change` refuses.
    pub(super) fn update<R>(
        &self,
        change: impl FnOnce(&mut BookFile) -> Result<(R, bool), BookError>,
    ) -> Result<R, BookError> {
        let rooms = self.rooms_dir();
        if !check_dir_opt(&rooms)? {
            create_private_dir(&rooms)?;
            sync_dir(&self.data_dir)?;
        }
        let _binding = lock(&rooms.join(BINDING_LOCK))?;
        let mut book = read_book(&rooms)?;
        let (result, changed) = change(&mut book)?;
        if changed {
            let text = serde_json::to_string(&book).map_err(|_| BookError::Corrupt)?;
            if text.len() as u64 > MAX_BOOK_BYTES {
                return Err(BookError::Full);
            }
            write_atomically(&rooms.join(INVITES_FILE), "invites", &text)
                .map_err(StoreError::Write)?;
            sync_dir(&rooms)?;
        }
        Ok(result)
    }

    pub(super) fn received_one(
        &self,
        hash: &EntryHash,
    ) -> Result<Option<StoredReceived>, BookError> {
        Ok(self
            .read()?
            .received
            .into_iter()
            .find(|held| held.hash == *hash))
    }

    pub(super) fn sent_one(&self, hash: &EntryHash) -> Result<Option<StoredSent>, BookError> {
        Ok(self
            .read()?
            .sent
            .into_iter()
            .find(|held| held.hash == *hash))
    }

    /// Change one received invite. `false` when the book holds none by that hash.
    pub(super) fn change_received(
        &self,
        hash: &EntryHash,
        change: impl FnOnce(&mut StoredReceived),
    ) -> Result<bool, BookError> {
        self.update(|book| match book.received_mut(hash) {
            Some(held) => {
                change(held);
                Ok((true, true))
            }
            None => Ok((false, false)),
        })
    }

    /// Change one sent invite, only if the row is still open when the change is written: a row
    /// that settled meanwhile keeps its state. `true` when the change was made.
    pub(super) fn change_sent_open(
        &self,
        hash: &EntryHash,
        change: impl FnOnce(&mut StoredSent),
    ) -> Result<bool, BookError> {
        self.update(|book| match book.sent_mut(hash) {
            Some(held) if held.state.is_open() => {
                change(held);
                Ok((true, true))
            }
            _ => Ok((false, false)),
        })
    }

    /// Change one received invite, only if the card is still open when the change is written.
    /// `true` when the change was made.
    pub(super) fn change_received_open(
        &self,
        hash: &EntryHash,
        change: impl FnOnce(&mut StoredReceived),
    ) -> Result<bool, BookError> {
        self.update(|book| match book.received_mut(hash) {
            Some(held) if held.state.is_open() => {
                change(held);
                Ok((true, true))
            }
            _ => Ok((false, false)),
        })
    }

    /// Change one sent invite. `false` when the book holds none by that hash.
    pub(super) fn change_sent(
        &self,
        hash: &EntryHash,
        change: impl FnOnce(&mut StoredSent),
    ) -> Result<bool, BookError> {
        self.update(|book| match book.sent_mut(hash) {
            Some(held) => {
                change(held);
                Ok((true, true))
            }
            None => Ok((false, false)),
        })
    }
}
