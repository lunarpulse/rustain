//! The projection of the signed record (AD-2801, AD-2802, ADR-28-1-02).
//!
//! [`fold`] is a pure, deterministic function of a [`VerifiedSet`] and a [`Profile`]: no clock,
//! no I/O, no iteration order that depends on arrival. Every host that holds the same entries
//! reaches the same [`Projection`].
//!
//! The fold works in four steps.
//!
//! 1. **Causal past.** An entry is projected only when its `prev` and every `deps` entry is in
//!    the set and itself projected. The projected entries are put in one total order that
//!    extends causality (ties broken by entry hash), and each gets a vector clock: how many
//!    entries of every feed lie in its causal past. "E is in X's past" is then one comparison.
//! 2. **Equivocation.** Two entries with one feed and one `seq` are a fork. From the lowest fork
//!    `seq` of a feed, every entry of that feed is void.
//! 3. **Strata 1 to 3, the authority walk** ([`super::fold_authority`]). In version 1 the
//!    creator's feed is linear, so the walk is that feed in `seq` order with a running state:
//!    the terms, the invites, the memberships. `terms` voids every open invite; a `join` is
//!    valid only for an open invite, with an acceptance that saw the current terms and with
//!    room for one more member; a `remove` ends the membership of a current member; removal of
//!    the creator and a creator `leave` are void. A profile with co-operators, succession and
//!    archive walks every authority entry in room order against the roles its causal past held.
//! 4. **Stratum 4, member feeds.** An entry of a member is judged against the strata above with
//!    the three causal cases of AD-2802: in the past of the invalidating entry it stays valid,
//!    concurrent with it it is void, after it it is void because the membership ended. A
//!    rejoin is a new join and so a new feed; it never revives the old one.
//! 5. **Talk and work.** In a profile with addressing, who may speak, the mediator, summaries,
//!    close proposals and wake evidence are judged last (see `fold_talk.rs`); in a profile with
//!    items, so are the items, takes, releases, contributions and discussions
//!    (`fold_items.rs`). A version 1 room has none.
//!
//! `refused` entries are collected as evidence and never feed back into any of the steps above.

use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;

use super::evidence::{Evidence, Link, VerifiedHeads};
use super::fold_authority::{self as authority, Effect, InviteSlot, Walked};
use super::fold_graph::{Body, CREATOR_FEED, Graph};
use super::object::{
    Actor, EntryHash, GenesisBody, Hash32, MemberDescriptor, RefusalReason, RoomId, Terms,
    VerifiedEntry,
};
use super::profile::{Kind, Profile};
use crate::domain::models::PeerId;

#[path = "fold_approval.rs"]
mod approvals;
#[path = "fold_decide.rs"]
mod decided;
#[path = "fold_items.rs"]
mod items;
#[path = "fold_spend.rs"]
mod spend;
#[path = "fold_talk.rs"]
mod talk;
pub use approvals::{FallbackSetting, RoomWait};
pub use decided::{
    Bundle, BundleState, Conflict, ConflictOutcome, ConflictState, Decision, DecisionView,
    Disagreement,
};
pub use items::{CloseReason, Concern, Contribution, DiscussionState, Item, ItemState};
pub use spend::{
    BudgetCrossing, FeedReport, ForcedClose, OwnLimit, OwnReach, RoomSpend, RuleFiring, Totals,
    WakeHold,
};
pub use talk::{CloseProposal, Summary, Wake};

/// Why an object cannot join a [`VerifiedSet`].
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SetError {
    #[error("a verified set starts from a readable genesis entry")]
    NotGenesis,
    #[error("the object belongs to another room")]
    OtherRoom,
}

/// Head statements one attester may have kept at once. Honest statements only grow, so one
/// replaces the last; the rest are statements that name incomparable positions (a fork), and a
/// hostile attester cannot make a host keep more.
pub const MAX_STATEMENTS_PER_ATTESTER: usize = 4;

/// Every verified entry and head statement a host holds for one room. Insertion is idempotent
/// and its order never shows: the set is keyed by entry hash.
#[derive(Clone, Debug)]
pub struct VerifiedSet {
    room: RoomId,
    pub(super) genesis: VerifiedEntry,
    pub(super) terms: Terms,
    pub(super) creator: MemberDescriptor,
    entries: BTreeMap<EntryHash, VerifiedEntry>,
    heads: BTreeMap<PeerId, Vec<VerifiedHeads>>,
}

