//! Story 28.8, units A7a and A7b: the room after its creator, as the door shows and asks it.
//! Co-operators on the member rows, the Actions list with the reason of each thing that cannot
//! be done, the four bands, the restored line, the creator's leave with a successor, and the
//! read-only copies. A room of version 1 keeps its old words (the tests of the door).

use std::sync::Arc;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::*;
use crate::adapters::daemon::protocol::{RoomOutcome, SwitchOutcome};
use crate::adapters::shared_room::{
    EntryHash, MemberStateView, MemberView, PhaseView, RestoredView, RoomAction, RoomId, RoomView,
    RoomsLayer, RoomsSwitch, Standing, ViewAudience,
};
use crate::domain::clock::MockClock;

const SIZES: [(u16, u16); 2] = [(60, 24), (120, 30)];

/// The version these tests give a room that has co-operators; the door is told so, as the
/// profile will tell it once the host creates such rooms.
const NEW_VERSION: u16 = 3;

fn knows(version: u16) -> bool {
    version >= NEW_VERSION
}

fn peer(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).unwrap()
}

fn hash(n: u8) -> EntryHash {
    EntryHash::parse(&format!("{n:02x}").repeat(32)).unwrap()
}

fn member(n: u8, name: &str, operator: &str, creator: bool, coop: bool) -> MemberView {
    MemberView {
        peer: peer(n),
        agent_name: name.to_owned(),
        domain: name.to_owned(),
        operator_label: operator.to_owned(),
        own_limit: Budget {
            tokens: Some(60_000),
            cost_micros: None,
        },
        creator,
        coop,
        mediator: false,
        state: MemberStateView::Current,
        introduced_by: (!creator).then(|| peer(1)),
        alias: None,
    }
}

/// Kira creates; Mina and Joon are members, Mina a co-operator when `coop`.
fn room(you: u8, coop: bool) -> RoomView {
    RoomView {
        room: RoomId::parse(&"ab".repeat(32)).unwrap(),
        you: peer(you),
        name: "auth-flow".to_owned(),
        topic: "Add a --retries option to the fetch command (AUTH-412)".to_owned(),
        version: NEW_VERSION,
        budget: Budget {
            tokens: Some(200_000),
            cost_micros: None,
        },
        audience: ViewAudience::Writer,
        members: vec![
            member(1, "dev", "Kira", true, false),
            member(2, "test", "Mina", false, coop),
            member(3, "docs", "Joon", false, false),
        ],
        invites: Vec::new(),
        waiting: 0,
        sent: Vec::new(),
        posts: Vec::new(),
        voids: Vec::new(),
        phase: PhaseView::Active,
        restored: Vec::new(),
        standing: Standing::Normal,
        unreachable: Vec::new(),
        named_away: 0,
        named: Vec::new(),
        shared: Vec::new(),
        notice: None,
        items: Vec::new(),
        contributions: Vec::new(),
        conflicts: Vec::new(),
        bundles: Vec::new(),
        disagreements: Vec::new(),
        may_decide: false,
        conflicts_more: 0,
        approvals: Default::default(),
        spend: Default::default(),
    }
}

fn door_of(view: RoomView) -> RoomDoor {
    let mut door = RoomDoor::with_clock(Arc::new(MockClock::at_wall_ms(0))).with_attendance(knows);
    door.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Switch {
            switch: RoomsSwitch {
                enabled: true,
                layer: RoomsLayer::User,
                config_path: Some("/home/op/.config/rustain/config.toml".to_owned()),
            },
        },
    });
    show(&mut door, view);
    door.on_key(RoomCmd::Open);
    door.take_outbox();
    door
}

fn show(door: &mut RoomDoor, view: RoomView) {
    door.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::View {
            view: Box::new(view),
        },
    });
}

