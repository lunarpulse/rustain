//! K10 / AC20 / A21 (21-7 slice 7-E): History as an L2 frame. The rows are a snapshot of the
//! in-memory session index (no storage read at draw); `Enter` names the selected conversation
//! by id, `d` raises the delete decision for that **id** even after the list changed underneath,
//! `/` pushes CrossSearch and `Esc` returns to History with its selection, a cancelled delete
//! leaves History on top again, the delete-all clear empties an open window, and the launchpad
//! key line names `^X h History` at every local width. Keys travel as crossterm events through
//! the local host's decoder; assertions read painted cells, the frame stack and the decoded effects.
use super::support::*;
use rustain::adapters::tui::app::InputAction;
use rustain::adapters::tui::decision_queue::{self, INERT_AFTER_PAINT};
use rustain::adapters::tui::keymap::table::attached_mission_remedy;
use rustain::adapters::tui::keymap::{AvailCtx, Host, Key, LeaderStep, leader_step};
use rustain::adapters::tui::presentation::Surface;
use rustain::domain::models::plan::{Plan, PlanStatus, PlanTask, PlanTaskStatus};
use rustain::domain::models::{ConversationSummary, FocusState, Turn, TurnPart};
use rustain::domain::services::session_index::SessionIndex;
use rustain::infrastructure::runtime::history_bridge;
use std::time::Duration;

async fn rig(width: u16, height: u16) -> Rig {
    Rig::plain(Workspace::new().await, width, height).await
}

fn now() -> i64 {
    rustain::domain::models::session_meta::now_unix()
}

/// A session index holding `(id, title)` newest first.
fn index(entries: &[(&str, &str)]) -> SessionIndex {
    let now = now();
    SessionIndex::build(
        entries
            .iter()
            .enumerate()
            .map(|(n, (id, title))| ConversationSummary {
                id: (*id).to_owned(),
                title: (*title).to_owned(),
                created_at: now - 10_000,
                updated_at: now - i64::try_from(n).unwrap(),
                message_count: 3,
                has_fork_source: false,
            })
            .collect(),
    )
}

/// `Ctrl+X h` through the local front door, the effect the loop runs, a production draw.
fn open_history(rig: &mut Rig) {
    assert_eq!(rig.key(Key::Ctrl('x')), InputAction::Consumed);
    assert_eq!(rig.key(Key::Char('h')), InputAction::OpenHistory);
    history_bridge::open(&mut rig.f.h.state, &rig.f.sessions);
    rig.paint();
}

fn window(rig: &Rig) -> &rustain::adapters::tui::history_window::HistoryWindowState {
    rig.f
        .h
        .state
        .history_window
        .as_ref()
        .expect("History window")
}

fn selected(rig: &Rig) -> Option<String> {
    window(rig).selected_id().map(str::to_owned)
}

fn painted(rig: &Rig) -> String {
    lines(rig).join("\n")
}

