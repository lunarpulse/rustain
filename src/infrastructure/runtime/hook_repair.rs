//! The TUI as the history owner of one hook repair (Story 23.2b, 2br AC4/AC5).
//!
//! When a turn's end-of-turn check reports a failed assertion, the turn producer asks its
//! history owner to fold the response so far and a labelled, untrusted feedback entry into the
//! conversation, durably, before it makes its one repair request (`AppEvent::HookRepair`). In
//! the TUI the owner is the event loop: the open turn is committed as the assistant's turn (as a
//! normal end would commit it, without any completion effect: no title, no queued message, no
//! "idle"), the feedback joins the history as a separate synthetic user-role row, and the saved
//! conversation is what is acknowledged. The next provider request reads exactly this history,
//! so a reload reproduces it.

use std::sync::Arc;

use crate::domain::clock::Clock;
use crate::domain::models::conversation::generate_message_id;
use crate::domain::models::{
    ChatMessage, Conversation, MessageRole, StopReason, StreamChunk, StreamingState,
};
use crate::domain::ports::StoragePort;
use crate::domain::services::reducer::ReducerState;

/// Fold the open turn into `conversation` as the assistant's committed turn and return the
/// synthetic feedback row that follows it. The row is not placed on the conversation here: it
/// joins the history only once the save that carries it succeeded.
pub(crate) fn commit_open_turn(
    reducer: &mut ReducerState,
    streaming: &mut StreamingState,
    conversation: &mut Conversation,
    clock: &dyn Clock,
    model: Option<&str>,
    feedback: String,
) -> ChatMessage {
    let applied = super::provider_chunk::apply_chunk(
        reducer,
        streaming,
        conversation,
        StreamChunk::TurnComplete {
            stop_reason: StopReason::EndTurn,
            explicit_terminal: true,
        },
        clock,
    );
    if let Some(mut committed) = applied.committed {
        if let Some(model) = model {
            committed.model = model.to_owned();
        }
        super::provider_chunk::commit_turn(conversation, committed);
    }
    ChatMessage {
        id: generate_message_id(),
        role: MessageRole::User,
        content: feedback,
        content_blocks: vec![],
        tool_calls: vec![],
        created_at: crate::domain::models::session_meta::now_unix(),
        token_count: None,
        stop_reason: None,
        // Model-facing context the system synthesized: never the user's own words.
        synthetic: true,
        images: vec![],
        origin: crate::domain::models::ChannelKind::Terminal,
        authorship: crate::domain::models::Authorship::HumanWritten,
        send_authorization: crate::domain::models::SendAuthorization::Unknown,
        retracted_at_ms: None,
        history_source: Default::default(),
    }
}

/// Save the conversation with `row` appended, and place the row on the live conversation only
/// when the save succeeded. `Err` leaves the stored session exactly as it was.
pub(crate) async fn save_with_feedback(
    storage: &Arc<dyn StoragePort>,
    conversation: &mut Conversation,
    row: ChatMessage,
) -> Result<(), ()> {
    let mut staged = conversation.capture();
    staged.messages.push(row.clone());
    staged.updated_at = crate::domain::models::session_meta::now_unix();
    storage.save_conversation(&staged).await.map_err(|_| ())?;
    conversation.messages.push(row);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::clock::MockClock;
    use crate::domain::services::reducer::reduce;

    #[test]
    fn the_open_turn_is_committed_once_and_the_feedback_row_follows_it_unplaced() {
        let now = std::time::Instant::now();
        let clock = MockClock::new(now);
        let mut reducer = ReducerState::new(0, now);
        let mut streaming = StreamingState::default();
        let mut conversation = Conversation::default();
        reduce(
            &mut reducer,
            StreamChunk::Text {
                content: "first answer".into(),
                parent_tool_use_id: None,
            },
            &clock,
        );
        let row = commit_open_turn(
            &mut reducer,
            &mut streaming,
            &mut conversation,
            &clock,
            Some("m"),
            "feedback".into(),
        );
        assert_eq!(conversation.turns.len(), 1);
        assert_eq!(conversation.turns[0].model, "m");
        assert!(row.synthetic && row.role == MessageRole::User);
        assert!(
            conversation.messages.iter().all(|m| m.id != row.id),
            "the row joins the history only after its save"
        );
        assert!(!streaming.is_streaming, "nothing is open any more");
    }
}
