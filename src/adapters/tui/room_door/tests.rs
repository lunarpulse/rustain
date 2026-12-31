//! Story 28.1, slice 7: the screens of the door, drawn into a buffer at the three sizes, and
//! the keys that act on them. Every sentence EXPERIENCE.md fixes is looked for verbatim.

use std::sync::Arc;
use std::time::Instant;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::*;
use crate::adapters::daemon::protocol::{
    CreateRoomOutcome, InviteOutcome, RoomOutcome, SwitchOutcome,
};
use crate::adapters::shared_room::{
    Attention, CardInviter, CardMember, CardShares, ChangedTerms, DeclaredLabels, EntryKind,
    InviteDecline, InviteRefusal, InviteVoid, MAX_MEMBERS, MemberSpendView, MemberStateView,
    MemberView, PairedPeer, PhaseView, RoomId, SentInviteView, SentState, Standing, ViewAudience,
    VoidView, VoidWhy,
};
use crate::domain::clock::MockClock;

const SIZES: [(u16, u16); 3] = [(60, 16), (60, 24), (120, 30)];

fn peer(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).unwrap()
}

fn hash(n: u8) -> EntryHash {
    EntryHash::parse(&format!("{n:02x}").repeat(32)).unwrap()
}

fn tokens_budget(n: u64) -> Budget {
    Budget {
        tokens: Some(n),
        cost_micros: None,
    }
}

fn both_budget() -> Budget {
    Budget {
        tokens: Some(200_000),
        cost_micros: Some(6_000_000),
    }
}

fn member(n: u8, name: &str, operator: &str, creator: bool) -> MemberView {
    MemberView {
        peer: peer(n),
        agent_name: name.to_owned(),
        domain: name.to_owned(),
        operator_label: operator.to_owned(),
        own_limit: tokens_budget(60_000),
        creator,
        coop: false,
        state: MemberStateView::Current,
        introduced_by: (!creator).then(|| peer(1)),
        alias: None,
        mediator: false,
    }
}

fn view(you: u8, members: Vec<MemberView>) -> RoomView {
    RoomView {
        room: RoomId::parse(&"ab".repeat(32)).unwrap(),
        you: peer(you),
        name: "auth-flow".to_owned(),
        topic: "Add a --retries option to the fetch command (AUTH-412)".to_owned(),
        version: 1,
        budget: both_budget(),
        audience: ViewAudience::Writer,
        members,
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

fn three(you: u8) -> RoomView {
    view(
        you,
        vec![
            member(1, "dev", "Kira", true),
            member(2, "test", "Mina", false),
            member(3, "docs", "Joon", false),
        ],
    )
}

fn sent(n: u8, alias: &str, state: SentState) -> SentInviteView {
    SentInviteView {
        invite: hash(n),
        to: peer(n),
        alias: Some(alias.to_owned()),
        state,
        at_ms: None,
    }
}

fn switch(enabled: bool, layer: RoomsLayer) -> RoomsSwitch {
    RoomsSwitch {
        enabled,
        layer,
        config_path: Some("/home/op/.config/rustain/config.toml".to_owned()),
    }
}

fn door_with(switch: RoomsSwitch, room: RoomOutcome) -> RoomDoor {
    door_at(switch, room, Arc::new(MockClock::at_wall_ms(0)))
}

fn door_at(switch: RoomsSwitch, room: RoomOutcome, clock: Arc<MockClock>) -> RoomDoor {
    let mut door = RoomDoor::with_clock(clock);
    door.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Switch { switch },
    });
    door.apply(&DaemonFrame::RoomResult { outcome: room });
    door.on_key(RoomCmd::Open);
    door.take_outbox();
    door
}

fn not_in_room() -> RoomOutcome {
    RoomOutcome::Refused {
        reason: RoomRefusal::NotInRoom,
    }
}

fn in_room(view: RoomView) -> RoomOutcome {
    RoomOutcome::View {
        view: Box::new(view),
    }
}

/// The rows inside the box, trailing space removed.
fn rows(door: &RoomDoor, width: u16, height: u16) -> Vec<String> {
    let area = Rect::new(0, 0, width, height);
    let mut buf = Buffer::empty(area);
    door.draw(area, &mut buf, &KeyHints::default());
    (1..height - 1)
        .map(|y| {
            (1..width - 1)
                .map(|x| buf[(x, y)].symbol().to_owned())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

fn text(door: &RoomDoor, width: u16, height: u16) -> String {
    rows(door, width, height).join("\n")
}

/// One line of words: wrapping and padding are not part of what a sentence says.
fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn glued(text: &str) -> String {
    text.split_whitespace().collect()
}

fn hints() -> KeyHints {
    KeyHints::default()
}

fn assert_says(door: &RoomDoor, sentences: &[&str]) {
    says_at(door, &SIZES, sentences);
}

/// For screens whose rows cannot all fit the smallest size: the tall sizes only.
fn assert_says_tall(door: &RoomDoor, sentences: &[&str]) {
    says_at(door, &SIZES[1..], sentences);
}

fn says_at(door: &RoomDoor, sizes: &[(u16, u16)], sentences: &[&str]) {
    for (width, height) in sizes.iter().copied() {
        let shown = squash(&text(door, width, height));
        for sentence in sentences {
            assert!(
                shown.contains(sentence),
                "{width}x{height} lacks {sentence:?}:\n{}",
                text(door, width, height)
            );
        }
    }
}

fn assert_silent(door: &RoomDoor, words: &[&str]) {
    for (width, height) in SIZES {
        let shown = squash(&text(door, width, height));
        for word in words {
            assert!(
                !shown.contains(word),
                "{width}x{height} says {word:?}:\n{}",
                text(door, width, height)
            );
        }
    }
}

/// Frames as they go over the socket: the frame type has no equality of its own.
fn wire(frames: &[ClientFrame]) -> serde_json::Value {
    serde_json::to_value(frames).expect("frames encode")
}

#[test]
fn rooms_off_offers_the_turn_on_and_no_new_room() {
    let door = door_with(switch(false, RoomsLayer::Default), not_in_room());
    assert_says(
        &door,
        &[
            "Rooms are off. Your rustain neither creates rooms nor receives invites.",
            "A room lets several teammates' agents work on one ticket together.",
            "You decide for your agent in every step.",
            &format!("{} Turn on", hints().rail(RoomCmd::TurnOn)),
        ],
    );
    assert_silent(&door, &["New room", "You are not in a room."]);
}

#[test]
fn rooms_on_without_a_room_says_so_and_offers_new_room() {
    let door = door_with(switch(true, RoomsLayer::User), not_in_room());
    assert_says(
        &door,
        &[
            "You are not in a room.",
            "A room is invite-only. You create it and invite agents paired with yours.",
            &format!("{} New room", hints().rail(RoomCmd::New)),
        ],
    );
    assert_silent(&door, &["Rooms are off"]);
}

#[test]
fn a_higher_layer_is_named_and_offers_no_key_that_cannot_work() {
    let layers = [
        (RoomsLayer::Environment, "RUSTAIN_ROOMS__ENABLED"),
        (RoomsLayer::Override, "-c rooms.enabled"),
        (
            RoomsLayer::ExplicitFile {
                path: Some("/etc/rustain.toml".to_owned()),
            },
            "--config-file /etc/rustain.toml",
        ),
    ];
    for (layer, words) in layers {
        let door = door_with(switch(false, layer.clone()), not_in_room());
        assert_says(
            &door,
            &[&format!(
                "Rooms are off, set by {words}. Change it there, then restart rustain."
            )],
        );
        assert_silent(&door, &["Turn on", "Turn off"]);
        let on = door_with(switch(true, layer), not_in_room());
        assert_says(
            &on,
            &[&format!(
                "Rooms are on, set by {words}. Change it there, then restart rustain."
            )],
        );
        assert_silent(&on, &["Turn on", "Turn off"]);
    }
}

#[test]
fn a_failed_save_names_the_setting_and_the_whole_path_and_says_nothing_changed() {
    let mut door = door_with(switch(false, RoomsLayer::Default), not_in_room());
    let long = format!(
        "/home/operator/{}/config.toml",
        "deeply-nested-directory/".repeat(6)
    );
    door.request_switch(true);
    door.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Refused {
            reason: SwitchRefusal::NotSaved {
                config_path: long.clone(),
            },
        },
    });
    for (width, height) in SIZES {
        let shown = text(&door, width, height);
        assert!(
            squash(&shown).contains(
                "Could not save the setting. Rooms are still off. To turn them on yourself, set enabled = true under [rooms] in"
            ),
            "{width}x{height}:\n{shown}"
        );
        assert!(
            squash(&shown).contains("then restart rustain."),
            "{width}x{height}:\n{shown}"
        );
        assert!(
            glued(&shown).contains(&long),
            "{width}x{height}: the path is cut:\n{shown}"
        );
        assert!(!shown.contains("Turn on"), "no key that would not help");
    }
    assert!(!door.enabled(), "a failed write turned nothing on");
}

#[test]
fn turning_off_in_a_room_is_refused_by_name_for_this_and_for_another_session() {
    let mut door = door_with(switch(true, RoomsLayer::User), not_in_room());
    door.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Refused {
            reason: SwitchRefusal::InRoom {
                room: "auth-flow".to_owned(),
            },
        },
    });
    assert_says(&door, &["You are in \"auth-flow\". Leave it first."]);
    door.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Refused {
            reason: SwitchRefusal::InOtherSession {
                room: "auth-flow".to_owned(),
            },
        },
    });
    assert_says(
        &door,
        &["Your agent is in \"auth-flow\" in another session. Leave it there first."],
    );
    assert_silent(&door, &["Leave..."]);
}

#[test]
fn only_the_writer_turns_the_switch_and_a_turn_on_is_a_confirmation_first() {
    let mut door = door_with(switch(false, RoomsLayer::Default), not_in_room());
    assert!(door.on_key(RoomCmd::TurnOn).is_empty(), "t only asks");
    assert!(door.take_confirm_request());
    assert!(door.take_outbox().is_empty(), "nothing is written before y");

    door.set_writer(false);
    door.on_key(RoomCmd::TurnOn);
    assert!(!door.take_confirm_request(), "an observer cannot ask");
    assert_silent(&door, &["Turn on"]);

    let mut higher = door_with(switch(false, RoomsLayer::Environment), not_in_room());
    higher.on_key(RoomCmd::TurnOn);
    assert!(
        !higher.take_confirm_request(),
        "the user file would not win"
    );
}

fn form_door() -> RoomDoor {
    let mut door = door_with(switch(true, RoomsLayer::User), not_in_room());
    assert!(door.on_key(RoomCmd::New).iter().any(|frame| matches!(
        frame,
        ClientFrame::RoomInvite {
            action: InviteAction::ListInvitable
        }
    )));
    door.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Invitable {
            peers: vec![
                PairedPeer {
                    peer: peer(2),
                    alias: "test".to_owned(),
                },
                PairedPeer {
                    peer: peer(3),
                    alias: "docs".to_owned(),
                },
            ],
        },
    });
    door
}

