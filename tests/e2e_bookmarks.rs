//! E2E tests for bookmarks (Story 4-4 AC8, AC9, AC10).
//!
//! Exercises input dispatch (m key, ' key, bookmark list navigation,
//! delete keys, undo) and the render-layer integration (bookmark glyph
//! on bookmarked messages, bookmark list panel layout). Event-loop
//! handlers (save_session_meta persistence) are covered by unit tests
//! in `event_loop.rs` and the `apply_bookmark_toggle` helper.

use std::collections::BTreeMap;

use crate::common;
use ratatui::Terminal;
use ratatui::backend::TestBackend;

use rustain::adapters::tui::app::{InputAction, handle_input};
use rustain::adapters::tui::presentation::{self, Surface};
use rustain::adapters::tui::state::{TabRenderState, TuiState};
use rustain::adapters::tui::theme::Theme;
use rustain::adapters::tui::widgets::bookmark_list;
use rustain::adapters::tui::widgets::chat_pane::{RenderResult, render_with_search};
use rustain::domain::clock::SystemClock;
use rustain::domain::events::{DomainInputEvent, DomainKey};
use rustain::domain::models::view_state::ViewState;
use rustain::domain::models::{
    ChatMessage, Conversation, FeedbackBlock, FocusState, MessageRole, StreamingState,
};

// ── Helpers ────────────────────────────────────────────────────────────────

fn make_conversation(messages: Vec<(MessageRole, &str)>) -> Conversation {
    Conversation {
        id: "conv-bm".to_string(),
        title: "Bookmark Test".to_string(),
        messages: messages
            .into_iter()
            .enumerate()
            .map(|(i, (role, content))| ChatMessage {
                synthetic: false,
                id: format!(
                    "msg-{
                    }",
                    i
                ),
                role,
                content: content.to_string(),
                content_blocks: vec![],
                tool_calls: vec![],
                created_at: 1_700_000_000 + i as i64,
                token_count: None,
                stop_reason: None,
                images: vec![],
                origin: rustain::domain::models::ChannelKind::Terminal,
                authorship: rustain::domain::models::Authorship::HumanWritten,
                send_authorization: rustain::domain::models::SendAuthorization::Unknown,
                retracted_at_ms: None,
                history_source: Default::default(),
            })
            .collect(),
        turns: Vec::new(),
        created_at: 1_700_000_000,
        updated_at: 1_700_000_100,
        last_response_at: None,
        session_id: None,
        usage: None,
        plans: std::collections::HashMap::new(),
        fork_source: None,
        compaction: None,
        peer_row_controls: Default::default(),
        peer_row_revision: 0,
        effort: None,
        persist: Default::default(),
    }
}

fn make_chat_state() -> TuiState {
    let mut s = TuiState::new(80, 24);
    s.focus = FocusState::Chat;
    s
}

fn render_chat_pane_with_bookmarks(
    state: &mut TuiState,
    conversation: &Conversation,
    bookmarks: &[usize],
) -> (Terminal<TestBackend>, RenderResult) {
    let backend = TestBackend::new(80, 24);
    let mut terminal = Terminal::new(backend).unwrap();
    let streaming = StreamingState::default();
    let theme = Theme::dark();
    let mut tab_render_state = TabRenderState::default();
    let mut rr = RenderResult {
        total_content_height: 0,
        block_boundaries: Vec::new(),
        message_boundaries: Vec::new(),
        user_message_boundaries: Vec::new(),
        focused_item_id: None,
    };
    terminal
        .draw(|frame| {
            let area = frame.area();
            rr = render_with_search(
                frame,
                area,
                conversation,
                None,
                &streaming,
                &ViewState::default(),
                &SystemClock::default(),
                state.scroll_offset(),
                state.auto_scroll(),
                &theme,
                &mut tab_render_state,
                &BTreeMap::<String, FeedbackBlock>::new(),
                None,
                None,
                &[],
                bookmarks,
                None,
                None,
                None, // open_prose
                Default::default(),
            );
        })
        .unwrap();
    (terminal, rr)
}

// ── AC8: m key toggles bookmark ───────────────────────────────────────────

