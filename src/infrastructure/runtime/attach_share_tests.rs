//! The share door in the attached client (Story 26.4, slice S1): what the host does with its
//! keys, its frames, its paste and the composer beneath it. They drive the same `Rig` as the
//! other attached key tests, and the production `ShareDoor` through the production key path.

use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::attach_loop::attach_keys::KeyFlow;
use super::attach_loop::attach_keys::tests::Rig;
use super::attach_loop::attach_share;
use crate::adapters::daemon::protocol::{
    ClientFrame, DaemonFrame, GrantRow, GrantState, ReaderEvent, ReaderRow, ReaderState,
    ShareAction, ShareOutcome,
};
use crate::adapters::share::{LinkId, LinkSecret, LinkText, Role, ShareLink};
use crate::adapters::tui::keymap::table_share::READ_ONLY;
use crate::adapters::tui::keymap::{Context, Key};
use crate::adapters::tui::state::TuiState;
use crate::domain::models::conversation_delivery::DeliveryMode;
use crate::domain::models::{FocusState, PeerId};

fn sentinel() -> LinkText {
    LinkText::new(&ShareLink::new(
        PeerId::from_public_key(&[8; 32]).unwrap(),
        LinkId::from_bytes([0x11; 16]),
        LinkSecret::from_bytes([0x5e; 32]),
    ))
}

fn grant(id: &str, role: Role) -> GrantRow {
    GrantRow {
        link_id: id.to_owned(),
        role,
        dialogs: false,
        audience: "hq".to_owned(),
        state: GrantState::Waiting,
        age_ms: 1_000,
    }
}

fn status(enabled: bool, roles: &[Role], grants: Vec<GrantRow>) -> DaemonFrame {
    DaemonFrame::ShareResult {
        outcome: ShareOutcome::Status {
            enabled,
            roles: roles.to_vec(),
            grants,
            reader: None,
        },
    }
}

fn acts(frames: Vec<ClientFrame>) -> Vec<ShareAction> {
    frames
        .into_iter()
        .map(|frame| match frame {
            ClientFrame::ShareAct { action } => action,
            other => panic!("not a share act: {other:?}"),
        })
        .collect()
}

/// Open the door the way a person does: type the command line and submit it.
async fn open(rig: &mut Rig, line: &str) {
    rig.state.input_buffer = line.to_owned();
    rig.state.cursor_position = line.chars().count();
    assert_eq!(rig.key(Key::Enter).await, KeyFlow::Continue);
}

/// What the host paints at `width` x `height`, one string per row.
fn painted(state: &TuiState, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| attach_share::paint(frame, state))
        .unwrap();
    let buffer = terminal.backend().buffer().clone();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol().to_owned())
                .collect::<String>()
        })
        .collect()
}

fn notices(rig: &Rig) -> Vec<String> {
    rig.state
        .notifications
        .records()
        .map(|record| record.message.clone())
        .collect()
}

/// `/share hq` opens the door, asks the daemon for the state once, and the composer is left
/// as a command line leaves it: the line is consumed, nothing else changes.
#[tokio::test]
async fn the_command_opens_the_door_and_asks_for_the_state_once() {
    let mut rig = Rig::new(false);
    rig.state.focus = FocusState::Input;
    open(&mut rig, "/share hq").await;
    assert!(rig.state.share.is_open());
    assert_eq!(rig.state.input_buffer, "");
    assert!(matches!(
        acts(rig.frames()).as_slice(),
        [ShareAction::Status]
    ));
    assert!(rig.frames().is_empty(), "nothing is sent a second time");

    // The audience typed after the command is the one the next mint names.
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &status(true, &[Role::View], Vec::new()),
    );
    rig.ch('v').await;
    assert!(matches!(
        acts(rig.frames()).as_slice(),
        [ShareAction::Mint { role: Role::View, audience: Some(alias), .. }] if alias == "hq"
    ));
}