fn type_in(door: &mut RoomDoor, text: &str) {
    for c in text.chars() {
        if c == ' ' {
            door.on_key(RoomCmd::Toggle);
        } else {
            door.on_key(RoomCmd::Char(c));
        }
    }
}

#[test]
fn the_new_room_form_shows_its_fields_and_the_picker_without_operator_names() {
    let mut door = form_door();
    assert_eq!(door.pane(), Some(RoomPane::Form));
    type_in(&mut door, "auth-flow");
    door.on_key(RoomCmd::NextField);
    type_in(&mut door, "Add a --retries option");
    assert_says(
        &door,
        &[
            "Room > New room",
            "Name",
            "[auth-flow",
            "Add a --retries option",
            "Budget",
            "Your limit",
            "All agents' spend together.",
            "Only your agent stops there.",
            "Invite agents paired with you (an invite expires after 24 hours):",
            "test",
            "docs",
            "remote",
        ],
    );
    assert_silent(&door, &["Mina", "Joon", "Kira"]);
}

#[test]
fn the_form_limits_its_fields_and_creates_with_the_picks_then_invites() {
    let mut door = form_door();
    type_in(&mut door, &"n".repeat(60));
    let Some(form) = &door.form else {
        panic!("the form is open")
    };
    assert_eq!(form.name.len(), 40, "a name stops at 40 bytes");
    door.on_key(RoomCmd::NextField);
    type_in(&mut door, &"t".repeat(150));
    assert_eq!(door.form.as_ref().unwrap().topic.len(), 100);
    door.on_key(RoomCmd::NextField);
    type_in(&mut door, "6.00x");
    assert_eq!(
        door.form.as_ref().unwrap().budget_money,
        "6.00",
        "a letter is not part of money"
    );
    door.on_key(RoomCmd::NextField);
    type_in(&mut door, "200k");
    door.on_key(RoomCmd::NextField);
    door.on_key(RoomCmd::NextField);
    type_in(&mut door, "60k");
    door.on_key(RoomCmd::NextField);
    // The picker: pick the first agent.
    door.on_key(RoomCmd::Toggle);
    let frames = door.on_key(RoomCmd::Submit);
    assert_eq!(
        wire(&frames),
        wire(&[ClientFrame::CreateRoom {
            name: "n".repeat(40),
            topic: "t".repeat(100),
            budget: both_budget(),
            own_limit: tokens_budget(60_000),
        }])
    );
    assert_says(&door, &["Creating..."]);
    assert!(door.on_key(RoomCmd::Submit).is_empty(), "no second create");

    // Created: the form closes and exactly the picked agent is invited.
    door.apply(&DaemonFrame::CreateRoomResult {
        outcome: CreateRoomOutcome::Created {
            view: Box::new(view(1, vec![member(1, "dev", "Kira", true)])),
        },
    });
    assert_eq!(door.pane(), Some(RoomPane::Door));
    assert_eq!(
        wire(&door.take_outbox()),
        wire(&[ClientFrame::RoomInvite {
            action: InviteAction::Invite { peer: peer(2) }
        }])
    );
}

#[test]
fn a_refused_create_keeps_what_was_typed_and_says_why() {
    let mut door = form_door();
    type_in(&mut door, "x");
    let sent = door.on_key(RoomCmd::Submit);
    assert!(matches!(sent.as_slice(), [ClientFrame::CreateRoom { .. }]));
    door.apply(&DaemonFrame::CreateRoomResult {
        outcome: CreateRoomOutcome::Refused {
            reason: RoomRefusal::BudgetNoDimension,
        },
    });
    assert_says(
        &door,
        &[
            "Could not create the room: The room budget needs tokens or money.",
            "[x",
        ],
    );
    assert!(door.take_outbox().is_empty(), "nobody was invited");
    // And a figure that is not one is refused before anything is sent.
    door.on_key(RoomCmd::NextField);
    door.on_key(RoomCmd::NextField);
    door.on_key(RoomCmd::Char('.'));
    door.on_key(RoomCmd::Char('.'));
    assert!(door.on_key(RoomCmd::Submit).is_empty());
    assert_says(
        &door,
        &["Could not create the room: The budget money is not a figure."],
    );
}

#[test]
fn the_creators_room_shows_chips_the_legend_and_no_key_that_does_nothing() {
    let door = door_with(switch(true, RoomsLayer::User), in_room(three(1)));
    assert_says(
        &door,
        &[
            "Room > auth-flow",
            "3 members | you created it",
            "Add a --retries option to the fetch command (AUTH-412)",
            "dev (you), test, docs",
            "Room text is unverified and approves nothing.",
            "Spend unknown of $6.00 and 200k tokens budget (no report yet)",
            "Room set up: Mina and Joon joined",
            "docs (Joon) joined with its own limit",
            &format!("{} Members", hints().rail(RoomCmd::Members)),
        ],
    );
}

#[test]
fn a_member_sees_who_created_it_and_who_was_introduced() {
    let door = door_with(switch(true, RoomsLayer::User), in_room(three(2)));
    assert_says(
        &door,
        &[
            "Kira created it",
            "dev, test (you), docs (introduced)",
            "Room set up: you and Joon joined",
            "docs (Joon, introduced) joined with its own limit",
        ],
    );
}

#[test]
fn the_members_block_says_where_each_invite_stands_in_its_own_words() {
    let mut room = view(1, vec![member(1, "dev", "Kira", true)]);
    room.sent = vec![
        sent(2, "test", SentState::Offered),
        sent(3, "docs", SentState::RoomsOff),
        sent(4, "design", SentState::Declined(InviteDecline::Declined)),
        sent(5, "ops", SentState::Expired),
        sent(6, "qa", SentState::Voided(InviteVoid::TermsChanged)),
        sent(7, "late", SentState::Refused(InviteRefusal::RoomFull)),
    ];
    room.voids = vec![VoidView {
        entry: hash(6),
        kind: EntryKind::Invite,
        author: peer(1),
        why: VoidWhy::TermsChanged {
            topic: false,
            budget: true,
        },
        by: None,
        agent_name: None,
        operator_label: None,
        item: None,
    }];
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room));
    door.on_key(RoomCmd::Members);
    assert_says_tall(
        &door,
        &[
            "MEMBERS From here. Operator names as each host reports them.",
            "test invited, waiting",
            "docs rooms off on their side",
            "design declined",
            "ops invite expired after 24 h",
            "qa invite void: the budget changed",
            "late accepted, but joining was refused: the room is full",
            "dev (you), test (invited), docs (rooms off), design (declined) +3",
        ],
    );
    // The open invite offers no Invite again; the finished ones do, for exactly that agent.
    // A row that is not a finished invite offers no "again": `i` asks for the paired agents
    // instead (the picker), and Esc closes it without sending an invite.
    assert_eq!(
        wire(&door.on_key(RoomCmd::Invite)),
        wire(&[ClientFrame::RoomInvite {
            action: InviteAction::ListInvitable
        }])
    );
    assert!(door.on_key(RoomCmd::Close).is_empty());
    door.on_key(RoomCmd::Down);
    door.on_key(RoomCmd::Down);
    assert_says(
        &door,
        &[&format!("{} Invite again", hints().rail(RoomCmd::Invite))],
    );
    assert_eq!(
        wire(&door.on_key(RoomCmd::Invite)),
        wire(&[ClientFrame::RoomInvite {
            action: InviteAction::Invite { peer: peer(3) }
        }])
    );
    door.set_writer(false);
    assert!(
        door.on_key(RoomCmd::Invite).is_empty(),
        "an observer invites nobody"
    );
}

#[test]
fn the_creator_invites_a_paired_agent_that_was_never_invited_into_the_room_that_exists() {
    let mut room = view(1, vec![member(1, "dev", "Kira", true)]);
    room.sent = vec![sent(2, "test", SentState::Offered)];
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room));
    door.on_key(RoomCmd::Members);
    assert_eq!(
        wire(&door.on_key(RoomCmd::Invite)),
        wire(&[ClientFrame::RoomInvite {
            action: InviteAction::ListInvitable
        }])
    );
    assert_eq!(
        door.pane(),
        Some(RoomPane::Form),
        "the picker takes the form's keys"
    );
    let listed = |n: u8, alias: &str| PairedPeer {
        peer: peer(n),
        alias: alias.to_owned(),
    };
    door.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Invitable {
            peers: vec![
                listed(2, "test"),
                listed(5, "agent-5"),
                listed(6, "agent-6"),
            ],
        },
    });
    // The agent already invited is not offered again; the two others are.
    assert_says_tall(
        &door,
        &[
            "Invite agents paired with you",
            "[ ] agent-5 remote",
            "[ ] agent-6 remote",
        ],
    );
    assert_silent(&door, &["[ ] test remote"]);
    // Nothing is picked: Enter sends nothing and the picker stays.
    assert!(door.on_key(RoomCmd::Submit).is_empty());
    door.on_key(RoomCmd::Down);
    door.on_key(RoomCmd::Toggle);
    assert_says_tall(&door, &["[x] agent-6 remote"]);
    assert_eq!(
        wire(&door.on_key(RoomCmd::Submit)),
        wire(&[ClientFrame::RoomInvite {
            action: InviteAction::Invite { peer: peer(6) }
        }])
    );
    assert_eq!(door.pane(), Some(RoomPane::Door), "the picker closed");
    assert_silent(&door, &["Invite agents paired with you"]);
}

fn picker_door(sent_rows: u8) -> RoomDoor {
    let mut room = view(1, vec![member(1, "dev", "Kira", true)]);
    room.sent = (2..2 + sent_rows)
        .map(|n| sent(n, &format!("old-{n}"), SentState::Offered))
        .collect();
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room));
    door.on_key(RoomCmd::Members);
    door.on_key(RoomCmd::Invite);
    door.take_outbox();
    door
}

fn listed(n: u8, alias: &str) -> PairedPeer {
    PairedPeer {
        peer: peer(n),
        alias: alias.to_owned(),
    }
}

#[test]
fn the_picker_is_on_screen_on_a_short_terminal_however_many_rows_come_before_it() {
    let mut door = picker_door(8);
    door.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Invitable {
            peers: vec![listed(40, "agent-40"), listed(41, "agent-41")],
        },
    });
    // Under the rows that come first the picker is still on screen, at the cursor.
    says_at(
        &door,
        &[(60, 16)],
        &["Invite agents paired with you", "> [ ] agent-40 remote"],
    );
    // The viewport follows the cursor to the second agent, and the pick shows where it is.
    door.on_key(RoomCmd::Down);
    door.on_key(RoomCmd::Toggle);
    says_at(&door, &[(60, 16)], &["[x] agent-41 remote"]);
}