#[tokio::test]
async fn the_chord_opens_history_at_every_width_from_the_snapshot_and_a_repaint_reads_nothing() {
    for (width, height) in [(60u16, 16u16), (80, 24), (130, 30)] {
        let mut rig = rig(width, height).await;
        rig.f.sessions = index(&[("a", "Alpha session"), ("b", "Beta plans")]);
        let composer = composer_rows(&rig);
        open_history(&mut rig);
        assert_eq!(
            top_surface(&rig),
            Some(Surface::History),
            "{width}x{height}"
        );
        assert_eq!(top_title(&rig).as_deref(), Some("History"));
        let all = painted(&rig);
        assert!(
            all.contains("Alpha session") && all.contains("Beta plans"),
            "{width}x{height}: {all}"
        );
        assert!(all.contains("3 msgs") && all.contains("just now"), "{all}");
        assert!(
            !all.contains("120 columns"),
            "no sidebar-width floor: {all}"
        );
        assert_eq!(
            composer_rows(&rig),
            composer,
            "the frame writes no composer cell"
        );
        assert!(rail_line(&rig).contains("Open"), "{}", rail_line(&rig));
        // Repaints re-read nothing: the snapshot is taken once (a minute boundary may add one
        // re-write of the ages, never one per repaint).
        for _ in 0..3 {
            rig.paint();
        }
        assert!(
            window(&rig).builds() <= 2,
            "{} snapshots after four draws",
            window(&rig).builds()
        );
        // The way out is always painted and works.
        assert_eq!(rig.key(Key::Esc), InputAction::Consumed);
        assert_eq!(top_surface(&rig), None);
    }
}
#[tokio::test]
async fn history_opens_whole_over_a_yielded_strip_at_60x16() {
    let mut rig = rig(60, 16).await;
    let plan = Plan {
        id: "p1".to_owned(),
        title: "Release".to_owned(),
        tasks: vec![PlanTask {
            number: 1,
            title: "Compile".to_owned(),
            description: String::new(),
            depends_on: vec![],
            status: PlanTaskStatus::Completed,
            started_at_ms: None,
            completed_at_ms: None,
            result: None,
            error: None,
            waiting_on: vec![],
            delegated_to: None,
            sub_tasks: vec![],
        }],
        estimated_effort: None,
        status: PlanStatus::Executing,
        created_at: 1,
        resolved_at: None,
        host_message_id: None,
        origin_restrictions: None,
    };
    rig.f
        .tabs
        .active_tab_mut()
        .conversation
        .plans
        .insert("p1".to_owned(), plan);
    rig.f.h.state.task_panel_state.last_executed_plan_id = Some("p1".to_owned());
    rig.f.sessions = index(&[("a", "Alpha")]);
    rig.paint();
    assert!(rig.f.h.state.input_buffer.is_empty());
    let strip = rig
        .f
        .layout()
        .mission_strip
        .expect("empty composer leaves a strip");
    assert_eq!(lines(&rig)[usize::from(strip.y)].trim_end(), "Tasks 1/1");
    assert_eq!(rig.key(Key::Char('i')), InputAction::Consumed);
    assert_eq!(rig.f.h.state.focus, FocusState::Input);

    for line in 0..8 {
        if line > 0 {
            assert_eq!(rig.key(Key::AltEnter), InputAction::Consumed);
        }
        for c in "draft line".chars() {
            assert_eq!(rig.key(Key::Char(c)), InputAction::Consumed);
        }
        if line == 6 {
            rig.paint();
            let strip = rig
                .f
                .layout()
                .mission_strip
                .expect("seven lines keep the strip");
            assert_eq!(lines(&rig)[usize::from(strip.y)].trim_end(), "Tasks 1/1");
        }
    }
    assert_eq!(rig.f.h.state.input_buffer, ["draft line"; 8].join("\n"));
    rig.paint();
    let layout = rig.f.layout();
    assert!(
        layout.mission_strip.is_none(),
        "eight lines yield the strip"
    );
    assert!(!lines(&rig).iter().any(|row| row.contains("Tasks 1/1")));
    let status_before = status_row(&rig);
    assert!(!status_before.trim().is_empty());

    open_history(&mut rig);
    assert_eq!(top_surface(&rig), Some(Surface::History));
    let frame = frame_rect(&rig);
    let status_y = rig.f.layout().status_bar.y;
    assert_eq!(frame.height, 5, "{frame:?}");
    assert_eq!(frame.bottom(), status_y, "{frame:?}, status at {status_y}");
    let buffer = rig.f.buffer();
    let row = |y| {
        (frame.x..frame.right())
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
    };
    let top = row(frame.y);
    assert!(
        top.starts_with('┌') && top.contains("History") && top.ends_with('┐'),
        "{top:?}"
    );
    for y in frame.y + 1..frame.bottom() - 1 {
        let inside = row(y);
        assert!(
            inside.starts_with('│') && inside.ends_with('│'),
            "{inside:?}"
        );
    }
    let first_body = row(frame.y + 1);
    assert!(first_body.contains("Alpha"), "{first_body:?}");
    let rail = row(frame.bottom() - 2);
    assert!(rail.contains("Open") && rail.contains("Esc"), "{rail:?}");
    let bottom = row(frame.bottom() - 1);
    let rule = bottom
        .strip_prefix('└')
        .and_then(|rest| rest.strip_suffix('┘'));
    assert!(
        rule.is_some_and(|rule| !rule.is_empty() && rule.chars().all(|cell| cell == '─')),
        "{bottom:?}"
    );
    let same_paint = lines(&rig);
    assert_eq!(
        same_paint[usize::from(frame.bottom())],
        status_before,
        "the painted status row is directly below the intact History border"
    );
    assert!(
        !same_paint.iter().any(|row| row.contains("Tasks 1/1")),
        "the strip is absent from the same paint as the open History frame"
    );
}