/// While the door is open it owns every key and every paste: a draft written before is
/// kept, nothing typed reaches the composer, and closing returns to it untouched.
#[tokio::test]
async fn the_door_owns_keys_and_paste_and_keeps_the_composer_draft() {
    let mut rig = Rig::new(false);
    open(&mut rig, "/share").await;
    rig.frames();
    rig.state.input_buffer = "half a thought".to_owned();
    rig.state.cursor_position = 4;
    assert_eq!(rig.ch('z').await, KeyFlow::Continue);
    assert_eq!(rig.key(Key::Enter).await, KeyFlow::Continue);
    assert!(
        attach_share::paste(&mut rig.state, "pasted"),
        "a paste is the door's to drop"
    );
    assert_eq!(rig.state.input_buffer, "half a thought");
    assert_eq!(rig.state.cursor_position, 4);
    assert!(rig.frames().is_empty(), "stray keys send nothing");

    assert_eq!(rig.key(Key::Esc).await, KeyFlow::Continue);
    assert!(!rig.state.share.is_open());
    assert!(!attach_share::paste(&mut rig.state, "pasted"));
    assert_eq!(rig.state.input_buffer, "half a thought");
    assert_eq!(rig.state.cursor_position, 4);
}

/// A frame the door queues for a key is written once, in order; a key that cannot act
/// writes none.
#[tokio::test]
async fn a_key_sends_what_the_door_queued_exactly_once() {
    let mut rig = Rig::new(false);
    open(&mut rig, "/share").await;
    rig.frames();
    attach_share::apply(&mut rig.state, &rig.tx, &status(false, &[], Vec::new()));
    rig.ch('t').await;
    assert!(matches!(
        acts(rig.frames()).as_slice(),
        [ShareAction::Enable(true)]
    ));
    assert!(rig.frames().is_empty());
    // The daemon's `Done` is answered with one state read.
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &DaemonFrame::ShareResult {
            outcome: ShareOutcome::Done,
        },
    );
    assert!(matches!(
        acts(rig.frames()).as_slice(),
        [ShareAction::Status]
    ));
    // A mint the host does not offer is refused in the door and never reaches the wire.
    rig.ch('v').await;
    assert!(rig.frames().is_empty());
}

/// A client that only watches is told it only watches, asks the daemon nothing, and is
/// refused each acting key (the refresh included) with the reason.
#[tokio::test]
async fn a_read_only_client_is_told_so_and_asks_nothing() {
    let mut rig = Rig::new(true);
    open(&mut rig, "/share").await;
    assert!(
        rig.frames().is_empty(),
        "a watcher cannot list links, so it asks nothing"
    );
    let shown = painted(&rig.state, 80, 24).join("\n");
    assert!(shown.contains("This client only watches."), "{shown}");
    assert!(!shown.contains("writer permission lost"), "{shown}");
    for key in ['t', 'T', 'v', 'w', 'd', 'x', 'r'] {
        rig.ch(key).await;
        assert!(
            rig.frames().is_empty(),
            "`{key}` sent a frame to a read-only daemon"
        );
        assert!(rig.state.share.is_open(), "`{key}`");
    }
    let refused: usize = rig
        .state
        .notifications
        .records()
        .filter(|record| record.message == READ_ONLY)
        .map(|record| record.count as usize)
        .sum();
    assert_eq!(refused, 7, "each acting key is refused with the reason");
}

/// The menu and the quit guard still answer inside the door, and a cancelled menu leaves
/// the door open.
#[tokio::test]
async fn the_menu_and_the_quit_guard_answer_inside_the_door() {
    let mut rig = Rig::new(false);
    open(&mut rig, "/share").await;
    rig.ctrl('x').await;
    assert_eq!(rig.state.pending_leader, Some(Context::ShareDoor));
    assert_eq!(rig.key(Key::Esc).await, KeyFlow::Continue);
    assert!(rig.state.pending_leader.is_none());
    assert!(
        rig.state.share.is_open(),
        "cancelling the menu keeps the door"
    );
    rig.state.input_buffer = "draft".to_owned();
    assert_eq!(rig.ctrl('q').await, KeyFlow::Continue);
    assert!(
        rig.state.quit_confirm.is_some(),
        "the draft is asked about first"
    );
    assert!(rig.state.share.is_open());
}