impl VerifiedSet {
    /// A set holding only `genesis`.
    ///
    /// # Errors
    ///
    /// `genesis` is not a genesis entry with a readable body.
    pub fn new(genesis: &VerifiedEntry) -> Result<Self, SetError> {
        let head = genesis.entry();
        if head.kind != Kind::Genesis {
            return Err(SetError::NotGenesis);
        }
        let body = GenesisBody::from_value(&head.body, head.v).map_err(|_| SetError::NotGenesis)?;
        let mut entries = BTreeMap::new();
        entries.insert(genesis.hash(), genesis.clone());
        Ok(Self {
            room: genesis.room_id(),
            genesis: genesis.clone(),
            terms: body.terms(),
            creator: body.creator,
            entries,
            heads: BTreeMap::new(),
        })
    }

    #[must_use]
    pub fn room(&self) -> &RoomId {
        &self.room
    }

    /// Add `entry`. `true` when it was not held yet.
    ///
    /// # Errors
    ///
    /// The entry belongs to another room.
    pub fn insert(&mut self, entry: VerifiedEntry) -> Result<bool, SetError> {
        if entry.room_id() != self.room {
            return Err(SetError::OtherRoom);
        }
        Ok(self.entries.insert(entry.hash(), entry).is_none())
    }

    /// Take `hash` out again. The genesis stays.
    pub(super) fn remove(&mut self, hash: &EntryHash) {
        if *hash != self.genesis.hash() {
            self.entries.remove(hash);
        }
    }

