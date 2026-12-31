//! Story 28.8, unit A7b: the creator's leave frame. It lists the current members and the
//! choice of none, chooses nothing for the operator, offers `y` only after a choice, and
//! sends the one frame the chosen row names, once.

use std::sync::Arc;

use ratatui::prelude::*;
use ratatui::{Terminal, backend::TestBackend};

use super::*;
use crate::adapters::daemon::protocol::{ClientFrame, DaemonFrame, RoomOutcome, SwitchOutcome};
use crate::adapters::shared_room::{
    Budget, MemberStateView, MemberView, PhaseView, RoomAction, RoomId, RoomView, RoomsLayer,
    RoomsSwitch, Standing, ViewAudience,
};
use crate::adapters::tui::keymap::Host;
use crate::adapters::tui::keymap::table_room::RoomCmd;
use crate::adapters::tui::notifications::NotificationStore;
use crate::adapters::tui::room_door::{Ask, RoomDoor};
use crate::adapters::tui::widgets::decision_frame;
use crate::domain::clock::MockClock;
use crate::domain::events::{DomainInputEvent, DomainKey};
use crate::domain::models::{NotificationsConfig, PeerId};

fn knows(version: u16) -> bool {
    version >= 3
}

fn peer(n: u8) -> PeerId {
    PeerId::from_public_key(&[n; 32]).unwrap()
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

/// Kira, the creator (the viewer), Mina a co-operator, Joon a member; a room that has them.
fn creator_view() -> RoomView {
    RoomView {
        room: RoomId::parse(&"ab".repeat(32)).unwrap(),
        you: peer(1),
        name: "auth-flow".to_owned(),
        topic: "Add a --retries option".to_owned(),
        version: 3,
        budget: Budget {
            tokens: Some(200_000),
            cost_micros: None,
        },
        audience: ViewAudience::Writer,
        members: vec![
            member(1, "dev", "Kira", true, false),
            member(2, "test", "Mina", false, true),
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

fn rig() -> (TuiState, Arc<MockClock>) {
    let clock = Arc::new(MockClock::at_wall_ms(0));
    let mut state = TuiState::new(80, 24);
    state.notifications =
        NotificationStore::from_config(&NotificationsConfig::default(), clock.clone());
    state.rooms = RoomDoor::with_clock(clock.clone()).with_attendance(knows);
    state.rooms.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Switch {
            switch: RoomsSwitch {
                enabled: true,
                layer: RoomsLayer::User,
                config_path: None,
            },
        },
    });
    state.rooms.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::View {
            view: Box::new(creator_view()),
        },
    });
    state.rooms.on_key(RoomCmd::Open);
    room::pump(&mut state);
    (state, clock)
}

fn press(state: &mut TuiState, key: PaneKey) -> Vec<ClientFrame> {
    let event = match key {
        PaneKey::Char(c) => DomainInputEvent::KeyPress(c),
        PaneKey::Up => DomainInputEvent::SpecialKey(DomainKey::Up),
        PaneKey::Down => DomainInputEvent::SpecialKey(DomainKey::Down),
        PaneKey::Esc => DomainInputEvent::SpecialKey(DomainKey::Esc),
        other => panic!("not a key these tests press: {other:?}"),
    };
    handle_domain_event(state, &event, &LogFacts::default(), Host::Attached);
    room::pump(state)
}

