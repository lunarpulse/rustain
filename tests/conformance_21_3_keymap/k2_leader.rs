//! K2 — the `Ctrl+X` leader from the registry through the local front door
//! (AC2, KG-6). Attached legs: `cargo test --lib story21_3_attached_` in
//! `attach_keys.rs`. Effects are asserted by value (returned action, state,
//! recorded notices), never "the resolver returned X".

use rustain::adapters::tui::app::InputAction;
use rustain::adapters::tui::keymap::Key;
use rustain::adapters::tui::notifications::{self, NoticeSeverity, NoticeSource};
use rustain::adapters::tui::presentation::{Surface, is_open};
use rustain::adapters::tui::state::TuiState;
use rustain::domain::models::FocusState;

use super::support::{is_inert, paint_screen, press};

/// A wide state: panels are available (>= 120 columns).
fn wide() -> TuiState {
    let mut state = TuiState::new(130, 30);
    state.monitor = true;
    state
}

fn leader(state: &mut TuiState, follow_up: Key) -> InputAction {
    assert_eq!(press(state, Key::Ctrl('x')), InputAction::Consumed);
    assert!(state.pending_leader.is_some(), "Ctrl+X opens the leader");
    press(state, follow_up)
}

fn notices(state: &TuiState) -> Vec<(NoticeSeverity, String)> {
    state
        .notifications
        .records()
        .map(|r| (r.severity, r.message.clone()))
        .collect()
}

