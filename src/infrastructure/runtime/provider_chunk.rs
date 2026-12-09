//! Application of one admitted provider chunk to a tab's local state.
//!
//! The event loop's active-tab and background-tab `ProviderChunk` branches both
//! call these two steps, so a test that drives them exercises the production
//! reduction, mirror synchronization, usage propagation and commit, not a copy.

use crate::domain::clock::Clock;
use crate::domain::events::ChunkAction;
use crate::domain::models::{Conversation, StreamChunk, StreamingState, Turn};
use crate::domain::services::reducer::{ReducerState, reduce, update_streaming_mirror};

/// What one chunk produced: the reducer's action and, on a terminal, the
/// committed turn the caller still has to place with [`commit_turn`].
pub struct Applied {
    pub action: ChunkAction,
    pub committed: Option<Turn>,
}

/// Reduce `chunk`, sync the streaming mirror, move pending usage onto the
/// conversation and drain the reducer's committed turn.
pub fn apply_chunk(
    reducer: &mut ReducerState,
    streaming: &mut StreamingState,
    conversation: &mut Conversation,
    chunk: StreamChunk,
    clock: &dyn Clock,
) -> Applied {
    let action = reduce(reducer, chunk, clock);
    update_streaming_mirror(reducer, streaming);
    if let Some(usage) = reducer.pending_usage.take() {
        conversation.usage = Some(usage);
    }
    Applied {
        action,
        committed: reducer.committed_turn.take(),
    }
}

/// Story 22.1a AC9: disclose an adjusted or unverified effort as a notification
/// of its conversation. The event loop's `Notice` arm calls exactly this.
pub fn show_effort_notice(
    state: &mut crate::adapters::tui::state::TuiState,
    conversation_id: &str,
    notice: &crate::domain::models::reasoning::ReasoningNotice,
) {
    crate::adapters::tui::notifications::notify_draft(
        state,
        crate::adapters::tui::notifications::NoticeDraft::effort(notice, conversation_id),
    );
    state.needs_redraw = true;
}

/// Place a committed turn on the conversation and refresh the message mirror.
pub fn commit_turn(conversation: &mut Conversation, turn: Turn) {
    conversation.turns.push(turn);
    conversation.rebuild_messages_mirror();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::tui::notifications::{NoticeSeverity, NoticeSource};
    use crate::adapters::tui::state::TuiState;
    use crate::domain::models::reasoning::{Adjustment, ReasoningNotice};
    use crate::domain::models::{Effort, Reasoning};

    fn notice() -> ReasoningNotice {
        ReasoningNotice {
            requested: Reasoning::Effort(Effort::High),
            effective: Reasoning::ModelDefault,
            adjustment: Adjustment::NotApplicable,
        }
    }

    /// The event loop's `Notice` arm is `show_effort_notice`: the notification
    /// the user sees is the one posted here.
    #[test]
    fn story22_1a_the_notice_arm_posts_one_informational_notification() {
        let mut state = TuiState::new(80, 24);
        state.needs_redraw = false;
        show_effort_notice(&mut state, "conv-1", &notice());
        let records: Vec<_> = state.notifications.records().collect();
        assert_eq!(records.len(), 1);
        let record = records[0];
        assert_eq!(record.source, NoticeSource::Model);
        assert_eq!(record.severity, NoticeSeverity::Info);
        assert_eq!(record.conversation_id.as_deref(), Some("conv-1"));
        assert_eq!(
            record.message,
            "Effort high requested, default used: the model does not reason."
        );
        assert!(state.needs_redraw);
    }

    /// A notice that reaches the ordinary reduction changes nothing: no turn
    /// opens, nothing is committed and no usage appears.
    #[test]
    fn story22_1a_a_notice_chunk_is_inert_for_the_reducer() {
        let now = std::time::Instant::now();
        let clock = crate::domain::clock::MockClock::new(now);
        let mut reducer = ReducerState::new(0, now);
        let mut streaming = StreamingState::default();
        let mut conversation = Conversation::default();
        let applied = apply_chunk(
            &mut reducer,
            &mut streaming,
            &mut conversation,
            StreamChunk::Notice { notice: notice() },
            &clock,
        );
        assert!(matches!(applied.action, ChunkAction::None));
        assert!(applied.committed.is_none() && conversation.usage.is_none());
        assert!(conversation.turns.is_empty());
    }
}
