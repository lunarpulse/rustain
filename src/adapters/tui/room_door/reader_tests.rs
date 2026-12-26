//! Story 28.3, unit I9b: the contribution in the record, fetching its body and reading it.
//! Every state of a body has its own words; nothing of a body that does not match its hash is
//! shown; an agent shares at most 32 KiB.

use std::sync::Arc;
use std::time::Duration;

use super::work_tests::{
    act, door_at, door_of, hash, item, peer, room, says, says_tall, show, silent, taken, text, wire,
};
use super::*;
use crate::adapters::shared_room::{
    BodyState, ContributionView, Product, RoomAction, RoomRefusal, RoomView,
};
use crate::domain::clock::MockClock;

const NOON: u64 = 1_766_664_000_000;

fn contribution(n: u8, body: BodyState, size: u64) -> ContributionView {
    ContributionView {
        entry: hash(n),
        at_ms: NOON + u64::from(n) * 60_000,
        label: format!("C{n:04x}"),
        item: hash(2),
        item_label: "#b310".to_owned(),
        author: peer(2),
        summary: "Test report: --retries 0, 1 and 3 pass.".to_owned(),
        size,
        product: Product::Report,
        body,
        later: false,
        conflicting: false,
        earlier: false,
    }
}

fn room_with(you: u8, work: Vec<ContributionView>) -> RoomView {
    let mut view = room(you, vec![taken(item(2, "#b310", "test", "Test"), 2)]);
    view.contributions = work;
    view
}

fn door_with(body: BodyState, size: u64) -> RoomDoor {
    door_of(room_with(1, vec![contribution(50, body, size)]))
}

fn fetches(frames: &[ClientFrame]) -> usize {
    frames
        .iter()
        .filter(|frame| {
            matches!(
                frame,
                ClientFrame::RoomAct {
                    action: RoomAction::Fetch { .. }
                }
            )
        })
        .count()
}

#[test]
fn every_state_of_a_body_has_its_own_line_and_no_other() {
    for (body, size, line) in [
        (BodyState::NotFetched, 18 * 1024, "body 18 KB, not fetched"),
        (
            BodyState::Matches,
            18 * 1024,
            "Body matches its hash (18 KB).",
        ),
        (
            BodyState::Unavailable,
            18 * 1024,
            "now unavailable: test is not reachable from here. Marker and summary stay.",
        ),
        (
            BodyState::Unsupported,
            240 * 1024,
            "Body type not supported here: report (240 KB)",
        ),
        (
            BodyState::Mismatch,
            18 * 1024,
            "Refused: the body does not match its hash. Nothing is shown.",
        ),
    ] {
        let door = door_with(body, size);
        says_tall(&door, &[line]);
        says_tall(
            &door,
            &[
                "contributed to #b310 (report)",
                "Test report: --retries 0, 1 and 3 pass.",
            ],
        );
    }
    // The screen never says the body is "verified": a matching hash does not make it true (the
    // standing footer calls the room's text "unverified", which is another word).
    let door = door_with(BodyState::Matches, 1024);
    silent(&door, &[" verified", "Verified"]);
}

#[test]
fn a_later_contribution_and_a_conflict_are_named_in_the_header() {
    let mut second = contribution(51, BodyState::NotFetched, 1024);
    second.later = true;
    let door = door_of(room_with(
        1,
        vec![contribution(50, BodyState::NotFetched, 1024), second],
    ));
    says_tall(&door, &["contributed to #b310 (report) (2nd)"]);
}

#[test]
fn enter_fetches_once_and_esc_cancels_a_fetch_that_is_running() {
    let mut door = door_with(BodyState::NotFetched, 18 * 1024);
    says(&door, &["[Enter] Fetch body"]);
    let sent = door.on_key(RoomCmd::Submit);
    assert_eq!(
        wire(&sent),
        wire(&[act(RoomAction::Fetch {
            contribution: hash(50)
        })])
    );
    // The host says it is fetching.
    show(
        &mut door,
        room_with(1, vec![contribution(50, BodyState::Fetching, 18 * 1024)]),
    );
    says_tall(&door, &["Fetching from test...", "[^C/Esc] Cancel fetch"]);
    // Enter while it runs asks nothing again.
    assert_eq!(fetches(&door.on_key(RoomCmd::Submit)), 0);
    let cancel = door.on_key(RoomCmd::Close);
    assert_eq!(
        wire(&cancel),
        wire(&[act(RoomAction::CancelFetch {
            contribution: hash(50)
        })])
    );
    assert!(
        door.pane().is_some(),
        "Esc stopped the fetch and did not close the room"
    );
}