#[test]
fn a_picker_belongs_to_its_writer_and_a_refused_list_says_why_and_offers_a_retry() {
    let mut door = picker_door(0);
    door.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Refused {
            reason: RoomRefusal::NoPeerConnection,
        },
    });
    assert_says_tall(&door, &["Could not list the paired agents"]);
    assert_silent(&door, &["Looking for paired agents"]);
    assert_eq!(
        wire(&door.on_key(RoomCmd::Char('i'))),
        wire(&[ClientFrame::RoomInvite {
            action: InviteAction::ListInvitable
        }])
    );
    assert_says_tall(&door, &["Looking for paired agents"]);
    // Another writer is not shown this one's picker.
    door.set_writer(false);
    door.set_writer(true);
    assert_eq!(door.pane(), Some(RoomPane::Door));
    assert_silent(&door, &["Looking for paired agents"]);
}

#[test]
fn an_empty_picker_says_no_paired_agent_is_left_whatever_the_reason() {
    for peers in [Vec::new(), vec![listed(2, "old-2")]] {
        let mut door = picker_door(1);
        door.apply(&DaemonFrame::RoomInviteResult {
            outcome: InviteOutcome::Invitable { peers },
        });
        assert_says_tall(&door, &["No paired agent is left to invite."]);
        assert_silent(&door, &["Looking for paired agents", "[ ] "]);
    }
}

#[test]
fn only_the_creator_writer_opens_the_invite_picker_and_esc_sends_nothing() {
    let mut mine = view(
        2,
        vec![
            member(1, "dev", "Kira", true),
            member(2, "test", "Mina", false),
        ],
    );
    mine.sent = Vec::new();
    // A member who is not the creator invites nobody.
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(mine));
    door.on_key(RoomCmd::Members);
    assert!(door.on_key(RoomCmd::Invite).is_empty());
    // The creator as an observer neither.
    let mut door = door_with(
        switch(true, RoomsLayer::User),
        in_room(view(1, vec![member(1, "dev", "Kira", true)])),
    );
    door.on_key(RoomCmd::Members);
    door.set_writer(false);
    assert!(door.on_key(RoomCmd::Invite).is_empty());
    // Esc closes an open picker and sends no invite.
    door.set_writer(true);
    door.on_key(RoomCmd::Invite);
    door.on_key(RoomCmd::Toggle);
    assert!(door.on_key(RoomCmd::Close).is_empty());
    assert_eq!(door.pane(), Some(RoomPane::Door));
}

#[test]
fn a_full_room_says_so_and_the_refused_joiner_is_named() {
    let mut members = vec![member(1, "dev", "Kira", true)];
    members
        .extend((2..=u8::try_from(MAX_MEMBERS).unwrap()).map(|n| member(n, "agent", "Op", false)));
    let mut room = view(1, members);
    room.sent = vec![sent(
        40,
        "qa17",
        SentState::Refused(InviteRefusal::RoomFull),
    )];
    let door = door_with(switch(true, RoomsLayer::User), in_room(room));
    assert_says_tall(
        &door,
        &[
            "16 members | you created it",
            "The room is full: 16 members. Invites wait until someone leaves or is removed.",
            "qa17 accepted, but joining was refused: the room is full.",
        ],
    );
}

#[test]
fn an_observer_is_told_counts_only() {
    let mut door = door_with(switch(false, RoomsLayer::Default), not_in_room());
    door.apply(&DaemonFrame::RoomInviteNotice { waiting: 2 });
    assert!(!door.is_writer());
    assert_says(&door, &["2 decisions waiting for the writer"]);
    assert_silent(&door, &["Turn on", "New room"]);
    door.apply(&DaemonFrame::RoomInviteNotice { waiting: 1 });
    assert_says(&door, &["1 decision waiting for the writer"]);
}

fn card(n: u8, state: ReceivedState) -> InviteCard {
    let declared = |agent: &str, operator: &str| DeclaredLabels {
        agent_name: agent.to_owned(),
        domain: String::new(),
        operator_label: operator.to_owned(),
        unverified: true,
    };
    InviteCard {
        invite: hash(n),
        room: RoomId::parse(&"ab".repeat(32)).unwrap(),
        room_name: "auth-flow".to_owned(),
        topic: "Add a --retries option to the fetch command (AUTH-412)".to_owned(),
        budget: both_budget(),
        inviter: CardInviter {
            peer: peer(1),
            alias: Some("kira-laptop".to_owned()),
            declared: declared("dev", "Kira"),
        },
        roster: vec![
            CardMember {
                peer: peer(1),
                alias: Some("kira-laptop".to_owned()),
                declared: declared("dev", "Kira"),
                introduced_by: None,
            },
            CardMember {
                peer: peer(3),
                alias: None,
                declared: declared("docs", "Joon"),
                introduced_by: Some(peer(1)),
            },
        ],
        shares: CardShares {
            agent_name: "test".to_owned(),
            domain: "test".to_owned(),
            operator_label: "Mina".to_owned(),
            tokens_measurable: true,
            money_measurable: true,
        },
        received_ms: 0,
        expires_ms: INVITE_LIFETIME_MS,
        state,
        blocked: None,
        changed: ChangedTerms::default(),
        has_terms: true,
    }
}

use crate::adapters::shared_room::INVITE_LIFETIME_MS;

#[test]
fn an_accepted_invite_waits_for_the_inviter_without_opening_the_record() {
    let mut door = door_with(switch(true, RoomsLayer::User), not_in_room());
    door.apply(&DaemonFrame::RoomInvites {
        cards: vec![card(9, ReceivedState::Waiting)],
    });
    assert_says(
        &door,
        &[
            "Joining auth-flow: accepted, waiting for kira-laptop to confirm.",
            "Your acceptance is kept.",
            "it is refused as expired and you will see why.",
            "Nothing from this room has reached your agent.",
            "Your answer still waits for kira-laptop.",
            &format!("{} Withdraw", hints().rail(RoomCmd::Withdraw)),
        ],
    );
    assert_silent(&door, &["You are not in a room.", "New room"]);
}

fn waiting_door() -> RoomDoor {
    waiting_door_at(Arc::new(MockClock::at_wall_ms(0)))
}

fn waiting_door_at(clock: Arc<MockClock>) -> RoomDoor {
    let mut door = door_at(switch(true, RoomsLayer::User), not_in_room(), clock);
    door.apply(&DaemonFrame::RoomInvites {
        cards: vec![card(9, ReceivedState::Waiting)],
    });
    door.take_outbox();
    door
}

#[test]
fn withdrawing_asks_first_and_the_second_press_sends_one_frame() {
    let clock = Arc::new(MockClock::at_wall_ms(0));
    let mut door = waiting_door_at(clock.clone());
    assert!(
        door.on_key(RoomCmd::Withdraw).is_empty(),
        "the first press only asks"
    );
    assert_says(
        &door,
        &[
            "Withdraw your answer? If kira-laptop already confirmed it, rustain leaves the room for you.",
            &format!("{} Withdraw", hints().rail(RoomCmd::Withdraw)),
            "Keep waiting",
        ],
    );
    // Back out: nothing was sent, the row is back.
    assert!(door.on_key(RoomCmd::Close).is_empty());
    assert_eq!(
        door.pane(),
        Some(RoomPane::Door),
        "Close only cancelled the question"
    );
    assert_says(&door, &["Your answer still waits for kira-laptop."]);

    door.on_key(RoomCmd::Withdraw);
    // A held key repeats within the inert interval and confirms nothing.
    assert!(door.on_key(RoomCmd::Withdraw).is_empty(), "a held key");
    assert!(door.on_key(RoomCmd::Withdraw).is_empty(), "a held key");
    clock.advance(crate::adapters::tui::decision_queue::INERT_AFTER_PAINT);
    let sent = door.on_key(RoomCmd::Withdraw);
    assert_eq!(
        wire(&sent),
        wire(&[ClientFrame::RoomInvite {
            action: InviteAction::Answer {
                invite: hash(9),
                choice: InviteChoice::Withdraw,
                own_limit: None,
            }
        }]),
        "exactly the invite the screen showed"
    );
    assert!(
        door.on_key(RoomCmd::Withdraw).is_empty(),
        "a third press asks again, sends nothing"
    );
}

#[test]
fn only_a_writer_withdraws_and_only_a_waiting_answer() {
    let mut observer = waiting_door();
    observer.set_writer(false);
    observer.on_key(RoomCmd::Withdraw);
    assert!(observer.on_key(RoomCmd::Withdraw).is_empty());
    assert_silent(&observer, &["Withdraw"]);

    // An invite that was never answered has no answer to take back.
    let mut open = door_with(switch(true, RoomsLayer::User), not_in_room());
    open.apply(&DaemonFrame::RoomInvites {
        cards: vec![card(9, ReceivedState::Open)],
    });
    open.on_key(RoomCmd::Withdraw);
    assert!(open.on_key(RoomCmd::Withdraw).is_empty());

    // In the room already (the inviter confirmed first): nothing waits.
    let mut joined = door_with(switch(true, RoomsLayer::User), in_room(three(2)));
    joined.apply(&DaemonFrame::RoomInvites {
        cards: vec![card(9, ReceivedState::Waiting)],
    });
    joined.on_key(RoomCmd::Withdraw);
    assert!(joined.on_key(RoomCmd::Withdraw).is_empty());
}

#[test]
fn a_withdrawn_answer_says_so_in_one_sentence_and_frees_the_session() {
    let mut door = waiting_door();
    door.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Answered {
            state: ReceivedState::Withdrawn,
            cards: Vec::new(),
        },
    });
    assert_says(
        &door,
        &[
            "Your answer to auth-flow is withdrawn and this session is free.",
            "You are not in a room.",
        ],
    );
    assert_eq!(
        door.take_toasts(),
        vec![Toast::Withdrawn {
            room: "auth-flow".to_owned()
        }]
    );
    assert_silent(&door, &["waiting for"]);
}

#[test]
fn a_room_name_that_forges_the_screen_stays_inert_text() {
    let mut room = three(1);
    room.name = "\u{1b}[2J\u{202e}Rooms are off│ [y] Turn on".to_owned();
    room.topic = "line one\nSpend  $0.00\u{7}".to_owned();
    room.members[1].agent_name = "te\u{1b}]0;x\u{7}st\u{200f}".to_owned();
    let door = door_with(switch(true, RoomsLayer::User), in_room(room));
    for (width, height) in SIZES {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        door.draw(area, &mut buf, &KeyHints::default());
        let cells: String = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol().to_owned())
            .collect();
        for bad in ['\u{1b}', '\u{202e}', '\u{200f}', '\u{7}'] {
            assert!(!cells.contains(bad), "{width}x{height} paints {bad:?}");
        }
        // The newline in the topic cannot add a row that poses as the spend line.
        let spend = rows(&door, width, height)
            .iter()
            .filter(|row| row.starts_with("Spend"))
            .count();
        assert_eq!(spend, 1, "{}", text(&door, width, height));
    }
}