fn shown(state: &TuiState, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    let theme = state.theme.clone();
    terminal
        .draw(|frame| {
            let area = Rect::new(0, 0, width, height - 2);
            decision_frame::render(
                frame,
                area,
                state,
                &LogFacts::default(),
                &theme,
                "Decision: Leave the room",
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
        })
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn wire(frames: &[ClientFrame]) -> serde_json::Value {
    serde_json::to_value(frames).expect("frames encode")
}

/// The card, open, painted and past its inert interval.
fn ready() -> (TuiState, DecisionKey) {
    let (mut state, clock) = rig();
    assert!(room::pump(&mut state).is_empty());
    state.rooms.on_key(RoomCmd::Leave);
    assert!(room::pump(&mut state).is_empty(), "the key only asks");
    let key = room::confirm_key(&Ask::Leave);
    assert!(state.decisions.contains_key(&key));
    assert!(open(&mut state, &key));
    note_painted(&mut state);
    clock.advance(INERT_AFTER_PAINT);
    (state, key)
}

#[test]
fn the_card_lists_the_members_and_the_choice_of_none_and_names_what_happens() {
    let (state, _) = ready();
    for (width, height) in [(60, 24), (120, 30)] {
        let page = shown(&state, width, height);
        for sentence in [
            "Leave auth-flow for good?",
            "A creator who leaves must name a successor.",
            "Successor:",
            "Mina, co-operator",
            "Joon, member",
            "No successor archive the room",
        ] {
            assert!(
                page.contains(sentence),
                "{width}x{height}: {sentence:?}\n{page}"
            );
        }
    }
    let wide = shown(&state, 120, 30);
    assert!(wide.contains("The successor becomes the creator, with every creator power."));
    assert!(wide.contains("You cannot undo this. Someone can invite you again."));
}

#[test]
fn nothing_is_chosen_for_the_operator_and_y_is_not_offered_until_a_row_is() {
    let (mut state, _) = ready();
    let page = shown(&state, 120, 30);
    assert!(!page.contains("[y] Leave for good"), "{page}");
    assert!(
        press(&mut state, PaneKey::Char('y')).is_empty(),
        "y with no choice sends nothing"
    );
    assert!(press(&mut state, PaneKey::Down).is_empty());
    assert!(
        press(&mut state, PaneKey::Char('y')).is_empty(),
        "moving the focus is not choosing"
    );
    assert!(
        state
            .decisions
            .contains_key(&room::confirm_key(&Ask::Leave))
    );
    assert!(press(&mut state, PaneKey::Char(' ')).is_empty());
    assert!(shown(&state, 120, 30).contains("[y] Leave for good"));
}

#[test]
fn a_chosen_successor_is_the_one_frame_sent_and_only_once() {
    let (mut state, key) = ready();
    press(&mut state, PaneKey::Char(' '));
    let frames = press(&mut state, PaneKey::Char('y'));
    assert_eq!(
        wire(&frames),
        wire(&[ClientFrame::RoomAct {
            action: RoomAction::LeaveForGood {
                successor: Some(peer(2))
            }
        }])
    );
    assert!(!state.decisions.contains_key(&key));
    assert!(press(&mut state, PaneKey::Char('y')).is_empty(), "once");
}

#[test]
fn choosing_none_archives_and_the_focus_stops_at_the_ends() {
    let (mut state, _) = ready();
    press(&mut state, PaneKey::Up);
    for _ in 0..5 {
        press(&mut state, PaneKey::Down);
    }
    press(&mut state, PaneKey::Char(' '));
    let frames = press(&mut state, PaneKey::Char('y'));
    assert_eq!(
        wire(&frames),
        wire(&[ClientFrame::RoomAct {
            action: RoomAction::LeaveForGood { successor: None }
        }])
    );
}

#[test]
fn a_changed_choice_replaces_the_first() {
    let (mut state, _) = ready();
    press(&mut state, PaneKey::Char(' '));
    press(&mut state, PaneKey::Down);
    press(&mut state, PaneKey::Char(' '));
    let frames = press(&mut state, PaneKey::Char('y'));
    assert_eq!(
        wire(&frames),
        wire(&[ClientFrame::RoomAct {
            action: RoomAction::LeaveForGood {
                successor: Some(peer(3))
            }
        }]),
        "the later choice is the one sent"
    );
}

#[test]
fn stay_and_later_send_nothing() {
    let (mut state, key) = ready();
    assert!(press(&mut state, PaneKey::Esc).is_empty());
    assert!(
        state.decisions.contains_key(&key),
        "Esc is Later: still counted"
    );
    let (mut state, key) = ready();
    assert!(press(&mut state, PaneKey::Char('n')).is_empty());
    assert!(!state.decisions.contains_key(&key));
}

#[test]
fn which_successor_or_none_a_leave_has_chosen_is_in_what_a_vote_is_bound_to() {
    use super::room::{RoomConfirmPayload, consent_fingerprint};
    use crate::adapters::tui::room_door::{Succession, SuccessorOption};
    let option = |who: &str, peer: Option<PeerId>| SuccessorOption {
        peer,
        who: who.to_owned(),
        note: String::new(),
    };
    let leave = |chosen: Option<usize>| {
        DecisionSubject::RoomConfirm(Box::new(RoomConfirmPayload {
            ask: Ask::LeaveForGood(Succession {
                options: vec![
                    option("Mina", Some(peer(2))),
                    option("Joon", Some(peer(3))),
                    option("No successor", None),
                ],
                cursor: 0,
                chosen,
            }),
            room: "auth-flow".to_owned(),
            who: String::new(),
            path: String::new(),
            incarnation: 1,
        }))
    };
    let prints: Vec<String> = [None, Some(0), Some(1), Some(2)]
        .into_iter()
        .map(|chosen| consent_fingerprint(&leave(chosen)))
        .collect();
    for (a, one) in prints.iter().enumerate() {
        for other in &prints[a + 1..] {
            assert_ne!(one, other, "a changed choice must change what is voted on");
        }
    }
    assert!(prints[3].contains("archive") && !prints[1].contains("archive"));
}