#[tokio::test]
async fn enter_names_the_selected_history_id() {
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha"), ("b", "Beta"), ("c", "Gamma")]);
    open_history(&mut rig);
    assert_eq!(
        selected(&rig).as_deref(),
        Some("a"),
        "the first row until moved"
    );
    rig.key(Key::Char('j'));
    rig.paint();
    assert_eq!(selected(&rig).as_deref(), Some("b"));
    assert!(painted(&rig).contains("▸ "), "the selected row is marked");
    assert_eq!(
        row_marked_and_bold(&rig, "Beta"),
        (true, true),
        "the painted selected row is Beta"
    );
    assert_eq!(
        row_marked_and_bold(&rig, "Alpha"),
        (false, false),
        "the unselected first row carries no marker"
    );
    assert_eq!(
        rig.key(Key::Enter),
        InputAction::OpenHistoryEntry("b".to_owned()),
        "Enter names the id of the painted selected row, not the first row"
    );
}

/// TUI-6 #11 (`test_sidebar_open_conversation_with_enter`): `Enter` on the selected row opens
/// that conversation in the Stage and the shell is Ready afterwards. The effect is the
/// event loop's open path (the active tab now holds the chosen conversation, `finish_open`),
/// followed by a production draw: the chosen transcript is painted inside the Stage rectangle,
/// the previous transcript and the History frame are gone, and the status row reads `Ready`.
#[tokio::test]
async fn enter_opens_the_selected_conversation_in_the_stage_and_the_shell_is_ready() {
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha"), ("b", "Beta")]);
    let previous = "Stage answer paragraph.";
    let opened = "Beta distinct reply";
    rig.paint();
    assert!(
        painted(&rig).contains(previous),
        "the active conversation is painted before opening: {}",
        painted(&rig)
    );
    open_history(&mut rig);
    rig.key(Key::Char('j'));
    rig.paint();
    assert_eq!(
        rig.key(Key::Enter),
        InputAction::OpenHistoryEntry("b".to_owned())
    );

    // The loop's effect for an id that is not open: a new tab takes the loaded conversation
    // (its own render state, as in production), then the window closes and the Stage owns
    // focus.
    let mut turn = Turn::new("fixture-model".into(), 0);
    turn.push_part(|id| TurnPart::Prose {
        id,
        text: opened.to_owned(),
    });
    rig.f.tabs.create_tab();
    let conversation = &mut rig.f.tabs.active_tab_mut().conversation;
    conversation.turns = vec![turn];
    conversation.rebuild_messages_mirror();
    rig.f.load();
    history_bridge::finish_open(&mut rig.f.h.state);
    rig.paint();

    assert_eq!(top_surface(&rig), None, "the History frame is gone");
    assert_eq!(rig.f.h.state.focus, FocusState::Chat);
    let all = lines(&rig);
    let stage = rig.f.layout().chat_pane;
    let stage_rows = &all[usize::from(stage.y)..usize::from(stage.bottom())];
    assert!(
        stage_rows.iter().any(|row| row.contains(opened)),
        "the opened transcript is painted in the Stage {stage:?}:\n{}",
        all.join("\n")
    );
    assert!(
        !all.iter()
            .any(|row| row.contains(previous) || row.contains("┌History")),
        "neither the previous transcript nor the History frame remains:\n{}",
        all.join("\n")
    );
    assert!(
        status_row(&rig).contains("Ready"),
        "the shell is Ready after the open: {}",
        status_row(&rig)
    );
}

/// Whether the painted row of `title` carries the `▸ ` marker before it (the two-cell session
/// indicator sits between them) and whether its title cell is bold (the selected-row style).
fn row_marked_and_bold(rig: &Rig, title: &str) -> (bool, bool) {
    let buffer = rig.f.h.terminal.backend().buffer();
    let (y, row, byte) = lines(rig)
        .into_iter()
        .enumerate()
        .find_map(|(y, row)| row.find(title).map(|byte| (y, row, byte)))
        .unwrap_or_else(|| panic!("`{title}` is not painted:\n{}", painted(rig)));
    let prefix = &row[..byte];
    let x = u16::try_from(prefix.chars().count()).unwrap();
    let y = u16::try_from(y).unwrap();
    let bold = buffer[(x, y)]
        .modifier
        .contains(ratatui::style::Modifier::BOLD);
    (prefix.contains("▸ "), bold)
}

