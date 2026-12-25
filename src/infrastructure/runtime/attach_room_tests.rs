//! The room door in the attached client (Story 28.1): what the host does with its keys, its
//! frames and the composer beneath it. They drive the same `Rig` as the other attached key
//! tests, and the production `RoomDoor` through the production key path.

use super::attach_loop::attach_keys::KeyFlow;
use super::attach_loop::attach_keys::tests::Rig;
use crate::adapters::daemon::protocol::ClientFrame;
use crate::adapters::tui::app::{InputAction, handle_leader_key};
use crate::adapters::tui::keymap::table_room::{READ_ONLY, STANDALONE};
use crate::adapters::tui::keymap::{Context, Key, RoomCmd, RoomPane};
use crate::adapters::tui::room_door::RoomDoor;
use crate::adapters::tui::state::TuiState;
use crate::domain::models::FocusState;

fn wire(frames: &[ClientFrame]) -> Vec<String> {
    frames
        .iter()
        .map(|frame| serde_json::to_string(frame).expect("a client frame serializes"))
        .collect()
}

/// How often `text` was noticed: the store folds repeats of one message into one record.
fn notices(rig: &Rig, text: &str) -> usize {
    rig.state
        .notifications
        .records()
        .filter(|record| record.message == text)
        .map(|record| record.count as usize)
        .sum()
}

/// Opening the door and closing it again leaves the draft, the caret and the focus exactly
/// as they were, and nothing typed while it is open reaches the composer.
#[tokio::test]
async fn the_door_keeps_the_composer_draft_and_focus() {
    for focus in [FocusState::Input, FocusState::Chat] {
        let mut rig = Rig::new(false);
        rig.state.focus = focus.clone();
        rig.state.input_buffer = "half a thought".to_owned();
        rig.state.cursor_position = 4;
        rig.ctrl('x').await;
        assert_eq!(rig.ch('o').await, KeyFlow::Continue);
        assert_eq!(rig.pane(), Some(RoomPane::Door));
        assert_eq!(rig.ch('z').await, KeyFlow::Continue);
        rig.paste("pasted").await;
        assert_eq!(rig.state.input_buffer, "half a thought");
        assert_eq!(rig.key(Key::Esc).await, KeyFlow::Continue);
        assert_eq!(rig.pane(), None);
        assert_eq!(rig.state.focus, focus);
        assert_eq!(rig.state.input_buffer, "half a thought");
        assert_eq!(rig.state.cursor_position, 4);
    }
}

/// Every frame the door returns for a key is written to the socket once, in order, and
/// closing the door writes nothing it did not return.
#[tokio::test]
async fn a_frame_the_door_returns_is_sent_once() {
    let mut reference = RoomDoor::default();
    let opened = wire(&reference.on_key(RoomCmd::Open));
    assert!(
        !opened.is_empty(),
        "opening the door asks the daemon for the room"
    );
    let mut rig = Rig::new(false);
    rig.ctrl('x').await;
    rig.ch('o').await;
    assert_eq!(wire(&rig.frames()), opened);
    assert!(rig.frames().is_empty(), "nothing is sent a second time");

    let new_room = wire(&reference.on_key(RoomCmd::New));
    rig.ch('n').await;
    assert_eq!(wire(&rig.frames()), new_room);
    assert!(rig.frames().is_empty());
}

/// A client that only watches sees the room and is refused each acting key with the reason;
/// nothing is sent for the refused key and the door stays where it was.
#[tokio::test]
async fn a_read_only_client_gets_the_view_without_actions() {
    let mut rig = Rig::new(true);
    rig.ctrl('x').await;
    rig.ch('o').await;
    assert_eq!(rig.pane(), Some(RoomPane::Door));
    assert!(!rig.frames().is_empty(), "the view is read from the daemon");
    for key in ['n', 't', 'i'] {
        rig.ch(key).await;
        assert!(
            rig.frames().is_empty(),
            "`{key}` sent a frame to a read-only daemon"
        );
        assert_eq!(rig.pane(), Some(RoomPane::Door), "`{key}`");
    }
    assert_eq!(notices(&rig, READ_ONLY), 3);
    rig.ch('m').await;
    assert_eq!(notices(&rig, READ_ONLY), 3, "viewing is not refused");
}

/// The menu and the quit guard still answer while the door owns the keys, and a cancelled
/// menu leaves the door open.
#[tokio::test]
async fn the_menu_and_the_quit_guard_answer_inside_the_door() {
    let mut rig = Rig::new(false);
    rig.state.input_buffer = "draft".to_owned();
    rig.ctrl('x').await;
    rig.ch('o').await;
    rig.ctrl('x').await;
    assert_eq!(rig.state.pending_leader, Some(Context::RoomDoor));
    assert_eq!(rig.key(Key::Esc).await, KeyFlow::Continue);
    assert!(rig.state.pending_leader.is_none());
    assert_eq!(
        rig.pane(),
        Some(RoomPane::Door),
        "cancelling the menu keeps the door"
    );
    assert_eq!(rig.ctrl('q').await, KeyFlow::Continue);
    assert!(
        rig.state.quit_confirm.is_some(),
        "the draft is asked about first"
    );
    assert_eq!(rig.pane(), Some(RoomPane::Door));
}

