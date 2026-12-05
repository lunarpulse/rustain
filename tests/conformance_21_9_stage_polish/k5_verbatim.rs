//! K5 (AC6, PC-3): the user's own text paints exactly as typed in both hosts,
//! on the committed-turn and the legacy message path, after a `[file]` prefix:
//! no HTML is stripped and no markdown applied. Epic AC3 was delivered by 21.12;
//! this is its both-host regression keystone.
use rustain::adapters::tui::{
    app::{InputAction, handle_input},
    state::TuiState,
};
use rustain::adapters::tui::{text_geometry, theme::Theme};
use rustain::domain::events::{DomainInputEvent, DomainKey};
use rustain::domain::models::FocusState;
use rustain::domain::models::{Conversation, MessageRole, StopReason, StreamingState};
use rustain::domain::services::message_builder::{ResolvedFileContext, build_file_context_prefix};

use crate::conformance_21_12_markdown::support::{
    Pane, paint_attached, paint_local, rows as pane_rows, turn_conversation, user_message,
};
use crate::render_helpers::{make_conversation, make_msg, make_turn, prose};

/// HTML-looking text, markdown punctuation, an escaped pair, two spaces, a tab.
const TYPED: &str = "<T> Vec<String> <b>b</b> *x* # h \\*y\\*  \ta<br>b";

fn user_row(pane: &Pane) -> String {
    pane_rows(&pane.buffer)
        .into_iter()
        .find(|row| row.contains("Vec<String>"))
        .unwrap_or_else(|| {
            panic!(
                "typed row not painted:\n{}",
                pane_rows(&pane.buffer).join("\n")
            )
        })
}

fn expected() -> String {
    text_geometry::expand_tabs(TYPED, 0).trim_end().to_owned()
}

/// The user message alone (the legacy path: no turn at all).
fn legacy(content: &str) -> Conversation {
    make_conversation(vec![user_message(content)], vec![])
}

/// The user message followed by a committed assistant turn (the turn path).
fn with_turn(content: &str) -> Conversation {
    let turn = make_turn("k", vec![prose("An answer.")], Some(StopReason::EndTurn));
    make_conversation(
        vec![user_message(content), make_msg("k", MessageRole::Assistant)],
        vec![turn],
    )
}

fn paint(conversation: &Conversation, attached: bool) -> Pane {
    paint_at(conversation, attached, 30)
}

fn paint_at(conversation: &Conversation, attached: bool, height: u16) -> Pane {
    if attached {
        paint_attached(
            conversation,
            &StreamingState::default(),
            &Theme::dark(),
            80,
            height,
        )
    } else {
        paint_local(
            conversation,
            None,
            &StreamingState::default(),
            None,
            &Theme::dark(),
            80,
            height,
        )
    }
}

#[test]
fn typed_text_paints_verbatim_in_both_hosts_on_both_paths() {
    // 80x30 and the native 80x24 geometry of the retired thinking leg.
    for height in [30, 24] {
        for attached in [false, true] {
            for conversation in [legacy(TYPED), with_turn(TYPED)] {
                let pane = paint_at(&conversation, attached, height);
                assert_eq!(
                    user_row(&pane),
                    expected(),
                    "attached {attached}, height {height}"
                );
            }
        }
    }
}

#[test]
fn a_file_context_prefix_leaves_the_typed_text_verbatim() {
    let prefix = build_file_context_prefix(&[ResolvedFileContext {
        path: "notes/auth.md".to_owned(),
        content: "# Auth notes\n\n<b>bold</b> *x*".to_owned(),
        ..ResolvedFileContext::default()
    }]);
    let stored = format!("{prefix}{TYPED}");
    for attached in [false, true] {
        let pane = paint(&with_turn(&stored), attached);
        let rows = pane_rows(&pane.buffer);
        assert!(
            rows.iter().any(|row| row == "[file] notes/auth.md"),
            "attached {attached}: {rows:?}"
        );
        assert_eq!(user_row(&pane), expected(), "attached {attached}");
        assert!(
            rows.iter().all(|row| !row.contains("Auth notes")),
            "the context body is never shown: {rows:?}"
        );
    }
}

#[test]
fn the_same_text_as_assistant_prose_renders_markdown() {
    // Positive control: the pipeline is the one that WOULD change the text.
    for attached in [false, true] {
        let pane = paint(&turn_conversation(TYPED), attached);
        let row = user_row(&pane);
        assert!(!row.contains("*x*"), "emphasis consumed: {row}");
        assert!(row.contains(" x "), "{row}");
        assert!(
            row.contains("*y*") && !row.contains("\\*y\\*"),
            "escape resolved: {row}"
        );
        assert!(
            row.contains("<T>"),
            "HTML stays literal text in prose too (D2): {row}"
        );
    }
}

/// Typed through the real local composer door: `handle_input` key events, then
/// Enter, whose returned `InputAction::SubmitMessage` payload is the exact text.
fn typed_submit(text: &str) -> String {
    let mut state = TuiState::new(80, 24);
    state.focus = FocusState::Input;
    for c in text.chars() {
        assert_eq!(
            handle_input(&mut state, &DomainInputEvent::KeyPress(c)),
            InputAction::Consumed,
            "typing {c:?}"
        );
    }
    match handle_input(&mut state, &DomainInputEvent::SpecialKey(DomainKey::Enter)) {
        InputAction::SubmitMessage(payload) => payload,
        other => panic!("Enter must submit the typed text, got {other:?}"),
    }
}

/// Seam: the payload `handle_input` returned is what the event loop's
/// `SubmitMessage` arm hands to `submit_turn!` (no mentions, no images), and the
/// turn lands as a user `ChatMessage` plus a committed assistant turn. This test
/// builds that conversation from the real payload; the event loop's own dispatch
/// is covered by the local PTY run, not here.
#[test]
fn a_typed_submit_paints_a_distinct_exact_user_row_and_assistant_row_in_the_local_stage() {
    const TYPED_PONG: &str = "reply pong <b>pong</b> *x*  end";
    let payload = typed_submit(TYPED_PONG);
    assert_eq!(payload, TYPED_PONG, "the submit payload is the typed text");

    let turn = make_turn("k", vec![prose("pong")], Some(StopReason::EndTurn));
    let conversation = make_conversation(
        vec![
            user_message(&payload),
            make_msg("k", MessageRole::Assistant),
        ],
        vec![turn],
    );
    let pane = paint_at(&conversation, false, 24);
    let rows = pane_rows(&pane.buffer);
    let dump = rows.join("\n");

    let headers: Vec<usize> = (0..rows.len()).filter(|&i| rows[i] == "You:").collect();
    assert_eq!(headers.len(), 1, "exactly one `You:` header:\n{dump}");
    let user = headers[0] + 1;
    assert_eq!(
        rows.get(user).map(String::as_str),
        Some(TYPED_PONG),
        "the exact payload sits immediately after `You:`:\n{dump}"
    );
    let assistant_rows: Vec<usize> = (0..rows.len()).filter(|&i| rows[i] == "│ pong").collect();
    assert_eq!(
        assistant_rows.len(),
        1,
        "exactly one guttered assistant `│ pong` row:\n{dump}"
    );
    assert!(
        user < assistant_rows[0],
        "the assistant row is separate and follows the user row:\n{dump}"
    );
}
