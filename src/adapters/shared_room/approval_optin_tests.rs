//! Tests of the host's own fallback switch (Story 28.5, unit F4): off by default, kept beside
//! the binding, and never carried into another membership.

use super::fold_approval_tests::World7;
use super::object::EntryHash;
use super::store::RoomStore;

fn local_json(dir: &std::path::Path, room: &super::object::RoomId) -> String {
    std::fs::read_to_string(
        dir.join("shared-rooms")
            .join(room.to_hex())
            .join("local.json"),
    )
    .expect("local.json reads")
}

#[test]
fn the_switch_is_off_until_set_and_survives_a_reopen() {
    let w = World7::new();
    let dir = tempfile::tempdir().expect("dir");
    let room = RoomStore::create(dir.path(), "session-kira", &w.genesis).expect("room creates");
    let mut store = RoomStore::open_verified(dir.path(), &room).expect("opens");
    assert!(!store.fallback_local(), "a room starts off");
    assert!(
        !local_json(dir.path(), &room).contains("fallback"),
        "an off switch leaves the file as it always was"
    );

    store.set_fallback_local(true).expect("written");
    assert!(store.fallback_local());
    let reopened = RoomStore::open_verified(dir.path(), &room).expect("reopens");
    assert!(reopened.fallback_local(), "it is kept with the binding");
    assert_eq!(reopened.session(), "session-kira");

    let mut again = reopened;
    again.set_fallback_local(false).expect("written");
    let last = RoomStore::open_verified(dir.path(), &room).expect("reopens");
    assert!(!last.fallback_local());
}

#[test]
fn a_rebind_or_release_starts_the_next_membership_off() {
    let w = World7::new();
    let dir = tempfile::tempdir().expect("dir");
    let room = RoomStore::create(dir.path(), "session-kira", &w.genesis).expect("room creates");
    let mut store = RoomStore::open_verified(dir.path(), &room).expect("opens");
    store.set_fallback_local(true).expect("written");
    drop(store);

    let invite = EntryHash::from_hash(super::object::Hash32::of(b"an invite"));
    RoomStore::rebind(dir.path(), &room, "session-other", &invite).expect("rebinds");
    let rebound = RoomStore::open_verified(dir.path(), &room).expect("opens");
    assert_eq!(rebound.session(), "session-other");
    assert!(!rebound.fallback_local(), "no implicit enable on a rebind");
    drop(rebound);

    let mut again = RoomStore::open_verified(dir.path(), &room).expect("opens");
    again.set_fallback_local(true).expect("written");
    drop(again);
    RoomStore::release(dir.path(), &room, "session-other").expect("releases");
    let released = RoomStore::open_verified(dir.path(), &room).expect("opens");
    assert!(!released.fallback_local(), "nor on a release");
}
