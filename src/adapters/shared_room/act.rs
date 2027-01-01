//! The attached writer acts in its room (AD-2802, AD-2808; Story 28.1, slice 3 unit C).
//!
//! [`RoomHost::apply`] takes one [`RoomAction`], a closed set, and answers with the new
//! [`RoomView`] or the one [`RoomRefusal`] that says why nothing changed. The order is the
//! safety property: the live switch and the writer lease are asked first, then everything that
//! needs no file (the text bound, the topic and budget limits), then the room is found and
//! every rule the record enforces is judged against this host's own copy, so that a creator
//! leaving, the creator being removed, a member changing the terms or removing someone, and a
//! former member posting each become a named refusal before anything is signed. The switch and
//! the lease are asked once more immediately before the write. A refusal is a unit value with
//! a fixed sentence: it never carries the text, the topic or a path.
//!
//! The author is always the operator in version 1: `chat` is operator text, recorded and
//! shown, never delivered to a model and never addressed. A room of the talk profile adds
//! addressing, a mediator and the agent's own words ([`RoomHost::agent_say`]) and wake evidence
//! ([`RoomHost::record_wake`]).
//!
//! Each room is opened once and kept behind one lock in the host. Every write and every read
//! of a room goes through that copy, so two sessions never hold two writers over one room; a
//! copy that another owner outdated is dropped and read again from the signed files, once.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::act_decide::{ConflictChoice, DisagreementChoice, check_decide};
use super::act_items::{NewItem, close_parts, discussion_of, open_discussion, release_parts};
use super::act_stops::{hold_release_parts, reopen_parts, wake_hold_refusal};
use super::binding::bound_room_known;
use super::fold::{EntryStatus, Phase, Projection, Role};
use super::local::{
    RoomHost, RoomRefusal, check_budget, check_terms_budget, check_topic, load_signer,
    operator_label, route_is_priced,
};
use super::object::{
    Actor, Budget, ChatBody, ChatBodyV2, ChatBodyV5, CloseProposalBody, CoopBody, EntryHash,
    MediatorBody, MediatorBodyV5, RemoveBody, RoomId, SuccessionBody, SummaryBody, TermsBody,
    VerifiedEntry, WakeBody, WakeClass, check_label, is_plain_chat,
};
use super::object_approval::FallbackPermissionBody;
use super::object_spend::LimitBody;
use super::profile::{
    Kind, MAX_CHAT_TEXT_LOCAL_BYTES, MAX_COVERS, MAX_NAMES, MAX_NOTE_BYTES, MAX_REASON_BYTES,
    MAX_SUMMARY_BYTES, Profile,
};
use super::store::{Batch, Delta, Draft, RoomStore, StoreError};
use super::view::{
    CardShares, EntryKind, InviteCard, RoomView, SentInviteView, ViewAudience, VoidView, VoidWhy,
    alias_in,
};
use super::wire::DeclineReason;
use super::{InviteBook, ReceivedInvite, ReceivedState, RoomJoin, SentInvite, SentState};
use crate::adapters::rap::AgentSigner;
use crate::domain::models::conversation_delivery::WriterLease;
use crate::domain::models::{AppConfig, PeerId};

/// What the attached writer does in its room. A closed set: the wire carries nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum RoomAction {
    /// Post operator text to the record. `names` are the members it names (an agent of a
    /// named member is woken by its own host, if that host is online); `reply_to` is the entry
    /// it answers. Both are for a room whose profile has addressing; both empty is an ordinary
    /// post.
    Post {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        names: Vec<PeerId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply_to: Option<EntryHash>,
    },
    /// Make `member` the mediator of the whole room, or of `item` alone (the creator only).
    Mediator {
        member: PeerId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item: Option<EntryHash>,
    },
    /// Post items: work for the agents of a domain, each with a title (the creator or the
    /// mediator only).
    PostItems { items: Vec<NewItem> },
    /// Give up the item this host's agent took: it opens again, its discussion and its earlier
    /// contributions stay (only the holder's operator).
    Release { item: EntryHash },
    /// Answer a proposal to close an item's discussion: close it, or keep it open (only the
    /// operator of the one who opened the item).
    CloseDiscussion {
        item: EntryHash,
        proposal: Option<EntryHash>,
        kept: bool,
    },
    /// Fetch the body of `contribution` from its producer; the answer is the room, where the
    /// body is `fetching` until it ends.
    Fetch { contribution: EntryHash },
    /// Stop waiting for that body.
    CancelFetch { contribution: EntryHash },
    /// Read the verified body of `contribution` (the answer is a `RoomBody` frame, not a view).
    ReadBody { contribution: EntryHash },
    /// Share `entries` with this host's agent: they ride its next named input, tainted and
    /// labelled as selected by the operator. Memory only; nothing is written.
    Share { entries: Vec<EntryHash> },
    /// Stop sharing: nothing already seen is taken back, nothing new is included.
    Unshare,
    /// Change the topic and the budget (the creator only).
    Terms { topic: String, budget: Budget },
    /// Leave the room (anyone but the creator). A member may also leave an archived room.
    Leave,
    /// End `target`'s membership (the creator or a co-operator; never the creator).
    Remove { target: PeerId },
    /// Make a current member a co-operator (the creator only).
    Appoint { member: PeerId },
    /// End a co-operator's role (the creator only).
    Withdraw { member: PeerId },
    /// The creator leaves for good: the successor takes over at once, or with none the room is
    /// archived. A creator's plain `Leave` stays refused.
    LeaveForGood { successor: Option<PeerId> },
    /// Open the details of one post: the answer is the room view, where the post carries each
    /// member's own record outcome. Nothing is written.
    Details { entry: EntryHash },
    /// Accept one revision of a bundle: the feature is done, the room goes on (the creator or a
    /// co-operator).
    AcceptBundle { bundle: EntryHash },
    /// Return some items of one bundle revision to their holders, with a reason they will read
    /// (the creator or a co-operator).
    SendBack {
        bundle: EntryHash,
        items: Vec<EntryHash>,
        reason: String,
    },
    /// Decide a conflict between two contributions (the creator or a co-operator).
    DecideConflict {
        a: EntryHash,
        b: EntryHash,
        outcome: ConflictChoice,
    },
    /// Decide a disagreement of positions on one item (the creator or a co-operator).
    DecideDisagreement {
        item: EntryHash,
        outcome: DisagreementChoice,
    },
    /// Allow or stop the approval fallback for this host's membership of `room` (profile 7
    /// only; off until turned on). Turning it off takes effect here before any entry replicates.
    SetFallbackPermission { room: RoomId, on: bool },
    /// Change the own limit of this host's membership of `room` (profile 8 only). Spend stays;
    /// the new limit counts for the next request. Everyone in the room sees it.
    SetOwnLimit { room: RoomId, limit: Budget },
    /// Open `item`'s discussion again after the close the room shows now, a manual or a length
    /// close (only the operator of the one who opened the item; profile 8).
    Reopen {
        room: RoomId,
        item: EntryHash,
        close: EntryHash,
    },
    /// End the wake hold this host's agent published on a member who named it too often (only
    /// this agent's operator; profile 8).
    ReleaseWakeHold { room: RoomId, hold: EntryHash },
}

/// What this host's agent says through its tool (never typed by the operator).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentSay {
    /// A message: an answer to the message that named the agent, or the mediator's own.
    Chat {
        text: String,
        names: Vec<PeerId>,
        reply_to: Option<EntryHash>,
    },
    /// The mediator's summary of a discussion: not a decision.
    Summary {
        text: String,
        covers: Vec<EntryHash>,
    },
    /// The mediator's proposal to close `discussion`: closes nothing.
    Proposal {
        discussion: EntryHash,
        note: Option<String>,
    },
}

/// Entries the operator may share with the agent at once.
pub const MAX_SHARED: usize = 8;
/// Answers one agent may give to one naming.
const MAX_ANSWERS_PER_NAMING: usize = 4;

/// One agent paired with this host: its alias here, never an operator name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedPeer {
    pub peer: PeerId,
    pub alias: String,
}

/// The agents paired with this host.
pub trait PairedPeers: Send + Sync {
    /// Every promoted pairing. Reads files: called from a blocking worker.
    fn list(&self) -> Vec<PairedPeer>;
}

/// What the writer does with the invites of both directions. A closed set: the wire carries
/// nothing else.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum InviteAction {
    /// The paired agents that may be invited.
    ListInvitable,
    /// Invite a paired agent to this session's room.
    Invite { peer: PeerId },
    /// The invites received here, as the cards show them.
    ListInvites,
    /// Answer exactly the card whose hash is `invite`. `own_limit` is read for an accept only.
    Answer {
        invite: EntryHash,
        choice: InviteChoice,
        own_limit: Option<Budget>,
    },
    /// Choose, on the open card `invite`, whether the room it opens gets this host's approval
    /// fallback once the join is confirmed (Story 28.5). Off unless chosen; read once, when the
    /// join is confirmed, to write this membership's first permission record.
    ChooseFallback { invite: EntryHash, on: bool },
}