/// A standalone session has no rooms: the leader key answers with the one sentence, once,
/// and opens nothing.
#[test]
fn a_standalone_session_answers_the_leader_key_with_one_sentence() {
    let mut state = TuiState::new(80, 24);
    state.pending_leader = Some(Context::Input);
    assert_eq!(
        handle_leader_key(&mut state, Key::Char('o')),
        InputAction::Consumed
    );
    let said: Vec<&str> = state
        .notifications
        .records()
        .map(|record| record.message.as_str())
        .collect();
    assert_eq!(said, [STANDALONE]);
    assert!(state.modal_stack.is_empty());
}

/// Typing in the door is typing: an approval that arrives meanwhile waits, counted, and the
/// letters still go to the field, never to the prompt.
#[tokio::test]
async fn an_approval_arriving_while_a_topic_is_typed_waits() {
    use crate::adapters::daemon::protocol::{DaemonFrame, RoomOutcome, SwitchOutcome};
    use crate::adapters::shared_room::{RoomRefusal, RoomsLayer, RoomsSwitch};
    let mut rig = Rig::new(false);
    rig.ctrl('x').await;
    rig.ch('o').await;
    rig.state.rooms.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Switch {
            switch: RoomsSwitch {
                enabled: true,
                layer: RoomsLayer::User,
                config_path: None,
            },
        },
    });
    rig.state.rooms.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::Refused {
            reason: RoomRefusal::NotInRoom,
        },
    });
    rig.ch('n').await;
    assert_eq!(rig.pane(), Some(RoomPane::Form));
    for c in "fix".chars() {
        rig.ch(c).await;
    }
    rig.approval_arrives("while-typing");
    assert_eq!(rig.state.decisions.undecided(), 1, "counted");
    assert!(
        rig.state.modal_stack.is_empty(),
        "no frame took the keyboard"
    );
    assert_eq!(rig.pane(), Some(RoomPane::Form));
    rig.ready();
    rig.ch('y').await;
    assert_eq!(
        rig.state.decisions.undecided(),
        1,
        "`y` typed a letter, it approved nothing"
    );
    assert_eq!(rig.pane(), Some(RoomPane::Form));
}

/// A writer that attaches asks for its invites at once: the frame is on the wire before any
/// key or frame arrives, and a watcher sends nothing.
#[test]
fn attaching_sends_the_invite_list_without_waiting_for_a_key() {
    use super::attach_loop::attach_room::AttachedRoom;
    use crate::adapters::shared_room::InviteAction;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::new(80, 24);
    AttachedRoom::attach(&mut state, true, &tx);
    let frame = rx.try_recv().expect("the list is asked at once");
    assert!(matches!(
        frame,
        ClientFrame::RoomInvite {
            action: InviteAction::ListInvites
        }
    ));
    assert!(rx.try_recv().is_err(), "once");
    let mut watcher = TuiState::new(80, 24);
    AttachedRoom::attach(&mut watcher, false, &tx);
    assert!(rx.try_recv().is_err(), "a watcher asks nothing");
}

/// A pasted line break is a space in the field: two lines never glue into one word.
#[tokio::test]
async fn a_paste_with_a_line_break_keeps_the_words_apart() {
    use crate::adapters::daemon::protocol::{DaemonFrame, RoomOutcome, SwitchOutcome};
    use crate::adapters::shared_room::{RoomRefusal, RoomsLayer, RoomsSwitch};
    let mut rig = Rig::new(false);
    rig.ctrl('x').await;
    rig.ch('o').await;
    rig.state.rooms.apply(&DaemonFrame::RoomsSwitchResult {
        outcome: SwitchOutcome::Switch {
            switch: RoomsSwitch {
                enabled: true,
                layer: RoomsLayer::User,
                config_path: None,
            },
        },
    });
    rig.state.rooms.apply(&DaemonFrame::RoomResult {
        outcome: RoomOutcome::Refused {
            reason: RoomRefusal::NotInRoom,
        },
    });
    rig.ch('n').await;
    rig.paste("fix\r\nthe\nbug").await;
    let draw = rig.state.rooms.pane();
    assert_eq!(draw, Some(RoomPane::Form));
    let mut buf = ratatui::buffer::Buffer::empty(ratatui::layout::Rect::new(0, 0, 80, 24));
    rig.state.rooms.draw(
        ratatui::layout::Rect::new(0, 0, 80, 24),
        &mut buf,
        &crate::adapters::tui::keymap::KeyHints::default(),
    );
    let text: String = (0..24)
        .map(|y| {
            (0..80)
                .map(|x| buf[(x, y)].symbol().to_owned())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("fix the bug"), "{text}");
}
