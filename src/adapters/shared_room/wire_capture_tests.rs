//! The bytes of the five entries version 2 adds, pinned (Story 28.2, U9).
//!
//! Version 1's bytes are pinned by the vectors of `tests.rs`. Here a room of version 2 is
//! built from fixed keys (signing is deterministic), and the canonical bytes of a chat that
//! names a member, the agent's answer, a mediator change, a summary, a close proposal and a
//! wake entry are compared with `tests/fixtures/room_wire/talk-v2/`. A fixture that is missing or
//! differs fails the test; `scripts/capture-room-wire.sh` rewrites them from this build.

use std::path::PathBuf;

use super::fold::EntryStatus;
use super::object::{Actor, VerifiedEntry, WakeClass};
use super::profile::Kind;
use super::talk_tests::{Trio, mediator_body, proposal_body, summary_body};

/// The directory the capture script names, or the fixtures themselves.
fn dir() -> PathBuf {
    std::env::var_os("RUSTAIN_WRITE_ROOM_WIRE").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/room_wire/talk-v2"),
        PathBuf::from,
    )
}

/// Compare `entry`'s bytes with the fixture `name`, or write the fixture when the capture
/// script asks for it.
fn pinned(name: &str, entry: &VerifiedEntry) {
    let path = dir().join(format!("{name}.json"));
    if std::env::var_os("RUSTAIN_WRITE_ROOM_WIRE").is_some() {
        std::fs::create_dir_all(dir()).expect("the fixture directory");
        std::fs::write(&path, entry.bytes()).expect("the fixture is written");
    }
    let held = std::fs::read(&path).unwrap_or_else(|_| {
        panic!(
            "{} is missing; run scripts/capture-room-wire.sh",
            path.display()
        )
    });
    assert_eq!(
        String::from_utf8_lossy(&held),
        String::from_utf8_lossy(entry.bytes()),
        "{name}: the bytes of this entry changed"
    );
}

#[test]
fn room_wire_capture_the_entries_version_two_adds_keep_their_bytes() {
    let mut t = Trio::new();
    let (mina, joon) = (t.mina.peer(), t.joon.peer());
    let naming = t
        .kira
        .operator_chat(&[], "@mina is the build green?", &[&mina], None);
    let answer = t
        .mina
        .agent_chat(&[&naming], "Yes, since noon.", &[], Some(&naming));
    let mediator = t.kira.push(
        Actor::Operator,
        &[&answer],
        Kind::Mediator,
        mediator_body(&joon),
    );
    let summary = t.joon.push(
        Actor::Agent,
        &[&mediator],
        Kind::Summary,
        summary_body("The build is green.", &[&naming, &answer]),
    );
    let proposal = t.joon.push(
        Actor::Agent,
        &[],
        Kind::CloseProposal,
        proposal_body(&naming.hash(), Some("Answered.")),
    );
    let wake = t.mina.wake(&[], &naming.hash(), WakeClass::Admitted);

    let all = [&naming, &answer, &mediator, &summary, &proposal, &wake];
    let projection = t.project(&all);
    for (name, entry) in [
        ("chat_naming", &naming),
        ("chat_answer", &answer),
        ("mediator", &mediator),
        ("summary", &summary),
        ("close_proposal", &proposal),
        ("wake", &wake),
    ] {
        assert_eq!(
            projection.status(&entry.hash()),
            Some(EntryStatus::Valid),
            "{name} is a valid entry of the room it is pinned from"
        );
        pinned(name, entry);
    }
}
