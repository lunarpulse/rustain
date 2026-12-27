//! What the room spent and the holds on wakes (Story 28.6, profile 8): the cumulative `spend`
//! report of each feed, each member's own limit, the `limit_reached` attestations and the
//! `hold` records. Judged inside the talk step, in room order, so that a `force_close` for the
//! budget can ask what the budget looked like in its causal past.
//!
//! - A report is valid from a valid member feed. Each feed keeps its latest valid report; a
//!   later one may not make a known number smaller nor turn an unknown cost into a known one
//!   (it is void), so that a later priced call can never erase an earlier unknown cost.
//! - A feed with no valid report is unknown, never zero. The room total of a dimension is a
//!   lower bound: the sum of what the reports say, in `u128`, with a flag that says something
//!   is unknown. Known spend can prove a crossing even when other reports are missing.
//! - A `limit` changes the own limit of its author's membership from then on; none stands
//!   until then but the descriptor's. A `limit_reached` is valid only when the latest valid
//!   report of its feed, in its past, meets the limit then in force in that dimension.
//! - A `hold` is the target's attestation that a waker named it too often without progress. It
//!   names the waker's feed and a valid chat of that feed that names the target. A
//!   `hold_release` of the target's feed ends it; the first release stands.
//!
//! Nothing here reads a clock. A remote report is a self-report: it is not proof that the
//! host paid, or made a model call.

use std::collections::BTreeMap;

use super::super::fold_authority::Effect;
use super::super::fold_graph::{Body, Graph};
use super::super::object::{Budget, EntryHash, GenesisBody, Hash32};
use super::super::object_spend::{Dimension, ForceCloseBody, SpendBody, StopReason};
use super::talk::Past;
use super::{EntryStatus, Member, Projection, VoidReason, void};
use crate::domain::models::PeerId;

/// The latest valid `spend` of one feed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedReport {
    pub entry: EntryHash,
    pub peer: PeerId,
    pub membership: Hash32,
    pub seq: u64,
    pub tokens: u64,
    /// `None`: the cost is not known. Never zero.
    pub cost_micros: Option<u64>,
}

/// The own limit of one membership, and the `limit` entry that set it (none: the descriptor's).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnLimit {
    pub peer: PeerId,
    pub membership: Hash32,
    pub limit: Budget,
    pub entry: Option<EntryHash>,
}

/// A valid `limit_reached`: the host of `peer` says its settled spend met `limit` of `dimension`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnReach {
    pub entry: EntryHash,
    pub peer: PeerId,
    pub membership: Hash32,
    pub dimension: Dimension,
    /// The limit in force when it was written: a new limit is a new episode.
    pub limit: u64,
}

/// The first report, in room order, that took the known spend to a limit of the room's budget
/// under one set of terms. A new terms entry is a new episode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetCrossing {
    /// The `spend` (or `terms`) entry at which the known spend first met the limit.
    pub entry: EntryHash,
    /// The terms entry in force then: the genesis until a `terms` entry.
    pub terms: EntryHash,
    pub dimension: Dimension,
    pub limit: u64,
}

/// A valid `force_close`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForcedClose {
    pub entry: EntryHash,
    pub item: EntryHash,
    pub epoch: u32,
    pub reason: StopReason,
}

/// Something a rule did that a person is told once, named by the effective record entry that
/// made it true and never by a count or a screen: two hosts holding the same entries get the
/// same firings, in whatever order the entries arrived, and a restart gets them again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleFiring {
    /// A member's settled spend met its own limit; once per feed, dimension and limit.
    OwnLimit {
        entry: EntryHash,
        peer: PeerId,
        dimension: Dimension,
        limit: u64,
    },
    /// The room's known spend met its budget; once per dimension and terms, whether or not
    /// any discussion was open to close.
    Budget {
        entry: EntryHash,
        dimension: Dimension,
        limit: u64,
    },
    /// A discussion closed for length; once per item and epoch.
    LengthClose {
        entry: EntryHash,
        item: EntryHash,
        epoch: u32,
    },
    /// A target's host held a waker; once per pair episode.
    WakeHold {
        entry: EntryHash,
        waker: PeerId,
        target: PeerId,
    },
    /// A waiting host accepted the creator's answer to a wait: the first one of each wait.
    FallbackApplied { entry: EntryHash, wait: EntryHash },
}

