//! The rules of work (Story 28.3): items, who holds them, what they are given and when their
//! discussion is closed. Part of the fold's last step, judged with the talk rules because a
//! chat on a closed discussion is void and a position needs a chat that named its author.
//!
//! - An `item` is valid from the creator or the mediator its causal past knows. Its author is
//!   its opener. A `mediator` that names an item makes its member the mediator of that item
//!   only; it needs the creator, a current member and an item in its past.
//! - A `take` is valid for an item in its past and an agent of the item's declared domain. The
//!   *epoch* of an item starts at its last transition to open: the `item`, then every
//!   `release`, `leave` or `remove` of a holder. The takes that have the start of an epoch in
//!   their past compete; those with no other competitor in their past are the causally first,
//!   and the lowest entry hash among them wins. A take that has the winner in its past is
//!   `TakeAfterWinner`, any other `TakeLost`.
//! - A `release` is valid from the holder of its epoch, who has the take in its past.
//! - A `contribution` of the holder is valid and contributes the item, closing its
//!   discussion. One of anyone else is valid only as a `position` by an agent that a valid chat
//!   of the item named, and only while the discussion is open. `supersedes` names an earlier
//!   contribution of the same item and author.
//! - A `discussion_close` is valid from the item's opener. With `kept` it answers a proposal and
//!   changes nothing; without it, it closes the discussion. A chat that has a closing in its
//!   past, which no valid `reopen` in that past undid, is void. A `force_close` and a `reopen`
//!   (Story 28.6) are judged in `fold_stops.rs`.
//!
//! The tables are as small as the room's members: every question about an epoch is a binary
//! search over what each admitted feed wrote, and a feed nobody was admitted into has no
//! column in the clock table, so what a member can make arrive costs at most a bounded number of
//! comparisons per entry.

use std::collections::BTreeMap;

use super::super::fold_authority::MemberRec;
use super::super::fold_graph::Body;
use super::super::object::{ContributionBody, DiscussionCloseBody, EntryHash, Hash32};
use super::super::product::Product;
use super::talk::Past;
use super::{EntryStatus, Member, Projection, VoidReason, void};
use crate::domain::models::PeerId;

#[path = "fold_stops.rs"]
mod stops;
#[cfg(test)]
#[path = "fold_stops_tests.rs"]
mod stops_tests;

/// Valid chats of a discussion, since it opened, that close it when no holder contributed.
const LENGTH_LIMIT: usize = 30;

/// Where an item stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemState {
    Open,
    /// Held by the author of the winning `take`.
    Taken {
        holder: PeerId,
        take: EntryHash,
    },
    /// Held, and its holder's latest contribution is `contribution`.
    Contributed {
        holder: PeerId,
        contribution: EntryHash,
    },
}

/// Why a discussion was closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseReason {
    /// The opener's operator closed it.
    Opener,
    /// Its holder contributed.
    Contribution,
    /// The discussion took as many messages as a discussion may without a contribution.
    Length,
    /// The room's budget was reached.
    Budget,
}

impl CloseReason {
    /// A closing that no `reopen` may undo.
    #[must_use]
    pub const fn sticky(self) -> bool {
        matches!(self, Self::Contribution | Self::Budget)
    }
}

/// A valid closing of one discussion and the valid reopenings that undid it.
#[derive(Debug)]
struct Closing {
    node: usize,
    reason: CloseReason,
    reopened_by: Vec<usize>,
}

/// Whether an item's discussion still takes messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscussionState {
    Open,
    Closed { by: EntryHash, reason: CloseReason },
}

/// A valid `item`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub entry: EntryHash,
    /// The author of the `item` entry: the mediator's agent when the mediator posts it.
    pub opener: PeerId,
    pub domain: String,
    pub title: String,
    pub state: ItemState,
    pub discussion: DiscussionState,
    /// How many times the discussion was reopened: the epoch it is in.
    pub epoch: u32,
    /// The valid chats of the discussion since it last opened, whoever they named.
    pub chats: u32,
}

impl Item {
    /// Whether the discussion is open and has taken as many chats as it may.
    #[must_use]
    pub fn length_reached(&self) -> bool {
        matches!(self.discussion, DiscussionState::Open)
            && usize::try_from(self.chats).is_ok_and(|chats| chats >= LENGTH_LIMIT)
    }
}

