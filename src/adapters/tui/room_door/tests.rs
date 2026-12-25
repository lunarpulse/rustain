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
    CardInviter, CardMember, CardShares, DeclaredLabels, EntryKind, InviteDecline, InviteRefusal,
    InviteVoid, MAX_MEMBERS, MemberStateView, MemberView, PairedPeer, RoomId, SentInviteView,
    SentState, ViewAudience, VoidView, VoidWhy,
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
        state: MemberStateView::Current,
        introduced_by: (!creator).then(|| peer(1)),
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
    let mut door = RoomDoor::with_clock(Arc::new(MockClock::at_wall_ms(0)));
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
    assert!(
        door.on_key(RoomCmd::Invite).is_empty(),
        "test is still waiting"
    );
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
    let mut door = door_with(switch(true, RoomsLayer::User), not_in_room());
    door.apply(&DaemonFrame::RoomInvites {
        cards: vec![card(9, ReceivedState::Waiting)],
    });
    door
}

#[test]
fn withdrawing_asks_first_and_the_second_press_sends_one_frame() {
    let mut door = waiting_door();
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
