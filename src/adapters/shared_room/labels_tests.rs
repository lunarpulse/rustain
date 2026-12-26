use super::*;
use crate::adapters::shared_room::Hash32;

fn hash(hex_prefix: &str, fill: char) -> EntryHash {
    let mut text = hex_prefix.to_owned();
    while text.len() < 64 {
        text.push(fill);
    }
    EntryHash::from_hash(Hash32::parse(&text).unwrap())
}

fn set(hashes: &[EntryHash]) -> BTreeSet<EntryHash> {
    hashes.iter().copied().collect()
}

#[test]
fn a_label_is_a_mark_and_four_digits_when_nothing_is_alike() {
    let a = hash("4f2a", '0');
    let b = hash("b310", '1');
    let labels = item_labels(&set(&[a, b]));
    assert_eq!(labels[&a], "#4f2a");
    assert_eq!(labels[&b], "#b310");
    let labels = contribution_labels(&set(&[a, b]));
    assert_eq!(labels[&a], "C4f2a");
}

#[test]
fn entries_sharing_four_digits_are_told_apart() {
    let a = hash("4f2a1", '0');
    let b = hash("4f2a2", '0');
    let c = hash("b310", '0');
    let labels = item_labels(&set(&[a, b, c]));
    assert_eq!(labels[&a], "#4f2a1");
    assert_eq!(labels[&b], "#4f2a2");
    assert_eq!(labels[&c], "#b310");
    let values: BTreeSet<&String> = labels.values().collect();
    assert_eq!(values.len(), 3, "unique");
}

#[test]
fn a_long_shared_prefix_is_followed_to_its_end() {
    let a = hash("4f2a1234", '0');
    let b = hash("4f2a1235", '0');
    let labels = item_labels(&set(&[a, b]));
    assert_eq!(labels[&a], "#4f2a1234");
    assert_eq!(labels[&b], "#4f2a1235");
}

#[test]
fn a_label_only_grows_with_the_held_set_and_stays_a_prefix() {
    let a = hash("4f2a1", '0');
    let alone = item_labels(&set(&[a]));
    assert_eq!(alone[&a], "#4f2a");
    let b = hash("4f2a2", '0');
    let both = item_labels(&set(&[a, b]));
    assert!(
        both[&a].starts_with(&alone[&a]),
        "{} grew from {}",
        both[&a],
        alone[&a]
    );
    assert!(both[&a].len() > alone[&a].len());
    // A third entry far away changes neither.
    let c = hash("0001", '0');
    let three = item_labels(&set(&[a, b, c]));
    assert_eq!(three[&a], both[&a]);
    assert_eq!(three[&b], both[&b]);
}

#[test]
fn two_hosts_agree_once_they_hold_the_same_entries() {
    let a = hash("4f2a1", '0');
    let b = hash("4f2a2", '0');
    // Arrival order is no input: the set is.
    let first = item_labels(&set(&[a, b]));
    let second = item_labels(&set(&[b, a]));
    assert_eq!(first, second);
    // Before the catch-up the host that lacks `b` shows the shorter label.
    assert_eq!(item_labels(&set(&[a]))[&a], "#4f2a");
}

#[test]
fn an_empty_set_has_no_labels() {
    assert!(item_labels(&BTreeSet::new()).is_empty());
}
