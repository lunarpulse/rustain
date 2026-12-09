//! Transforms SSE frames into domain `StreamChunk` values.
//! Accumulates tool input JSON internally; domain only sees complete tool calls.

use crate::domain::models::{ProviderReplayItem, StopReason, StreamChunk, UsageInfo};

use super::sse::SseFrame;
use super::thinking;
use super::types::{AnthropicEvent, ContentBlockInfo, DeltaType, InputUsage};

/// Internal state for accumulating tool call data across multiple SSE events.
struct ToolAccumulator {
    id: String,
    name: String,
    input_json: String,
}

/// What a response's replay items are stamped with (Story 22.3): the model that
/// produced them, the sending credential's replay scope and the prefix digest
/// the request was bound to.
pub struct ReplayOwner {
    pub model: String,
    pub scope: String,
    pub prefix: String,
}

/// A thinking block being assembled from its deltas.
enum PendingBlock {
    Thinking { thinking: String, signature: String },
    Redacted { data: String },
}

/// Thinking capture for one response.
struct Capture {
    owner: ReplayOwner,
    pending: std::collections::HashMap<usize, PendingBlock>,
    /// Finished blocks, in stream order.
    blocks: Vec<serde_json::Value>,
    /// A text or tool_use block has started: a later thinking block is
    /// interleaved and cannot lead its message.
    content_seen: bool,
    /// False once any block cannot be replayed intact: the response then
    /// stores none, never a partial prefix.
    intact: bool,
}

impl Capture {
    fn finish(&mut self, index: usize) {
        let Some(pending) = self.pending.remove(&index) else {
            return;
        };
        let block = match pending {
            PendingBlock::Thinking {
                thinking,
                signature,
            } if !signature.is_empty() => serde_json::json!({
                "type": "thinking",
                "thinking": thinking,
                "signature": signature,
            }),
            PendingBlock::Redacted { data } if !data.is_empty() => {
                serde_json::json!({"type": "redacted_thinking", "data": data})
            }
            _ => {
                self.intact = false;
                return;
            }
        };
        self.blocks.push(block);
    }
}

/// Converts SSE frames into domain StreamChunk values.
///
/// Maintains internal state for tool input JSON accumulation across
/// content_block_delta events. Emits StreamChunk::ToolUse only on
/// content_block_stop, with the complete parsed JSON.
pub struct StreamTransformer {
    /// Active content blocks indexed by their block index.
    /// Tracks tool accumulators for tool_use blocks.
    active_tools: std::collections::HashMap<usize, ToolAccumulator>,
    /// Observed input and cache counts from message_start.
    input_usage: Option<InputUsage>,
    /// Observed cumulative output count from message_delta, not message_start.
    output_tokens: Option<u32>,
    /// Stop reason extracted from message_delta (used at message_stop).
    pending_stop_reason: Option<StopReason>,
    /// The provider ended the message with `stop_reason: "refusal"` (Story 23.6):
    /// a distinct terminal, never an answer and never a provider fault.
    refused: bool,
    claude_code: bool,
    /// Signed thinking, captured only when the request had thinking on.
    capture: Option<Capture>,
}

impl Default for StreamTransformer {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamTransformer {
    pub fn new() -> Self {
        Self {
            active_tools: std::collections::HashMap::new(),
            input_usage: None,
            output_tokens: None,
            pending_stop_reason: None,
            refused: false,
            claude_code: false,
            capture: None,
        }
    }

    /// Capture this response's signed thinking as replay items for `owner`.
    pub fn capturing(mut self, owner: ReplayOwner) -> Self {
        self.capture = Some(Capture {
            owner,
            pending: std::collections::HashMap::new(),
            blocks: Vec::new(),
            content_seen: false,
            intact: true,
        });
        self
    }

    pub fn with_profile(claude_code: bool) -> Self {
        Self {
            claude_code,
            ..Self::new()
        }
    }

    fn usage_snapshot(&self, output_tokens: Option<u32>) -> StreamChunk {
        let input = self.input_usage.as_ref();
        StreamChunk::Usage {
            usage: UsageInfo {
                input_tokens: input.map_or(0, |u| u.input_tokens),
                output_tokens: output_tokens.unwrap_or(0),
                cache_creation_input_tokens: input.and_then(|u| u.cache_creation_input_tokens),
                cache_read_input_tokens: input.and_then(|u| u.cache_read_input_tokens),
                reasoning_tokens: None,
                counters_observed: input.is_some() && output_tokens.is_some(),
            },
            session_id: None,
        }
    }

