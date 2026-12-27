//! Tests of the pure conflict, decision and revision rules.

use super::bundle_rules::latest_revision;
use super::conflict::{Facts, conflict_pairs};
use super::decide::{Cand, Rank, effective, superseded};
use super::object::{EntryHash, Hash32};

/// `n` distinct hashes in ascending order.
fn hashes(n: u8) -> Vec<EntryHash> {
    let mut all: Vec<EntryHash> = (0..n)
        .map(|i| EntryHash::from_hash(Hash32::of(&[i])))
        .collect();
    all.sort();
    all
}

fn paths(list: &[&str]) -> Vec<String> {
    list.iter().map(ToString::to_string).collect()
}

const REPO: &str = "0123456789012345678901234567890123456789";

// ---- conflict_pairs -------------------------------------------------------------------------

#[test]
fn a_shared_path_on_different_items_is_one_pair_lower_hash_first() {
    let h = hashes(4);
    let (a, b) = (
        paths(&["src/a.rs", "src/b.rs"]),
        paths(&["src/b.rs", "src/c.rs"]),
    );
    let facts = |first: bool| {
        let one = Facts {
            entry: h[3],
            item: h[0],
            repo: REPO,
            touches: &a,
        };
        let two = Facts {
            entry: h[2],
            item: h[1],
            repo: REPO,
            touches: &b,
        };
        if first { [one, two] } else { [two, one] }
    };
    assert_eq!(conflict_pairs(&facts(true)), vec![(h[2], h[3])]);
    assert_eq!(conflict_pairs(&facts(false)), vec![(h[2], h[3])]);
}

#[test]
fn the_same_item_disjoint_paths_empty_paths_and_other_repos_make_no_pair() {
    let h = hashes(6);
    let one = paths(&["src/a.rs"]);
    let other = paths(&["src/z.rs"]);
    let none: Vec<String> = Vec::new();
    let elsewhere = "ffffffffffffffffffffffffffffffffffffffff";
    let same_item = [
        Facts {
            entry: h[0],
            item: h[4],
            repo: REPO,
            touches: &one,
        },
        Facts {
            entry: h[1],
            item: h[4],
            repo: REPO,
            touches: &one,
        },
    ];
    assert!(conflict_pairs(&same_item).is_empty());
    let disjoint = [
        Facts {
            entry: h[0],
            item: h[4],
            repo: REPO,
            touches: &one,
        },
        Facts {
            entry: h[1],
            item: h[5],
            repo: REPO,
            touches: &other,
        },
    ];
    assert!(conflict_pairs(&disjoint).is_empty());
    let empty = [
        Facts {
            entry: h[0],
            item: h[4],
            repo: REPO,
            touches: &none,
        },
        Facts {
            entry: h[1],
            item: h[5],
            repo: REPO,
            touches: &none,
        },
    ];
    assert!(conflict_pairs(&empty).is_empty());
    let repos = [
        Facts {
            entry: h[0],
            item: h[4],
            repo: REPO,
            touches: &one,
        },
        Facts {
            entry: h[1],
            item: h[5],
            repo: elsewhere,
            touches: &one,
        },
    ];
    assert!(conflict_pairs(&repos).is_empty());
    let no_repo = [
        Facts {
            entry: h[0],
            item: h[4],
            repo: "",
            touches: &one,
        },
        Facts {
            entry: h[1],
            item: h[5],
            repo: "",
            touches: &one,
        },
    ];
    assert!(conflict_pairs(&no_repo).is_empty());
}

#[test]
fn three_contributions_on_one_path_pair_each_two_once() {
    let h = hashes(6);
    let one = paths(&["README.md"]);
    let live = [
        Facts {
            entry: h[2],
            item: h[3],
            repo: REPO,
            touches: &one,
        },
        Facts {
            entry: h[0],
            item: h[4],
            repo: REPO,
            touches: &one,
        },
        Facts {
            entry: h[1],
            item: h[5],
            repo: REPO,
            touches: &one,
        },
    ];
    assert_eq!(
        conflict_pairs(&live),
        vec![(h[0], h[1]), (h[0], h[2]), (h[1], h[2])]
    );
}

// ---- effective / superseded -----------------------------------------------------------------