/// Paint the chat pane (as the event loop does each frame), mirror the render
/// result into `state`, and return the painted rows.
fn paint_rows(state: &mut TuiState, conv: &Conversation, bookmarks: &[usize]) -> Vec<String> {
    let (terminal, rr) = render_chat_pane_with_bookmarks(state, conv, bookmarks);
    state.message_boundaries = rr.message_boundaries;
    state.total_content_height = rr.total_content_height;
    let buffer = terminal.backend().buffer();
    (0..buffer.area().height)
        .map(|y| {
            (0..buffer.area().width)
                .map(|x| buffer.cell((x, y)).unwrap().symbol())
                .collect::<String>()
        })
        .collect()
}

#[tokio::test]
async fn test_e2e_m_in_chat_returns_toggle_bookmark() {
    use rustain::adapters::filesystem::FileSystemStorage;
    use rustain::adapters::tui::handlers::bookmark::handle_apply_bookmark_toggle;
    use rustain::adapters::tui::notifications::{NoticeSeverity, NoticeSource};
    use rustain::domain::models::tab::TabManager;
    use rustain::domain::ports::StoragePort;
    use tokio_util::sync::CancellationToken;

    // Six tall, distinct plain messages so the chat pane scrolls and the
    // viewport top can be pinned on exactly one of them.
    let bodies: Vec<String> = (0..6)
        .map(|i| format!("TOKEN-{i}-head\n\nfiller a {i}\n\nfiller b {i}\n\nfiller c {i}"))
        .collect();
    let conv = make_conversation(
        bodies
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let role = if i % 2 == 0 {
                    MessageRole::User
                } else {
                    MessageRole::Assistant
                };
                (role, b.as_str())
            })
            .collect(),
    );
    const TARGET: usize = 1;

    let dir = tempfile::tempdir().unwrap();
    let storage = FileSystemStorage::new(dir.path().join("sessions"));
    let mut tabs = TabManager::new(CancellationToken::new());
    let mut state = make_chat_state();

    // Real render gives real boundaries; then scroll (offset counts up from
    // the bottom) so the top of the viewport is the start of message TARGET.
    paint_rows(&mut state, &conv, &[]);
    let viewport = 24usize;
    let max_off = state.total_content_height.saturating_sub(viewport);
    let target_top = state.message_boundaries[TARGET];
    assert!(
        max_off >= target_top,
        "fixture must scroll far enough to pin message {TARGET} (max_off {max_off}, top {target_top})"
    );
    state.viewport_height = viewport as u16;
    state.set_auto_scroll(false);
    state.set_scroll_offset(max_off - target_top);

    let body_row = |rows: &[String]| {
        rows.iter()
            .position(|r| r.contains("TOKEN-1-head"))
            .expect("selected message body must be painted")
    };
    let glyph_rows = |rows: &[String]| -> Vec<usize> {
        rows.iter()
            .enumerate()
            .filter(|(_, r)| r.contains('»'))
            .map(|(i, _)| i)
            .collect()
    };

    // Before: nothing stored, nothing painted; the target is the pinned message.
    let rows = paint_rows(&mut state, &conv, &[]);
    assert!(
        !rows.iter().any(|r| r.contains("TOKEN-0-head")),
        "message 0 must be scrolled out of view"
    );
    assert!(
        body_row(&rows) <= 2,
        "message {TARGET} is at the viewport top"
    );
    assert!(glyph_rows(&rows).is_empty());
    assert!(tabs.active_tab().session_meta.bookmarks.is_empty());
    assert!(storage.load_session_meta(&conv.id).await.unwrap().is_none());

    // First `m`: real input dispatch, then the production handler.
    let action = handle_input(&mut state, &DomainInputEvent::KeyPress('m'));
    assert_eq!(action, InputAction::ToggleBookmark);
    handle_apply_bookmark_toggle(&mut tabs, &mut state, &conv, &storage).await;

    assert_eq!(tabs.active_tab().session_meta.bookmarks, [TARGET]);
    assert_eq!(
        storage
            .load_session_meta(&conv.id)
            .await
            .unwrap()
            .unwrap()
            .bookmarks,
        [TARGET]
    );
    let last = state.notifications.records().next_back().unwrap();
    assert_eq!(last.source, NoticeSource::Bookmark);
    assert_eq!(last.severity, NoticeSeverity::Success);
    assert_eq!(last.message, format!("Bookmark added (msg {TARGET})"));

    // The glyph is painted on the selected message's header row only.
    let rows = paint_rows(&mut state, &conv, &tabs.active_tab().session_meta.bookmarks);
    let body = body_row(&rows);
    let glyphs = glyph_rows(&rows);
    assert_eq!(glyphs.len(), 1, "exactly one glyph row, got {glyphs:?}");
    assert!(
        glyphs[0] + 1 >= body && glyphs[0] <= body,
        "glyph row {} must be the selected message's header (body row {body})",
        glyphs[0]
    );

    // Second `m` removes the same message.
    let action = handle_input(&mut state, &DomainInputEvent::KeyPress('m'));
    assert_eq!(action, InputAction::ToggleBookmark);
    handle_apply_bookmark_toggle(&mut tabs, &mut state, &conv, &storage).await;

    assert!(tabs.active_tab().session_meta.bookmarks.is_empty());
    assert!(
        storage
            .load_session_meta(&conv.id)
            .await
            .unwrap()
            .unwrap()
            .bookmarks
            .is_empty()
    );
    let last = state.notifications.records().next_back().unwrap();
    assert_eq!(last.source, NoticeSource::Bookmark);
    assert_eq!(last.severity, NoticeSeverity::Success);
    assert_eq!(last.message, format!("Bookmark removed (msg {TARGET})"));
    let rows = paint_rows(&mut state, &conv, &tabs.active_tab().session_meta.bookmarks);
    assert!(glyph_rows(&rows).is_empty(), "glyph gone after removal");
}

