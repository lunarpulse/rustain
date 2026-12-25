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
//! 3. **Stratum 1, the creator's feed.** It is linear, so the fold walks it in `seq` order with a
//!    running state: the terms, the invites, the memberships. `terms` voids every open invite;
//!    a `join` is valid only for an open invite, with an acceptance that saw the current terms
//!    and with room for one more member; a `remove` ends the membership of a current member;
//!    removal of the creator and a creator `leave` are void.
//! 4. **Stratum 4, member feeds.** An entry of a member is judged against stratum 1 with the
//!    three causal cases of AD-2802: in the past of the invalidating entry it stays valid,
//!    concurrent with it it is void, after it it is void because the membership ended. A
//!    rejoin is a new join and so a new feed; it never revives the old one.
//! 5. **Talk.** In a profile with addressing, who may speak, the mediator, summaries, close
//!    proposals and wake evidence are judged last (see `fold_talk.rs`); a version 1 room has none.
//!
//! Version 1 has one authority holder, the creator, so strata 2 and 3 are empty. `refused`
//! entries are collected as evidence and never feed back into any of the steps above.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use thiserror::Error;

use super::evidence::{Evidence, Link, VerifiedHeads};
use super::object::{
    Actor, ChatBody, ChatBodyV2, CloseProposalBody, EntryHash, FeedKey, GenesisBody, Hash32,
    InviteBody, JoinBody, MediatorBody, MemberDescriptor, RefusalReason, RefusedBody, RemoveBody,
    RoomId, SummaryBody, Terms, TermsBody, VerifiedEntry, WakeBody,
};
use super::profile::{Kind, Profile};
use crate::domain::models::PeerId;

#[path = "fold_talk.rs"]
mod talk;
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
    genesis: VerifiedEntry,
    terms: Terms,
    creator: MemberDescriptor,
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