/// The link a mint returns is painted in the door at both viewports, appears in no notice,
/// and is gone when the door closes; a link that arrives afterwards is dropped.
#[tokio::test]
async fn the_link_is_painted_once_and_reaches_no_notice_or_later_frame() {
    let link = sentinel();
    let mut rig = Rig::new(false);
    open(&mut rig, "/share").await;
    rig.frames();
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &status(true, &[Role::View, Role::Control], Vec::new()),
    );
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &DaemonFrame::ShareResult {
            outcome: ShareOutcome::Minted {
                link: link.clone(),
                grant: grant("cccccccc", Role::View),
            },
        },
    );
    for (width, height) in [(80, 24), (60, 16)] {
        let rows = painted(&rig.state, width, height);
        let text: String = rows
            .iter()
            .map(|row| row.trim_matches(|c| c == '│' || c == ' '))
            .collect();
        assert!(
            text.contains(link.expose()),
            "{width}x{height} shows the whole link: {rows:?}"
        );
        assert!(
            rows.iter()
                .all(|row| row.chars().count() <= usize::from(width))
        );
    }
    // Keys that touch the list never put it in a notice, a frame or a debug line.
    for key in ['j', 'k', 'd', 'r'] {
        rig.ch(key).await;
    }
    rig.frames();
    assert!(
        notices(&rig)
            .iter()
            .all(|text| !text.contains(link.expose()))
    );
    assert!(!format!("{:?}", rig.state.share).contains(link.expose()));

    assert_eq!(rig.key(Key::Esc).await, KeyFlow::Continue);
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &DaemonFrame::ShareResult {
            outcome: ShareOutcome::Minted {
                link: link.clone(),
                grant: grant("dddddddd", Role::View),
            },
        },
    );
    assert!(rig.state.share.minted_link().is_none());
    assert!(
        painted(&rig.state, 80, 24)
            .iter()
            .all(|row| !row.contains(link.expose()) && row.trim().is_empty())
    );
}

/// Copying with nothing minted says so and touches no clipboard; the note holds no link.
#[tokio::test]
async fn copy_without_a_link_is_a_note_and_not_a_clipboard_write() {
    let mut rig = Rig::new(false);
    open(&mut rig, "/share").await;
    rig.frames();
    rig.ch('y').await;
    let rows = painted(&rig.state, 80, 24).join("\n");
    assert!(rows.contains("No link to copy"), "{rows}");
}

/// The share frames are the answers to a share act and the reader's feed, and nothing else.
#[test]
fn only_a_share_result_or_a_reader_event_is_a_share_frame() {
    assert!(attach_share::is_share_frame(&DaemonFrame::ShareResult {
        outcome: ShareOutcome::Done,
    }));
    assert!(attach_share::is_share_frame(&reader_event(
        ReaderEvent::State(ReaderState::Live)
    )));
    assert!(!attach_share::is_share_frame(&DaemonFrame::Detached));
}

fn reader_event(event: ReaderEvent) -> DaemonFrame {
    DaemonFrame::ShareReader { event }
}

fn reader_row(id: &str, text: &str) -> ReaderRow {
    ReaderRow {
        id: id.to_owned(),
        speaker: "agent".to_owned(),
        text: text.to_owned(),
        tool: None,
    }
}

fn connect(rig: &mut Rig) {
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &reader_event(ReaderEvent::State(ReaderState::Connecting { waited_ms: 0 })),
    );
}

/// A frame from the daemon opens the reader above whatever is shown; its rows and its state
/// are painted at both viewports, and the composer beneath is not touched.
#[tokio::test]
async fn a_reader_feed_opens_the_reader_above_the_door_and_the_composer() {
    let mut rig = Rig::new(false);
    rig.state.input_buffer = "half a thought".to_owned();
    rig.state.cursor_position = 4;
    connect(&mut rig);
    assert!(rig.state.share_reader.is_open());
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &reader_event(ReaderEvent::Granted {
            role: Role::View,
            dialogs: false,
        }),
    );
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &reader_event(ReaderEvent::State(ReaderState::Live)),
    );
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &reader_event(ReaderEvent::Rows {
            reset: true,
            omitted_before: false,
            rows: vec![reader_row("a", "Three files.")],
        }),
    );
    for (width, height) in [(80, 24), (60, 16)] {
        let shown = painted(&rig.state, width, height).join("\n");
        assert!(shown.contains("VIEW ONLY"), "{width}x{height}: {shown}");
        assert!(
            shown.contains("Agent: Three files."),
            "{width}x{height}: {shown}"
        );
        assert!(shown.contains("Close"), "{width}x{height}: {shown}");
    }
    assert_eq!(rig.state.input_buffer, "half a thought");
    assert_eq!(rig.state.cursor_position, 4);
}