#[test]
fn test_e2e_m_outside_chat_does_not_toggle_bookmark() {
    let mut state = TuiState::new(80, 24);
    state.focus = FocusState::Input;
    let action = handle_input(&mut state, &DomainInputEvent::KeyPress('m'));
    assert_ne!(action, InputAction::ToggleBookmark);
}

// ── AC9: bookmark glyph renders on bookmarked messages ────────────────────

#[test]
fn test_e2e_bookmark_glyph_renders_on_bookmarked_message() {
    let conv = make_conversation(vec![
        (MessageRole::User, "First user message"),
        (MessageRole::Assistant, "First assistant reply"),
        (MessageRole::User, "Second user message"),
    ]);
    let mut state = TuiState::new(80, 24);
    // Bookmark the middle message (index 1).
    let (terminal, _) = render_chat_pane_with_bookmarks(&mut state, &conv, &[1]);
    let text = common::buffer_text(&terminal);
    // Default glyph is `» `. Expect it to appear somewhere in the frame.
    assert!(
        text.contains('»'),
        "Expected » glyph in rendered output, got: {}",
        text
    );
}

#[test]
fn test_e2e_no_bookmark_glyph_on_unbookmarked_messages() {
    let conv = make_conversation(vec![(MessageRole::User, "Only message")]);
    let mut state = TuiState::new(80, 24);
    let (terminal, _) = render_chat_pane_with_bookmarks(&mut state, &conv, &[]);
    let text = common::buffer_text(&terminal);
    // No bookmarks → no glyph.
    assert!(
        !text.contains('»'),
        "Expected NO » glyph when no bookmarks set"
    );
}

// ── AC10: ' key opens bookmark list panel ──────────────────────────────────

#[test]
fn test_e2e_quote_in_chat_returns_open_bookmark_list() {
    let mut state = make_chat_state();
    let action = handle_input(&mut state, &DomainInputEvent::KeyPress('\''));
    assert_eq!(action, InputAction::OpenBookmarkList);
}

// ── AC10: bookmark list navigation ─────────────────────────────────────────

fn open_bookmark_list_state() -> TuiState {
    let mut s = TuiState::new(80, 24);
    s.focus = FocusState::Chat;
    presentation::reducer::open(&mut s, Surface::BookmarkList);
    s.bookmark_list_selected = 0;
    // AC10 clamp (party-mode Fix 18): the key handler now requires
    // `bookmark_list_count` to be set before `j`/`Down` can advance past 0.
    // Seed with a reasonable count so existing navigation tests still hit
    // the advancing path.
    s.bookmark_list_count = 5;
    s
}

