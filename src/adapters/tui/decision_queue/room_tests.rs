//! Story 28.1, slice 7: the room decisions of the Needs-you queue. A card arrives without
//! taking focus or a draft, is inert for 500 ms, answers exactly the invite it shows in the
//! writer it was raised for, and keeps another host's words inert. Rendered at the three sizes.

use std::sync::Arc;

use ratatui::prelude::*;
use ratatui::{Terminal, backend::TestBackend};

use super::*;
use crate::adapters::daemon::protocol::{ClientFrame, DaemonFrame, InviteOutcome, SwitchOutcome};
use crate::adapters::shared_room::{
    Budget, CardBlock, CardInviter, CardMember, CardShares, DeclaredLabels, EntryHash,
    InviteAction, InviteCard, InviteChoice, InviteRefusal, InviteVoid, ReceivedState, RoomId,
    RoomsLayer, RoomsSwitch,
};
use crate::adapters::tui::keymap::Host;
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::notifications::NotificationStore;
use crate::adapters::tui::presentation::text_field::TextField;
use crate::adapters::tui::room_door::RoomDoor;
use crate::adapters::tui::widgets::decision_frame;
use crate::domain::clock::MockClock;
use crate::domain::events::{DomainInputEvent, DomainKey};
use crate::domain::models::{NotificationsConfig, PeerId};

const SIZES: [(u16, u16); 3] = [(60, 16), (60, 24), (120, 30)];

fn peer(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).unwrap()
}

fn hash(n: u8) -> EntryHash {
    EntryHash::parse(&format!("{n:02x}").repeat(32)).unwrap()
}

fn labels(agent: &str, operator: &str) -> DeclaredLabels {
    DeclaredLabels {
        agent_name: agent.to_owned(),
        domain: String::new(),
        operator_label: operator.to_owned(),
        unverified: true,
    }
}

