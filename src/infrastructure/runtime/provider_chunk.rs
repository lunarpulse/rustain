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

/// Place a committed turn on the conversation and refresh the message mirror.
pub fn commit_turn(conversation: &mut Conversation, turn: Turn) {
    conversation.turns.push(turn);
    conversation.rebuild_messages_mirror();
}