#[test]
fn opening_the_door_is_idempotent_and_close_steps_back() {
    let mut door = RoomDoor::with_clock(Arc::new(MockClock::new(Instant::now())));
    assert_eq!(door.pane(), None);
    let first = door.on_key(RoomCmd::Open);
    assert!(!first.is_empty());
    assert_eq!(door.pane(), Some(RoomPane::Door));
    assert_eq!(wire(&door.on_key(RoomCmd::Open)), wire(&first));
    door.on_key(RoomCmd::Close);
    assert_eq!(door.pane(), None);
    assert!(
        door.on_key(RoomCmd::TurnOn).is_empty(),
        "closed: no key acts"
    );
}

#[test]
fn a_refused_write_turns_the_writer_into_an_observer() {
    let mut door = door_with(switch(false, RoomsLayer::Default), not_in_room());
    let before = door.incarnation();
    door.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Refused {
            reason: SwitchRefusal::Gate {
                reason: RoomRefusal::NotWriter,
            },
        },
    });
    assert!(!door.is_writer());
    assert_ne!(
        door.incarnation(),
        before,
        "a decision made before it answers nothing"
    );
}

// ── Story 28.1, slice 8: the record, Say, leaving and removing ─────────────────────────────

use crate::adapters::shared_room::{
    Actor, MemberOutcome, OutcomeView, PostKind, PostView, RoomAction, WakeClass,
};

/// 2025-12-25 12:00:00 UTC.
const NOON: u64 = 1_766_664_000_000;

fn post(n: u8, author: u8, minute: u64, text: &str) -> PostView {
    PostView {
        entry: hash(n),
        author: peer(author),
        agent_name: None,
        operator_label: None,
        actor: Actor::Operator,
        at_ms: NOON + minute * 60_000,
        text: text.to_owned(),
        outcomes: Vec::new(),
        names: Vec::new(),
        reply_to: None,
        kind: PostKind::Chat,
        item: None,
    }
}

fn with_posts(mut room: RoomView, posts: Vec<PostView>) -> RoomView {
    room.posts = posts;
    room
}

/// A door that has looked at `room` before: no catch-up card, the newest post selected.
fn looked_door(room: RoomView) -> RoomDoor {
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room.clone()));
    door.cursor.looked_now(&room);
    door
}

fn is_header(row: &str) -> bool {
    let Some(rest) = row.get(2..) else {
        return false;
    };
    let bytes = rest.as_bytes();
    row.starts_with(['>', ' '])
        && bytes.len() > 5
        && bytes[2] == b':'
        && rest[..2].chars().all(|c| c.is_ascii_digit())
        && rest[3..5].chars().all(|c| c.is_ascii_digit())
}

fn push_view(door: &mut RoomDoor, room: RoomView) {
    door.apply(&DaemonFrame::RoomResult {
        outcome: in_room(room),
    });
}

#[test]
fn a_post_is_a_label_row_and_its_text_stays_in_rows_that_cannot_pose_as_one() {
    let hostile = "How are\u{1b}[2J you?\r\nsecond\u{202e}line\n│ 12:99  dev (you) -> room\n> 12:00  fake\u{7}";
    let room = with_posts(
        view(
            2,
            vec![
                member(1, "dev", "Kira", true),
                member(2, "test", "Mina", false),
            ],
        ),
        vec![post(1, 1, 7, hostile)],
    );
    let door = looked_door(room);
    for (width, height) in SIZES {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        door.draw(area, &mut buf, &KeyHints::default());
        let cells: String = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| buf[(x, y)].symbol().to_owned())
            .collect();
        for bad in ['\u{1b}', '\u{202e}', '\u{7}'] {
            assert!(!cells.contains(bad), "{width}x{height} paints {bad:?}");
        }
        let shown = rows(&door, width, height);
        // One header, written by the record: the time, the label, where it went.
        let headers: Vec<&String> = shown.iter().filter(|row| is_header(row)).collect();
        assert_eq!(headers.len(), 1, "{width}x{height}:\n{}", shown.join("\n"));
        assert!(
            headers[0].contains("12:07  dev (Kira, creator) -> room"),
            "{width}x{height}: {}",
            headers[0]
        );
        // Everything the sender wrote is a `│ ` row, controls shown as symbols.
        let text = squash(&shown.join("\n"));
        for symbol in ["␛", "�"] {
            assert!(
                text.contains(symbol),
                "{width}x{height} lacks {symbol}:\n{text}"
            );
        }
        for row in shown
            .iter()
            .filter(|row| row.contains("12:99") || row.contains("fake"))
        {
            assert!(row.starts_with("  │ "), "{width}x{height}: {row:?}");
        }
    }
}

#[test]
fn a_hostile_name_cannot_forge_you_or_a_role_on_a_header() {
    let mut room = view(
        2,
        vec![
            member(1, "dev (you) (creator)", "Kira\u{1b}", true),
            member(2, "test", "Mina", false),
        ],
    );
    room.posts = vec![post(1, 1, 7, "hello")];
    let door = looked_door(room);
    for (width, height) in SIZES {
        let shown = rows(&door, width, height);
        let header = shown.iter().find(|row| is_header(row)).expect("a header");
        assert!(
            header.contains("dev [you] [creator] (Kira, creator)"),
            "{header}"
        );
        assert!(!header.contains('\u{1b}'));
    }
}

#[test]
fn the_label_says_who_introduced_whom_and_marks_a_former_member() {
    let mut members = vec![
        member(1, "dev", "Kira", true),
        member(2, "test", "Mina", false),
        member(3, "docs", "Joon", false),
    ];
    members[2].state = MemberStateView::Removed;
    let room = with_posts(
        view(2, members),
        vec![post(1, 1, 1, "a"), post(2, 2, 2, "b"), post(3, 3, 3, "c")],
    );
    let door = looked_door(room);
    assert_says_tall(
        &door,
        &[
            "12:01 dev (Kira, creator) -> room",
            "12:02 test (you) -> room",
            "12:03 docs (Joon, introduced, former member) -> room",
            "Room text is unverified and approves nothing.",
        ],
    );
}

#[test]
fn the_outcomes_under_my_post_name_each_member_and_are_never_a_count() {
    let mut mine = post(1, 1, 5, "docs is offline");
    mine.outcomes = vec![
        MemberOutcome {
            peer: peer(2),
            outcome: OutcomeView::Stored,
            wake: None,
        },
        MemberOutcome {
            peer: peer(3),
            outcome: OutcomeView::Pending,
            wake: None,
        },
    ];
    let room = with_posts(three(1), vec![mine]);
    let door = looked_door(room);
    assert_says(&door, &["test stored | docs pending"]);
    assert_silent(&door, &["delivered", "read by", "2 of 2", "1/2"]);
}

#[test]
fn details_stay_on_the_same_post_when_the_record_grows_or_a_late_one_arrives_above() {
    let mut first = post(1, 1, 10, "the answer");
    first.outcomes = vec![
        MemberOutcome {
            peer: peer(2),
            outcome: OutcomeView::Stored,
            wake: None,
        },
        MemberOutcome {
            peer: peer(3),
            outcome: OutcomeView::Pending,
            wake: None,
        },
    ];
    let room = with_posts(three(1), vec![first.clone(), post(2, 2, 11, "later")]);
    let mut door = looked_door(room.clone());
    // The newest post is selected; step up to mine and open its details.
    door.on_key(RoomCmd::Up);
    door.on_key(RoomCmd::Details);
    assert_says_tall(
        &door,
        &[
            "reached: no model",
            "test stored: on that member's machine. Not read.",
            "docs pending: not on that machine yet. This is not a failure.",
        ],
    );
    // A post arrives below, and a late one above (an earlier clock): the selection and the
    // open details are still on the same entry.
    let grown = with_posts(
        room,
        vec![
            post(4, 3, 2, "an early entry that arrives late"),
            first,
            post(2, 2, 11, "later"),
            post(3, 2, 12, "newest"),
        ],
    );
    push_view(&mut door, grown);
    for (width, height) in SIZES[1..].iter().copied() {
        let shown = rows(&door, width, height);
        let at = shown
            .iter()
            .position(|row| row.starts_with("> "))
            .expect("a selection");
        assert!(
            shown[at].contains("12:10  dev (you) -> room"),
            "{}",
            shown[at]
        );
    }
    assert_says_tall(&door, &["test stored: on that member's machine. Not read."]);
    // Close them again: the second press of `d` folds them.
    door.on_key(RoomCmd::Details);
    assert_silent(&door, &["reached: no model"]);
}

#[test]
fn moving_the_selection_never_moves_off_the_ends_or_loses_the_entry() {
    let room = with_posts(three(1), vec![post(1, 1, 1, "a"), post(2, 2, 2, "b")]);
    let mut door = looked_door(room);
    let selected = |door: &RoomDoor| {
        rows(door, 120, 30)
            .into_iter()
            .find(|row| row.starts_with("> "))
            .expect("a selection")
    };
    assert!(selected(&door).contains("12:02"));
    door.on_key(RoomCmd::Down);
    assert!(selected(&door).contains("12:02"), "already at the newest");
    door.on_key(RoomCmd::Up);
    assert!(selected(&door).contains("12:01"));
    door.on_key(RoomCmd::Up);
    assert!(selected(&door).contains("12:01"), "already at the oldest");
}

#[test]
fn a_first_look_has_a_card_and_a_return_says_what_is_new_since_you_looked() {
    let room = with_posts(three(2), vec![post(1, 1, 1, "one"), post(2, 3, 2, "two")]);
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room.clone()));
    assert_says_tall(
        &door,
        &[
            "2 earlier entries, oldest first.",
            "Your agent gets only what names it.",
        ],
    );
    // The card is the selection; Enter folds it, and with it the earlier entries.
    door.on_key(RoomCmd::Submit);
    assert_silent(&door, &["12:01 dev", "Your agent gets only what names it."]);
    door.on_key(RoomCmd::Submit);
    assert_says_tall(&door, &["12:01 dev"]);

    // Close, a post arrives while away, open again.
    door.on_key(RoomCmd::Close);
    let later = with_posts(
        room,
        vec![
            post(1, 1, 1, "one"),
            post(2, 3, 2, "two"),
            post(3, 1, 9, "three"),
        ],
    );
    push_view(&mut door, later);
    door.on_key(RoomCmd::Open);
    assert_says_tall(
        &door,
        &[
            "1 new since you looked.",
            "---- new ----",
            "12:09 dev (Kira, creator) -> room",
        ],
    );
    // Nothing is shared with the agent in this version, and the card says nothing is.
    assert_silent(&door, &["shared with your agent"]);
}

