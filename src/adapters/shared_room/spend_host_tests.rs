//! The host's own allowance through a real host over a room of version 8 (Story 28.6, units 2
//! and 3): the account of a session, the signed report after a settlement, the restart that
//! charges what a crash left, and the own limit.

use std::path::Path;
use std::sync::Arc;

use arc_swap::ArcSwap;

use super::object::{Budget, RoomId};
use super::object_spend::Dimension;
use super::spend_journal::SpendError;
use super::{NewRoom, RoomAction, RoomHost};
use crate::domain::clock::MockClock;
use crate::domain::models::AppConfig;
use crate::domain::models::conversation_delivery::WriterLease;

const SESSION: &str = "session-kira";

fn store_identity(data: &Path) {
    use ed25519_dalek::pkcs8::EncodePrivateKey as _;
    use std::os::unix::fs::PermissionsExt as _;
    let der = ed25519_dalek::SigningKey::from_bytes(&[1; 32])
        .to_pkcs8_der()
        .expect("the key encodes");
    let path = data.join("peer-identity.pkcs8.der");
    std::fs::write(&path, der.as_bytes()).expect("the key is stored");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("the key is private");
}

fn host_over(data: &Path) -> Arc<RoomHost> {
    let mut config = AppConfig::default();
    config.rooms.enabled = true;
    config.rooms.operator = Some("Kira".to_owned());
    Arc::new(RoomHost::new(
        data.to_path_buf(),
        Arc::new(ArcSwap::from_pointee(config)),
        Arc::new(MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    ))
}

fn tokens(count: u64) -> Budget {
    Budget {
        tokens: Some(count),
        cost_micros: None,
    }
}

/// A host with a room of `version` bound to [`SESSION`]; the own limit is 5 000 tokens.
fn rig(version: u16) -> (tempfile::TempDir, Arc<RoomHost>) {
    let data = tempfile::tempdir().expect("temp dir");
    store_identity(data.path());
    let host = host_over(data.path());
    host.create_at(
        &WriterLease::authenticated(1),
        NewRoom {
            session: SESSION.to_owned(),
            name: "Spend room".to_owned(),
            topic: "keep count".to_owned(),
            budget: tokens(100_000),
            own_limit: tokens(5_000),
        },
        version,
    )
    .expect("the room is made");
    (data, host)
}

fn entries(host: &RoomHost, room: &RoomId) -> usize {
    host.read_room(room, |store| store.set().len())
        .expect("the room reads")
}

#[test]
fn a_room_that_does_not_count_spend_has_no_account() {
    let (_data, host) = rig(7);
    assert!(host.room_gate(SESSION).expect("reads").is_none());
    assert!(host.room_gate("another-session").expect("reads").is_none());
}

#[test]
fn a_settlement_is_reported_to_the_room_once_and_the_limit_it_meets_is_attested_once() {
    let (_data, host) = rig(8);
    let gate = host
        .room_gate(SESSION)
        .expect("reads")
        .expect("a metered room");
    gate.account
        .reserve("p", "m", 5_000, 0)
        .expect("fits the own limit")
        .settle(None)
        .expect("settles");
    host.publish_spend(&gate.room, &gate.account)
        .expect("published");
    let seen = entries(&host, &gate.room);
    let (tokens_seen, cost_seen, reaches) = host
        .read_room(&gate.room, |store| {
            let spend = store.projected().room_spend();
            let report = spend.reports().first().cloned().expect("a report");
            (report.tokens, report.cost_micros, spend.reaches().len())
        })
        .expect("reads");
    assert_eq!((tokens_seen, cost_seen, reaches), (5_000, None, 1));
    host.publish_spend(&gate.room, &gate.account)
        .expect("nothing to publish");
    assert_eq!(
        entries(&host, &gate.room),
        seen,
        "no second report, no second attestation"
    );
    assert!(gate.account.unpublished().is_none());
}

#[test]
fn a_crash_after_admission_is_charged_once_reported_and_not_charged_again() {
    let (data, host) = rig(8);
    let room = {
        let gate = host.room_gate(SESSION).expect("reads").expect("metered");
        let lost = gate.account.reserve("p", "m", 300, 100).expect("fits");
        // The process dies after the endpoint took the request.
        std::mem::forget(lost);
        gate.room
    };
    drop(host);
    let restarted = host_over(data.path());
    let gate = restarted
        .room_gate(SESSION)
        .expect("reads")
        .expect("metered");
    assert_eq!(gate.account.reading().settled.tokens, 400);
    let report = restarted
        .read_room(&room, |store| {
            store.projected().room_spend().reports().first().cloned()
        })
        .expect("reads")
        .expect("the signed total caught up before any new dispatch");
    assert_eq!(report.tokens, 400);
    let seen = entries(&restarted, &room);
    drop(gate);
    drop(restarted);
    let again = host_over(data.path());
    let gate = again.room_gate(SESSION).expect("reads").expect("metered");
    assert_eq!(gate.account.reading().settled.tokens, 400, "charged once");
    assert_eq!(entries(&again, &room), seen, "reported once");
}

#[test]
fn the_own_limit_changes_for_the_next_request_and_keeps_what_was_spent() {
    let (_data, host) = rig(8);
    let gate = host.room_gate(SESSION).expect("reads").expect("metered");
    gate.account
        .reserve("p", "m", 1_000, 0)
        .expect("fits")
        .settle(None)
        .expect("settles");
    host.apply(
        &WriterLease::authenticated(1),
        SESSION,
        RoomAction::SetOwnLimit {
            room: gate.room,
            limit: tokens(1_200),
        },
    )
    .expect("the operator lowers it");
    assert_eq!(
        gate.account.reserve("p", "m", 201, 0).err(),
        Some(SpendError::Over {
            dimension: Dimension::Tokens
        })
    );
    assert_eq!(gate.account.reading().settled.tokens, 1_000);
    let limit = host
        .read_room(&gate.room, |store| {
            let spend = store.projected().room_spend();
            spend.limits().first().cloned().expect("a limit")
        })
        .expect("reads");
    assert_eq!(limit.limit.tokens, Some(1_200));
    assert!(limit.entry.is_some(), "signed, so every member sees it");
    host.apply(
        &WriterLease::authenticated(1),
        SESSION,
        RoomAction::SetOwnLimit {
            room: gate.room,
            limit: tokens(0),
        },
    )
    .expect_err("a zero limit is refused");
}

#[test]
fn a_room_below_version_eight_refuses_an_own_limit_entry() {
    let (_data, host) = rig(7);
    let room = host
        .view_for(SESSION, super::view::ViewAudience::Writer)
        .expect("reads")
        .room;
    assert!(
        host.apply(
            &WriterLease::authenticated(1),
            SESSION,
            RoomAction::SetOwnLimit {
                room,
                limit: tokens(10),
            },
        )
        .is_err()
    );
}

#[test]
fn a_session_in_no_room_passes_the_gate_on_a_host_with_no_identity() {
    // A daemon that never made a room has no identity key; a plain session must still reach
    // its provider.
    let data = tempfile::tempdir().expect("temp dir");
    let host = host_over(data.path());
    assert!(
        host.room_gate("a-plain-session")
            .expect("not an error")
            .is_none()
    );
}

#[test]
fn a_room_that_cannot_be_read_stops_only_the_session_that_may_be_bound_to_it() {
    use std::os::unix::fs::PermissionsExt as _;
    let (data, host) = rig(8);
    host.create_at(
        &WriterLease::authenticated(1),
        NewRoom {
            session: "session-other".to_owned(),
            name: "Other room".to_owned(),
            topic: "elsewhere".to_owned(),
            budget: tokens(100_000),
            own_limit: tokens(5_000),
        },
        8,
    )
    .expect("the second room is made");
    // A host that has read both bindings once (a restart with a damaged room reads none).
    let host = host_over(data.path());
    assert!(host.room_gate("a-plain-session").expect("reads").is_none());
    let rooms = data.path().join("shared-rooms");
    let broken = std::fs::read_dir(&rooms)
        .expect("lists")
        .map(|entry| entry.expect("entry").path())
        .find(|path| {
            std::fs::read_to_string(path.join("local.json"))
                .is_ok_and(|text| text.contains("session-other"))
        })
        .expect("the room of the other session");
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o000))
        .expect("the room directory is made unreadable");
    let plain = host.room_gate("a-plain-session");
    let bound = host.room_gate("session-other");
    let own = host.room_gate(SESSION);
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o700))
        .expect("the room directory is made readable again");
    assert!(
        plain
            .expect("an unrelated session is not stopped")
            .is_none(),
        "a session no room names stays outside"
    );
    assert!(
        own.expect("a session of a readable room is not stopped")
            .is_some(),
        "its room is metered as before"
    );
    assert!(
        bound.is_err(),
        "the session that may be bound to the unreadable room fails closed"
    );
}
