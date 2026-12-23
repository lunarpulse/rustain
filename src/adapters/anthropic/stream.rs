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

const PAUSE_TURN_NOTICE: &str = "The provider paused the turn (pause_turn) before finishing; rustain does not continue paused turns, so the reply is incomplete.";
const CONTEXT_WINDOW_EXCEEDED_NOTICE: &str = "The model's context window was exceeded before the reply finished; the reply is incomplete. Run /compact or start a new session, then ask again.";

/// What a response's replay items are stamped with (Story 22.3): the model that
/// produced them, the sending credential's replay scope and the prefix digest
/// the request was bound to.
pub struct ReplayOwner {
    pub model: String,
    pub scope: String,
    pub prefix: String,
}

/// The most blocks, and the most bytes of them, one response may store. An
/// honest response has a handful of blocks of a few KiB; past either bound the
/// whole capture is released, never truncated (a cut signed block is invalid).
const MAX_REPLAY_BLOCKS: usize = 32;
const MAX_REPLAY_BYTES: usize = 512 * 1024;

/// The block currently open in the stream.
enum Open {
    None,
    /// A text or tool_use block.
    Content(usize),
    Thinking {
        index: usize,
        thinking: String,
        signature: String,
    },
    Redacted {
        index: usize,
        data: String,
    },
}

/// What a `content_block_start` opens.
enum Start {
    Content,
    Thinking(String, Option<String>),
    Redacted(String),
}

/// Thinking capture for one response: a strict state machine over the event
/// order the vendor documents. Any deviation (a parse failure, a duplicate or
/// out-of-order block, a delta that does not belong to the open block, a
/// signature followed by more thinking, too many blocks or bytes) fails the
/// capture, which then stores nothing: only an intact ordered sequence is kept.
struct Capture {
    owner: ReplayOwner,
    open: Open,
    /// Finished blocks, in stream order.
    blocks: Vec<serde_json::Value>,
    /// The index the next block must carry (blocks are contiguous from 0).
    next_index: usize,
    started: bool,
    /// A text or tool_use block has started: a later thinking block is
    /// interleaved and cannot lead its message.
    content_seen: bool,
    bytes: usize,
    intact: bool,
}

impl Capture {
    fn new(owner: ReplayOwner) -> Self {
        Self {
            owner,
            open: Open::None,
            blocks: Vec::new(),
            next_index: 0,
            started: false,
            content_seen: false,
            bytes: 0,
            intact: true,
        }
    }

    /// Give up: nothing of this response is stored, and nothing more is kept.
    fn fail(&mut self) {
        self.intact = false;
        self.blocks = Vec::new();
        self.open = Open::None;
    }

    fn spend(&mut self, bytes: usize) {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > MAX_REPLAY_BYTES {
            self.fail();
        }
    }

    fn message_start(&mut self) {
        if self.started {
            self.fail();
        }
        self.started = true;
    }

    fn block_start(&mut self, index: usize, start: Start) {
        if !self.intact {
            return;
        }
        if !self.started || !matches!(self.open, Open::None) || index != self.next_index {
            return self.fail();
        }
        self.next_index += 1;
        match start {
            Start::Content => {
                self.content_seen = true;
                self.open = Open::Content(index);
            }
            Start::Thinking(thinking, signature) => {
                if self.content_seen || self.blocks.len() >= MAX_REPLAY_BLOCKS {
                    return self.fail();
                }
                let signature = signature.unwrap_or_default();
                self.spend(thinking.len() + signature.len());
                self.open = Open::Thinking {
                    index,
                    thinking,
                    signature,
                };
            }
            Start::Redacted(data) => {
                if self.content_seen || self.blocks.len() >= MAX_REPLAY_BLOCKS {
                    return self.fail();
                }
                self.spend(data.len());
                self.open = Open::Redacted { index, data };
            }
        }
    }

    /// A text or input-JSON delta: it must belong to the open content block.
    fn content_delta(&mut self, index: usize) {
        if self.intact && !matches!(self.open, Open::Content(open) if open == index) {
            self.fail();
        }
    }