/// What the reports of a room add up to: lower bounds, and whether something is unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// The tokens the reports say were spent.
    pub tokens: u128,
    /// A membership has no report: more tokens may have been spent.
    pub tokens_unknown: bool,
    /// The cost in USD micros the reports say was spent, the known ones only.
    pub cost_micros: u128,
    /// A membership has no report, or a report has no known cost.
    pub cost_unknown: bool,
}

impl Totals {
    /// The known part of `dimension`.
    #[must_use]
    pub fn known(&self, dimension: Dimension) -> u128 {
        match dimension {
            Dimension::Tokens => self.tokens,
            Dimension::Cost => self.cost_micros,
        }
    }

    /// Whether some of `dimension` is unknown.
    #[must_use]
    pub fn unknown(&self, dimension: Dimension) -> bool {
        match dimension {
            Dimension::Tokens => self.tokens_unknown,
            Dimension::Cost => self.cost_unknown,
        }
    }

    /// Whether the known spend alone meets a limit of `budget`: one dimension is enough.
    #[must_use]
    pub fn reached(&self, budget: &Budget) -> bool {
        Dimension::ALL.iter().any(|&dimension| {
            dimension
                .limit_of(budget)
                .is_some_and(|limit| self.known(dimension) >= u128::from(limit))
        })
    }

    /// Whether the known spend alone is at four fifths of a limit of `budget` in one dimension.
    #[must_use]
    pub fn near(&self, budget: &Budget) -> bool {
        Dimension::ALL.iter().any(|&dimension| {
            dimension
                .limit_of(budget)
                .is_some_and(|limit| 5 * self.known(dimension) >= 4 * u128::from(limit))
        })
    }

    /// These totals with spend one feed has settled and its latest report does not carry yet.
    #[must_use]
    pub fn plus(mut self, tokens: u64, cost_micros: u64) -> Self {
        self.tokens += u128::from(tokens);
        self.cost_micros += u128::from(cost_micros);
        self
    }

    fn add(&mut self, tokens: u64, cost: Option<u64>) {
        self.tokens += u128::from(tokens);
        match cost {
            Some(cost) => self.cost_micros += u128::from(cost),
            None => self.cost_unknown = true,
        }
    }
}

/// The spend part of a projection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RoomSpend {
    reports: Vec<FeedReport>,
    silent: usize,
    limits: Vec<OwnLimit>,
    reaches: Vec<OwnReach>,
    crossings: Vec<BudgetCrossing>,
    closes: Vec<ForcedClose>,
}

impl RoomSpend {
    /// Every time the known spend first met a limit of the budget, per terms and dimension.
    #[must_use]
    pub fn crossings(&self) -> &[BudgetCrossing] {
        &self.crossings
    }

    /// Every valid `force_close`, in room order.
    #[must_use]
    pub fn closes(&self) -> &[ForcedClose] {
        &self.closes
    }

    /// The latest valid report of every feed that made one, in feed order.
    #[must_use]
    pub fn reports(&self) -> &[FeedReport] {
        &self.reports
    }

    /// The latest valid report of the membership of `peer` named `membership`.
    #[must_use]
    pub fn report_of(&self, peer: &PeerId, membership: &Hash32) -> Option<&FeedReport> {
        self.reports
            .iter()
            .find(|report| report.peer == *peer && report.membership == *membership)
    }

    /// Memberships, current or former, that have no valid report: unknown, never zero.
    #[must_use]
    pub fn silent(&self) -> usize {
        self.silent
    }

    /// The own limit of every membership.
    #[must_use]
    pub fn limits(&self) -> &[OwnLimit] {
        &self.limits
    }

    /// The own limit of the membership of `peer` named `membership`.
    #[must_use]
    pub fn limit_of(&self, peer: &PeerId, membership: &Hash32) -> Option<&OwnLimit> {
        self.limits
            .iter()
            .find(|held| held.peer == *peer && held.membership == *membership)
    }

    /// Every valid `limit_reached`, in room order.
    #[must_use]
    pub fn reaches(&self) -> &[OwnReach] {
        &self.reaches
    }

    /// What the room spent: the sum of the latest report of every feed, per dimension, and
    /// whether any of it is unknown.
    #[must_use]
    pub fn totals(&self) -> Totals {
        let mut totals = Totals::default();
        for report in &self.reports {
            totals.add(report.tokens, report.cost_micros);
        }
        if self.silent > 0 {
            totals.tokens_unknown = true;
            totals.cost_unknown = true;
        }
        totals
    }

