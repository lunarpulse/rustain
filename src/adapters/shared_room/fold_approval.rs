//! The rules of the approval fallback (Story 28.5, profile 7): who allows the fallback, which
//! calls wait, and what the waiting host recorded about them. Judged last, after the decision
//! rules; nothing here feeds back into any earlier step.
//!
//! - Every entry here counts only from a valid member feed of this membership: the verdict the
//!   earlier steps gave it is `Valid`, so a feed that forked, left or was removed adds nothing
//!   from that point.
//! - `fallback_permission` is the member's own setting for its current membership. The latest
//!   one of the feed stands; none means off. A rejoin is a new membership and starts off.
//! - `approval_wait` is one occurrence of a call that waited. Its entry hash names it; the
//!   request ID in the body may repeat.
//! - `approval_clear` and `fallback_applied` name a valid wait of their own feed that lies
//!   earlier in that feed. A clear is idempotent. Only the first `fallback_applied` of a wait
//!   stands, and only for a wait of class `ordinary`: the others are void.
//! - Nothing here is a clock or a policy. Replaying any entry changes no one's permission:
//!   the fold reads only the latest setting of each membership.

use std::collections::BTreeMap;

use super::super::fold_graph::{Body, Graph};
use super::super::object::{EntryHash, Hash32};
use super::super::object_approval::{FallbackOutcome, WaitClass};
use super::{EntryStatus, VoidReason, void};
use crate::domain::models::PeerId;

/// One occurrence of a call that waited for its operator, as its own host recorded it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomWait {
    /// The `approval_wait` entry: names this occurrence.
    pub entry: EntryHash,
    /// The member whose agent's call waited.
    pub owner: PeerId,
    /// The feed's membership key of the owner.
    pub membership: Hash32,
    /// The request's public ID.
    pub id: String,
    pub class: WaitClass,
    /// An `approval_clear` of the owner names it.
    pub cleared: bool,
    /// Who answered and what the owner's host accepted: the first valid `fallback_applied`.
    pub applied: Option<(PeerId, FallbackOutcome)>,
    /// The entry that recorded `applied`.
    pub applied_entry: Option<EntryHash>,
    /// The membership of the answering creator that its answer's causal past holds.
    pub applied_membership: Option<Hash32>,
}

/// The latest `fallback_permission` of one membership.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FallbackSetting {
    pub entry: EntryHash,
    pub peer: PeerId,
    pub membership: Hash32,
    pub on: bool,
}

/// The approval part of a projection.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Approvals {
    pub(super) waits: Vec<RoomWait>,
    pub(super) settings: Vec<FallbackSetting>,
}

/// The slot of `wait` in the waits found so far when it is a valid wait of `node`'s own feed
/// that lies earlier in that feed.
fn own_wait(
    graph: &Graph<'_>,
    found: &BTreeMap<usize, usize>,
    node: usize,
    wait: &EntryHash,
) -> Option<usize> {
    let target = *graph.by_hash.get(wait)?;
    let slot = *found.get(&target)?;
    let (earlier, later) = (&graph.nodes[target], &graph.nodes[node]);
    (earlier.feed == later.feed && earlier.seq < later.seq).then_some(slot)
}

/// Whether `peer` held the creator's authority in the causal past of `at`: the successor of the
/// last valid `succession` that `at` has in its past, or the founder when it has none. A later
/// holder, or one `at` has not seen take over, is not named by an answer written there.
fn creator_at(graph: &Graph<'_>, verdict: &[EntryStatus], peer: &PeerId, at: usize) -> bool {
    let last = graph.order.iter().rev().find_map(|&node| {
        let Body::Succession(body) = &graph.nodes[node].body else {
            return None;
        };
        (verdict[node] == EntryStatus::Valid && graph.seen_by(node, at)).then_some(&body.successor)
    });
    match last {
        Some(successor) => successor == peer,
        None => graph
            .nodes
            .iter()
            .find(|node| node.feed == super::super::fold_graph::CREATOR_FEED)
            .is_some_and(|node| node.entry.entry().author == *peer),
    }
}