#[tokio::test]
async fn chord_j_k_move_the_painted_selection_while_history_stays_and_esc_closes_it() {
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha session"), ("b", "Beta plans")]);
    let composer = composer_rows(&rig);
    let before = painted(&rig);
    assert!(
        !before.contains("┌History") && !before.contains("Alpha session"),
        "nothing before the chord"
    );
    // Real key decode: `Ctrl+X` then `h` raises OpenHistory, then the open effect and a draw.
    open_history(&mut rig);
    assert_eq!(top_surface(&rig), Some(Surface::History));
    assert_eq!(top_title(&rig).as_deref(), Some("History"));
    assert!(painted(&rig).contains("┌History"), "the frame is painted");
    assert_eq!(selected(&rig).as_deref(), Some("a"));
    let (alpha_marked, alpha_bold) = row_marked_and_bold(&rig, "Alpha session");
    let (beta_marked, beta_bold) = row_marked_and_bold(&rig, "Beta plans");
    assert!(alpha_marked && alpha_bold, "the first row is highlighted");
    assert!(!beta_marked && !beta_bold, "the second row is plain");

    // `j` moves the selected id and the painted highlight; the window stays on top.
    assert_eq!(rig.key(Key::Char('j')), InputAction::Consumed);
    rig.paint();
    assert_eq!(selected(&rig).as_deref(), Some("b"));
    assert_eq!(top_surface(&rig), Some(Surface::History));
    assert!(painted(&rig).contains("┌History"));
    let (alpha_marked, alpha_bold) = row_marked_and_bold(&rig, "Alpha session");
    let (beta_marked, beta_bold) = row_marked_and_bold(&rig, "Beta plans");
    assert!(
        !alpha_marked && !alpha_bold,
        "the highlight left the first row"
    );
    assert!(
        beta_marked && beta_bold,
        "the highlight is on the second row"
    );

    // `k` moves it back.
    assert_eq!(rig.key(Key::Char('k')), InputAction::Consumed);
    rig.paint();
    assert_eq!(selected(&rig).as_deref(), Some("a"));
    assert_eq!(top_surface(&rig), Some(Surface::History));
    assert!(painted(&rig).contains("┌History"));
    let (alpha_marked, alpha_bold) = row_marked_and_bold(&rig, "Alpha session");
    let (beta_marked, beta_bold) = row_marked_and_bold(&rig, "Beta plans");
    assert!(
        alpha_marked && alpha_bold,
        "the highlight returned to the first row"
    );
    assert!(!beta_marked && !beta_bold);

    // `Esc` closes the frame: no frame, no rows in the paint, the composer untouched.
    assert_eq!(rig.key(Key::Esc), InputAction::Consumed);
    rig.paint();
    assert_eq!(top_surface(&rig), None);
    assert!(rig.f.h.state.history_window.is_none());
    let all = painted(&rig);
    assert!(
        !all.contains("┌History") && !all.contains("Alpha session") && !all.contains("Beta plans"),
        "{all}"
    );
    assert_eq!(composer_rows(&rig), composer, "the composer remains");
}