fn void(reason: VoidReason, by: Option<EntryHash>) -> EntryStatus {
    EntryStatus::Void(Void { reason, by })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberState {
    Current,
    /// Ended by the member's own `leave`.
    Left {
        entry: EntryHash,
    },
    /// Ended by the creator's `remove`.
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

/// The room as every host holding the same entries sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Projection {
    room: RoomId,
    version: u16,
    creator: PeerId,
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
}

impl Projection {
    #[must_use]
    pub fn room(&self) -> &RoomId {
        &self.room
    }

    #[must_use]
    pub fn version(&self) -> u16 {
        self.version
    }

    #[must_use]
    pub fn creator(&self) -> &PeerId {
        &self.creator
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

// ── the graph ────────────────────────────────────────────────────────────────────────────────

enum Body {
    Genesis,
    Invite(InviteBody),
    Join(JoinBody),
    Leave,
    Remove(RemoveBody),
    Terms(TermsBody),
    Refused(RefusedBody),
    Chat(ChatBody),
    ChatTalk(ChatBodyV2),
    Mediator(MediatorBody),
    Summary(SummaryBody),
    Proposal(CloseProposalBody),
    Wake(WakeBody),
}

impl Body {
    fn parse(entry: &VerifiedEntry, profile: Profile) -> Option<Self> {
        let body = &entry.entry().body;
        match entry.entry().kind {
            Kind::Genesis => Some(Self::Genesis),
            Kind::Invite => InviteBody::from_value(body).ok().map(Self::Invite),
            Kind::Join => JoinBody::from_verified(body).ok().map(Self::Join),
            Kind::Leave => Some(Self::Leave),
            Kind::Remove => RemoveBody::from_value(body).ok().map(Self::Remove),
            Kind::Terms => TermsBody::from_value(body).ok().map(Self::Terms),
            Kind::Refused => RefusedBody::from_value(body).ok().map(Self::Refused),
            Kind::Chat if profile.has(Kind::Mediator) => {
                ChatBodyV2::from_value(body).ok().map(Self::ChatTalk)
            }
            Kind::Chat => ChatBody::from_value(body).ok().map(Self::Chat),
            Kind::Mediator => MediatorBody::from_value(body).ok().map(Self::Mediator),
            Kind::Summary => SummaryBody::from_value(body).ok().map(Self::Summary),
            Kind::CloseProposal => CloseProposalBody::from_value(body).ok().map(Self::Proposal),
            Kind::Wake => WakeBody::from_value(body).ok().map(Self::Wake),
        }
    }

    /// Whether the entry claims authority only the creator holds in version 1.
    fn is_authority(&self) -> bool {
        matches!(
            self,
            Self::Invite(_) | Self::Join(_) | Self::Remove(_) | Self::Terms(_) | Self::Mediator(_)
        )
    }
}

struct Node<'a> {
    entry: &'a VerifiedEntry,
    hash: EntryHash,
    seq: u64,
    feed: usize,
    body: Body,
}

/// The creator's feed is always feed 0.
const CREATOR_FEED: usize = 0;

/// The projected entries with their causal structure.
struct Graph<'a> {
    nodes: Vec<Node<'a>>,
    feeds: Vec<FeedKey>,
    feed_ids: BTreeMap<FeedKey, usize>,
    by_hash: BTreeMap<EntryHash, usize>,
    /// Node indexes of the projected entries in room order: causal, ties by hash.
    order: Vec<usize>,
    /// Position of each node in `order`; `None` for one that is not projected.
    pos: Vec<Option<usize>>,
    /// The lowest `seq` of a creator entry that has the node in its causal past, if any. Every
    /// causal question the fold asks is about a creator entry, so this one integer per entry
    /// answers all of them.
    reach: Vec<Option<u64>>,
    /// The lowest `seq` at which each feed forked, and the two entries that prove it.
    fork: Vec<Option<(u64, [EntryHash; 2])>>,
    /// The earliest `leave` of each member feed, on any branch: the entry a state names.
    first_leave: Vec<Option<(u64, usize)>>,
    /// The lowest `reach` over every projected `leave` of each member feed: the first creator
    /// entry that has any of them in its past.
    leave_reach: Vec<Option<u64>>,
    /// Whether a member feed has a `leave` below its fork (or no fork): one every creator
    /// entry written from a copy that holds it cites, because `deps` name the chain's head.
    ordinary_leave: Vec<bool>,
    excluded: Vec<EntryHash>,
}

impl<'a> Graph<'a> {
    fn build(set: &'a VerifiedSet, profile: Profile) -> Self {
        let mut nodes: Vec<Node<'a>> = Vec::new();
        let mut by_hash = BTreeMap::new();
        let mut feeds = vec![set.genesis.feed_key()];
        let mut feed_ids = BTreeMap::new();
        feed_ids.insert(set.genesis.feed_key(), CREATOR_FEED);
        let mut excluded = Vec::new();
        for entry in set.iter() {
            let head = entry.entry();
            let known = head.kind == Kind::Genesis
                || (head.v == profile.version() && profile.kinds().contains(&head.kind));
            let Some(body) = known.then(|| Body::parse(entry, profile)).flatten() else {
                excluded.push(entry.hash());
                continue;
            };
            let key = entry.feed_key();
            let feed = match feed_ids.get(&key) {
                Some(&feed) => feed,
                None => {
                    let feed = feeds.len();
                    feeds.push(key.clone());
                    feed_ids.insert(key, feed);
                    feed
                }
            };
            by_hash.insert(entry.hash(), nodes.len());
            nodes.push(Node {
                entry,
                hash: entry.hash(),
                seq: head.seq,
                feed,
                body,
            });
        }

        // Resolve causes. A cause that is missing, excluded, or not what the entry says it is
        // (another feed for `prev`, the same feed for a dependency) leaves the entry out.
        let count = nodes.len();
        let mut sound = vec![true; count];
        let mut prev: Vec<Option<usize>> = vec![None; count];
        let mut deps: Vec<Vec<usize>> = vec![Vec::new(); count];
        for (index, node) in nodes.iter().enumerate() {
            let head = node.entry.entry();
            if let Some(cause) = &head.prev {
                match by_hash.get(cause) {
                    Some(&found)
                        if nodes[found].feed == node.feed && nodes[found].seq + 1 == node.seq =>
                    {
                        prev[index] = Some(found);
                    }
                    _ => sound[index] = false,
                }
            }
            for cause in &head.deps {
                match by_hash.get(cause) {
                    Some(&found) if nodes[found].feed != node.feed => deps[index].push(found),
                    _ => sound[index] = false,
                }
            }
        }

        // Room order: Kahn's algorithm, always taking the ready entry with the lowest hash.
        let mut waiting = vec![0usize; count];
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
        for index in 0..count {
            if !sound[index] {
                continue;
            }
            for &cause in prev[index].iter().chain(deps[index].iter()) {
                waiting[index] += 1;
                children[cause].push(index);
            }
        }
        let mut ready = BinaryHeap::new();
        for index in 0..count {
            if sound[index] && waiting[index] == 0 {
                ready.push(Reverse((nodes[index].hash, index)));
            }
        }
        let mut order = Vec::with_capacity(count);
        let mut pos = vec![None; count];
        while let Some(Reverse((_, index))) = ready.pop() {
            pos[index] = Some(order.len());
            order.push(index);
            for &child in &children[index] {
                waiting[child] -= 1;
                if waiting[child] == 0 {
                    ready.push(Reverse((nodes[child].hash, child)));
                }
            }
        }
        for (index, node) in nodes.iter().enumerate() {
            if pos[index].is_none() {
                excluded.push(node.hash);
            }
        }
        excluded.sort();

        // The first creator entry that sees each entry, found by walking room order backwards:
        // every effect is done before its causes.
        let mut reach: Vec<Option<u64>> = vec![None; count];
        for &index in order.iter().rev() {
            if nodes[index].feed == CREATOR_FEED {
                let own = nodes[index].seq;
                reach[index] = Some(reach[index].map_or(own, |known| known.min(own)));
            }
            if let Some(seen) = reach[index] {
                for &cause in prev[index].iter().chain(deps[index].iter()) {
                    reach[cause] = Some(reach[cause].map_or(seen, |known| known.min(seen)));
                }
            }
        }
        let width = feeds.len();

        // Forks: two projected entries in one slot. The lowest slot of a feed is where it
        // forked; the two lowest hashes there are the proof.
        let mut slots: Vec<(usize, u64, EntryHash)> = order
            .iter()
            .map(|&index| (nodes[index].feed, nodes[index].seq, nodes[index].hash))
            .collect();
        slots.sort();
        let mut fork: Vec<Option<(u64, [EntryHash; 2])>> = vec![None; width];
        for pair in slots.windows(2) {
            let (first, second) = (&pair[0], &pair[1]);
            if first.0 == second.0 && first.1 == second.1 && fork[first.0].is_none() {
                fork[first.0] = Some((first.1, [first.2, second.2]));
            }
        }

        // A projected `leave` ends the membership on whichever branch of a fork it stands: the
        // earliest by `seq`, then by hash. A member never comes back by equivocating.
        let mut first_leave: Vec<Option<(u64, usize)>> = vec![None; width];
        let mut leave_reach: Vec<Option<u64>> = vec![None; width];
        let mut ordinary_leave = vec![false; width];
        for &index in &order {
            let node = &nodes[index];
            if matches!(node.body, Body::Leave) && node.feed != CREATOR_FEED {
                if let Some(first) = reach[index] {
                    let known = leave_reach[node.feed];
                    leave_reach[node.feed] = Some(known.map_or(first, |held| held.min(first)));
                }
                if fork[node.feed].is_none_or(|(at, _)| node.seq < at) {
                    ordinary_leave[node.feed] = true;
                }
                let better = first_leave[node.feed]
                    .is_none_or(|(seq, held)| (node.seq, node.hash) < (seq, nodes[held].hash));
                if better {
                    first_leave[node.feed] = Some((node.seq, index));
                }
            }
        }

        Self {
            nodes,
            feeds,
            feed_ids,
            by_hash,
            order,
            pos,
            reach,
            fork,
            first_leave,
            leave_reach,
            ordinary_leave,
            excluded,
        }
    }

    /// Whether `node` is in the causal past of the creator's entry of `creator_seq`.
    fn seen_by(&self, node: usize, creator_seq: u64) -> bool {
        self.reach[node].is_some_and(|first| first <= creator_seq)
    }

    /// The other entry of the fork that voids `node`, when its feed forked at or before it.
    fn forked(&self, node: usize) -> Option<EntryHash> {
        let node = &self.nodes[node];
        let (at, proof) = self.fork[node.feed]?;
        (node.seq >= at).then(|| {
            if proof[0] == node.hash {
                proof[1]
            } else {
                proof[0]
            }
        })
    }

    fn hash(&self, node: usize) -> EntryHash {
        self.nodes[node].hash
    }
}

// ── the fold ─────────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum InviteSlot {
    Open,
    Joined(usize),
    Void(Void),
}