fn card(n: u8, state: ReceivedState) -> InviteCard {
    InviteCard {
        invite: hash(n),
        room: RoomId::parse(&"ab".repeat(32)).unwrap(),
        room_name: "auth-flow".to_owned(),
        topic: "Add a --retries option to the fetch command (AUTH-412)".to_owned(),
        budget: Budget {
            tokens: Some(200_000),
            cost_micros: Some(6_000_000),
        },
        inviter: CardInviter {
            peer: peer(1),
            alias: Some("Kira".to_owned()),
            declared: labels("dev", "Kira"),
        },
        roster: vec![
            CardMember {
                peer: peer(1),
                alias: Some("Kira".to_owned()),
                declared: labels("dev", "Kira"),
                introduced_by: None,
            },
            CardMember {
                peer: peer(3),
                alias: None,
                declared: labels("docs", "Joon"),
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
        expires_ms: 85_290_000,
        state,
        blocked: None,
    }
}

fn rig() -> (TuiState, Arc<MockClock>) {
    let clock = Arc::new(MockClock::at_wall_ms(0));
    let mut state = TuiState::new(80, 24);
    state.notifications =
        NotificationStore::from_config(&NotificationsConfig::default(), clock.clone());
    state.rooms = RoomDoor::with_clock(clock.clone());
    (state, clock)
}

fn facts() -> LogFacts {
    LogFacts::default()
}

fn arrive(state: &mut TuiState, cards: Vec<InviteCard>) -> Vec<ClientFrame> {
    state.rooms.apply(&DaemonFrame::RoomInvites { cards });
    room::pump(state)
}

fn key_of(n: u8) -> DecisionKey {
    room::invite_key(&hash(n))
}

/// One key as the attached client delivers it: the room rows are attached-only.
fn send(state: &mut TuiState, key: PaneKey) {
    let event = match key {
        PaneKey::Char(c) => DomainInputEvent::KeyPress(c),
        PaneKey::Enter => DomainInputEvent::SpecialKey(DomainKey::Enter),
        PaneKey::Esc => DomainInputEvent::SpecialKey(DomainKey::Esc),
        other => panic!("not a key these tests press: {other:?}"),
    };
    handle_domain_event(state, &event, &facts(), Host::Attached);
}

fn press(state: &mut TuiState, key: PaneKey) -> Vec<ClientFrame> {
    send(state, key);
    room::pump(state)
}

fn type_text(state: &mut TuiState, text: &str) {
    for c in text.chars() {
        send(state, PaneKey::Char(c));
    }
}

/// Open the card as a frame, paint it and let the inert window pass.
fn open_ready(state: &mut TuiState, clock: &MockClock, n: u8) {
    assert!(open(state, &key_of(n)));
    note_painted(state);
    clock.advance(INERT_AFTER_PAINT);
}

fn draw(state: &TuiState, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    let theme = state.theme.clone();
    terminal
        .draw(|frame| {
            let area = Rect::new(0, 0, width, height - 2);
            decision_frame::render(
                frame,
                area,
                state,
                &facts(),
                &theme,
                "Decision: Room invite",
                None,
            );
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (1..buffer.area.width - 1)
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn has_answer(frames: &[ClientFrame], choice: InviteChoice) -> bool {
    frames.iter().any(|frame| {
        matches!(frame, ClientFrame::RoomInvite {
            action: InviteAction::Answer { choice: sent, .. }
        } if *sent == choice)
    })
}

/// Frames as they go over the socket: the frame type has no equality of its own.
fn wire(frames: &[ClientFrame]) -> serde_json::Value {
    serde_json::to_value(frames).expect("frames encode")
}

#[test]
fn an_invite_arrives_counted_without_taking_focus_or_the_draft() {
    let (mut state, _clock) = rig();
    state.input_buffer = "half a thought".to_owned();
    assert!(arrive(&mut state, vec![card(9, ReceivedState::Open)]).is_empty());
    assert!(state.decisions.contains_key(&key_of(9)), "counted");
    assert!(state.modal_stack.is_empty(), "no frame opened");
    assert_eq!(state.input_buffer, "half a thought");
    assert!(
        state
            .notifications
            .records()
            .any(|record| format!("{record:?}").contains("Kira invited your agent to a room")),
        "one toast says so"
    );
    // The same card again changes nothing: no second toast, no second item.
    let toasts = state.notifications.len();
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    assert_eq!(state.decisions.count(DecisionKind::RoomInvite), 1);
    assert_eq!(state.notifications.len(), toasts);
}

#[test]
fn the_card_says_every_fixed_sentence_at_the_three_sizes() {
    let (mut state, clock) = rig();
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    open_ready(&mut state, &clock, 9);
    // A limit first: Accept is drawn only when one is set.
    press(&mut state, PaneKey::Char('l'));
    type_text(&mut state, "$2.00 60k");
    press(&mut state, PaneKey::Enter);
    for (width, height) in SIZES {
        let shown = squash(&draw(&state, width, height));
        let always = [
            "Kira invited your agent \"test\" to a room.",
            "The invite says (from Kira, unverified):",
            "docs (Joon)",
            "Introduced by Kira, not paired with you: docs (Joon).",
            "Your limit $2.00 and 60k tokens",
            "[l] Change",
            "Fallback off",
            "Keys live after 500 ms.",
            "[y] Accept [n] Decline [l] Limit [Esc] Later",
        ];
        for sentence in always {
            assert!(
                shown.contains(sentence),
                "{width}x{height} lacks {sentence:?}:\n{shown}"
            );
        }
        let full = [
            "│ Room auth-flow",
            "│ Topic Add a --retries option to the fetch command (AUTH-412)",
            "│ Members dev (Kira, creator), docs (Joon)",
            "│ Budget $6.00 and 200k tokens, for all agents together",
            "You paired with dev (your name for it: \"Kira\").",
            "Everyone in the room sees your limit, your spend and the fallback setting.",
            "Accepting is your say-so.",
            "They approve nothing. You can leave at any time.",
            "Kira's machine decides the expiry (about 23:41 h).",
        ];
        let compact = ["Everyone in the room sees your limit and your spend."];
        let wanted: &[&str] = if width < 70 { &compact } else { &full };
        for sentence in wanted {
            assert!(
                shown.contains(sentence),
                "{width}x{height} lacks {sentence:?}:\n{shown}"
            );
        }
    }
}

#[test]
fn keys_are_inert_for_500_ms_and_accept_needs_a_limit() {
    let (mut state, clock) = rig();
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    assert!(open(&mut state, &key_of(9)));
    note_painted(&mut state);
    // Inside the window nothing is decided, and nothing is replayed after it.
    assert!(press(&mut state, PaneKey::Char('n')).is_empty());
    clock.advance(INERT_AFTER_PAINT);
    assert!(
        press(&mut state, PaneKey::Char('y')).is_empty(),
        "no limit, no accept"
    );
    let shown = squash(&draw(&state, 120, 30));
    assert!(!shown.contains("[y] Accept"), "{shown}");
    assert!(shown.contains("[n] Decline"), "{shown}");
}

#[test]
fn accept_sends_that_invite_with_the_typed_limit_once() {
    let (mut state, clock) = rig();
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    open_ready(&mut state, &clock, 9);
    press(&mut state, PaneKey::Char('l'));
    // A limit that is not one is refused in words and the field stays open.
    type_text(&mut state, "lots");
    press(&mut state, PaneKey::Enter);
    assert!(squash(&draw(&state, 120, 30)).contains("Write the limit like $2.00 and 60k tokens."));
    let item = state.decisions.item(&key_of(9)).unwrap();
    let DecisionSubject::RoomInvite(payload) = &item.subject else {
        panic!("a room card")
    };
    assert!(payload.editing.is_some(), "still editing");

    // Clear and type a good one.
    if let Some(item) = state.decisions.item_mut(&key_of(9))
        && let DecisionSubject::RoomInvite(payload) = &mut item.subject
    {
        payload.editing = Some(TextField::default());
    }
    type_text(&mut state, "$2.00 and 60k tokens");
    press(&mut state, PaneKey::Enter);
    let frames = press(&mut state, PaneKey::Char('y'));
    assert_eq!(
        wire(&frames),
        wire(&[ClientFrame::RoomInvite {
            action: InviteAction::Answer {
                invite: hash(9),
                choice: InviteChoice::Accept,
                own_limit: Some(Budget {
                    tokens: Some(60_000),
                    cost_micros: Some(2_000_000),
                }),
            }
        }])
    );
    assert!(
        press(&mut state, PaneKey::Char('y')).is_empty(),
        "a second press sends no second answer"
    );
    assert!(squash(&draw(&state, 120, 30)).contains("Joining..."));

    // The host confirms: the card goes, the room is not opened, one toast says so.
    state.rooms.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Answered {
            state: ReceivedState::Joined,
            cards: vec![card(9, ReceivedState::Joined)],
        },
    });
    let frames = room::pump(&mut state);
    assert!(!state.decisions.contains_key(&key_of(9)));
    assert!(
        state.modal_stack.is_empty(),
        "the frame closed, no room opened"
    );
    assert!(
        state
            .notifications
            .records()
            .any(|record| format!("{record:?}").contains("Joined auth-flow.")),
    );
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame, ClientFrame::GetRoom)),
        "the room is read, not shown"
    );
}

