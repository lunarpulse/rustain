//! The causal graph of the projected entries (AD-2801), the structure the fold judges on.
//!
//! [`Graph::build`] takes the entries a [`VerifiedSet`] holds, leaves out the ones the profile
//! does not know or whose causal past is not all held, puts the rest in one total room order that
//! extends causality (ties by entry hash), and answers the one causal question every rule asks:
//! "is entry X in the causal past of entry Y?" ([`Graph::seen_by`]). The answer comes from a
//! `reach` table per feed: the lowest `seq` of that feed's entries that have the entry in their
//! past. A table costs one cell per entry and is made when first asked for, and the fold asks
//! only for feeds of memberships it admitted (at most `MAX_MEMBERSHIPS`), never for a feed a
//! stranger started: what a room costs does not grow with the feeds a hostile member can start.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::sync::OnceLock;

use super::fold::VerifiedSet;
use super::object::{
    ChatBody, ChatBodyV2, ChatBodyV5, CloseProposalBody, ContributionBody, CoopBody,
    DiscussionCloseBody, EntryHash, FeedKey, InviteBody, ItemBody, JoinBody, MediatorBody,
    MediatorBodyV5, RefusedBody, ReleaseBody, RemoveBody, SuccessionBody, SummaryBody, TakeBody,
    TermsBody, VerifiedEntry, WakeBody,
};
use super::object_approval::{
    ApprovalClearBody, ApprovalWaitBody, FallbackAppliedBody, FallbackPermissionBody,
};
use super::object_decide::{BundleAcceptBody, BundleBody, DecisionBody, SendBackBody};
use super::object_spend::{
    ForceCloseBody, HoldBody, HoldReleaseBody, LimitBody, LimitReachedBody, ReopenBody, SpendBody,
};
use super::profile::{Kind, Profile};

/// What a projected entry says, read once.
pub(super) enum Body {
    Genesis,
    Invite(InviteBody),
    Join(JoinBody),
    Leave,
    Remove(RemoveBody),
    Terms(TermsBody),
    Refused(RefusedBody),
    Chat(ChatBody),
    /// A chat of a profile with addressing: it names members and may answer a message. In a
    /// profile with items it may belong to one item's discussion.
    ChatTalk(ChatBodyV5),
    Mediator(MediatorBody),
    /// A `mediator` of a profile with items that names one item.
    ItemMediator(MediatorBodyV5),
    Item(ItemBody),
    Take(TakeBody),
    Release(ReleaseBody),
    Contribution(ContributionBody),
    DiscussionClose(DiscussionCloseBody),
    Bundle(BundleBody),
    BundleAccept(BundleAcceptBody),
    SendBack(SendBackBody),
    Decision(DecisionBody),
    FallbackPermission(FallbackPermissionBody),
    ApprovalWait(ApprovalWaitBody),
    ApprovalClear(ApprovalClearBody),
    FallbackApplied(FallbackAppliedBody),
    Spend(SpendBody),
    Limit(LimitBody),
    LimitReached(LimitReachedBody),
    ForceClose(ForceCloseBody),
    Reopen(ReopenBody),
    Hold(HoldBody),
    HoldRelease(HoldReleaseBody),
    Summary(SummaryBody),
    Proposal(CloseProposalBody),
    Wake(WakeBody),
    CoopAppoint(CoopBody),
    CoopWithdraw(CoopBody),
    Succession(SuccessionBody),
    Archive,
}