/// `precedes` over an explicit list of `(earlier, later)` facts, closed by the caller.
fn order(edges: Vec<(EntryHash, EntryHash)>) -> impl Fn(&EntryHash, &EntryHash) -> bool {
    move |a, b| edges.iter().any(|(x, y)| x == a && y == b)
}

#[test]
fn the_creator_beats_a_co_operator_whatever_the_hashes_and_the_order() {
    let h = hashes(2);
    let none = order(Vec::new());
    for cands in [
        [
            Cand {
                entry: h[0],
                rank: Rank::CoOperator,
            },
            Cand {
                entry: h[1],
                rank: Rank::Creator,
            },
        ],
        [
            Cand {
                entry: h[1],
                rank: Rank::Creator,
            },
            Cand {
                entry: h[0],
                rank: Rank::CoOperator,
            },
        ],
    ] {
        assert_eq!(effective(&cands, &none), Some(h[1]));
        assert_eq!(superseded(&cands, &none), vec![(h[0], h[1])]);
    }
}

#[test]
fn co_operators_resolve_to_the_lowest_hash_in_either_arrival_order() {
    let h = hashes(3);
    let none = order(Vec::new());
    let cands: Vec<Cand> = h
        .iter()
        .map(|entry| Cand {
            entry: *entry,
            rank: Rank::CoOperator,
        })
        .collect();
    let mut reversed = cands.clone();
    reversed.reverse();
    assert_eq!(effective(&cands, &none), Some(h[0]));
    assert_eq!(effective(&reversed, &none), Some(h[0]));
    assert_eq!(
        superseded(&reversed, &none),
        vec![(h[1], h[0]), (h[2], h[0])]
    );
}

#[test]
fn a_decision_that_saw_an_earlier_one_is_void_even_from_the_creator() {
    let h = hashes(2);
    // The co-operator's decision h[1] is in the past of the creator's h[0]: the creator saw it
    // and decided over it, so it is void and the first one stands.
    let precedes = order(vec![(h[1], h[0])]);
    let cands = [
        Cand {
            entry: h[0],
            rank: Rank::Creator,
        },
        Cand {
            entry: h[1],
            rank: Rank::CoOperator,
        },
    ];
    assert_eq!(effective(&cands, &precedes), Some(h[1]));
    assert_eq!(superseded(&cands, &precedes), vec![(h[0], h[1])]);
}

#[test]
fn nothing_decided_and_a_lone_decision() {
    let h = hashes(1);
    let none = order(Vec::new());
    assert_eq!(effective(&[], &none), None);
    assert!(superseded(&[], &none).is_empty());
    let lone = [Cand {
        entry: h[0],
        rank: Rank::CoOperator,
    }];
    assert_eq!(effective(&lone, &none), Some(h[0]));
    assert!(superseded(&lone, &none).is_empty());
}

// ---- latest_revision ------------------------------------------------------------------------

#[test]
fn the_highest_revision_is_latest_and_a_tie_takes_the_lowest_hash() {
    let h = hashes(3);
    assert_eq!(latest_revision(&[]), None);
    assert_eq!(
        latest_revision(&[(h[2], 1), (h[0], 3), (h[1], 2)]),
        Some(h[0])
    );
    assert_eq!(
        latest_revision(&[(h[0], 1), (h[2], 2), (h[1], 2)]),
        Some(h[1])
    );
    assert_eq!(latest_revision(&[(h[1], 2), (h[2], 2)]), Some(h[1]));
}

#[test]
fn the_capped_pairs_are_the_lowest_ones_and_the_rest_is_counted() {
    let h = hashes(6);
    let one = vec!["a.rs".to_owned()];
    let live: Vec<Facts<'_>> = (0..6)
        .map(|index| Facts {
            entry: h[index],
            item: h[index],
            repo: REPO,
            touches: &one,
        })
        .collect();
    let all = conflict_pairs(&live);
    assert_eq!(all.len(), 15);
    let capped = super::conflict::conflict_pairs_capped(&live, 4, |_, _| false);
    assert_eq!(capped.pairs, all[..4].to_vec());
    assert_eq!(capped.more, 11);
    let mut reversed = live.clone();
    reversed.reverse();
    assert_eq!(
        super::conflict::conflict_pairs_capped(&reversed, 4, |_, _| false),
        capped
    );
    let skipped = super::conflict::conflict_pairs_capped(&live, 100, |a, b| (*a, *b) == all[0]);
    assert_eq!(skipped.pairs, all[1..].to_vec());
}