/// A valid `contribution`: the marker of a product. Never edited; a fix is a new one that
/// supersedes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contribution {
    pub entry: EntryHash,
    pub author: PeerId,
    pub item: EntryHash,
    pub content_hash: Hash32,
    pub size: u64,
    pub summary: String,
    pub product: Product,
    pub touches: Vec<String>,
    pub repo: String,
    pub supersedes: Option<EntryHash>,
    /// The pair of conflicting contributions it is a candidate for, or empty.
    pub resolves: Vec<EntryHash>,
    /// No valid contribution supersedes it.
    pub live: bool,
}

/// Why an entry concerns a host's agent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Concern {
    /// A message that names the agent.
    Named,
    /// A contribution of someone else on an item the agent holds.
    HeldItem,
    /// A send-back that stands and returns an item the agent holds (Story 28.4). The reason
    /// rides the agent's block; see [`Projection::sent_back_to`].
    SentBack,
}

/// What the work rules found, kept in the projection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Items {
    items: Vec<Item>,
    /// The mediator of each item that has one of its own, once settled.
    mediators: Vec<Option<PeerId>>,
    /// The member each item's last valid `mediator` entry chose: index into the memberships.
    chosen: Vec<Option<(usize, PeerId)>>,
    contributions: Vec<Contribution>,
    by_entry: BTreeMap<EntryHash, usize>,
}

impl Items {
    /// Give each item the mediator of its own that still holds a place.
    pub(super) fn settle(&mut self, members: &[Member]) {
        self.mediators = self
            .chosen
            .iter()
            .map(|chosen| {
                let (index, peer) = chosen.as_ref()?;
                members
                    .get(*index)
                    .is_some_and(|member| member.holds_place)
                    .then(|| peer.clone())
            })
            .collect();
    }
}

impl Projection {
    /// Every valid `item`, in room order.
    #[must_use]
    pub fn items(&self) -> &[Item] {
        &self.talk.items.items
    }

    /// Every valid `contribution`, in room order.
    #[must_use]
    pub fn contributions(&self) -> &[Contribution] {
        &self.talk.items.contributions
    }

    /// The valid item `entry`.
    #[must_use]
    pub fn item(&self, entry: &EntryHash) -> Option<&Item> {
        let index = *self.talk.items.by_entry.get(entry)?;
        self.talk.items.items.get(index)
    }

    /// The mediator of item `entry`: the member of the last valid `mediator` entry that named
    /// the item, if it still holds a place, else the room's mediator.
    #[must_use]
    pub fn item_mediator(&self, entry: &EntryHash) -> &PeerId {
        self.talk
            .items
            .by_entry
            .get(entry)
            .and_then(|&index| self.talk.items.mediators.get(index))
            .and_then(Option::as_ref)
            .unwrap_or(&self.talk.mediator)
    }

    /// Why valid `entry` concerns `me`, if it does: a message that names `me`, or a
    /// contribution of someone else on an item `me` holds.
    #[must_use]
    pub fn concerns(&self, me: &PeerId, entry: &EntryHash) -> Option<Concern> {
        if let Some(post) = self.posts().iter().find(|post| post.entry == *entry) {
            let named = post.status == EntryStatus::Valid
                && post.author != *me
                && post.names.binary_search(me).is_ok();
            return named.then_some(Concern::Named);
        }
        if self.sent_back_to(me, entry).is_some() {
            return Some(Concern::SentBack);
        }
        let found = self
            .talk
            .items
            .contributions
            .iter()
            .find(|contribution| contribution.entry == *entry)?;
        let holder = match &self.item(&found.item)?.state {
            ItemState::Open => return None,
            ItemState::Taken { holder, .. } | ItemState::Contributed { holder, .. } => holder,
        };
        (found.author != *me && holder == me).then_some(Concern::HeldItem)
    }
}

/// An epoch of an item: from a transition to open to the next.
#[derive(Debug)]
struct Epoch {
    /// The entries that opened it: the `item`, or the valid reopenings of the epoch before.
    starts: Vec<usize>,
    /// The winning `take`.
    winner: Option<usize>,
}

