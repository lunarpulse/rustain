//! Tests of the four bodies of profile 5: each bound refuses, and a valid body round-trips.

use serde_json::{Value, json};

use super::object::{EntryHash, Hash32, ObjectError};
use super::object_decide::{
    BundleAcceptBody, BundleBody, BundleRef, DecisionBody, MAX_BUNDLE_REFS, MAX_OWN_WORDS_BYTES,
    Outcome, SendBackBody, Target,
};
use super::profile::MAX_ENTRY_BYTES;

fn hashes(n: usize) -> Vec<EntryHash> {
    let mut all: Vec<EntryHash> = (0..n)
        .map(|i| EntryHash::from_hash(Hash32::of(&i.to_le_bytes())))
        .collect();
    all.sort();
    all
}

fn refs(n: usize) -> Vec<BundleRef> {
    let h = hashes(2 * n);
    (0..n)
        .map(|i| BundleRef {
            item: h[i],
            contribution: h[n + i],
        })
        .collect()
}

fn bundle(lineage: Option<EntryHash>, revision: u32, refs: Vec<BundleRef>) -> Value {
    BundleBody {
        lineage,
        revision,
        refs,
    }
    .to_value()
    .expect("write")
}

#[test]
fn a_bundle_round_trips_and_keeps_its_lineage_rule() {
    let h = hashes(1);
    let first = BundleBody {
        lineage: None,
        revision: 1,
        refs: refs(3),
    };
    assert_eq!(
        BundleBody::from_value(&first.to_value().expect("write")),
        Ok(first)
    );
    let second = BundleBody {
        lineage: Some(h[0]),
        revision: 2,
        refs: refs(3),
    };
    assert_eq!(
        BundleBody::from_value(&second.to_value().expect("write")),
        Ok(second)
    );

    for bad in [
        bundle(Some(h[0]), 1, refs(1)),
        bundle(None, 2, refs(1)),
        bundle(None, 0, refs(1)),
    ] {
        assert!(BundleBody::from_value(&bad).is_err(), "{bad}");
    }
}

#[test]
fn a_bundle_has_at_most_sixteen_refs_ascending_by_item() {
    assert!(BundleBody::from_value(&bundle(None, 1, refs(MAX_BUNDLE_REFS))).is_ok());
    assert!(BundleBody::from_value(&bundle(None, 1, refs(MAX_BUNDLE_REFS + 1))).is_err());
    let mut list = refs(3);
    list.swap(0, 2);
    assert!(BundleBody::from_value(&bundle(None, 1, list)).is_err());
    let mut twice = refs(2);
    twice[1].item = twice[0].item;
    assert!(BundleBody::from_value(&bundle(None, 1, twice)).is_err());
}

#[test]
fn bodies_refuse_a_field_they_do_not_define_and_a_missing_one() {
    let h = hashes(1);
    let accept = BundleAcceptBody { bundle: h[0] }.to_value().expect("write");
    assert_eq!(
        BundleAcceptBody::from_value(&accept),
        Ok(BundleAcceptBody { bundle: h[0] })
    );
    let mut extra = accept.clone();
    extra["more"] = json!(1);
    assert!(BundleAcceptBody::from_value(&extra).is_err());
    assert!(BundleAcceptBody::from_value(&json!({})).is_err());
    let mut lineage = bundle(None, 1, refs(1));
    lineage.as_object_mut().expect("object").remove("lineage");
    assert_eq!(
        BundleBody::from_value(&lineage),
        Err(ObjectError::Noncanonical)
    );
}

fn send_back(items: Vec<EntryHash>, reason: &str) -> Value {
    let h = hashes(1);
    SendBackBody {
        bundle: h[0],
        items,
        reason: reason.to_owned(),
    }
    .to_value()
    .expect("write")
}

