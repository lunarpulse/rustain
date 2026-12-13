//! Story 22.0c — typed rows for the attached client.
//!
//! The daemon persists one assistant row per provider response and, for a row it
//! recorded in order, projects a [`ContentBlockType::Timeline`] beside the row's own
//! text and reasoning. The client folds the consecutive rows of one tool loop into
//! the typed turn the local reducer would have produced from the same stream, so a
//! reconnect paints the same Stage as a client that watched the turn live. A row
//! without a fitting timeline (recorded before 22.0c, a channel turn, a peer
//! display row) stays a flat row, exactly as before.

use crate::domain::models::turn::{Turn, ordered_turn_from_rows, projected_timeline};
use crate::domain::models::{ChannelKind, ChatMessage, HistorySource, MessageRole, StopReason};

/// Rows ready for the conversation, the typed turns that back some of them, and
/// the `(wire, canonical)` tool-call ids of those turns' invocations.
pub(super) struct Adopted {
    pub(super) rows: Vec<ChatMessage>,
    pub(super) turns: Vec<Turn>,
    pub(super) call_ids: Vec<(String, String)>,
}

fn eligible(row: &ChatMessage) -> bool {
    row.role == MessageRole::Assistant
        && row.origin == ChannelKind::Terminal
        && row.history_source == HistorySource::Local
        && !row.is_peer_display()
        && projected_timeline(row).is_some()
}

/// Back every eligible run of assistant rows with one typed turn. A run is the
/// rows of one tool loop: every row but the last stopped for a tool.
pub(super) fn adopt(messages: Vec<ChatMessage>) -> Adopted {
    let mut adopted = Adopted {
        rows: Vec::with_capacity(messages.len()),
        turns: Vec::new(),
        call_ids: Vec::new(),
    };
    let mut at = 0;
    while at < messages.len() {
        if !eligible(&messages[at]) {
            adopted.rows.push(messages[at].clone());
            at += 1;
            continue;
        }
        let mut end = at;
        while messages[end].stop_reason == Some(StopReason::ToolUse)
            && messages.get(end + 1).is_some_and(eligible)
        {
            end += 1;
        }
        let run: Vec<&ChatMessage> = messages[at..=end].iter().collect();
        match ordered_turn_from_rows(&run) {
            Some(ordered) => {
                let mut row = super::turn_to_chat_message(&ordered.turn);
                row.created_at = messages[at].created_at;
                adopted.rows.push(row);
                adopted.call_ids.extend(ordered.call_ids);
                adopted.turns.push(ordered.turn);
            }
            None => adopted.rows.extend(run.into_iter().cloned()),
        }
        at = end + 1;
    }
    adopted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::{ContentBlockType, SpanSegment, ToolCallInfo, ToolResultInfo};

    fn row(
        id: &str,
        content: &str,
        thinking: &str,
        stop: StopReason,
        calls: &[&str],
    ) -> ChatMessage {
        let mut order = Vec::new();
        if !thinking.is_empty() {
            order.push(SpanSegment::Reasoning {
                bytes: thinking.len(),
            });
        }
        if !content.is_empty() {
            order.push(SpanSegment::Text {
                bytes: content.len(),
            });
        }
        order.extend(calls.iter().map(|_| SpanSegment::Call));
        let mut blocks = Vec::new();
        if !thinking.is_empty() {
            blocks.push(ContentBlockType::Thinking(thinking.into()));
        }
        blocks.push(ContentBlockType::Timeline(order));
        ChatMessage {
            id: id.into(),
            role: MessageRole::Assistant,
            content: content.into(),
            content_blocks: blocks,
            tool_calls: calls
                .iter()
                .map(|call| ToolCallInfo {
                    id: (*call).into(),
                    name: "read".into(),
                    input: serde_json::json!({"p": 1}),
                    result: Some(ToolResultInfo {
                        content: format!("out-{call}"),
                        is_error: false,
                        diff: Default::default(),
                        images: vec![],
                    }),
                    started_at_ms: None,
                    completed_at_ms: None,
                    status: None,
                    provider_id: None,
                })
                .collect(),
            stop_reason: Some(stop),
            ..Default::default()
        }
    }

    /// A tool loop is one typed turn; a later turn is another; the flat row text
    /// is the answer only; every call has a wire → canonical id.
    #[test]
    fn story22_0c_a_tool_loop_folds_into_one_turn_and_a_new_turn_starts_another() {
        let rows = vec![
            row("r1", "", "think-1", StopReason::ToolUse, &["w1"]),
            row("r2", "answer", "think-2", StopReason::EndTurn, &[]),
            row("r3", "next", "", StopReason::EndTurn, &[]),
        ];
        let adopted = adopt(rows);
        assert_eq!(adopted.turns.len(), 2);
        assert_eq!(adopted.rows.len(), 2);
        assert_eq!(
            adopted.rows[0].id, "r1",
            "the turn keeps its first row's id"
        );
        assert_eq!(
            adopted.rows[0].content, "answer",
            "thinking stays off the flat text"
        );
        assert_eq!(adopted.rows[1].content, "next");
        assert_eq!(adopted.call_ids.len(), 1);
        assert_eq!(adopted.call_ids[0].0, "w1");
        assert_eq!(adopted.rows[0].tool_calls[0].id, adopted.call_ids[0].1);
        assert_eq!(
            adopted.rows[0].tool_calls[0]
                .result
                .as_ref()
                .unwrap()
                .content,
            "out-w1"
        );
    }

    /// Only rows whose order still tiles them, from the local terminal, become
    /// turns: a hostile or stale record, a channel row and a row without an order
    /// stay as they came.
    #[test]
    fn story22_0c_rows_without_a_fitting_order_stay_flat() {
        let mut lying = row("lie", "abcd", "", StopReason::EndTurn, &[]);
        lying.content_blocks = vec![ContentBlockType::Timeline(vec![SpanSegment::Text {
            bytes: 99,
        }])];
        let mut channel = row("tg", "hi", "", StopReason::EndTurn, &[]);
        channel.origin = ChannelKind::Telegram;
        let mut peer = row("peer", "hi", "", StopReason::EndTurn, &[]);
        peer.history_source = HistorySource::PeerDisplay;
        let bare = ChatMessage {
            id: "old".into(),
            role: MessageRole::Assistant,
            content: "from before 22.0c".into(),
            ..Default::default()
        };
        let user = ChatMessage {
            id: "u".into(),
            role: MessageRole::User,
            content: "go".into(),
            ..Default::default()
        };
        let input = vec![user, lying, channel, peer, bare];
        let adopted = adopt(input.clone());
        assert!(adopted.turns.is_empty());
        assert!(adopted.call_ids.is_empty());
        assert_eq!(
            serde_json::to_value(&adopted.rows).unwrap(),
            serde_json::to_value(&input).unwrap()
        );
    }

    /// A run ends where the loop ended: a tool-stopped row followed by a row that
    /// cannot join leaves the tool-stopped row as its own turn.
    #[test]
    fn story22_0c_a_run_never_swallows_a_row_that_cannot_join() {
        let rows = vec![
            row("a", "x", "", StopReason::ToolUse, &["w"]),
            ChatMessage {
                id: "flat".into(),
                role: MessageRole::Assistant,
                content: "flat".into(),
                stop_reason: Some(StopReason::EndTurn),
                ..Default::default()
            },
        ];
        let adopted = adopt(rows);
        assert_eq!(adopted.turns.len(), 1);
        assert_eq!(adopted.rows.len(), 2);
        assert_eq!(adopted.rows[1].id, "flat");
    }
}
