//! Story 28.1, slice 7: the room decisions of the Needs-you queue. A card arrives without
//! taking focus or a draft, is inert for 500 ms, answers exactly the invite it shows in the
//! writer it was raised for, and keeps another host's words inert. Rendered at the three sizes.

use std::sync::Arc;

use ratatui::prelude::*;
use ratatui::{Terminal, backend::TestBackend};

use super::*;
use crate::adapters::daemon::protocol::{ClientFrame, DaemonFrame, InviteOutcome, SwitchOutcome};
use crate::adapters::shared_room::{
    Budget, CardBlock, CardInviter, CardMember, CardShares, ChangedTerms, DeclaredLabels,
    EntryHash, InviteAction, InviteCard, InviteChoice, InviteRefusal, InviteVoid, ReceivedState,
    RoomId, RoomsLayer, RoomsSwitch,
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
        changed: ChangedTerms::default(),
        has_terms: true,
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
        PaneKey::Down => DomainInputEvent::SpecialKey(DomainKey::Down),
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

/// Everything the card says at this size: the first page, then each page the scroll keys
/// reach, so a sentence below the fold counts as long as the operator can scroll to it.
fn pages(state: &mut TuiState, width: u16, height: u16) -> String {
    let mut all = String::new();
    for scroll in (0..80).step_by(2) {
        state.decisions.scroll = scroll;
        all.push_str(&draw(state, width, height));
        all.push('\n');
    }
    state.decisions.scroll = 0;
    all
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
        let shown = squash(&pages(&mut state, width, height));
        let always = [
            "Kira invited your agent \"test\" to a room.",
            "The invite says (from Kira, unverified):",
            "docs (Joon)",
            "Introduced by Kira, not paired with you: docs (Joon).",
            "Your limit $2.00 and 60k tokens",
            "[l] Change",
            "Fallback off",
            "Keys live after 500 ms.",
            "[y] Accept [n] Decline [l] Limit [f] Fallback [Esc] Later",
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
            "Kira's machine decides the expiry (at most 23:41 h).",
        ];
        // Narrow: the terms wrap on gutter rows and nothing the story names is dropped.
        let ungutted = shown.replace("│ ", "");
        let compact = [
            "Room auth-flow",
            "Topic Add a --retries option to the fetch command (AUTH-412)",
            "Everyone in the room sees your limit, your spend and the fallback setting.",
            "They approve nothing.",
            "Kira's machine decides the expiry (at most 23:41 h).",
        ];
        if width < 70 && height >= 24 {
            for sentence in compact {
                assert!(
                    ungutted.contains(sentence),
                    "{width}x{height} lacks {sentence:?}:\n{shown}"
                );
            }
        }
        let wanted: &[&str] = if width < 70 {
            &["Room auth-flow"]
        } else {
            &full
        };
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
        wire(&[
            // The card shows the fallback off, and the host is told so before the accept.
            ClientFrame::RoomInvite {
                action: InviteAction::ChooseFallback {
                    invite: hash(9),
                    on: false,
                }
            },
            ClientFrame::RoomInvite {
                action: InviteAction::Answer {
                    invite: hash(9),
                    choice: InviteChoice::Accept,
                    own_limit: Some(Budget {
                        tokens: Some(60_000),
                        cost_micros: Some(2_000_000),
                    }),
                }
            }
        ])
    );
    assert!(
        press(&mut state, PaneKey::Char('y')).is_empty(),
        "a second press sends no second answer"
    );
    assert!(squash(&draw(&state, 120, 30)).contains("Joining..."));

    // The host kept the choice first (the card stays open), then confirms the answer: the card
    // goes, the room is not opened, one toast says so.
    state.rooms.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Answered {
            state: ReceivedState::Open,
            cards: vec![card(9, ReceivedState::Open)],
        },
    });
    state.rooms.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Answered {
            state: ReceivedState::Joined,
            cards: Vec::new(),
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
fn a_join_the_inviter_confirms_later_reaches_the_client_in_the_frames_the_host_sends() {
    let (mut state, _clock) = rig();
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    state.rooms.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Answered {
            state: ReceivedState::Waiting,
            cards: vec![card(9, ReceivedState::Waiting)],
        },
    });
    room::pump(&mut state);
    // The confirmation is a push of the list, which no longer holds the invite.
    state
        .rooms
        .apply(&DaemonFrame::RoomInvites { cards: Vec::new() });
    let frames = room::pump(&mut state);
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame, ClientFrame::GetRoom))
    );
    assert!(
        state
            .notifications
            .records()
            .any(|record| format!("{record:?}").contains("Joined auth-flow.")),
    );
}

#[test]
fn an_answer_of_my_own_closes_the_card_without_a_stale_copy() {
    let (mut state, clock) = rig();
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    open_ready(&mut state, &clock, 9);
    let frames = press(&mut state, PaneKey::Char('n'));
    assert!(has_answer(&frames, InviteChoice::Decline));
    state.rooms.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Answered {
            state: ReceivedState::Declined,
            cards: Vec::new(),
        },
    });
    room::pump(&mut state);
    assert!(!state.decisions.contains_key(&key_of(9)));
    assert!(state.modal_stack.is_empty(), "closed, not stale");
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
        let shown = squash(&pages(&mut state, width, height));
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