    /// The completed response's signed thinking, in stream order; none when any
    /// block could not be kept intact.
    fn replay_items(&mut self) -> Vec<StreamChunk> {
        let Some(capture) = self.capture.take() else {
            return vec![];
        };
        if !capture.intact || !capture.pending.is_empty() {
            return vec![];
        }
        let ReplayOwner {
            model,
            scope,
            prefix,
        } = capture.owner;
        capture
            .blocks
            .into_iter()
            .map(|block| StreamChunk::ProviderReplay {
                item: ProviderReplayItem {
                    provider: thinking::PROVIDER_KIND.to_owned(),
                    model: model.clone(),
                    payload: std::sync::Arc::new(thinking::payload(block, &prefix)),
                    scope: Some(scope.clone()),
                },
            })
            .collect()
    }

    /// Transform an SSE frame into zero or more domain StreamChunks.
    pub fn transform(&mut self, frame: &SseFrame) -> Vec<StreamChunk> {
        // Parse the SSE data as an Anthropic event
        let event: AnthropicEvent = match serde_json::from_str(&frame.data) {
            Ok(e) => e,
            Err(_) => {
                tracing::warn!("Failed to parse Anthropic SSE event data");
                return vec![];
            }
        };

        match event {
            AnthropicEvent::MessageStart { message } => {
                if let Some(usage) = message.usage {
                    self.input_usage = Some(usage);
                    // Keep the initial display update, but the output count
                    // at message_start is provisional even if it is present.
                    return vec![self.usage_snapshot(None)];
                }
                vec![]
            }

            AnthropicEvent::ContentBlockStart {
                index,
                content_block,
            } => match content_block {
                ContentBlockInfo::Text { .. } => {
                    if let Some(capture) = &mut self.capture {
                        capture.content_seen = true;
                    }
                    vec![]
                }
                ContentBlockInfo::ToolUse { id, name } => {
                    if let Some(capture) = &mut self.capture {
                        capture.content_seen = true;
                    }
                    let name = if self.claude_code {
                        name.strip_prefix('_').unwrap_or(&name).to_owned()
                    } else {
                        name
                    };
                    self.active_tools.insert(
                        index,
                        ToolAccumulator {
                            id,
                            name,
                            input_json: String::new(),
                        },
                    );
                    vec![]
                }
                ContentBlockInfo::Thinking {
                    thinking,
                    signature,
                } => {
                    if let Some(capture) = &mut self.capture {
                        capture.intact &= !capture.content_seen;
                        capture.pending.insert(
                            index,
                            PendingBlock::Thinking {
                                thinking,
                                signature: signature.unwrap_or_default(),
                            },
                        );
                    }
                    vec![]
                }
                ContentBlockInfo::RedactedThinking { data } => {
                    if let Some(capture) = &mut self.capture {
                        capture.intact &= !capture.content_seen;
                        capture
                            .pending
                            .insert(index, PendingBlock::Redacted { data });
                    }
                    vec![]
                }
            },

            AnthropicEvent::ContentBlockDelta { index, delta } => match delta {
                DeltaType::TextDelta { text } => vec![StreamChunk::Text {
                    content: text,
                    parent_tool_use_id: None,
                }],
                DeltaType::InputJsonDelta { partial_json } => {
                    if let Some(tool) = self.active_tools.get_mut(&index) {
                        tool.input_json.push_str(&partial_json);
                    }
                    vec![]
                }
                DeltaType::ThinkingDelta { thinking } => {
                    if let Some(PendingBlock::Thinking { thinking: text, .. }) = self
                        .capture
                        .as_mut()
                        .and_then(|capture| capture.pending.get_mut(&index))
                    {
                        text.push_str(&thinking);
                    }
                    vec![StreamChunk::Thinking {
                        content: thinking,
                        parent_tool_use_id: None,
                    }]
                }
                DeltaType::SignatureDelta { signature } => {
                    // The signature is the replay state: kept verbatim for the
                    // block, never shown.
                    if let Some(PendingBlock::Thinking { signature: sig, .. }) = self
                        .capture
                        .as_mut()
                        .and_then(|capture| capture.pending.get_mut(&index))
                    {
                        sig.push_str(&signature);
                    }
                    vec![]
                }
            },

            AnthropicEvent::ContentBlockStop { index } => {
                if let Some(capture) = &mut self.capture {
                    capture.finish(index);
                }
                if let Some(tool) = self.active_tools.remove(&index) {
                    let input: serde_json::Value = serde_json::from_str(&tool.input_json)
                        .unwrap_or_else(|e| {
                            tracing::warn!("Failed to parse tool input JSON: {}", e);
                            serde_json::Value::Object(serde_json::Map::new())
                        });
                    vec![StreamChunk::ToolUse {
                        id: tool.id,
                        name: tool.name,
                        input,
                    }]
                } else {
                    vec![]
                }
            }

            AnthropicEvent::MessageDelta { delta, usage } => {
                if let Some(output_usage) = usage {
                    self.output_tokens = Some(output_usage.output_tokens);
                }
                if let Some(reason) = delta.stop_reason.as_deref() {
                    self.pending_stop_reason = Some(match reason {
                        "end_turn" => StopReason::EndTurn,
                        "tool_use" => StopReason::ToolUse,
                        "max_tokens" => StopReason::MaxTokens,
                        "refusal" => {
                            self.refused = true;
                            StopReason::Cancelled
                        }
                        other => {
                            tracing::warn!("Unknown stop_reason: {}", other);
                            StopReason::EndTurn
                        }
                    });
                }
                vec![self.usage_snapshot(self.output_tokens)]
            }

            AnthropicEvent::MessageStop {} => {
                let stop_reason = self
                    .pending_stop_reason
                    .take()
                    .unwrap_or(StopReason::EndTurn);
                if self.refused {
                    return vec![
                        StreamChunk::Error {
                            content:
                                "The provider declined this request (refusal); it is not an answer."
                                    .to_owned(),
                        },
                        StreamChunk::TurnComplete { stop_reason },
                    ];
                }
                // Released only with the completed message: a failed or
                // truncated response stores no thinking.
                let mut chunks = self.replay_items();
                chunks.push(StreamChunk::TurnComplete { stop_reason });
                chunks
            }

            AnthropicEvent::Ping {} => vec![],

            AnthropicEvent::Error { error } => vec![StreamChunk::Error {
                content: format!("{}: {}", error.error_type, error.message),
            }],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(event: &str, data: &str) -> SseFrame {
        SseFrame {
            event: event.to_string(),
            data: data.to_string(),
        }
    }

    #[test]
    fn test_transform_text_delta() {
        let mut t = StreamTransformer::new();
        let chunks = t.transform(&frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#,
        ));
        assert_eq!(chunks.len(), 1);
        match &chunks[0] {
            StreamChunk::Text { content, .. } => assert_eq!(content, "Hello"),
            _ => panic!("Expected Text chunk"),
        }
    }

    #[test]
    fn test_transform_thinking_delta() {
        let mut t = StreamTransformer::new();
        let chunks = t.transform(&frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me think"}}"#,
        ));
        assert_eq!(chunks.len(), 1);
        match &chunks[0] {
            StreamChunk::Thinking { content, .. } => assert_eq!(content, "Let me think"),
            _ => panic!("Expected Thinking chunk"),
        }
    }