    fn thinking_delta(&mut self, index: usize, delta: &str) {
        if !self.intact {
            return;
        }
        match &mut self.open {
            // Readable thinking never follows the signature.
            Open::Thinking {
                index: open,
                thinking,
                signature,
            } if *open == index && signature.is_empty() => {
                thinking.push_str(delta);
                self.spend(delta.len());
            }
            _ => self.fail(),
        }
    }

    fn signature_delta(&mut self, index: usize, delta: &str) {
        if !self.intact {
            return;
        }
        match &mut self.open {
            Open::Thinking {
                index: open,
                signature,
                ..
            } if *open == index => {
                signature.push_str(delta);
                self.spend(delta.len());
            }
            _ => self.fail(),
        }
    }

    fn block_stop(&mut self, index: usize) {
        if !self.intact {
            return;
        }
        let block = match std::mem::replace(&mut self.open, Open::None) {
            Open::Content(open) if open == index => return,
            Open::Thinking {
                index: open,
                thinking,
                signature,
            } if open == index && !signature.is_empty() => serde_json::json!({
                "type": "thinking",
                "thinking": thinking,
                "signature": signature,
            }),
            Open::Redacted { index: open, data } if open == index && !data.is_empty() => {
                serde_json::json!({"type": "redacted_thinking", "data": data})
            }
            _ => return self.fail(),
        };
        self.blocks.push(block);
    }

