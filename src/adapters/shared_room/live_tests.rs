use std::sync::Arc;

use super::super::object::{Hash32, RoomId};
use super::super::tests::signer;
use super::*;

fn member(seed: u8) -> PeerId {
    signer(seed).identity().peer_id.clone()
}

fn room(label: &[u8]) -> RoomId {
    RoomId::from_hash(Hash32::of(label))
}

#[test]
fn a_gate_is_closed_until_opened_and_is_kept_per_room_and_member() {
    let gate = LiveGate::default();
    let (one, two) = (room(b"one"), room(b"two"));
    let (kira, joon) = (member(1), member(3));
    assert!(
        !gate.is_open(&one, &kira),
        "a member nobody has talked to is closed"
    );

    gate.open(&one, &kira);
    assert!(gate.is_open(&one, &kira));
    assert!(
        !gate.is_open(&one, &joon),
        "another member of the room stays closed"
    );
    assert!(!gate.is_open(&two, &kira), "another room stays closed");

    gate.close(&one, &kira);
    assert!(!gate.is_open(&one, &kira));
}

#[test]
fn a_start_closes_every_gate() {
    let gate = LiveGate::default();
    let (one, two) = (room(b"one"), room(b"two"));
    gate.open(&one, &member(1));
    gate.open(&two, &member(3));
    gate.close_all();
    assert!(!gate.is_open(&one, &member(1)));
    assert!(!gate.is_open(&two, &member(3)));
}

struct Silent;

impl NamedSink for Silent {
    fn named(&self, _room: &RoomId, _naming: &EntryHash, _author: &PeerId) {}
}

#[test]
fn a_sink_is_bound_once() {
    let data = tempfile::tempdir().expect("temp dir");
    let host = RoomHost::new(
        data.path().to_path_buf(),
        Arc::new(arc_swap::ArcSwap::from_pointee(
            crate::domain::models::AppConfig::default(),
        )),
        Arc::new(crate::domain::clock::MockClock::at_wall_ms(1_000)),
        Arc::new(|_| true),
    );
    assert!(!host.listening());
    assert!(host.bind_named_sink(Arc::new(Silent)));
    assert!(host.listening());
    assert!(
        !host.bind_named_sink(Arc::new(Silent)),
        "the second binding is refused"
    );
}