/// The working state of one item.
struct Rec {
    node: usize,
    entry: EntryHash,
    opener: PeerId,
    domain: String,
    title: String,
    epochs: Vec<Epoch>,
    /// Valid `mediator` entries of this item, in room order: (node, membership).
    mediations: Vec<(usize, usize)>,
    /// The valid holder contributions: (epoch, node), in room order.
    holder_work: Vec<(usize, usize)>,
    /// Every valid closing that was not redundant, in room order.
    closings: Vec<Closing>,
    /// The valid reopenings, in room order.
    reopens: Vec<usize>,
    /// Per feed, every valid chat of the discussion, whoever it named, in `seq` order.
    chats: BTreeMap<usize, Vec<usize>>,
    /// Per feed, the valid chats that named members: (node, bit mask of the members named),
    /// only those that named a member no earlier chat of the feed named.
    named: BTreeMap<usize, Vec<(usize, u64)>>,
}

/// The state the fold keeps while it judges the work entries.
#[derive(Default)]
pub(super) struct Work {
    recs: Vec<Rec>,
    by_hash: BTreeMap<EntryHash, usize>,
    /// A bit for every peer that holds a membership.
    bit_of: BTreeMap<PeerId, u8>,
    contributions: Vec<Contribution>,
    contribution_at: BTreeMap<usize, usize>,
}

/// A feed's entries of one item, in `seq` order.
type ByFeed = BTreeMap<usize, Vec<usize>>;

/// Whether `closing` is in the past of `node` and no reopening in that past undid it.
fn standing_in(past: &Past<'_, '_>, closing: &Closing, node: usize) -> bool {
    past.sees(node, closing.node)
        && !closing
            .reopened_by
            .iter()
            .any(|&reopen| past.sees(node, reopen))
}

impl Work {
    /// Judge what does not depend on a chat: the items, their mediators, the takes and the
    /// releases, so that the holder of every epoch is known when the chats are judged.
    pub(super) fn prepare(past: &Past<'_, '_>, verdict: &mut [EntryStatus], on: bool) -> Self {
        let mut work = Self::default();
        if !on {
            return work;
        }
        let graph = past.graph;
        let walk = &past.walked.walk;
        for member in &walk.members {
            let next = work.bit_of.len();
            if next < 64 && !work.bit_of.contains_key(&member.peer) {
                work.bit_of
                    .insert(member.peer.clone(), u8::try_from(next).unwrap_or(63));
            }
        }
        let rec_of_feed: BTreeMap<usize, usize> = walk
            .members
            .iter()
            .enumerate()
            .filter_map(|(index, member)| Some((member.feed?, index)))
            .collect();

        let mut takes: BTreeMap<usize, ByFeed> = BTreeMap::new();
        let mut releases: BTreeMap<usize, ByFeed> = BTreeMap::new();
        for &node in &graph.order {
            if verdict[node] != EntryStatus::Valid {
                continue;
            }
            let this = &graph.nodes[node];
            let head = this.entry.entry();
            match &this.body {
                Body::Item(body) => {
                    let allowed = head.author == *past.creator(node)
                        || head.author == past.mediator(verdict, node);
                    if !allowed {
                        verdict[node] = void(VoidReason::NotMediator, None);
                        continue;
                    }
                    work.by_hash.insert(this.hash, work.recs.len());
                    work.recs.push(Rec {
                        node,
                        entry: this.hash,
                        opener: head.author.clone(),
                        domain: body.domain.clone(),
                        title: body.title.clone(),
                        epochs: Vec::new(),
                        mediations: Vec::new(),
                        holder_work: Vec::new(),
                        closings: Vec::new(),
                        reopens: Vec::new(),
                        chats: BTreeMap::new(),
                        named: BTreeMap::new(),
                    });
                }
                Body::ItemMediator(body) => {
                    let Some(item) = body
                        .item
                        .as_ref()
                        .and_then(|hash| work.known(past, node, hash))
                    else {
                        verdict[node] = void(VoidReason::UnknownItem, body.item);
                        continue;
                    };
                    if head.author != *past.creator(node) {
                        verdict[node] = void(VoidReason::NotAuthority, None);
                        continue;
                    }
                    let Some(member) =
                        walk.active_member(graph, &past.walked.leaves, &body.member, node)
                    else {
                        verdict[node] = void(VoidReason::NotAMember, None);
                        continue;
                    };
                    work.recs[item].mediations.push((node, member));
                }
                Body::Take(body) => {
                    let Some(item) = work.known(past, node, &body.item) else {
                        verdict[node] = void(VoidReason::UnknownItem, Some(body.item));
                        continue;
                    };
                    let domain_matches = rec_of_feed.get(&this.feed).is_some_and(|&rec| {
                        walk.members[rec].descriptor.domain == work.recs[item].domain
                    });
                    if !domain_matches {
                        verdict[node] = void(VoidReason::WrongDomain, Some(body.item));
                        continue;
                    }
                    takes
                        .entry(item)
                        .or_default()
                        .entry(this.feed)
                        .or_default()
                        .push(node);
                }
                Body::Release(body) => {
                    let Some(item) = work.known(past, node, &body.item) else {
                        verdict[node] = void(VoidReason::UnknownItem, Some(body.item));
                        continue;
                    };
                    releases
                        .entry(item)
                        .or_default()
                        .entry(this.feed)
                        .or_default()
                        .push(node);
                }
                _ => {}
            }
        }

        let none = ByFeed::new();
        for item in 0..work.recs.len() {
            let item_takes = takes.get(&item).unwrap_or(&none);
            let item_releases = releases.get(&item).unwrap_or(&none);
            let epochs =
                work.epochs_of(past, verdict, item, item_takes, item_releases, &rec_of_feed);
            work.recs[item].epochs = epochs;
            for node in item_takes.values().flatten().copied() {
                let found = work.take_verdict(past, item, node);
                if let Some(found) = found {
                    verdict[node] = found;
                }
            }
            for node in item_releases.values().flatten().copied() {
                let holder = work.holder_at(past, item, node);
                let is_holder = holder.is_some_and(|take| {
                    graph.nodes[take].entry.entry().author == graph.nodes[node].entry.entry().author
                        && past.sees(node, take)
                });
                if !is_holder {
                    verdict[node] = void(VoidReason::NotHolder, Some(work.recs[item].entry));
                }
            }
        }
        work
    }