struct InviteRec {
    node: usize,
    slot: InviteSlot,
}

struct MemberRec {
    peer: PeerId,
    /// The join entry; `None` for the creator.
    join: Option<usize>,
    feed: Option<usize>,
    descriptor: MemberDescriptor,
    invite: Option<usize>,
    removed: Option<usize>,
}

impl MemberRec {
    /// Whether the membership still stands at creator entry `at`: not removed before it in the
    /// creator's feed and no `leave` of its own in `at`'s causal past.
    fn active(&self, graph: &Graph<'_>, at: usize) -> bool {
        if self.removed.is_some() {
            return false;
        }
        // Any projected leave of the feed in the past ends it, whichever branch it stands on:
        // a creator entry's past never grows, so a back-dated leave on a branch can neither
        // take a freed place back nor void a join that filled it.
        let left = self
            .feed
            .and_then(|feed| graph.leave_reach[feed])
            .is_some_and(|first| first <= graph.nodes[at].seq);
        !left
    }
}

/// The creator's running state while its feed is walked in order.
struct Creator {
    peer: PeerId,
    terms: Terms,
    terms_entry: EntryHash,
    last_change: TermsChange,
    members: Vec<MemberRec>,
    invites: Vec<InviteRec>,
    invite_of: BTreeMap<EntryHash, usize>,
}