    /// Add a head statement. A statement is ranked by the positions it names, never by its
    /// clock: it replaces a held one of its attester when it reaches every position that one
    /// names, and it is dropped when a held one replaces it. `true` when it was kept.
    ///
    /// # Errors
    ///
    /// The statement belongs to another room.
    pub fn insert_heads(&mut self, heads: VerifiedHeads) -> Result<bool, SetError> {
        match self.heads_after(&heads)? {
            Some(kept) => {
                self.heads.insert(heads.attester().clone(), kept);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// The statements `heads`' attester would have kept after `heads` arrived, or `None` when
    /// it changes nothing: it is held already, an older statement of the same positions wins,
    /// or the attester has as many incomparable statements as are kept.
    ///
    /// # Errors
    ///
    /// The statement belongs to another room.
    pub(super) fn heads_after(
        &self,
        heads: &VerifiedHeads,
    ) -> Result<Option<Vec<VerifiedHeads>>, SetError> {
        if *heads.room() != self.room {
            return Err(SetError::OtherRoom);
        }
        let held = self
            .heads
            .get(heads.attester())
            .map_or(&[][..], Vec::as_slice);
        if held
            .iter()
            .any(|old| old.hash() == heads.hash() || old.replaces(heads))
        {
            return Ok(None);
        }
        let mut kept: Vec<VerifiedHeads> = held
            .iter()
            .filter(|old| !heads.replaces(old))
            .cloned()
            .collect();
        if kept.len() >= MAX_STATEMENTS_PER_ATTESTER {
            return Ok(None);
        }
        kept.push(heads.clone());
        kept.sort_by_key(VerifiedHeads::hash);
        Ok(Some(kept))
    }

    /// Replace the statements kept for `attester` by `kept`, as [`Self::heads_after`] made them.
    pub(super) fn set_heads(&mut self, attester: PeerId, kept: Vec<VerifiedHeads>) {
        self.heads.insert(attester, kept);
    }

    /// The entries `statements` name as heads that this set holds as what the statement says
    /// they are: all the fold reads of a statement.
    pub(super) fn attested_tips(&self, statements: &[VerifiedHeads]) -> BTreeSet<EntryHash> {
        statements
            .iter()
            .flat_map(|statement| statement.refs())
            .filter(|head| {
                self.entries.get(&head.entry).is_some_and(|held| {
                    let key = held.feed_key();
                    key.author == head.author
                        && key.membership == head.membership
                        && held.entry().seq == head.seq
                })
            })
            .map(|head| head.entry)
            .collect()
    }

    /// The statements kept for `attester`.
    pub(super) fn heads_of(&self, attester: &PeerId) -> &[VerifiedHeads] {
        self.heads.get(attester).map_or(&[], Vec::as_slice)
    }

    #[must_use]
    pub fn get(&self, hash: &EntryHash) -> Option<&VerifiedEntry> {
        self.entries.get(hash)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entries, in hash order.
    pub fn iter(&self) -> impl Iterator<Item = &VerifiedEntry> {
        self.entries.values()
    }

    /// The kept head statements: normally one per attester.
    pub fn heads(&self) -> impl Iterator<Item = &VerifiedHeads> {
        self.heads.values().flatten()
    }
}

// ── the projection ───────────────────────────────────────────────────────────────────────────

/// What changed between two terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermsChange {
    pub topic: bool,
    pub budget: bool,
}

/// Why an entry has no effect. A reason that names an invalidator carries it in
/// [`Void::by`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoidReason {
    /// The author's feed forked at or before this entry.
    Equivocated,
    /// An invite, join, remove or terms entry from anyone but the creator.
    NotAuthority,
    /// A removal that names the creator.
    CreatorTarget,
    /// A `leave` by the creator.
    CreatorLeave,
    /// A removal of someone who is not a current member.
    NotAMember,
    /// The feed's membership is not a valid join of the feed's author.
    NoMembership,
    /// Concurrent with, or after, a valid removal of its author.
    Removed,
    /// After its author's valid `leave`.
    Left,
    /// An invite on stale terms, or a join whose acceptance did not see the latest change.
    TermsChanged(TermsChange),
    /// The invitee is a current member already.
    AlreadyMember,
    /// A join that names no valid invite.
    UnknownInvite,
    /// A second join for one invite.
    InviteUsed,
    /// The acceptance is not by the invited key.
    AcceptanceMismatch,
    /// An agent's chat that answers no naming of its author and does not come from the mediator.
    Unaddressed,
    /// A `summary` or a `close_proposal` from anyone but the mediator its past knows.
    NotMediator,
    /// An answer or a wake that names no valid chat in its author's past.
    UnknownReply,
    /// A close proposal that names no valid chat in its author's past.
    UnknownDiscussion,
    /// A fourth `wake` of one author for one naming.
    WakeExcess,
    /// Accepting would add a member beyond the room's limit.
    RoomFull,
    /// The room has already had as many memberships as one head statement can name
    /// (`MAX_MEMBERSHIPS`), whoever of them is still in it.
    TooManyMemberships,
    /// A co-operator's entry that the withdrawal of the role precedes or is concurrent with.
    CoopWithdrawn,
    /// A creator-only entry of a former creator, after its `succession` or concurrent with it.
    Succeeded,
    /// An entry that the `archive` precedes or is concurrent with.
    Archived,
    /// A `succession` that names the creator itself or someone who is not a current member.
    NotSuccessor,
    /// A `take` by an agent whose declared domain is not the item's.
    WrongDomain,
    /// A `release` by anyone but the holder its epoch has.
    NotHolder,
    /// A `take` concurrent with the winning take of its epoch and with a higher entry hash.
    TakeLost { winner: EntryHash },
    /// A `take` that has the winning take of its epoch in its causal past.
    TakeAfterWinner,
    /// A message, or a position, whose item's discussion is closed in its causal past.
    DiscussionClosed,
    /// An entry that names no valid item in its causal past.
    UnknownItem,
    /// A position by an agent that no valid chat of the item named.
    NotNamedHere,
    /// A contribution of a non-holder that is not a position.
    ProductMismatch,
    /// A contribution that supersedes nothing of the same item and author in its past.
    BadSupersedes,
    /// A `discussion_close` by anyone but the item's opener.
    NotOpener,
    /// A `bundle_accept`, `send_back` or `decision` by anyone but the creator or a co-operator
    /// its causal past knows.
    NotDecider,
    /// A decision about a target that another decision, which its author had seen, settled.
    AlreadyDecided,
    /// A bundle, acceptance or send-back about a revision that a later one of the lineage, in
    /// its author's past, replaced.
    Replaced { by: EntryHash },
    /// A decision that names an entry its author's past does not hold as what it must be.
    UnknownTarget,
    /// A decision about two contributions that do not conflict in its author's past.
    NotConflicting,
    /// A decision about an item that has no positions of two members in its author's past.
    NotDisagreement,
    /// A bundle ref, or a send-back item, that the bundle does not list as live.
    NotBundleRef,
    /// A clear or an applied record that names no valid wait of its author's own feed before it.
    UnknownWait,
    /// An applied record for a wait whose class no other host may answer.
    NotAnswerable,
    /// A second applied record for one wait: the first stands.
    AlreadyApplied,
    /// A spend report that makes a known number smaller or turns an unknown cost known.
    SpendRegressed,
    /// A `limit_reached` whose feed has no report, in its past, that meets the limit in force.
    ReachUnfounded,
    /// A `hold` that names no waker feed of this room, or no chat of it that names the author.
    HoldUnfounded,
    /// A `hold_release` that names no valid hold of its author's own feed before it.
    UnknownHold,
    /// A `force_close` whose ground is not in its causal past.
    StopUnfounded,
    /// A `reopen` of a close that cannot be reopened, or while the budget has stopped the room.
    NotReopenable,
}

/// A void entry's reason and, when there is one, the entry that voided it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Void {
    pub reason: VoidReason,
    pub by: Option<EntryHash>,
}

/// What the fold decided about one projected entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryStatus {
    Valid,
    Void(Void),
}