    /// Every valid contribution, in room order. Complete once the work entries are judged.
    pub(super) fn contributions(&self) -> &[Contribution] {
        &self.contributions
    }

    /// The valid contribution written at `node`.
    pub(super) fn contribution_of(&self, node: usize) -> Option<&Contribution> {
        self.contribution_at
            .get(&node)
            .and_then(|&at| self.contributions.get(at))
    }

    /// The index of the valid item `hash` if `node` has it in its causal past.
    pub(super) fn known(
        &self,
        past: &Past<'_, '_>,
        node: usize,
        hash: &EntryHash,
    ) -> Option<usize> {
        let &item = self.by_hash.get(hash)?;
        past.sees(node, self.recs[item].node).then_some(item)
    }

    /// The epochs of `item`: the winner of each, and what reopened it.
    fn epochs_of(
        &self,
        past: &Past<'_, '_>,
        verdict: &[EntryStatus],
        item: usize,
        takes: &ByFeed,
        releases: &ByFeed,
        rec_of_feed: &BTreeMap<usize, usize>,
    ) -> Vec<Epoch> {
        let graph = past.graph;
        let walked = past.walked;
        let mut epochs = Vec::new();
        let mut starts = vec![self.recs[item].node];
        loop {
            // The first take of every feed that has a start in its past: a feed's later takes
            // have it in their past, so none of them is causally first.
            let mut candidates: Vec<usize> = Vec::new();
            for list in takes.values() {
                let at = list.partition_point(|&take| !starts.iter().any(|&s| past.sees(take, s)));
                candidates.extend(list.get(at).copied());
            }
            let winner = candidates
                .iter()
                .copied()
                .filter(|&take| {
                    !candidates
                        .iter()
                        .any(|&other| other != take && past.sees(take, other))
                })
                .min_by_key(|&take| graph.hash(take));
            let Some(winner) = winner else {
                epochs.push(Epoch {
                    starts,
                    winner: None,
                });
                return epochs;
            };
            let feed = graph.nodes[winner].feed;
            let mut reopened: Vec<usize> = Vec::new();
            // The holder's own first release after the take.
            if let Some(list) = releases.get(&feed) {
                let at = list.partition_point(|&release| !past.sees(release, winner));
                reopened.extend(list.get(at).copied());
            }
            if let Some(&rec) = rec_of_feed.get(&feed) {
                let record: &MemberRec = &walked.walk.members[rec];
                reopened.extend(
                    record
                        .removed
                        .iter()
                        .copied()
                        .chain(record.ended_by)
                        .filter(|&end| {
                            verdict[end] == EntryStatus::Valid && past.sees(end, winner)
                        }),
                );
            }
            if let Some((_, leave)) = walked.leaves.first_leave[feed]
                && verdict[leave] == EntryStatus::Valid
                && past.sees(leave, winner)
            {
                reopened.push(leave);
            }
            reopened.sort_unstable();
            reopened.dedup();
            epochs.push(Epoch {
                starts,
                winner: Some(winner),
            });
            if reopened.is_empty() {
                return epochs;
            }
            starts = reopened;
        }
    }