    /// Whether the known spend meets `budget` in some dimension: the room is stopped.
    #[must_use]
    pub fn reached(&self, budget: &Budget) -> bool {
        self.totals().reached(budget)
    }

    /// Whether the known spend is at four fifths of `budget` in some dimension.
    #[must_use]
    pub fn near(&self, budget: &Budget) -> bool {
        self.totals().near(budget)
    }

    /// The reports are in room order of the entries; fill in what the memberships add: the
    /// silent ones and the limits the descriptors set.
    pub(super) fn settle(&mut self, members: &[Member]) {
        let explicit = std::mem::take(&mut self.limits);
        self.silent = members
            .iter()
            .filter(|member| self.report_of(&member.peer, &member.membership).is_none())
            .count();
        self.limits = members
            .iter()
            .map(|member| {
                explicit
                    .iter()
                    .find(|held| held.peer == member.peer && held.membership == member.membership)
                    .cloned()
                    .unwrap_or_else(|| OwnLimit {
                        peer: member.peer.clone(),
                        membership: member.membership,
                        limit: member.descriptor.own_limit,
                        entry: None,
                    })
            })
            .collect();
    }
}

/// A valid `hold`: `target`'s host says `waker` named it too often without progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeHold {
    pub entry: EntryHash,
    /// The author of the hold: the member whose agent was named.
    pub target: PeerId,
    pub waker: PeerId,
    /// The membership of the waker's feed.
    pub waker_membership: Hash32,
    pub naming: EntryHash,
    /// The `hold_release` of the target's feed that ended it.
    pub released_by: Option<EntryHash>,
}

/// The report of one feed so far, with the node that made it.
struct Reported {
    node: usize,
    feed: usize,
    body: SpendBody,
}

/// The running state of the spend rules while the talk step walks the entries.
#[derive(Default)]
pub(super) struct SpendFold {
    /// Every valid report, in room order.
    reports: Vec<Reported>,
    /// The latest valid report of each feed: index into `reports`.
    latest: BTreeMap<usize, usize>,
    /// The latest `limit` of each feed.
    limits: BTreeMap<usize, (EntryHash, Budget)>,
    reaches: Vec<OwnReach>,
    holds: Vec<WakeHold>,
    /// The node of each hold, parallel to `holds`.
    hold_nodes: Vec<usize>,
    crossings: Vec<BudgetCrossing>,
    closes: Vec<ForcedClose>,
}

impl SpendFold {
    /// The own limit of `feed` now: its latest `limit`, else its descriptor's.
    fn limit_in_force(&self, past: &Past<'_, '_>, feed: usize) -> Option<Budget> {
        if let Some((_, limit)) = self.limits.get(&feed) {
            return Some(*limit);
        }
        past.walked
            .walk
            .members
            .iter()
            .find(|record| record.feed == Some(feed))
            .map(|record| record.descriptor.own_limit)
    }