pub(super) fn void(reason: VoidReason, by: Option<EntryHash>) -> EntryStatus {
    EntryStatus::Void(Void { reason, by })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberState {
    Current,
    /// Ended by the member's own `leave`, or, for a creator, by its `succession`.
    Left {
        entry: EntryHash,
    },
    /// Ended by a creator's or co-operator's `remove`.
    Removed {
        entry: EntryHash,
    },
}

/// One membership. A member who rejoins has a second one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Member {
    pub peer: PeerId,
    /// The feed's membership key: the room ID for the creator, the join hash for the rest.
    pub membership: Hash32,
    pub descriptor: MemberDescriptor,
    /// The join entry; `None` for the creator.
    pub joined: Option<EntryHash>,
    /// Who invited this member: the label "introduced by" (AD-2803).
    pub invited_by: Option<PeerId>,
    pub invite: Option<EntryHash>,
    pub state: MemberState,
    /// Whether the membership still takes one of the room's places. It does until the creator
    /// removes the member, a valid creator entry has any `leave` of the member in its causal
    /// past, or the member's chain holds a `leave` below its fork. A `leave` that only stands
    /// on a fork branch ends admission (`state`) and holds the place.
    pub holds_place: bool,
    /// The `seq` from which the member's feed is void because it forked.
    pub equivocated: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InviteState {
    Open,
    Joined {
        join: EntryHash,
    },
    Void(Void),
    /// The inviter's host signed `refused(expired)` for it. The fold has no clock: expiry is
    /// the inviter's judgment, and the record only shows that it was made.
    Expired {
        refusal: EntryHash,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invite {
    pub entry: EntryHash,
    pub inviter: PeerId,
    pub invitee: PeerId,
    pub relay: Option<String>,
    pub terms_digest: Hash32,
    pub issued_ms: u64,
    pub state: InviteState,
}

/// One `chat` entry of the room, valid or void, in room order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Post {
    pub entry: EntryHash,
    pub author: PeerId,
    pub membership: Hash32,
    /// Index into [`Projection::members`]; `None` when the feed has no valid membership.
    pub member: Option<usize>,
    pub seq: u64,
    pub actor: Actor,
    /// The author's wall clock: display only.
    pub at_ms: u64,
    pub text: String,
    /// The members the message names; empty for a version 1 chat.
    pub names: Vec<PeerId>,
    /// The message this one answers; `None` for a version 1 chat.
    pub reply_to: Option<EntryHash>,
    /// The item whose discussion the message belongs to; `None` for the room's.
    pub item: Option<EntryHash>,
    pub status: EntryStatus,
}

/// A valid `refused` entry: evidence that `attester`'s host refused `target`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub entry: EntryHash,
    pub attester: PeerId,
    pub target: EntryHash,
    pub reason: RefusalReason,
}

/// A fork: two entries of one feed with one `seq`. From `seq` on, the feed is void.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Equivocation {
    pub author: PeerId,
    pub membership: Hash32,
    pub seq: u64,
    /// The two lowest-hash entries at the fork, each proof of the other's fork.
    pub entries: [EntryHash; 2],
}

/// What a current member may do in the room (AD-2802).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// Holds the creator's authority: the founder, or the successor of a valid `succession`.
    Creator,
    /// Appointed by the creator; may invite and remove, and nothing else.
    CoOperator,
    Member,
}

/// Where the room stands in its life (E28-FR-04, FR-05).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Active,
    /// The creator archived the room; the read-only copies remain.
    Archived {
        entry: EntryHash,
    },
    /// No member holds a place any more.
    Ended,
}

/// A member a removal voided: the remover's role was withdrawn at the same time (AD-2802).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restoration {
    pub member: PeerId,
    /// The removal that is void.
    pub removal: EntryHash,
    pub removed_by: PeerId,
    /// The `coop_withdraw` that voided it.
    pub withdrawal: EntryHash,
}

/// A valid appointment or withdrawal of a co-operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleChange {
    pub entry: EntryHash,
    pub by: PeerId,
    pub member: PeerId,
    /// `true` for `coop_appoint`, `false` for `coop_withdraw`.
    pub appointed: bool,
}

/// The room as every host holding the same entries sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Projection {
    room: RoomId,
    version: u16,
    creator: PeerId,
    /// Co-operators, each with the membership they were appointed to.
    coops: BTreeMap<PeerId, Hash32>,
    archive: Option<EntryHash>,
    role_changes: Vec<RoleChange>,
    restorations: Vec<Restoration>,
    terms: Terms,
    terms_entry: EntryHash,
    members: Vec<Member>,
    invites: Vec<Invite>,
    posts: Vec<Post>,
    refusals: Vec<Refusal>,
    equivocations: Vec<Equivocation>,
    excluded: Vec<EntryHash>,
    statuses: BTreeMap<EntryHash, EntryStatus>,
    evidence: Evidence,
    talk: talk::Talk,
    approvals: approvals::Approvals,
}

