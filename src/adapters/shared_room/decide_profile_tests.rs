//! Tests of profile 6's kinds and bodies (Story 28.4, unit D2). They drive `Profile::check` on
//! entries as a host judges them before it signs one; nothing here is a fixture of the wire.

use serde_json::{Value, json};

use super::item_tests::{contribution, contribution_body};
use super::object::{Actor, EntryHash, Hash32, ObjectError, RoomId, UnsignedEntry};
use super::object_decide::{
    BundleAcceptBody, BundleBody, BundleRef, DecisionBody, Outcome, SendBackBody, Target,
};
use super::product::Product;
use super::profile::{Kind, MAX_PAIR_RESOLVES, Profile};
use crate::domain::models::PeerId;

/// The room protocol version of the decisions profile.
const V6: u16 = 6;

const NEW_KINDS: [Kind; 4] = [
    Kind::Bundle,
    Kind::BundleAccept,
    Kind::SendBack,
    Kind::Decision,
];

fn hash(seed: u8) -> EntryHash {
    EntryHash::from_hash(Hash32::of(&[seed]))
}

/// A well-formed later entry of a member's feed at `version`.
fn entry(version: u16, actor: Actor, kind: Kind, body: Value) -> UnsignedEntry {
    let room = RoomId::from_hash(Hash32::of(b"room"));
    let author = PeerId::from_public_key(&[7u8; 32]).expect("a peer id");
    UnsignedEntry {
        v: version,
        room: Some(room),
        author,
        membership: Some(Hash32::of(b"membership")),
        seq: 3,
        prev: Some(hash(1)),
        deps: Vec::new(),
        actor,
        at_ms: 1,
        kind,
        body,
    }
}

fn wrong_actor(found: Result<(), ObjectError>) -> bool {
    matches!(found, Err(ObjectError::Invalid { field: "actor", .. }))
}

fn bundle_body() -> Value {
    BundleBody {
        lineage: None,
        revision: 1,
        refs: vec![BundleRef {
            item: hash(2),
            contribution: hash(3),
        }],
    }
    .to_value()
    .expect("bundle body encodes")
}

fn send_back_body() -> Value {
    SendBackBody {
        bundle: hash(4),
        items: vec![hash(2)],
        reason: "the test misses the empty case".to_owned(),
    }
    .to_value()
    .expect("send back body encodes")
}

fn decision_body() -> Value {
    DecisionBody {
        target: Target::Conflict {
            a: hash(5).min(hash(6)),
            b: hash(5).max(hash(6)),
        },
        outcome: Outcome::KeepBoth,
    }
    .to_value()
    .expect("decision body encodes")
}

fn accept_body() -> Value {
    BundleAcceptBody { bundle: hash(4) }
        .to_value()
        .expect("accept body encodes")
}

#[test]
fn version_six_is_version_five_and_the_four_kinds_of_decision() {
    let five = Profile::for_genesis(5).expect("version 5");
    let six = Profile::for_genesis(V6).expect("version 6");
    assert_eq!(six.version(), V6);
    assert_eq!(six.kinds().len(), five.kinds().len() + NEW_KINDS.len());
    for kind in five.kinds() {
        assert!(six.has(*kind), "{kind:?} is a kind of version 5");
    }
    for kind in NEW_KINDS {
        assert!(six.has(kind));
        assert!(!five.has(kind), "{kind:?} is not a version 5 kind");
        assert_eq!(six.kind(kind.as_str()), Some(kind));
        assert!(
            !kind.is_authority(),
            "{kind:?} is judged as a member's entry"
        );
    }
    assert_eq!(
        NEW_KINDS.map(Kind::as_str),
        ["bundle", "bundle_accept", "send_back", "decision"]
    );
    assert_eq!(
        Profile::for_genesis(9).unwrap_err(),
        ObjectError::UnsupportedVersion(9)
    );
}

