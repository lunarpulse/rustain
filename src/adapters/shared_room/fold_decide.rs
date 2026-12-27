//! The rules of decision (Story 28.4, ADR-28-4-01): bundles, conflicts, disagreements and what
//! the creator and the co-operators decide about them. The last step of the fold, judged after
//! the work rules because every rule here reads contributions and items.
//!
//! - A `bundle` is valid from any current member's agent. Each ref names a live contribution of
//!   its item that the bundle's past holds. A later revision of one lineage must be above every
//!   revision of the lineage its author has seen; one that is not is `Replaced`.
//! - A decision (`bundle_accept`, `send_back`, `decision`) is valid from the creator or a
//!   co-operator **as its causal past has them**: the role is read at the entry, never now. A
//!   decision about a bundle names a revision that no later revision of its lineage in the
//!   author's past has replaced.
//! - Decisions about one target (one bundle revision, one conflicting pair, one item's
//!   disagreement) resolve like takes (AD-2815): the ones with no other decision in their past
//!   compete, the creator's beats a co-operator's, and the lowest hash wins among equals
//!   (`decide::effective`). A decision that saw another is void (`AlreadyDecided`); a concurrent
//!   one that lost stays valid and shows who superseded it. Arrival order never shows.
//! - A conflict is two contributions of different items with one repo and a shared path
//!   (`conflict::conflict_pairs`, read from signed markers only; a position is an opinion and
//!   conflicts with nothing). A contribution that names
//!   both in `resolves` is a candidate and clears nothing; only a decision resolves the pair.
//!   A pair that a superseding contribution broke up is `Withdrawn`, never resolved.
//! - A disagreement is an item with live positions of two or more distinct members.
//! - An effective send-back returns exactly its named items from contributed to taken by the
//!   same holder, for the contributions in its causal past; no contribution is removed. An
//!   effective acceptance marks the bundle accepted and nothing else.
//!
//! Every question about causal past goes through [`Past::sees`], so the verdicts depend on the
//! set and never on arrival order. Cost: a decision looks only at what it names, per-feed
//! binary searches stand in for scans of a lineage, and nothing here is quadratic in a room's
//! entries except the conflict pairs themselves (one per pair that exists).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use super::super::bundle_rules::latest_revision;
use super::super::conflict::{Facts, MAX_CONFLICTS, conflict_pairs, conflict_pairs_capped};
use super::super::decide::{Cand, Rank, effective, superseded};
use super::super::fold_authority::{Effect, concurrent_steps};
use super::super::fold_graph::Body;
use super::super::object::EntryHash;
use super::super::object_decide::{BundleBody, BundleRef, DecisionBody, Outcome, Target};
use super::super::product::Product;
use super::super::profile::{Kind, Profile};
use super::items::{Contribution, Work};
use super::talk::Past;
use super::{EntryStatus, Projection, VoidReason, void};
use crate::domain::models::PeerId;

/// What the creator or a co-operator chose about a conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictOutcome {
    /// The contribution that resolves the pair stands.
    Accept { resolution: EntryHash },
    /// Both stay as they are.
    KeepBoth,
}

/// Where a conflict stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictState {
    /// Nobody decided and nothing offers a way out.
    Undecided,
    /// A live contribution names both in `resolves`. It decides nothing.
    Candidate { resolution: EntryHash },
    /// The effective decision.
    Resolved {
        decision: EntryHash,
        outcome: ConflictOutcome,
    },
    /// A member of the pair is no longer live: `by` superseded it. Never a resolution.
    Withdrawn { by: EntryHash },
}

/// Two contributions of different items that touch one path of one repository. `a` is the
/// lower hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Conflict {
    pub a: EntryHash,
    pub b: EntryHash,
    pub state: ConflictState,
}

/// Where a bundle revision stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BundleState {
    /// The latest revision of its lineage, undecided.
    Current,
    /// A later revision of its lineage exists.
    Replaced { by: EntryHash },
    /// The effective decision about it accepted it.
    Accepted { by: EntryHash },
    /// The effective decision about it sent `items` back.
    SentBack {
        by: EntryHash,
        items: Vec<EntryHash>,
    },
}