// ── Story 28.1, slice 8: the confirmations of leaving, removing and turning rooms off ──────

use crate::adapters::daemon::protocol::RoomOutcome;
use crate::adapters::shared_room::{
    MemberStateView, MemberView, PhaseView, RoomAction, RoomRefusal, RoomView, Standing,
    SwitchAction, ViewAudience,
};
use crate::adapters::tui::room_door::Ask;

fn member(n: u8, name: &str, operator: &str, creator: bool) -> MemberView {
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
        coop: false,
        state: MemberStateView::Current,
        introduced_by: (!creator).then(|| peer(1)),
        alias: None,
        mediator: false,
    }
}

fn room_of(you: u8) -> RoomView {
    RoomView {
        room: RoomId::parse(&"ab".repeat(32)).unwrap(),
        you: peer(you),
        name: "auth-flow".to_owned(),
        topic: "Add a --retries option".to_owned(),
        version: 1,
        budget: Budget {
            tokens: Some(200_000),
            cost_micros: None,
        },
        audience: ViewAudience::Writer,
        members: vec![
            member(1, "dev", "Kira", true),
            member(2, "test", "Mina", false),
            member(3, "docs", "Joon", false),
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

/// A rig in `room` as `you`, rooms on from the user file, with the door's reads answered.
fn in_a_room(you: u8) -> (TuiState, Arc<MockClock>) {
    let (mut state, clock) = rig();
    state.rooms.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Switch {
            switch: RoomsSwitch {
                enabled: true,
                layer: RoomsLayer::User,
                config_path: Some("/home/op/.config/rustain/config.toml".to_owned()),
            },
        },
    });
    state.rooms.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::View {
            view: Box::new(room_of(you)),
        },
    });
    state.rooms.on_key(RoomCmd::Open);
    room::pump(&mut state);
    (state, clock)
}

/// Every sentence at the two tall sizes; at 60x16 the title and the keys, the card scrolls.
fn contains_everywhere(state: &TuiState, sentences: &[&str]) {
    for (width, height) in SIZES {
        let shown = squash(&draw(state, width, height));
        let wanted: Vec<&&str> = if height < 20 {
            sentences
                .first()
                .into_iter()
                .chain(sentences.last())
                .collect()
        } else {
            sentences.iter().collect()
        };
        for sentence in wanted {
            assert!(
                shown.contains(sentence),
                "{width}x{height} lacks {sentence:?}:\n{shown}"
            );
        }
    }
}

#[test]
fn leaving_says_what_is_lost_and_what_the_others_see_and_sends_one_frame_on_y() {
    let (mut state, clock) = in_a_room(2);
    state.rooms.on_key(RoomCmd::Leave);
    assert!(room::pump(&mut state).is_empty(), "the key only asks");
    let key = room::confirm_key(&Ask::Leave);
    assert!(state.decisions.contains_key(&key));
    note_painted(&mut state);
    contains_everywhere(
        &state,
        &[
            "Leave auth-flow?",
            "It takes effect at once.",
            "Your posts stay",
            "marked as from a former member.",
            "Your agent receives nothing more from this room.",
            "[y] Leave [n] Stay [Esc] Later",
        ],
    );
    let wide = squash(&draw(&state, 120, 30));
    assert!(
        wide.contains("You keep a read-only copy of the record. Someone can invite you again.")
    );
    assert!(wide.contains("Actions become live 500 ms after first paint."));
    assert!(
        press(&mut state, PaneKey::Char('y')).is_empty(),
        "inert for 500 ms"
    );
    clock.advance(INERT_AFTER_PAINT);
    let frames = press(&mut state, PaneKey::Char('y'));
    assert_eq!(
        wire(&frames),
        wire(&[ClientFrame::RoomAct {
            action: RoomAction::Leave
        }])
    );
    assert!(!state.decisions.contains_key(&key));
    assert!(press(&mut state, PaneKey::Char('y')).is_empty(), "once");
}

#[test]
fn stay_and_later_leave_the_room_as_it_is() {
    let (mut state, clock) = in_a_room(2);
    state.rooms.on_key(RoomCmd::Leave);
    room::pump(&mut state);
    let key = room::confirm_key(&Ask::Leave);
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
    assert!(press(&mut state, PaneKey::Char('n')).is_empty());
    assert!(!state.decisions.contains_key(&key));
}

#[test]
fn removing_names_the_member_and_what_the_room_sees() {
    let (mut state, clock) = in_a_room(1);
    state.rooms.on_key(RoomCmd::Members);
    state.rooms.on_key(RoomCmd::Down);
    state.rooms.on_key(RoomCmd::Down);
    state.rooms.on_key(RoomCmd::Remove);
    room::pump(&mut state);
    let key = room::confirm_key(&Ask::Remove(peer(3)));
    assert!(state.decisions.contains_key(&key));
    note_painted(&mut state);
    contains_everywhere(
        &state,
        &[
            "Remove docs (Joon, introduced by you) from auth-flow?",
            "It takes effect at once, on every machine that has seen it.",
            "Its next post is refused, and you will see that refusal.",
            "Its posts stay, marked as from a former member.",
            "The room sees that you removed it.",
            "[y] Remove [n] Keep [Esc] Later",
        ],
    );
    clock.advance(INERT_AFTER_PAINT);
    let frames = press(&mut state, PaneKey::Char('y'));
    assert_eq!(
        wire(&frames),
        wire(&[ClientFrame::RoomAct {
            action: RoomAction::Remove { target: peer(3) }
        }])
    );
}