/// What the operator chose on a card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InviteChoice {
    Accept,
    Decline,
    /// Leave the card as it is.
    Later,
    /// Take back an accepted answer that still waits for the inviter's confirmation.
    Withdraw,
}

/// The join half as this module calls it: the invites both directions hold, and the three
/// things the writer does with them. Implemented over [`RoomJoin`] and [`InviteBook`]; a test
/// puts its own behind the same seam.
#[async_trait]
pub trait InviteDoor: Send + Sync {
    fn received(&self) -> Vec<ReceivedInvite>;
    fn sent(&self, room: &RoomId) -> Vec<SentInvite>;
    async fn offer(&self, room: &RoomId, to: &PeerId) -> Result<EntryHash, RoomRefusal>;
    async fn accept(
        &self,
        invite: &EntryHash,
        session: &str,
        own_limit: Budget,
    ) -> Result<ReceivedState, RoomRefusal>;
    async fn decline(&self, invite: &EntryHash, reason: DeclineReason) -> Result<(), RoomRefusal>;
    /// Take back an accepted answer that still waits for the inviter's confirmation.
    async fn withdraw(&self, _invite: &EntryHash) -> Result<(), RoomRefusal> {
        Err(RoomRefusal::NoPeerConnection)
    }
    /// Choose, before accepting, whether the room this card opens gets this host's approval
    /// fallback once the join is confirmed. Off unless chosen.
    async fn choose_fallback(&self, _invite: &EntryHash, _on: bool) -> Result<(), RoomRefusal> {
        Err(RoomRefusal::NoPeerConnection)
    }
}

/// The join half behind the writer's door. It holds the half weakly: the door lives in the
/// host and the half holds the host, so a strong hold would keep the half, and the loop that
/// serves it, alive after the daemon is gone.
struct JoinDoor {
    join: Weak<RoomJoin>,
    book: Arc<InviteBook>,
}

impl JoinDoor {
    fn join(&self) -> Result<Arc<RoomJoin>, RoomRefusal> {
        self.join.upgrade().ok_or(RoomRefusal::NoPeerConnection)
    }
}

#[async_trait]
impl InviteDoor for JoinDoor {
    fn received(&self) -> Vec<ReceivedInvite> {
        self.book.received()
    }

    fn sent(&self, room: &RoomId) -> Vec<SentInvite> {
        self.book.sent(room)
    }

    async fn offer(&self, room: &RoomId, to: &PeerId) -> Result<EntryHash, RoomRefusal> {
        self.join()?.offer(room, to).await
    }

    async fn accept(
        &self,
        invite: &EntryHash,
        session: &str,
        own_limit: Budget,
    ) -> Result<ReceivedState, RoomRefusal> {
        self.join()?.accept(invite, session, own_limit).await
    }

    async fn decline(&self, invite: &EntryHash, reason: DeclineReason) -> Result<(), RoomRefusal> {
        self.join()?.decline(invite, reason).await
    }

    async fn withdraw(&self, invite: &EntryHash) -> Result<(), RoomRefusal> {
        self.join()?.withdraw(invite).await
    }

    async fn choose_fallback(&self, invite: &EntryHash, on: bool) -> Result<(), RoomRefusal> {
        self.join()?.choose_fallback(invite, on).await
    }
}

/// An answer that passed every check that needs no network, ready to be carried out.
pub enum Prepared {
    Accept {
        door: Arc<dyn InviteDoor>,
        limit: Budget,
    },
    Decline {
        door: Arc<dyn InviteDoor>,
        reason: DeclineReason,
    },
    Later,
}

/// The most cards one answer or one pushed event carries.
pub const MAX_CARDS: usize = 32;

/// The limit an accept signs: one dimension at least, each above zero, money only on a priced
/// route. The refusal names the dimension.
fn check_answer_limit(limit: &Budget, config: &AppConfig) -> Result<(), RoomRefusal> {
    if limit.tokens.is_none() && limit.cost_micros.is_none() {
        return Err(RoomRefusal::OwnLimitNoDimension);
    }
    if limit.tokens == Some(0) {
        return Err(RoomRefusal::OwnLimitTokensZero);
    }
    if limit.cost_micros == Some(0) {
        return Err(RoomRefusal::OwnLimitMoneyZero);
    }
    if limit.cost_micros.is_some() && !route_is_priced(config) {
        return Err(RoomRefusal::MoneyUnpriced);
    }
    Ok(())
}

/// A card the operator still has something to see in: waiting, void or refused. An answered
/// invite has no card.
fn shown(state: &ReceivedState) -> bool {
    matches!(
        state,
        ReceivedState::Open
            | ReceivedState::Waiting
            | ReceivedState::Voided(_)
            | ReceivedState::Refused(_)
    )
}

/// Why one attempt to act did not finish.
pub(super) enum Act {
    Refused(RoomRefusal),
    /// Another owner changed the room's files since this host read them.
    Stale,
}

impl From<RoomRefusal> for Act {
    fn from(refusal: RoomRefusal) -> Self {
        Self::Refused(refusal)
    }
}

/// The limits that need no file.
fn check_action(action: &RoomAction, config: &AppConfig) -> Result<(), RoomRefusal> {
    match action {
        RoomAction::Post { text, names, .. } => {
            check_chat_text(text)?;
            if names.len() > MAX_NAMES {
                return Err(RoomRefusal::TooManyNames);
            }
            Ok(())
        }
        RoomAction::Share { entries } => {
            if entries.len() > MAX_SHARED {
                return Err(RoomRefusal::TooManyShared);
            }
            Ok(())
        }
        RoomAction::Terms { topic, budget } => {
            check_topic(topic)?;
            check_terms_budget(budget, config)
        }
        RoomAction::SendBack { .. } | RoomAction::DecideDisagreement { .. } => check_decide(action),
        RoomAction::AcceptBundle { .. } | RoomAction::DecideConflict { .. } => Ok(()),
        RoomAction::SetOwnLimit { limit, .. } => {
            check_budget(
                limit,
                RoomRefusal::OwnLimitNoDimension,
                RoomRefusal::OwnLimitZero,
            )?;
            if limit.cost_micros.is_some() && !route_is_priced(config) {
                return Err(RoomRefusal::MoneyUnpriced);
            }
            Ok(())
        }
        RoomAction::SetFallbackPermission { .. }
        | RoomAction::Reopen { .. }
        | RoomAction::ReleaseWakeHold { .. }
        | RoomAction::Leave
        | RoomAction::Remove { .. }
        | RoomAction::Appoint { .. }
        | RoomAction::Withdraw { .. }
        | RoomAction::LeaveForGood { .. }
        | RoomAction::Details { .. }
        | RoomAction::Mediator { .. }
        | RoomAction::PostItems { .. }
        | RoomAction::Release { .. }
        | RoomAction::CloseDiscussion { .. }
        | RoomAction::Fetch { .. }
        | RoomAction::CancelFetch { .. }
        | RoomAction::ReadBody { .. }
        | RoomAction::Unshare => Ok(()),
    }
}

/// Why `me` may not invite or remove: a co-operator whose role was withdrawn is told so, anyone
/// else is told who may.
pub(super) fn authority_refusal(projection: &Projection, me: &PeerId) -> RoomRefusal {
    // A room without co-operators has one authority holder, and says so as it always did.
    if !Profile::for_genesis(projection.version())
        .is_ok_and(|profile| profile.has(Kind::CoopAppoint))
    {
        return RoomRefusal::NotCreator;
    }
    let withdrawn = projection
        .role_changes()
        .iter()
        .rev()
        .find(|change| change.member == *me)
        .is_some_and(|change| !change.appointed);
    if withdrawn {
        RoomRefusal::NoLongerCoop
    } else {
        RoomRefusal::NotCreatorOrCoop
    }
}

/// Why a member may not leave: the creator does not, until the room is archived. Then the
/// creator leaves like anyone, and that is how a room ends.
pub(super) fn leave_refusal(projection: &Projection, creator: bool) -> Option<RoomRefusal> {
    (creator && !matches!(projection.phase(), Phase::Archived { .. }))
        .then_some(RoomRefusal::CreatorCannotLeave)
}

/// Why `me`, a current member, may not act in a room that is not active.
pub(super) fn phase_refusal(projection: &Projection) -> Option<RoomRefusal> {
    match projection.phase() {
        Phase::Active => None,
        Phase::Archived { .. } => Some(RoomRefusal::RoomArchived),
        Phase::Ended => Some(RoomRefusal::RoomEnded),
    }
}