/// A valid `bundle`: a list of contributions, no body of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    pub entry: EntryHash,
    /// The first bundle of its lineage; the bundle itself when it is the first.
    pub lineage: EntryHash,
    pub revision: u32,
    pub author: PeerId,
    pub refs: Vec<BundleRef>,
    pub state: BundleState,
}

/// The effective decision about a disagreement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionView {
    pub entry: EntryHash,
    pub outcome: Outcome,
}

/// An item on which two or more distinct members' agents posted a position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disagreement {
    pub item: EntryHash,
    /// The live positions, in room order.
    pub positions: Vec<EntryHash>,
    pub decision: Option<DecisionView>,
}

/// A valid `decision` entry, the effective one or one that lost a concurrent tie.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decision {
    pub entry: EntryHash,
    pub target: Target,
    pub outcome: Outcome,
    pub decider: PeerId,
    pub rank: Rank,
    /// The effective decision that this concurrent one lost to.
    pub superseded_by: Option<EntryHash>,
}

/// Whether `candidate` is the resolution of a pair that has `other` in it: a resolution is not
/// in conflict with the originals it resolves.
fn resolution_of(candidate: &Contribution, other: &Contribution) -> bool {
    candidate.resolves.len() == 2 && candidate.resolves.contains(&other.entry)
}

/// Whether two contributions are a conflict: they share a path of one repository on different
/// items, and neither resolves the pair the other is in.
fn is_conflict(first: &Contribution, second: &Contribution) -> bool {
    !conflict_pairs(&[facts_of(first), facts_of(second)]).is_empty()
        && !resolution_of(first, second)
        && !resolution_of(second, first)
}

/// What the decision rules found, kept in the projection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Decided {
    conflicts: Vec<Conflict>,
    conflicts_more: usize,
    /// The authority each valid accept, send-back and decision was made under.
    ranks: BTreeMap<EntryHash, Rank>,
    bundles: Vec<Bundle>,
    disagreements: Vec<Disagreement>,
    decisions: Vec<Decision>,
    send_backs: usize,
}

impl Projection {
    /// Every conflict of the room's valid contributions, in ascending order of the pair.
    #[must_use]
    pub fn conflicts(&self) -> &[Conflict] {
        if self.decides() {
            &self.talk.decided.conflicts
        } else {
            &[]
        }
    }

    /// How many conflicts there are past the [`MAX_CONFLICTS`] the projection keeps (exact up
    /// to a bound; see `conflict::MORE_LIMIT`).
    #[must_use]
    pub fn conflicts_more(&self) -> usize {
        if self.decides() {
            self.talk.decided.conflicts_more
        } else {
            0
        }
    }

    /// The authority the accept, send-back or decision `entry` was made under, as its own past
    /// had it: the creator's, or a co-operator's.
    #[must_use]
    pub fn decided_as(&self, entry: &EntryHash) -> Option<Rank> {
        self.talk.decided.ranks.get(entry).copied()
    }

    /// The projection as a room of `version` shows it (tests of the profile gate).
    #[cfg(test)]
    pub(in crate::adapters::shared_room) fn at_version(mut self, version: u16) -> Self {
        self.version = version;
        self
    }

    /// Whether the room's profile has decisions: below it nobody could decide a conflict, so
    /// none is shown.
    fn decides(&self) -> bool {
        Profile::for_genesis(self.version).is_ok_and(|profile| profile.has(Kind::Decision))
    }

    /// Every valid `bundle`, in room order.
    #[must_use]
    pub fn bundles(&self) -> &[Bundle] {
        &self.talk.decided.bundles
    }

    /// Every item with positions of two or more members.
    #[must_use]
    pub fn disagreements(&self) -> &[Disagreement] {
        if self.decides() {
            &self.talk.decided.disagreements
        } else {
            &[]
        }
    }

    /// Every valid `decision`, in room order.
    #[must_use]
    pub fn decisions(&self) -> &[Decision] {
        &self.talk.decided.decisions
    }