#[test]
fn a_confirmation_whose_room_changed_turns_stale_and_sends_nothing() {
    let (mut state, clock) = in_a_room(1);
    state.rooms.on_key(RoomCmd::Members);
    state.rooms.on_key(RoomCmd::Down);
    state.rooms.on_key(RoomCmd::Remove);
    room::pump(&mut state);
    let key = room::confirm_key(&Ask::Remove(peer(2)));
    assert!(open(&mut state, &key));
    note_painted(&mut state);
    clock.advance(INERT_AFTER_PAINT);
    // The member left before the creator answered.
    let mut changed = room_of(1);
    changed.members[1].state = MemberStateView::Left;
    state.rooms.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::View {
            view: Box::new(changed),
        },
    });
    room::pump(&mut state);
    assert!(
        press(&mut state, PaneKey::Char('y')).is_empty(),
        "nothing is removed twice"
    );
    assert!(state.rooms.take_outbox().is_empty());
}

#[test]
fn turning_rooms_off_is_a_card_first_and_a_switch_frame_on_y() {
    // Rooms are turned off only with no room: use a door that is in none.
    let (mut none, none_clock) = rig();
    none.rooms.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Switch {
            switch: RoomsSwitch {
                enabled: true,
                layer: RoomsLayer::User,
                config_path: Some("/home/op/.config/rustain/config.toml".to_owned()),
            },
        },
    });
    none.rooms.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::Refused {
            reason: RoomRefusal::NotInRoom,
        },
    });
    none.rooms.on_key(RoomCmd::Open);
    room::pump(&mut none);
    none.rooms.on_key(RoomCmd::TurnOff);
    assert!(room::pump(&mut none).is_empty(), "the key only asks");
    let key = room::confirm_key(&Ask::TurnOff);
    assert!(none.decisions.contains_key(&key));
    note_painted(&mut none);
    contains_everywhere(
        &none,
        &[
            "Rooms are on. Turn them off?",
            "`enabled = false` under `[rooms]`",
            "/home/op/.config/rustain/config.toml",
            "[y] Turn off [n] Keep on [Esc] Later",
        ],
    );
    none_clock.advance(INERT_AFTER_PAINT);
    let frames = press(&mut none, PaneKey::Char('y'));
    assert_eq!(
        wire(&frames),
        wire(&[ClientFrame::RoomsSwitch {
            action: SwitchAction::Set { enable: false }
        }])
    );
}

#[test]
fn a_room_that_needs_a_newer_rustain_offers_decline_and_later_only() {
    let (mut state, clock) = rig();
    let mut card = card(9, ReceivedState::Open);
    card.blocked = Some(CardBlock::NewerRustain);
    arrive(&mut state, vec![card]);
    open_ready(&mut state, &clock, 9);
    contains_everywhere(
        &state,
        &[
            "This room needs a newer rustain.",
            "Nothing was changed.",
            "[n] Decline [Esc] Later",
        ],
    );
    let wide = squash(&draw(&state, 120, 30));
    assert!(
        wide.contains("Update rustain, then ask Kira to invite you again."),
        "{wide}"
    );
    assert!(!wide.contains("[y] Accept") && !wide.contains("[l]"));
    assert!(press(&mut state, PaneKey::Char('y')).is_empty());
    assert!(press(&mut state, PaneKey::Char('l')).is_empty());
}

// ── The review of the cards ───────────────────────────────────────────────────────────────

#[test]
fn a_void_card_names_the_term_that_changed_and_a_waiting_answer_that_is_voided_is_told() {
    let (mut state, _clock) = rig();
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    state.rooms.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Answered {
            state: ReceivedState::Waiting,
            cards: vec![card(9, ReceivedState::Waiting)],
        },
    });
    room::pump(&mut state);
    let mut void = card(9, ReceivedState::Voided(InviteVoid::TermsChanged));
    void.changed = ChangedTerms {
        topic: true,
        tokens: true,
        ..ChangedTerms::default()
    };
    arrive(&mut state, vec![void]);
    assert!(
        state
            .notifications
            .records()
            .any(|record| format!("{record:?}").contains("your answer is void")),
        "a waiting answer that is voided is told"
    );
}

#[test]
fn a_refused_answer_is_shown_on_its_own_card_only() {
    let (mut state, clock) = rig();
    arrive(
        &mut state,
        vec![card(9, ReceivedState::Open), card(8, ReceivedState::Open)],
    );
    open_ready(&mut state, &clock, 9);
    // Answer one: its card says "Joining..." and the other stays as it was.
    let frames = press(&mut state, PaneKey::Char('n'));
    assert!(has_answer(&frames, InviteChoice::Decline));
    state.rooms.apply(&DaemonFrame::RoomInviteResult {
        outcome: InviteOutcome::Refused {
            reason: crate::adapters::shared_room::RoomRefusal::StoreBusy,
        },
    });
    room::pump(&mut state);
    let held = |n: u8| match &state.decisions.item(&key_of(n)).unwrap().subject {
        DecisionSubject::RoomInvite(payload) => (payload.sent, payload.error.clone()),
        _ => panic!("a room card"),
    };
    assert!(held(9).1.is_some(), "the card that was answered shows why");
    assert!(held(8).1.is_none(), "another card is untouched");
}

