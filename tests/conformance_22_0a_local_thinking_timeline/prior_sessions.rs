//! Prior-session compatibility (AC1/AC2/AC4 shared fixture): backed,
//! messages-only and mixed sessions load, paint, rebuild and resave as they did
//! before this story; no historical-thinking migration exists.

use super::*;
use rustain::domain::models::{ResponseSpan, ToolCallInfo, ToolResultInfo};
use rustain::domain::services::message_builder::build_api_messages;

const LEGACY_PROSE: &str = "LEGACY-ANSWER-WITH-MIXED-THOUGHT-TEXT";
const LEGACY_THOUGHT: &str = "SEPARATE-READABLE-LEGACY-THOUGHT";

fn legacy_row(id: &str, spans: Vec<ResponseSpan>) -> ChatMessage {
    let mut content_blocks = vec![ContentBlockType::Thinking(LEGACY_THOUGHT.into())];
    content_blocks.extend(spans.into_iter().map(ContentBlockType::ResponseSpan));
    ChatMessage {
        id: id.into(),
        role: MessageRole::Assistant,
        content: LEGACY_PROSE.into(),
        content_blocks,
        tool_calls: vec![ToolCallInfo {
            id: "legacy-call".into(),
            name: "legacy_tool".into(),
            input: serde_json::json!({"q": "LEGACY-INPUT"}),
            result: Some(ToolResultInfo {
                content: "LEGACY-RESULT".into(),
                is_error: false,
                diff: Default::default(),
                images: vec![],
            }),
            started_at_ms: Some(1),
            completed_at_ms: Some(2),
            status: Some("✓ Success".into()),
            provider_id: Some("provider-call".into()),
        }],
        stop_reason: Some(StopReason::EndTurn),
        ..Default::default()
    }
}

fn spans(valid: bool) -> Vec<ResponseSpan> {
    if valid {
        vec![ResponseSpan {
            text: LEGACY_PROSE.into(),
            reasoning: Some(LEGACY_THOUGHT.into()),
            tool_calls: 1,
            replay: 0,
            order: vec![],
        }]
    } else {
        // More calls than the row carries: the one-row fallback applies.
        vec![ResponseSpan {
            text: "NOT-THE-ROW".into(),
            reasoning: None,
            tool_calls: 7,
            replay: 0,
            order: vec![],
        }]
    }
}

fn requests(conv: &Conversation) -> serde_json::Value {
    serde_json::to_value(build_api_messages(conv)).unwrap()
}

/// Real load, Stage, mirror rebuild and an ordinary resave/reload.
async fn round_trip(
    conv: &Conversation,
) -> (
    Conversation,
    Conversation,
    FileSystemStorage,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let storage = store(dir.path());
    storage.save_conversation(conv).await.unwrap();
    let mut loaded = storage.load_conversation(&conv.id).await.unwrap().unwrap();
    loaded.rebuild_messages_mirror();
    storage.save_conversation(&loaded).await.unwrap();
    let again = storage.load_conversation(&conv.id).await.unwrap().unwrap();
    (loaded, again, storage, dir)
}

fn tab_of(conv: &Conversation) -> Tab {
    let mut tab = Tab::new(&conv.id);
    tab.conversation = conv.clone();
    tab
}

#[tokio::test]
async fn a_messages_only_session_keeps_its_lossy_shape_and_shows_no_stage_thinking() {
    for valid in [true, false] {
        let mut conv = Conversation {
            id: "messages-only".into(),
            ..Default::default()
        };
        conv.messages.push(ChatMessage {
            id: "u".into(),
            role: MessageRole::User,
            content: REQUEST.into(),
            ..Default::default()
        });
        conv.messages.push(legacy_row("a", spans(valid)));
        let before = requests(&conv);

        let (loaded, again, _storage, dir) = round_trip(&conv).await;
        // The loader materialized the assistant turn in memory: prose first,
        // then the invocation with its paired result. No Reasoning part.
        assert_eq!(
            signature(&loaded.turns[0]),
            [
                format!("prose:{LEGACY_PROSE}"),
                r#"call:legacy_tool:{"q":"LEGACY-INPUT"}"#.to_string(),
                "result:LEGACY-RESULT".to_string(),
            ],
            "valid spans: {valid}"
        );
        assert!(
            !loaded.turns[0]
                .parts
                .iter()
                .any(|p| matches!(p, TurnPart::Reasoning { .. }))
        );
        // The readable thought stays on the row, but is not a Stage thinking row.
        assert!(
            loaded.messages[1]
                .content_blocks
                .contains(&ContentBlockType::Thinking(LEGACY_THOUGHT.into()))
        );
        for display in [ReasoningDisplay::Folded, ReasoningDisplay::Expanded] {
            let frame = paint(&tab_of(&loaded), display, 100, 40);
            assert!(frame.text().contains(LEGACY_PROSE));
            assert!(
                !frame.text().contains("◇ Thinking"),
                "no Stage thinking row"
            );
            assert!(!frame.text().contains(LEGACY_THOUGHT));
        }
        // Provider request construction is what it was.
        assert_eq!(requests(&loaded), before, "valid spans: {valid}");
        assert_eq!(requests(&again), before, "valid spans: {valid}");
        // No marker, schema field or reinterpretation was written.
        let on_disk = disk(dir.path());
        assert!(!on_disk.contains("historical order unavailable"));
        assert!(!on_disk.contains("ephemeralDisplay"));
        // Ordinary resave keeps the same typed turn.
        assert_eq!(
            serde_json::to_value(&again.turns).unwrap(),
            serde_json::to_value(&loaded.turns).unwrap()
        );
    }
}