    /// How many send-backs stand: the effective ones, each once however the entries arrived.
    #[must_use]
    pub fn send_backs(&self) -> usize {
        self.talk.decided.send_backs
    }

    /// Whether `peer` may accept, send back and decide now: the creator or a co-operator of a
    /// room that is still active.
    #[must_use]
    pub fn may_decide(&self, peer: &PeerId) -> bool {
        self.may_invite_or_remove(peer)
    }
}

/// What one decision is about; keys the candidates that compete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Conflict(EntryHash, EntryHash),
    Disagreement(EntryHash),
}

/// A valid decision waiting to learn whether it stands.
struct Pending {
    node: usize,
    rank: Rank,
}

struct BundleRec {
    entry: EntryHash,
    lineage: EntryHash,
    revision: u32,
    author: PeerId,
    refs: Vec<BundleRef>,
}

/// What a bundle's candidates chose.
enum Chose {
    Accept,
    SendBack(Vec<EntryHash>),
}

/// The best revision seen so far in a feed's list: the highest, the lowest hash among equals.
fn better(a: (u32, EntryHash), b: (u32, EntryHash)) -> (u32, EntryHash) {
    if (a.0, Reverse(a.1)) >= (b.0, Reverse(b.1)) {
        a
    } else {
        b
    }
}

fn facts_of(held: &Contribution) -> Facts<'_> {
    Facts {
        entry: held.entry,
        item: held.item,
        repo: &held.repo,
        touches: &held.touches,
    }
}

struct State<'w> {
    work: &'w Work,
    bundles: Vec<BundleRec>,
    bundle_at: BTreeMap<usize, usize>,
    /// Per lineage and feed, the bundles of that feed in room order with the best revision of
    /// the list up to each: what an entry that has a prefix of the list in its past asks.
    lineage_index: BTreeMap<EntryHash, BTreeMap<usize, Vec<(usize, (u32, EntryHash))>>>,
    /// The contributions that supersede each contribution (their nodes).
    superseders: BTreeMap<EntryHash, Vec<usize>>,
    /// The nodes of the valid positions of each item.
    positions: BTreeMap<EntryHash, Vec<usize>>,
    /// The candidates about each bundle revision, with what each chose.
    about_bundle: BTreeMap<usize, Vec<(Pending, Chose)>>,
    /// The candidate decisions about each target.
    about_target: BTreeMap<Key, Vec<(Pending, DecisionBody)>>,
}

/// Judge the bundles and decisions of `past` in room order and collect what the projection
/// shows, with the items each effective send-back returns (the item, the send-back's node).
pub(super) fn judge(
    past: &Past<'_, '_>,
    work: &Work,
    verdict: &mut [EntryStatus],
) -> (Decided, Vec<(EntryHash, usize)>) {
    let graph = past.graph;
    let mut state = State::new(past, work);
    for &node in &graph.order {
        if verdict[node] != EntryStatus::Valid {
            continue;
        }
        let found = match &graph.nodes[node].body {
            Body::Bundle(body) => state.bundle(past, node, body),
            Body::BundleAccept(body) => state.accept(past, node, &body.bundle),
            Body::SendBack(body) => state.send_back(past, node, &body.bundle, &body.items),
            Body::Decision(body) => state.decision(past, node, body),
            _ => continue,
        };
        if let Some(found) = found {
            verdict[node] = found;
        }
    }
    state.settle(past, verdict)
}

impl<'w> State<'w> {
    fn new(past: &Past<'_, '_>, work: &'w Work) -> Self {
        let graph = past.graph;
        let mut superseders: BTreeMap<EntryHash, Vec<usize>> = BTreeMap::new();
        let mut positions: BTreeMap<EntryHash, Vec<usize>> = BTreeMap::new();
        for found in work.contributions() {
            let Some(&node) = graph.by_hash.get(&found.entry) else {
                continue;
            };
            if let Some(earlier) = found.supersedes {
                superseders.entry(earlier).or_default().push(node);
            }
            if found.product == Product::Position {
                positions.entry(found.item).or_default().push(node);
            }
        }
        Self {
            work,
            bundles: Vec::new(),
            bundle_at: BTreeMap::new(),
            lineage_index: BTreeMap::new(),
            superseders,
            positions,
            about_bundle: BTreeMap::new(),
            about_target: BTreeMap::new(),
        }
    }