// ── The second review: the cards ──────────────────────────────────────────────────────────

#[test]
fn the_card_of_a_room_this_build_cannot_read_has_no_terms_to_show() {
    let (mut state, clock) = rig();
    // The card the host builds for a room of a newer protocol: nothing of it is readable.
    let mut newer = card(9, ReceivedState::Open);
    newer.blocked = Some(CardBlock::NewerRustain);
    newer.has_terms = false;
    newer.room_name = String::new();
    newer.topic = String::new();
    newer.budget = Budget {
        tokens: None,
        cost_micros: None,
    };
    newer.roster = Vec::new();
    arrive(&mut state, vec![newer]);
    open_ready(&mut state, &clock, 9);
    for (width, height) in SIZES {
        let shown = squash(&pages(&mut state, width, height));
        for gone in [
            "The invite says",
            "│ Room",
            "│ Topic",
            "│ Budget",
            "no limit set",
        ] {
            assert!(
                !shown.contains(gone),
                "{width}x{height} shows {gone}:\n{shown}"
            );
        }
        assert!(
            shown.contains("This room needs a newer rustain."),
            "{width}x{height}"
        );
        assert!(
            shown.contains("[n] Decline [Esc] Later"),
            "{width}x{height}"
        );
    }
}

#[test]
fn a_kept_read_only_copy_does_not_block_the_next_invite() {
    // This session shows a copy it left; the host says nothing blocks the card.
    let (mut state, _clock) = in_a_room(2);
    let mut left = room_of(2);
    left.members[1].state = MemberStateView::Left;
    state.rooms.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::View {
            view: Box::new(left),
        },
    });
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    let Some(item) = state.decisions.item(&key_of(9)) else {
        panic!("the card is raised")
    };
    let DecisionSubject::RoomInvite(payload) = &item.subject else {
        panic!("a room card")
    };
    assert!(
        payload.in_room.is_none(),
        "nothing says this session is in a room"
    );
}

#[test]
fn a_join_refused_for_the_lifetime_cap_does_not_say_the_room_is_full() {
    let (mut state, _clock) = rig();
    arrive(&mut state, vec![card(9, ReceivedState::Open)]);
    arrive(
        &mut state,
        vec![card(
            9,
            ReceivedState::Refused(InviteRefusal::TooManyMemberships),
        )],
    );
    let said = state
        .notifications
        .records()
        .map(|record| format!("{record:?}"))
        .find(|text| text.contains("refused your join"))
        .expect("a toast says it");
    assert!(said.contains("every membership it can ever have"), "{said}");
    assert!(!said.contains("16 members"), "{said}");
}

// ── Story 28.2: a mediator's proposal to close a discussion ──────────────────────────────

fn talk_post(
    n: u8,
    author: u8,
    text: &str,
    kind: crate::adapters::shared_room::PostKind,
) -> crate::adapters::shared_room::PostView {
    crate::adapters::shared_room::PostView {
        entry: hash(n),
        author: peer(author),
        agent_name: None,
        operator_label: None,
        actor: crate::adapters::shared_room::Actor::Agent,
        at_ms: 1_766_664_000_000 + u64::from(n) * 60_000,
        text: text.to_owned(),
        outcomes: Vec::new(),
        names: Vec::new(),
        reply_to: None,
        kind,
        item: None,
    }
}

/// A room of the second profile where peer 1 opened a discussion and peer 2 proposes closing it.
fn proposal_room(you: u8) -> RoomView {
    use crate::adapters::shared_room::PostKind;
    let mut room = room_of(you);
    room.version = 2;
    let mut opening = talk_post(1, 1, "what should the option be called?", PostKind::Chat);
    opening.names = vec![peer(2)];
    let mut proposal = talk_post(2, 2, "Both positions are posted.", PostKind::Proposal);
    proposal.reply_to = Some(hash(1));
    room.posts = vec![opening, proposal];
    room
}

fn with_view(state: &mut TuiState, view: RoomView) {
    state.rooms.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::View {
            view: Box::new(view),
        },
    });
    room::pump(state);
}