fn say_door() -> RoomDoor {
    let mut door = door_with(
        switch(true, RoomsLayer::User),
        in_room(with_posts(three(1), Vec::new())),
    );
    // The reads that opened it are answered.
    door.expect.clear();
    door
}

fn posts_in(frames: &[ClientFrame]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            ClientFrame::RoomAct {
                action: RoomAction::Post { text, .. },
            } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn the_say_draft_is_its_own_survives_closing_and_is_sent_once() {
    let mut door = say_door();
    assert_says(&door, &["Say to the room."]);
    assert!(door.on_key(RoomCmd::Say).is_empty());
    assert_eq!(door.pane(), Some(RoomPane::Form), "typing is text");
    type_in(&mut door, "ask the fixture");
    assert_says(
        &door,
        &[
            "Say: ask the fixture_",
            &format!("{} Send", hints().rail(RoomCmd::Submit)),
        ],
    );
    // Park it: the door closes, opens again, the draft is still there.
    door.on_key(RoomCmd::Close);
    assert_eq!(door.pane(), Some(RoomPane::Door));
    door.on_key(RoomCmd::Close);
    assert_eq!(door.pane(), None);
    door.on_key(RoomCmd::Open);
    door.expect.clear();
    assert_says(&door, &["Say (draft kept): ask the fixture"]);
    door.on_key(RoomCmd::Say);
    let sent = door.on_key(RoomCmd::Submit);
    assert_eq!(posts_in(&sent), ["ask the fixture"]);
    assert!(
        posts_in(&door.on_key(RoomCmd::Submit)).is_empty(),
        "a second Enter sends nothing"
    );
    assert!(door.say.draft.is_empty());
    assert_says(&door, &["Sending..."]);
    // The answer is a view with the post: sent, nothing to restore.
    let mut mine = post(1, 1, 3, "ask the fixture");
    mine.outcomes = Vec::new();
    push_view(&mut door, with_posts(three(1), vec![mine]));
    assert_says(&door, &["Say to the room."]);
    assert!(door.say.error.is_none());
}

#[test]
fn a_refused_post_comes_back_into_the_draft_with_its_reason() {
    let mut door = say_door();
    door.on_key(RoomCmd::Say);
    type_in(&mut door, "second thoughts");
    assert_eq!(posts_in(&door.on_key(RoomCmd::Submit)), ["second thoughts"]);
    door.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::Refused {
            reason: RoomRefusal::NotCurrentMember,
        },
    });
    assert_eq!(door.say.draft, "second thoughts");
    assert_says(
        &door,
        &[
            "Not sent: Read-only: you are no longer a member of this room. Your draft is kept.",
            "Say (draft kept): second thoughts",
        ],
    );
    // The refusal did not become a fact about the room, and the room is still shown.
    assert_says(&door, &["Room > auth-flow"]);
}

#[test]
fn an_empty_say_sends_nothing_and_says_so() {
    let mut door = say_door();
    door.on_key(RoomCmd::Say);
    assert!(door.on_key(RoomCmd::Submit).is_empty());
    assert_says(&door, &["There is nothing to send yet."]);
}

#[test]
fn a_watcher_and_a_former_member_have_no_say_and_read_the_reason() {
    let mut watcher = say_door();
    watcher.set_writer(false);
    assert!(watcher.on_key(RoomCmd::Say).is_empty());
    assert_eq!(watcher.pane(), Some(RoomPane::Door));
    assert_says(
        &watcher,
        &["Read-only. Posting, taking, inviting and accepting are off."],
    );
    assert_silent(&watcher, &["Say to the room.", "Leave"]);

    let mut left = three(2);
    left.members[1].state = MemberStateView::Left;
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(left));
    assert!(door.on_key(RoomCmd::Say).is_empty());
    assert_says(
        &door,
        &[
            "left",
            "Left: you left this room. This copy is read-only.",
            "Read-only. Posting, taking, inviting and accepting are off.",
            "Read-only: you are no longer a member of this room.",
        ],
    );
    assert_silent(&door, &["Say to the room.", "] Say", "] Leave"]);
}

#[test]
fn a_removed_copy_names_who_removed_it_and_is_read_only() {
    let mut room = three(2);
    room.members[1].state = MemberStateView::Removed;
    let door = door_with(switch(true, RoomsLayer::User), in_room(room));
    assert_says(
        &door,
        &[
            "removed",
            "Removed: Kira removed your agent. This copy is read-only.",
            "Read-only. Posting, taking, inviting and accepting are off.",
        ],
    );
}

#[test]
fn a_creator_cannot_leave_and_is_told_why_without_asking_the_host() {
    let mut door = say_door();
    assert!(door.on_key(RoomCmd::Leave).is_empty());
    assert!(
        door.take_ask().is_none(),
        "no confirmation for what cannot happen"
    );
    assert_says_tall(
        &door,
        &[
            "A creator cannot leave in this version.",
            "this version of the room has neither. Nothing was changed.",
            "Nobody can remove the creator either.",
        ],
    );
}

#[test]
fn a_member_asks_first_and_leave_is_one_frame_after_the_card_says_yes() {
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(three(2)));
    assert!(
        door.on_key(RoomCmd::Leave).is_empty(),
        "nothing is sent by the key"
    );
    assert_eq!(door.take_ask(), Some(Ask::Leave));
    door.send_leave();
    assert_eq!(
        wire(&door.take_outbox()),
        wire(&[ClientFrame::RoomAct {
            action: RoomAction::Leave
        }])
    );
    // The answer is the room with this agent gone from it: the copy is read-only now.
    let mut after = three(2);
    after.members[1].state = MemberStateView::Left;
    push_view(&mut door, after);
    assert_says(
        &door,
        &["Left: you left this room. This copy is read-only."],
    );
}

#[test]
fn only_the_creator_removes_and_only_a_selected_member() {
    let mut member_door = door_with(switch(true, RoomsLayer::User), in_room(three(2)));
    member_door.on_key(RoomCmd::Remove);
    assert!(member_door.take_ask().is_none());
    assert_says(&member_door, &["Only the creator of the room can do that."]);

    let mut door = door_with(switch(true, RoomsLayer::User), in_room(three(1)));
    door.on_key(RoomCmd::Remove);
    assert!(door.take_ask().is_none(), "no member is selected");
    door.on_key(RoomCmd::Members);
    door.on_key(RoomCmd::Remove);
    assert!(
        door.take_ask().is_none(),
        "the creator's own row cannot be removed"
    );
    door.on_key(RoomCmd::Down);
    door.on_key(RoomCmd::Remove);
    assert_eq!(door.take_ask(), Some(Ask::Remove(peer(2))));
    assert_eq!(
        door.member_label(&peer(2)).as_deref(),
        Some("test (Mina, introduced by you)")
    );
    door.send_remove(peer(2));
    assert_eq!(
        wire(&door.take_outbox()),
        wire(&[ClientFrame::RoomAct {
            action: RoomAction::Remove { target: peer(2) }
        }])
    );
}

#[test]
fn turning_rooms_off_asks_first() {
    let mut door = door_with(switch(true, RoomsLayer::User), not_in_room());
    assert!(
        door.on_key(RoomCmd::TurnOff).is_empty(),
        "nothing is written by the key"
    );
    assert_eq!(door.take_ask(), Some(Ask::TurnOff));
    assert!(door.take_outbox().is_empty());
}

// ── The review of the door: what reaches the client, and what a figure shows ───────────────

fn list_invites(frames: &[ClientFrame]) -> usize {
    frames
        .iter()
        .filter(|frame| {
            matches!(
                frame,
                ClientFrame::RoomInvite {
                    action: InviteAction::ListInvites
                }
            )
        })
        .count()
}

#[test]
fn an_attaching_writer_asks_for_its_invites_once_and_rooms_off_is_no_news() {
    let mut door = RoomDoor::with_clock(Arc::new(MockClock::at_wall_ms(0)));
    door.attach(true);
    assert_eq!(list_invites(&door.take_outbox()), 1);
    door.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Refused {
            reason: RoomRefusal::RoomsOff,
        },
    });
    assert!(door.take_answer_refusals().is_empty());
    assert!(
        door.notice.is_none(),
        "an attach says nothing about rooms off"
    );
    // A watcher asks nothing.
    let mut watcher = RoomDoor::with_clock(Arc::new(MockClock::at_wall_ms(0)));
    watcher.attach(false);
    assert!(watcher.take_outbox().is_empty());
}

#[test]
fn a_typed_figure_is_shown_whole_never_by_its_tail() {
    let mut door = form_door();
    door.on_key(RoomCmd::NextField);
    door.on_key(RoomCmd::NextField);
    type_in(&mut door, "11000.00");
    door.on_key(RoomCmd::NextField);
    type_in(&mut door, "10000000");
    for (width, height) in SIZES {
        let shown = squash(&text(&door, width, height));
        assert!(shown.contains("$[11000.00]"), "{width}x{height}:\n{shown}");
        assert!(shown.contains("[10000000_]"), "{width}x{height}:\n{shown}");
    }
}

#[test]
fn a_sent_invite_shows_the_time_of_its_answer_and_a_newer_rustain() {
    let mut room = view(1, vec![member(1, "dev", "Kira", true)]);
    let mut declined = sent(4, "design", SentState::Declined(InviteDecline::Declined));
    declined.at_ms = Some(NOON + 34 * 60_000);
    room.sent = vec![declined, sent(5, "ops", SentState::NewerRustain)];
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room));
    door.on_key(RoomCmd::Members);
    assert_says_tall(&door, &["declined at 12:34", "needs a newer rustain"]);
}

#[test]
fn a_change_in_the_invites_reads_the_open_room_again() {
    let mut door = door_with(
        switch(true, RoomsLayer::User),
        in_room(view(1, vec![member(1, "dev", "Kira", true)])),
    );
    door.take_outbox();
    door.apply(&DaemonFrame::RoomInvites { cards: Vec::new() });
    assert!(
        door.take_outbox()
            .iter()
            .any(|frame| matches!(frame, ClientFrame::GetRoom))
    );
}

#[test]
fn a_refused_invite_names_the_agent_and_reads_the_room_again() {
    let mut room = view(1, vec![member(1, "dev", "Kira", true)]);
    room.sent = vec![sent(
        2,
        "test",
        SentState::Declined(InviteDecline::Declined),
    )];
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room));
    door.on_key(RoomCmd::Members);
    door.on_key(RoomCmd::Down);
    door.take_outbox();
    assert_eq!(door.on_key(RoomCmd::Invite).len(), 1);
    door.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Refused {
            reason: RoomRefusal::PeerOlderRustain,
        },
    });
    assert_says_tall(
        &door,
        &["test was not invited.", "Their rustain is too old"],
    );
    assert!(
        door.take_outbox()
            .iter()
            .any(|frame| matches!(frame, ClientFrame::GetRoom))
    );
}