#[test]
fn every_leader_follow_up_runs_its_command_by_value() {
    // `h` asks for the History window (21-7 7-E: a frame, at every width); `t` (21-7, 7-D)
    // opens the Mission Control Tasks tab at any width (below).
    {
        let key = 'h';
        let mut state = wide();
        assert_eq!(
            leader(&mut state, Key::Char(key)),
            InputAction::OpenHistory,
            "{key}"
        );
        assert!(state.pending_leader.is_none(), "{key}: the leader closed");
        assert_eq!(
            state.focus,
            FocusState::Input,
            "{key}: origin restored first"
        );
        assert!(notices(&state).is_empty(), "{key}: no notice on a run");
    }
    // `f` (22-2) cycles the conversation's effort: the host runs it (it needs the provider's
    // catalogue), and the chord opens no surface, writes no focus and posts no notice itself.
    for (width, height) in [(80, 24), (130, 30)] {
        let mut state = TuiState::new(width, height);
        assert_eq!(
            leader(&mut state, Key::Char('f')),
            InputAction::CycleEffort,
            "f at {width}x{height}"
        );
        assert!(state.pending_leader.is_none());
        assert!(state.modal_stack.is_empty(), "the cycle is no surface");
        assert_eq!(state.focus, FocusState::Input, "origin restored first");
        assert!(notices(&state).is_empty(), "the host posts the one notice");
    }
    // `t` (21-7, 7-D) opens the Mission Control Tasks tab at any width (the frame at once; the
    // effect reads the active conversation's plan): it is no sidebar panel any more.
    for (width, height) in [(60, 16), (80, 24), (130, 30)] {
        let mut state = TuiState::new(width, height);
        assert_eq!(
            leader(&mut state, Key::Char('t')),
            InputAction::OpenMissionControl(rustain::adapters::tui::mission_control::McTab::Tasks),
            "t at {width}x{height}"
        );
        assert_eq!(
            state.modal_stack.top().map(|frame| frame.title()),
            Some("Mission Control · Tasks")
        );
        assert!(state.pending_leader.is_none());
        assert_eq!(
            state.focus,
            FocusState::Input,
            "the frame writes no base focus"
        );
        assert!(
            notices(&state).is_empty(),
            "t at {width}x{height}: no notice on a run"
        );
    }
    // `r` (21-7, 7-A) opens the Mission Control Room tab at any width, not a sidebar panel.
    for (width, height) in [(60, 16), (80, 24), (130, 30)] {
        let mut state = TuiState::new(width, height);
        assert_eq!(
            leader(&mut state, Key::Char('r')),
            InputAction::OpenMissionControl(rustain::adapters::tui::mission_control::McTab::Room),
            "r at {width}x{height}"
        );
        assert_eq!(
            state.modal_stack.top().map(|frame| frame.title()),
            Some("Mission Control · Room")
        );
        assert!(state.pending_leader.is_none());
        assert_eq!(
            state.focus,
            FocusState::Input,
            "the frame writes no base focus"
        );
        assert!(
            notices(&state).is_empty(),
            "r at {width}x{height}: no notice on a run"
        );
    }
    // `s` (21-7, 7-C) opens the Mission Control Agents tab at any width (the frame at once; the
    // effect reads the roster) and `a` asks for the Adapters window (the effect reads the
    // health snapshot and opens it): neither is a sidebar panel.
    for (width, height) in [(60, 16), (80, 24), (130, 30)] {
        let mut state = TuiState::new(width, height);
        assert_eq!(
            leader(&mut state, Key::Char('s')),
            InputAction::OpenMissionControl(rustain::adapters::tui::mission_control::McTab::Agents),
            "s at {width}x{height}"
        );
        assert_eq!(
            state.modal_stack.top().map(|frame| frame.title()),
            Some("Mission Control · Agents")
        );
        assert_eq!(
            state.focus,
            FocusState::Input,
            "the frame writes no base focus"
        );
        assert!(
            notices(&state).is_empty(),
            "s at {width}x{height}: no notice"
        );
        let mut state = TuiState::new(width, height);
        assert_eq!(
            leader(&mut state, Key::Char('a')),
            InputAction::OpenAdapters,
            "a at {width}x{height}"
        );
        assert!(
            state.modal_stack.is_empty(),
            "a: the effect opens the window"
        );
        assert_eq!(state.focus, FocusState::Input, "a: origin restored");
        assert!(
            notices(&state).is_empty(),
            "a at {width}x{height}: no notice"
        );
    }
    // `l` (21-7, 7-B) opens the Mission Control Messages tab (the A2A log) and `e` the Artifacts
    // tab, at any width: neither is a sidebar panel any more. `l` only asks (the effect reads
    // the journal); `e` opens the frame at once.
    for (width, height) in [(60, 16), (80, 24), (130, 30)] {
        let mut state = TuiState::new(width, height);
        assert_eq!(
            leader(&mut state, Key::Char('l')),
            InputAction::OpenMessages,
            "l at {width}x{height}"
        );
        assert!(state.pending_leader.is_none());
        assert_eq!(state.focus, FocusState::Input, "l: origin restored");
        assert!(
            state.modal_stack.is_empty(),
            "l: the effect opens the frame"
        );
        assert!(
            notices(&state).is_empty(),
            "l at {width}x{height}: no notice on a run"
        );
        let mut state = TuiState::new(width, height);
        assert_eq!(
            leader(&mut state, Key::Char('e')),
            InputAction::OpenMissionControl(
                rustain::adapters::tui::mission_control::McTab::Artifacts
            ),
            "e at {width}x{height}"
        );
        assert_eq!(
            state.modal_stack.top().map(|frame| frame.title()),
            Some("Mission Control · Artifacts")
        );
        assert!(state.pending_leader.is_none());
        assert_eq!(
            state.focus,
            FocusState::Input,
            "e: the frame writes no base focus"
        );
        assert!(
            notices(&state).is_empty(),
            "e at {width}x{height}: no notice on a run"
        );
    }
    let mut state = wide();
    assert_eq!(
        leader(&mut state, Key::Char('p')),
        InputAction::OpenProfileSwitcher
    );
    let mut state = wide();
    assert_eq!(
        leader(&mut state, Key::Char('m')),
        InputAction::OpenModelSelector
    );
    let mut state = wide();
    assert!(matches!(
        leader(&mut state, Key::Char('i')),
        InputAction::Login(_)
    ));
    let mut state = wide();
    assert_eq!(
        leader(&mut state, Key::Char('u')),
        InputAction::OpenUsagePanel
    );
    let mut state = wide();
    assert_eq!(
        leader(&mut state, Key::Char('q')),
        InputAction::FocusDecisions
    );

    // `w` toggles the read-only monitor (OD-2, A16): default off, on, off; silent (no notice);
    // refused with the width remedy below 120 columns and then it toggles nothing.
    let mut state = TuiState::new(130, 30);
    assert!(!state.monitor);
    assert_eq!(leader(&mut state, Key::Char('w')), InputAction::Consumed);
    assert!(state.monitor);
    assert!(notices(&state).is_empty(), "w: no notice on a run");
    assert_eq!(leader(&mut state, Key::Char('w')), InputAction::Consumed);
    assert!(!state.monitor);
    let mut state = TuiState::new(80, 24);
    assert_eq!(leader(&mut state, Key::Char('w')), InputAction::Consumed);
    assert!(!state.monitor, "refused below 120 columns");
    assert_eq!(
        notices(&state).last().map(|(_, message)| message.as_str()),
        Some(rustain::adapters::tui::keymap::table::MONITOR_NARROW)
    );

    // `?` opens Help over the origin; `n` opens the Notification Log.
    let mut state = wide();
    assert_eq!(leader(&mut state, Key::Char('?')), InputAction::Consumed);
    assert!(is_open(&state, Surface::Help));
    assert_eq!(state.focus, FocusState::Input);
    let mut state = wide();
    assert_eq!(leader(&mut state, Key::Char('n')), InputAction::Consumed);
    assert!(state.notification_log.is_some());

    // `x` archives every visible toast.
    let mut state = wide();
    notifications::info(&mut state, NoticeSource::System, "toast");
    assert_eq!(state.notifications.visible().count(), 1);
    assert_eq!(leader(&mut state, Key::Char('x')), InputAction::Consumed);
    assert_eq!(state.notifications.visible().count(), 0);
    assert_eq!(state.notifications.records().count(), 1, "the log keeps it");

    // Letters are case-insensitive: `Ctrl+X E` = `Ctrl+X e`.
    let mut state = wide();
    assert_eq!(
        leader(&mut state, Key::Char('E')),
        InputAction::OpenMissionControl(rustain::adapters::tui::mission_control::McTab::Artifacts)
    );
}