    /// Judge one spend entry: `spend`, `limit`, `limit_reached`, `hold` or `hold_release`.
    pub(super) fn judge(&mut self, past: &Past<'_, '_>, verdict: &mut [EntryStatus], node: usize) {
        let graph = past.graph;
        let this = &graph.nodes[node];
        match &this.body {
            Body::Spend(body) => {
                if let Some(&last) = self.latest.get(&this.feed)
                    && !body.follows(&self.reports[last].body)
                {
                    let earlier = graph.hash(self.reports[last].node);
                    verdict[node] = void(VoidReason::SpendRegressed, Some(earlier));
                    return;
                }
                self.latest.insert(this.feed, self.reports.len());
                self.reports.push(Reported {
                    node,
                    feed: this.feed,
                    body: *body,
                });
                let (budget, terms) = terms_in_past(past, node);
                self.note_crossing(graph.hash(node), terms, &budget);
            }
            Body::Limit(body) => {
                self.limits.insert(this.feed, (this.hash, body.limit));
            }
            Body::LimitReached(body) => {
                let dimension = body.dimension;
                let limit = self
                    .limit_in_force(past, this.feed)
                    .and_then(|budget| dimension.limit_of(&budget));
                let spent = self
                    .latest
                    .get(&this.feed)
                    .and_then(|&last| self.reports[last].body.of(dimension));
                match (limit, spent) {
                    (Some(limit), Some(spent)) if spent >= limit => {
                        self.reaches.push(OwnReach {
                            entry: this.hash,
                            peer: this.entry.entry().author.clone(),
                            membership: graph.feeds[this.feed].membership,
                            dimension,
                            limit,
                        });
                    }
                    _ => verdict[node] = void(VoidReason::ReachUnfounded, None),
                }
            }
            Body::Hold(body) => {
                let target = this.entry.entry().author.clone();
                let founded = graph
                    .feed_ids
                    .get(&body.waker_feed())
                    .is_some_and(|&waker| {
                        waker != this.feed
                            && past.chat(verdict, node, &body.naming).is_some_and(|chat| {
                                graph.nodes[chat].feed == waker && past.names_author(chat, &target)
                            })
                    });
                if !founded {
                    verdict[node] = void(VoidReason::HoldUnfounded, Some(body.naming));
                    return;
                }
                self.holds.push(WakeHold {
                    entry: this.hash,
                    target,
                    waker: body.waker.clone(),
                    waker_membership: body.membership,
                    naming: body.naming,
                    released_by: None,
                });
                self.hold_nodes.push(node);
            }
            Body::HoldRelease(body) => {
                let slot = graph.by_hash.get(&body.hold).and_then(|held| {
                    let at = self.hold_nodes.iter().position(|node| node == held)?;
                    // The member who held the waker, from whichever membership it writes
                    // now: a rejoin starts a new feed and does not strand its own hold.
                    let hold = &graph.nodes[*held];
                    (hold.entry.entry().author == this.entry.entry().author).then_some(at)
                });
                match slot {
                    Some(at) => {
                        if self.holds[at].released_by.is_none() {
                            self.holds[at].released_by = Some(this.hash);
                        }
                    }
                    None => verdict[node] = void(VoidReason::UnknownHold, Some(body.hold)),
                }
            }
            _ => {}
        }
    }

    /// Note, for each dimension of `budget`, the first moment the known spend meets it under
    /// `terms`.
    fn note_crossing(&mut self, entry: EntryHash, terms: EntryHash, budget: &Budget) {
        let mut totals = Totals::default();
        for &index in self.latest.values() {
            let body = &self.reports[index].body;
            totals.add(body.tokens, body.cost_micros);
        }
        for dimension in Dimension::ALL {
            let Some(limit) = dimension.limit_of(budget) else {
                continue;
            };
            if totals.known(dimension) >= u128::from(limit)
                && !self
                    .crossings
                    .iter()
                    .any(|held| held.terms == terms && held.dimension == dimension)
            {
                self.crossings.push(BudgetCrossing {
                    entry,
                    terms,
                    dimension,
                    limit,
                });
            }
        }
    }

    /// A valid `terms` entry sets a new budget: the spend known so far may already meet it.
    pub(super) fn on_terms(&mut self, past: &Past<'_, '_>, node: usize) {
        let graph = past.graph;
        if let Body::Terms(body) = &graph.nodes[node].body {
            self.note_crossing(graph.hash(node), graph.hash(node), &body.budget);
        }
    }

    /// A `force_close` the stop rules judged valid.
    pub(super) fn note_forced(&mut self, graph: &Graph<'_>, node: usize, body: &ForceCloseBody) {
        self.closes.push(ForcedClose {
            entry: graph.hash(node),
            item: body.item,
            epoch: body.epoch,
            reason: body.reason,
        });
    }

    /// Whether the reports in the causal past of `node` already meet the room's budget as the
    /// terms in that past set it: the ground of a `force_close` for the budget.
    pub(super) fn budget_proven(&self, past: &Past<'_, '_>, node: usize) -> bool {
        let (budget, _) = terms_in_past(past, node);
        let mut seen: BTreeMap<usize, &SpendBody> = BTreeMap::new();
        for report in &self.reports {
            if past.sees(node, report.node) {
                seen.insert(report.feed, &report.body);
            }
        }
        let mut totals = Totals::default();
        for body in seen.values() {
            totals.add(body.tokens, body.cost_micros);
        }
        totals.reached(&budget)
    }

    /// What the projection keeps.
    pub(super) fn finish(self, graph: &Graph<'_>) -> (RoomSpend, Vec<WakeHold>) {
        let feed = |at: usize| &graph.feeds[at];
        let reports = self
            .latest
            .values()
            .map(|&index| {
                let report = &self.reports[index];
                let key = feed(report.feed);
                FeedReport {
                    entry: graph.hash(report.node),
                    peer: key.author.clone(),
                    membership: key.membership,
                    seq: graph.nodes[report.node].seq,
                    tokens: report.body.tokens,
                    cost_micros: report.body.cost_micros,
                }
            })
            .collect();
        let limits = self
            .limits
            .iter()
            .map(|(&at, (entry, limit))| OwnLimit {
                peer: feed(at).author.clone(),
                membership: feed(at).membership,
                limit: *limit,
                entry: Some(*entry),
            })
            .collect();
        (
            RoomSpend {
                reports,
                silent: 0,
                limits,
                reaches: self.reaches,
                crossings: self.crossings,
                closes: self.closes,
            },
            self.holds,
        )
    }
}

