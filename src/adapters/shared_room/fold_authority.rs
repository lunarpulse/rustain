//! The authority walk of the fold (AD-2802, ADR-28-1-02).
//!
//! The walk takes the entries that claim authority in room order, which extends causality, and
//! judges each against the state its own causal past holds. Version 1 has one authority holder,
//! the creator, whose feed is linear: the walk is that feed in `seq` order. A profile with
//! co-operators and succession has more:
//!
//! - **Stratum 1, the chain.** The creator's steps (`terms` that change the digest,
//!   `coop_appoint`, `coop_withdraw`, `succession`, `archive`) form a [`Chain`]. Any two valid
//!   steps are comparable: after a `succession` only the successor holds the role, and it holds
//!   it only in entries that have the `succession` in their past. So the steps an entry has in its
//!   past are a prefix of the chain, and [`Graph::chain_pos`] names its last one: the roles that
//!   entry was written under. The steps after it are the ones concurrent with it, up to the first
//!   that has the entry in its past ([`Graph::reach`]).
//! - **Stratum 2, co-operator removals,** judged against stratum 1 only: concurrent removals do
//!   not void each other.
//! - **Stratum 3, co-operator invites and joins,** judged against strata 1 and 2.
//! - **Stratum 4, member entries,** judged against all of them (in `fold`).
//!
//! An authority entry is valid only if its signer held the role in its causal past. An entry
//! concurrent with the step that takes the role away (a withdrawal, an archive, a terms change
//! for a join) is void; one that precedes it stays valid; one that follows it is judged afresh.
//! The walk judges against the past only, so a concurrent invalidator that comes later in room
//! order is found by [`violations`] after the walk, and the walk runs again with those entries
//! voided. The voided set only grows, so the runs end; the result is a function of the set.

use std::collections::{BTreeMap, BTreeSet};

use super::fold::{EntryStatus, TermsChange, VerifiedSet, Void, VoidReason, void};
use super::fold_graph::{Body, CREATOR_FEED, Graph, LeaveIndex};
use super::object::{EntryHash, FeedKey, Hash32, JoinBody, MemberDescriptor, RoomId, Terms};
use super::profile::Profile;
use crate::domain::models::PeerId;

/// What a step of the chain did.
#[derive(Clone, Copy, Debug)]
pub(super) enum Effect {
    /// New terms: the digest changed.
    Terms(TermsChange),
    Appoint,
    Withdraw,
    Succession,
    Archive,
    /// The creator names the member whose agent mediates.
    Mediator,
}

pub(super) struct Step {
    pub(super) node: usize,
    pub(super) effect: Effect,
    /// The member an appointment, withdrawal or succession names.
    pub(super) member: Option<PeerId>,
}

/// The valid stratum-1 steps in the order the walk took them.
///
/// While every step has the one before it in its causal past the chain is totally ordered, the
/// steps an entry has in its past are a prefix, and two binary searches answer where an entry
/// stands. A chain with two steps that do not see each other (the fork of a succession, until
/// the fold voids one branch) has no such prefix; its positions are found by linear scans.
#[derive(Default)]
pub(super) struct Chain {
    pub(super) steps: Vec<Step>,
    unordered: bool,
}

impl Graph<'_> {
    /// The last step of `chain` in the causal past of `node`: the position of the state the
    /// entry was written under. `None` before any step.
    pub(super) fn chain_pos(&self, chain: &Chain, node: usize) -> Option<usize> {
        if chain.unordered {
            return chain
                .steps
                .iter()
                .rposition(|step| self.seen_by(step.node, node));
        }
        chain
            .steps
            .partition_point(|step| self.seen_by(step.node, node))
            .checked_sub(1)
    }

    /// The first step of `chain` that has `node` in its causal past; every step between
    /// [`Self::chain_pos`] and it is concurrent with `node`.
    pub(super) fn reach(&self, chain: &Chain, node: usize) -> Option<usize> {
        if chain.unordered {
            return chain
                .steps
                .iter()
                .position(|step| self.seen_by(node, step.node));
        }
        let first = chain
            .steps
            .partition_point(|step| !self.seen_by(node, step.node));
        (first < chain.steps.len()).then_some(first)
    }
}