#[test]
fn a_proposal_is_a_card_on_the_openers_host_only_and_it_can_only_wait() {
    // The opener's writer: counted, not focused, one toast.
    let (mut state, clock) = in_a_room(1);
    with_view(&mut state, proposal_room(1));
    let key = crate::adapters::tui::decision_queue::room_proposal::proposal_key(&hash(2));
    assert!(state.decisions.contains_key(&key), "the opener is asked");
    assert!(state.modal_stack.is_empty(), "nothing took the focus");
    assert!(
        state.notifications.records().any(
            |record| format!("{record:?}").contains("proposes closing a discussion you opened")
        ),
    );
    assert!(open(&mut state, &key));
    note_painted(&mut state);
    clock.advance(INERT_AFTER_PAINT);
    for (width, height) in SIZES {
        let shown = squash(&pages(&mut state, width, height));
        for sentence in [
            "as mediator recommends closing this discussion:",
            "Both positions are posted.",
            "A mediator's proposal closes nothing by itself.",
            "[Esc] Later",
        ] {
            assert!(
                shown.contains(sentence),
                "{width}x{height} lacks {sentence:?}:\n{shown}"
            );
        }
    }
    // Only Later: y and n decide nothing and send nothing.
    assert!(press(&mut state, PaneKey::Char('y')).is_empty());
    assert!(press(&mut state, PaneKey::Char('n')).is_empty());
    assert!(state.decisions.contains_key(&key), "still waiting");

    // The mediator's own host and a third member are not asked.
    for you in [2, 3] {
        let (mut other, _clock) = in_a_room(you);
        with_view(&mut other, proposal_room(you));
        assert!(
            !other.decisions.contains_key(&key),
            "member {you} was asked about a discussion it did not open"
        );
    }
}

#[test]
fn a_watcher_is_not_asked_and_a_withdrawn_proposal_takes_its_card_away() {
    let (mut watcher, _clock) = in_a_room(1);
    watcher.rooms.set_writer(false);
    with_view(&mut watcher, proposal_room(1));
    let key = crate::adapters::tui::decision_queue::room_proposal::proposal_key(&hash(2));
    assert!(!watcher.decisions.contains_key(&key));

    let (mut state, _clock) = in_a_room(1);
    with_view(&mut state, proposal_room(1));
    assert!(state.decisions.contains_key(&key));
    let mut gone = proposal_room(1);
    gone.posts.pop();
    with_view(&mut state, gone);
    assert!(
        !state.decisions.contains_key(&key),
        "the proposal is no longer there"
    );
}

// ── Story 28.3: the opener answers a proposal to close the discussion of an item ──────────

fn item_proposal_room(you: u8) -> RoomView {
    let mut room = proposal_room(you);
    for post in &mut room.posts {
        post.item = Some(hash(9));
    }
    room
}

#[test]
fn the_opener_closes_or_keeps_an_item_discussion_with_one_frame_and_the_card_goes() {
    use crate::adapters::shared_room::RoomAction;
    for (key_char, kept) in [('y', false), ('n', true)] {
        let (mut state, clock) = in_a_room(1);
        with_view(&mut state, item_proposal_room(1));
        let key = crate::adapters::tui::decision_queue::room_proposal::proposal_key(&hash(2));
        assert!(open(&mut state, &key));
        note_painted(&mut state);
        clock.advance(INERT_AFTER_PAINT);
        for (width, height) in SIZES {
            let shown = squash(&pages(&mut state, width, height));
            for sentence in ["[y] Close it", "[n] Keep open", "[Esc] Later"] {
                assert!(
                    shown.contains(sentence),
                    "{width}x{height} lacks {sentence:?}:\n{shown}"
                );
            }
        }
        let frames = press(&mut state, PaneKey::Char(key_char));
        assert_eq!(
            wire(&frames),
            wire(&[ClientFrame::RoomAct {
                action: RoomAction::CloseDiscussion {
                    item: hash(9),
                    proposal: Some(hash(2)),
                    kept
                }
            }])
        );
        assert!(
            !state.decisions.contains_key(&key),
            "answered: the card goes"
        );
        assert!(
            press(&mut state, PaneKey::Char(key_char)).is_empty(),
            "once"
        );
    }
}

#[test]
fn a_key_inside_the_inert_interval_answers_nothing() {
    let (mut state, _clock) = in_a_room(1);
    with_view(&mut state, item_proposal_room(1));
    let key = crate::adapters::tui::decision_queue::room_proposal::proposal_key(&hash(2));
    assert!(open(&mut state, &key));
    note_painted(&mut state);
    assert!(press(&mut state, PaneKey::Char('y')).is_empty());
    assert!(state.decisions.contains_key(&key));
}

#[test]
fn a_discussion_of_no_item_has_nothing_to_close() {
    // A proposal of the plain room discussion (28.2): the card keeps only Later.
    let (mut state, clock) = in_a_room(1);
    with_view(&mut state, proposal_room(1));
    let key = crate::adapters::tui::decision_queue::room_proposal::proposal_key(&hash(2));
    assert!(open(&mut state, &key));
    note_painted(&mut state);
    clock.advance(INERT_AFTER_PAINT);
    let shown = squash(&pages(&mut state, 120, 30));
    assert!(
        shown.contains("[Esc] Later") && !shown.contains("[y] Close it"),
        "{shown}"
    );
    assert!(press(&mut state, PaneKey::Char('y')).is_empty());
    assert!(state.decisions.contains_key(&key));
}

// ── Story 28.4: the conflict, bundle and disagreement cards of a decider ───────────────────