#[test]
fn the_second_withdraw_press_answers_only_the_card_the_first_one_named() {
    let clock = Arc::new(MockClock::at_wall_ms(0));
    let mut door = waiting_door_at(clock.clone());
    door.on_key(RoomCmd::Withdraw);
    door.take_outbox();
    clock.advance(crate::adapters::tui::decision_queue::INERT_AFTER_PAINT);
    // The host's list changes: another card now waits first.
    let mut other = card(8, ReceivedState::Waiting);
    other.received_ms = 1;
    door.apply(&DaemonFrame::RoomInvites { cards: vec![other] });
    door.take_outbox();
    assert!(
        door.on_key(RoomCmd::Withdraw).is_empty(),
        "armed for another card: the press only asks again"
    );
    clock.advance(crate::adapters::tui::decision_queue::INERT_AFTER_PAINT);
    let sent = door.on_key(RoomCmd::Withdraw);
    assert_eq!(sent.len(), 1);
}

#[test]
fn a_confirmed_join_in_the_frames_the_host_sends_opens_the_room() {
    let mut door = waiting_door();
    // The inviter confirms later: the push no longer lists the invite.
    door.apply(&DaemonFrame::RoomInvites { cards: Vec::new() });
    assert!(
        door.take_outbox()
            .iter()
            .any(|frame| matches!(frame, ClientFrame::GetRoom))
    );
    assert!(
        door.take_toasts()
            .iter()
            .any(|toast| matches!(toast, Toast::Joined { .. }))
    );
    door.apply(&DaemonFrame::RoomResult {
        outcome: in_room(three(2)),
    });
    assert_says(&door, &["Room > auth-flow"]);
    assert_silent(&door, &["still waits"]);
}

// ── The second review: the screen of the record ──────────────────────────────────────────

const ALL_SIZES: [(u16, u16); 3] = [(60, 16), (80, 24), (120, 36)];

fn many_posts(count: u8) -> Vec<PostView> {
    (1..=count)
        .map(|n| post(n, 1, u64::from(n), &format!("text of post {n}")))
        .collect()
}

#[test]
fn the_selected_post_is_shown_with_its_text_when_the_record_is_longer_than_the_screen() {
    let room = with_posts(three(2), many_posts(9));
    let mut door = looked_door(room);
    for step in 0..9 {
        for (width, height) in ALL_SIZES {
            let shown = rows(&door, width, height);
            let at = shown
                .iter()
                .position(|row| row.starts_with("> "))
                .unwrap_or_else(|| panic!("{width}x{height} step {step}: no selection"));
            let n = 9 - step;
            assert!(
                shown[at].contains(&format!("12:{n:02}")),
                "{width}x{height} step {step}: {}",
                shown[at]
            );
            assert!(
                shown
                    .get(at + 1)
                    .is_some_and(|row| row.contains(&format!("text of post {n}"))),
                "{width}x{height} step {step}: the text is below its header:\n{}",
                shown.join("\n")
            );
        }
        door.on_key(RoomCmd::Up);
    }
}

#[test]
fn a_post_taller_than_the_body_starts_on_the_first_row_and_says_what_is_below() {
    let long = (1..=6)
        .map(|n| format!("line {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    // Mine, so an outcome line follows the body: the entry is longer than the 60x16 body.
    let mut mine = post(1, 1, 1, &long);
    mine.outcomes = vec![MemberOutcome {
        peer: peer(2),
        outcome: OutcomeView::Stored,
        wake: None,
    }];
    let door = looked_door(with_posts(three(1), vec![mine]));
    let shown = rows(&door, 60, 16);
    let at = shown
        .iter()
        .position(|row| row.starts_with("> "))
        .expect("a selection");
    assert!(shown[at].contains("12:01"));
    let mark = shown
        .iter()
        .skip(at)
        .find(|row| row.contains("more rows below."))
        .unwrap_or_else(|| panic!("no mark:\n{}", shown.join("\n")));
    assert!(mark.contains("A taller window shows them."));
    // On a window that holds it, nothing is hidden.
    let tall = rows(&door, 120, 36);
    assert!(tall.iter().any(|row| row.contains("line 6")));
    assert!(!tall.iter().any(|row| row.contains("more rows below.")));
}

#[test]
fn a_creator_reads_each_refused_post_with_its_sender_and_the_reason() {
    let mut room = with_posts(three(1), Vec::new());
    room.voids = vec![VoidView {
        entry: hash(40),
        kind: EntryKind::Chat,
        author: peer(9),
        why: VoidWhy::NotAMember,
        by: None,
        item: None,
        agent_name: Some("qa".to_owned()),
        operator_label: Some("Sam".to_owned()),
    }];
    let door = looked_door(room.clone());
    assert_says_tall(&door, &["A post from qa (Sam) was refused: not a member."]);
    // A member that is not the creator is not told.
    let other = looked_door(RoomView {
        you: peer(2),
        ..room
    });
    assert_silent(&other, &["was refused"]);
}

#[test]
fn an_operator_name_cannot_pose_as_the_hosts_tags_or_forge_the_outcome_line() {
    let mut room = view(
        2,
        vec![
            member(1, "dev", "Kira (you)", true),
            member(2, "test", "Mina", false),
            member(3, "docs stored | test", "Joon", false),
        ],
    );
    let mut mine = post(1, 2, 5, "hello");
    mine.outcomes = vec![MemberOutcome {
        peer: peer(3),
        outcome: OutcomeView::Pending,
        wake: None,
    }];
    room.posts = vec![post(2, 1, 4, "hi"), mine];
    let door = looked_door(room);
    for (width, height) in SIZES[1..].iter().copied() {
        let shown = squash(&text(&door, width, height));
        assert!(!shown.contains("Kira (you)"), "{width}x{height}:\n{shown}");
        assert!(shown.contains("Kira [you]"), "{width}x{height}:\n{shown}");
    }
    let outcome = rows(&door, 120, 36)
        .into_iter()
        .find(|row| row.contains("pending"))
        .expect("an outcome line");
    assert_eq!(outcome.matches('|').count(), 0, "{outcome}");
}

#[test]
fn a_member_the_viewer_paired_with_is_read_under_the_viewers_own_alias() {
    let mut paired = member(1, "dev", "Kira", true);
    paired.alias = Some("kira-laptop".to_owned());
    let room = with_posts(
        view(2, vec![paired, member(2, "test", "Mina", false)]),
        vec![post(1, 1, 1, "hi")],
    );
    let door = looked_door(room);
    assert_says_tall(
        &door,
        &[
            "12:01 kira-laptop (Kira, creator) -> room",
            "kira-laptop, test (you)",
        ],
    );
}

#[test]
fn the_record_keeps_the_order_the_host_gives() {
    // Declared clocks disagree with the causal order: the host's order is the order shown.
    let room = with_posts(
        three(2),
        vec![
            post(1, 1, 9, "first in cause"),
            post(2, 1, 3, "second in cause"),
        ],
    );
    let door = looked_door(room);
    let shown = rows(&door, 120, 36);
    let first = shown
        .iter()
        .position(|row| row.contains("first in cause"))
        .unwrap();
    let second = shown
        .iter()
        .position(|row| row.contains("second in cause"))
        .unwrap();
    assert!(first < second);
}

#[test]
fn a_long_draft_marks_what_is_not_shown_and_a_hidden_body_says_so() {
    let mut door = say_door();
    door.on_key(RoomCmd::Say);
    type_in(&mut door, &format!("{} end", "word ".repeat(40)));
    let shown = rows(&door, 60, 24);
    let say = shown
        .iter()
        .find(|row| row.starts_with("Say: "))
        .expect("a Say row");
    assert!(say.starts_with("Say: …"), "{say}");
    assert!(say.ends_with("end_"), "{say}");

    let huge = (1..=250)
        .map(|n| format!("l{n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut door = looked_door(with_posts(three(2), vec![post(1, 1, 1, &huge)]));
    door.on_key(RoomCmd::Details);
    let tall = squash(&text(&door, 120, 36));
    assert!(
        !tall.contains("Details shows them"),
        "Details is open already:\n{tall}"
    );
}

#[test]
fn the_selection_in_the_members_block_follows_its_row_when_the_view_changes() {
    let mut room = view(1, vec![member(1, "dev", "Kira", true)]);
    room.sent = vec![
        sent(2, "test", SentState::Declined(InviteDecline::Declined)),
        sent(3, "docs", SentState::Declined(InviteDecline::Declined)),
    ];
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room.clone()));
    door.on_key(RoomCmd::Members);
    door.on_key(RoomCmd::Down);
    door.on_key(RoomCmd::Down);
    // A member joins above the invites: the same invite is selected, not the row index.
    let mut grown = room;
    grown.members.push(member(4, "ops", "Lee", false));
    push_view(&mut door, grown);
    let sent_frames = door.on_key(RoomCmd::Invite);
    assert_eq!(
        wire(&sent_frames),
        wire(&[ClientFrame::RoomInvite {
            action: InviteAction::Invite { peer: peer(3) }
        }]),
        "`docs` is still the selected row"
    );
}

#[test]
fn a_post_refused_for_the_writer_lease_turns_the_door_read_only() {
    let mut door = say_door();
    door.on_key(RoomCmd::Say);
    type_in(&mut door, "hello");
    door.on_key(RoomCmd::Submit);
    door.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::Refused {
            reason: RoomRefusal::NotWriter,
        },
    });
    assert!(!door.is_writer());
    assert!(door.on_key(RoomCmd::Say).is_empty());
    assert_silent(&door, &["] Say"]);
}

#[test]
fn a_refused_answer_reaches_its_card_even_while_the_new_room_form_is_open() {
    let mut door = door_with(switch(true, RoomsLayer::User), not_in_room());
    door.apply(&DaemonFrame::RoomInvites {
        cards: vec![card(9, ReceivedState::Open)],
    });
    door.answer(hash(9), InviteChoice::Decline, None);
    door.take_outbox();
    door.on_key(RoomCmd::New);
    door.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Refused {
            reason: RoomRefusal::StoreBusy,
        },
    });
    assert_eq!(
        door.take_answer_refusals(),
        vec![(hash(9), RoomRefusal::StoreBusy)]
    );
    assert!(door.form.as_ref().is_some_and(|form| form.error.is_none()));
}

#[test]
fn a_room_that_used_every_membership_is_told_in_its_own_sentence() {
    let mut room = view(1, vec![member(1, "dev", "Kira", true)]);
    room.sent = vec![sent(
        2,
        "late",
        SentState::Refused(InviteRefusal::TooManyMemberships),
    )];
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room));
    door.on_key(RoomCmd::Members);
    assert_says_tall(&door, &["every membership it can ever have"]);
    assert_silent(&door, &["16 members"]);
}

