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
//! shown, never delivered to a model and never addressed.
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

use super::binding::bound_room;
use super::fold::{EntryStatus, Phase, Projection, Role};
use super::local::{
    RoomHost, RoomRefusal, check_terms_budget, check_topic, load_signer, operator_label,
    route_is_priced,
};
use super::object::{
    Actor, Budget, ChatBody, CoopBody, EntryHash, RemoveBody, RoomId, SuccessionBody, TermsBody,
    VerifiedEntry, is_plain_chat,
};
use super::profile::{Kind, MAX_CHAT_TEXT_LOCAL_BYTES, Profile};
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
    /// Post operator text to the record.
    Post { text: String },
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
}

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
enum Act {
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
        RoomAction::Post { text } => {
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
        RoomAction::Terms { topic, budget } => {
            check_topic(topic)?;
            check_terms_budget(budget, config)
        }
        RoomAction::Leave
        | RoomAction::Remove { .. }
        | RoomAction::Appoint { .. }
        | RoomAction::Withdraw { .. }
        | RoomAction::LeaveForGood { .. }
        | RoomAction::Details { .. } => Ok(()),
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
fn phase_refusal(projection: &Projection) -> Option<RoomRefusal> {
    match projection.phase() {
        Phase::Active => None,
        Phase::Archived { .. } => Some(RoomRefusal::RoomArchived),
        Phase::Ended => Some(RoomRefusal::RoomEnded),
    }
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
fn write_refusal(error: StoreError) -> RoomRefusal {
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
    fn room_of(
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
        match bound_room(self.data_dir(), session) {
            Ok(Some(room)) => Ok(room),
            Ok(None) => Err(RoomRefusal::NotInRoom),
            Err(StoreError::BadSession) => Err(RoomRefusal::NoSession),
            Err(error) => Err(open_refusal(&error)),
        }
    }

    /// The copy of `room` this host keeps, opened and verified on first use and read again
    /// when another owner (a link frame, a second daemon) changed the files since.
    fn open_cached<'a>(
        &self,
        stores: &'a mut HashMap<RoomId, RoomStore>,
        room: &RoomId,
    ) -> Result<&'a mut RoomStore, RoomRefusal> {
        let open = || {
            RoomStore::open_verified(self.data_dir(), room).map_err(|error| open_refusal(&error))
        };
        match stores.entry(*room) {
            Entry::Occupied(mut held) => {
                if !held
                    .get()
                    .is_current()
                    .map_err(|error| open_refusal(&error))?
                {
                    *held.get_mut() = open()?;
                }
                Ok(held.into_mut())
            }
            Entry::Vacant(slot) => Ok(slot.insert(open()?)),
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
        self.apply_locked(lease, session, action)
            .map(|view| self.with_refused(self.with_sent(view)))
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
                    if !matches!(action, RoomAction::Details { .. }) {
                        self.admission().invalidate();
                        self.record_changed();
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
        let (kind, body): (Kind, Result<Value, _>) = match action {
            RoomAction::Post { text } => (Kind::Chat, ChatBody { text: text.clone() }.to_value()),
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
            RoomAction::Details { .. } => return Err(RoomRefusal::Internal.into()),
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
        Ok(self.with_aliases(self.with_refused(self.with_sent(view))))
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
        let mut stores = self.stores.lock();
        for _ in 0..2 {
            let store = self.open_cached(&mut stores, room)?;
            match store.ingest(entry.clone()) {
                Ok(delta) => {
                    if delta.changed() {
                        self.admission().invalidate();
                        self.record_changed();
                    }
                    return Ok(delta);
                }
                Err(StoreError::Stale) => {
                    stores.remove(room);
                }
                Err(error) => return Err(write_refusal(error)),
            }
        }
        Err(RoomRefusal::StoreBusy)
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
        let mut stores = self.stores.lock();
        for _ in 0..2 {
            let store = self.open_cached(&mut stores, room)?;
            match store.ingest_batch(entries) {
                Ok(batch) => {
                    if batch.changed() {
                        self.admission().invalidate();
                        self.record_changed();
                    }
                    return Ok(batch);
                }
                Err(StoreError::Stale) => {
                    stores.remove(room);
                }
                Err(error) => {
                    // What was stored before the refusal is real: tell the others.
                    self.admission().invalidate();
                    self.record_changed();
                    return Err(write_refusal(error));
                }
            }
        }
        Err(RoomRefusal::StoreBusy)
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