mod decide_cards {
    use super::*;
    use crate::adapters::shared_room::{
        BodyState, BundleRefView, BundleStateView, BundleView, ConflictChoice, ConflictStateView,
        ConflictView, ContributionView, DisagreementChoice, DisagreementView, DiscussionView,
        ItemStateView, ItemView, PositionView, Product,
    };
    use crate::adapters::tui::decision_queue::room_cards::{
        bundle_key, conflict_key, disagreement_key,
    };

    /// A room of version 6 where `you` may decide, with two contributions of two items.
    fn decide_room(you: u8, may_decide: bool) -> RoomView {
        let mut room = room_of(you);
        room.version = 6;
        room.may_decide = may_decide;
        for n in [1u8, 2] {
            room.items.push(ItemView {
                entry: hash(0x20 + n),
                label: format!("#{n}a"),
                domain: "test".to_owned(),
                title: format!("item {n}"),
                state: ItemStateView::Contributed,
                holder: Some(peer(1 + n)),
                discussion: DiscussionView::Open,
                opener: peer(1),
                mediator: peer(1),
            });
            room.contributions.push(ContributionView {
                entry: hash(0x10 + n),
                at_ms: 1_766_664_000_000 + u64::from(n) * 60_000,
                label: format!("C{n}a"),
                item: hash(0x20 + n),
                item_label: format!("#{n}a"),
                author: peer(1 + n),
                summary: format!("patch {n}"),
                size: 2048,
                product: Product::Patch,
                body: BodyState::NotFetched,
                later: false,
                conflicting: false,
                earlier: false,
            });
        }
        room
    }

    fn with_conflict(mut room: RoomView, state: ConflictStateView) -> RoomView {
        room.conflicts = vec![ConflictView {
            a: hash(0x11),
            b: hash(0x12),
            a_label: "C1a".to_owned(),
            b_label: "C2a".to_owned(),
            shared: vec!["src/lib.rs".to_owned()],
            state,
            decisions: Vec::new(),
        }];
        room
    }

    /// At most ten conflict cards are raised however many the room lists; the rest, and what
    /// the room could not list, is counted in one notice.
    #[test]
    fn conflict_cards_are_capped_and_the_rest_is_counted() {
        let mut room = decide_room(1, true);
        let template = room.contributions[1].clone();
        for n in 0..14u8 {
            let mut more = template.clone();
            more.entry = hash(0x60 + n);
            more.label = format!("C9{n:02}");
            room.contributions.push(more);
            room.conflicts.push(ConflictView {
                a: hash(0x11),
                b: hash(0x60 + n),
                a_label: "C1a".to_owned(),
                b_label: format!("C9{n:02}"),
                shared: vec!["src/lib.rs".to_owned()],
                state: ConflictStateView::Undecided,
                decisions: Vec::new(),
            });
        }
        room.conflicts_more = 7;
        let (mut state, _clock) = in_a_room(1);
        with_view(&mut state, room);
        let cards = state
            .decisions
            .items()
            .filter(|item| matches!(item.subject, DecisionSubject::RoomConflict(_)))
            .count();
        assert_eq!(cards, 10, "ten cards, never fourteen");
        assert_eq!(
            state.rooms.noted_more,
            4 + 7,
            "the cards past ten and the room's own count"
        );
    }

    fn with_bundle(mut room: RoomView) -> RoomView {
        room.bundles = vec![BundleView {
            entry: hash(0x40),
            revision: 2,
            author: peer(2),
            refs: (1..=2)
                .map(|n| BundleRefView {
                    item: hash(0x20 + n),
                    item_label: format!("#{n}a"),
                    contribution: hash(0x10 + n),
                    contribution_label: format!("C{n}a"),
                    live: true,
                })
                .collect(),
            state: BundleStateView::Current,
            not_in: Vec::new(),
            undecided: Vec::new(),
        }];
        room
    }

    fn ready(state: &mut TuiState, clock: &MockClock, key: &DecisionKey) {
        assert!(open(state, key));
        note_painted(state);
        clock.advance(INERT_AFTER_PAINT);
    }

    fn only_frame(frames: &[ClientFrame]) -> serde_json::Value {
        assert_eq!(frames.len(), 1, "one frame: {frames:?}");
        wire(frames)
    }

    /// A writer that holds its room reads it again when the host says it changed, with the door
    /// closed: a conflict is a card when it arrives, not when the door is next opened.
    #[test]
    fn a_writer_that_holds_a_room_keeps_it_current_with_the_door_closed() {
        let (mut state, _clock) = in_a_room(1);
        state.rooms.on_key(RoomCmd::Close);
        room::pump(&mut state);
        let _ = state.rooms.take_outbox();
        state
            .rooms
            .apply(&DaemonFrame::RoomInvites { cards: Vec::new() });
        let frames = room::pump(&mut state);
        assert!(
            frames
                .iter()
                .any(|frame| matches!(frame, ClientFrame::GetRoom)),
            "the room is read again: {frames:?}"
        );

        // A watcher is not the one who decides: its closed door asks nothing.
        let (mut watcher, _clock) = in_a_room(1);
        watcher.rooms.on_key(RoomCmd::Close);
        watcher.rooms.set_writer(false);
        room::pump(&mut watcher);
        let _ = watcher.rooms.take_outbox();
        watcher
            .rooms
            .apply(&DaemonFrame::RoomInviteNotice { waiting: 0 });
        assert!(room::pump(&mut watcher).is_empty());
    }

