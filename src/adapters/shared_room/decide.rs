//! Which decision stands (Story 28.4, ADR-28-4-01): equal-authority decisions resolve like
//! takes, by causal order first and by a fixed tie-break after it, never by arrival order.
//!
//! Pure: the caller says who may decide (judged by the record's roles in the decision's own
//! causal past) and how entries precede one another; this module only chooses.

use std::collections::BTreeSet;

use super::object::EntryHash;

/// The authority a valid decision was made under. The order of the variants is the order of
/// precedence: the creator outranks a co-operator.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    Creator,
    CoOperator,
}

/// One valid decision entry about a target, with the rank of its author at that point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cand {
    pub entry: EntryHash,
    pub rank: Rank,
}

/// The decisions that compete: those with no other candidate in their causal past, once each.
/// A decision that sees an earlier one was made over it and is void (there is no re-decide).
fn competing(cands: &[Cand], precedes: &dyn Fn(&EntryHash, &EntryHash) -> bool) -> Vec<Cand> {
    let mut seen = BTreeSet::new();
    let unique: Vec<Cand> = cands
        .iter()
        .filter(|c| seen.insert(c.entry))
        .copied()
        .collect();
    unique
        .iter()
        .filter(|c| {
            !unique
                .iter()
                .any(|other| other.entry != c.entry && precedes(&other.entry, &c.entry))
        })
        .copied()
        .collect()
}

/// The decision that stands, or `None` without candidates. `precedes(a, b)` is true when `a`
/// is in the causal past of `b`. Among the competing decisions the creator's beats a
/// co-operator's; between decisions of one rank the lowest hash wins. The answer does not
/// depend on the order of `cands`, so two hosts that hold the same entries agree.
///
/// `precedes` must be the fold's own causal oracle and acyclic; a cycle leaves no competitor
/// and answers `None`.
#[must_use]
pub fn effective(
    cands: &[Cand],
    precedes: &dyn Fn(&EntryHash, &EntryHash) -> bool,
) -> Option<EntryHash> {
    competing(cands, precedes)
        .into_iter()
        .min_by_key(|c| (c.rank, c.entry))
        .map(|c| c.entry)
}

/// Every candidate that does not stand, with the one that does, as `(superseded, by)` in
/// ascending order of the superseded entry. Empty when nothing is decided or one decision
/// stands alone.
#[must_use]
pub fn superseded(
    cands: &[Cand],
    precedes: &dyn Fn(&EntryHash, &EntryHash) -> bool,
) -> Vec<(EntryHash, EntryHash)> {
    let Some(winner) = effective(cands, precedes) else {
        return Vec::new();
    };
    cands
        .iter()
        .map(|c| c.entry)
        .filter(|entry| *entry != winner)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|entry| (entry, winner))
        .collect()
}