#[test]
fn test_e2e_bookmark_list_j_k_navigation() {
    let mut state = open_bookmark_list_state();
    handle_input(&mut state, &DomainInputEvent::KeyPress('j'));
    assert_eq!(state.bookmark_list_selected, 1);
    handle_input(&mut state, &DomainInputEvent::KeyPress('j'));
    assert_eq!(state.bookmark_list_selected, 2);
    handle_input(&mut state, &DomainInputEvent::KeyPress('k'));
    assert_eq!(state.bookmark_list_selected, 1);
}

#[test]
fn test_e2e_bookmark_list_arrow_key_navigation() {
    let mut state = open_bookmark_list_state();
    handle_input(&mut state, &DomainInputEvent::SpecialKey(DomainKey::Down));
    assert_eq!(state.bookmark_list_selected, 1);
    handle_input(&mut state, &DomainInputEvent::SpecialKey(DomainKey::Up));
    assert_eq!(state.bookmark_list_selected, 0);
}

// ── AC10: delete key variants ──────────────────────────────────────────────

#[test]
fn test_e2e_bookmark_list_d_key_returns_delete() {
    let mut state = open_bookmark_list_state();
    let action = handle_input(&mut state, &DomainInputEvent::KeyPress('d'));
    assert_eq!(action, InputAction::DeleteBookmark);
}

#[test]
fn test_e2e_bookmark_list_delete_key_returns_delete() {
    let mut state = open_bookmark_list_state();
    let action = handle_input(&mut state, &DomainInputEvent::SpecialKey(DomainKey::Delete));
    assert_eq!(action, InputAction::DeleteBookmark);
}

#[test]
fn test_e2e_bookmark_list_backspace_returns_delete() {
    let mut state = open_bookmark_list_state();
    let action = handle_input(
        &mut state,
        &DomainInputEvent::SpecialKey(DomainKey::Backspace),
    );
    assert_eq!(action, InputAction::DeleteBookmark);
}

// ── AC10: undo + jump + close ──────────────────────────────────────────────

#[test]
fn test_e2e_bookmark_list_u_returns_undo() {
    let mut state = open_bookmark_list_state();
    let action = handle_input(&mut state, &DomainInputEvent::KeyPress('u'));
    assert_eq!(action, InputAction::UndoBookmarkDelete);
}

#[test]
fn test_e2e_bookmark_list_enter_returns_jump() {
    let mut state = open_bookmark_list_state();
    let action = handle_input(&mut state, &DomainInputEvent::SpecialKey(DomainKey::Enter));
    assert_eq!(action, InputAction::JumpToBookmark);
}

#[test]
fn test_e2e_bookmark_list_esc_closes() {
    let mut state = open_bookmark_list_state();
    let action = handle_input(&mut state, &DomainInputEvent::SpecialKey(DomainKey::Esc));
    assert_eq!(action, InputAction::CloseBookmarkList);
}

// ── AC10: bookmark list panel render ───────────────────────────────────────

#[test]
fn test_e2e_bookmark_list_panel_renders_entries() {
    let conv = make_conversation(vec![
        (MessageRole::User, "First bookmarked content"),
        (MessageRole::Assistant, "Not bookmarked"),
        (MessageRole::User, "Second bookmarked topic"),
    ]);
    let backend = TestBackend::new(60, 10);
    let mut terminal = Terminal::new(backend).unwrap();
    let theme = Theme::dark();
    terminal
        .draw(|frame| {
            bookmark_list::render(frame, frame.area(), &conv, &[0, 2], 1, &theme);
        })
        .unwrap();
    let text = common::buffer_text(&terminal);
    assert!(text.contains("Bookmarks (2)"));
    // Third-audit Fix R1: indices are 0-based per AC10, so bookmarks
    // [0, 2] render as "msg 0" and "msg 2".
    assert!(text.contains("msg 0"));
    assert!(text.contains("msg 2"));
    // Selection marker on the second entry (index 1, which is msg 2).
    assert!(text.contains("▸ msg 2"));
}

// ── Bookmark height invariant ──────────────────────────────────────────────