/// The roles in force after a step.
#[derive(Clone)]
pub(super) struct RoleState {
    pub(super) creator: PeerId,
    /// Co-operators, each with the membership (feed key) the appointment was made to: a member
    /// who is removed and joins again is no co-operator.
    pub(super) coops: BTreeMap<PeerId, Hash32>,
    pub(super) archived: Option<usize>,
    /// Former creators and the `succession` that ended each one's authority.
    pub(super) former: Vec<(PeerId, usize)>,
}

#[derive(Clone, Copy)]
pub(super) enum InviteSlot {
    Open,
    Joined(usize),
    Void(Void),
}

pub(super) struct InviteRec {
    pub(super) node: usize,
    pub(super) slot: InviteSlot,
}

pub(super) struct MemberRec {
    pub(super) peer: PeerId,
    /// The join entry; `None` for the founding creator.
    pub(super) join: Option<usize>,
    pub(super) feed: Option<usize>,
    pub(super) descriptor: MemberDescriptor,
    pub(super) invite: Option<usize>,
    /// The valid removals of this membership, in room order.
    pub(super) removed: Vec<usize>,
    /// The `succession` (or the creator's `leave` of an archived room) that ended it.
    pub(super) ended_by: Option<usize>,
}

impl MemberRec {
    /// Whether the membership still stands at entry `at`: no removal, succession or `leave` of
    /// its own in `at`'s causal past.
    pub(super) fn active(&self, graph: &Graph<'_>, leaves: &LeaveIndex, at: usize) -> bool {
        // A removal or a leave in the past ends it, whichever branch of a fork it stands on: an
        // entry's past never grows, so a back-dated leave on a branch can neither take a freed
        // place back nor void a join that filled it.
        if self
            .removed
            .iter()
            .any(|&removal| graph.seen_by(removal, at))
        {
            return false;
        }
        if self.ended_by.is_some_and(|ended| graph.seen_by(ended, at)) {
            return false;
        }
        let head = &graph.nodes[at];
        let left = self.feed.is_some_and(|feed| {
            leaves
                .first_seen(graph, feed, head.feed)
                .is_some_and(|first| first <= head.seq)
        });
        !left
    }

    /// The feed key of this membership: the room ID for the founder, the join hash otherwise.
    pub(super) fn membership(&self, graph: &Graph<'_>, room: &RoomId) -> Hash32 {
        match self.join {
            Some(join) => *graph.hash(join).as_hash(),
            None => *room.as_hash(),
        }
    }
}

/// The running state while the authority entries are walked in room order.
pub(super) struct Walk {
    pub(super) terms: Terms,
    pub(super) terms_entry: EntryHash,
    pub(super) last_change: TermsChange,
    pub(super) members: Vec<MemberRec>,
    pub(super) invites: Vec<InviteRec>,
    pub(super) invite_of: BTreeMap<EntryHash, usize>,
    pub(super) chain: Chain,
    /// The roles after each step of the chain.
    pub(super) states: Vec<RoleState>,
    /// The roles before any step.
    pub(super) base: RoleState,
    /// Every valid removal, in room order.
    pub(super) removals: Vec<usize>,
    /// The first valid `archive`.
    pub(super) archive: Option<usize>,
    /// `leave` entries of a member feed written by the creator of a room not archived: void, but
    /// the leave index was built without knowing it.
    pub(super) guarded: Vec<usize>,
}

impl Walk {
    /// The roles after step `at` (before any step for `None`).
    pub(super) fn state(&self, at: Option<usize>) -> &RoleState {
        at.map_or(&self.base, |step| &self.states[step])
    }

    /// The roles after the last step.
    pub(super) fn latest(&self) -> &RoleState {
        self.states.last().unwrap_or(&self.base)
    }