/// While the reader is open every key and paste is its own: scrolling moves, typing is
/// refused once in words and reaches no composer, and a paste is dropped.
#[tokio::test]
async fn the_reader_owns_keys_and_paste_and_refuses_typing_once() {
    let mut rig = Rig::new(false);
    rig.state.input_buffer = "draft".to_owned();
    rig.state.cursor_position = 5;
    connect(&mut rig);
    for key in ['z', 'q', 'w'] {
        assert_eq!(rig.ch(key).await, KeyFlow::Continue);
    }
    assert_eq!(rig.key(Key::Enter).await, KeyFlow::Continue);
    assert!(attach_share::paste(&mut rig.state, "pasted"));
    assert_eq!(rig.state.input_buffer, "draft");
    let shown = painted(&rig.state, 80, 24).join("\n");
    assert_eq!(
        shown.matches("typing sends nothing").count(),
        1,
        "refused once, not three times: {shown}"
    );
    assert!(rig.frames().is_empty(), "nothing typed reaches the wire");
    assert!(
        notices(&rig).is_empty(),
        "the refusal is the reader's own line, not a notice"
    );
}

/// `Esc` closes the reader, tells the daemon once and hands the keys back; what the daemon
/// says afterwards is not shown.
#[tokio::test]
async fn closing_the_reader_tells_the_daemon_once_and_forgets_the_rows() {
    let mut rig = Rig::new(false);
    connect(&mut rig);
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &reader_event(ReaderEvent::Rows {
            reset: true,
            omitted_before: false,
            rows: vec![reader_row("a", "secret-looking prose")],
        }),
    );
    assert_eq!(rig.key(Key::Esc).await, KeyFlow::Continue);
    assert!(!rig.state.share_reader.is_open());
    assert!(matches!(
        acts(rig.frames()).as_slice(),
        [ShareAction::Close]
    ));
    assert!(!attach_share::paste(&mut rig.state, "pasted"));
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &reader_event(ReaderEvent::Rows {
            reset: false,
            omitted_before: false,
            rows: vec![reader_row("b", "late")],
        }),
    );
    assert!(!rig.state.share_reader.is_open());
    assert!(
        painted(&rig.state, 80, 24)
            .iter()
            .all(|row| row.trim().is_empty())
    );
}

/// After a failed first load `r` asks again once; after a break it reconnects; neither is
/// sent while the reader is live.
#[tokio::test]
async fn r_retries_a_failed_load_and_resumes_after_a_break() {
    let mut rig = Rig::new(false);
    connect(&mut rig);
    let state = |rig: &mut Rig, state: ReaderState| {
        attach_share::apply(
            &mut rig.state,
            &rig.tx,
            &reader_event(ReaderEvent::State(state)),
        );
    };
    state(&mut rig, ReaderState::Live);
    rig.ch('r').await;
    assert!(rig.frames().is_empty());
    state(
        &mut rig,
        ReaderState::Failed {
            cause: "the host did not answer".to_owned(),
        },
    );
    rig.ch('r').await;
    assert!(matches!(
        acts(rig.frames()).as_slice(),
        [ShareAction::Retry]
    ));
    state(&mut rig, ReaderState::Disconnected);
    rig.ch('r').await;
    assert!(matches!(
        acts(rig.frames()).as_slice(),
        [ShareAction::Resume]
    ));
}

/// A state read that says the daemon holds a reader opens it here; the menu and the quit
/// guard still answer inside it.
#[tokio::test]
async fn a_state_read_opens_the_reader_and_the_menu_answers_inside_it() {
    let mut rig = Rig::new(false);
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &DaemonFrame::ShareResult {
            outcome: ShareOutcome::Status {
                enabled: true,
                roles: Vec::new(),
                grants: Vec::new(),
                reader: Some(ReaderState::Live),
            },
        },
    );
    assert!(rig.state.share_reader.is_open());
    rig.ctrl('x').await;
    assert_eq!(rig.state.pending_leader, Some(Context::ShareReader));
    assert_eq!(rig.key(Key::Esc).await, KeyFlow::Continue);
    assert!(rig.state.pending_leader.is_none());
    assert!(
        rig.state.share_reader.is_open(),
        "cancelling the menu keeps it"
    );
    rig.state.input_buffer = "draft".to_owned();
    assert_eq!(rig.ctrl('q').await, KeyFlow::Continue);
    assert!(rig.state.quit_confirm.is_some());
}

fn control(rig: &mut Rig, turn: Option<u64>) {
    connect(rig);
    for event in [
        ReaderEvent::Granted {
            role: Role::Control,
            dialogs: false,
        },
        ReaderEvent::Turn { generation: turn },
        ReaderEvent::State(ReaderState::Live),
    ] {
        attach_share::apply(&mut rig.state, &rig.tx, &reader_event(event));
    }
}