#[test]
fn older_versions_are_still_advertised_beside_the_newest() {
    assert_eq!(Profile::HIGHEST_VERSION, 8);
    assert_eq!(Profile::SUPPORTED, &[1, 2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn a_bundle_comes_from_the_agent_and_the_rest_from_the_operator() {
    let six = Profile::for_genesis(V6).expect("version 6");
    assert_eq!(
        six.check(&entry(V6, Actor::Agent, Kind::Bundle, bundle_body())),
        Ok(())
    );
    assert!(wrong_actor(six.check(&entry(
        V6,
        Actor::Operator,
        Kind::Bundle,
        bundle_body()
    ))));
    for (kind, body) in [
        (Kind::BundleAccept, accept_body()),
        (Kind::SendBack, send_back_body()),
        (Kind::Decision, decision_body()),
    ] {
        assert_eq!(
            six.check(&entry(V6, Actor::Operator, kind, body.clone())),
            Ok(()),
            "{kind:?}"
        );
        assert!(
            wrong_actor(six.check(&entry(V6, Actor::Agent, kind, body))),
            "{kind:?} is written by the operator"
        );
    }
}

#[test]
fn a_body_of_a_new_kind_is_judged_by_its_own_bounds() {
    let six = Profile::for_genesis(V6).expect("version 6");
    let mut stray = bundle_body();
    stray["extra"] = json!(1);
    assert!(
        six.check(&entry(V6, Actor::Agent, Kind::Bundle, stray))
            .is_err()
    );
    let mut empty_reason = send_back_body();
    empty_reason["reason"] = json!("");
    assert!(
        six.check(&entry(V6, Actor::Operator, Kind::SendBack, empty_reason))
            .is_err()
    );
    let unordered = DecisionBody {
        target: Target::Conflict {
            a: hash(5).max(hash(6)),
            b: hash(5).min(hash(6)),
        },
        outcome: Outcome::KeepBoth,
    }
    .to_value()
    .expect("encodes");
    assert!(
        six.check(&entry(V6, Actor::Operator, Kind::Decision, unordered))
            .is_err()
    );
}

#[test]
fn a_contribution_resolves_at_most_a_pair_in_six_and_nothing_in_five() {
    let item = super::item_tests::World5::new().base[1].clone();
    let mut marker = contribution(&item, Product::Patch, "fix", None);
    let mut pair = vec![hash(8), hash(9)];
    pair.sort();
    marker.resolves = pair;
    let body = contribution_body(&marker);

    let six = Profile::for_genesis(V6).expect("version 6");
    assert_eq!(
        six.check(&entry(V6, Actor::Agent, Kind::Contribution, body.clone())),
        Ok(())
    );
    let five = Profile::for_genesis(5).expect("version 5");
    assert!(
        five.check(&entry(5, Actor::Agent, Kind::Contribution, body))
            .is_err(),
        "a profile without decisions resolves nothing"
    );

    let mut three: Vec<EntryHash> = (10..10 + u8::try_from(MAX_PAIR_RESOLVES + 1).unwrap_or(3))
        .map(hash)
        .collect();
    three.sort();
    marker.resolves = three;
    assert!(
        six.check(&entry(
            V6,
            Actor::Agent,
            Kind::Contribution,
            contribution_body(&marker)
        ))
        .is_err(),
        "more than the pair of a conflict"
    );
    marker.resolves = vec![hash(8)];
    assert_eq!(
        six.check(&entry(
            V6,
            Actor::Agent,
            Kind::Contribution,
            contribution_body(&marker)
        )),
        Ok(())
    );
}

#[test]
fn an_older_profile_does_not_know_the_new_kinds() {
    for version in 1..=5 {
        let profile = Profile::for_genesis(version).expect("served");
        for kind in NEW_KINDS {
            assert!(!profile.has(kind), "v{version} has {kind:?}");
            assert_eq!(
                profile.check(&entry(version, Actor::Operator, kind, json!({}))),
                Err(ObjectError::UnknownKind)
            );
        }
    }
}
