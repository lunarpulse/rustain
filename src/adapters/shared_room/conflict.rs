//! The conflict rule (Story 28.4, ADR-28-4-01): which live contributions of different items
//! cannot both be right.
//!
//! The rule reads only what a signed marker carries (its item, repo and touched paths), never a
//! body, so a conflict is known the moment the second marker arrives, and every host computes
//! the same pairs from the same live set. Pure: no room, fold or file type.

use std::collections::{BTreeMap, BTreeSet};

use super::object::EntryHash;

/// What the rule needs of one live contribution: its marker's own facts.
#[derive(Clone, Copy, Debug)]
pub struct Facts<'a> {
    /// The contribution entry.
    pub entry: EntryHash,
    /// The item it contributes to.
    pub item: EntryHash,
    /// The marker's `repo` (the workspace's root commit, or empty).
    pub repo: &'a str,
    /// The marker's `touches`.
    pub touches: &'a [String],
}

/// Most pairs the fold keeps: one marker pair per decision card is more than a room can act on,
/// and a member that writes many markers of one path would otherwise make the pairs grow with
/// the square of them (everywhere: fold time, the projection, the view, the queue).
pub const MAX_CONFLICTS: usize = 100;

/// How many pairs a scan looks at: it stops here (and the count reads "at least" beyond it),
/// so the work is bounded as well.
pub const MORE_LIMIT: usize = 100_000;

/// The pairs kept, in ascending order, and how many more there were (exact up to
/// [`MORE_LIMIT`]).
#[derive(Debug, PartialEq, Eq)]
pub struct Pairs {
    /// At most `cap` pairs, the lowest ones.
    pub pairs: Vec<(EntryHash, EntryHash)>,
    /// The pairs after those, counted up to [`MORE_LIMIT`].
    pub more: usize,
}

/// Every pair of live contributions that conflict: different items, the same non-empty `repo`
/// and at least one shared path. Each pair appears once with the lower hash first, and the
/// list is in ascending order, so it does not depend on the order of `live`. A marker with no
/// `repo` or no `touches` is in no pair, and one shared file is a pair (no line ranges).
#[must_use]
pub fn conflict_pairs(live: &[Facts<'_>]) -> Vec<(EntryHash, EntryHash)> {
    conflict_pairs_capped(live, usize::MAX, |_, _| false).pairs
}

/// The first `cap` pairs of [`conflict_pairs`] and the count of the rest, leaving out the pairs
/// `excluded` names (given lower hash first). Markers are looked up by `(repo, path)`, so the
/// work follows the pairs found, not the square of the markers.
#[must_use]
pub fn conflict_pairs_capped(
    live: &[Facts<'_>],
    cap: usize,
    excluded: impl Fn(&EntryHash, &EntryHash) -> bool,
) -> Pairs {
    let mut sorted: Vec<&Facts<'_>> = live
        .iter()
        .filter(|found| !found.repo.is_empty() && !found.touches.is_empty())
        .collect();
    sorted.sort_by_key(|found| found.entry);
    sorted.dedup_by_key(|found| found.entry);
    let mut buckets: BTreeMap<(&str, &str), Vec<usize>> = BTreeMap::new();
    for (index, found) in sorted.iter().enumerate() {
        for path in found.touches.iter().collect::<BTreeSet<_>>() {
            buckets
                .entry((found.repo, path.as_str()))
                .or_default()
                .push(index);
        }
    }
    let mut kept = Vec::new();
    let mut more = 0;
    let mut scanned = 0usize;
    for (index, lower) in sorted.iter().enumerate() {
        let mut partners = BTreeSet::new();
        for path in lower.touches.iter().collect::<BTreeSet<_>>() {
            let Some(bucket) = buckets.get(&(lower.repo, path.as_str())) else {
                continue;
            };
            let after = bucket.partition_point(|&other| other <= index);
            partners.extend(
                bucket[after..]
                    .iter()
                    .copied()
                    .filter(|&other| sorted[other].item != lower.item),
            );
        }
        for other in partners {
            // Every pair looked at counts, kept, counted or left out: the scan is bounded too.
            scanned += 1;
            if scanned >= MORE_LIMIT {
                return Pairs { pairs: kept, more };
            }
            if excluded(&lower.entry, &sorted[other].entry) {
                continue;
            }
            if kept.len() < cap {
                kept.push((lower.entry, sorted[other].entry));
            } else {
                more += 1;
                if more >= MORE_LIMIT {
                    return Pairs { pairs: kept, more };
                }
            }
        }
    }
    Pairs { pairs: kept, more }
}