    #[test]
    fn a_card_is_raised_for_a_decider_only() {
        let key = conflict_key(&hash(0x11), &hash(0x12));
        let room = |you, may| with_conflict(decide_room(you, may), ConflictStateView::Undecided);
        let (mut state, _clock) = in_a_room(1);
        with_view(&mut state, room(1, true));
        assert!(state.decisions.contains_key(&key));
        assert!(state.modal_stack.is_empty(), "an arrival takes no focus");

        let (mut member, _clock) = in_a_room(2);
        with_view(&mut member, room(2, false));
        assert!(
            !member.decisions.contains_key(&key),
            "a member is not asked"
        );

        let (mut watcher, _clock) = in_a_room(1);
        watcher.rooms.set_writer(false);
        with_view(&mut watcher, room(1, true));
        assert!(
            !watcher.decisions.contains_key(&key),
            "a watcher is not asked"
        );

        // The record decided it: the card goes.
        with_view(
            &mut state,
            with_conflict(
                decide_room(1, true),
                ConflictStateView::Resolved {
                    decision: hash(0x50),
                },
            ),
        );
        assert!(!state.decisions.contains_key(&key));
    }

    #[test]
    fn keep_both_needs_a_choice_goes_once_and_a_refusal_brings_the_card_back() {
        let key = conflict_key(&hash(0x11), &hash(0x12));
        let (mut state, clock) = in_a_room(1);
        with_view(
            &mut state,
            with_conflict(decide_room(1, true), ConflictStateView::Undecided),
        );
        ready(&mut state, &clock, &key);
        let shown = squash(&draw(&state, 120, 30));
        assert!(shown.contains("Keep both"), "{shown}");
        assert!(
            !shown.contains("Accept"),
            "no candidate, no Accept: {shown}"
        );
        assert!(
            press(&mut state, PaneKey::Char('y')).is_empty(),
            "nothing is chosen for the operator"
        );
        assert!(press(&mut state, PaneKey::Char(' ')).is_empty());
        let frames = press(&mut state, PaneKey::Char('y'));
        assert_eq!(
            only_frame(&frames),
            wire(&[ClientFrame::RoomAct {
                action: RoomAction::DecideConflict {
                    a: hash(0x11),
                    b: hash(0x12),
                    outcome: ConflictChoice::KeepBoth,
                }
            }])
        );
        assert!(
            !state.decisions.contains_key(&key),
            "the card goes when the frame is sent"
        );
        assert!(press(&mut state, PaneKey::Char('y')).is_empty(), "once");

        // The host refused: the card is back, with the sentence.
        state.rooms.apply(&DaemonFrame::RoomResult {
            outcome: RoomOutcome::Refused {
                reason: RoomRefusal::NotDecider,
            },
        });
        room::pump(&mut state);
        assert!(state.decisions.contains_key(&key), "nothing was decided");
        assert!(
            state
                .notifications
                .records()
                .any(|record| format!("{record:?}").contains("Only the creator or a co-operator")),
        );
    }

    #[test]
    fn a_candidate_offers_accept_and_it_names_that_candidate() {
        let key = conflict_key(&hash(0x11), &hash(0x12));
        let (mut state, clock) = in_a_room(1);
        let mut room = with_conflict(
            decide_room(1, true),
            ConflictStateView::Candidate {
                resolution: hash(0x13),
                label: "C3a".to_owned(),
            },
        );
        room.contributions.push(ContributionView {
            entry: hash(0x13),
            at_ms: 1_766_664_300_000,
            label: "C3a".to_owned(),
            item: hash(0x22),
            item_label: "#2a".to_owned(),
            author: peer(3),
            summary: "merged".to_owned(),
            size: 100,
            product: Product::Patch,
            body: BodyState::NotFetched,
            later: false,
            conflicting: false,
            earlier: false,
        });
        with_view(&mut state, room);
        ready(&mut state, &clock, &key);
        assert!(squash(&draw(&state, 120, 30)).contains("Accept"));
        press(&mut state, PaneKey::Char(' '));
        let frames = press(&mut state, PaneKey::Char('y'));
        assert_eq!(
            only_frame(&frames),
            wire(&[ClientFrame::RoomAct {
                action: RoomAction::DecideConflict {
                    a: hash(0x11),
                    b: hash(0x12),
                    outcome: ConflictChoice::Accept {
                        resolution: hash(0x13)
                    },
                }
            }])
        );
    }