#[test]
fn decisions_leader_opens_the_waiting_list_not_the_item() {
    use rustain::adapters::tui::decision_queue;
    use rustain::adapters::tui::notification_log::LogFacts;
    let mut state = super::support::permission();
    assert_eq!(press(&mut state, Key::Esc), InputAction::Consumed);
    assert_eq!(
        leader(&mut state, Key::Char('q')),
        InputAction::FocusDecisions
    );
    decision_queue::open_waiting(&mut state, &LogFacts::default());
    assert!(is_open(&state, Surface::DecisionQueue));
    assert!(!is_open(&state, Surface::Decision));
    assert_eq!(state.decisions.len(), 1);
}

#[test]
fn enter_sends_only_from_an_input_origin() {
    let mut state = wide();
    state.input_buffer = "hello".into();
    state.cursor_position = 5;
    assert_eq!(
        leader(&mut state, Key::Enter),
        InputAction::SubmitMessage("hello".into())
    );
    // Empty composer: nothing to send, and no notice either.
    let mut empty = wide();
    assert_eq!(leader(&mut empty, Key::Enter), InputAction::Consumed);
    assert!(notices(&empty).is_empty());
    // Chat origin: Enter has no binding here.
    let mut chat = wide();
    chat.focus = FocusState::Chat;
    assert_eq!(leader(&mut chat, Key::Enter), InputAction::Consumed);
    assert_eq!(
        notices(&chat),
        vec![(
            NoticeSeverity::Info,
            "No binding for Ctrl+X Enter in Chat".to_string()
        )]
    );
    assert_eq!(chat.focus, FocusState::Chat);
}

#[test]
fn unknown_follow_up_posts_no_binding_toast() {
    // Letters, digits, Tab, arrows, function keys, Ctrl/Alt letters, and the
    // retired local `d` (and the unbound `g`) each post exactly one info record; the origin focus
    // is restored and the composer is untouched.
    let unknown: [(Key, &str); 10] = [
        (Key::Char('j'), "j"),
        (Key::Char('5'), "5"),
        (Key::Char('g'), "g"),
        (Key::Char('d'), "d"),
        (Key::Tab, "Tab"),
        (Key::Left, "Left"),
        (Key::F(2), "F2"),
        (Key::Ctrl('a'), "Ctrl+A"),
        (Key::Ctrl('j'), "Ctrl+J"),
        (Key::Alt('z'), "Alt+Z"),
    ];
    for (key, label) in unknown {
        let mut state = wide();
        state.input_buffer = "keep".into();
        state.cursor_position = 4;
        let action = leader(&mut state, key);
        assert!(is_inert(&action), "{label}: {action:?}");
        assert!(state.pending_leader.is_none(), "{label}: the leader closed");
        assert_eq!(state.focus, FocusState::Input, "{label}: origin restored");
        assert_eq!(state.input_buffer, "keep", "{label}: composer unchanged");
        assert_eq!(
            notices(&state),
            vec![(
                NoticeSeverity::Info,
                format!("No binding for Ctrl+X {label} in Input")
            )],
            "{label}"
        );
    }
    // Positive control: a bound key posts no such notice.
    let mut state = wide();
    let _ = leader(&mut state, Key::Char('p'));
    assert!(notices(&state).is_empty());
}