    fn push_step(
        &mut self,
        graph: &Graph<'_>,
        node: usize,
        effect: Effect,
        member: Option<PeerId>,
        update: impl FnOnce(&mut RoleState),
    ) {
        let mut next = self.latest().clone();
        update(&mut next);
        if let Some(last) = self.chain.steps.last()
            && !graph.seen_by(last.node, node)
        {
            self.chain.unordered = true;
        }
        self.chain.steps.push(Step {
            node,
            effect,
            member,
        });
        self.states.push(next);
    }

    pub(super) fn active_member(
        &self,
        graph: &Graph<'_>,
        leaves: &LeaveIndex,
        peer: &PeerId,
        at: usize,
    ) -> Option<usize> {
        self.members
            .iter()
            .position(|member| member.peer == *peer && member.active(graph, leaves, at))
    }

    /// The verdict on an authority entry that fails what its signer needed: `Some` void, or
    /// `None` when the signer held the role in the entry's causal past (profile 3 only).
    fn refuse_role(
        &self,
        graph: &Graph<'_>,
        leaves: &LeaveIndex,
        node: usize,
        at: Option<usize>,
    ) -> Option<EntryStatus> {
        let this = &graph.nodes[node];
        let state = self.state(at);
        if let Some(archive) = state.archived
            && !matches!(this.body, Body::Leave)
        {
            return Some(void(VoidReason::Archived, Some(graph.hash(archive))));
        }
        // A `leave` is judged with the member's other entries, by `judge_members`.
        if matches!(this.body, Body::Leave) {
            return None;
        }
        if this.feed != CREATOR_FEED {
            let Some(record) = self
                .members
                .iter()
                .find(|member| member.feed == Some(this.feed))
            else {
                return Some(void(
                    VoidReason::NoMembership,
                    Some(EntryHash::from_hash(graph.feeds[this.feed].membership)),
                ));
            };
            if let Some(&removal) = record
                .removed
                .iter()
                .find(|&&removal| graph.seen_by(removal, node))
            {
                return Some(void(VoidReason::Removed, Some(graph.hash(removal))));
            }
            if !record.active(graph, leaves, node) {
                let by = record
                    .ended_by
                    .map(|ended| graph.hash(ended))
                    .or_else(|| leaves.first_leave[this.feed].map(|(_, leave)| graph.hash(leave)));
                return Some(void(VoidReason::Left, by));
            }
        }
        let author = &this.entry.entry().author;
        let creator_only = !matches!(this.body, Body::Invite(_) | Body::Join(_) | Body::Remove(_));
        let is_creator = state.creator == *author;
        let is_coop = state
            .coops
            .get(author)
            .is_some_and(|membership| *membership == graph.feeds[this.feed].membership);
        if is_creator || (is_coop && !creator_only) {
            // The founder's own feed takes authority entries only while its membership stands.
            if this.feed == CREATOR_FEED && !self.members[0].active(graph, leaves, node) {
                let by = self.members[0].ended_by.map(|ended| graph.hash(ended));
                return Some(void(VoidReason::Left, by));
            }
            return None;
        }
        Some(
            match state.former.iter().find(|(former, _)| former == author) {
                Some(&(_, succession)) => void(VoidReason::Succeeded, Some(graph.hash(succession))),
                None => void(VoidReason::NotAuthority, None),
            },
        )
    }

    fn judge_join(
        &self,
        graph: &Graph<'_>,
        leaves: &LeaveIndex,
        profile: Profile,
        multi: bool,
        author: &PeerId,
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
        // The host that invited completes the join: a join by anyone else is not the inviter's.
        if multi && graph.nodes[record.node].entry.entry().author != *author {
            return fail(VoidReason::NotAuthority, None);
        }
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
        if self
            .active_member(graph, leaves, &acceptance.joiner, at)
            .is_some()
        {
            return fail(VoidReason::AlreadyMember, None);
        }
        // Every membership admitted before this join in room order is counted, so the count is
        // the same on every host in every order.
        if self.members.len() >= profile.max_memberships() {
            return fail(VoidReason::TooManyMemberships, None);
        }
        let current = self
            .members
            .iter()
            .filter(|member| member.active(graph, leaves, at))
            .count();
        if current >= profile.max_members() {
            return fail(VoidReason::RoomFull, None);
        }
        Ok(slot)
    }
}