    /// The blocks of a response that ended cleanly and intact.
    fn finish(self) -> Option<(ReplayOwner, Vec<serde_json::Value>)> {
        (self.intact && self.started && matches!(self.open, Open::None))
            .then_some((self.owner, self.blocks))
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
    /// The provider ended the message with a stop reason that left the reply
    /// incomplete (`pause_turn`, `model_context_window_exceeded`): the notice
    /// that says why, emitted with the terminal.
    incomplete: Option<&'static str>,
    claude_code: bool,
    /// Signed thinking, captured only when the request had thinking on.
    capture: Option<Capture>,
    /// The exchange that carried a peer conversation item (Story 26.3).
    evidence: Option<crate::adapters::provider::request_evidence::Exchange>,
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
            incomplete: None,
            claude_code: false,
            capture: None,
            evidence: None,
        }
    }

    /// Report provider acceptance of `exchange` when its `message_start` decodes.
    #[must_use]
    pub fn with_evidence(
        mut self,
        exchange: Option<crate::adapters::provider::request_evidence::Exchange>,
    ) -> Self {
        self.evidence = exchange;
        self
    }

    /// Capture this response's signed thinking as replay items for `owner`.
    pub fn capturing(mut self, owner: ReplayOwner) -> Self {
        self.capture = Some(Capture::new(owner));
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
        let Some((owner, blocks)) = self.capture.take().and_then(Capture::finish) else {
            return vec![];
        };
        let ReplayOwner {
            model,
            scope,
            prefix,
        } = owner;
        blocks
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
                // A frame that cannot be read may have held part of a block.
                if let Some(capture) = &mut self.capture {
                    capture.fail();
                }
                // An unreadable frame of a known event type (or not JSON at all) may have
                // held the stop reason or text: a stream failure, never silently dropped.
                // A well-formed event of an unknown type stays ignorable.
                let known = serde_json::from_str::<serde_json::Value>(&frame.data)
                    .ok()
                    .and_then(|value| value["type"].as_str().map(str::to_owned))
                    .is_none_or(|kind| {
                        matches!(
                            kind.as_str(),
                            "message_start"
                                | "content_block_start"
                                | "content_block_delta"
                                | "content_block_stop"
                                | "message_delta"
                                | "message_stop"
                                | "error"
                        )
                    });
                if known {
                    return vec![StreamChunk::Error {
                        content: "An unreadable frame in the response stream".to_owned(),
                    }];
                }
                return vec![];
            }
        };

        match event {
            AnthropicEvent::MessageStart { message } => {
                if let Some(exchange) = &self.evidence {
                    exchange.accepted();
                }
                if let Some(capture) = &mut self.capture {
                    capture.message_start();
                }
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
                        capture.block_start(index, Start::Content);
                    }
                    vec![]
                }
                ContentBlockInfo::ToolUse { id, name } => {
                    if let Some(capture) = &mut self.capture {
                        capture.block_start(index, Start::Content);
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
                        capture.block_start(index, Start::Thinking(thinking, signature));
                    }
                    vec![]
                }
                ContentBlockInfo::RedactedThinking { data } => {
                    if let Some(capture) = &mut self.capture {
                        capture.block_start(index, Start::Redacted(data));
                    }
                    vec![]
                }
            },

            AnthropicEvent::ContentBlockDelta { index, delta } => match delta {
                DeltaType::TextDelta { text } => {
                    if let Some(capture) = &mut self.capture {
                        capture.content_delta(index);
                    }
                    vec![StreamChunk::Text {
                        content: text,
                        parent_tool_use_id: None,
                    }]
                }
                DeltaType::InputJsonDelta { partial_json } => {
                    if let Some(capture) = &mut self.capture {
                        capture.content_delta(index);
                    }
                    if let Some(tool) = self.active_tools.get_mut(&index) {
                        tool.input_json.push_str(&partial_json);
                    }
                    vec![]
                }
                DeltaType::ThinkingDelta { thinking } => {
                    if let Some(capture) = &mut self.capture {
                        capture.thinking_delta(index, &thinking);
                    }
                    vec![StreamChunk::Thinking {
                        content: thinking,
                        parent_tool_use_id: None,
                    }]
                }
                DeltaType::SignatureDelta { signature } => {
                    // The signature is the replay state: kept verbatim for the
                    // block, never shown.
                    if let Some(capture) = &mut self.capture {
                        capture.signature_delta(index, &signature);
                    }
                    vec![]
                }
            },

            AnthropicEvent::ContentBlockStop { index } => {
                if let Some(capture) = &mut self.capture {
                    capture.block_stop(index);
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
                        "stop_sequence" => StopReason::EndTurn,
                        "max_tokens" => StopReason::MaxTokens,
                        // The model did not finish: a paused server-tool turn (rustain
                        // sends no server tools and never continues one) or a context
                        // window that ran out. Neither is a reply, so each ends the
                        // turn as incomplete with a notice that says why.
                        "pause_turn" => {
                            self.incomplete = Some(PAUSE_TURN_NOTICE);
                            StopReason::Cancelled
                        }
                        "model_context_window_exceeded" => {
                            self.incomplete = Some(CONTEXT_WINDOW_EXCEEDED_NOTICE);
                            StopReason::Cancelled
                        }
                        "refusal" => {
                            self.refused = true;
                            StopReason::Cancelled
                        }
                        other => {
                            tracing::warn!("Unknown stop_reason: {}", other);
                            StopReason::Cancelled
                        }
                    });
                }
                vec![self.usage_snapshot(self.output_tokens)]
            }

            AnthropicEvent::MessageStop {} => {
                // `message_stop` completes a turn only after a recognised stop reason: a lost
                // `message_delta` leaves partial text, which is a failed stream.
                let Some(stop_reason) = self.pending_stop_reason.take() else {
                    if let Some(capture) = &mut self.capture {
                        capture.fail();
                    }
                    return vec![StreamChunk::Error {
                        content: "The response stream ended without a stop reason".to_owned(),
                    }];
                };
                // A content block still open at the end held an unfinished tool call.
                if !self.active_tools.is_empty() {
                    self.active_tools.clear();
                    if let Some(capture) = &mut self.capture {
                        capture.fail();
                    }
                    return vec![StreamChunk::Error {
                        content: "The response ended inside an unfinished tool call".to_owned(),
                    }];
                }
                if let Some(notice) = self.incomplete {
                    if let Some(capture) = &mut self.capture {
                        capture.fail();
                    }
                    return vec![
                        StreamChunk::Error {
                            content: notice.to_owned(),
                        },
                        StreamChunk::provider_terminal(stop_reason),
                    ];
                }
                if self.refused {
                    return vec![
                        StreamChunk::Error {
                            content:
                                "The provider declined this request (refusal); it is not an answer."
                                    .to_owned(),
                        },
                        StreamChunk::provider_terminal(stop_reason),
                    ];
                }
                // Released only with the completed message: a failed or
                // truncated response stores no thinking.
                let mut chunks = self.replay_items();
                chunks.push(StreamChunk::provider_terminal(stop_reason));
                chunks
            }

            AnthropicEvent::Ping {} => vec![],

            AnthropicEvent::Error { error } => {
                if let Some(capture) = &mut self.capture {
                    capture.fail();
                }
                vec![StreamChunk::Error {
                    content: format!("{}: {}", error.error_type, error.message),
                }]
            }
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

    /// R20: `message_stop` without a recognised stop reason, and an unreadable frame of a known
    /// type, are stream failures; a well-formed event of an unknown type stays ignorable.
    #[test]
    fn a_lost_stop_reason_or_unreadable_frame_never_completes_a_turn() {
        let has_complete = |chunks: &[StreamChunk]| {
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::TurnComplete { .. }))
        };
        let mut t = StreamTransformer::new();
        let stop = t.transform(&frame("message_stop", r#"{"type":"message_stop"}"#));
        assert!(matches!(stop[..], [StreamChunk::Error { .. }]), "{stop:?}");

        let mut t = StreamTransformer::new();
        let broken = t.transform(&frame(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn""#,
        ));
        assert!(
            matches!(broken[..], [StreamChunk::Error { .. }]),
            "{broken:?}"
        );
        let not_json = t.transform(&frame("message_delta", "garbage"));
        assert!(matches!(not_json[..], [StreamChunk::Error { .. }]));
        let unknown = t.transform(&frame("future_event", r#"{"type":"future_event","x":1}"#));
        assert!(unknown.is_empty(), "{unknown:?}");

        let mut t = StreamTransformer::new();
        t.transform(&frame(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}"#,
        ));
        let stop = t.transform(&frame("message_stop", r#"{"type":"message_stop"}"#));
        assert!(has_complete(&stop), "a normal stop still completes");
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
                stop_reason: StopReason::Cancelled,
                explicit_terminal: true,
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
            StreamChunk::TurnComplete { stop_reason, .. } => {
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
            StreamChunk::TurnComplete { stop_reason, .. } => {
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

    /// Story 22.3: a capture is released only for an intact ordered sequence.
    mod capture_hardening {
        use super::*;
        use serde_json::{Value, json};

        fn owner() -> ReplayOwner {
            ReplayOwner {
                model: "m".into(),
                scope: "s".into(),
                prefix: "p".into(),
            }
        }

        fn run(events: &[Value]) -> Vec<StreamChunk> {
            let mut t = StreamTransformer::new().capturing(owner());
            events
                .iter()
                .flat_map(|e| t.transform(&frame("x", &e.to_string())))
                .collect()
        }

        fn stored(chunks: &[StreamChunk]) -> usize {
            chunks
                .iter()
                .filter(|c| matches!(c, StreamChunk::ProviderReplay { .. }))
                .count()
        }

        fn start() -> Value {
            json!({"type":"message_start","message":{}})
        }
        fn block(index: usize) -> Vec<Value> {
            vec![
                json!({"type":"content_block_start","index":index,"content_block":{"type":"thinking","thinking":""}}),
                json!({"type":"content_block_delta","index":index,"delta":{"type":"thinking_delta","thinking":"t"}}),
                json!({"type":"content_block_delta","index":index,"delta":{"type":"signature_delta","signature":"sig"}}),
                json!({"type":"content_block_stop","index":index}),
            ]
        }
        fn stop() -> Value {
            json!({"type":"message_stop"})
        }
        fn clean(blocks: Vec<Value>) -> Vec<Value> {
            let mut events = vec![start()];
            events.extend(blocks);
            events.push(json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}));
            events.push(stop());
            events
        }

        #[test]
        fn story22_3_an_intact_ordered_sequence_is_released() {
            assert_eq!(stored(&run(&clean([block(0), block(1)].concat()))), 2);
        }

        #[test]
        fn story22_3_a_malformed_sequence_stores_nothing() {
            // A duplicate block start (same index twice).
            assert_eq!(stored(&run(&clean([block(0), block(0)].concat()))), 0);
            // A gap in the indexes.
            assert_eq!(stored(&run(&clean([block(0), block(2)].concat()))), 0);
            // Thinking text after the signature.
            let mut late = block(0);
            late.insert(
                3,
                json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"late"}}),
            );
            assert_eq!(stored(&run(&clean(late))), 0);
            // A delta for a block that is not open.
            let mut stray = block(0);
            stray.push(json!({"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"x"}}));
            assert_eq!(stored(&run(&clean(stray))), 0);
            // A start before message_start, and a second message_start.
            let mut no_start = clean(block(0));
            no_start.remove(0);
            assert_eq!(stored(&run(&no_start)), 0);
            let mut twice = clean(block(0));
            twice.insert(1, start());
            assert_eq!(stored(&run(&twice)), 0);
            // A block that is never closed.
            let mut open = clean(block(0));
            open.remove(open.len() - 2);
            assert_eq!(stored(&run(&open)), 0);
            // An error event inside the response.
            let mut error = clean(block(0));
            error.insert(
                2,
                json!({"type":"error","error":{"type":"overloaded_error","message":"x"}}),
            );
            assert_eq!(stored(&run(&error)), 0);
        }

        #[test]
        fn story22_3_a_frame_that_does_not_parse_fails_the_capture() {
            let mut t = StreamTransformer::new().capturing(owner());
            let mut chunks = Vec::new();
            for (i, event) in clean(block(0)).iter().enumerate() {
                let data = if i == 2 {
                    "{not json".to_string()
                } else {
                    event.to_string()
                };
                chunks.extend(t.transform(&frame("x", &data)));
            }
            assert_eq!(stored(&chunks), 0);
        }

        #[test]
        fn story22_3_capture_is_bounded_in_blocks_and_bytes_and_releases_everything() {
            // Too many blocks.
            let many: Vec<Value> = (0..=MAX_REPLAY_BLOCKS).flat_map(block).collect();
            assert_eq!(stored(&run(&clean(many))), 0);
            // Just at the limit of blocks is kept.
            let at: Vec<Value> = (0..MAX_REPLAY_BLOCKS).flat_map(block).collect();
            assert_eq!(stored(&run(&clean(at))), MAX_REPLAY_BLOCKS);
            // Many small deltas past the byte limit: nothing stored, nothing truncated.
            let mut big = vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            ];
            let chunk = "x".repeat(8 * 1024);
            for _ in 0..(MAX_REPLAY_BYTES / chunk.len() + 2) {
                big.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":chunk}}));
            }
            big.push(json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}));
            big.push(json!({"type":"content_block_stop","index":0}));
            let chunks = run(&clean(big));
            assert_eq!(stored(&chunks), 0);
            // The readable thinking still streams to the user.
            assert!(
                chunks
                    .iter()
                    .any(|c| matches!(c, StreamChunk::Thinking { .. }))
            );
        }
    }
}

/// Completion fidelity: the decoder marks a completion explicit only from the provider's own
/// `message_stop` with a recognised stop reason; everything else is a stream error or no
/// completion at all (never a synthetic one).
#[cfg(test)]
mod completion_fidelity {
    use super::*;

    fn frame(event: &str, data: &str) -> SseFrame {
        SseFrame {
            event: event.to_string(),
            data: data.to_string(),
        }
    }

    fn delta(reason: &str) -> SseFrame {
        frame(
            "message_delta",
            &format!(
                r#"{{"type":"message_delta","delta":{{"stop_reason":"{reason}"}},"usage":{{"output_tokens":3}}}}"#
            ),
        )
    }

    fn stop() -> SseFrame {
        frame("message_stop", r#"{"type":"message_stop"}"#)
    }

    fn text(content: &str) -> SseFrame {
        frame(
            "content_block_delta",
            &format!(
                r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{content}"}}}}"#
            ),
        )
    }

    fn run(frames: &[SseFrame]) -> Vec<StreamChunk> {
        let mut t = StreamTransformer::new();
        frames.iter().flat_map(|f| t.transform(f)).collect()
    }

    fn terminals(chunks: &[StreamChunk]) -> Vec<(StopReason, bool)> {
        chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::TurnComplete {
                    stop_reason,
                    explicit_terminal,
                } => Some((stop_reason.clone(), *explicit_terminal)),
                _ => None,
            })
            .collect()
    }

    fn errors(chunks: &[StreamChunk]) -> Vec<&str> {
        chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::Error { content } => Some(content.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_message_stop_with_a_stop_reason_is_an_explicit_completion() {
        for (reason, expected) in [
            ("end_turn", StopReason::EndTurn),
            ("stop_sequence", StopReason::EndTurn),
            ("tool_use", StopReason::ToolUse),
            ("max_tokens", StopReason::MaxTokens),
        ] {
            let chunks = run(&[text("hi"), delta(reason), stop()]);
            assert_eq!(terminals(&chunks), [(expected, true)], "{reason}");
            assert!(errors(&chunks).is_empty(), "{reason}");
        }
    }

    #[test]
    fn a_stream_cut_before_message_stop_yields_no_completion() {
        // EOF after text, after the stop reason, and mid tool call: never a terminal.
        for frames in [
            vec![text("partial")],
            vec![text("partial"), delta("end_turn")],
        ] {
            let chunks = run(&frames);
            assert!(terminals(&chunks).is_empty(), "{chunks:?}");
        }
    }

    #[test]
    fn a_message_stop_inside_an_unfinished_tool_call_is_an_error_not_a_completion() {
        let chunks = run(&[
            frame(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"bash"}}"#,
            ),
            frame(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}"#,
            ),
            delta("tool_use"),
            stop(),
        ]);
        assert!(terminals(&chunks).is_empty(), "{chunks:?}");
        assert_eq!(errors(&chunks).len(), 1, "{chunks:?}");
    }

    #[test]
    fn a_malformed_frame_is_a_stream_error() {
        let chunks = run(&[
            text("x"),
            frame(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":"#,
            ),
            delta("end_turn"),
            stop(),
        ]);
        assert_eq!(errors(&chunks).len(), 1, "{chunks:?}");
    }

    #[test]
    fn an_argument_free_tool_call_is_an_empty_object() {
        let chunks = run(&[
            frame(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"t","name":"now"}}"#,
            ),
            frame(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            delta("tool_use"),
            stop(),
        ]);
        assert!(matches!(
            &chunks[0],
            StreamChunk::ToolUse { input, .. } if input == &serde_json::json!({})
        ));
        assert_eq!(terminals(&chunks), [(StopReason::ToolUse, true)]);
    }

    #[test]
    fn an_unknown_stop_reason_is_not_a_completed_reply() {
        let chunks = run(&[text("x"), delta("brand_new_reason"), stop()]);
        assert_eq!(terminals(&chunks), [(StopReason::Cancelled, true)]);
    }

    /// `pause_turn` continues only when the caller sends server tools and resubmits the paused
    /// content; rustain sends none, so a pause is an incomplete outcome with a stated cause.
    #[test]
    fn pause_turn_is_an_incomplete_outcome_with_a_user_visible_notice() {
        let chunks = run(&[text("partial"), delta("pause_turn"), stop()]);
        assert_eq!(terminals(&chunks), [(StopReason::Cancelled, true)]);
        let [message] = errors(&chunks)[..] else {
            panic!("one notice expected: {chunks:?}");
        };
        assert!(message.contains("pause_turn"), "{message}");
    }

    /// A context window that ran out is incomplete (never `max_tokens`, never a reply) and the
    /// notice names compaction; the runtime does not compact on its own.
    #[test]
    fn a_context_window_stop_is_incomplete_and_points_at_compaction() {
        let chunks = run(&[
            text("partial"),
            delta("model_context_window_exceeded"),
            stop(),
        ]);
        assert_eq!(terminals(&chunks), [(StopReason::Cancelled, true)]);
        let [message] = errors(&chunks)[..] else {
            panic!("one notice expected: {chunks:?}");
        };
        assert!(message.contains("/compact"), "{message}");
    }
}