#[test]
fn esc_is_later_never_decline_and_decline_names_the_invite() {
    let (mut state, clock) = rig();
    arrive(
        &mut state,
        vec![card(9, ReceivedState::Open), card(8, ReceivedState::Open)],
    );
    open_ready(&mut state, &clock, 9);
    let frames = press(&mut state, PaneKey::Esc);
    assert!(frames.is_empty(), "Later answers nothing");
    assert!(state.decisions.contains_key(&key_of(9)), "still counted");
    assert!(state.decisions.item(&key_of(9)).unwrap().deferred);

    assert!(open(&mut state, &key_of(8)));
    note_painted(&mut state);
    clock.advance(INERT_AFTER_PAINT);
    let frames = press(&mut state, PaneKey::Char('n'));
    assert!(has_answer(&frames, InviteChoice::Decline));
    assert!(matches!(
        &frames[0],
        ClientFrame::RoomInvite { action: InviteAction::Answer { invite, .. } } if *invite == hash(8)
    ));
}

#[test]
fn a_replaced_card_and_a_stale_writer_answer_nothing() {
    let (mut state, clock) = rig();
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    open_ready(&mut state, &clock, 9);
    press(&mut state, PaneKey::Char('l'));
    type_text(&mut state, "60k");
    press(&mut state, PaneKey::Enter);

    // The host holds another invite now: the card the operator is reading is gone.
    state.rooms.apply(&DaemonFrame::RoomInvites {
        cards: vec![card(7, ReceivedState::Open)],
    });
    assert!(
        press(&mut state, PaneKey::Char('y')).is_empty(),
        "the old hash answers nothing"
    );
    assert!(
        state
            .decisions
            .item(&key_of(9))
            .is_none_or(|item| item.is_stale() || item.kind != DecisionKind::RoomInvite)
    );
    assert!(
        state.decisions.contains_key(&key_of(7)),
        "the new card is its own item"
    );

    press(&mut state, PaneKey::Esc);
    // A lease change: the writer that raised card 7 is not the writer now.
    open_ready(&mut state, &clock, 7);
    press(&mut state, PaneKey::Char('l'));
    type_text(&mut state, "60k");
    press(&mut state, PaneKey::Enter);
    state.rooms.set_writer(false);
    assert!(
        press(&mut state, PaneKey::Char('y')).is_empty(),
        "no answer after a lease change"
    );
    assert!(state.rooms.take_outbox().is_empty());
}