    /// The last epoch of `item` that has a start in the causal past of `node`.
    fn epoch_at(&self, past: &Past<'_, '_>, item: usize, node: usize) -> usize {
        let epochs = &self.recs[item].epochs;
        epochs
            .partition_point(|epoch| epoch.starts.iter().any(|&start| past.sees(node, start)))
            .saturating_sub(1)
    }

    /// The winning take of the epoch `node` was written in.
    fn holder_at(&self, past: &Past<'_, '_>, item: usize, node: usize) -> Option<usize> {
        let epoch = self.epoch_at(past, item, node);
        self.recs[item].epochs.get(epoch)?.winner
    }

    /// What a take that was valid so far becomes once its epoch's winner is known: `None` for
    /// the winner itself.
    fn take_verdict(&self, past: &Past<'_, '_>, item: usize, node: usize) -> Option<EntryStatus> {
        let epoch = self.epoch_at(past, item, node);
        let winner = self.recs[item].epochs.get(epoch)?.winner?;
        if winner == node {
            return None;
        }
        let hash = past.graph.hash(winner);
        Some(if past.sees(node, winner) {
            void(VoidReason::TakeAfterWinner, Some(hash))
        } else {
            void(VoidReason::TakeLost { winner: hash }, Some(hash))
        })
    }

    /// The item a message belongs to, once it passed the gate: the item must be valid and in
    /// the past of `node`, and its discussion must not be closed there.
    ///
    /// # Errors
    ///
    /// The void verdict of the entry.
    pub(super) fn gate(
        &self,
        past: &Past<'_, '_>,
        node: usize,
        item: Option<&EntryHash>,
    ) -> Result<Option<usize>, EntryStatus> {
        let Some(hash) = item else {
            return Ok(None);
        };
        let Some(found) = self.known(past, node, hash) else {
            return Err(void(VoidReason::UnknownItem, Some(*hash)));
        };
        if let Some(closing) = self.closed_in_past(past, found, node) {
            return Err(void(
                VoidReason::DiscussionClosed,
                Some(past.graph.hash(closing)),
            ));
        }
        Ok(Some(found))
    }

    /// A closing of `item`'s discussion that `node` has in its causal past and that no
    /// reopening in that past undid.
    fn closed_in_past(&self, past: &Past<'_, '_>, item: usize, node: usize) -> Option<usize> {
        self.recs[item]
            .closings
            .iter()
            .find(|closing| standing_in(past, closing, node))
            .map(|closing| closing.node)
    }

    /// The valid item `hash` that a close proposal names, when `node` has it in its past.
    pub(super) fn discussion(
        &self,
        past: &Past<'_, '_>,
        node: usize,
        hash: &EntryHash,
    ) -> Option<usize> {
        self.known(past, node, hash)
    }

    pub(super) fn opener(&self, item: usize) -> &PeerId {
        &self.recs[item].opener
    }

