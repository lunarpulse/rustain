//! Tests of presence: what a sighting and a failure make of a member's reach, the band each
//! role shows, and that a room of a profile with no co-operators shows none of it. The record
//! and the fold are built here only to prove they read nothing of presence.

use std::time::{Duration, Instant};

use super::super::fold::fold;
use super::super::object::Hash32;
use super::super::tests::{Scene, set_of, signer};
use super::*;

fn room() -> RoomId {
    RoomId::from_hash(Hash32::of(b"room"))
}

fn peer(seed: u8) -> PeerId {
    signer(seed).identity().peer_id.clone()
}

#[test]
fn a_member_is_unknown_until_seen_and_unreachable_only_after_two_failures_in_a_row() {
    let presence = Presence::new();
    let start = Instant::now();
    let (room, mina) = (room(), peer(2));
    assert_eq!(presence.reach(&room, &mina, start), Reach::Unknown);

    // Two failures are two failures, seen before or not.
    presence.failed(&room, &mina, start);
    presence.failed(&room, &mina, start + Duration::from_secs(30));
    assert_eq!(
        presence.reach(&room, &mina, start + Duration::from_secs(40)),
        Reach::Unreachable {
            for_: Duration::from_secs(40)
        },
        "the run began at the first failure"
    );

    presence.heard(&room, &mina, start + Duration::from_secs(41));
    assert_eq!(
        presence.reach(&room, &mina, start + Duration::from_secs(42)),
        Reach::Reachable
    );
    // One lost frame after a sighting flips nothing; the second does.
    presence.failed(&room, &mina, start + Duration::from_secs(50));
    assert_eq!(
        presence.reach(&room, &mina, start + Duration::from_secs(51)),
        Reach::Reachable
    );
    presence.failed(&room, &mina, start + Duration::from_secs(80));
    assert_eq!(
        presence.reach(&room, &mina, start + Duration::from_secs(90)),
        Reach::Unreachable {
            for_: Duration::from_secs(40)
        }
    );
}

#[test]
fn a_sighting_ends_a_run_of_failures_and_each_member_and_room_is_its_own() {
    let presence = Presence::new();
    let now = Instant::now();
    let (one, two) = (room(), RoomId::from_hash(Hash32::of(b"other room")));
    let (mina, joon) = (peer(2), peer(3));
    presence.failed(&one, &mina, now);
    presence.failed(&one, &mina, now);
    assert!(matches!(
        presence.reach(&one, &mina, now),
        Reach::Unreachable { .. }
    ));
    assert_eq!(presence.reach(&one, &joon, now), Reach::Unknown);
    assert_eq!(presence.reach(&two, &mina, now), Reach::Unknown);

    presence.heard(&one, &mina, now);
    assert_eq!(presence.reach(&one, &mina, now), Reach::Reachable);
    assert_eq!(presence.last_heard(&one, &mina), Some(now));

    presence.clear();
    assert_eq!(
        presence.reach(&one, &mina, now),
        Reach::Unknown,
        "a restart, or rooms off, forgets"
    );
}

#[test]
fn the_band_follows_who_is_there() {
    use Role::{CoOperator, Creator, Member};
    use Standing::{Acting, Normal, Unattended};
    // The creator itself, whatever it sees.
    assert_eq!(standing_for(Creator, true, true), Normal);
    assert_eq!(standing_for(Creator, false, false), Normal);
    // Nobody is away: nothing to show.
    assert_eq!(standing_for(CoOperator, false, false), Normal);
    assert_eq!(standing_for(Member, false, false), Normal);
    // The creator is away: a co-operator acts for the room; a member sees it acting while a
    // co-operator is there, and unattended when none is.
    assert_eq!(standing_for(CoOperator, true, false), Acting);
    assert_eq!(standing_for(Member, true, true), Acting);
    assert_eq!(standing_for(Member, true, false), Unattended);
}

/// A room of the first profile has no co-operators: presence changes none of its screens,
/// however long its creator is gone, and the fold of the same record is the same either way.
#[test]
fn a_room_of_the_first_profile_shows_no_band_and_the_fold_never_reads_presence() {
    let mut scene = Scene::new();
    let (invite, join) = scene.admit(&signer(2), "Mina");
    let set = set_of(&scene.genesis, &[&invite, &join]);
    let projection = fold(&set, Profile::for_genesis(1).expect("version 1"));
    assert!(!has_attendance(projection.version()));

    let presence = Presence::new();
    let start = Instant::now();
    let kira = projection.creator().clone();
    for at in 0..4 {
        presence.failed(projection.room(), &kira, start + Duration::from_secs(at));
    }
    let later = start + Duration::from_secs(3_600);
    assert_eq!(
        standing(&projection, &peer(2), &presence, later),
        Standing::Normal
    );
    assert!(unreachable_members(&projection, &peer(2), &presence, later).is_empty());
    assert!(authority_holders(&projection, &peer(2)).is_empty());

    let again = fold(&set, Profile::for_genesis(1).expect("version 1"));
    assert_eq!(projection, again);
}