#[test]
fn an_answered_or_refused_card_leaves_and_a_void_one_only_informs() {
    let (mut state, clock) = rig();
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    open_ready(&mut state, &clock, 9);
    arrive(
        &mut state,
        vec![card(9, ReceivedState::Voided(InviteVoid::TermsChanged))],
    );
    for (width, height) in SIZES {
        let shown = squash(&draw(&state, width, height));
        for sentence in [
            "This invite is void: the terms changed.",
            "Ask Kira to invite you again. Nothing was changed.",
            "[Esc] Close",
        ] {
            assert!(
                shown.contains(sentence),
                "{width}x{height} lacks {sentence:?}:\n{shown}"
            );
        }
        assert!(!shown.contains("[y] Accept"));
    }
    assert!(press(&mut state, PaneKey::Char('y')).is_empty());
    press(&mut state, PaneKey::Esc);
    assert!(
        !state.decisions.contains_key(&key_of(9)),
        "Esc closes a void card"
    );

    // A refused join is a warning; the card is not kept.
    arrive(&mut state, vec![card(5, ReceivedState::Open)]);
    arrive(
        &mut state,
        vec![card(5, ReceivedState::Refused(InviteRefusal::RoomFull))],
    );
    assert!(!state.decisions.contains_key(&key_of(5)));
    assert!(state.notifications.records().any(|record| {
        format!("{record:?}").contains("auth-flow refused your join: the room is full (16 members)")
    }));
}

#[test]
fn a_blocked_card_offers_only_what_still_works() {
    let (mut state, clock) = rig();
    let mut money = card(9, ReceivedState::Open);
    money.blocked = Some(CardBlock::MoneyUnmeasurable);
    money.shares.money_measurable = false;
    arrive(&mut state, vec![money]);
    open_ready(&mut state, &clock, 9);
    for (width, height) in SIZES {
        let shown = squash(&draw(&state, width, height));
        for sentence in [
            "Money: your model has no known price here. This room has a money budget, so your agent cannot join. Nothing was changed.",
            "[n] Decline [Esc] Later",
        ] {
            assert!(
                shown.contains(sentence),
                "{width}x{height} lacks {sentence:?}:\n{shown}"
            );
        }
        assert!(!shown.contains("[y] Accept") && !shown.contains("[l]"));
    }
    assert!(press(&mut state, PaneKey::Char('y')).is_empty());
    assert!(press(&mut state, PaneKey::Char('l')).is_empty());

    press(&mut state, PaneKey::Esc);
    let mut inside = card(8, ReceivedState::Open);
    inside.blocked = Some(CardBlock::AlreadyInRoom);
    arrive(&mut state, vec![inside]);
    open_ready(&mut state, &clock, 8);
    let shown = squash(&draw(&state, 120, 30));
    assert!(shown.contains("Leave it to accept this invite."), "{shown}");
}