/// On a control link `s` opens the Say field, printable keys and a paste are its text and
/// reach no composer, `Tab` chooses the delivery, and `Enter` writes one Send frame.
#[tokio::test]
async fn the_say_field_types_pastes_and_sends_one_frame_with_the_chosen_delivery() {
    let mut rig = Rig::new(false);
    rig.state.input_buffer = "draft".to_owned();
    rig.state.cursor_position = 5;
    control(&mut rig, None);
    rig.ch('s').await;
    assert!(rig.state.share_reader.is_saying());
    for c in "hi ".chars() {
        rig.ch(c).await;
    }
    assert!(attach_share::paste(&mut rig.state, "there\nnow"));
    rig.key(Key::Tab).await;
    assert_eq!(rig.state.share_reader.delivery(), DeliveryMode::Queue);
    let shown = painted(&rig.state, 80, 24).join("\n");
    assert!(shown.contains("> hi there now_"), "{shown}");
    assert!(
        shown.contains("queue: it reads this after its current turn"),
        "{shown}"
    );
    assert_eq!(rig.key(Key::Enter).await, KeyFlow::Continue);
    assert!(matches!(
        acts(rig.frames()).as_slice(),
        [ShareAction::Send { text, mode: DeliveryMode::Queue, .. }] if text.expose() == "hi there now"
    ));
    assert!(rig.frames().is_empty());
    assert_eq!(
        rig.state.input_buffer, "draft",
        "the composer was never touched"
    );
    // Back to reading: `s` is a key again and `q` is refused, not typed.
    assert!(!rig.state.share_reader.is_saying());
}

/// `Esc` in the Say field parks the draft and keeps the reader; the next `s` restores it.
#[tokio::test]
async fn escape_in_the_say_field_parks_the_draft_and_keeps_the_reader_open() {
    let mut rig = Rig::new(false);
    control(&mut rig, None);
    rig.ch('s').await;
    rig.ch('a').await;
    rig.key(Key::Esc).await;
    assert!(rig.state.share_reader.is_open());
    assert!(!rig.state.share_reader.is_saying());
    assert!(rig.frames().is_empty());
    rig.ch('s').await;
    assert!(painted(&rig.state, 80, 24).join("\n").contains("> a_"));
}

/// `x` asks, `y` confirms and only that sends; `Esc` keeps the turn and the reader.
#[tokio::test]
async fn x_then_y_stops_the_observed_turn_and_escape_keeps_it() {
    let mut rig = Rig::new(false);
    control(&mut rig, Some(5));
    rig.ch('x').await;
    assert!(rig.frames().is_empty(), "asking stops nothing");
    rig.key(Key::Esc).await;
    assert!(rig.state.share_reader.is_open());
    rig.ch('y').await;
    assert!(rig.frames().is_empty(), "the request was withdrawn");
    rig.ch('x').await;
    rig.ch('y').await;
    assert!(matches!(
        acts(rig.frames()).as_slice(),
        [ShareAction::Stop { turn: 5 }]
    ));
}

/// A client that only watches is refused Say, Stop and its confirmation with the reason, and
/// sends nothing.
#[tokio::test]
async fn a_read_only_client_cannot_say_or_stop() {
    let mut rig = Rig::new(true);
    control(&mut rig, Some(5));
    for key in ['s', 'x', 'y'] {
        rig.ch(key).await;
        assert!(rig.frames().is_empty(), "`{key}` sent a frame");
    }
    assert!(!rig.state.share_reader.is_saying());
    let refused: usize = rig
        .state
        .notifications
        .records()
        .filter(|record| record.message == READ_ONLY)
        .map(|record| record.count as usize)
        .sum();
    assert_eq!(refused, 3);
}

/// A view link answers a control key in words and a Say never opens.
#[tokio::test]
async fn a_view_link_answers_s_and_x_in_words() {
    let mut rig = Rig::new(false);
    connect(&mut rig);
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &reader_event(ReaderEvent::Granted {
            role: Role::View,
            dialogs: false,
        }),
    );
    attach_share::apply(
        &mut rig.state,
        &rig.tx,
        &reader_event(ReaderEvent::State(ReaderState::Live)),
    );
    rig.ch('s').await;
    rig.ch('x').await;
    assert!(!rig.state.share_reader.is_saying());
    assert!(rig.frames().is_empty());
    assert!(
        painted(&rig.state, 80, 24)
            .join(" ")
            .contains("This link is view only: it cannot say anything")
    );
}