    /// The role the author of `node` held in its causal past: `None` for a member.
    fn rank_of(past: &Past<'_, '_>, node: usize) -> Option<Rank> {
        let graph = past.graph;
        let walk = &past.walked.walk;
        let state = walk.state(graph.chain_pos(&walk.chain, node));
        let this = &graph.nodes[node];
        let author = &this.entry.entry().author;
        if state.creator == *author {
            Some(Rank::Creator)
        } else if state.coops.get(author) == Some(&graph.feeds[this.feed].membership) {
            Some(Rank::CoOperator)
        } else {
            None
        }
    }

    /// The withdrawal of the author's role that is concurrent with `node`, when the author is a
    /// co-operator in its past: AD-2802 voids what a co-operator signs without having seen the
    /// withdrawal that lands beside it.
    fn withdrawn_beside(past: &Past<'_, '_>, node: usize, rank: Rank) -> Option<EntryHash> {
        if rank != Rank::CoOperator {
            return None;
        }
        let graph = past.graph;
        let author = &graph.nodes[node].entry.entry().author;
        concurrent_steps(graph, &past.walked.walk, node)
            .iter()
            .find(|step| {
                matches!(step.effect, Effect::Withdraw) && step.member.as_ref() == Some(author)
            })
            .map(|step| graph.hash(step.node))
    }

    /// The valid contribution `hash` that `node` has in its past, with its node.
    fn contribution(
        &self,
        past: &Past<'_, '_>,
        node: usize,
        hash: &EntryHash,
    ) -> Option<(usize, &'w Contribution)> {
        let &found = past.graph.by_hash.get(hash)?;
        let held = self.work.contribution_of(found)?;
        past.sees(node, found).then_some((found, held))
    }

    /// Whether no contribution that supersedes `hash` is in the past of `node`. A candidate
    /// that names `pair` in `resolves` does not take its member out of that pair (AD-2806).
    fn live_in_past(
        &self,
        past: &Past<'_, '_>,
        node: usize,
        hash: &EntryHash,
        pair: Option<[EntryHash; 2]>,
    ) -> bool {
        !self.superseders.get(hash).is_some_and(|later| {
            later.iter().any(|&found| {
                past.sees(node, found) && !pair.is_some_and(|pair| self.resolves_pair(found, pair))
            })
        })
    }

    /// Whether the contribution at `node` names exactly `pair` in `resolves`.
    fn resolves_pair(&self, node: usize, pair: [EntryHash; 2]) -> bool {
        self.work
            .contribution_of(node)
            .is_some_and(|found| found.resolves[..] == pair)
    }

    /// The latest revision of `lineage` in the past of `node`: the highest, the lowest hash
    /// among equals.
    fn latest_seen(
        &self,
        past: &Past<'_, '_>,
        lineage: &EntryHash,
        node: usize,
    ) -> Option<(u32, EntryHash)> {
        self.lineage_index
            .get(lineage)?
            .values()
            .filter_map(|list| {
                let seen = list.partition_point(|&(found, _)| past.sees(node, found));
                seen.checked_sub(1).map(|last| list[last].1)
            })
            .reduce(better)
    }

    /// The valid bundle `hash` that `node` has in its past.
    fn bundle_in_past(&self, past: &Past<'_, '_>, node: usize, hash: &EntryHash) -> Option<usize> {
        let &found = past.graph.by_hash.get(hash)?;
        let &index = self.bundle_at.get(&found)?;
        past.sees(node, found).then_some(index)
    }