/// The room budget of the terms that `node`'s causal past holds, and the entry that set them:
/// the last valid `terms` in it, else the genesis.
fn terms_in_past(past: &Past<'_, '_>, node: usize) -> (Budget, EntryHash) {
    let graph = past.graph;
    let walk = &past.walked.walk;
    let terms =
        walk.chain.steps.iter().rfind(|step| {
            matches!(step.effect, Effect::Terms(_)) && graph.seen_by(step.node, node)
        });
    if let Some(step) = terms
        && let Body::Terms(body) = &graph.nodes[step.node].body
    {
        return (body.budget, graph.hash(step.node));
    }
    let genesis = graph
        .nodes
        .iter()
        .find(|found| matches!(found.body, Body::Genesis));
    let budget = genesis
        .and_then(|genesis| {
            let head = genesis.entry.entry();
            GenesisBody::from_value(&head.body, head.v).ok()
        })
        .map_or(walk.terms.budget, |genesis| genesis.budget);
    (
        budget,
        genesis.map_or(walk.terms_entry, |genesis| genesis.hash),
    )
}

impl Projection {
    /// What the room spent, from the latest valid report of every feed.
    #[must_use]
    pub fn room_spend(&self) -> &RoomSpend {
        &self.talk.spend
    }

    /// Every valid `hold`, in room order, released or not.
    #[must_use]
    pub fn holds(&self) -> &[WakeHold] {
        &self.talk.holds
    }

    /// What the rules did, each once, named by the entry that made it true (see
    /// [`RuleFiring`]). Derived from the record alone: no counter, no clock.
    #[must_use]
    pub fn rule_firings(&self) -> Vec<RuleFiring> {
        let spend = &self.talk.spend;
        let mut firings = Vec::new();
        let mut seen_limits: Vec<(&PeerId, &Hash32, Dimension, u64)> = Vec::new();
        for reach in spend.reaches() {
            let key = (&reach.peer, &reach.membership, reach.dimension, reach.limit);
            if !seen_limits.contains(&key) {
                seen_limits.push(key);
                firings.push(RuleFiring::OwnLimit {
                    entry: reach.entry,
                    peer: reach.peer.clone(),
                    dimension: reach.dimension,
                    limit: reach.limit,
                });
            }
        }
        for crossing in spend.crossings() {
            firings.push(RuleFiring::Budget {
                entry: crossing.entry,
                dimension: crossing.dimension,
                limit: crossing.limit,
            });
        }
        let mut seen_closes: Vec<(EntryHash, u32)> = Vec::new();
        for close in spend.closes() {
            let key = (close.item, close.epoch);
            if close.reason == StopReason::Length && !seen_closes.contains(&key) {
                seen_closes.push(key);
                firings.push(RuleFiring::LengthClose {
                    entry: close.entry,
                    item: close.item,
                    epoch: close.epoch,
                });
            }
        }
        for (at, hold) in self.talk.holds.iter().enumerate() {
            let continuing = self.talk.holds[..at].iter().any(|earlier| {
                earlier.waker == hold.waker
                    && earlier.target == hold.target
                    && earlier.released_by.is_none()
            });
            if !continuing {
                firings.push(RuleFiring::WakeHold {
                    entry: hold.entry,
                    waker: hold.waker.clone(),
                    target: hold.target.clone(),
                });
            }
        }
        for wait in &self.approvals.waits {
            if let Some(entry) = wait.applied_entry {
                firings.push(RuleFiring::FallbackApplied {
                    entry,
                    wait: wait.entry,
                });
            }
        }
        firings
    }

    /// The hold on `waker` naming `target` that no valid `hold_release` has ended: the latest.
    #[must_use]
    pub fn outstanding_hold(&self, waker: &PeerId, target: &PeerId) -> Option<&WakeHold> {
        self.talk.holds.iter().rfind(|hold| {
            hold.waker == *waker && hold.target == *target && hold.released_by.is_none()
        })
    }
}