impl Creator {
    fn active_member(&self, graph: &Graph<'_>, peer: &PeerId, at: usize) -> Option<usize> {
        self.members
            .iter()
            .position(|member| member.peer == *peer && member.active(graph, at))
    }

    fn judge_join(
        &self,
        graph: &Graph<'_>,
        profile: Profile,
        join: &JoinBody,
        at: usize,
    ) -> Result<usize, Void> {
        let acceptance = &join.acceptance;
        let fail = |reason, by| Err(Void { reason, by });
        let Some(&slot) = self.invite_of.get(&acceptance.invite) else {
            return fail(VoidReason::UnknownInvite, None);
        };
        let record = &self.invites[slot];
        match record.slot {
            InviteSlot::Joined(first) => {
                return fail(VoidReason::InviteUsed, Some(graph.hash(first)));
            }
            InviteSlot::Void(found) => return Err(found),
            InviteSlot::Open => {}
        }
        let Body::Invite(invite) = &graph.nodes[record.node].body else {
            return fail(VoidReason::UnknownInvite, None);
        };
        if acceptance.terms_digest != invite.terms_digest {
            return fail(
                VoidReason::TermsChanged(self.last_change),
                Some(self.terms_entry),
            );
        }
        if acceptance.joiner != invite.invitee || acceptance.key != invite.invitee_key {
            return fail(
                VoidReason::AcceptanceMismatch,
                Some(graph.hash(record.node)),
            );
        }
        if self.active_member(graph, &acceptance.joiner, at).is_some() {
            return fail(VoidReason::AlreadyMember, None);
        }
        // Every membership the creator's feed admitted before this join is in its past, so the
        // count is the same on every host in every order.
        if self.members.len() >= profile.max_memberships() {
            return fail(VoidReason::TooManyMemberships, None);
        }
        let current = self
            .members
            .iter()
            .filter(|member| member.active(graph, at))
            .count();
        if current >= profile.max_members() {
            return fail(VoidReason::RoomFull, None);
        }
        Ok(slot)
    }
}