impl Projection {
    /// Every valid `approval_wait`, in room order, cleared or not.
    #[must_use]
    pub fn approval_waits(&self) -> &[RoomWait] {
        &self.approvals.waits
    }

    /// The latest `fallback_permission` of each membership that wrote one.
    #[must_use]
    pub fn fallback_settings(&self) -> &[FallbackSetting] {
        &self.approvals.settings
    }

    /// Whether `peer`, a current member, allows the creator to answer for it: the latest
    /// permission of its current membership is on. Off for anyone else and when none was
    /// written. Replaying entries never changes it.
    #[must_use]
    pub fn fallback_allowed(&self, peer: &PeerId) -> bool {
        let Some(member) = self.current_member(peer) else {
            return false;
        };
        self.approvals
            .settings
            .iter()
            .any(|held| held.peer == *peer && held.membership == member.membership && held.on)
    }

    #[must_use]
    pub fn room(&self) -> &RoomId {
        &self.room
    }

    #[must_use]
    pub fn version(&self) -> u16 {
        self.version
    }

    /// Who holds the creator's authority: the founder until a valid `succession`, then each
    /// successor.
    #[must_use]
    pub fn creator(&self) -> &PeerId {
        &self.creator
    }

    /// What `peer` is in the room; `None` unless it is a current member.
    #[must_use]
    pub fn role_of(&self, peer: &PeerId) -> Option<Role> {
        let member = self.current_member(peer)?;
        Some(if *peer == self.creator {
            Role::Creator
        } else if self.coops.get(peer) == Some(&member.membership) {
            Role::CoOperator
        } else {
            Role::Member
        })
    }

    #[must_use]
    pub fn phase(&self) -> Phase {
        if self.places_held() == 0 {
            Phase::Ended
        } else if let Some(entry) = self.archive {
            Phase::Archived { entry }
        } else {
            Phase::Active
        }
    }

    /// Whether `peer` is a current member of a room that is still active.
    #[must_use]
    pub fn acts(&self, peer: &PeerId) -> bool {
        self.current_member(peer).is_some() && self.phase() == Phase::Active
    }

    /// Whether `peer` acts and holds the creator's or a co-operator's authority.
    #[must_use]
    pub fn may_invite_or_remove(&self, peer: &PeerId) -> bool {
        self.acts(peer) && matches!(self.role_of(peer), Some(Role::Creator | Role::CoOperator))
    }

    /// Whether the founder's own feed still takes entries: its membership has not ended.
    /// The founder's membership ends with its `succession` or its `leave` of an archived room;
    /// from then on a founder who is invited again writes on a new feed.
    #[must_use]
    pub fn creator_feed_open(&self) -> bool {
        self.members
            .first()
            .is_some_and(|founder| founder.state == MemberState::Current)
    }

    /// The members a void removal gives back, in room order.
    #[must_use]
    pub fn restorations(&self) -> &[Restoration] {
        &self.restorations
    }

    /// Every valid appointment and withdrawal, in the order of the chain.
    #[must_use]
    pub fn role_changes(&self) -> &[RoleChange] {
        &self.role_changes
    }

    /// The terms in force, and the entry that set them (the genesis until a `terms` entry).
    #[must_use]
    pub fn terms(&self) -> (&Terms, &EntryHash) {
        (&self.terms, &self.terms_entry)
    }

    /// Every membership, current and former, in the order the creator's feed admitted them.
    #[must_use]
    pub fn members(&self) -> &[Member] {
        &self.members
    }

    /// The membership `peer` holds now, if any.
    #[must_use]
    pub fn current_member(&self, peer: &PeerId) -> Option<&Member> {
        self.members
            .iter()
            .find(|member| member.peer == *peer && member.state == MemberState::Current)
    }

    /// Places in use: the memberships that hold one, the creator's included.
    #[must_use]
    pub fn places_held(&self) -> usize {
        self.members
            .iter()
            .filter(|member| member.holds_place)
            .count()
    }

    /// Whether `peer` holds a place, so that the creator can still remove it and a join must
    /// count it. True for a current member, and for one whose `leave` is not yet in the past
    /// of any valid creator entry.
    #[must_use]
    pub fn holds_place(&self, peer: &PeerId) -> bool {
        self.members
            .iter()
            .any(|member| member.peer == *peer && member.holds_place)
    }