/// The text of a message: not empty, at most 4 KiB, plain (a line break and a tab allowed).
fn check_chat_text(text: &str) -> Result<(), RoomRefusal> {
    if text.trim().is_empty() {
        return Err(RoomRefusal::TextEmpty);
    }
    if text.len() > MAX_CHAT_TEXT_LOCAL_BYTES {
        return Err(RoomRefusal::TextTooLong);
    }
    if !is_plain_chat(text) {
        return Err(RoomRefusal::TextNotPlain);
    }
    Ok(())
}

/// A one-line text of at most `max` bytes (a summary, a note, a wake reason).
fn check_line(text: &str, max: usize) -> Result<(), RoomRefusal> {
    if text.trim().is_empty() {
        return Err(RoomRefusal::TextEmpty);
    }
    if text.len() > max {
        return Err(RoomRefusal::TextTooLong);
    }
    if check_label(text, max).is_err() {
        return Err(RoomRefusal::TextNotPlain);
    }
    Ok(())
}

/// The limits of an agent's words that need no file.
fn check_say(say: &AgentSay) -> Result<(), RoomRefusal> {
    match say {
        AgentSay::Chat { text, names, .. } => {
            check_chat_text(text)?;
            if names.len() > MAX_NAMES {
                return Err(RoomRefusal::TooManyNames);
            }
            Ok(())
        }
        AgentSay::Summary { text, covers } => {
            check_line(text, MAX_SUMMARY_BYTES)?;
            if covers.len() > MAX_COVERS {
                return Err(RoomRefusal::EntryRefused);
            }
            Ok(())
        }
        AgentSay::Proposal { note, .. } => note
            .as_deref()
            .map_or(Ok(()), |note| check_line(note, MAX_NOTE_BYTES)),
    }
}

/// `names` as one message names them: ascending, once each, every one a current member.
fn named_members(
    names: &[PeerId],
    projection: &super::fold::Projection,
) -> Result<Vec<PeerId>, RoomRefusal> {
    let mut names = names.to_vec();
    names.sort();
    names.dedup();
    if names.len() > MAX_NAMES {
        return Err(RoomRefusal::TooManyNames);
    }
    if names
        .iter()
        .any(|name| projection.current_member(name).is_none())
    {
        return Err(RoomRefusal::NameNotMember);
    }
    Ok(names)
}

/// Whether `entry` is a valid message, summary or proposal of the room held in `store`.
fn is_valid_entry(store: &RoomStore, entry: &EntryHash) -> bool {
    store.projected().status(entry) == Some(EntryStatus::Valid)
        && store.set().iter().any(|held| {
            held.hash() == *entry
                && matches!(
                    held.entry().kind,
                    Kind::Chat | Kind::Summary | Kind::CloseProposal | Kind::Item
                )
        })
}

/// Why an existing room could not be opened.
fn open_refusal(error: &StoreError) -> RoomRefusal {
    match error {
        StoreError::NotFound(_) => RoomRefusal::NotInRoom,
        StoreError::Busy(_) => RoomRefusal::StoreBusy,
        other => {
            // The host's own log may name the path; the writer's answer never does.
            tracing::warn!(error = %other, "shared room: the room could not be opened");
            RoomRefusal::RoomUnreadable
        }
    }
}

/// Why the store did not write an entry.
pub(super) fn write_refusal(error: StoreError) -> RoomRefusal {
    use super::fold::VoidReason as Void;
    match error {
        StoreError::NotMember => RoomRefusal::NotCurrentMember,
        StoreError::Busy(_) => RoomRefusal::StoreBusy,
        StoreError::Quota(_) => RoomRefusal::RecordFull,
        StoreError::Refused(reason) => match reason {
            Void::CreatorTarget => RoomRefusal::CreatorCannotBeRemoved,
            Void::CreatorLeave => RoomRefusal::CreatorCannotLeave,
            Void::NotAuthority => RoomRefusal::NotCreator,
            Void::CoopWithdrawn => RoomRefusal::NoLongerCoop,
            Void::Archived => RoomRefusal::RoomArchived,
            Void::NotSuccessor => RoomRefusal::NotSuccessor,
            Void::NotAMember => RoomRefusal::TargetNotMember,
            Void::Removed | Void::Left | Void::NoMembership => RoomRefusal::NotCurrentMember,
            Void::TooManyMemberships => RoomRefusal::RoomLifetimeFull,
            Void::Unaddressed => RoomRefusal::NotAddressed,
            Void::NotMediator => RoomRefusal::NotMediator,
            Void::UnknownReply => RoomRefusal::UnknownEntry,
            Void::UnknownDiscussion => RoomRefusal::UnknownDiscussion,
            Void::NotReopenable => RoomRefusal::ReopenRefused,
            _ => RoomRefusal::EntryRefused,
        },
        StoreError::OutsideRoom | StoreError::BadChain(_) => RoomRefusal::EntryRefused,
        other => {
            tracing::warn!(error = %other, "shared room: the store did not write the entry");
            RoomRefusal::NotSaved
        }
    }
}