#[test]
fn escape_and_ctrl_c_cancel_the_leader_silently() {
    for key in [Key::Esc, Key::Ctrl('c')] {
        let mut state = wide();
        state.focus = FocusState::Chat;
        let action = leader(&mut state, key);
        assert_eq!(action, InputAction::Consumed, "{key:?}: never CancelOrQuit");
        assert!(state.pending_leader.is_none());
        assert_eq!(state.focus, FocusState::Chat);
        assert!(notices(&state).is_empty(), "{key:?}: silent");
    }
}

#[test]
fn history_chord_answers_at_every_width_with_no_narrow_refusal() {
    // 21-7 7-E: History is a frame of its own, so `Ctrl+X h` opens it at every local width: the
    // 120-column refusal (`PANEL_NARROW`) is gone; the key never moves focus or posts a notice.
    for (width, height) in [(60, 16), (80, 24), (119, 30), (120, 30), (130, 30)] {
        let mut state = TuiState::new(width, height);
        let action = leader(&mut state, Key::Char('h'));
        assert_eq!(action, InputAction::OpenHistory, "{width} cols");
        assert_eq!(
            state.focus,
            FocusState::Input,
            "{width} cols: focus unchanged"
        );
        assert!(
            notices(&state).is_empty(),
            "{width} cols: no refusal notice"
        );
    }
    // Control: the Usage overlay needs no sidebar column, so it still runs.
    let mut state = TuiState::new(80, 24);
    assert_eq!(
        leader(&mut state, Key::Char('u')),
        InputAction::OpenUsagePanel
    );
}

#[test]
fn the_leader_is_untimed_across_ticks() {
    let mut state = wide();
    assert_eq!(press(&mut state, Key::Ctrl('x')), InputAction::Consumed);
    for _ in 0..500 {
        notifications::tick(&mut state);
    }
    assert!(state.pending_leader.is_some(), "no timeout closes the menu");
    assert_eq!(press(&mut state, Key::Char('h')), InputAction::OpenHistory);
}

#[test]
fn which_key_frame_is_painted_then_a_chord_key_dismisses_it() {
    // Ctrl+X paints the bordered which-key frame; the literal `a` is the bound Adapters chord:
    // the leader consumes it (it never reaches the composer draft) and the frame leaves the screen.
    let mut state = TuiState::new(80, 24);
    state.input_buffer = "draft".into();
    state.cursor_position = 3;
    assert_eq!(press(&mut state, Key::Ctrl('x')), InputAction::Consumed);
    let open = paint_screen(&state);
    let lines: Vec<&str> = open.lines().collect();
    let top = lines
        .iter()
        .position(|l| l.starts_with("\u{250c} Ctrl+X \u{2500}") && l.ends_with('\u{2510}'))
        .unwrap_or_else(|| panic!("bordered `Ctrl+X` heading missing:\n{open}"));
    let bottom = lines[top..]
        .iter()
        .position(|l| l.starts_with('\u{2514}') && l.ends_with('\u{2518}'))
        .map(|n| top + n)
        .unwrap_or_else(|| panic!("frame bottom border missing:\n{open}"));
    let inside = |item: &str| {
        lines[top + 1..bottom]
            .iter()
            .any(|l| l.starts_with('\u{2502}') && l.ends_with('\u{2502}') && l.contains(item))
    };
    assert!(
        inside("[P] Profile"),
        "`[P] Profile` inside the frame:\n{open}"
    );
    assert!(
        inside("[A] Adapters"),
        "`[A] Adapters` inside the frame:\n{open}"
    );

    assert_eq!(
        press(&mut state, Key::Char('a')),
        InputAction::OpenAdapters,
        "`a` runs the Adapters chord"
    );
    assert!(
        state.pending_leader.is_none(),
        "the chord closed the leader"
    );
    assert_eq!(
        state.input_buffer, "draft",
        "`a` did not leak into the draft"
    );
    assert_eq!(state.cursor_position, 3, "cursor untouched");
    let closed = paint_screen(&state);
    assert!(
        !closed.contains("\u{250c} Ctrl+X ")
            && !closed.contains("[P] Profile")
            && !closed.contains("[A] Adapters"),
        "which-key frame gone after the chord:\n{closed}"
    );
}