    fn bundle(
        &mut self,
        past: &Past<'_, '_>,
        node: usize,
        body: &BundleBody,
    ) -> Option<EntryStatus> {
        let this = &past.graph.nodes[node];
        let lineage = body.lineage.unwrap_or(this.hash);
        if let Some(first) = &body.lineage {
            let first_revision = self
                .bundle_in_past(past, node, first)
                .is_some_and(|index| self.bundles[index].revision == 1);
            if !first_revision {
                return Some(void(VoidReason::UnknownTarget, Some(*first)));
            }
        }
        if let Some((revision, by)) = self.latest_seen(past, &lineage, node)
            && revision >= body.revision
        {
            return Some(void(VoidReason::Replaced { by }, Some(by)));
        }
        for reference in &body.refs {
            let live = self
                .contribution(past, node, &reference.contribution)
                .is_some_and(|(_, held)| {
                    held.item == reference.item
                        && self.live_in_past(past, node, &reference.contribution, None)
                });
            if !live {
                return Some(void(VoidReason::NotBundleRef, Some(reference.contribution)));
            }
        }
        let best = (body.revision, this.hash);
        let list = self
            .lineage_index
            .entry(lineage)
            .or_default()
            .entry(this.feed)
            .or_default();
        let best = list.last().map_or(best, |&(_, held)| better(held, best));
        list.push((node, best));
        self.bundle_at.insert(node, self.bundles.len());
        self.bundles.push(BundleRec {
            entry: this.hash,
            lineage,
            revision: body.revision,
            author: this.entry.entry().author.clone(),
            refs: body.refs.clone(),
        });
        None
    }

    /// The bundle a decision names, once the author is a decider and the revision is not
    /// replaced: its index and the author's rank, or the void verdict.
    fn about(
        &self,
        past: &Past<'_, '_>,
        node: usize,
        bundle: &EntryHash,
    ) -> Result<(usize, Rank), EntryStatus> {
        let Some(rank) = Self::rank_of(past, node) else {
            return Err(void(VoidReason::NotDecider, None));
        };
        if let Some(by) = Self::withdrawn_beside(past, node, rank) {
            return Err(void(VoidReason::CoopWithdrawn, Some(by)));
        }
        let Some(index) = self.bundle_in_past(past, node, bundle) else {
            return Err(void(VoidReason::UnknownTarget, Some(*bundle)));
        };
        let held = &self.bundles[index];
        if let Some((revision, by)) = self.latest_seen(past, &held.lineage, node)
            && revision > held.revision
        {
            return Err(void(VoidReason::Replaced { by }, Some(by)));
        }
        Ok((index, rank))
    }

    fn accept(
        &mut self,
        past: &Past<'_, '_>,
        node: usize,
        bundle: &EntryHash,
    ) -> Option<EntryStatus> {
        match self.about(past, node, bundle) {
            Ok((index, rank)) => {
                self.about_bundle
                    .entry(index)
                    .or_default()
                    .push((Pending { node, rank }, Chose::Accept));
                None
            }
            Err(found) => Some(found),
        }
    }

    fn send_back(
        &mut self,
        past: &Past<'_, '_>,
        node: usize,
        bundle: &EntryHash,
        items: &[EntryHash],
    ) -> Option<EntryStatus> {
        let (index, rank) = match self.about(past, node, bundle) {
            Ok(found) => found,
            Err(found) => return Some(found),
        };
        let listed = &self.bundles[index].refs;
        if let Some(stray) = items
            .iter()
            .find(|item| !listed.iter().any(|line| line.item == **item))
        {
            return Some(void(VoidReason::NotBundleRef, Some(*stray)));
        }
        self.about_bundle
            .entry(index)
            .or_default()
            .push((Pending { node, rank }, Chose::SendBack(items.to_vec())));
        None
    }

    /// The live positions of `item` in the past of `node`: (entry, author).
    fn positions_in_past(
        &self,
        past: &Past<'_, '_>,
        node: usize,
        item: &EntryHash,
    ) -> Vec<(EntryHash, PeerId)> {
        self.positions
            .get(item)
            .into_iter()
            .flatten()
            .filter(|&&found| past.sees(node, found))
            .filter_map(|&found| {
                let held = self.work.contribution_of(found)?;
                self.live_in_past(past, node, &held.entry, None)
                    .then(|| (held.entry, held.author.clone()))
            })
            .collect()
    }