    /// The membership a post's author wrote under.
    #[must_use]
    pub fn author_of(&self, post: &Post) -> Option<&Member> {
        post.member.and_then(|index| self.members.get(index))
    }

    #[must_use]
    pub fn invites(&self) -> &[Invite] {
        &self.invites
    }

    /// Every `chat` entry, in room order.
    #[must_use]
    pub fn posts(&self) -> &[Post] {
        &self.posts
    }

    #[must_use]
    pub fn refusals(&self) -> &[Refusal] {
        &self.refusals
    }

    #[must_use]
    pub fn equivocations(&self) -> &[Equivocation] {
        &self.equivocations
    }

    /// Entries held but not projected: a cause is missing, or the profile does not know them.
    #[must_use]
    pub fn excluded(&self) -> &[EntryHash] {
        &self.excluded
    }

    /// The verdict on a projected entry; `None` for one that is not projected.
    #[must_use]
    pub fn status(&self, entry: &EntryHash) -> Option<EntryStatus> {
        self.statuses.get(entry).copied()
    }

    pub(super) fn evidence(&self) -> &Evidence {
        &self.evidence
    }
}

// ── the fold ─────────────────────────────────────────────────────────────────────────────────

/// How many times the authority walk runs for one fold at most.
///
/// A walk that finds entries an invalidator concurrent with them voids runs again with those
/// entries voided. Every rerun adds at least one entry to the voided set: what [`violations`]
/// finds are entries the last walk judged valid, and an entry already in the set is void in
/// every later walk, so the two never overlap. The measure is the number of entries the walk
/// judges, and the loop would reach a fixpoint within that many reruns. The bound cuts it
/// short, so that a hostile set cannot make a fold cost more than a fixed number of walks.
///
/// Where the bound is reached the fold stops with what the last walk judged. That is still a
/// pure function of the set: the walk visits entries in the canonical room order, the voided
/// set is built from it, and nothing depends on arrival order, so two hosts that hold the same
/// set agree whatever it takes to fold it. A host that holds a different set may differ; that
/// is no divergence, only the catch-up not yet done. Honest rooms need one to three walks.
///
/// [`violations`]: authority::violations
const MAX_WALKS: usize = 16;

/// The projection of `set` under `profile`.
///
/// Entries that are outside `profile` or whose causal past is not all held are left out and
/// listed in [`Projection::excluded`]. Every other entry is judged as described in the module
/// documentation.
#[must_use]
pub fn fold(set: &VerifiedSet, profile: Profile) -> Projection {
    fold_with(set, profile, MAX_WALKS).0
}