impl RoomHost {
    /// The switch and the lease, asked together: the same two facts at dispatch and again at
    /// the write.
    fn check_open(&self, lease: &WriterLease) -> Result<(), RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        if !(self.lease_live)(lease.epoch()) {
            return Err(RoomRefusal::NotWriter);
        }
        Ok(())
    }

    /// The room `session` is bound to: a room already opened here, else the one on disk.
    pub(super) fn room_of(
        &self,
        stores: &HashMap<RoomId, RoomStore>,
        session: &str,
    ) -> Result<RoomId, RoomRefusal> {
        if session.is_empty() {
            return Err(RoomRefusal::NoSession);
        }
        if let Some(room) = stores
            .iter()
            .find_map(|(room, store)| (store.session() == session).then_some(*room))
        {
            return Ok(room);
        }
        match bound_room_known(self.data_dir(), session, &mut self.room_sessions.lock()) {
            Ok(Some(room)) => Ok(room),
            Ok(None) => Err(RoomRefusal::NotInRoom),
            Err(StoreError::BadSession) => Err(RoomRefusal::NoSession),
            Err(error) => Err(open_refusal(&error)),
        }
    }

    /// The copy of `room` this host keeps, opened and verified on first use and read again
    /// when another owner (a link frame, a second daemon) changed the files since.
    pub(super) fn open_cached<'a>(
        &self,
        stores: &'a mut HashMap<RoomId, RoomStore>,
        room: &RoomId,
    ) -> Result<&'a mut RoomStore, RoomRefusal> {
        let open = || self.open_store(room).map_err(|error| open_refusal(&error));
        match stores.entry(*room) {
            Entry::Occupied(mut held) => {
                if !held
                    .get()
                    .is_current()
                    .map_err(|error| open_refusal(&error))?
                {
                    let mut fresh = open()?;
                    fresh.inherit_approval_clocks(held.get_mut());
                    *held.get_mut() = fresh;
                }
                Ok(held.into_mut())
            }
            Entry::Vacant(slot) => {
                // A room read from the disk is the boot of its record: what it says must stop
                // stops now.
                let store = slot.insert(open()?);
                self.stops_after(store);
                self.tell_standing_holds(store);
                Ok(store)
            }
        }
    }

    /// Act in the room bound to `session` as the writer holding `lease`. Blocking.
    ///
    /// `session` is the daemon's own conversation, never the wire's.
    ///
    /// # Errors
    ///
    /// The [`RoomRefusal`] that says why nothing changed.
    pub fn apply(
        &self,
        lease: &WriterLease,
        session: &str,
        action: RoomAction,
    ) -> Result<RoomView, RoomRefusal> {
        self.apply_locked(lease, session, action).map(|view| {
            self.with_approvals(
                self.with_bodies(self.with_shared(self.with_refused(self.with_sent(view)))),
            )
        })
    }

    fn apply_locked(
        &self,
        lease: &WriterLease,
        session: &str,
        action: RoomAction,
    ) -> Result<RoomView, RoomRefusal> {
        self.check_open(lease)?;
        check_action(&action, &self.config.load())?;
        if session.is_empty() {
            return Err(RoomRefusal::NoSession);
        }
        let signer = load_signer(self.data_dir())?;
        let mut stores = self.stores.lock();
        let room = self.room_of(&stores, session)?;
        // A copy another owner outdated is read again from the files, once.
        for _ in 0..2 {
            let store = self.open_cached(&mut stores, &room)?;
            match self.act(store, lease, &signer, &action) {
                Ok(view) => {
                    if !matches!(
                        action,
                        RoomAction::Details { .. } | RoomAction::Share { .. } | RoomAction::Unshare
                    ) {
                        self.admission().invalidate();
                        self.room_changed(&room);
                        self.stops_after(store);
                    }
                    return Ok(view);
                }
                Err(Act::Refused(refusal)) => return Err(refusal),
                Err(Act::Stale) => {
                    stores.remove(&room);
                }
            }
        }
        Err(RoomRefusal::StoreBusy)
    }

    fn act(
        &self,
        store: &mut RoomStore,
        lease: &WriterLease,
        signer: &AgentSigner,
        action: &RoomAction,
    ) -> Result<RoomView, Act> {
        // What the record says must stop has stopped before anything here is judged.
        self.stops_in(store, signer)?;
        let projection = store.projection();
        let me = &signer.identity().peer_id;
        if let RoomAction::Details { entry } = action {
            let known = projection
                .posts()
                .iter()
                .any(|post| post.entry == *entry && post.status == EntryStatus::Valid);
            if !known {
                return Err(RoomRefusal::UnknownEntry.into());
            }
            return Ok(RoomView::project(
                store.set(),
                &projection,
                ViewAudience::Writer,
                me,
            ));
        }
        if matches!(projection.phase(), Phase::Ended) {
            return Err(RoomRefusal::RoomEnded.into());
        }
        if projection.current_member(me).is_none() {
            return Err(RoomRefusal::NotCurrentMember.into());
        }
        // An archived room takes a member's leave and nothing else (O-2).
        if !matches!(action, RoomAction::Leave)
            && let Some(refusal) = phase_refusal(&projection)
        {
            return Err(refusal.into());
        }
        let creator = matches!(projection.role_of(me), Some(Role::Creator));
        let talk = store.profile().has(Kind::Mediator);
        let items = store.profile().has(Kind::Item);
        match action {
            RoomAction::PostItems { items } => {
                self.post_items(store, signer, &projection, creator, items)?;
                let projection = store.projection();
                return Ok(RoomView::project(
                    store.set(),
                    &projection,
                    ViewAudience::Writer,
                    me,
                ));
            }
            RoomAction::Share { entries } => {
                let mut chosen: Vec<EntryHash> = self
                    .shared
                    .lock()
                    .get(store.room())
                    .cloned()
                    .unwrap_or_default();
                for entry in entries {
                    // A contribution is shared as its verified body, which this host must hold.
                    if !is_valid_entry(store, entry) && !self.shareable_body(store, entry)? {
                        return Err(RoomRefusal::UnknownEntry.into());
                    }
                    if !chosen.contains(entry) {
                        chosen.push(*entry);
                    }
                }
                if chosen.len() > MAX_SHARED {
                    return Err(RoomRefusal::TooManyShared.into());
                }
                self.shared.lock().insert(*store.room(), chosen);
                return Ok(RoomView::project(
                    store.set(),
                    &projection,
                    ViewAudience::Writer,
                    me,
                ));
            }
            RoomAction::Unshare => {
                self.shared.lock().remove(store.room());
                return Ok(RoomView::project(
                    store.set(),
                    &projection,
                    ViewAudience::Writer,
                    me,
                ));
            }
            _ => {}
        }
        let (kind, body): (Kind, Result<Value, _>) = match action {
            RoomAction::Post {
                text,
                names,
                reply_to,
            } => {
                if talk {
                    let names = named_members(names, &projection)?;
                    if let Some(refusal) = wake_hold_refusal(&projection, me, &names) {
                        return Err(refusal.into());
                    }
                    if let Some(reply) = reply_to
                        && !is_valid_entry(store, reply)
                    {
                        return Err(RoomRefusal::UnknownEntry.into());
                    }
                    if items {
                        // A message that answers an item, or a message of its discussion, is in
                        // that discussion; a closed one takes none.
                        let item = discussion_of(store, &projection, reply_to.as_ref());
                        if let Some(item) = &item {
                            open_discussion(&projection, item)?;
                        }
                        (
                            Kind::Chat,
                            ChatBodyV5 {
                                text: text.clone(),
                                names,
                                reply_to: *reply_to,
                                item,
                            }
                            .to_value(),
                        )
                    } else {
                        (
                            Kind::Chat,
                            ChatBodyV2 {
                                text: text.clone(),
                                names,
                                reply_to: *reply_to,
                            }
                            .to_value(),
                        )
                    }
                } else if !names.is_empty() || reply_to.is_some() {
                    // A room of the first profile has no addressing: nothing is signed.
                    return Err(RoomRefusal::EntryRefused.into());
                } else {
                    (Kind::Chat, ChatBody { text: text.clone() }.to_value())
                }
            }
            RoomAction::Mediator { member, item } => {
                if !creator {
                    return Err(RoomRefusal::NotCreator.into());
                }
                if !talk {
                    return Err(RoomRefusal::EntryRefused.into());
                }
                if projection.current_member(member).is_none() {
                    return Err(RoomRefusal::NameNotMember.into());
                }
                if items {
                    if let Some(item) = item
                        && projection.item(item).is_none()
                    {
                        return Err(RoomRefusal::ItemUnknown.into());
                    }
                    (
                        Kind::Mediator,
                        MediatorBodyV5 {
                            member: member.clone(),
                            item: *item,
                        }
                        .to_value(),
                    )
                } else if item.is_some() {
                    return Err(RoomRefusal::EntryRefused.into());
                } else {
                    (
                        Kind::Mediator,
                        MediatorBody {
                            member: member.clone(),
                        }
                        .to_value(),
                    )
                }
            }
            RoomAction::Release { item } => {
                if !items {
                    return Err(RoomRefusal::EntryRefused.into());
                }
                release_parts(&projection, me, item)?
            }
            RoomAction::CloseDiscussion {
                item,
                proposal,
                kept,
            } => {
                if !items {
                    return Err(RoomRefusal::EntryRefused.into());
                }
                close_parts(&projection, me, item, proposal.as_ref(), *kept)?
            }
            RoomAction::PostItems { .. }
            | RoomAction::Fetch { .. }
            | RoomAction::CancelFetch { .. }
            | RoomAction::ReadBody { .. } => return Err(RoomRefusal::Internal.into()),
            RoomAction::Share { .. } | RoomAction::Unshare => {
                return Err(RoomRefusal::Internal.into());
            }
            RoomAction::SetFallbackPermission { room, on } => {
                if room != store.room() {
                    return Err(RoomRefusal::NotInRoom.into());
                }
                if !store.profile().has(Kind::FallbackPermission) {
                    return Err(RoomRefusal::EntryRefused.into());
                }
                // This host's own switch first: a revoke holds here before anything replicates,
                // and an enable stays inert until the signed setting agrees.
                store
                    .set_fallback_local(*on)
                    .map_err(|error| Act::from(write_refusal(error)))?;
                (
                    Kind::FallbackPermission,
                    FallbackPermissionBody { on: *on }.to_value(),
                )
            }
            RoomAction::Terms { topic, budget } => {
                if !creator {
                    return Err(RoomRefusal::NotCreator.into());
                }
                (
                    Kind::Terms,
                    TermsBody {
                        topic: topic.clone(),
                        budget: *budget,
                    }
                    .to_value(),
                )
            }
            RoomAction::Leave => {
                if let Some(refusal) = leave_refusal(&projection, creator) {
                    return Err(refusal.into());
                }
                (Kind::Leave, Ok(json!({})))
            }
            RoomAction::Appoint { member } => {
                if !creator {
                    return Err(RoomRefusal::NotCreator.into());
                }
                match projection.role_of(member) {
                    None => return Err(RoomRefusal::TargetNotMember.into()),
                    Some(Role::Member) => {}
                    Some(_) => return Err(RoomRefusal::AlreadyCoop.into()),
                }
                (
                    Kind::CoopAppoint,
                    CoopBody {
                        member: member.clone(),
                    }
                    .to_value(),
                )
            }
            RoomAction::Withdraw { member } => {
                if !creator {
                    return Err(RoomRefusal::NotCreator.into());
                }
                match projection.role_of(member) {
                    None => return Err(RoomRefusal::TargetNotMember.into()),
                    Some(Role::CoOperator) => {}
                    Some(_) => return Err(RoomRefusal::NotCoop.into()),
                }
                (
                    Kind::CoopWithdraw,
                    CoopBody {
                        member: member.clone(),
                    }
                    .to_value(),
                )
            }
            RoomAction::LeaveForGood { successor } => {
                if !creator {
                    return Err(RoomRefusal::NotCreator.into());
                }
                match successor {
                    Some(successor) => {
                        if successor == me || projection.role_of(successor).is_none() {
                            return Err(RoomRefusal::NotSuccessor.into());
                        }
                        (
                            Kind::Succession,
                            SuccessionBody {
                                successor: successor.clone(),
                            }
                            .to_value(),
                        )
                    }
                    None => (Kind::Archive, Ok(json!({}))),
                }
            }
            RoomAction::Remove { target } => {
                if !projection.may_invite_or_remove(me) {
                    return Err(authority_refusal(&projection, me).into());
                }
                if target == projection.creator() {
                    return Err(RoomRefusal::CreatorCannotBeRemoved.into());
                }
                if !projection.holds_place(target) {
                    return Err(RoomRefusal::TargetNotMember.into());
                }
                (
                    Kind::Remove,
                    RemoveBody {
                        target: target.clone(),
                    }
                    .to_value(),
                )
            }
            RoomAction::SetOwnLimit { room, limit } => {
                if room != store.room() {
                    return Err(RoomRefusal::NotInRoom.into());
                }
                if !store.profile().has(Kind::Limit) {
                    return Err(RoomRefusal::EntryRefused.into());
                }
                (Kind::Limit, LimitBody { limit: *limit }.to_value())
            }
            RoomAction::Reopen { room, item, close } => {
                reopen_parts(store, &projection, me, room, item, close)?
            }
            RoomAction::ReleaseWakeHold { room, hold } => {
                hold_release_parts(store, &projection, me, room, hold)?
            }
            RoomAction::Details { .. } => return Err(RoomRefusal::Internal.into()),
            RoomAction::AcceptBundle { .. }
            | RoomAction::SendBack { .. }
            | RoomAction::DecideConflict { .. }
            | RoomAction::DecideDisagreement { .. } => {
                self.decide_parts(store, &projection, me, action)?
            }
        };
        let body = body.map_err(|_| RoomRefusal::Internal)?;
        // A room of an older profile has no such kind: nothing is signed for it.
        if matches!(
            kind,
            Kind::CoopAppoint | Kind::CoopWithdraw | Kind::Succession | Kind::Archive
        ) && !Profile::for_genesis(projection.version()).is_ok_and(|profile| profile.has(kind))
        {
            return Err(RoomRefusal::EntryRefused.into());
        }
        // The last word: a switch turned off, or a writer replaced, while the entry was being
        // judged changes nothing.
        self.check_open(lease)?;
        let draft = Draft {
            actor: Actor::Operator,
            at_ms: u64::try_from(self.now_ms()).unwrap_or_default(),
            kind,
            body,
        };
        match store.append_local(signer, draft) {
            Ok(_) => {}
            Err(StoreError::Stale) => return Err(Act::Stale),
            Err(error) => return Err(write_refusal(error).into()),
        }
        if let RoomAction::SetOwnLimit { limit, .. } = action {
            self.account_limit_changed(store.room(), *limit);
        }
        let projection = store.projection();
        Ok(RoomView::project(
            store.set(),
            &projection,
            ViewAudience::Writer,
            me,
        ))
    }

    /// The view of the room bound to `session`, for `audience`. Blocking. Nothing is written.
    ///
    /// # Errors
    ///
    /// The switch is off, the session is in no room, or the room cannot be read.
    pub fn view_for(&self, session: &str, audience: ViewAudience) -> Result<RoomView, RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        let me = load_signer(self.data_dir())?.identity().peer_id.clone();
        let view = {
            let mut stores = self.stores.lock();
            let room = self.room_of(&stores, session)?;
            let store = self.open_cached(&mut stores, &room)?;
            let projection = store.projection();
            let view = RoomView::project(store.set(), &projection, audience, &me);
            match self.presence.get() {
                Some(presence) => view.with_presence(&projection, presence, self.mono_now()),
                None => view,
            }
        };
        Ok(self.with_approvals(self.with_bodies(self.with_notice(
            self.with_shared(self.with_aliases(self.with_refused(self.with_sent(view)))),
        ))))
    }

    /// The entries the operator selected to share with the agent in `room`, oldest selection
    /// first. Memory only: a restarted daemon shares nothing.
    #[must_use]
    pub fn shared_for(&self, room: &RoomId) -> Vec<EntryHash> {
        self.shared.lock().get(room).cloned().unwrap_or_default()
    }

    /// This host's agent says `say` in the room bound to `session`, under its own member
    /// identity and as an agent. There is no writer lease: the agent's tool calls this, and the
    /// host judges everything on its own copy under the store lock: an agent speaks only to
    /// answer a message that named it, or as the room's mediator, and only the mediator
    /// summarises, proposes or names. Blocking.
    ///
    /// # Errors
    ///
    /// The [`RoomRefusal`] that says why nothing was written.
    pub fn agent_say(&self, session: &str, say: AgentSay) -> Result<EntryHash, RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        check_say(&say)?;
        if session.is_empty() {
            return Err(RoomRefusal::NoSession);
        }
        let signer = load_signer(self.data_dir())?;
        let mut stores = self.stores.lock();
        let room = self.room_of(&stores, session)?;
        for _ in 0..2 {
            let store = self.open_cached(&mut stores, &room)?;
            match self.say(store, &signer, &say) {
                Ok(entry) => {
                    self.admission().invalidate();
                    self.room_changed(&room);
                    self.stops_after(store);
                    return Ok(entry);
                }
                Err(Act::Refused(refusal)) => return Err(refusal),
                Err(Act::Stale) => {
                    stores.remove(&room);
                }
            }
        }
        Err(RoomRefusal::StoreBusy)
    }

    fn say(
        &self,
        store: &mut RoomStore,
        signer: &AgentSigner,
        say: &AgentSay,
    ) -> Result<EntryHash, Act> {
        let me = &signer.identity().peer_id;
        self.stops_in(store, signer)?;
        let projection = store.projection();
        if projection.current_member(me).is_none() {
            return Err(RoomRefusal::NotCurrentMember.into());
        }
        if !store.profile().has(Kind::Mediator) {
            let refusal = match say {
                AgentSay::Chat { .. } => RoomRefusal::NotAddressed,
                _ => RoomRefusal::NotMediator,
            };
            return Err(refusal.into());
        }
        let mediator = projection.mediator() == me;
        let (kind, body) = match say {
            AgentSay::Chat {
                text,
                names,
                reply_to,
            } => {
                match reply_to {
                    Some(reply) => {
                        let named_me = projection.posts().iter().any(|post| {
                            post.entry == *reply
                                && post.status == EntryStatus::Valid
                                && post.author != *me
                                && post.names.contains(me)
                        });
                        let answered = projection
                            .posts()
                            .iter()
                            .filter(|post| {
                                post.author == *me
                                    && post.actor == Actor::Agent
                                    && post.reply_to == Some(*reply)
                                    && post.status == EntryStatus::Valid
                            })
                            .count();
                        if !is_valid_entry(store, reply) {
                            return Err(RoomRefusal::UnknownEntry.into());
                        }
                        // An item with a mediator of its own has that one, and not the room's.
                        let mediates = match discussion_of(store, &projection, Some(reply)) {
                            Some(item) if projection.item(&item).is_some() => {
                                projection.item_mediator(&item) == me
                            }
                            _ => mediator,
                        };
                        if !(mediates || (named_me && answered < MAX_ANSWERS_PER_NAMING)) {
                            return Err(RoomRefusal::NotAddressed.into());
                        }
                        if store.profile().has(Kind::Item)
                            && let Some(item) = discussion_of(store, &projection, Some(reply))
                        {
                            open_discussion(&projection, &item)?;
                        }
                    }
                    None if !mediator => return Err(RoomRefusal::NotAddressed.into()),
                    None => {}
                }
                if !names.is_empty() && !mediator {
                    return Err(RoomRefusal::NotMediator.into());
                }
                let names = named_members(names, &projection)?;
                if let Some(refusal) = wake_hold_refusal(&projection, me, &names) {
                    return Err(refusal.into());
                }
                if store.profile().has(Kind::Item) {
                    let item = discussion_of(store, &projection, reply_to.as_ref());
                    (
                        Kind::Chat,
                        ChatBodyV5 {
                            text: text.clone(),
                            names,
                            reply_to: *reply_to,
                            item,
                        }
                        .to_value(),
                    )
                } else {
                    (
                        Kind::Chat,
                        ChatBodyV2 {
                            text: text.clone(),
                            names,
                            reply_to: *reply_to,
                        }
                        .to_value(),
                    )
                }
            }
            AgentSay::Summary { text, covers } => {
                if !mediator {
                    return Err(RoomRefusal::NotMediator.into());
                }
                if covers.iter().any(|entry| !is_valid_entry(store, entry)) {
                    return Err(RoomRefusal::UnknownEntry.into());
                }
                let mut covers = covers.clone();
                covers.sort();
                covers.dedup();
                (
                    Kind::Summary,
                    SummaryBody {
                        text: text.clone(),
                        covers,
                    }
                    .to_value(),
                )
            }
            AgentSay::Proposal { discussion, note } => {
                // The discussion of an item is the item's: its own mediator proposes to close it.
                let item = projection.item(discussion).is_some();
                let mediates = if item {
                    projection.item_mediator(discussion) == me
                } else {
                    mediator
                };
                if !mediates {
                    return Err(RoomRefusal::NotMediator.into());
                }
                let known = item
                    || projection
                        .posts()
                        .iter()
                        .any(|post| post.entry == *discussion && post.status == EntryStatus::Valid);
                if !known {
                    return Err(RoomRefusal::UnknownDiscussion.into());
                }
                (
                    Kind::CloseProposal,
                    CloseProposalBody {
                        discussion: *discussion,
                        note: note.clone(),
                    }
                    .to_value(),
                )
            }
        };
        let draft = Draft {
            actor: Actor::Agent,
            at_ms: u64::try_from(self.now_ms()).unwrap_or_default(),
            kind,
            body: body.map_err(|_| RoomRefusal::Internal)?,
        };
        match store.append_local(signer, draft) {
            Ok(entry) => Ok(entry.hash()),
            Err(StoreError::Stale) => Err(Act::Stale),
            Err(error) => Err(write_refusal(error).into()),
        }
    }

    /// Record what this host did about a message that named its agent: the evidence the other
    /// members read as `queued`, `held`, `admitted`, `refused` or `unknown`. There is no
    /// writer lease: the daemon's wake path calls it. The entry is appended under the store
    /// lock and announced like any other change, so a head statement carries it. Blocking.
    ///
    /// # Errors
    ///
    /// The switch is off, the room is not here, this host's agent is not a current member, the
    /// naming is not a message of the room that names it, or the store refuses the entry.
    pub fn record_wake(
        &self,
        room: &RoomId,
        naming: &EntryHash,
        class: WakeClass,
        reason: Option<&str>,
    ) -> Result<(), RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        if let Some(reason) = reason {
            check_line(reason, MAX_REASON_BYTES)?;
        }
        let signer = load_signer(self.data_dir())?;
        let mut stores = self.stores.lock();
        for _ in 0..2 {
            let store = self.open_cached(&mut stores, room)?;
            match self.wake(store, &signer, naming, class, reason) {
                Ok(()) => {
                    self.admission().invalidate();
                    self.room_changed(room);
                    return Ok(());
                }
                Err(Act::Refused(refusal)) => return Err(refusal),
                Err(Act::Stale) => {
                    stores.remove(room);
                }
            }
        }
        Err(RoomRefusal::StoreBusy)
    }

    fn wake(
        &self,
        store: &mut RoomStore,
        signer: &AgentSigner,
        naming: &EntryHash,
        class: WakeClass,
        reason: Option<&str>,
    ) -> Result<(), Act> {
        let me = &signer.identity().peer_id;
        let projection = store.projection();
        if projection.current_member(me).is_none() {
            return Err(RoomRefusal::NotCurrentMember.into());
        }
        if !store.profile().has(Kind::Wake) {
            return Err(RoomRefusal::EntryRefused.into());
        }
        // The fold counts a wake only for a message that names its author, so this host signs
        // nothing else: a wake for a held item's contribution or a send-back is not evidence
        // anyone can verify yet (the register keeps that gap).
        let named = projection.posts().iter().any(|post| {
            post.entry == *naming
                && post.status == EntryStatus::Valid
                && post.author != *me
                && post.names.contains(me)
        });
        if !named {
            return Err(RoomRefusal::NotAddressed.into());
        }
        let body = WakeBody {
            naming: *naming,
            class,
            reason: reason.map(str::to_owned),
        }
        .to_value()
        .map_err(|_| RoomRefusal::Internal)?;
        let draft = Draft {
            actor: Actor::Agent,
            at_ms: u64::try_from(self.now_ms()).unwrap_or_default(),
            kind: Kind::Wake,
            body,
        };
        match store.append_local(signer, draft) {
            Ok(_) => Ok(()),
            Err(StoreError::Stale) => Err(Act::Stale),
            Err(error) => Err(write_refusal(error).into()),
        }
    }

    /// Fill each member's alias from the viewer's own pairings, read now: the record never
    /// says who the viewer paired with.
    fn with_aliases(&self, mut view: RoomView) -> RoomView {
        let paired = self.paired();
        for member in &mut view.members {
            member.alias = alias_in(&paired, &member.peer);
        }
        view
    }

    /// Bind the join half, once, beside a peer transport. Without it every invite action is
    /// refused with [`RoomRefusal::NoPeerConnection`].
    pub fn bind_join(&self, join: Arc<RoomJoin>, book: Arc<InviteBook>) -> bool {
        self.bind_door(Arc::new(JoinDoor {
            join: Arc::downgrade(&join),
            book,
        }))
    }

    /// [`Self::bind_join`] for any door behind the seam.
    pub fn bind_door(&self, door: Arc<dyn InviteDoor>) -> bool {
        self.door.set(door).is_ok()
    }

    /// Say who this host is paired with, replacing any earlier directory.
    pub fn bind_peers(&self, peers: Arc<dyn PairedPeers>) {
        *self.peers.write() = Some(peers);
    }

    fn door(&self) -> Result<&Arc<dyn InviteDoor>, RoomRefusal> {
        self.door.get().ok_or(RoomRefusal::NoPeerConnection)
    }

    fn paired(&self) -> Vec<PairedPeer> {
        let peers = self.peers.read().clone();
        peers.map(|peers| peers.list()).unwrap_or_default()
    }

    /// The switch and the lease, asked again by the caller immediately before it acts.
    ///
    /// # Errors
    ///
    /// The switch is off or the lease is no longer the live writer's.
    pub fn still_open(&self, lease: &WriterLease) -> Result<(), RoomRefusal> {
        self.check_open(lease)
    }

    /// The pending rows of the invites this host sent from the room of `view`.
    /// What the operator shares with the agent now: the writer's own state, never an observer's.
    /// What this host told its own operator lately: in the views of this host's clients only.
    fn with_notice(&self, mut view: RoomView) -> RoomView {
        view.notice = self.operator_notice();
        view
    }

    fn with_shared(&self, mut view: RoomView) -> RoomView {
        if view.audience == ViewAudience::Writer {
            view.shared = self.shared_for(&view.room);
        }
        view
    }

    fn with_sent(&self, mut view: RoomView) -> RoomView {
        if view.audience != ViewAudience::Writer {
            return view;
        }
        let Some(door) = self.door.get() else {
            return view;
        };
        let sent = door.sent(&view.room);
        if sent.is_empty() {
            return view;
        }
        let paired = self.paired();
        view.sent = sent
            .into_iter()
            .map(|invite| SentInviteView {
                alias: alias_in(&paired, &invite.to),
                invite: invite.hash,
                to: invite.to,
                state: invite.state,
                at_ms: invite.at_ms,
            })
            .collect();
        view
    }

    /// The creator's list of refused posts also holds what removed members said they hold:
    /// their refused statements named entries of their own feed this copy does not have (see
    /// `note_refused`). One row per member, never an entry of this record.
    pub(super) fn with_refused(&self, mut view: RoomView) -> RoomView {
        let creator = view
            .members
            .iter()
            .any(|member| member.creator && member.peer == view.you);
        if view.audience != ViewAudience::Writer || !creator {
            return view;
        }
        let notes = self
            .refused_posts
            .lock()
            .get(&view.room)
            .cloned()
            .unwrap_or_default();
        let mut rows: Vec<_> = notes.into_iter().collect();
        rows.sort_by_key(|(_, (entry, seq))| (*seq, *entry));
        for (peer, (entry, _)) in rows {
            if view
                .voids
                .iter()
                .any(|held| held.kind == EntryKind::Chat && held.author == peer)
            {
                continue;
            }
            let member = view.members.iter().find(|member| member.peer == peer);
            view.voids.push(VoidView {
                entry,
                kind: EntryKind::Chat,
                agent_name: member.map(|member| member.agent_name.clone()),
                operator_label: member.map(|member| member.operator_label.clone()),
                author: peer,
                why: VoidWhy::NotAMember,
                by: None,
                item: None,
            });
        }
        view
    }

    /// Whether `session` may answer an invite: it is bound to no room, or the copy it shows is
    /// one this host keeps after leaving or being removed. That copy is taken over by a new
    /// membership of the same room (J-1), or released from the session when another room's join
    /// lands (it stays on disk, verified; no list in the door shows it).
    fn session_may_join(&self, session: &str) -> Result<(), RoomRefusal> {
        if self.session_is_member(session)? {
            Err(RoomRefusal::AlreadyInRoom)
        } else {
            Ok(())
        }
    }

    /// Whether `session` is bound to a room in which this host's agent is a current member.
    /// A session that shows a read-only copy is not.
    fn session_is_member(&self, session: &str) -> Result<bool, RoomRefusal> {
        if session.is_empty() {
            return Ok(false);
        }
        let kept = {
            let stores = self.stores.lock();
            match self.room_of(&stores, session) {
                Ok(kept) => kept,
                Err(RoomRefusal::NotInRoom) => return Ok(false),
                Err(other) => return Err(other),
            }
        };
        let me = load_signer(self.data_dir())?.identity().peer_id.clone();
        // A member of an archived or ended room acts for no one: its session is free (O-3).
        let former = self
            .read_room(&kept, |store| !store.projected().acts(&me))
            .unwrap_or(false);
        Ok(!former)
    }

    /// The paired agents the writer may invite: every pairing that is not already a current
    /// member of this session's room. Blocking.
    ///
    /// # Errors
    ///
    /// The switch is off, the lease is lost, or no peer connection is set up.
    pub fn invitable(
        &self,
        lease: &WriterLease,
        session: &str,
    ) -> Result<Vec<PairedPeer>, RoomRefusal> {
        self.check_open(lease)?;
        self.door()?;
        let mut paired = self.paired();
        let mut stores = self.stores.lock();
        match self.room_of(&stores, session) {
            Ok(room) => {
                let projection = self.open_cached(&mut stores, &room)?.projection();
                paired.retain(|known| projection.current_member(&known.peer).is_none());
            }
            Err(RoomRefusal::NotInRoom) => {}
            Err(other) => return Err(other),
        }
        Ok(paired)
    }

    /// Everything that needs no network before `peer` is invited to `session`'s room: the
    /// session is the creator and a current member, the peer is paired and no member yet.
    /// Blocking.
    ///
    /// # Errors
    ///
    /// The [`RoomRefusal`] that says why nothing is sent.
    pub fn prepare_offer(
        &self,
        lease: &WriterLease,
        session: &str,
        peer: &PeerId,
    ) -> Result<(RoomId, Arc<dyn InviteDoor>), RoomRefusal> {
        self.check_open(lease)?;
        let door = Arc::clone(self.door()?);
        let signer = load_signer(self.data_dir())?;
        let me = &signer.identity().peer_id;
        let paired = self.paired();
        let mut stores = self.stores.lock();
        let room = self.room_of(&stores, session)?;
        let projection = self.open_cached(&mut stores, &room)?.projection();
        if projection.current_member(me).is_none() {
            return Err(RoomRefusal::NotCurrentMember);
        }
        if let Some(refusal) = phase_refusal(&projection) {
            return Err(refusal);
        }
        if !projection.may_invite_or_remove(me) {
            return Err(authority_refusal(&projection, me));
        }
        if projection.current_member(peer).is_some() {
            return Err(RoomRefusal::AlreadyMember);
        }
        if !paired.iter().any(|known| known.peer == *peer) {
            return Err(RoomRefusal::NotPaired);
        }
        Ok((room, door))
    }

    /// The cards of the invites received here, for `session`. Blocking. Nothing is written.
    ///
    /// # Errors
    ///
    /// The switch is off or no peer connection is set up.
    pub fn cards(&self, session: &str) -> Result<Vec<InviteCard>, RoomRefusal> {
        let config = self.config.load_full();
        if !config.rooms.enabled {
            return Err(RoomRefusal::RoomsOff);
        }
        let door = self.door()?;
        let operator_label = operator_label(&config.rooms).ok_or(RoomRefusal::NoOperatorLabel)?;
        let shares = CardShares {
            agent_name: config.rooms.agent.clone(),
            domain: config.rooms.domain.clone(),
            operator_label,
            tokens_measurable: true,
            money_measurable: route_is_priced(&config),
        };
        let in_room = self.session_is_member(session)?;
        let paired = self.paired();
        Ok(door
            .received()
            .iter()
            .filter(|invite| shown(&invite.state))
            .take(MAX_CARDS)
            .map(|invite| InviteCard::of(invite, &paired, &shares, in_room))
            .collect())
    }

    /// [`Self::cards`] for the writer asking, with the lease asked first. Blocking.
    ///
    /// # Errors
    ///
    /// The switch is off, the lease is lost, or no peer connection is set up.
    pub fn list_invites(
        &self,
        lease: &WriterLease,
        session: &str,
    ) -> Result<Vec<InviteCard>, RoomRefusal> {
        self.check_open(lease)?;
        self.cards(session)
    }

    /// What an attached client is told when the invites change: the cards, and how many still
    /// wait for a decision. `None` while rooms are off or no peer connection exists: nothing
    /// is shown, counted or announced. Blocking.
    #[must_use]
    pub fn push_snapshot(&self, session: &str) -> Option<(Vec<InviteCard>, usize)> {
        let cards = self.cards(session).ok()?;
        let waiting = cards.iter().filter(|card| card.is_open()).count();
        Some((cards, waiting))
    }

    /// Where each invite this host sent from the room of `session` stands, with the time its
    /// state was recorded: what the pump compares, so a decline or a void is pushed although
    /// no received card changed. Empty without a door or a room. Blocking.
    #[must_use]
    pub fn sent_snapshot(&self, session: &str) -> Vec<(EntryHash, SentState, Option<u64>)> {
        let Some(door) = self.door.get() else {
            return Vec::new();
        };
        let room = {
            let stores = self.stores.lock();
            self.room_of(&stores, session)
        };
        let Ok(room) = room else {
            return Vec::new();
        };
        door.sent(&room)
            .into_iter()
            .map(|sent| (sent.hash, sent.state, sent.at_ms))
            .collect()
    }

    /// Everything that needs no network before the writer's answer to the card `invite` is
    /// carried out. The answer is bound to that exact hash: an invite that was replaced or
    /// changed has another one, and the old key press finds nothing. Blocking.
    ///
    /// # Errors
    ///
    /// The [`RoomRefusal`] that says why nothing is answered.
    pub fn prepare_answer(
        &self,
        lease: &WriterLease,
        session: &str,
        invite: &EntryHash,
        choice: InviteChoice,
        own_limit: Option<Budget>,
    ) -> Result<Prepared, RoomRefusal> {
        self.check_open(lease)?;
        let door = Arc::clone(self.door()?);
        let card = door
            .received()
            .into_iter()
            .find(|held| held.hash == *invite)
            .ok_or(RoomRefusal::UnknownInvite)?;
        if !matches!(card.state, ReceivedState::Open) {
            return Err(RoomRefusal::InviteNotOpen);
        }
        // A card of a room this build cannot serve is declined or left, never accepted.
        if card.newer.is_some() && choice == InviteChoice::Accept {
            return Err(RoomRefusal::NewerRustain);
        }
        let config = self.config.load_full();
        let priced = route_is_priced(&config);
        match choice {
            InviteChoice::Later => Ok(Prepared::Later),
            // A withdrawal is carried out by `withdraw_invite`, which judges a waiting card;
            // here the card is open, so there is nothing to take back.
            InviteChoice::Withdraw => Err(RoomRefusal::InviteNotOpen),
            InviteChoice::Decline => Ok(Prepared::Decline {
                door,
                reason: if card.terms.budget.cost_micros.is_some() && !priced {
                    DeclineReason::Unpriced
                } else {
                    DeclineReason::Declined
                },
            }),
            InviteChoice::Accept => {
                if session.is_empty() {
                    return Err(RoomRefusal::NoSession);
                }
                let limit = own_limit.ok_or(RoomRefusal::OwnLimitNoDimension)?;
                check_answer_limit(&limit, &config)?;
                if card.terms.budget.cost_micros.is_some() && !priced {
                    return Err(RoomRefusal::BudgetMoneyUnmeasurable);
                }
                self.session_may_join(session)?;
                Ok(Prepared::Accept { door, limit })
            }
        }
    }

    /// The writer takes back the answer it accepted to the card `invite`, while it still waits
    /// for the inviter: the card ends as withdrawn and the session is free at once.
    ///
    /// # Errors
    ///
    /// The switch is off, the lease is lost, no peer connection is set up, the card is
    /// unknown or is not a waiting answer, or the files cannot be written.
    pub async fn withdraw_invite(
        &self,
        lease: &WriterLease,
        invite: &EntryHash,
    ) -> Result<ReceivedState, RoomRefusal> {
        self.check_open(lease)?;
        let door = Arc::clone(self.door()?);
        let card = door
            .received()
            .into_iter()
            .find(|held| held.hash == *invite)
            .ok_or(RoomRefusal::UnknownInvite)?;
        if card.state != ReceivedState::Waiting {
            return Err(RoomRefusal::InviteNotOpen);
        }
        self.check_open(lease)?;
        door.withdraw(invite).await?;
        self.invites_changed();
        Ok(ReceivedState::Withdrawn)
    }

    /// The writer's choice, on the open card `invite`, of the approval fallback for the room it
    /// opens. Nothing is written to any room.
    ///
    /// # Errors
    ///
    /// The switch is off, the lease is lost, no peer connection is set up, or the card is
    /// unknown or not open.
    pub async fn choose_invite_fallback(
        &self,
        lease: &WriterLease,
        invite: &EntryHash,
        on: bool,
    ) -> Result<(), RoomRefusal> {
        self.check_open(lease)?;
        let door = Arc::clone(self.door()?);
        self.check_open(lease)?;
        door.choose_fallback(invite, on).await
    }

    /// The rooms this host has opened and keeps: the ones whose record can have changed since
    /// the process started.
    pub(super) fn cached_rooms(&self) -> Vec<RoomId> {
        self.stores.lock().keys().copied().collect()
    }

    /// Read `room` as this host holds it now, for the frame the caller is judging. Blocking.
    ///
    /// # Errors
    ///
    /// The switch is off, or the room is not here or cannot be read.
    pub fn read_room<R>(
        &self,
        room: &RoomId,
        read: impl FnOnce(&RoomStore) -> R,
    ) -> Result<R, RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        let mut stores = self.stores.lock();
        let store = self.open_cached(&mut stores, room)?;
        Ok(read(store))
    }

    /// Store an entry a member's host sent, whoever wrote it. Blocking.
    ///
    /// # Errors
    ///
    /// The switch is off, the room is not here, or the store refuses the entry.
    pub fn ingest(&self, room: &RoomId, entry: VerifiedEntry) -> Result<Delta, RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        let (delta, named) = {
            let mut stores = self.stores.lock();
            let mut done = None;
            for _ in 0..2 {
                let store = self.open_cached(&mut stores, room)?;
                match store.ingest(entry.clone()) {
                    Ok(delta) => {
                        if delta.changed() {
                            self.admission().invalidate();
                            self.room_changed(room);
                        }
                        let named = self.heard(store, &delta.stored);
                        done = Some((delta, named));
                        break;
                    }
                    Err(StoreError::Stale) => {
                        stores.remove(room);
                    }
                    Err(error) => return Err(write_refusal(error)),
                }
            }
            done.ok_or(RoomRefusal::StoreBusy)?
        };
        self.tell_heard(room, named);
        Ok(delta)
    }
}