    #[test]
    fn a_bundle_is_accepted_with_y_and_sent_back_with_items_and_a_typed_reason() {
        let key = bundle_key(&hash(0x40));
        let (mut state, clock) = in_a_room(1);
        with_view(&mut state, with_bundle(decide_room(1, true)));
        ready(&mut state, &clock, &key);
        // The send-back needs an item and a reason; typing `y` in the reason confirms nothing.
        assert!(press(&mut state, PaneKey::Char('b')).is_empty());
        assert!(
            press(&mut state, PaneKey::Char('y')).is_empty(),
            "no item, no reason"
        );
        press(&mut state, PaneKey::Down);
        press(&mut state, PaneKey::Char(' '));
        assert!(
            press(&mut state, PaneKey::Char('y')).is_empty(),
            "no reason yet"
        );
        press(&mut state, PaneKey::Char('t'));
        let frames = press(&mut state, PaneKey::Char('y'));
        assert!(frames.is_empty(), "inside the reason a key is text");
        type_text(&mut state, "es the retry");
        press(&mut state, PaneKey::Enter);
        let frames = press(&mut state, PaneKey::Char('y'));
        assert_eq!(
            only_frame(&frames),
            wire(&[ClientFrame::RoomAct {
                action: RoomAction::SendBack {
                    bundle: hash(0x40),
                    items: vec![hash(0x22)],
                    reason: "yes the retry".to_owned(),
                }
            }])
        );
    }

    #[test]
    fn accepting_a_bundle_sends_one_frame_and_esc_on_the_send_back_step_goes_back() {
        let key = bundle_key(&hash(0x40));
        let (mut state, clock) = in_a_room(1);
        with_view(&mut state, with_bundle(decide_room(1, true)));
        ready(&mut state, &clock, &key);
        press(&mut state, PaneKey::Char('b'));
        assert!(press(&mut state, PaneKey::Esc).is_empty());
        assert!(
            state.decisions.contains_key(&key),
            "Esc went back, not away"
        );
        assert!(squash(&draw(&state, 120, 30)).contains("Send back..."));
        let frames = press(&mut state, PaneKey::Char('y'));
        assert_eq!(
            only_frame(&frames),
            wire(&[ClientFrame::RoomAct {
                action: RoomAction::AcceptBundle { bundle: hash(0x40) }
            }])
        );
    }

    #[test]
    fn own_words_for_a_disagreement_stop_at_240_bytes_and_pick_names_the_position() {
        let key = disagreement_key(&hash(0x21));
        let (mut state, clock) = in_a_room(1);
        let mut room = decide_room(1, true);
        room.disagreements = vec![DisagreementView {
            item: hash(0x21),
            item_label: "#1a".to_owned(),
            positions: (1..=2)
                .map(|n| PositionView {
                    entry: hash(0x10 + n),
                    label: format!("C{n}a"),
                    author: peer(1 + n),
                })
                .collect(),
            decisions: Vec::new(),
        }];
        with_view(&mut state, room);
        ready(&mut state, &clock, &key);
        press(&mut state, PaneKey::Down);
        press(&mut state, PaneKey::Char(' '));
        let frames = press(&mut state, PaneKey::Char('y'));
        assert_eq!(
            only_frame(&frames),
            wire(&[ClientFrame::RoomAct {
                action: RoomAction::DecideDisagreement {
                    item: hash(0x21),
                    outcome: DisagreementChoice::Pick {
                        position: hash(0x12)
                    },
                }
            }])
        );

        // Own words: choose the last row, write, and no more than 240 bytes are kept.
        let (mut state, clock) = in_a_room(1);
        let mut room = decide_room(1, true);
        room.disagreements = vec![DisagreementView {
            item: hash(0x21),
            item_label: "#1a".to_owned(),
            positions: vec![PositionView {
                entry: hash(0x11),
                label: "C1a".to_owned(),
                author: peer(2),
            }],
            decisions: Vec::new(),
        }];
        with_view(&mut state, room);
        ready(&mut state, &clock, &key);
        press(&mut state, PaneKey::Down);
        press(&mut state, PaneKey::Char(' '));
        press(&mut state, PaneKey::Char('t'));
        type_text(&mut state, &"x".repeat(300));
        press(&mut state, PaneKey::Enter);
        let frames = press(&mut state, PaneKey::Char('y'));
        assert_eq!(
            only_frame(&frames),
            wire(&[ClientFrame::RoomAct {
                action: RoomAction::DecideDisagreement {
                    item: hash(0x21),
                    outcome: DisagreementChoice::OwnWords {
                        text: "x".repeat(240)
                    },
                }
            }])
        );
    }
}

#[test]
fn what_an_invite_would_accept_with_is_in_what_a_vote_is_bound_to() {
    use super::room::{RoomInviteDecision, consent_fingerprint};
    let invite = |limit: Option<Budget>, fallback: bool| {
        DecisionSubject::RoomInvite(Box::new(RoomInviteDecision {
            invite: hash(1),
            incarnation: 1,
            card: card(1, ReceivedState::Open),
            in_room: None,
            limit,
            editing: None,
            error: None,
            fallback,
            sent: false,
        }))
    };
    let tokens = |n| {
        Some(Budget {
            tokens: Some(n),
            cost_micros: None,
        })
    };
    let none = consent_fingerprint(&invite(None, false));
    let sixty = consent_fingerprint(&invite(tokens(60_000), false));
    let eighty = consent_fingerprint(&invite(tokens(80_000), false));
    let fallback = consent_fingerprint(&invite(tokens(60_000), true));
    let all = [&none, &sixty, &eighty, &fallback];
    for (a, one) in all.iter().enumerate() {
        for other in &all[a + 1..] {
            assert_ne!(one, other);
        }
    }
    assert_eq!(sixty, consent_fingerprint(&invite(tokens(60_000), false)));
}