/// [`fold`] with the bound on walks given, and how many walks it took: the tests prove the
/// bound changes no host's agreement with another.
#[must_use]
pub(super) fn fold_with(
    set: &VerifiedSet,
    profile: Profile,
    max_walks: usize,
) -> (Projection, usize) {
    // A profile with co-operators has more than one authority holder; version 1 has the creator.
    let multi = profile.has(Kind::CoopAppoint);
    let graph = Graph::build(set, profile);

    // Stratum 1 to 3: the authority entries, walked in room order. An entry concurrent with an
    // invalidator that came later in the walk is found afterwards and the walk runs again.
    let mut forced: BTreeMap<usize, Void> = BTreeMap::new();
    let mut walked = authority::walk(set, &graph, profile, multi, &forced);
    let mut walks = 1;
    if multi {
        loop {
            // A void entry that a removal gave is only as sound as the removal: one a later walk
            // finds void no longer voids anything.
            let stale: Vec<usize> = forced
                .iter()
                .filter(|(_, found)| {
                    found.reason == VoidReason::Removed
                        && found
                            .by
                            .and_then(|hash| graph.by_hash.get(&hash))
                            .is_none_or(|removal| !walked.walk.removals.contains(removal))
                })
                .map(|(&node, _)| node)
                .collect();
            let found = if stale.is_empty() {
                authority::violations(&graph, &walked)
            } else {
                BTreeMap::new()
            };
            if stale.is_empty() && found.is_empty() {
                break;
            }
            let exhausted = walks >= max_walks;
            if exhausted && found.is_empty() {
                break;
            }
            for node in stale {
                forced.remove(&node);
            }
            forced.extend(found);
            walked = authority::walk(set, &graph, profile, multi, &forced);
            walks += 1;
            if exhausted {
                // The bound is reached: what the last walk still finds is voided, in this one
                // more walk, and nothing more is asked. Only a hostile set gets here.
                tracing::warn!(
                    "a shared room needed more than {max_walks} walks of its authority entries"
                );
                break;
            }
        }
    }

    // Stratum 4: member entries, judged against the memberships the walk built.
    let member_of_feed = authority::judge_members(&graph, &mut walked, multi);
    // Talk: who may speak, the mediator, summaries, proposals and wake evidence.
    let mut verdict = std::mem::take(&mut walked.verdict);
    let mut talk = talk::judge(&graph, profile, &walked, &mut verdict);
    // Approvals: the fallback permissions, the waits and what their hosts recorded.
    let approvals = approvals::judge(&graph, &mut verdict);
    let Walked { walk, leaves, .. } = walked;

    // Outputs, in room order.
    // The last entry of each authority feed the fold judged: entries from a fork on are void and
    // free nothing.
    let horizon = |feed: usize| graph.fork[feed].map_or(u64::MAX, |(at, _)| at.saturating_sub(1));
    // The feeds that can carry an authority entry: the creator's, or every admitted member's.
    let authority_feeds: Vec<usize> = if multi {
        walk.members
            .iter()
            .filter_map(|record| record.feed)
            .collect()
    } else {
        vec![CREATOR_FEED]
    };
    let members: Vec<Member> = walk
        .members
        .iter()
        .map(|record| {
            // One rule for the place: it is free once a valid entry removed the member or
            // succeeded it, or some leave of the member is in a valid authority entry's past, or
            // the member's chain holds a leave that the next authority entry will cite. A leave
            // that only stands on a fork branch nobody cites holds it.
            let holds_place = record.removed.is_empty()
                && record.ended_by.is_none()
                && !record.feed.is_some_and(|feed| {
                    leaves.ordinary[feed]
                        || authority_feeds.iter().any(|&authority| {
                            leaves
                                .first_seen(&graph, feed, authority)
                                .is_some_and(|first| first <= horizon(authority))
                        })
                });
            let state = if let Some(&removal) = record.removed.first() {
                MemberState::Removed {
                    entry: graph.hash(removal),
                }
            } else if let Some(ended) = record.ended_by {
                MemberState::Left {
                    entry: graph.hash(ended),
                }
            } else if let Some((_, leave)) = record.feed.and_then(|feed| leaves.first_leave[feed]) {
                MemberState::Left {
                    entry: graph.hash(leave),
                }
            } else {
                MemberState::Current
            };
            let (membership, joined) = match record.join {
                Some(join) => (*graph.hash(join).as_hash(), Some(graph.hash(join))),
                None => (*set.room().as_hash(), None),
            };
            Member {
                peer: record.peer.clone(),
                membership,
                descriptor: record.descriptor.clone(),
                joined,
                invited_by: record
                    .invite
                    .map(|invite| graph.nodes[invite].entry.entry().author.clone()),
                invite: record.invite.map(|invite| graph.hash(invite)),
                state,
                holds_place,
                equivocated: record
                    .feed
                    .and_then(|feed| graph.fork[feed])
                    .map(|(at, _)| at),
            }
        })
        .collect();

    talk.settle(&members);

    let mut refusals = Vec::new();
    let mut refused: BTreeMap<(EntryHash, PeerId), (RefusalReason, EntryHash)> = BTreeMap::new();
    for &node in &graph.order {
        if let Body::Refused(body) = &graph.nodes[node].body
            && verdict[node] == EntryStatus::Valid
        {
            let entry = graph.nodes[node].entry.entry();
            refusals.push(Refusal {
                entry: graph.hash(node),
                attester: entry.author.clone(),
                target: body.target,
                reason: body.reason,
            });
            refused
                .entry((body.target, entry.author.clone()))
                .or_insert((body.reason, graph.hash(node)));
        }
    }

    let mut invite_slot: BTreeMap<usize, usize> = BTreeMap::new();
    for (slot, record) in walk.invites.iter().enumerate() {
        invite_slot.insert(record.node, slot);
    }
    let mut invites = Vec::new();
    for &node in &graph.order {
        let Body::Invite(body) = &graph.nodes[node].body else {
            continue;
        };
        let hash = graph.hash(node);
        let inviter = graph.nodes[node].entry.entry().author.clone();
        let slot = invite_slot.get(&node).map(|&slot| walk.invites[slot].slot);
        let state = match (verdict[node], slot) {
            (EntryStatus::Void(found), _) | (_, Some(InviteSlot::Void(found))) => {
                InviteState::Void(found)
            }
            (_, Some(InviteSlot::Joined(join))) => InviteState::Joined {
                join: graph.hash(join),
            },
            (_, Some(InviteSlot::Open) | None) => match refused.get(&(hash, inviter.clone())) {
                Some(&(RefusalReason::Expired, refusal)) => InviteState::Expired { refusal },
                _ => InviteState::Open,
            },
        };
        invites.push(Invite {
            entry: hash,
            inviter,
            invitee: body.invitee.clone(),
            relay: body.invitee_relay.clone(),
            terms_digest: body.terms_digest,
            issued_ms: body.issued_ms,
            state,
        });
    }

    let mut posts = Vec::new();
    for &node in &graph.order {
        let this = &graph.nodes[node];
        if let Some((text, names, reply_to)) = talk::chat_parts(&this.body) {
            let head = this.entry.entry();
            posts.push(Post {
                entry: this.hash,
                author: head.author.clone(),
                membership: graph.feeds[this.feed].membership,
                member: member_of_feed[this.feed],
                seq: this.seq,
                actor: head.actor,
                at_ms: head.at_ms,
                text: text.to_owned(),
                names: names.to_vec(),
                reply_to,
                item: talk::chat_item(&this.body),
                status: verdict[node],
            });
        }
    }

    let equivocations = graph
        .fork
        .iter()
        .enumerate()
        .filter_map(|(feed, found)| {
            found.map(|(seq, entries)| Equivocation {
                author: graph.feeds[feed].author.clone(),
                membership: graph.feeds[feed].membership,
                seq,
                entries,
            })
        })
        .collect();

    let statuses = graph
        .order
        .iter()
        .map(|&node| (graph.hash(node), verdict[node]))
        .collect();

    let evidence = evidence_of(set, &graph, &members, refused);

    let roles = walk.latest();
    let role_changes = walk
        .chain
        .steps
        .iter()
        .filter_map(|step| {
            let appointed = match step.effect {
                Effect::Appoint => true,
                Effect::Withdraw => false,
                _ => return None,
            };
            Some(RoleChange {
                entry: graph.hash(step.node),
                by: graph.nodes[step.node].entry.entry().author.clone(),
                member: step.member.clone()?,
                appointed,
            })
        })
        .collect();
    // A removal voided because its author's role was withdrawn at the same time gives the
    // member back, unless something else ended the membership.
    let restorations = graph
        .order
        .iter()
        .filter_map(|&node| {
            let found = forced.get(&node)?;
            if found.reason != VoidReason::CoopWithdrawn {
                return None;
            }
            let Body::Remove(body) = &graph.nodes[node].body else {
                return None;
            };
            let member = members.iter().find(|member| {
                member.peer == body.target && member.state == MemberState::Current
            })?;
            Some(Restoration {
                member: member.peer.clone(),
                removal: graph.hash(node),
                removed_by: graph.nodes[node].entry.entry().author.clone(),
                withdrawal: found.by?,
            })
        })
        .collect();

    (
        Projection {
            room: *set.room(),
            version: profile.version(),
            creator: roles.creator.clone(),
            coops: roles.coops.clone(),
            archive: walk.archive.map(|node| graph.hash(node)),
            role_changes,
            restorations,
            terms: walk.terms,
            terms_entry: walk.terms_entry,
            members,
            invites,
            posts,
            refusals,
            equivocations,
            excluded: graph.excluded,
            statuses,
            evidence,
            talk,
            approvals,
        },
        walks,
    )
}