#[tokio::test]
async fn a_backed_session_keeps_its_stored_order_and_unknown_facts() {
    // [Prose, Reasoning]: an old reducer's order cannot be told from real
    // arrival order, so the Stage paints it as stored.
    let mut tab = Tab::new("backed");
    tab.submit(REQUEST);
    let sender = tab.register();
    tab.step(&sender, prose("OLD-PROSE")).await;
    tab.step(&sender, thinking("OLD-THOUGHT")).await;
    Tab::send(&sender, "backed", done(StopReason::EndTurn));
    drop(sender);
    tab.pump().await.unwrap();
    let before = requests(&tab.conversation);
    let dir = tempfile::tempdir().unwrap();
    let storage = store(dir.path());
    storage.save_conversation(&tab.conversation).await.unwrap();
    // A turn recorded before the facts existed.
    let path = super::interruption_conversation_file(&dir.path().join("sessions"));
    let mut doc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for turn in doc["turns"].as_array_mut().unwrap() {
        for part in turn["parts"].as_array_mut().unwrap() {
            if part["kind"] == "reasoning" {
                part.as_object_mut().unwrap().remove("durationMs");
                part.as_object_mut().unwrap().remove("tokens");
            }
        }
    }
    std::fs::write(&path, serde_json::to_string(&doc).unwrap()).unwrap();

    let mut loaded = storage.load_conversation("backed").await.unwrap().unwrap();
    assert_eq!(
        signature(&loaded.turns[0]),
        ["prose:OLD-PROSE", "reasoning:OLD-THOUGHT"],
        "no resequencing"
    );
    loaded.rebuild_messages_mirror();
    let frame = paint(&tab_of(&loaded), ReasoningDisplay::Folded, 100, 40);
    let prose_row = frame.row("OLD-PROSE", 0);
    let header = frame.row("◇ Thinking", prose_row);
    let line = frame.lines[header].trim_end();
    assert!(
        line.contains("◇ Thinking · ~") && line.matches(" · ").count() == 1,
        "missing facts stay unknown, the estimate keeps its tilde: {line}"
    );
    assert_eq!(requests(&loaded), before);
}

#[tokio::test]
async fn a_mixed_session_joins_the_unbacked_row_beside_the_backed_turns() {
    let mut tab = Tab::new("mixed");
    tab.submit(REQUEST);
    tab.run_script().await;
    tab.conversation
        .messages
        .push(legacy_row("legacy", spans(true)));
    let before = requests(&tab.conversation);
    let backed_before = serde_json::to_value(&tab.conversation.turns).unwrap();
    let (loaded, again, _storage, _dir) = round_trip(&tab.conversation).await;
    // The backed turn is untouched and first; the missing row joins by its id.
    assert_eq!(loaded.turns.len(), 2);
    assert_eq!(
        serde_json::to_value(&loaded.turns[..1]).unwrap(),
        backed_before
    );
    assert_eq!(loaded.turns[1].id.0, "legacy");
    assert_eq!(
        signature(&loaded.turns[1]),
        [
            format!("prose:{LEGACY_PROSE}"),
            r#"call:legacy_tool:{"q":"LEGACY-INPUT"}"#.to_string(),
            "result:LEGACY-RESULT".to_string(),
        ]
    );
    assert_eq!(requests(&loaded), before);
    assert_eq!(requests(&again), before);
    let frame = paint(&tab_of(&loaded), ReasoningDisplay::Folded, 100, 80);
    assert_stage_order(&frame, true);
    let legacy = frame.row(LEGACY_PROSE, 0);
    assert!(legacy > frame.row(Y, 0), "relative order is kept");
    assert!(!frame.text().contains(LEGACY_THOUGHT));
    assert_eq!(
        serde_json::to_value(&again.turns).unwrap(),
        serde_json::to_value(&loaded.turns).unwrap()
    );
}