    fn decision(
        &mut self,
        past: &Past<'_, '_>,
        node: usize,
        body: &DecisionBody,
    ) -> Option<EntryStatus> {
        let Some(rank) = Self::rank_of(past, node) else {
            return Some(void(VoidReason::NotDecider, None));
        };
        if let Some(by) = Self::withdrawn_beside(past, node, rank) {
            return Some(void(VoidReason::CoopWithdrawn, Some(by)));
        }
        let key = match body.target {
            Target::Conflict { a, b } => {
                let (Some((_, first)), Some((_, second))) = (
                    self.contribution(past, node, &a),
                    self.contribution(past, node, &b),
                ) else {
                    return Some(void(VoidReason::UnknownTarget, Some(a)));
                };
                let pair = Some([a.min(b), a.max(b)]);
                let live = self.live_in_past(past, node, &a, pair)
                    && self.live_in_past(past, node, &b, pair);
                let work_only =
                    first.product != Product::Position && second.product != Product::Position;
                if !live || !work_only || !is_conflict(first, second) {
                    return Some(void(VoidReason::NotConflicting, Some(a)));
                }
                if let Outcome::Accept { resolution } = body.outcome {
                    let resolves =
                        self.contribution(past, node, &resolution)
                            .is_some_and(|(_, held)| {
                                held.resolves == [a, b]
                                    && self.live_in_past(past, node, &resolution, None)
                            });
                    if !resolves {
                        return Some(void(VoidReason::UnknownTarget, Some(resolution)));
                    }
                }
                Key::Conflict(a, b)
            }
            Target::Disagreement { item } => {
                if self.work.known(past, node, &item).is_none() {
                    return Some(void(VoidReason::UnknownTarget, Some(item)));
                }
                let positions = self.positions_in_past(past, node, &item);
                let authors: BTreeSet<&PeerId> = positions.iter().map(|(_, who)| who).collect();
                if authors.len() < 2 {
                    return Some(void(VoidReason::NotDisagreement, Some(item)));
                }
                if let Outcome::Pick { position } = body.outcome
                    && !positions.iter().any(|(entry, _)| *entry == position)
                {
                    return Some(void(VoidReason::UnknownTarget, Some(position)));
                }
                Key::Disagreement(item)
            }
        };
        self.about_target
            .entry(key)
            .or_default()
            .push((Pending { node, rank }, body.clone()));
        None
    }

