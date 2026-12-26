//! The short names a surface gives items and contributions (Story 28.3, AD-2801).
//!
//! An item is `#` and the first hex digits of its entry hash, a contribution `C` and the same:
//! at least four digits, and as many more as it takes to tell the entry from every other held
//! one. A label is a prefix of the hash, so the shorter label of an entry is always a prefix of
//! its longer one: a label only grows, and only when the held set does. Two hosts that hold
//! different entries can show different labels for the same hash until they catch up; the full
//! hash, never the label, is what an action names.

use std::collections::{BTreeMap, BTreeSet};

use super::object::EntryHash;

/// The fewest hex digits of a label.
pub const MIN_LABEL_DIGITS: usize = 4;

/// The labels of the items `held`, `#` first.
#[must_use]
pub fn item_labels(held: &BTreeSet<EntryHash>) -> BTreeMap<EntryHash, String> {
    labels(held, '#')
}

/// The labels of the contributions `held`, `C` first.
#[must_use]
pub fn contribution_labels(held: &BTreeSet<EntryHash>) -> BTreeMap<EntryHash, String> {
    labels(held, 'C')
}

fn common_digits(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

fn labels(held: &BTreeSet<EntryHash>, mark: char) -> BTreeMap<EntryHash, String> {
    // Hex sorts like the hashes do, so the only entries that can share a prefix with one are
    // its two neighbours.
    let hexes: Vec<(EntryHash, String)> = held.iter().map(|hash| (*hash, hash.to_hex())).collect();
    hexes
        .iter()
        .enumerate()
        .map(|(at, (hash, hex))| {
            let before = at
                .checked_sub(1)
                .map_or(0, |prev| common_digits(hex, &hexes[prev].1));
            let after = hexes
                .get(at + 1)
                .map_or(0, |next| common_digits(hex, &next.1));
            let digits = (before.max(after) + 1).clamp(MIN_LABEL_DIGITS, hex.len());
            (*hash, format!("{mark}{}", &hex[..digits]))
        })
        .collect()
}

#[cfg(test)]
#[path = "labels_tests.rs"]
mod tests;