/// The record layer's inputs (AD-2805): the chain of every projected entry, the valid head
/// statements of members reduced to the entries they name, and the valid refusals.
fn evidence_of(
    set: &VerifiedSet,
    graph: &Graph<'_>,
    members: &[Member],
    refused: BTreeMap<(EntryHash, PeerId), (RefusalReason, EntryHash)>,
) -> Evidence {
    let mut links = BTreeMap::new();
    for &node in &graph.order {
        let this = &graph.nodes[node];
        links.insert(
            this.hash,
            Link {
                feed: this.feed,
                seq: this.seq,
                prev: this.entry.entry().prev,
            },
        );
    }
    let mut attested: BTreeMap<PeerId, Vec<EntryHash>> = BTreeMap::new();
    for statement in set.heads() {
        if !members
            .iter()
            .any(|member| member.peer == *statement.attester())
        {
            continue;
        }
        let tips: Vec<EntryHash> = statement
            .refs()
            .iter()
            .filter(|head| {
                graph.by_hash.get(&head.entry).is_some_and(|&node| {
                    let key = &graph.feeds[graph.nodes[node].feed];
                    graph.pos[node].is_some()
                        && key.author == head.author
                        && key.membership == head.membership
                        && graph.nodes[node].seq == head.seq
                })
            })
            .map(|head| head.entry)
            .collect();
        attested
            .entry(statement.attester().clone())
            .or_default()
            .extend(tips);
    }
    attested.retain(|_, tips| {
        tips.sort();
        tips.dedup();
        !tips.is_empty()
    });
    let forks = graph
        .fork
        .iter()
        .map(|found| found.map(|(at, _)| at))
        .collect();
    Evidence::new(links, attested, refused, forks)
}