impl Body {
    pub(super) fn parse(entry: &VerifiedEntry, profile: Profile) -> Option<Self> {
        let body = &entry.entry().body;
        match entry.entry().kind {
            Kind::Genesis => Some(Self::Genesis),
            Kind::Invite => InviteBody::from_value(body).ok().map(Self::Invite),
            Kind::Join => JoinBody::from_verified(body).ok().map(Self::Join),
            Kind::Leave => Some(Self::Leave),
            Kind::Remove => RemoveBody::from_value(body).ok().map(Self::Remove),
            Kind::Terms => TermsBody::from_value(body).ok().map(Self::Terms),
            Kind::Refused => RefusedBody::from_value(body).ok().map(Self::Refused),
            Kind::Chat if profile.has(Kind::Item) => {
                ChatBodyV5::from_value(body).ok().map(Self::ChatTalk)
            }
            Kind::Chat if profile.has(Kind::Mediator) => ChatBodyV2::from_value(body)
                .ok()
                .map(|chat| Self::ChatTalk(chat.into())),
            Kind::Chat => ChatBody::from_value(body).ok().map(Self::Chat),
            Kind::Mediator if profile.has(Kind::Item) => {
                let chosen = MediatorBodyV5::from_value(body).ok()?;
                Some(match chosen.item {
                    None => Self::Mediator(MediatorBody {
                        member: chosen.member,
                    }),
                    Some(_) => Self::ItemMediator(chosen),
                })
            }
            Kind::Mediator => MediatorBody::from_value(body).ok().map(Self::Mediator),
            Kind::Summary => SummaryBody::from_value(body).ok().map(Self::Summary),
            Kind::CloseProposal => CloseProposalBody::from_value(body).ok().map(Self::Proposal),
            Kind::Wake => WakeBody::from_value(body).ok().map(Self::Wake),
            Kind::CoopAppoint => CoopBody::from_value(body).ok().map(Self::CoopAppoint),
            Kind::CoopWithdraw => CoopBody::from_value(body).ok().map(Self::CoopWithdraw),
            Kind::Succession => SuccessionBody::from_value(body).ok().map(Self::Succession),
            Kind::Archive => Some(Self::Archive),
            Kind::Item => ItemBody::from_value(body).ok().map(Self::Item),
            Kind::Take => TakeBody::from_value(body).ok().map(Self::Take),
            Kind::Release => ReleaseBody::from_value(body).ok().map(Self::Release),
            Kind::Contribution => ContributionBody::from_value(body)
                .ok()
                .map(Self::Contribution),
            Kind::DiscussionClose => DiscussionCloseBody::from_value(body)
                .ok()
                .map(Self::DiscussionClose),
            Kind::Bundle => BundleBody::from_value(body).ok().map(Self::Bundle),
            Kind::BundleAccept => BundleAcceptBody::from_value(body)
                .ok()
                .map(Self::BundleAccept),
            Kind::SendBack => SendBackBody::from_value(body).ok().map(Self::SendBack),
            Kind::Decision => DecisionBody::from_value(body).ok().map(Self::Decision),
            Kind::FallbackPermission => FallbackPermissionBody::from_value(body)
                .ok()
                .map(Self::FallbackPermission),
            Kind::ApprovalWait => ApprovalWaitBody::from_value(body)
                .ok()
                .map(Self::ApprovalWait),
            Kind::ApprovalClear => ApprovalClearBody::from_value(body)
                .ok()
                .map(Self::ApprovalClear),
            Kind::FallbackApplied => FallbackAppliedBody::from_value(body)
                .ok()
                .map(Self::FallbackApplied),
            Kind::Spend => SpendBody::from_value(body).ok().map(Self::Spend),
            Kind::Limit => LimitBody::from_value(body).ok().map(Self::Limit),
            Kind::LimitReached => LimitReachedBody::from_value(body)
                .ok()
                .map(Self::LimitReached),
            Kind::ForceClose => ForceCloseBody::from_value(body).ok().map(Self::ForceClose),
            Kind::Reopen => ReopenBody::from_value(body).ok().map(Self::Reopen),
            Kind::Hold => HoldBody::from_value(body).ok().map(Self::Hold),
            Kind::HoldRelease => HoldReleaseBody::from_value(body)
                .ok()
                .map(Self::HoldRelease),
        }
    }

    /// Whether the entry claims authority: it is judged against the authority holders, and a
    /// member without that authority has it void.
    pub(super) fn is_authority(&self) -> bool {
        matches!(
            self,
            Self::Invite(_)
                | Self::Join(_)
                | Self::Remove(_)
                | Self::Terms(_)
                | Self::Mediator(_)
                | Self::CoopAppoint(_)
                | Self::CoopWithdraw(_)
                | Self::Succession(_)
                | Self::Archive
        )
    }
}

pub(super) struct Node<'a> {
    pub(super) entry: &'a VerifiedEntry,
    pub(super) hash: EntryHash,
    pub(super) seq: u64,
    pub(super) feed: usize,
    pub(super) body: Body,
}

/// The founding creator's feed is always feed 0.
pub(super) const CREATOR_FEED: usize = 0;

/// The projected entries with their causal structure.
pub(super) struct Graph<'a> {
    pub(super) nodes: Vec<Node<'a>>,
    pub(super) feeds: Vec<FeedKey>,
    pub(super) feed_ids: BTreeMap<FeedKey, usize>,
    pub(super) by_hash: BTreeMap<EntryHash, usize>,
    /// Node indexes of the projected entries in room order: causal, ties by hash.
    pub(super) order: Vec<usize>,
    /// Position of each node in `order`; `None` for one that is not projected.
    pub(super) pos: Vec<Option<usize>>,
    /// For each feed, made when asked for ([`Self::table`]): the lowest `seq` of that feed's
    /// entries that have the node in their causal past, if any.
    tables: Vec<OnceLock<Vec<Option<u64>>>>,
    prev: Vec<Option<usize>>,
    deps: Vec<Vec<usize>>,
    /// The lowest `seq` at which each feed forked, and the two entries that prove it.
    pub(super) fork: Vec<Option<(u64, [EntryHash; 2])>>,
    /// The projected `leave` entries of member feeds, in room order.
    pub(super) leaves: Vec<usize>,
    pub(super) excluded: Vec<EntryHash>,
}

impl<'a> Graph<'a> {
    pub(super) fn build(set: &'a VerifiedSet, profile: Profile) -> Self {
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

        let leaves = order
            .iter()
            .copied()
            .filter(|&index| {
                matches!(nodes[index].body, Body::Leave) && nodes[index].feed != CREATOR_FEED
            })
            .collect();

        Self {
            nodes,
            feeds,
            feed_ids,
            by_hash,
            order,
            pos,
            tables: (0..width).map(|_| OnceLock::new()).collect(),
            prev,
            deps,
            fork,
            leaves,
            excluded,
        }
    }