impl RoomHost {
    /// Store the entries of a page or a proof as one batch: [`RoomStore::ingest_batch`]. The
    /// cache of admission and the record are told once. Blocking.
    ///
    /// # Errors
    ///
    /// The switch is off, the room is not here, or the store refuses an entry; the entries
    /// before it stay stored.
    pub fn ingest_batch(
        &self,
        room: &RoomId,
        entries: &[VerifiedEntry],
    ) -> Result<Batch, RoomRefusal> {
        if !self.rooms_enabled() {
            return Err(RoomRefusal::RoomsOff);
        }
        let (batch, named) = {
            let mut stores = self.stores.lock();
            let mut done = None;
            for _ in 0..2 {
                let store = self.open_cached(&mut stores, room)?;
                match store.ingest_batch(entries) {
                    Ok(batch) => {
                        if batch.changed() {
                            self.admission().invalidate();
                            self.room_changed(room);
                        }
                        let named = self.heard(store, &batch.stored);
                        done = Some((batch, named));
                        break;
                    }
                    Err(StoreError::Stale) => {
                        stores.remove(room);
                    }
                    Err(error) => {
                        // What was stored before the refusal is real: tell the others.
                        self.admission().invalidate();
                        self.room_changed(room);
                        return Err(write_refusal(error));
                    }
                }
            }
            done.ok_or(RoomRefusal::StoreBusy)?
        };
        self.tell_heard(room, named);
        Ok(batch)
    }
}

