//! The conflict rule (Story 28.4, ADR-28-4-01): which live contributions of different items
//! cannot both be right.
//!
//! The rule reads only what a signed marker carries (its item, repo and touched paths), never a
//! body, so a conflict is known the moment the second marker arrives, and every host computes
//! the same pairs from the same live set. Pure: no room, fold or file type.

use std::collections::BTreeSet;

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

/// Every pair of live contributions that conflict: different items, the same non-empty `repo`
/// and at least one shared path. Each pair appears once with the lower hash first, and the
/// list is in ascending order, so it does not depend on the order of `live`. A marker with no
/// `repo` or no `touches` is in no pair, and one shared file is a pair (no line ranges).
#[must_use]
pub fn conflict_pairs(live: &[Facts<'_>]) -> Vec<(EntryHash, EntryHash)> {
    let mut pairs = BTreeSet::new();
    for (index, a) in live.iter().enumerate() {
        if a.repo.is_empty() || a.touches.is_empty() {
            continue;
        }
        let paths: BTreeSet<&str> = a.touches.iter().map(String::as_str).collect();
        for b in &live[index + 1..] {
            if a.entry == b.entry
                || a.item == b.item
                || a.repo != b.repo
                || !b.touches.iter().any(|path| paths.contains(path.as_str()))
            {
                continue;
            }
            pairs.insert((a.entry.min(b.entry), a.entry.max(b.entry)));
        }
    }
    pairs.into_iter().collect()
}