    /// The mediator of `item` that `node`'s past knows: the member of the last `mediator` entry
    /// that named it, if that member still held a place, else the room's.
    pub(super) fn mediator(
        &self,
        past: &Past<'_, '_>,
        verdict: &[EntryStatus],
        node: usize,
        item: Option<usize>,
    ) -> PeerId {
        let own = item.and_then(|item| {
            let last = self.recs[item]
                .mediations
                .iter()
                .rfind(|&&(entry, _)| past.sees(node, entry))?;
            let record = &past.walked.walk.members[last.1];
            past.holds(verdict, record, node)
                .then(|| record.peer.clone())
        });
        own.unwrap_or_else(|| past.mediator(verdict, node))
    }

    /// Note the valid chat `node` of `item`: whom it named.
    pub(super) fn note_chat(
        &mut self,
        past: &Past<'_, '_>,
        node: usize,
        item: usize,
        names: &[PeerId],
    ) {
        let feed = past.graph.nodes[node].feed;
        // Every valid chat of the discussion counts toward its length, naming nobody included.
        self.recs[item].chats.entry(feed).or_default().push(node);
        let mask = names
            .iter()
            .filter_map(|name| self.bit_of.get(name))
            .fold(0u64, |mask, bit| mask | 1 << bit);
        if mask == 0 {
            return;
        }
        let list = self.recs[item].named.entry(feed).or_default();
        let known = list.iter().fold(0u64, |known, &(_, bits)| known | bits);
        if mask & !known != 0 {
            list.push((node, mask));
        }
    }

    /// Whether a valid chat of `item` that named `author` is in the past of `node`.
    fn named_in_past(
        &self,
        past: &Past<'_, '_>,
        item: usize,
        author: &PeerId,
        node: usize,
    ) -> bool {
        let Some(&bit) = self.bit_of.get(author) else {
            return false;
        };
        self.recs[item].named.values().any(|list| {
            list.iter()
                .find(|&&(_, mask)| mask & (1 << bit) != 0)
                .is_some_and(|&(chat, _)| past.sees(node, chat))
        })
    }

    /// Judge a `contribution`: `Some` void, or `None` when it is valid and noted.
    pub(super) fn contribute(
        &mut self,
        past: &Past<'_, '_>,
        node: usize,
        body: &ContributionBody,
    ) -> Option<EntryStatus> {
        let graph = past.graph;
        let this = &graph.nodes[node];
        let author = &this.entry.entry().author;
        let Some(item) = self.known(past, node, &body.item) else {
            return Some(void(VoidReason::UnknownItem, Some(body.item)));
        };
        if let Some(earlier) = &body.supersedes {
            let ok = graph
                .by_hash
                .get(earlier)
                .and_then(|found| self.contribution_at.get(found).map(|&at| (*found, at)))
                .is_some_and(|(found, at)| {
                    let before = &self.contributions[at];
                    before.item == body.item && before.author == *author && past.sees(node, found)
                });
            if !ok {
                return Some(void(VoidReason::BadSupersedes, Some(*earlier)));
            }
        }
        let epoch = self.epoch_at(past, item, node);
        let holder = self.recs[item].epochs.get(epoch).and_then(|e| e.winner);
        let holds = holder.is_some_and(|take| {
            graph.nodes[take].entry.entry().author == *author && past.sees(node, take)
        });
        if holds {
            self.recs[item].holder_work.push((epoch, node));
            self.close(past, item, node, CloseReason::Contribution);
        } else {
            if body.product != Product::Position {
                return Some(void(VoidReason::ProductMismatch, Some(body.item)));
            }
            if !self.named_in_past(past, item, author, node) {
                return Some(void(VoidReason::NotNamedHere, Some(body.item)));
            }
            if let Some(closing) = self.closed_in_past(past, item, node) {
                return Some(void(
                    VoidReason::DiscussionClosed,
                    Some(graph.hash(closing)),
                ));
            }
        }
        if let Some(earlier) = &body.supersedes
            && let Some(&found) = graph.by_hash.get(earlier)
            && let Some(&at) = self.contribution_at.get(&found)
        {
            self.contributions[at].live = false;
        }
        self.contribution_at.insert(node, self.contributions.len());
        self.contributions.push(Contribution {
            entry: this.hash,
            author: author.clone(),
            item: body.item,
            content_hash: body.content_hash,
            size: body.size,
            summary: body.summary.clone(),
            product: body.product,
            touches: body.touches.clone(),
            repo: body.repo.clone(),
            supersedes: body.supersedes,
            resolves: body.resolves.clone(),
            live: true,
        });
        None
    }