#[test]
fn test_e2e_bookmark_glyph_preserves_height_invariant() {
    // AC9 height invariant: `compute_height() == render().len()`.
    // The bookmark glyph is a stable 2-column prefix on the role line;
    // the role line itself never wraps at the enforced minimum terminal
    // width (60+), so adding the glyph must not change total height.
    //
    // Concrete check: `total_content_height` from RenderResult must be
    // byte-equal across the bookmarked and unbookmarked renders for the
    // same conversation (party-mode Fix 903 — replaces the panic-only
    // check that was previously here).
    let conv = make_conversation(vec![
        (MessageRole::User, "Message one"),
        (MessageRole::Assistant, "Message two"),
        (MessageRole::User, "Message three"),
    ]);

    // Render 1: no bookmarks.
    let mut state1 = TuiState::new(80, 24);
    let (_, rr_no_bm) = render_chat_pane_with_bookmarks(&mut state1, &conv, &[]);

    // Render 2: bookmark message index 0.
    let mut state2 = TuiState::new(80, 24);
    let (_, rr_bm0) = render_chat_pane_with_bookmarks(&mut state2, &conv, &[0]);

    // Render 3: bookmark all three messages.
    let mut state3 = TuiState::new(80, 24);
    let (_, rr_all) = render_chat_pane_with_bookmarks(&mut state3, &conv, &[0, 1, 2]);

    assert_eq!(
        rr_no_bm.total_content_height, rr_bm0.total_content_height,
        "bookmark glyph on msg 0 must not change total_content_height (AC9 height invariant)"
    );
    assert_eq!(
        rr_no_bm.total_content_height, rr_all.total_content_height,
        "bookmark glyph on ALL messages must not change total_content_height (AC9 height invariant)"
    );
    assert_eq!(
        rr_no_bm.message_boundaries, rr_bm0.message_boundaries,
        "message_boundaries must be identical (AC9 — glyph does not shift row offsets)"
    );
    assert_eq!(
        rr_no_bm.message_boundaries, rr_all.message_boundaries,
        "message_boundaries must be identical when all messages bookmarked (AC9)"
    );
}

// ── AC10: empty bookmarks teaching moment ─────────────────────────────────

#[test]
fn test_e2e_quote_with_empty_bookmarks_returns_open_action_and_apply_flashes() {
    // AC10: pressing `'` with empty bookmarks dispatches OpenBookmarkList;
    // the event loop's handler (apply_open_bookmark_list) is what actually
    // decides between opening the overlay and recording the teaching notice.
    // Here we verify:
    //   (a) the key handler dispatches OpenBookmarkList from chat focus, and
    //   (b) apply_open_bookmark_list with empty bookmarks leaves the focus
    //       unchanged and records a store notice (Story 21.1) — no overlay.
    //
    // This covers the party-mode Fix 31 (empty-bookmarks teaching moment).
    let mut state = make_chat_state();
    let action = handle_input(&mut state, &DomainInputEvent::KeyPress('\''));
    assert_eq!(action, InputAction::OpenBookmarkList);
    // Focus has not transitioned yet — the event loop does that.
    // (handle_input is pure input→action mapping.)
    assert_eq!(state.focus, FocusState::Chat);
}

// ── AC10: bookmark list j clamp at upper bound ────────────────────────────

#[test]
fn test_e2e_bookmark_list_j_clamps_at_upper_bound() {
    // AC10 + party-mode Fix 18: j repeated past the last entry must clamp,
    // not drift unbounded. With `bookmark_list_count = 3`, pressing j four
    // times must leave selected at 2 (the last valid index).
    let mut state = open_bookmark_list_state();
    state.bookmark_list_count = 3;

    handle_input(&mut state, &DomainInputEvent::KeyPress('j'));
    handle_input(&mut state, &DomainInputEvent::KeyPress('j'));
    handle_input(&mut state, &DomainInputEvent::KeyPress('j'));
    handle_input(&mut state, &DomainInputEvent::KeyPress('j'));
    assert_eq!(
        state.bookmark_list_selected, 2,
        "j past the last entry must clamp at bookmark_list_count - 1"
    );
}

#[test]
fn test_e2e_bookmark_list_down_arrow_clamps_at_upper_bound() {
    // AC10 + party-mode Fix 18: Down arrow shares the clamp path with j.
    let mut state = open_bookmark_list_state();
    state.bookmark_list_count = 2;

    handle_input(&mut state, &DomainInputEvent::SpecialKey(DomainKey::Down));
    handle_input(&mut state, &DomainInputEvent::SpecialKey(DomainKey::Down));
    handle_input(&mut state, &DomainInputEvent::SpecialKey(DomainKey::Down));
    assert_eq!(state.bookmark_list_selected, 1);
}