    /// Decide which candidate of each target stands, void the ones that saw another, and build
    /// what the projection keeps.
    fn settle(
        mut self,
        past: &Past<'_, '_>,
        verdict: &mut [EntryStatus],
    ) -> (Decided, Vec<(EntryHash, usize)>) {
        let graph = past.graph;
        let mut decided = Decided::default();
        let mut returned = Vec::new();
        for (pending, _) in self.about_bundle.values().flatten() {
            decided.ranks.insert(graph.hash(pending.node), pending.rank);
        }
        for (pending, _) in self.about_target.values().flatten() {
            decided.ranks.insert(graph.hash(pending.node), pending.rank);
        }

        // Bundles: one acceptance or send-back per revision.
        let mut chosen: BTreeMap<usize, (EntryHash, Chose)> = BTreeMap::new();
        for (index, group) in std::mem::take(&mut self.about_bundle) {
            let nodes: Vec<(usize, Rank)> = group
                .iter()
                .map(|(pending, _)| (pending.node, pending.rank))
                .collect();
            let Some((winner, _)) = resolve(past, &nodes, verdict) else {
                continue;
            };
            if let Some((_, how)) = group
                .into_iter()
                .find(|(pending, _)| pending.node == winner)
            {
                chosen.insert(index, (graph.hash(winner), how));
                if let Some((_, Chose::SendBack(items))) = chosen.get(&index) {
                    decided.send_backs += 1;
                    returned.extend(items.iter().map(|item| (*item, winner)));
                }
            }
        }
        let mut lineages: BTreeMap<EntryHash, Vec<(EntryHash, u32)>> = BTreeMap::new();
        for found in &self.bundles {
            lineages
                .entry(found.lineage)
                .or_default()
                .push((found.entry, found.revision));
        }
        for (index, found) in self.bundles.iter().enumerate() {
            let state = match chosen.remove(&index) {
                Some((by, Chose::Accept)) => BundleState::Accepted { by },
                Some((by, Chose::SendBack(items))) => BundleState::SentBack { by, items },
                None => match lineages
                    .get(&found.lineage)
                    .and_then(|list| latest_revision(list))
                {
                    Some(latest) if latest != found.entry => BundleState::Replaced { by: latest },
                    _ => BundleState::Current,
                },
            };
            decided.bundles.push(Bundle {
                entry: found.entry,
                lineage: found.lineage,
                revision: found.revision,
                author: found.author.clone(),
                refs: found.refs.clone(),
                state,
            });
        }

        // Decisions about conflicts and disagreements.
        let mut effective_of: BTreeMap<Key, (EntryHash, Outcome)> = BTreeMap::new();
        let mut listed: Vec<(usize, Decision)> = Vec::new();
        for (key, group) in std::mem::take(&mut self.about_target) {
            let nodes: Vec<(usize, Rank)> = group
                .iter()
                .map(|(pending, _)| (pending.node, pending.rank))
                .collect();
            let Some((winner, kept)) = resolve(past, &nodes, verdict) else {
                continue;
            };
            for (pending, body) in group {
                let by = if pending.node == winner {
                    effective_of.insert(key, (graph.hash(winner), body.outcome.clone()));
                    None
                } else if kept.contains(&pending.node) {
                    Some(graph.hash(winner))
                } else {
                    continue;
                };
                listed.push((
                    pending.node,
                    Decision {
                        entry: graph.hash(pending.node),
                        target: body.target,
                        outcome: body.outcome,
                        decider: graph.nodes[pending.node].entry.entry().author.clone(),
                        rank: pending.rank,
                        superseded_by: by,
                    },
                ));
            }
        }
        listed.sort_by_key(|(node, _)| graph.pos[*node]);
        decided.decisions = listed.into_iter().map(|(_, decision)| decision).collect();

        self.conflicts(past, &effective_of, &mut decided);
        self.disagreements(&effective_of, &mut decided);
        (decided, returned)
    }

    fn conflicts(
        &self,
        past: &Past<'_, '_>,
        effective_of: &BTreeMap<Key, (EntryHash, Outcome)>,
        decided: &mut Decided,
    ) {
        let held = self.work.contributions();
        // A position is a member's opinion, not a change: it conflicts with nothing.
        let facts: Vec<Facts<'_>> = held
            .iter()
            .filter(|found| found.product != Product::Position)
            .map(facts_of)
            .collect();
        let by_entry: BTreeMap<EntryHash, &Contribution> =
            held.iter().map(|found| (found.entry, found)).collect();
        let mut candidates: BTreeMap<(EntryHash, EntryHash), EntryHash> = BTreeMap::new();
        for found in held.iter().filter(|found| found.live) {
            if let [first, second] = found.resolves[..] {
                candidates.insert((first, second), found.entry);
            }
        }
        // The contribution that took a member of the pair out of the live set: the lowest hash
        // among the contributions that supersede it, other than a candidate for this pair.
        let broken_by = |member: &EntryHash, pair: [EntryHash; 2]| -> Option<EntryHash> {
            self.superseders
                .get(member)?
                .iter()
                .filter(|&&node| !self.resolves_pair(node, pair))
                .map(|&node| past.graph.hash(node))
                .min()
        };
        let state_of = |a: EntryHash, b: EntryHash| -> ConflictState {
            let live = |member: &EntryHash| by_entry.get(member).is_some_and(|found| found.live);
            if let Some(by) = [a, b]
                .iter()
                .filter(|member| !live(member))
                .find_map(|member| broken_by(member, [a, b]))
            {
                ConflictState::Withdrawn { by }
            } else if let Some((decision, Outcome::Accept { resolution })) =
                effective_of.get(&Key::Conflict(a, b))
            {
                ConflictState::Resolved {
                    decision: *decision,
                    outcome: ConflictOutcome::Accept {
                        resolution: *resolution,
                    },
                }
            } else if let Some((decision, Outcome::KeepBoth)) =
                effective_of.get(&Key::Conflict(a, b))
            {
                ConflictState::Resolved {
                    decision: *decision,
                    outcome: ConflictOutcome::KeepBoth,
                }
            } else if let Some(&resolution) = candidates.get(&(a, b)) {
                ConflictState::Candidate { resolution }
            } else {
                ConflictState::Undecided
            }
        };
        let resolves_each_other = |first: &EntryHash, second: &EntryHash| match (
            by_entry.get(first),
            by_entry.get(second),
        ) {
            (Some(first), Some(second)) => {
                resolution_of(first, second) || resolution_of(second, first)
            }
            _ => false,
        };
        // Open pairs first, then resolved, then withdrawn: the places go to what still needs
        // a decision, and only open pairs are counted past the bound.
        let class = |state: &ConflictState| match state {
            ConflictState::Undecided | ConflictState::Candidate { .. } => 0,
            ConflictState::Resolved { .. } => 1,
            ConflictState::Withdrawn { .. } => 2,
        };
        let mut kept: Vec<Conflict> = Vec::new();
        for wanted in 0..3 {
            let room = MAX_CONFLICTS - kept.len();
            if room == 0 && wanted > 0 {
                break;
            }
            let found = conflict_pairs_capped(&facts, room, |first, second| {
                resolves_each_other(first, second) || class(&state_of(*first, *second)) != wanted
            });
            if wanted == 0 {
                decided.conflicts_more = found.more;
            }
            kept.extend(found.pairs.into_iter().map(|(a, b)| Conflict {
                a,
                b,
                state: state_of(a, b),
            }));
        }
        kept.sort_by_key(|found| (found.a, found.b));
        decided.conflicts = kept;
    }