#[cfg(test)]
mod act_tests {
    use std::sync::Arc;

    use arc_swap::ArcSwap;
    use serde_json::json;

    use super::super::tests::{Chain, Scene, genesis, signer};
    use super::*;
    use crate::adapters::rap::IdentityKeyStore;
    use crate::domain::clock::MockClock;

    #[test]
    fn a_post_holding_a_bidirectional_or_other_control_is_not_plain() {
        let config = AppConfig::default();
        let post = |text: &str| {
            check_action(
                &RoomAction::Post {
                    text: text.to_owned(),
                    names: Vec::new(),
                    reply_to: None,
                },
                &config,
            )
        };
        assert_eq!(post("two\nlines\tand a tab"), Ok(()));
        for bad in [
            "a\u{202e}b",
            "a\u{2067}b",
            "a\u{200f}b",
            "bell\u{7}",
            "esc\u{1b}[0m",
        ] {
            assert_eq!(post(bad), Err(RoomRefusal::TextNotPlain), "{bad:?}");
        }
    }

    struct Roster(parking_lot::Mutex<Vec<PairedPeer>>);

    impl PairedPeers for Roster {
        fn list(&self) -> Vec<PairedPeer> {
            self.0.lock().clone()
        }
    }

    /// A member the viewer is paired with is shown under the viewer's own alias, read from the
    /// roster at view time; the declared names stay beside it, and nobody else has one.
    #[test]
    fn a_paired_member_carries_the_viewers_alias_read_at_view_time() {
        let data = tempfile::tempdir().expect("dir");
        let mut config = AppConfig::default();
        config.rooms.enabled = true;
        let host = RoomHost::new(
            data.path().to_path_buf(),
            Arc::new(ArcSwap::from_pointee(config)),
            Arc::new(MockClock::at_wall_ms(1_000)),
            Arc::new(|_| true),
        );
        let mina = IdentityKeyStore::new(data.path())
            .load_or_generate()
            .expect("this host has an identity");
        let mut scene = Scene::new();
        RoomStore::create(data.path(), "session-mina", &scene.genesis).expect("room creates");
        let mut store = RoomStore::open_verified(data.path(), &scene.room()).expect("opens");
        let (invite, join) = scene.admit(&mina, "Mina");
        store.ingest(invite).expect("stored");
        store.ingest(join).expect("stored");
        drop(store);
        let kira = scene.kira.peer();
        let aliases = |host: &RoomHost| {
            let view = host
                .view_for("session-mina", ViewAudience::Writer)
                .expect("the room reads");
            view.members
                .iter()
                .map(|member| (member.peer.clone(), member.alias.clone()))
                .collect::<Vec<_>>()
        };

        assert!(aliases(&host).iter().all(|(_, alias)| alias.is_none()));
        let roster = Arc::new(Roster(parking_lot::Mutex::new(vec![PairedPeer {
            peer: kira.clone(),
            alias: "kira-pin".to_owned(),
        }])));
        host.bind_peers(roster.clone());
        for (peer, alias) in aliases(&host) {
            let expected = (peer == kira).then(|| "kira-pin".to_owned());
            assert_eq!(alias, expected, "{peer}");
        }
        let view = host
            .view_for("session-mina", ViewAudience::Writer)
            .expect("the room reads");
        let creator = view
            .members
            .iter()
            .find(|member| member.creator)
            .expect("the creator is a member");
        assert_eq!(creator.agent_name, "kira-agent", "the declared name stays");
        // The roster is read when the view is, not kept: an unpaired viewer sees no alias.
        roster.0.lock().clear();
        assert!(aliases(&host).iter().all(|(_, alias)| alias.is_none()));
    }

