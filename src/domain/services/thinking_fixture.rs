//! Shared fixture for the Story 22.0b request-body goldens: one tool turn with
//! two thinking runs, built through the real reducer and mirror, and its legacy
//! twin. Each adapter's golden feeds [`marked`] and [`fallback`] to its own
//! request builder.

use crate::domain::models::{
    ChatMessage, ContentBlockType, Conversation, Message, MessageRole, StopReason, StreamChunk,
    WriteDiffState,
};
use crate::domain::services::message_builder::build_api_messages;

pub(crate) const THINK_1: &str = "think-one";
pub(crate) const THINK_2: &str = "think-two";
/// The recorded producer of the fixture's turns: a DeepSeek-family model.
pub(crate) const PRODUCER: &str = "deepseek-v4-pro";
pub(crate) const ANSWER_1: &str = "answer-one";
pub(crate) const ANSWER_2: &str = "answer-two";

/// The origin marker a DeepSeek Chat producer stamps on each response of the fixture.
pub(crate) fn origin(thinking: &str) -> crate::domain::models::ProviderReplayItem {
    crate::domain::models::ProviderReplayItem::reasoning_origin(
        "deepseek",
        PRODUCER,
        ORIGIN_SCOPE,
        thinking,
    )
}

/// The scope the fixture's producer ran under.
pub(crate) const ORIGIN_SCOPE: &str = "scope-of-the-producer";

/// `user, [thinking, answer, call], result, [thinking, answer]`, reduced and
/// mirrored exactly as the TUI does. `stamped`: each response carries the
/// producer's reasoning-origin marker.
fn reduced(stamped: bool) -> Conversation {
    let mut conversation = Conversation::default();
    conversation.messages.push(ChatMessage {
        id: "u".into(),
        role: MessageRole::User,
        content: "go".into(),
        ..Default::default()
    });
    let (mut state, clock) = crate::domain::services::reducer::test_reducer_state(0);
    let mut streaming = crate::domain::models::StreamingState::default();
    let text = |content: &str| StreamChunk::Text {
        content: content.into(),
        parent_tool_use_id: None,
    };
    let thinking = |content: &str| StreamChunk::Thinking {
        content: content.into(),
        parent_tool_use_id: None,
    };
    let stamp = |chunks: Vec<StreamChunk>| -> Vec<StreamChunk> {
        if stamped {
            chunks
        } else {
            chunks
                .into_iter()
                .filter(|c| !matches!(c, StreamChunk::ProviderReplay { .. }))
                .collect()
        }
    };
    let marker = |text: &str| StreamChunk::ProviderReplay { item: origin(text) };
    for chunk in stamp(vec![
        thinking(THINK_1),
        text(ANSWER_1),
        StreamChunk::ToolUse {
            id: "A".into(),
            name: "read".into(),
            input: serde_json::json!({"p": 1}),
        },
        marker(THINK_1),
        StreamChunk::TurnComplete {
            stop_reason: StopReason::ToolUse,
            explicit_terminal: true,
        },
        StreamChunk::ToolResult {
            id: "A".into(),
            content: "result-a".into(),
            is_error: false,
            operator_private: false,
            writer_only: false,
            diff: WriteDiffState::NotAWrite,
            images: vec![],
        },
        thinking(THINK_2),
        text(ANSWER_2),
        marker(THINK_2),
        StreamChunk::TurnComplete {
            stop_reason: StopReason::EndTurn,
            explicit_terminal: true,
        },
    ]) {
        crate::domain::services::reducer::apply_chunk_for_tests(
            &mut conversation,
            &mut streaming,
            &mut state,
            chunk,
            &clock,
        );
    }
    for turn in &mut conversation.turns {
        turn.model = PRODUCER.into();
    }
    conversation.rebuild_messages_mirror();
    conversation
}

/// The conversation of the marked-span path: its turn carries response marks.
pub(crate) fn marked_conversation() -> Conversation {
    reduced(true)
}

/// The conversation of the fallback path: a session file from before the turn
/// recorded response marks, whose row `content` is the old reasoning-then-prose
/// fold and whose thinking sits in a `Thinking` block.
pub(crate) fn fallback_conversation() -> Conversation {
    let mut conversation = reduced(true);
    for turn in &mut conversation.turns {
        turn.responses.clear();
    }
    let row = conversation
        .messages
        .iter_mut()
        .find(|m| m.role == MessageRole::Assistant)
        .expect("the assistant row");
    row.content_blocks
        .retain(|block| !matches!(block, ContentBlockType::ResponseSpan(_)));
    row.content = format!("{THINK_1}{ANSWER_1}{THINK_2}{ANSWER_2}");
    row.content_blocks
        .push(ContentBlockType::Thinking(format!("{THINK_1}{THINK_2}")));
    conversation
}

/// The provider messages of [`marked_conversation`].
pub(crate) fn marked() -> Vec<Message> {
    build_api_messages(&marked_conversation())
}

/// The provider messages of [`fallback_conversation`].
pub(crate) fn fallback() -> Vec<Message> {
    build_api_messages(&fallback_conversation())
}

/// The marked-path messages of a turn recorded as produced by `model` that never
/// stamped a reasoning origin (`""` is an unrecorded producer): a local model
/// called `deepseek-r1` is one. The name admits nothing.
pub(crate) fn marked_by(model: &str) -> Vec<Message> {
    let mut conversation = reduced(false);
    for turn in &mut conversation.turns {
        turn.model = model.into();
    }
    build_api_messages(&conversation)
}

/// The fallback-path messages of an unstamped turn recorded as produced by `model`.
pub(crate) fn fallback_by(model: &str) -> Vec<Message> {
    let mut conversation = reduced(false);
    for turn in &mut conversation.turns {
        turn.responses.clear();
    }
    let row = conversation
        .messages
        .iter_mut()
        .find(|m| m.role == MessageRole::Assistant)
        .expect("the assistant row");
    row.content_blocks
        .retain(|block| !matches!(block, ContentBlockType::ResponseSpan(_)));
    row.content = format!("{THINK_1}{ANSWER_1}{THINK_2}{ANSWER_2}");
    row.content_blocks
        .push(ContentBlockType::Thinking(format!("{THINK_1}{THINK_2}")));
    for turn in &mut conversation.turns {
        turn.model = model.into();
    }
    build_api_messages(&conversation)
}