/// Whether the answer's creator held the creator's authority where the answer says it did: at the
/// entry it names as evidence, which must be in the answer's causal past, or at the answer itself
/// when it names none. A creator that never held authority shows none anywhere.
fn authority_shown(
    graph: &Graph<'_>,
    verdict: &[EntryStatus],
    body: &super::super::object_approval::FallbackAppliedBody,
    at: usize,
) -> bool {
    let Some(shown) = body.authority else {
        return creator_at(graph, verdict, &body.creator, at);
    };
    let Some(&proof) = graph.by_hash.get(&shown) else {
        return false;
    };
    let genesis = graph.nodes[proof].feed == super::super::fold_graph::CREATOR_FEED
        && graph.nodes[proof].seq == 0;
    (genesis || verdict[proof] == EntryStatus::Valid)
        && graph.seen_by(proof, at)
        && creator_at(graph, verdict, &body.creator, proof)
}

/// The membership of `author` that `at` has in its causal past: the latest join of the author
/// whose entry `at` has seen, or the founder's own feed when no join of it was seen.
fn membership_at(graph: &Graph<'_>, author: &PeerId, at: usize) -> Option<Hash32> {
    let mut best: Option<(usize, Hash32)> = None;
    for (feed, key) in graph.feeds.iter().enumerate() {
        if key.author != *author {
            continue;
        }
        let rank = if feed == super::super::fold_graph::CREATOR_FEED {
            Some(0)
        } else {
            graph
                .by_hash
                .iter()
                .find(|(hash, _)| *hash.as_hash() == key.membership)
                .map(|(_, join)| *join)
                .filter(|join| graph.seen_by(*join, at))
                .and_then(|join| graph.pos[join])
                .map(|pos| pos + 1)
        };
        if let Some(rank) = rank
            && best.is_none_or(|(held, _)| rank > held)
        {
            best = Some((rank, key.membership));
        }
    }
    best.map(|(_, membership)| membership)
}

/// Judge the approval entries of `graph`, voiding the ones that name no wait of their own.
pub(super) fn judge(graph: &Graph<'_>, verdict: &mut [EntryStatus]) -> Approvals {
    let mut out = Approvals::default();
    let mut found: BTreeMap<usize, usize> = BTreeMap::new();
    for &node in &graph.order {
        if verdict[node] != EntryStatus::Valid {
            continue;
        }
        let this = &graph.nodes[node];
        let author = this.entry.entry().author.clone();
        let membership = graph.feeds[this.feed].membership;
        match &this.body {
            Body::FallbackPermission(body) => {
                let setting = FallbackSetting {
                    entry: this.hash,
                    peer: author,
                    membership,
                    on: body.on,
                };
                match out
                    .settings
                    .iter_mut()
                    .find(|held| held.peer == setting.peer && held.membership == membership)
                {
                    Some(held) => *held = setting,
                    None => out.settings.push(setting),
                }
            }
            Body::ApprovalWait(body) => {
                found.insert(node, out.waits.len());
                out.waits.push(RoomWait {
                    entry: this.hash,
                    owner: author,
                    membership,
                    id: body.id.clone(),
                    class: body.class,
                    cleared: false,
                    applied: None,
                    applied_entry: None,
                    applied_membership: None,
                });
            }
            Body::ApprovalClear(body) => match own_wait(graph, &found, node, &body.wait) {
                Some(slot) => out.waits[slot].cleared = true,
                None => verdict[node] = void(VoidReason::UnknownWait, Some(body.wait)),
            },
            Body::FallbackApplied(body) => match own_wait(graph, &found, node, &body.wait) {
                None => verdict[node] = void(VoidReason::UnknownWait, Some(body.wait)),
                Some(slot) => {
                    let held = &mut out.waits[slot];
                    if held.class != WaitClass::Ordinary {
                        verdict[node] = void(VoidReason::NotAnswerable, Some(body.wait));
                    } else if let Some(first) = held.applied_entry {
                        verdict[node] = void(VoidReason::AlreadyApplied, Some(first));
                    } else if !authority_shown(graph, verdict, body, node)
                        || !out.settings.iter().any(|setting| {
                            setting.peer == held.owner
                                && setting.membership == held.membership
                                && setting.on
                        })
                    {
                        // The waiting host's word is the only witness of the answer; it may
                        // name no one who never held the creator's authority, and no answer
                        // the owner never allowed.
                        verdict[node] = void(VoidReason::NotAuthority, Some(body.wait));
                    } else {
                        held.applied = Some((body.creator.clone(), body.outcome));
                        held.applied_entry = Some(this.hash);
                        held.applied_membership = membership_at(graph, &body.creator, node);
                    }
                }
            },
            _ => {}
        }
    }
    out
}