    /// The `reach` table of `feed`: for every projected node, the lowest `seq` of an entry of
    /// `feed` that has it in its past (an entry has itself in its past). Ask only for the feed
    /// of a membership the walk admitted.
    pub(super) fn table(&self, feed: usize) -> &[Option<u64>] {
        self.tables[feed]
            .get_or_init(|| reach_of(feed, &self.nodes, &self.order, &self.prev, &self.deps))
    }

    /// Whether `node` is in the causal past of `at`, `at` itself included. `at` is an entry of
    /// an admitted feed.
    pub(super) fn seen_by(&self, node: usize, at: usize) -> bool {
        let head = &self.nodes[at];
        self.table(head.feed)[node].is_some_and(|first| first <= head.seq)
    }

    /// How many tables were made: a test hook for the bound on what a fold costs.
    #[cfg(test)]
    pub(super) fn tables_made(&self) -> usize {
        self.tables
            .iter()
            .filter(|table| table.get().is_some())
            .count()
    }

    /// The other entry of the fork that voids `node`, when its feed forked at or before it.
    pub(super) fn forked(&self, node: usize) -> Option<EntryHash> {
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

    pub(super) fn hash(&self, node: usize) -> EntryHash {
        self.nodes[node].hash
    }
}

/// For every projected node, the lowest `seq` of an entry of `feed` that has it in its past
/// (an entry has itself in its past).
fn reach_of(
    feed: usize,
    nodes: &[Node<'_>],
    order: &[usize],
    prev: &[Option<usize>],
    deps: &[Vec<usize>],
) -> Vec<Option<u64>> {
    let mut reach: Vec<Option<u64>> = vec![None; nodes.len()];
    for &index in order.iter().rev() {
        if nodes[index].feed == feed {
            let own = nodes[index].seq;
            reach[index] = Some(reach[index].map_or(own, |known| known.min(own)));
        }
        if let Some(seen) = reach[index] {
            for &cause in prev[index].iter().chain(deps[index].iter()) {
                reach[cause] = Some(reach[cause].map_or(seen, |known| known.min(seen)));
            }
        }
    }
    reach
}

/// What the `leave` entries say about each member feed. Built per fold run, because a `leave`
/// the creator guard voids ends nothing.
pub(super) struct LeaveIndex {
    /// The earliest `leave` of each member feed, on any branch: the entry a state names.
    pub(super) first_leave: Vec<Option<(u64, usize)>>,
    /// Whether a member feed has a `leave` below its fork (or no fork): one every authority
    /// entry written from a copy that holds it cites, because `deps` name the chain's head.
    pub(super) ordinary: Vec<bool>,
    /// The leaves that count, by member feed.
    leaves_of: Vec<Vec<usize>>,
    /// [`Self::first_seen`] answers, by member feed and authority feed.
    seen: RefCell<BTreeMap<(usize, usize), Option<u64>>>,
}

impl LeaveIndex {
    /// A projected `leave` ends the membership on whichever branch of a fork it stands: the
    /// earliest by `seq`, then by hash. A member never comes back by equivocating. The leaves in
    /// `ignored` do not count.
    pub(super) fn build(graph: &Graph<'_>, ignored: &BTreeSet<usize>) -> Self {
        let width = graph.feeds.len();
        let mut first_leave: Vec<Option<(u64, usize)>> = vec![None; width];
        let mut leaves_of: Vec<Vec<usize>> = vec![Vec::new(); width];
        let mut ordinary = vec![false; width];
        for &index in &graph.leaves {
            if ignored.contains(&index) {
                continue;
            }
            let node = &graph.nodes[index];
            leaves_of[node.feed].push(index);
            if graph.fork[node.feed].is_none_or(|(at, _)| node.seq < at) {
                ordinary[node.feed] = true;
            }
            let better = first_leave[node.feed]
                .is_none_or(|(seq, held)| (node.seq, node.hash) < (seq, graph.nodes[held].hash));
            if better {
                first_leave[node.feed] = Some((node.seq, index));
            }
        }
        Self {
            first_leave,
            ordinary,
            leaves_of,
            seen: RefCell::new(BTreeMap::new()),
        }
    }

    /// For a member feed and an admitted authority feed: the first entry (by `seq`) of the
    /// authority feed that has any leave of the member feed in its causal past.
    pub(super) fn first_seen(
        &self,
        graph: &Graph<'_>,
        member_feed: usize,
        authority_feed: usize,
    ) -> Option<u64> {
        if let Some(known) = self.seen.borrow().get(&(member_feed, authority_feed)) {
            return *known;
        }
        let table = graph.table(authority_feed);
        let first = self.leaves_of[member_feed]
            .iter()
            .filter_map(|&leave| table[leave])
            .min();
        self.seen
            .borrow_mut()
            .insert((member_feed, authority_feed), first);
        first
    }
}