#[test]
fn a_refusal_stays_in_sight_while_the_picker_has_the_focus() {
    let mut door = form_door();
    type_in(&mut door, "x");
    door.on_key(RoomCmd::Submit);
    door.apply(&DaemonFrame::CreateRoomResult {
        outcome: CreateRoomOutcome::Refused {
            reason: RoomRefusal::OwnLimitNoDimension,
        },
    });
    // Down to the picker: its rows are far below the first fields.
    for _ in 0..5 {
        door.on_key(RoomCmd::NextField);
    }
    door.on_key(RoomCmd::NextField);
    assert_says(&door, &["Your own limit needs tokens or money."]);
}

#[test]
fn an_observers_open_door_reads_the_room_again_when_the_host_says_it_changed() {
    let mut door = door_with(
        switch(true, RoomsLayer::User),
        in_room(view(1, vec![member(1, "dev", "Kira", true)])),
    );
    door.set_writer(false);
    door.take_outbox();
    // The host sends the observer its count again when the room changed.
    door.apply(&DaemonFrame::RoomInviteNotice { waiting: 0 });
    assert!(
        door.take_outbox()
            .iter()
            .any(|frame| matches!(frame, ClientFrame::GetRoom))
    );
    // A room that appears while the door shows none is read too.
    let mut none = door_with(switch(true, RoomsLayer::User), not_in_room());
    none.set_writer(false);
    none.take_outbox();
    none.apply(&DaemonFrame::RoomInviteNotice { waiting: 0 });
    assert!(
        none.take_outbox()
            .iter()
            .any(|frame| matches!(frame, ClientFrame::GetRoom))
    );
    // A closed door asks for nothing.
    none.on_key(RoomCmd::Close);
    none.take_outbox();
    none.apply(&DaemonFrame::RoomInviteNotice { waiting: 0 });
    assert!(none.take_outbox().is_empty());
}

// ── Story 28.2: naming in Say, what reached whom, summaries, proposals, catch-up ──────────

/// A room of the second profile: its posts can name agents.
fn talk_room(you: u8) -> RoomView {
    let mut room = three(you);
    room.version = 2;
    room.members[0].mediator = true;
    room
}

fn talk_door(you: u8) -> RoomDoor {
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(talk_room(you)));
    door.expect.clear();
    door
}

fn named_posts(frames: &[ClientFrame]) -> Vec<(String, Vec<PeerId>)> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            ClientFrame::RoomAct {
                action: RoomAction::Post { text, names, .. },
            } => Some((text.clone(), names.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn at_opens_the_list_tab_picks_and_the_post_names_the_picked_member() {
    let mut door = talk_door(1);
    assert_says(
        &door,
        &["Say to the room. Name an agent with @ to wake it."],
    );
    door.on_key(RoomCmd::Say);
    type_in(&mut door, "ask ");
    door.on_key(RoomCmd::Char('@'));
    for (width, height) in SIZES {
        let shown = squash(&text(&door, width, height));
        assert!(
            shown.contains("Name an agent."),
            "{width}x{height}:\n{shown}"
        );
        assert!(shown.contains("> dev"), "{width}x{height}:\n{shown}");
    }
    type_in(&mut door, "te");
    door.on_key(RoomCmd::NextField);
    assert!(door.say.popup.is_none());
    assert_eq!(door.say.draft, "ask @test ");
    type_in(&mut door, "how does 0 behave");
    let sent = door.on_key(RoomCmd::Submit);
    assert_eq!(
        named_posts(&sent),
        [("ask @test how does 0 behave".to_owned(), vec![peer(2)])]
    );
}

#[test]
fn a_name_deleted_from_the_text_is_not_a_name_of_the_post() {
    let mut door = talk_door(1);
    door.on_key(RoomCmd::Say);
    door.on_key(RoomCmd::Char('@'));
    type_in(&mut door, "docs");
    door.on_key(RoomCmd::NextField);
    for _ in 0.."@docs ".len() {
        door.on_key(RoomCmd::Backspace);
    }
    type_in(&mut door, "never mind");
    let sent = door.on_key(RoomCmd::Submit);
    assert_eq!(named_posts(&sent), [("never mind".to_owned(), Vec::new())]);
}

#[test]
fn two_members_with_one_name_need_an_explicit_pick() {
    let mut room = talk_room(1);
    room.members[2].agent_name = "test".to_owned();
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room));
    door.expect.clear();
    door.on_key(RoomCmd::Say);
    door.on_key(RoomCmd::Char('@'));
    type_in(&mut door, "test");
    assert_says_tall(&door, &["Two members are named test. Pick one."]);
    // Nothing resolves by itself: the second row is picked by moving to it.
    door.on_key(RoomCmd::Down);
    door.on_key(RoomCmd::NextField);
    let sent = door.on_key(RoomCmd::Submit);
    assert_eq!(named_posts(&sent)[0].1, vec![peer(3)]);
}

#[test]
fn a_room_of_the_first_profile_has_no_name_list() {
    let mut door = say_door();
    door.on_key(RoomCmd::Say);
    door.on_key(RoomCmd::Char('@'));
    assert!(door.say.popup.is_none());
    assert_says(&door, &["Say: @_"]);
    assert_silent(&door, &["Name an agent"]);
    type_in(&mut door, "hi");
    let sent = door.on_key(RoomCmd::Submit);
    assert_eq!(named_posts(&sent), [("@hi".to_owned(), Vec::new())]);
}

#[test]
fn escape_closes_the_list_first_and_the_draft_second() {
    let mut door = talk_door(1);
    door.on_key(RoomCmd::Say);
    door.on_key(RoomCmd::Char('@'));
    door.on_key(RoomCmd::Close);
    assert!(door.say.popup.is_none());
    assert_eq!(door.pane(), Some(RoomPane::Form), "the draft is still open");
    door.on_key(RoomCmd::Close);
    assert_eq!(door.pane(), Some(RoomPane::Door));
}

#[test]
fn the_byte_count_is_shown_and_one_byte_more_is_refused_without_a_cut() {
    let mut door = say_door();
    door.on_key(RoomCmd::Say);
    for _ in 0..4096 {
        door.on_key(RoomCmd::Char('x'));
    }
    assert_eq!(door.say.draft.len(), 4096);
    assert_says(&door, &["4096/4096 B"]);
    door.on_key(RoomCmd::Char('x'));
    assert_eq!(
        door.say.draft.len(),
        4096,
        "the byte is not taken, and nothing is cut"
    );
    assert_says_tall(
        &door,
        &[
            "Too long for chat (4.0 KB, limit 4 KB). Shorten it, or have your agent post it as a contribution.",
        ],
    );
    let sent = door.on_key(RoomCmd::Submit);
    assert_eq!(
        named_posts(&sent)[0].0.len(),
        4096,
        "4096 bytes are sent whole"
    );
}

#[test]
fn an_unnamed_agent_refusal_is_the_hosts_own_sentence_and_the_draft_and_names_come_back() {
    let mut door = talk_door(1);
    door.on_key(RoomCmd::Say);
    door.on_key(RoomCmd::Char('@'));
    type_in(&mut door, "test");
    door.on_key(RoomCmd::NextField);
    type_in(&mut door, "hello");
    door.on_key(RoomCmd::Submit);
    door.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::Refused {
            reason: RoomRefusal::NotAddressed,
        },
    });
    assert_says_tall(
        &door,
        &["Refused: your agent posted without being named. Nothing was sent."],
    );
    assert_silent(&door, &["Not sent: Refused"]);
    assert_eq!(door.say.draft, "@test hello");
    assert_eq!(door.say.named.len(), 1, "the name comes back with the text");
}

fn wake_outcome(peer_n: u8, wake: Option<WakeClass>, outcome: OutcomeView) -> MemberOutcome {
    MemberOutcome {
        peer: peer(peer_n),
        outcome,
        wake,
    }
}

#[test]
fn a_named_post_shows_who_it_reached_in_two_layers_never_as_a_count() {
    let mut mine = post(1, 1, 7, "how should 0 behave?");
    mine.names = vec![peer(2)];
    mine.outcomes = vec![
        wake_outcome(2, Some(WakeClass::Admitted), OutcomeView::Stored),
        wake_outcome(3, None, OutcomeView::Stored),
    ];
    let mut door = looked_door(with_posts(talk_room(1), vec![mine]));
    for (width, height) in SIZES {
        let shown = rows(&door, width, height);
        let header = shown.iter().find(|row| is_header(row)).expect("a header");
        assert!(header.contains("12:07  dev (you) -> @test"), "{header}");
    }
    assert_says(&door, &["test admitted | docs stored"]);
    door.on_key(RoomCmd::Details);
    // The details of one post are longer than a 60x24 body: the widest size shows them all.
    says_at(
        &door,
        &SIZES[2..],
        &[
            "reached: test. Only a named agent's model reads a message.",
            "model input:",
            "test admitted: its model took this message into a request.",
            "stored on each member's machine:",
            "docs stored: on that member's machine. Not read.",
        ],
    );
    assert_silent(&door, &["reached: no model", "2 of", "1/2"]);
}

#[test]
fn every_wake_class_has_its_own_words_and_an_unnamed_post_reaches_no_model() {
    for (class, words) in [
        (
            WakeClass::Queued,
            "queued: waits for its agent's turn. Not read yet.",
        ),
        (WakeClass::Held, "held: its host keeps it back. Not read."),
        (
            WakeClass::Refused,
            "refused: its host did not pass it to the model.",
        ),
        (
            WakeClass::Unknown,
            "unknown: the request was cut. It may or may not have been read.",
        ),
    ] {
        let mut mine = post(1, 1, 7, "hello");
        mine.names = vec![peer(2)];
        mine.outcomes = vec![wake_outcome(2, Some(class), OutcomeView::Stored)];
        let mut door = looked_door(with_posts(talk_room(1), vec![mine]));
        door.on_key(RoomCmd::Details);
        says_at(&door, &SIZES[2..], &[words]);
    }
    let mut named = post(1, 1, 7, "hello");
    named.names = vec![peer(2)];
    named.outcomes = vec![wake_outcome(2, None, OutcomeView::Pending)];
    let mut door = looked_door(with_posts(talk_room(1), vec![named]));
    door.on_key(RoomCmd::Details);
    says_at(
        &door,
        &SIZES[2..],
        &["no word yet: its host has not said what it did with this."],
    );

    let unnamed = looked_door(with_posts(talk_room(1), vec![post(2, 1, 8, "plain")]));
    let mut unnamed = unnamed;
    unnamed.on_key(RoomCmd::Details);
    assert_says_tall(
        &unnamed,
        &["reached: no model. A post is kept in the record only."],
    );
}

