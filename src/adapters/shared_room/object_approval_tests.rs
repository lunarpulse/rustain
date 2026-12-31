//! Tests of the four bodies of profile 7 and of the profile's rules for them: each bound
//! refuses, a valid body round-trips, and only the right actor may write each kind.

use serde_json::{Value, json};

use super::object::{Actor, EntryHash, Hash32, ObjectError, UnsignedEntry};
use super::object_approval::{
    ApprovalClearBody, ApprovalWaitBody, FallbackAppliedBody, FallbackOutcome,
    FallbackPermissionBody, MAX_WAIT_ID_BYTES, WaitClass,
};
use super::profile::{Kind, Profile};
use super::tests::signer;

fn hash(n: u8) -> EntryHash {
    EntryHash::from_hash(Hash32::of(&[n]))
}

#[test]
fn each_body_round_trips_in_its_canonical_form() {
    let permission = FallbackPermissionBody { on: true };
    assert_eq!(
        FallbackPermissionBody::from_value(&permission.to_value().expect("writes")),
        Ok(permission)
    );
    let wait = ApprovalWaitBody {
        id: "call_9f2".to_owned(),
        class: WaitClass::Consent,
    };
    assert_eq!(
        wait.to_value().expect("writes"),
        json!({"id": "call_9f2", "class": "consent"})
    );
    assert_eq!(
        ApprovalWaitBody::from_value(&wait.to_value().expect("writes")),
        Ok(wait)
    );
    let clear = ApprovalClearBody { wait: hash(1) };
    assert_eq!(
        ApprovalClearBody::from_value(&clear.to_value().expect("writes")),
        Ok(clear)
    );
    let applied = FallbackAppliedBody {
        wait: hash(1),
        creator: signer(1).identity().peer_id.clone(),
        outcome: FallbackOutcome::AllowOnce,
        authority: None,
    };
    let written = applied.to_value().expect("writes");
    assert_eq!(written["outcome"], json!("allow_once"));
    assert_eq!(FallbackAppliedBody::from_value(&written), Ok(applied));
}

#[test]
fn a_wait_id_is_one_visible_line_within_its_bound() {
    let wait = |id: &str| json!({"id": id, "class": "ordinary"});
    assert!(ApprovalWaitBody::from_value(&wait("ok")).is_ok());
    assert!(ApprovalWaitBody::from_value(&wait(&"x".repeat(MAX_WAIT_ID_BYTES))).is_ok());
    for refused in [
        String::new(),
        "   ".to_owned(),
        "a\nb".to_owned(),
        "x".repeat(MAX_WAIT_ID_BYTES + 1),
        "a\u{202e}b".to_owned(),
    ] {
        assert!(
            ApprovalWaitBody::from_value(&wait(&refused)).is_err(),
            "{refused:?}"
        );
    }
}

#[test]
fn a_body_with_another_field_or_class_or_spelling_is_refused() {
    assert!(FallbackPermissionBody::from_value(&json!({"on": true, "why": "x"})).is_err());
    assert!(FallbackPermissionBody::from_value(&json!({"on": "yes"})).is_err());
    assert!(ApprovalWaitBody::from_value(&json!({"id": "a", "class": "other"})).is_err());
    assert!(ApprovalWaitBody::from_value(&json!({"id": "a"})).is_err());
    assert!(ApprovalClearBody::from_value(&json!({"wait": "not a hash"})).is_err());
    let applied = |outcome: Value| {
        json!({
            "wait": hash(1),
            "creator": signer(1).identity().peer_id.clone(),
            "outcome": outcome
        })
    };
    assert!(FallbackAppliedBody::from_value(&applied(json!("allow_once"))).is_ok());
    assert!(FallbackAppliedBody::from_value(&applied(json!("allow_always"))).is_err());
}

fn entry(actor: Actor, kind: Kind, body: Value) -> UnsignedEntry {
    let creator = signer(1);
    UnsignedEntry {
        v: 7,
        room: Some(super::object::RoomId::from_hash(Hash32::of(b"room"))),
        author: creator.identity().peer_id.clone(),
        membership: Some(Hash32::of(b"member")),
        seq: 1,
        prev: Some(hash(2)),
        deps: Vec::new(),
        actor,
        at_ms: 5,
        kind,
        body,
    }
}

#[test]
fn profile_seven_adds_exactly_four_kinds_to_profile_six_and_nothing_else_has_them() {
    let six = Profile::for_genesis(6).expect("version 6");
    let seven = Profile::for_genesis(7).expect("version 7");
    let new = [
        Kind::FallbackPermission,
        Kind::ApprovalWait,
        Kind::ApprovalClear,
        Kind::FallbackApplied,
    ];
    for kind in six.kinds() {
        assert!(seven.has(*kind), "{kind:?} stays");
    }
    for kind in new {
        assert!(seven.has(kind));
        assert!(!six.has(kind), "{kind:?} is not a version 6 kind");
        assert_eq!(seven.kind(kind.as_str()), Some(kind));
        assert!(
            !kind.is_authority(),
            "{kind:?} is judged as a member's entry"
        );
    }
    assert_eq!(
        new.map(Kind::as_str),
        [
            "fallback_permission",
            "approval_wait",
            "approval_clear",
            "fallback_applied"
        ]
    );
    assert_eq!(seven.kinds().len(), six.kinds().len() + 4);
    assert_eq!(
        Profile::for_genesis(9).unwrap_err(),
        ObjectError::UnsupportedVersion(9)
    );
}

#[test]
fn the_permission_is_the_operators_and_the_rest_are_the_hosts() {
    let seven = Profile::for_genesis(7).expect("version 7");
    let permission = FallbackPermissionBody { on: true }
        .to_value()
        .expect("writes");
    let wait = ApprovalWaitBody {
        id: "a".to_owned(),
        class: WaitClass::Ordinary,
    }
    .to_value()
    .expect("writes");
    let clear = ApprovalClearBody { wait: hash(1) }
        .to_value()
        .expect("writes");
    let applied = FallbackAppliedBody {
        wait: hash(1),
        creator: signer(1).identity().peer_id.clone(),
        outcome: FallbackOutcome::Deny,
        authority: None,
    }
    .to_value()
    .expect("writes");
    assert!(
        seven
            .check(&entry(
                Actor::Operator,
                Kind::FallbackPermission,
                permission.clone()
            ))
            .is_ok()
    );
    assert!(
        seven
            .check(&entry(Actor::Agent, Kind::FallbackPermission, permission))
            .is_err(),
        "an agent never turns the fallback on"
    );
    for (kind, body) in [
        (Kind::ApprovalWait, wait),
        (Kind::ApprovalClear, clear),
        (Kind::FallbackApplied, applied),
    ] {
        assert!(
            seven
                .check(&entry(Actor::Agent, kind, body.clone()))
                .is_ok(),
            "{kind:?}"
        );
        assert!(
            seven.check(&entry(Actor::Operator, kind, body)).is_err(),
            "{kind:?} is attested by the host"
        );
    }
}
