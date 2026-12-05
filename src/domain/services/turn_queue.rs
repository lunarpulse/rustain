use std::collections::VecDeque;

use crate::domain::errors::TurnQueueError;
use crate::domain::models::UserMessage;

/// FIFO of user messages queued while a turn streams.
///
/// Each slot carries a per-message `local_input` bit: `true` only when a
/// trusted local input handler enqueued it through
/// [`enqueue_local_input`](TurnQueue::enqueue_local_input). The public
/// [`enqueue`](TurnQueue::enqueue)/[`dequeue`](TurnQueue::dequeue) keep their
/// original semantics and never grant it. Messages with different bits are
/// never merged, so a granted message cannot absorb an ungranted one (or the
/// reverse).
#[derive(Clone)]
pub struct TurnQueue {
    pending: VecDeque<(UserMessage, bool)>,
    max_pending: usize,
    merge_threshold: usize,
}

impl Default for TurnQueue {
    fn default() -> Self {
        Self {
            pending: VecDeque::new(),
            max_pending: 8,
            merge_threshold: 12_000,
        }
    }
}

impl TurnQueue {
    pub fn enqueue(&mut self, msg: UserMessage) -> Result<(), TurnQueueError> {
        self.push(msg, false)
    }

    /// Enqueue a message typed by the local operator (grant bit set).
    pub(crate) fn enqueue_local_input(&mut self, msg: UserMessage) -> Result<(), TurnQueueError> {
        self.push(msg, true)
    }

    fn push(&mut self, msg: UserMessage, local_input: bool) -> Result<(), TurnQueueError> {
        if self.pending.len() >= self.max_pending {
            return Err(TurnQueueError::QueueFull);
        }

        // Merge text-only messages if both have no images, carry the same
        // grant bit, and the combined length fits.
        if msg.images.is_empty() {
            if let Some((last, last_bit)) = self.pending.back_mut() {
                if *last_bit == local_input
                    && last.images.is_empty()
                    && last.content.len() + 1 + msg.content.len() <= self.merge_threshold
                {
                    last.content.push('\n');
                    last.content.push_str(&msg.content);
                    return Ok(());
                }
            }
        }

        self.pending.push_back((msg, local_input));
        Ok(())
    }

    pub fn dequeue(&mut self) -> Option<UserMessage> {
        self.pending.pop_front().map(|(msg, _)| msg)
    }

    /// Dequeue with the per-message local-input grant bit.
    pub(crate) fn dequeue_with_local_input(&mut self) -> Option<(UserMessage, bool)> {
        self.pending.pop_front()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(text: &str) -> UserMessage {
        UserMessage {
            content: text.to_string(),
            images: Vec::new(),
        }
    }

    #[test]
    fn plain_enqueue_never_grants_and_local_enqueue_grants() {
        let mut q = TurnQueue::default();
        q.enqueue(msg("plain")).unwrap();
        q.enqueue_local_input(msg("typed")).unwrap();
        let (a, a_bit) = q.dequeue_with_local_input().unwrap();
        let (b, b_bit) = q.dequeue_with_local_input().unwrap();
        assert_eq!((a.content.as_str(), a_bit), ("plain", false));
        assert_eq!((b.content.as_str(), b_bit), ("typed", true));
    }

    #[test]
    fn equal_bits_still_merge_and_keep_their_bit() {
        let mut q = TurnQueue::default();
        q.enqueue_local_input(msg("a")).unwrap();
        q.enqueue_local_input(msg("b")).unwrap();
        q.enqueue(msg("c")).unwrap();
        q.enqueue(msg("d")).unwrap();
        assert_eq!(q.len(), 2);
        let (first, first_bit) = q.dequeue_with_local_input().unwrap();
        assert_eq!((first.content.as_str(), first_bit), ("a\nb", true));
        let (second, second_bit) = q.dequeue_with_local_input().unwrap();
        assert_eq!((second.content.as_str(), second_bit), ("c\nd", false));
    }

    #[test]
    fn mixed_bits_are_never_merged() {
        let mut q = TurnQueue::default();
        q.enqueue(msg("plain")).unwrap();
        q.enqueue_local_input(msg("typed")).unwrap();
        q.enqueue(msg("plain2")).unwrap();
        assert_eq!(q.len(), 3);
        assert_eq!(q.dequeue().unwrap().content, "plain");
        assert_eq!(q.dequeue().unwrap().content, "typed");
        assert_eq!(q.dequeue().unwrap().content, "plain2");
    }
}