fn summary_post(n: u8, author: u8, minute: u64) -> PostView {
    let mut summary = post(
        n,
        author,
        minute,
        "dev proposes --retries; design prefers --retry-count.",
    );
    summary.kind = PostKind::Summary;
    summary.actor = Actor::Agent;
    summary
}

#[test]
fn a_summary_says_it_is_the_mediators_and_not_a_decision() {
    let door = looked_door(with_posts(talk_room(2), vec![summary_post(1, 1, 31)]));
    assert_says(
        &door,
        &["12:31 dev (Kira, creator) as mediator: summary (not a decision)"],
    );
    // An agent speaking unnamed as the mediator says so; a named answer does not.
    let mut spoke = post(2, 1, 40, "both agree the default stays 3");
    spoke.actor = Actor::Agent;
    let door = looked_door(with_posts(talk_room(2), vec![spoke]));
    assert_says_tall(&door, &["12:40 dev (Kira, creator) as mediator -> room"]);
    let mut answered = post(3, 2, 41, "treat 0 as no retry");
    answered.actor = Actor::Agent;
    answered.names = vec![peer(1)];
    let door = looked_door(with_posts(talk_room(1), vec![answered]));
    assert_silent(&door, &["as mediator"]);
}

#[test]
fn a_fallback_answer_reads_as_who_answered_for_whom_and_how() {
    let mut answer = post(
        1,
        2,
        45,
        "Kira (creator) answered dev's approval for Mina: allowed once.",
    );
    answer.kind = PostKind::Fallback;
    let door = looked_door(with_posts(talk_room(2), vec![answer]));
    for (width, height) in SIZES {
        // A narrow screen wraps inside words, so compare with the spaces taken out.
        let shown = glued(&text(&door, width, height).replace('│', " "));
        for sentence in [
            "accepted the creator's answer",
            "Kira (creator) answered dev's approval for Mina: allowed once.",
        ] {
            assert!(
                shown.contains(&glued(sentence)),
                "{width}x{height} lacks {sentence:?}:\n{}",
                text(&door, width, height)
            );
        }
    }
    assert_silent(&door, &["as mediator"]);
}

#[test]
fn a_proposal_is_labelled_and_closes_nothing() {
    let mut opening = post(1, 2, 20, "what should the option be called?");
    opening.names = vec![peer(1)];
    let mut proposal = post(2, 1, 40, "Both positions are posted.");
    proposal.kind = PostKind::Proposal;
    proposal.actor = Actor::Agent;
    proposal.reply_to = Some(hash(1));
    let door = looked_door(with_posts(talk_room(2), vec![opening, proposal]));
    assert_says_tall(
        &door,
        &[
            "12:40 dev (Kira, creator) as mediator: proposes closing the discussion of 12:20",
            "This is a recommendation only. It closes nothing.",
        ],
    );
}

/// A client that starts after the absence has looked at nothing: its first look is the whole
/// catch-up, and the line is there on it. Only what it has not been told of counts afterwards.
#[test]
fn the_catch_up_line_shows_on_the_first_look_of_a_client_and_counts_only_what_is_unseen() {
    let mut room = with_posts(
        talk_room(2),
        vec![post(1, 1, 1, "one"), post(2, 1, 2, "two")],
    );
    room.named = vec![hash(1), hash(2)];
    room.named_away = 2;
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room.clone()));
    assert_says_tall(
        &door,
        &["test was named in 2 messages while you were away. Your agent was not woken."],
    );
    // Left and looked at again with one more: only the new one is told.
    door.on_key(RoomCmd::Close);
    room.posts.push(post(3, 1, 3, "three"));
    room.named = vec![hash(1), hash(2), hash(3)];
    room.named_away = 3;
    push_view(&mut door, room);
    door.on_key(RoomCmd::Open);
    assert_says_tall(
        &door,
        &["test was named in 1 message while you were away. Your agent was not woken."],
    );
}

#[test]
fn the_catch_up_card_says_how_often_the_agent_was_named_while_away_and_not_woken() {
    let mut room = with_posts(talk_room(2), vec![post(1, 1, 1, "one")]);
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(room.clone()));
    door.on_key(RoomCmd::Close);
    room.posts.push(post(2, 1, 9, "two"));
    room.named = vec![hash(2)];
    room.named_away = 1;
    push_view(&mut door, room.clone());
    door.on_key(RoomCmd::Open);
    assert_says_tall(
        &door,
        &["test was named in 1 message while you were away. Your agent was not woken."],
    );
    room.named = vec![hash(2), hash(3), hash(4)];
    room.named_away = 3;
    push_view(&mut door, room);
    assert_says_tall(
        &door,
        &["test was named in 3 messages while you were away. Your agent was not woken."],
    );
    // Folded to one line, the sentence is still there; nobody was named: no sentence.
    let quiet = with_posts(talk_room(2), vec![post(1, 1, 1, "one")]);
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(quiet.clone()));
    door.on_key(RoomCmd::Close);
    let mut later = quiet;
    later.posts.push(post(2, 1, 9, "two"));
    push_view(&mut door, later);
    door.on_key(RoomCmd::Open);
    assert_silent(&door, &["was not woken"]);
}

#[test]
fn u_shares_the_selected_summary_once_and_a_second_press_stops_sharing() {
    let room = with_posts(talk_room(2), vec![summary_post(1, 1, 31)]);
    let mut door = looked_door(room.clone());
    door.expect.clear();
    assert_says_tall(&door, &["[u] Share with my agent"]);
    let sent = door.on_key(RoomCmd::Share);
    assert_eq!(
        wire(&sent),
        wire(&[ClientFrame::RoomAct {
            action: RoomAction::Share {
                entries: vec![hash(1)]
            }
        }])
    );
    // Until the host answers, nothing is said to be shared.
    assert_silent(&door, &["Stop sharing"]);
    // The host's answer carries what it holds.
    push_view(
        &mut door,
        RoomView {
            shared: vec![hash(1)],
            ..room.clone()
        },
    );
    assert_says_tall(&door, &["[u] Stop sharing", "Shared. Your agent reads it"]);
    let stop = door.on_key(RoomCmd::Share);
    assert_eq!(
        wire(&stop),
        wire(&[ClientFrame::RoomAct {
            action: RoomAction::Unshare
        }])
    );
}

/// A client that attaches after a restart learns what the host holds from the view, so `[u]`
/// does not offer to share what is shared already.
#[test]
fn a_view_that_says_what_is_shared_makes_u_stop_sharing_after_a_reattach() {
    let room = RoomView {
        shared: vec![hash(1)],
        ..with_posts(talk_room(2), vec![summary_post(1, 1, 31)])
    };
    let mut door = looked_door(room.clone());
    door.expect.clear();
    push_view(&mut door, room);
    assert_says_tall(&door, &["[u] Stop sharing"]);
    assert_silent(&door, &["[u] Share with my agent"]);
}

/// A name that was deleted from the text is not kept alive by another name that begins with it.
#[test]
fn a_deleted_name_is_not_kept_alive_by_a_longer_one() {
    use super::say::mentions;
    assert!(mentions("ask @test now", "test"));
    assert!(mentions("ask @test", "test"));
    assert!(mentions("@test\nnow", "test"));
    assert!(mentions("ask @test, is it green?", "test"));
    assert!(mentions("(@test)", "test"));
    assert!(!mentions("ask @test_2", "test"));
    assert!(!mentions("ask @test-b", "test"));
    assert!(!mentions("ask @test2 now", "test"));
    assert!(!mentions("ask @test2", "test"));
    assert!(mentions("@test2 and @test", "test"));
}

#[test]
fn u_on_something_that_is_not_a_summary_shares_nothing_and_says_so() {
    let mut door = looked_door(with_posts(talk_room(2), vec![post(1, 1, 1, "chat")]));
    assert!(door.on_key(RoomCmd::Share).is_empty());
    assert_says_tall(&door, &["Nothing to share here."]);
    assert_silent(&door, &["Share with my agent"]);
    // A watcher cannot share.
    let mut watcher = looked_door(with_posts(talk_room(2), vec![summary_post(1, 1, 31)]));
    watcher.set_writer(false);
    assert!(watcher.on_key(RoomCmd::Share).is_empty());
    assert_silent(&watcher, &["Share with my agent"]);
}

#[test]
fn the_catch_up_card_offers_to_share_the_summary_and_the_members_block_names_the_mediator() {
    let room = with_posts(talk_room(2), vec![summary_post(1, 1, 31)]);
    let door = door_with(switch(true, RoomsLayer::User), in_room(room));
    assert_says_tall(
        &door,
        &["Your agent gets only what names it. [u] Share this summary with it"],
    );
    let mut members = door;
    members.on_key(RoomCmd::Members);
    assert_says_tall(&members, &["creator, mediator, integrator"]);
    // A room of the first profile keeps the words it always had.
    let mut old = door_with(switch(true, RoomsLayer::User), in_room(three(2)));
    old.on_key(RoomCmd::Members);
    assert_says_tall(&old, &["creator, mediator, integrator"]);
    // A mediator that is not the creator carries the word alone.
    let mut moved = talk_room(2);
    moved.members[0].mediator = false;
    moved.members[1].mediator = true;
    let mut door = door_with(switch(true, RoomsLayer::User), in_room(moved));
    door.on_key(RoomCmd::Members);
    assert_says_tall(&door, &["creator, integrator"]);
    let shown = squash(&text(&door, 120, 30));
    assert!(shown.contains("mediator"), "{shown}");
}

fn spend_of(peer: PeerId, tokens: Option<u64>, attention: Vec<Attention>) -> MemberSpendView {
    MemberSpendView {
        peer,
        tokens,
        cost_micros: None,
        limit: tokens_budget(50_000),
        attention,
    }
}

/// A quiet room before any report costs its page no row: a note on every member line would wrap
/// the 80-column lines and push the record off a 24-row screen.
#[test]
fn a_quiet_member_that_reported_nothing_has_no_spend_note() {
    let mut room = three(1);
    room.spend.members = vec![spend_of(peer(2), None, vec![Attention::Quiet])];
    assert_eq!(spend::member_note(&room, &peer(2)), None);
}

#[test]
fn a_member_with_a_report_or_a_state_has_a_spend_note() {
    let mut room = three(1);
    room.spend.members = vec![
        spend_of(peer(2), Some(1_000), vec![Attention::Quiet]),
        spend_of(peer(3), None, vec![Attention::HeldWakeLimit]),
    ];
    let reported = spend::member_note(&room, &peer(2)).expect("a report earns a note");
    assert!(reported.ends_with(", quiet"), "{reported}");
    let held = spend::member_note(&room, &peer(3)).expect("a state earns a note");
    assert!(held.contains("held: wake limit"), "{held}");
}