    /// Judge a `discussion_close`: `Some` void, or `None` when it is valid.
    pub(super) fn answer(
        &mut self,
        past: &Past<'_, '_>,
        verdict: &[EntryStatus],
        node: usize,
        body: &DiscussionCloseBody,
    ) -> Option<EntryStatus> {
        let graph = past.graph;
        let author = &graph.nodes[node].entry.entry().author;
        let Some(item) = self.known(past, node, &body.item) else {
            return Some(void(VoidReason::UnknownItem, Some(body.item)));
        };
        if self.recs[item].opener != *author {
            return Some(void(VoidReason::NotOpener, Some(body.item)));
        }
        if let Some(proposal) = &body.proposal {
            let named = graph.by_hash.get(proposal).is_some_and(|&found| {
                verdict[found] == EntryStatus::Valid
                    && past.sees(node, found)
                    && matches!(&graph.nodes[found].body, Body::Proposal(it) if it.discussion == body.item)
            });
            if !named {
                return Some(void(VoidReason::UnknownDiscussion, Some(*proposal)));
            }
        }
        if !body.kept {
            self.close(past, item, node, CloseReason::Opener);
        }
        None
    }

    /// Note that `node` closes the discussion of `item`. A closing that adds nothing to one
    /// already standing in its past is not kept: a contribution or a budget stop is kept unless
    /// the same reason stands there, so that no reopening can hide it.
    fn close(&mut self, past: &Past<'_, '_>, item: usize, node: usize, reason: CloseReason) {
        let rec = &mut self.recs[item];
        let redundant = rec.closings.iter().any(|closing| {
            standing_in(past, closing, node) && (closing.reason == reason || !reason.sticky())
        });
        if !redundant {
            rec.closings.push(Closing {
                node,
                reason,
                reopened_by: Vec::new(),
            });
        }
    }

    /// What the projection keeps. `returned` lists `(item, send-back)` pairs: a holder's
    /// contribution that the effective send-back has in its past no longer counts as given.
    pub(super) fn finish(self, past: &Past<'_, '_>, returned: &[(EntryHash, usize)]) -> Items {
        let graph = past.graph;
        let mut items = Items::default();
        for (index, rec) in self.recs.iter().enumerate() {
            let last = rec.epochs.len().saturating_sub(1);
            let state = match rec.epochs.last().and_then(|epoch| epoch.winner) {
                None => ItemState::Open,
                Some(take) => {
                    let holder = graph.nodes[take].entry.entry().author.clone();
                    let given = |&&(epoch, work): &&(usize, usize)| {
                        epoch == last
                            && !returned
                                .iter()
                                .any(|&(item, sent)| item == rec.entry && past.sees(sent, work))
                    };
                    match rec.holder_work.iter().rfind(given) {
                        Some(&(_, contribution)) => ItemState::Contributed {
                            holder,
                            contribution: graph.hash(contribution),
                        },
                        None => ItemState::Taken {
                            holder,
                            take: graph.hash(take),
                        },
                    }
                }
            };
            // The first closing in room order that no reopening undid.
            let discussion = rec
                .closings
                .iter()
                .find(|closing| closing.reopened_by.is_empty())
                .map_or(DiscussionState::Open, |closing| DiscussionState::Closed {
                    by: graph.hash(closing.node),
                    reason: closing.reason,
                });
            let (epoch, chats) = self.length_of(past, index);
            items.by_entry.insert(rec.entry, index);
            items.items.push(Item {
                entry: rec.entry,
                opener: rec.opener.clone(),
                domain: rec.domain.clone(),
                title: rec.title.clone(),
                state,
                discussion,
                epoch,
                chats,
            });
            items.chosen.push(
                rec.mediations
                    .last()
                    .map(|&(_, member)| (member, past.walked.walk.members[member].peer.clone())),
            );
        }
        items.mediators = vec![None; items.items.len()];
        items.contributions = self.contributions;
        items
    }
}