/// The outcome of one walk.
pub(super) struct Walked {
    pub(super) verdict: Vec<EntryStatus>,
    /// Whether the walk judged the node (member entries are judged by [`judge_members`]).
    pub(super) walked: Vec<bool>,
    pub(super) walk: Walk,
    pub(super) leaves: LeaveIndex,
}

/// Walk the authority entries of `graph` in room order. `forced` are entries an earlier walk
/// found void by an invalidator that came later in room order.
#[must_use]
pub(super) fn walk(
    set: &VerifiedSet,
    graph: &Graph<'_>,
    profile: Profile,
    multi: bool,
    forced: &BTreeMap<usize, Void>,
) -> Walked {
    let count = graph.nodes.len();
    let mut verdict = vec![EntryStatus::Valid; count];

    // Equivocation first: a forked feed has no valid entry from its fork on. With several
    // authority holders an authority entry that another author's authority entry has in its
    // causal past survives the fork; `violations` voids the ones nobody built on.
    for &node in &graph.order {
        if let Some(other) = graph.forked(node) {
            if multi && graph.nodes[node].body.is_authority() {
                continue;
            }
            verdict[node] = void(VoidReason::Equivocated, Some(other));
        }
    }
    for (&node, found) in forced {
        verdict[node] = EntryStatus::Void(*found);
    }
    let ignored: BTreeSet<usize> = forced.keys().copied().collect();
    let leaves = LeaveIndex::build(graph, &ignored);

    let genesis = &set.genesis;
    let founder = genesis.entry().author.clone();
    let mut walk = Walk {
        terms: set.terms.clone(),
        terms_entry: genesis.hash(),
        last_change: TermsChange {
            topic: false,
            budget: false,
        },
        members: vec![MemberRec {
            peer: founder.clone(),
            join: None,
            feed: Some(CREATOR_FEED),
            descriptor: set.creator.clone(),
            invite: None,
            removed: Vec::new(),
            ended_by: None,
        }],
        invites: Vec::new(),
        invite_of: BTreeMap::new(),
        chain: Chain::default(),
        states: Vec::new(),
        base: RoleState {
            creator: founder,
            coops: BTreeMap::new(),
            archived: None,
            former: Vec::new(),
        },
        removals: Vec::new(),
        archive: None,
        guarded: Vec::new(),
    };
    let mut walked = vec![false; count];

    for &node in &graph.order {
        let this = &graph.nodes[node];
        let handled = if multi {
            this.body.is_authority() || matches!(this.body, Body::Leave)
        } else {
            this.feed == CREATOR_FEED
        };
        if !handled || matches!(verdict[node], EntryStatus::Void(_)) {
            continue;
        }
        walked[node] = !matches!(this.body, Body::Leave);
        // A feed no admitted membership stands on gets no table and no judgment here: its
        // entries are void for want of a membership (a `leave` is judged with the members').
        if multi
            && this.feed != CREATOR_FEED
            && !walk
                .members
                .iter()
                .any(|member| member.feed == Some(this.feed))
        {
            if !matches!(this.body, Body::Leave) {
                verdict[node] = void(
                    VoidReason::NoMembership,
                    Some(EntryHash::from_hash(graph.feeds[this.feed].membership)),
                );
            }
            continue;
        }
        let hash = graph.hash(node);
        let author = &this.entry.entry().author;
        let at = if multi {
            graph.chain_pos(&walk.chain, node)
        } else {
            None
        };
        if multi && let Some(refused) = walk.refuse_role(graph, &leaves, node, at) {
            verdict[node] = refused;
            continue;
        }
        match &this.body {
            Body::Genesis
            | Body::Chat(_)
            | Body::ChatTalk(_)
            | Body::Summary(_)
            | Body::Proposal(_)
            | Body::Wake(_)
            | Body::ItemMediator(_)
            | Body::Item(_)
            | Body::Take(_)
            | Body::Release(_)
            | Body::Contribution(_)
            | Body::DiscussionClose(_)
            | Body::Bundle(_)
            | Body::BundleAccept(_)
            | Body::SendBack(_)
            | Body::Decision(_)
            | Body::FallbackPermission(_)
            | Body::ApprovalWait(_)
            | Body::ApprovalClear(_)
            | Body::FallbackApplied(_)
            | Body::Spend(_)
            | Body::Limit(_)
            | Body::LimitReached(_)
            | Body::ForceClose(_)
            | Body::Reopen(_)
            | Body::Hold(_)
            | Body::HoldRelease(_)
            | Body::Refused(_) => {}
            Body::Mediator(chosen) => {
                if walk
                    .active_member(graph, &leaves, &chosen.member, node)
                    .is_some()
                {
                    walk.push_step(
                        graph,
                        node,
                        Effect::Mediator,
                        Some(chosen.member.clone()),
                        |_| {},
                    );
                } else {
                    verdict[node] = void(VoidReason::NotAMember, None);
                }
            }
            Body::Leave => {
                if !multi {
                    verdict[node] = void(VoidReason::CreatorLeave, None);
                } else if walk.state(at).creator == *author {
                    // The creator's `leave` is valid only once the room is archived.
                    if walk.state(at).archived.is_some() {
                        if this.feed == CREATOR_FEED && walk.members[0].ended_by.is_none() {
                            walk.members[0].ended_by = Some(node);
                        }
                    } else if this.feed == CREATOR_FEED {
                        verdict[node] = void(VoidReason::CreatorLeave, None);
                    } else {
                        walk.guarded.push(node);
                    }
                }
            }
            Body::Terms(change) => {
                let next = Terms {
                    name: walk.terms.name.clone(),
                    topic: change.topic.clone(),
                    budget: change.budget,
                };
                if next.digest() != walk.terms.digest() {
                    let changed = TermsChange {
                        topic: next.topic != walk.terms.topic,
                        budget: next.budget != walk.terms.budget,
                    };
                    for invite in &mut walk.invites {
                        if matches!(invite.slot, InviteSlot::Open) {
                            invite.slot = InviteSlot::Void(Void {
                                reason: VoidReason::TermsChanged(changed),
                                by: Some(hash),
                            });
                        }
                    }
                    walk.terms = next;
                    walk.terms_entry = hash;
                    walk.last_change = changed;
                    if multi {
                        walk.push_step(graph, node, Effect::Terms(changed), None, |_| {});
                    }
                }
            }
            Body::Invite(invite) => {
                let refusal = if invite.terms_digest != walk.terms.digest() {
                    Some(Void {
                        reason: VoidReason::TermsChanged(walk.last_change),
                        by: Some(walk.terms_entry),
                    })
                } else if invite.invitee == walk.state(at).creator
                    || walk
                        .active_member(graph, &leaves, &invite.invitee, node)
                        .is_some()
                {
                    Some(Void {
                        reason: VoidReason::AlreadyMember,
                        by: None,
                    })
                } else {
                    None
                };
                if let Some(found) = refusal {
                    verdict[node] = EntryStatus::Void(found);
                    // With several issuers a join can arrive for an invite that was void when
                    // it was walked: the join then names the invite's own reason.
                    if multi {
                        walk.invite_of.insert(hash, walk.invites.len());
                        walk.invites.push(InviteRec {
                            node,
                            slot: InviteSlot::Void(found),
                        });
                    }
                } else {
                    walk.invite_of.insert(hash, walk.invites.len());
                    walk.invites.push(InviteRec {
                        node,
                        slot: InviteSlot::Open,
                    });
                }
            }
            Body::Join(join) => {
                match walk.judge_join(graph, &leaves, profile, multi, author, join, node) {
                    Ok(slot) => {
                        walk.invites[slot].slot = InviteSlot::Joined(node);
                        let acceptance = &join.acceptance;
                        // A join spends the consent: the joiner's other open invites are void.
                        for (other, record) in walk.invites.iter_mut().enumerate() {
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
                        let invite = walk.invites[slot].node;
                        walk.members.push(MemberRec {
                            peer: acceptance.joiner.clone(),
                            join: Some(node),
                            feed,
                            descriptor: acceptance.descriptor.clone(),
                            invite: Some(invite),
                            removed: Vec::new(),
                            ended_by: None,
                        });
                    }
                    Err(found) => verdict[node] = EntryStatus::Void(found),
                }
            }
            Body::Remove(remove) => {
                if remove.target == walk.state(at).creator {
                    verdict[node] = void(VoidReason::CreatorTarget, None);
                } else if let Some(member) =
                    walk.active_member(graph, &leaves, &remove.target, node)
                {
                    walk.members[member].removed.push(node);
                    walk.removals.push(node);
                } else {
                    verdict[node] = void(VoidReason::NotAMember, None);
                }
            }
            Body::CoopAppoint(target) => {
                let state = walk.state(at);
                if state.creator == target.member || state.coops.contains_key(&target.member) {
                    verdict[node] = void(VoidReason::AlreadyMember, None);
                } else if let Some(member) =
                    walk.active_member(graph, &leaves, &target.member, node)
                {
                    let membership = walk.members[member].membership(graph, set.room());
                    walk.push_step(
                        graph,
                        node,
                        Effect::Appoint,
                        Some(target.member.clone()),
                        |state| {
                            state.coops.insert(target.member.clone(), membership);
                        },
                    );
                } else {
                    verdict[node] = void(VoidReason::NotAMember, None);
                }
            }
            Body::CoopWithdraw(target) => {
                if walk.state(at).coops.contains_key(&target.member) {
                    walk.push_step(
                        graph,
                        node,
                        Effect::Withdraw,
                        Some(target.member.clone()),
                        |state| {
                            state.coops.remove(&target.member);
                        },
                    );
                } else {
                    verdict[node] = void(VoidReason::NotAMember, None);
                }
            }
            Body::Succession(target) => {
                let old = walk.state(at).creator.clone();
                let named = target.successor.clone();
                if named == old || walk.active_member(graph, &leaves, &named, node).is_none() {
                    verdict[node] = void(VoidReason::NotSuccessor, None);
                } else {
                    if let Some(former) = walk.active_member(graph, &leaves, &old, node) {
                        walk.members[former].ended_by = Some(node);
                    }
                    walk.push_step(
                        graph,
                        node,
                        Effect::Succession,
                        Some(named.clone()),
                        |state| {
                            state.former.push((old.clone(), node));
                            state.creator = named.clone();
                            state.coops.remove(&named);
                        },
                    );
                }
            }
            Body::Archive => {
                walk.push_step(graph, node, Effect::Archive, None, |state| {
                    state.archived = Some(node);
                });
                if walk.archive.is_none() {
                    walk.archive = Some(node);
                }
            }
        }
    }

    Walked {
        verdict,
        walked,
        walk,
        leaves,
    }
}

/// The entries a walk judged valid that an invalidator voids, though the invalidator came
/// later in room order than the entry: concurrent with it, so not in its causal past.
///
/// In this order, and only the first group that finds anything is returned, because a later
/// group judges against what the earlier ones settle:
///
/// 1. a fork: an authority entry at or after its feed's fork that no valid authority entry of
///    another author has in its causal past (a fork never undoes what others built on);
/// 2. invalidators of the chain: a withdrawal, an archive, a terms change for a join, and a
///    `succession` that names the author of a concurrent `remove` or `leave`;
/// 3. removals applied to the entries of their target that they do not have in their past: to
///    co-operator invites and joins, and, when the removal is the creator's, to removals too
///    (co-operator removals do not void each other). A removal is itself void when its author's
///    role was withdrawn concurrently, which group 2 settles first.
#[must_use]
pub(super) fn violations(graph: &Graph<'_>, walked: &Walked) -> BTreeMap<usize, Void> {
    let walk = &walked.walk;
    let mut found = BTreeMap::new();

    // 1. Forks.
    let mut last_valid: BTreeMap<usize, u64> = BTreeMap::new();
    for &node in &graph.order {
        let this = &graph.nodes[node];
        if walked.walked[node] && matches!(walked.verdict[node], EntryStatus::Valid) {
            let last = last_valid.entry(this.feed).or_insert(this.seq);
            *last = (*last).max(this.seq);
        }
    }
    for &node in &graph.order {
        let this = &graph.nodes[node];
        let Some(other) = graph.forked(node) else {
            continue;
        };
        if !this.body.is_authority() || !matches!(walked.verdict[node], EntryStatus::Valid) {
            continue;
        }
        let author = &this.entry.entry().author;
        // Whoever the entry itself names holds its role from the entry: that one's entries are
        // no seal on it, or a creator could seal a rival succession with a key it chose.
        let named = match &this.body {
            Body::Succession(body) => Some(&body.successor),
            Body::CoopAppoint(body) | Body::CoopWithdraw(body) => Some(&body.member),
            _ => None,
        };
        let built_on = last_valid.iter().any(|(&feed, &last)| {
            let builder = &graph.feeds[feed].author;
            builder != author
                && Some(builder) != named
                && graph.table(feed)[node].is_some_and(|first| last >= first)
        });
        if !built_on {
            found.insert(
                node,
                Void {
                    reason: VoidReason::Equivocated,
                    by: Some(other),
                },
            );
        }
    }
    if !found.is_empty() {
        return found;
    }

    // 2. The chain.
    for &node in &graph.order {
        if !matches!(walked.verdict[node], EntryStatus::Valid) {
            continue;
        }
        if walk.guarded.contains(&node) {
            found.insert(
                node,
                Void {
                    reason: VoidReason::CreatorLeave,
                    by: None,
                },
            );
            continue;
        }
        let this = &graph.nodes[node];
        if !walked.walked[node]
            || !matches!(this.body, Body::Invite(_) | Body::Join(_) | Body::Remove(_))
        {
            continue;
        }
        let author = &this.entry.entry().author;
        for step in concurrent_steps(graph, walk, node) {
            let reason = match step.effect {
                Effect::Withdraw if step.member.as_ref() == Some(author) => {
                    Some(VoidReason::CoopWithdrawn)
                }
                Effect::Terms(change) if matches!(this.body, Body::Join(_)) => {
                    Some(VoidReason::TermsChanged(change))
                }
                Effect::Archive => Some(VoidReason::Archived),
                Effect::Succession if matches!(&this.body, Body::Remove(body) if Some(&body.target) == step.member.as_ref()) => {
                    Some(VoidReason::CreatorTarget)
                }
                _ => None,
            };
            if let Some(reason) = reason {
                found.insert(
                    node,
                    Void {
                        reason,
                        by: Some(graph.hash(step.node)),
                    },
                );
                break;
            }
        }
    }
    // A member who becomes the creator at a `succession` cannot have left at the same time.
    for &node in &graph.leaves {
        let admitted = walk
            .members
            .iter()
            .any(|member| member.feed == Some(graph.nodes[node].feed));
        if !admitted || !matches!(walked.verdict[node], EntryStatus::Valid) {
            continue;
        }
        let author = &graph.nodes[node].entry.entry().author;
        let named = concurrent_steps(graph, walk, node).iter().find(|step| {
            matches!(step.effect, Effect::Succession) && step.member.as_ref() == Some(author)
        });
        if let Some(step) = named {
            found.insert(
                node,
                Void {
                    reason: VoidReason::CreatorLeave,
                    by: Some(graph.hash(step.node)),
                },
            );
        }
    }
    if !found.is_empty() {
        return found;
    }

    // 3. Removals.
    let mut by_target: BTreeMap<&PeerId, Vec<usize>> = BTreeMap::new();
    for &removal in &walk.removals {
        if let Body::Remove(body) = &graph.nodes[removal].body {
            by_target.entry(&body.target).or_default().push(removal);
        }
    }
    let by_creator: BTreeSet<usize> = walk
        .removals
        .iter()
        .copied()
        .filter(|&removal| {
            let at = graph.chain_pos(&walk.chain, removal);
            walk.state(at).creator == graph.nodes[removal].entry.entry().author
        })
        .collect();
    for &node in &graph.order {
        let this = &graph.nodes[node];
        if !matches!(walked.verdict[node], EntryStatus::Valid)
            || !walked.walked[node]
            || !matches!(this.body, Body::Invite(_) | Body::Join(_) | Body::Remove(_))
        {
            continue;
        }
        let Some(hits) = by_target.get(&this.entry.entry().author) else {
            continue;
        };
        let is_removal = matches!(this.body, Body::Remove(_));
        for &removal in hits {
            if removal == node || (is_removal && !by_creator.contains(&removal)) {
                continue;
            }
            if !graph.seen_by(node, removal) {
                found.insert(
                    node,
                    Void {
                        reason: VoidReason::Removed,
                        by: Some(graph.hash(removal)),
                    },
                );
                break;
            }
        }
    }
    found
}

/// The steps of the chain concurrent with `node`: after the last it has in its past, up to the
/// first that has it in theirs.
pub(super) fn concurrent_steps<'w>(graph: &Graph<'_>, walk: &'w Walk, node: usize) -> &'w [Step] {
    let start = graph
        .chain_pos(&walk.chain, node)
        .map_or(0, |position| position + 1);
    let end = graph
        .reach(&walk.chain, node)
        .unwrap_or(walk.chain.steps.len());
    walk.chain.steps.get(start..end).unwrap_or_default()
}

/// Stratum 4: judge every entry the walk did not, against the memberships it built. Returns the
/// member record each member feed belongs to.
pub(super) fn judge_members(
    graph: &Graph<'_>,
    walked: &mut Walked,
    multi: bool,
) -> Vec<Option<usize>> {
    let mut member_of_feed: Vec<Option<usize>> = vec![None; graph.feeds.len()];
    for (index, member) in walked.walk.members.iter().enumerate() {
        if let Some(feed) = member.feed {
            member_of_feed[feed] = Some(index);
        }
    }
    for &node in &graph.order {
        let this = &graph.nodes[node];
        let skip = if multi {
            walked.walked[node]
        } else {
            this.feed == CREATOR_FEED
        };
        if skip || matches!(walked.verdict[node], EntryStatus::Void(_)) {
            continue;
        }
        let Some(member) = member_of_feed[this.feed] else {
            walked.verdict[node] = void(
                VoidReason::NoMembership,
                Some(EntryHash::from_hash(graph.feeds[this.feed].membership)),
            );
            continue;
        };
        if this.body.is_authority() {
            walked.verdict[node] = void(VoidReason::NotAuthority, None);
            continue;
        }
        let record = &walked.walk.members[member];
        if let Some(&removal) = record
            .removed
            .iter()
            .find(|&&removal| !graph.seen_by(node, removal))
        {
            walked.verdict[node] = void(VoidReason::Removed, Some(graph.hash(removal)));
            continue;
        }
        if let Some(ended) = record.ended_by
            && !graph.seen_by(node, ended)
        {
            walked.verdict[node] = void(VoidReason::Left, Some(graph.hash(ended)));
            continue;
        }
        if let Some(archive) = walked.walk.archive
            && !matches!(this.body, Body::Leave | Body::Refused(_))
            && !graph.seen_by(node, archive)
        {
            walked.verdict[node] = void(VoidReason::Archived, Some(graph.hash(archive)));
            continue;
        }
        if let Some((leave_seq, leave)) = walked.leaves.first_leave[this.feed]
            && this.seq > leave_seq
        {
            walked.verdict[node] = void(VoidReason::Left, Some(graph.hash(leave)));
        }
    }
    member_of_feed
}