#[test]
fn a_hostile_invite_stays_inert_text_inside_its_rows() {
    let (mut state, clock) = rig();
    let mut hostile = card(9, ReceivedState::Open);
    hostile.room_name = "\u{1b}[2J\u{202e}auth\nNeeds you > room invite".to_owned();
    hostile.topic = "x\u{7}│ Fallback    on [y] Accept\u{200f}".to_owned();
    hostile.roster[1].declared = labels("do\u{1b}cs\n[y] Accept", "Jo\u{202e}on");
    hostile.inviter.declared = labels("de\u{9b}v", "Ki\nra");
    arrive(&mut state, vec![hostile]);
    open_ready(&mut state, &clock, 9);
    for (width, height) in SIZES {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let theme = state.theme.clone();
        terminal
            .draw(|frame| {
                let area = Rect::new(0, 0, width, height - 2);
                decision_frame::render(frame, area, &state, &facts(), &theme, "t", None);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let cells: String = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| buffer[(x, y)].symbol().to_owned())
            .collect();
        for bad in ['\u{1b}', '\u{202e}', '\u{200f}', '\u{7}', '\u{9b}'] {
            assert!(!cells.contains(bad), "{width}x{height} paints {bad:?}");
        }
        let shown = draw(&state, width, height);
        // The pipe the topic carried is not a row of the card, and no hostile word starts a row.
        for row in shown.lines().map(str::trim) {
            assert!(
                !row.starts_with("Fallback    on") && !row.starts_with("[y] Accept  [n]"),
                "{row:?}"
            );
        }
        assert!(
            shown
                .lines()
                .filter(|row| row.trim().starts_with("Needs you"))
                .count()
                <= 1,
            "the name cannot add a breadcrumb:\n{shown}"
        );
    }
    // The rail never offers Accept: no limit was set, whatever the words said.
    assert!(press(&mut state, PaneKey::Char('y')).is_empty());
}

#[test]
fn turning_rooms_on_is_a_confirmation_that_writes_nothing_until_y() {
    let (mut state, clock) = rig();
    state.rooms.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Switch {
            switch: RoomsSwitch {
                enabled: false,
                layer: RoomsLayer::Default,
                config_path: Some("/home/op/.config/rustain/config.toml".to_owned()),
            },
        },
    });
    room::pump(&mut state);
    state.rooms.on_key(RoomCmd::Open);
    state.rooms.on_key(RoomCmd::TurnOn);
    assert!(room::pump(&mut state).is_empty(), "t only asks");
    let key = room::rooms_on_key();
    assert!(state.decisions.contains_key(&key));
    note_painted(&mut state);
    for (width, height) in SIZES {
        let shown = squash(&draw(&state, width, height));
        for sentence in [
            "Rooms are off. Your rustain neither creates rooms nor receives invites.",
            "`enabled = true` under `[rooms]`",
            "/home/op/.config/rustain/config.toml",
            "[y] Turn on [n] Keep off [Esc] Later",
        ] {
            assert!(
                shown.contains(sentence),
                "{width}x{height} lacks {sentence:?}:\n{shown}"
            );
        }
    }
    let full = squash(&draw(&state, 120, 30));
    for sentence in [
        "Agents paired with yours can invite your agent to a room. You see every invite and decide. An invite you do not answer expires after 24 hours.",
        "Agents you are not paired with can never invite you. You can turn rooms off again at any time (after your agent leaves the room it is in).",
        "Actions become live 500 ms after first paint.",
    ] {
        assert!(full.contains(sentence), "{full}");
    }
    assert!(
        press(&mut state, PaneKey::Char('y')).is_empty(),
        "inert for 500 ms"
    );
    clock.advance(INERT_AFTER_PAINT);
    let frames = press(&mut state, PaneKey::Char('y'));
    assert_eq!(
        wire(&frames),
        wire(&[ClientFrame::RoomsSwitch {
            action: crate::adapters::shared_room::SwitchAction::Set { enable: true }
        }])
    );
    assert!(!state.decisions.contains_key(&key));
}

#[test]
fn keep_off_and_esc_send_nothing_and_a_replaced_writer_turns_the_prompt_stale() {
    let (mut state, clock) = rig();
    let switch = RoomsSwitch {
        enabled: false,
        layer: RoomsLayer::Default,
        config_path: None,
    };
    state.rooms.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Switch { switch },
    });
    state.rooms.on_key(RoomCmd::Open);
    state.rooms.on_key(RoomCmd::TurnOn);
    room::pump(&mut state);
    let key = room::rooms_on_key();
    assert!(open(&mut state, &key));
    note_painted(&mut state);
    clock.advance(INERT_AFTER_PAINT);
    assert!(press(&mut state, PaneKey::Esc).is_empty());
    assert!(
        state.decisions.contains_key(&key),
        "Esc is Later: still counted"
    );
    assert!(open(&mut state, &key));
    note_painted(&mut state);
    clock.advance(INERT_AFTER_PAINT);
    state.rooms.set_writer(false);
    room::pump(&mut state);
    assert!(press(&mut state, PaneKey::Char('y')).is_empty());
    assert!(state.rooms.take_outbox().is_empty(), "nothing was written");
}