fn text(door: &RoomDoor, width: u16, height: u16) -> String {
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    door.draw(area, &mut buf, &KeyHints::default());
    let rows: Vec<String> = (1..height - 1)
        .map(|y| {
            (1..width - 1)
                .map(|x| buf[(x, y)].symbol().to_owned())
                .collect::<String>()
        })
        .collect();
    rows.join("\n")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn says(door: &RoomDoor, sentences: &[&str]) {
    for (width, height) in SIZES {
        let shown = text(door, width, height);
        for sentence in sentences {
            assert!(
                shown.contains(sentence),
                "{width}x{height} lacks {sentence:?}:\n{shown}"
            );
        }
    }
}

fn silent(door: &RoomDoor, words: &[&str]) {
    for (width, height) in SIZES {
        let shown = text(door, width, height);
        for word in words {
            assert!(
                !shown.contains(word),
                "{width}x{height} says {word:?}:\n{shown}"
            );
        }
    }
}

fn wire(frames: &[ClientFrame]) -> serde_json::Value {
    serde_json::to_value(frames).expect("frames encode")
}

fn act(action: RoomAction) -> ClientFrame {
    ClientFrame::RoomAct { action }
}

#[test]
fn the_creator_makes_and_withdraws_a_co_operator_from_the_member_row() {
    let mut door = door_of(room(1, false));
    door.on_key(RoomCmd::Members);
    door.on_key(RoomCmd::Down);
    says(&door, &["[o] Make co-operator"]);
    let frames = door.on_key(RoomCmd::Coop);
    assert_eq!(
        wire(&frames),
        wire(&[act(RoomAction::Appoint { member: peer(2) })])
    );
    show(&mut door, room(1, true));
    says(&door, &["Mina", "co-operator", "[o] Withdraw co-operator"]);
    let frames = door.on_key(RoomCmd::Coop);
    assert_eq!(
        wire(&frames),
        wire(&[act(RoomAction::Withdraw { member: peer(2) })])
    );
}

#[test]
fn only_the_creator_appoints_and_never_the_creator_row() {
    let mut door = door_of(room(2, true));
    door.on_key(RoomCmd::Members);
    door.on_key(RoomCmd::Down);
    silent(&door, &["Make co-operator", "Withdraw co-operator"]);
    assert!(door.on_key(RoomCmd::Coop).is_empty());
    says(
        &door,
        &["Only the creator makes or withdraws co-operators."],
    );

    let mut door = door_of(room(1, false));
    door.on_key(RoomCmd::Members);
    silent(&door, &["Make co-operator"]);
    assert!(
        door.on_key(RoomCmd::Coop).is_empty(),
        "the creator's own row"
    );
}

#[test]
fn a_co_operator_removes_and_a_plain_member_is_told_who_may() {
    let mut door = door_of(room(2, true));
    door.on_key(RoomCmd::Members);
    door.on_key(RoomCmd::Down);
    door.on_key(RoomCmd::Down);
    says(&door, &["[x] Remove"]);
    door.on_key(RoomCmd::Remove);
    assert_eq!(door.take_ask(), Some(Ask::Remove(peer(3))));

    let mut door = door_of(room(3, false));
    door.on_key(RoomCmd::Members);
    door.on_key(RoomCmd::Down);
    silent(&door, &["[x] Remove"]);
    door.on_key(RoomCmd::Remove);
    assert_eq!(door.take_ask(), None);
    says(&door, &["Only the creator or a co-operator can do that."]);
}

#[test]
fn an_unattended_room_refuses_an_invite_and_a_removal_and_queues_nothing() {
    let mut view = room(2, true);
    view.standing = Standing::Unattended;
    let mut door = door_of(view);
    door.on_key(RoomCmd::Members);
    door.on_key(RoomCmd::Down);
    door.on_key(RoomCmd::Down);
    assert!(door.on_key(RoomCmd::Invite).is_empty());
    says(&door, &["Not available: the room is unattended."]);
    door.on_key(RoomCmd::Remove);
    assert_eq!(door.take_ask(), None);
    assert!(door.take_outbox().is_empty(), "nothing waits to fire later");
}

#[test]
fn an_unattended_room_gives_a_plain_member_the_same_reason() {
    let mut view = room(3, false);
    view.standing = Standing::Unattended;
    let mut door = door_of(view);
    door.on_key(RoomCmd::Actions);
    says(
        &door,
        &[
            "Invite an agent... unavailable: the room is unattended",
            "Remove a member... unavailable: the room is unattended",
        ],
    );
    silent(&door, &["only the creator or a co-operator"]);
}

#[test]
fn the_actions_list_gives_the_reason_of_each_thing_that_cannot_be_done() {
    let mut view = room(2, true);
    view.standing = Standing::Unattended;
    let mut door = door_of(view);
    door.on_key(RoomCmd::Actions);
    says(
        &door,
        &[
            "Room > auth-flow > Actions",
            "Invite an agent... unavailable: the room is unattended",
            "Remove a member... unavailable: the room is unattended",
            "Make or withdraw a co-operator... unavailable: only the creator makes co-operators",
            "Room settings: budget, topic unavailable: only the creator changes these",
        ],
    );
    silent(&door, &["Leave the room... unavailable"]);

    let door = {
        let mut door = door_of(room(3, false));
        door.on_key(RoomCmd::Actions);
        door
    };
    says(
        &door,
        &["Remove a member... unavailable: only the creator or a co-operator"],
    );

    let mut door = door_of(room(1, false));
    door.on_key(RoomCmd::Actions);
    says(&door, &["Invite an agent..."]);
    silent(
        &door,
        &[
            "Invite an agent... unavailable",
            "Make or withdraw a co-operator... unavailable",
        ],
    );
}

#[test]
fn choosing_an_unavailable_action_says_why_and_a_leave_asks_first() {
    let mut view = room(2, true);
    view.standing = Standing::Unattended;
    let mut door = door_of(view);
    door.on_key(RoomCmd::Actions);
    door.on_key(RoomCmd::Submit);
    says(&door, &["Not available: the room is unattended."]);
    assert!(door.take_ask().is_none());

    let mut door = door_of(room(2, false));
    door.on_key(RoomCmd::Actions);
    for _ in 0..4 {
        door.on_key(RoomCmd::Down);
    }
    door.on_key(RoomCmd::Submit);
    assert_eq!(door.take_ask(), Some(Ask::Leave));
}

#[test]
fn the_four_bands_are_worded_as_the_experience_file_fixes_them() {
    let mut acting = room(2, true);
    acting.standing = Standing::Acting;
    says(
        &door_of(acting.clone()),
        &["Acting: Kira (creator) is not reachable from here. You act for the room."],
    );
    // Joon sees the same band without the claim that he acts.
    let mut other = acting;
    other.you = peer(3);
    let door = door_of(other);
    says(
        &door,
        &["Acting: Kira (creator) is not reachable from here. A co-operator acts for the room."],
    );
    silent(&door, &["You act for the room."]);

    let mut unattended = room(3, false);
    unattended.standing = Standing::Unattended;
    says(
        &door_of(unattended),
        &[
            "Unattended: Kira (creator) is not reachable from here, and no co-operator is.",
            "Invites and removals wait until Kira is back.",
        ],
    );

    let mut archived = room(2, false);
    archived.phase = PhaseView::Archived { entry: hash(9) };
    says(
        &door_of(archived),
        &[
            "Archived: Kira left without a successor. This room is read-only.",
            "Pending invites were void when the room was archived.",
            "Read-only. Posting, taking, inviting and accepting are off.",
            "archived",
        ],
    );

    let mut ended = room(2, false);
    ended.phase = PhaseView::Ended;
    for member in &mut ended.members {
        member.state = MemberStateView::Left;
    }
    says(
        &door_of(ended),
        &[
            "Ended: no members remain. Your copy of the record is read-only.",
            "No members remain.",
        ],
    );
}

#[test]
fn a_room_in_good_standing_shows_no_band() {
    silent(
        &door_of(room(2, true)),
        &["Acting:", "Unattended:", "Archived:", "Ended:", "Restored:"],
    );
}

#[test]
fn a_closed_room_acts_on_nothing_but_can_still_be_left() {
    let mut archived = room(2, false);
    archived.phase = PhaseView::Archived { entry: hash(9) };
    let mut door = door_of(archived);
    door.on_key(RoomCmd::Say);
    assert!(door.on_key(RoomCmd::Submit).is_empty());
    silent(&door, &["[r] Say", "[a] Actions"]);
    says(&door, &["[L] Leave"]);
    door.on_key(RoomCmd::Leave);
    assert_eq!(door.take_ask(), Some(Ask::Leave), "a copy can be dropped");
    assert!(
        door.on_key(RoomCmd::Remove).is_empty() && door.take_ask().is_none(),
        "nothing else is done in an archive"
    );
}

#[test]
fn a_restored_member_is_named_with_the_reason() {
    let mut view = room(3, false);
    view.restored = vec![RestoredView {
        member: peer(3),
        removal: hash(7),
        removed_by: peer(2),
        withdrawal: hash(8),
    }];
    says(
        &door_of(view),
        &[
            "Restored: the removal of Joon was void. Mina (co-operator) made it while Kira withdrew that role at the same time.",
        ],
    );
}

#[test]
fn not_reachable_from_here_is_said_of_a_member_this_host_watched_fail() {
    let mut view = room(2, true);
    view.unreachable = vec![peer(1)];
    let mut door = door_of(view);
    says(&door, &["dev (not reachable)"]);
    door.on_key(RoomCmd::Members);
    says(&door, &["not reachable from here"]);
    silent(&door_of(room(2, true)), &["not reachable"]);
}

#[test]
fn a_creator_of_a_room_that_knows_succession_names_a_successor_or_none() {
    let mut door = door_of(room(1, false));
    door.on_key(RoomCmd::Leave);
    let Some(Ask::LeaveForGood(succession)) = door.take_ask() else {
        panic!("a creator is asked whom to leave the room to");
    };
    let who: Vec<Option<PeerId>> = succession
        .options
        .iter()
        .map(|option| option.peer.clone())
        .collect();
    assert_eq!(who, [Some(peer(2)), Some(peer(3)), None]);
    assert_eq!(
        succession.chosen, None,
        "nothing is chosen for the operator"
    );
    assert_eq!(succession.successor(), None);
    let frames = {
        door.send_leave_for_good(Some(peer(2)));
        door.take_outbox()
    };
    assert_eq!(
        wire(&frames),
        wire(&[act(RoomAction::LeaveForGood {
            successor: Some(peer(2))
        })])
    );
    door.send_leave_for_good(None);
    assert_eq!(
        wire(&door.take_outbox()),
        wire(&[act(RoomAction::LeaveForGood { successor: None })])
    );
}

#[test]
fn a_creator_of_an_older_room_still_cannot_leave_and_is_told_in_the_old_words() {
    let mut view = room(1, false);
    view.version = 1;
    let mut door = door_of(view);
    door.on_key(RoomCmd::Leave);
    assert_eq!(door.take_ask(), None);
    says(&door, &["A creator cannot leave in this version."]);
}

#[test]
fn the_successor_is_told_once_that_the_room_is_theirs() {
    let mut door = door_of(room(2, true));
    let mut after = room(2, true);
    after.members[0].creator = false;
    after.members[0].state = MemberStateView::Left;
    after.members[1].creator = true;
    show(&mut door, after.clone());
    assert_eq!(
        door.take_toasts(),
        [Toast::Succeeded {
            room: "auth-flow".to_owned()
        }]
    );
    says(&door, &["you are the creator"]);
    show(&mut door, after);
    assert!(door.take_toasts().is_empty(), "once");
}