    fn disagreements(
        &self,
        effective_of: &BTreeMap<Key, (EntryHash, Outcome)>,
        decided: &mut Decided,
    ) {
        for (item, nodes) in &self.positions {
            let live: Vec<&Contribution> = nodes
                .iter()
                .filter_map(|&node| self.work.contribution_of(node))
                .filter(|found| found.live)
                .collect();
            let authors: BTreeSet<&PeerId> = live.iter().map(|found| &found.author).collect();
            if authors.len() < 2 {
                continue;
            }
            decided.disagreements.push(Disagreement {
                item: *item,
                positions: live.iter().map(|found| found.entry).collect(),
                decision: effective_of
                    .get(&Key::Disagreement(*item))
                    .map(|(entry, outcome)| DecisionView {
                        entry: *entry,
                        outcome: outcome.clone(),
                    }),
            });
        }
    }
}

/// Choose among the valid candidates `(node, rank)` of one target: the node that stands and the
/// nodes of the concurrent ones that lost but stay valid. A candidate with another in its
/// causal past is void here (`AlreadyDecided`, by the one that stands). `None` without
/// candidates.
fn resolve(
    past: &Past<'_, '_>,
    nodes: &[(usize, Rank)],
    verdict: &mut [EntryStatus],
) -> Option<(usize, BTreeSet<usize>)> {
    let graph = past.graph;
    let node_of: BTreeMap<EntryHash, usize> = nodes
        .iter()
        .map(|&(node, _)| (graph.hash(node), node))
        .collect();
    let cands: Vec<Cand> = nodes
        .iter()
        .map(|&(node, rank)| Cand {
            entry: graph.hash(node),
            rank,
        })
        .collect();
    let precedes =
        |earlier: &EntryHash, later: &EntryHash| match (node_of.get(earlier), node_of.get(later)) {
            (Some(&before), Some(&after)) => past.sees(after, before),
            _ => false,
        };
    let winner = effective(&cands, &precedes)?;
    let winner_node = node_of[&winner];
    let mut kept = BTreeSet::new();
    for (loser, _) in superseded(&cands, &precedes) {
        let loser_node = node_of[&loser];
        let saw_another = nodes
            .iter()
            .any(|&(other, _)| other != loser_node && past.sees(loser_node, other));
        if saw_another {
            verdict[loser_node] = void(VoidReason::AlreadyDecided, Some(winner));
        } else {
            kept.insert(loser_node);
        }
    }
    Some((winner_node, kept))
}