#[test]
fn a_send_back_names_ascending_items_and_a_plain_reason() {
    let h = hashes(4);
    let good = SendBackBody {
        bundle: h[0],
        items: vec![h[1], h[2]],
        reason: "The test misses the empty case.\n\tPlease add it.".to_owned(),
    };
    assert_eq!(
        SendBackBody::from_value(&good.to_value().expect("write")),
        Ok(good)
    );

    assert!(SendBackBody::from_value(&send_back(vec![], "why")).is_err());
    assert!(SendBackBody::from_value(&send_back(vec![h[2], h[1]], "why")).is_err());
    assert!(SendBackBody::from_value(&send_back(vec![h[1], h[1]], "why")).is_err());
    assert!(SendBackBody::from_value(&send_back(vec![h[1]], "")).is_err());
    assert!(SendBackBody::from_value(&send_back(vec![h[1]], " \n\t ")).is_err());
    assert!(SendBackBody::from_value(&send_back(vec![h[1]], "a\u{1b}[31mred")).is_err());
    assert!(SendBackBody::from_value(&send_back(vec![h[1]], "a\u{202e}b")).is_err());
}

#[test]
fn a_send_back_reason_is_bound_only_by_the_entry_size() {
    let h = hashes(2);
    let long = "x".repeat(MAX_ENTRY_BYTES);
    assert!(SendBackBody::from_value(&send_back(vec![h[1]], &long)).is_ok());
    let longer = "x".repeat(MAX_ENTRY_BYTES + 1);
    assert!(SendBackBody::from_value(&send_back(vec![h[1]], &longer)).is_err());
}

fn decision(target: Target, outcome: Outcome) -> Value {
    DecisionBody { target, outcome }.to_value().expect("write")
}

#[test]
fn a_decision_round_trips_in_every_shape_it_can_take() {
    let h = hashes(3);
    for body in [
        DecisionBody {
            target: Target::Conflict { a: h[0], b: h[1] },
            outcome: Outcome::Accept { resolution: h[2] },
        },
        DecisionBody {
            target: Target::Conflict { a: h[0], b: h[1] },
            outcome: Outcome::KeepBoth,
        },
        DecisionBody {
            target: Target::Disagreement { item: h[0] },
            outcome: Outcome::Pick { position: h[1] },
        },
        DecisionBody {
            target: Target::Disagreement { item: h[0] },
            outcome: Outcome::OwnWords {
                text: "Ship the smaller one.".to_owned(),
            },
        },
    ] {
        assert_eq!(
            DecisionBody::from_value(&body.to_value().expect("write")),
            Ok(body)
        );
    }
}

#[test]
fn a_conflict_names_its_lower_hash_first_and_an_outcome_fits_its_target() {
    let h = hashes(3);
    for (a, b) in [(h[1], h[0]), (h[0], h[0])] {
        let body = decision(Target::Conflict { a, b }, Outcome::KeepBoth);
        assert!(DecisionBody::from_value(&body).is_err());
    }
    let conflict = Target::Conflict { a: h[0], b: h[1] };
    let disagreement = Target::Disagreement { item: h[0] };
    for (target, outcome) in [
        (conflict, Outcome::Pick { position: h[2] }),
        (
            conflict,
            Outcome::OwnWords {
                text: "x".to_owned(),
            },
        ),
        (disagreement, Outcome::KeepBoth),
        (disagreement, Outcome::Accept { resolution: h[2] }),
    ] {
        assert!(DecisionBody::from_value(&decision(target, outcome)).is_err());
    }
}

#[test]
fn own_words_are_counted_in_bytes_and_stay_on_one_visible_line() {
    let h = hashes(1);
    let words = |text: String| {
        decision(
            Target::Disagreement { item: h[0] },
            Outcome::OwnWords { text },
        )
    };
    assert!(DecisionBody::from_value(&words("x".repeat(MAX_OWN_WORDS_BYTES))).is_ok());
    assert!(DecisionBody::from_value(&words("x".repeat(MAX_OWN_WORDS_BYTES + 1))).is_err());
    // 80 characters of 3 bytes fill the bound exactly; 81 are 243 bytes though only 81 characters.
    assert!(DecisionBody::from_value(&words("\u{20ac}".repeat(80))).is_ok());
    assert!(DecisionBody::from_value(&words("\u{20ac}".repeat(81))).is_err());
    for bad in ["", "   ", "two\nlines", "bell\u{7}", "a\u{202e}b"] {
        assert!(
            DecisionBody::from_value(&words(bad.to_owned())).is_err(),
            "{bad:?}"
        );
    }
}