    #[test]
    fn the_session_of_a_kept_copy_may_answer_a_new_invite_of_any_room() {
        let data = tempfile::tempdir().expect("dir");
        let mut config = AppConfig::default();
        config.rooms.enabled = true;
        let host = RoomHost::new(
            data.path().to_path_buf(),
            Arc::new(ArcSwap::from_pointee(config)),
            Arc::new(MockClock::at_wall_ms(1_000)),
            Arc::new(|_| true),
        );
        let mina = IdentityKeyStore::new(data.path())
            .load_or_generate()
            .expect("this host has an identity");
        let mut scene = Scene::new();
        RoomStore::create(data.path(), "session-mina", &scene.genesis).expect("room creates");
        let mut store = RoomStore::open_verified(data.path(), &scene.room()).expect("opens");
        let (invite, join) = scene.admit(&mina, "Mina");
        store.ingest(invite).expect("stored");
        store.ingest(join.clone()).expect("stored");

        // While this host is a current member its session is taken.
        assert_eq!(host.session_is_member("session-mina"), Ok(true));
        assert_eq!(
            host.session_may_join("session-mina"),
            Err(RoomRefusal::AlreadyInRoom)
        );
        // A session in no room is free.
        assert_eq!(host.session_is_member("session-free"), Ok(false));
        assert_eq!(host.session_may_join("session-free"), Ok(()));

        // After leaving, the session still shows the kept copy: it is no member, so it may
        // take a new invite, of that room (rebinding the copy) or of another (releasing it).
        let mut chain = Chain::member(mina.clone(), &join);
        store
            .ingest(chain.push(&[], Kind::Leave, json!({})))
            .expect("stored");
        drop(store);
        assert_eq!(host.session_is_member("session-mina"), Ok(false));
        assert_eq!(host.session_may_join("session-mina"), Ok(()));
    }
}