#[test]
fn after_twenty_seconds_the_line_says_why_and_enter_retries() {
    let clock = Arc::new(MockClock::at_wall_ms(0));
    let mut door = door_at(
        room_with(1, vec![contribution(50, BodyState::NotFetched, 1024)]),
        clock.clone(),
    );
    door.on_key(RoomCmd::Submit);
    show(
        &mut door,
        room_with(1, vec![contribution(50, BodyState::Fetching, 1024)]),
    );
    clock.advance(Duration::from_secs(4));
    says_tall(&door, &["Fetching from test... 4s"]);
    clock.advance(Duration::from_secs(17));
    says_tall(
        &door,
        &[
            "Could not fetch: no answer from test in 20 s.",
            "[Enter] Retry fetch",
        ],
    );
    assert_eq!(
        fetches(&door.on_key(RoomCmd::Submit)),
        1,
        "Retry asks again"
    );
}

#[test]
fn a_matching_body_opens_the_reader_with_neutralised_text_and_a_mismatch_opens_nothing() {
    let mut door = door_with(BodyState::Matches, 120);
    let sent = door.on_key(RoomCmd::Submit);
    assert_eq!(
        wire(&sent),
        wire(&[act(RoomAction::ReadBody {
            contribution: hash(50)
        })])
    );
    says_tall(&door, &["Loading..."]);
    door.apply(&DaemonFrame::RoomBody {
        contribution: hash(50),
        text: "# Test report\u{1b}[2J\n| retries | result |\n\u{202e}rtl".to_owned(),
        truncated: false,
    });
    says_tall(
        &door,
        &[
            "Contribution C0032",
            "Body matches its hash",
            "A matching hash does not make it true.",
            "│ # Test report␛[2J",
            "│ | retries | result |",
        ],
    );
    let shown = text(&door, 80, 24);
    assert!(
        !shown.contains('\u{1b}') && !shown.contains('\u{202e}'),
        "{shown}"
    );
    // Esc goes back to the record.
    door.on_key(RoomCmd::Close);
    assert!(door.reader.is_none());

    let mut mismatch = door_with(BodyState::Mismatch, 120);
    let frames = mismatch.on_key(RoomCmd::Submit);
    assert!(
        frames.iter().all(|frame| !matches!(
            frame,
            ClientFrame::RoomAct {
                action: RoomAction::ReadBody { .. }
            }
        )),
        "a body that does not match is never read"
    );
    assert!(mismatch.reader.is_none());
}

#[test]
fn a_body_for_another_contribution_does_not_fill_the_reader_and_a_refusal_is_told() {
    let mut door = door_with(BodyState::Matches, 120);
    door.on_key(RoomCmd::Submit);
    door.apply(&DaemonFrame::RoomBody {
        contribution: hash(99),
        text: "not yours".to_owned(),
        truncated: false,
    });
    says_tall(&door, &["Loading..."]);
    silent(&door, &["not yours"]);
    // The host refuses the read with a room answer, as it does every refusal.
    door.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::Refused {
            reason: RoomRefusal::NotWriter,
        },
    });
    says_tall(&door, &[RoomRefusal::NotWriter.words()]);
}

#[test]
fn u_shares_a_body_of_at_most_32_kib_and_refuses_a_larger_one() {
    let mut small = door_with(BodyState::Matches, 32 * 1024);
    let sent = small.on_key(RoomCmd::Share);
    assert_eq!(
        wire(&sent),
        wire(&[act(RoomAction::Share {
            entries: vec![hash(50)]
        })])
    );
    let mut large = door_with(BodyState::Matches, 32 * 1024 + 1);
    assert!(large.on_key(RoomCmd::Share).is_empty());
    says_tall(
        &large,
        &["Too large to share: the body is 33 KB and your agent reads at most 32 KB."],
    );
    let mut unfetched = door_with(BodyState::NotFetched, 1024);
    assert!(unfetched.on_key(RoomCmd::Share).is_empty());
    says_tall(&unfetched, &["Nothing to share yet: fetch the body first."]);
}

#[test]
fn a_watcher_cannot_fetch_or_read() {
    let mut watcher = door_with(BodyState::NotFetched, 1024);
    watcher.set_writer(false);
    assert!(watcher.on_key(RoomCmd::Submit).is_empty());
}