    #[test]
    fn test_transform_tool_use_accumulated() {
        let mut t = StreamTransformer::new();

        // content_block_start with tool_use
        t.transform(&frame(
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tool_1","name":"bash"}}"#,
        ));

        // Accumulate partial JSON
        let c1 = t.transform(&frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"com"}}"#,
        ));
        assert!(c1.is_empty()); // No chunk yet

        let c2 = t.transform(&frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"mand\":\"ls\"}"}}"#,
        ));
        assert!(c2.is_empty()); // Still accumulating

        // content_block_stop emits the complete ToolUse
        let chunks = t.transform(&frame(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":1}"#,
        ));
        assert_eq!(chunks.len(), 1);
        match &chunks[0] {
            StreamChunk::ToolUse { id, name, input } => {
                assert_eq!(id, "tool_1");
                assert_eq!(name, "bash");
                assert_eq!(input, &serde_json::json!({"command": "ls"}));
            }
            _ => panic!("Expected ToolUse chunk"),
        }
    }

    #[test]
    fn test_transform_message_start_usage() {
        let mut t = StreamTransformer::new();
        let chunks = t.transform(&frame(
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":100}}}"#,
        ));
        assert_eq!(chunks.len(), 1);
        match &chunks[0] {
            StreamChunk::Usage { usage, .. } => {
                assert_eq!(usage.input_tokens, 100);
                assert!(!usage.counters_observed);
            }
            _ => panic!("Expected Usage chunk"),
        }
    }

    #[test]
    fn a_refusal_is_a_distinct_terminal_never_an_answer() {
        let mut t = StreamTransformer::new();
        let _ = t.transform(&frame(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":1}}"#,
        ));
        let stop = t.transform(&frame("message_stop", r#"{"type":"message_stop"}"#));
        assert!(matches!(stop[0], StreamChunk::Error { .. }), "{stop:?}");
        assert!(matches!(
            stop[1],
            StreamChunk::TurnComplete {
                stop_reason: StopReason::Cancelled
            }
        ));
    }

    #[test]
    fn test_transform_message_delta_and_stop() {
        let mut t = StreamTransformer::new();

        // message_delta with stop_reason
        let c1 = t.transform(&frame(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42}}"#,
        ));
        assert_eq!(c1.len(), 1); // Usage update
        match &c1[0] {
            StreamChunk::Usage { usage, .. } => {
                assert_eq!(usage.input_tokens, 0);
                assert_eq!(usage.output_tokens, 42);
                assert!(!usage.counters_observed);
            }
            _ => panic!("Expected Usage chunk"),
        }

        // message_stop emits TurnComplete
        let c2 = t.transform(&frame("message_stop", r#"{"type":"message_stop"}"#));
        assert_eq!(c2.len(), 1);
        match &c2[0] {
            StreamChunk::TurnComplete { stop_reason } => {
                assert_eq!(*stop_reason, StopReason::EndTurn);
            }
            _ => panic!("Expected TurnComplete"),
        }
    }

    #[test]
    fn usage_observation_requires_both_a_start_input_and_a_delta_output() {
        // Native and profiled Messages clients share this transformer.
        for claude_code in [false, true] {
            let mut t = StreamTransformer::with_profile(claude_code);
            for (event, data, observed) in [
                (
                    "message_start",
                    r#"{"type":"message_start","message":{"usage":{"input_tokens":0,"output_tokens":1}}}"#,
                    false,
                ),
                (
                    "message_delta",
                    r#"{"type":"message_delta","delta":{}}"#,
                    false,
                ),
                (
                    "message_delta",
                    r#"{"type":"message_delta","delta":{},"usage":{"output_tokens":0}}"#,
                    true,
                ),
                (
                    "message_delta",
                    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
                    true,
                ),
            ] {
                let chunks = t.transform(&frame(event, data));
                let [StreamChunk::Usage { usage, .. }] = chunks.as_slice() else {
                    panic!("expected one usage chunk, got {chunks:?}");
                };
                assert_eq!((usage.input_tokens, usage.output_tokens), (0, 0));
                assert_eq!(usage.counters_observed, observed, "{data}");
            }
        }
    }

    #[test]
    fn test_transform_tool_use_stop_reason() {
        let mut t = StreamTransformer::new();
        t.transform(&frame(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":10}}"#,
        ));
        let chunks = t.transform(&frame("message_stop", r#"{"type":"message_stop"}"#));
        match &chunks[0] {
            StreamChunk::TurnComplete { stop_reason } => {
                assert_eq!(*stop_reason, StopReason::ToolUse);
            }
            _ => panic!("Expected TurnComplete"),
        }
    }

    #[test]
    fn test_transform_error_event() {
        let mut t = StreamTransformer::new();
        let chunks = t.transform(&frame(
            "error",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"API overloaded"}}"#,
        ));
        assert_eq!(chunks.len(), 1);
        match &chunks[0] {
            StreamChunk::Error { content } => {
                assert!(content.contains("overloaded_error"));
                assert!(content.contains("API overloaded"));
            }
            _ => panic!("Expected Error chunk"),
        }
    }

    #[test]
    fn test_transform_ping_ignored() {
        let mut t = StreamTransformer::new();
        let chunks = t.transform(&frame("ping", r#"{"type":"ping"}"#));
        assert!(chunks.is_empty());
    }

    #[test]
    fn test_transform_unknown_event_ignored() {
        let mut t = StreamTransformer::new();
        let chunks = t.transform(&frame("unknown_event", r#"{"type":"something_new"}"#));
        assert!(chunks.is_empty()); // Logged as warning, no chunks
    }

    #[test]
    fn test_transform_signature_delta_ignored() {
        let mut t = StreamTransformer::new();
        let chunks = t.transform(&frame(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"EqQJ..."}}"#,
        ));
        assert!(chunks.is_empty());
    }

    /// eval-2 AC3 (c), control: Anthropic's counts are already disjoint, so the
    /// decoder passes them through and no number moves.
    #[test]
    fn eval2_anthropic_usage_is_disjoint_and_priced_as_before() {
        use crate::domain::services::cost_calculator::test_support::{
            assert_usd, cost_of, pricing,
        };
        let mut t = StreamTransformer::new();
        t.transform(&frame(
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":141,"cache_read_input_tokens":1408,"cache_creation_input_tokens":2000}}}"#,
        ));
        let chunks = t.transform(&frame(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":10}}"#,
        ));
        let usage = match chunks.last() {
            Some(StreamChunk::Usage { usage, .. }) => usage,
            other => panic!("expected a usage chunk, got {other:?}"),
        };
        assert_eq!(usage.input_tokens, 141);
        assert_eq!(usage.output_tokens, 10);
        assert_eq!(usage.cache_read_input_tokens, Some(1408));
        assert_eq!(usage.cache_creation_input_tokens, Some(2000));
        assert_eq!(usage.reasoning_tokens, None);
        assert!(usage.counters_observed);
        let p = pricing("sonnet", 3.00, 15.00, 0.30, Some(3.75));
        assert_usd(cost_of(usage, "sonnet", &p), 0.0084954, "anthropic");
    }
}