/// The projection of `set` under `profile`.
///
/// Entries that are outside `profile` or whose causal past is not all held are left out and
/// listed in [`Projection::excluded`]. Every other entry is judged as described in the module
/// documentation.
#[must_use]
pub fn fold(set: &VerifiedSet, profile: Profile) -> Projection {
    let graph = Graph::build(set, profile);
    let count = graph.nodes.len();
    let mut verdict = vec![EntryStatus::Valid; count];

    // Equivocation first: a forked feed has no valid entry from its fork on.
    for &node in &graph.order {
        if let Some(other) = graph.forked(node) {
            verdict[node] = void(VoidReason::Equivocated, Some(other));
        }
    }

    // Stratum 1: the creator's feed, in sequence order.
    let genesis = &set.genesis;
    let mut creator = Creator {
        peer: genesis.entry().author.clone(),
        terms: set.terms.clone(),
        terms_entry: genesis.hash(),
        last_change: TermsChange {
            topic: false,
            budget: false,
        },
        members: vec![MemberRec {
            peer: genesis.entry().author.clone(),
            join: None,
            feed: Some(CREATOR_FEED),
            descriptor: set.creator.clone(),
            invite: None,
            removed: None,
        }],
        invites: Vec::new(),
        invite_of: BTreeMap::new(),
    };
    for &node in &graph.order {
        if graph.nodes[node].feed != CREATOR_FEED || matches!(verdict[node], EntryStatus::Void(_)) {
            continue;
        }
        let hash = graph.hash(node);
        match &graph.nodes[node].body {
            Body::Genesis
            | Body::Chat(_)
            | Body::ChatTalk(_)
            | Body::Summary(_)
            | Body::Proposal(_)
            | Body::Wake(_)
            | Body::Refused(_) => {}
            Body::Mediator(chosen) => {
                if creator
                    .active_member(&graph, &chosen.member, node)
                    .is_none()
                {
                    verdict[node] = void(VoidReason::NotAMember, None);
                }
            }
            Body::Leave => verdict[node] = void(VoidReason::CreatorLeave, None),
            Body::Terms(change) => {
                let next = Terms {
                    name: creator.terms.name.clone(),
                    topic: change.topic.clone(),
                    budget: change.budget,
                };
                if next.digest() != creator.terms.digest() {
                    let changed = TermsChange {
                        topic: next.topic != creator.terms.topic,
                        budget: next.budget != creator.terms.budget,
                    };
                    for invite in &mut creator.invites {
                        if matches!(invite.slot, InviteSlot::Open) {
                            invite.slot = InviteSlot::Void(Void {
                                reason: VoidReason::TermsChanged(changed),
                                by: Some(hash),
                            });
                        }
                    }
                    creator.terms = next;
                    creator.terms_entry = hash;
                    creator.last_change = changed;
                }
            }
            Body::Invite(invite) => {
                if invite.terms_digest != creator.terms.digest() {
                    verdict[node] = void(
                        VoidReason::TermsChanged(creator.last_change),
                        Some(creator.terms_entry),
                    );
                } else if invite.invitee == creator.peer
                    || creator
                        .active_member(&graph, &invite.invitee, node)
                        .is_some()
                {
                    verdict[node] = void(VoidReason::AlreadyMember, None);
                } else {
                    creator.invite_of.insert(hash, creator.invites.len());
                    creator.invites.push(InviteRec {
                        node,
                        slot: InviteSlot::Open,
                    });
                }
            }
            Body::Join(join) => match creator.judge_join(&graph, profile, join, node) {
                Ok(slot) => {
                    creator.invites[slot].slot = InviteSlot::Joined(node);
                    let acceptance = &join.acceptance;
                    // A join spends the consent: the joiner's other open invites are void.
                    for (other, record) in creator.invites.iter_mut().enumerate() {
                        let theirs = matches!(
                            &graph.nodes[record.node].body,
                            Body::Invite(body) if body.invitee == acceptance.joiner
                        );
                        if other != slot && theirs && matches!(record.slot, InviteSlot::Open) {
                            record.slot = InviteSlot::Void(Void {
                                reason: VoidReason::AlreadyMember,
                                by: Some(hash),
                            });
                        }
                    }
                    let feed = graph
                        .feed_ids
                        .get(&FeedKey::member(acceptance.joiner.clone(), &hash))
                        .copied();
                    creator.members.push(MemberRec {
                        peer: acceptance.joiner.clone(),
                        join: Some(node),
                        feed,
                        descriptor: acceptance.descriptor.clone(),
                        invite: Some(creator.invites[slot].node),
                        removed: None,
                    });
                }
                Err(found) => verdict[node] = EntryStatus::Void(found),
            },
            Body::Remove(remove) => {
                if remove.target == creator.peer {
                    verdict[node] = void(VoidReason::CreatorTarget, None);
                } else if let Some(member) = creator.active_member(&graph, &remove.target, node) {
                    creator.members[member].removed = Some(node);
                } else {
                    verdict[node] = void(VoidReason::NotAMember, None);
                }
            }
        }
    }

    // Stratum 4: member feeds, judged against the creator's.
    let mut member_of_feed: Vec<Option<usize>> = vec![None; graph.feeds.len()];
    for (index, member) in creator.members.iter().enumerate() {
        if let Some(feed) = member.feed {
            member_of_feed[feed] = Some(index);
        }
    }
    for &node in &graph.order {
        let this = &graph.nodes[node];
        if this.feed == CREATOR_FEED || matches!(verdict[node], EntryStatus::Void(_)) {
            continue;
        }
        let Some(member) = member_of_feed[this.feed] else {
            verdict[node] = void(
                VoidReason::NoMembership,
                Some(EntryHash::from_hash(graph.feeds[this.feed].membership)),
            );
            continue;
        };
        if this.body.is_authority() {
            verdict[node] = void(VoidReason::NotAuthority, None);
            continue;
        }
        if let Some(removal) = creator.members[member].removed {
            if !graph.seen_by(node, graph.nodes[removal].seq) {
                verdict[node] = void(VoidReason::Removed, Some(graph.hash(removal)));
                continue;
            }
        }
        if let Some((leave_seq, leave)) = graph.first_leave[this.feed] {
            if this.seq > leave_seq {
                verdict[node] = void(VoidReason::Left, Some(graph.hash(leave)));
            }
        }
    }

    // Talk: who may speak, the mediator, summaries, proposals and wake evidence.
    let mut talk = talk::judge(
        &graph,
        profile,
        &creator.members,
        &creator.peer,
        &mut verdict,
    );

    // Outputs, in room order.
    // The last creator seq the fold judged: entries from a creator fork on are void and free
    // nothing.
    let horizon = graph.fork[CREATOR_FEED].map_or(u64::MAX, |(at, _)| at.saturating_sub(1));
    let members: Vec<Member> = creator
        .members
        .iter()
        .map(|record| {
            // One rule for the place: it is free once the creator removed the member, or some
            // leave of the member is in a valid creator entry's past, or the member's chain
            // holds a leave that the next creator entry will cite. A leave that only stands on a
            // fork branch nobody cites holds it.
            let holds_place = record.removed.is_none()
                && !record.feed.is_some_and(|feed| {
                    graph.ordinary_leave[feed]
                        || graph.leave_reach[feed].is_some_and(|first| first <= horizon)
                });
            let state = if let Some(removal) = record.removed {
                MemberState::Removed {
                    entry: graph.hash(removal),
                }
            } else if let Some((_, leave)) = record.feed.and_then(|feed| graph.first_leave[feed]) {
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
    for (slot, record) in creator.invites.iter().enumerate() {
        invite_slot.insert(record.node, slot);
    }
    let mut invites = Vec::new();
    for &node in &graph.order {
        let Body::Invite(body) = &graph.nodes[node].body else {
            continue;
        };
        let hash = graph.hash(node);
        let inviter = graph.nodes[node].entry.entry().author.clone();
        let slot = invite_slot
            .get(&node)
            .map(|&slot| creator.invites[slot].slot);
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

    Projection {
        room: *set.room(),
        version: profile.version(),
        creator: creator.peer,
        terms: creator.terms,
        terms_entry: creator.terms_entry,
        members,
        invites,
        posts,
        refusals,
        equivocations,
        excluded: graph.excluded,
        statuses,
        evidence,
        talk,
    }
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