#[tokio::test]
async fn raw_key_variants_and_unbound_keys_never_act() {
    use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha"), ("b", "Beta")]);
    open_history(&mut rig);
    let draft = rig.f.h.state.input_buffer.clone();
    // Only a plain Press acts (RU-29): a Release, a Repeat and an Alt variant are dropped.
    for (code, modifiers, kind) in [
        (KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Release),
        (
            KeyCode::Char('d'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        ),
        (KeyCode::Char('d'), KeyModifiers::NONE, KeyEventKind::Repeat),
        (KeyCode::Char('d'), KeyModifiers::ALT, KeyEventKind::Press),
        (KeyCode::Char('/'), KeyModifiers::ALT, KeyEventKind::Press),
    ] {
        assert_eq!(
            raw(&mut rig, code, modifiers, kind),
            None,
            "{code:?} {kind:?}"
        );
    }
    // Unbound printables are swallowed: nothing reaches the composer, the frame stays.
    for key in [
        Key::Char('x'),
        Key::Char('q'),
        Key::Char('m'),
        Key::Char('c'),
    ] {
        assert_eq!(rig.key(key), InputAction::Consumed, "{key:?}");
        assert_eq!(top_surface(&rig), Some(Surface::History), "{key:?}");
        assert_eq!(rig.f.h.state.input_buffer, draft, "{key:?}");
    }
    // Positive control: the same plain Press of a bound key acts.
    assert_eq!(
        rig.key(Key::Char('d')),
        InputAction::DeleteHistoryEntry("a".to_owned())
    );
}

#[tokio::test]
async fn history_delete_targets_the_selected_id_after_the_list_changes() {
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha"), ("b", "Beta plans"), ("c", "Gamma")]);
    open_history(&mut rig);
    rig.key(Key::Char('j'));
    rig.paint();
    assert_eq!(selected(&rig).as_deref(), Some("b"));
    // The list changes underneath: a new conversation lands first, `b` is now the third row.
    rig.f
        .sessions
        .touch("new", Some("Newest".to_owned()), Some(1));
    rig.paint();
    assert_eq!(rig.f.sessions.entries()[0].conversation_id, "new");
    assert_eq!(
        selected(&rig).as_deref(),
        Some("b"),
        "the selection is the id"
    );
    // `d` names `b`, not whatever sits at the old row index, and the effect raises the delete
    // decision for exactly that conversation (its title is painted in the question).
    let action = rig.key(Key::Char('d'));
    assert_eq!(action, InputAction::DeleteHistoryEntry("b".to_owned()));
    let InputAction::DeleteHistoryEntry(id) = action else {
        unreachable!()
    };
    history_bridge::delete_entry(&mut rig.f.h.state, &rig.f.sessions, "other-active", 2, &id);
    rig.paint();
    assert_eq!(top_surface(&rig), Some(Surface::Decision));
    let all = painted(&rig);
    assert!(all.contains("Delete \"Beta plans\"?"), "{all}");
    assert!(!all.contains("Delete \"Alpha\"?"));
}

#[tokio::test]
async fn deleting_a_conversation_that_left_the_index_raises_nothing_and_says_so() {
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha"), ("b", "Beta")]);
    open_history(&mut rig);
    rig.f.sessions.remove("b");
    history_bridge::delete_entry(&mut rig.f.h.state, &rig.f.sessions, "a", 2, "b");
    assert!(
        !rig.f
            .h
            .state
            .decisions
            .holds(decision_queue::DecisionKind::DeleteConversations)
    );
    assert_eq!(
        top_surface(&rig),
        Some(Surface::History),
        "no decision frame"
    );
    let notices: Vec<String> = rig
        .f
        .h
        .state
        .notifications
        .records()
        .map(|record| record.message.clone())
        .collect();
    assert!(
        notices.iter().any(|m| m == history_bridge::GONE),
        "{notices:?}"
    );
    // The only open conversation is never offered for deletion (control: it is refused with
    // its own words and no decision either).
    history_bridge::delete_entry(&mut rig.f.h.state, &rig.f.sessions, "a", 1, "a");
    assert!(
        !rig.f
            .h
            .state
            .decisions
            .holds(decision_queue::DecisionKind::DeleteConversations)
    );
}

#[tokio::test]
async fn a_selected_conversation_that_leaves_shows_a_placeholder_and_is_never_rebound() {
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha"), ("b", "Beta"), ("c", "Gamma")]);
    open_history(&mut rig);
    rig.key(Key::Char('j'));
    rig.paint();
    rig.f.sessions.remove("b");
    rig.paint();
    let all = painted(&rig);
    assert!(all.contains("Beta is no longer available"), "{all}");
    assert!(all.contains("Alpha") && all.contains("Gamma"));
    assert_eq!(selected(&rig), None, "never rebound to the next row");
    // `Enter` and `d` are inert on the placeholder (their hints are not painted either).
    assert_eq!(rig.key(Key::Enter), InputAction::Consumed);
    assert_eq!(rig.key(Key::Char('d')), InputAction::Consumed);
    assert!(!rail_line(&rig).contains("Open"), "{}", rail_line(&rig));
    // Moving off the placeholder selects a real row again.
    rig.key(Key::Char('j'));
    rig.paint();
    assert_eq!(selected(&rig).as_deref(), Some("c"));
}

#[tokio::test]
async fn slash_pushes_cross_search_and_esc_returns_to_history_with_its_selection() {
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha"), ("b", "Beta"), ("c", "Gamma")]);
    let composer = composer_rows(&rig);
    open_history(&mut rig);
    assert_eq!(rig.key(Key::Char('j')), InputAction::Consumed);
    rig.paint();
    assert_eq!(row_marked_and_bold(&rig, "Beta"), (true, true));
    let focus = rig.f.h.state.focus.clone();
    let draft = rig.f.h.state.input_buffer.clone();

    // `/` through the real handler: the compositor paints the breadcrumb rail and an empty bar.
    assert_eq!(rig.key(Key::Char('/')), InputAction::OpenCrossSearch);
    rig.paint();
    assert_eq!(top_surface(&rig), Some(Surface::CrossSearch));
    assert_eq!(rig.f.h.state.modal_stack.len(), 2, "History stays beneath");
    assert_eq!(cross_search_query_row(&rig), "/");

    for c in "hello".chars() {
        assert_eq!(rig.key(Key::Char(c)), InputAction::CrossSearchQueryChanged);
    }
    rig.paint();
    assert_eq!(rig.f.h.state.cross_search.query.as_str(), "hello");
    assert_eq!(cross_search_query_row(&rig), "/ hello");
    assert_eq!(rig.f.h.state.focus, focus, "the base focus is not written");
    assert_eq!(
        rig.f.h.state.input_buffer, draft,
        "the composer is untouched"
    );

    // Esc asks the loop to close the search; its effect leaves History on top, same selection.
    assert_eq!(rig.key(Key::Esc), InputAction::CloseCrossSearch);
    rustain::adapters::tui::handlers::export::close_cross_search(&mut rig.f.h.state);
    rig.paint();
    assert_eq!(top_surface(&rig), Some(Surface::History));
    assert_eq!(selected(&rig).as_deref(), Some("b"));
    assert_eq!(rig.f.h.state.focus, focus);
    let all = painted(&rig);
    assert!(
        all.contains("┌History") && !all.contains("Cross-Search") && !all.contains("hello"),
        "{all}"
    );
    assert_eq!(row_marked_and_bold(&rig, "Alpha"), (false, false));
    assert_eq!(row_marked_and_bold(&rig, "Beta"), (true, true));

    // A real Esc now closes History; nothing repaints Cross-Search.
    assert_eq!(rig.key(Key::Esc), InputAction::Consumed);
    rig.paint();
    assert_eq!(top_surface(&rig), None);
    assert!(!painted(&rig).contains("Cross-Search"));
    assert_eq!(composer_rows(&rig), composer, "the composer remains");
}

/// The Cross-Search frame's query row content: located by its breadcrumb rail (padded by one
/// space each side in compose), cut between the frame's own vertical border cells.
fn cross_search_query_row(rig: &Rig) -> String {
    let all: Vec<Vec<char>> = lines(rig).iter().map(|r| r.chars().collect()).collect();
    let (y, rail) = all
        .iter()
        .enumerate()
        .find(|(_, row)| {
            row.iter()
                .collect::<String>()
                .contains(" History › Cross-Search ")
        })
        .unwrap_or_else(|| panic!("no Cross-Search rail:\n{}", painted(rig)));
    let left = rail.iter().position(|c| *c == '┌').expect("left corner");
    let right = rail.iter().rposition(|c| *c == '┐').expect("right corner");
    let row = &all[y + 1];
    assert!(
        row[left] == '│' && row[right] == '│',
        "frame borders: {row:?}"
    );
    row[left + 1..right]
        .iter()
        .collect::<String>()
        .trim_end()
        .to_owned()
}

#[tokio::test]
async fn a_cancelled_delete_restores_the_history_frame_as_the_top_frame() {
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha"), ("b", "Beta")]);
    open_history(&mut rig);
    rig.key(Key::Char('j'));
    rig.paint();
    let InputAction::DeleteHistoryEntry(id) = rig.key(Key::Char('d')) else {
        panic!("`d` must name the selected conversation");
    };
    history_bridge::delete_entry(&mut rig.f.h.state, &rig.f.sessions, "a", 2, &id);
    rig.paint();
    assert_eq!(top_surface(&rig), Some(Surface::Decision));
    rig.f
        .clock
        .advance(INERT_AFTER_PAINT + Duration::from_millis(1));
    let action = rig.key(Key::Char('n'));
    assert_eq!(action, InputAction::CancelDelete);
    // The loop's effect: the cancelled delete settles and History is the top frame again with
    // its selection, the composer focus where it was.
    let focus = rig.f.h.state.focus.clone();
    decision_queue::apply_resolved_action(&mut rig.f.h.state, action);
    rig.paint();
    assert_eq!(top_surface(&rig), Some(Surface::History));
    assert_eq!(selected(&rig).as_deref(), Some("b"));
    assert_eq!(rig.f.h.state.focus, focus);
    assert!(
        !rig.f
            .h
            .state
            .decisions
            .holds(decision_queue::DecisionKind::DeleteConversations)
    );
}

#[tokio::test]
async fn delete_all_empties_the_open_window_and_its_keys_go_inert() {
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha"), ("b", "Beta")]);
    open_history(&mut rig);
    assert!(painted(&rig).contains("Alpha"));
    // The confirmed bulk delete clears the index before it spawns the deletions.
    rig.f.sessions.clear();
    rig.paint();
    let all = painted(&rig);
    assert!(all.contains("No conversations"), "{all}");
    assert!(!all.contains("Alpha") && !all.contains("Beta"));
    assert_eq!(selected(&rig), None);
    assert_eq!(rig.key(Key::Enter), InputAction::Consumed);
    assert_eq!(rig.key(Key::Char('d')), InputAction::Consumed);
    assert!(!rail_line(&rig).contains("Open"), "{}", rail_line(&rig));
    assert_eq!(
        top_surface(&rig),
        Some(Surface::History),
        "the window stays open"
    );
}

#[tokio::test]
async fn titles_are_sanitized_and_the_age_and_count_survive_a_long_title() {
    let mut rig = rig(60, 16).await;
    let evil = format!("\u{1b}[31mred\u{202e}\nforged row {}", "x".repeat(120));
    rig.f.sessions = index(&[("a", &evil)]);
    open_history(&mut rig);
    let all = painted(&rig);
    assert!(
        !all.chars()
            .any(|c| (c.is_control() && c != '\n') || c == '\u{202e}'),
        "{all:?}"
    );
    assert!(all.contains("red forged row"), "{all}");
    let row = lines(&rig)
        .into_iter()
        .find(|row| row.contains("red forged row"))
        .expect("the row");
    assert!(
        row.contains("just now · 3 msgs") || row.contains("· 3 msgs"),
        "{row}"
    );
    assert!(
        row.contains("..."),
        "the title is cut, not the facts: {row}"
    );
}

#[test]
fn the_attached_host_refuses_the_history_chord_with_the_one_a20_remedy() {
    for width in [60, 80, 130] {
        let avail = AvailCtx::attached(width, false);
        match leader_step(Host::Attached, Key::Char('h'), &avail, "Input") {
            LeaderStep::Unavailable(_, remedy) => {
                assert_eq!(remedy, attached_mission_remedy(), "{width}");
            }
            other => panic!("attached `h` must be refused: {other:?}"),
        }
        // Control: the same chord runs in the local host at the same width (no 120 floor).
        let local = AvailCtx::local(width);
        assert!(matches!(
            leader_step(Host::Local, Key::Char('h'), &local, "Input"),
            LeaderStep::Run(_)
        ));
    }
}

/// 7E-08: the bulk-delete effect (`history_bridge::clear_all`) empties an open window even when
/// a row was selected first: the selection names a conversation that no longer exists, and a
/// "no longer available" placeholder over an empty list would hide the empty state. An ordinary
/// single removal keeps A3's placeholder (see `a_selected_conversation_that_leaves_...`).
#[tokio::test]
async fn bulk_clear_with_an_explicit_selection_paints_the_empty_state_not_a_placeholder() {
    let mut rig = rig(80, 24).await;
    rig.f.sessions = index(&[("a", "Alpha"), ("b", "Beta")]);
    open_history(&mut rig);
    rig.key(Key::Char('j'));
    rig.paint();
    assert_eq!(selected(&rig).as_deref(), Some("b"));
    history_bridge::clear_all(&mut rig.f.h.state, &mut rig.f.sessions);
    rig.paint();
    let all = painted(&rig);
    assert!(all.contains("No conversations"), "{all}");
    assert!(!all.contains("no longer available"), "{all}");
    assert_eq!(selected(&rig), None);
    assert_eq!(rig.key(Key::Enter), InputAction::Consumed);
    assert_eq!(rig.key(Key::Char('d')), InputAction::Consumed);
}
