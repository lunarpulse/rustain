#![allow(dead_code)]
use serde::{Deserialize, Serialize};

/// Discriminant for content block types in the rendering pipeline.
/// MVP variants are active; later variants are defined with version comments.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ContentBlockType {
    // MVP (Sprint 2)
    Text,
    ToolCall,
    ToolResult,
    PermissionPrompt,
    Error,
    Feedback,
    /// Raw peer-authored transcript content. Persisted so render-time
    /// sanitization and host framing remain active after reload.
    PeerText,
    /// In-memory-only row lifetime marker; the entire row is excluded from
    /// persistence and provider history.
    EphemeralDisplay,

    // v0.5
    Thinking(String),
    /// Operator-private provider replay state (Story 20.1d1b). Persisted for
    /// replay only; every renderer and outward projection skips it.
    ProviderReplay(super::stream::ProviderReplayItem),
    /// One provider response of an assistant message (Story 20.1d4a T2).
    /// Persisted for the provider history only; never rendered and never
    /// projected to observers.
    ResponseSpan(ResponseSpan),
    /// The retained order of one assistant row's reasoning, text and tool calls
    /// (Story 22.0c). It is derived from the row's [`ResponseSpan`]s by the attach
    /// projection and is the only part of a span an observer receives: byte lengths
    /// of runs of the row's own `content` and `Thinking` text, and the position of
    /// each tool call. It carries no text itself and is never persisted by a daemon.
    Timeline(Vec<SpanSegment>),
    /// ACP display-only diagnostic, never provider history or public transcript.
    /// Offsets count provider-text bytes in this row and must be nondecreasing
    /// UTF-8 boundaries; equal offsets retain block insertion order.
    #[serde(rename_all = "camelCase")]
    AcpNotice {
        text: String,
        after_text_bytes: usize,
    },
    /// Persisted server-authored marker on an assistant row of a turn in which a delegated
    /// worker answered (Story 26.11): the answer may quote what the operator told the worker in
    /// private, so the whole turn is the writer's alone. Every renderer and public projection
    /// skips the block; the attach projections withhold the row from everyone but the writer.
    OperatorPrivateTurn,
    PlanCard,
    PlanSummary,
    PlanDeviation,
    SubagentStatusBlock,
    AskUserQuestion,
    CompactBoundary,
    DiffBlock,
    TodoList,

    // v1.0
    CodeBlock,
    Table,
    Blockquote,

    // v1.5+
    AgentInspector,
    FleetStatus,

    // v2.0
    NotificationBanner,
    AutoSentMarker,
    TransparencyEntry,
}

/// One provider response inside an assistant `ChatMessage`, in response order
/// (Story 20.1d4a T2). `build_api_messages` rebuilds one assistant `Message`
/// per span, as the turn loop sent them in-turn. A span owns the next
/// `tool_calls` entries of the message's `tool_calls` and the next `replay`
/// of its `ProviderReplay` blocks, counted from the previous span's end: the
/// relative order of both survives every rebuild, absolute block positions
/// do not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResponseSpan {
    /// The response's visible text, without reasoning.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tool_calls: usize,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub replay: usize,
    /// The order the response's reasoning runs, text runs and tool calls arrived
    /// in (Story 22.0c). Lengths only: the text stays in `text` and `reasoning`,
    /// so nothing is stored twice. Empty for a response recorded before the order
    /// was kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<SpanSegment>,
}

/// One step of a response's arrival order (Story 22.0c): a run of reasoning or of
/// answer text, measured in bytes of the span's own `reasoning` / `text`, or the
/// next tool call of the row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SpanSegment {
    Reasoning { bytes: usize },
    Text { bytes: usize },
    Call,
}

/// The most steps one row's order may carry. A longer record is treated as
/// absent, on the daemon and on the client: the row then shows flat.
pub const MAX_TIMELINE_SEGMENTS: usize = 4096;

/// Whether `order` tiles exactly a row's `text`, its reasoning and `calls` tool
/// calls: every run non-empty, on a character boundary of its own string, and
/// nothing left over. A record that does not is never used for ordering.
#[must_use]
pub fn timeline_fits(order: &[SpanSegment], text: &str, reasoning: &str, calls: usize) -> bool {
    if order.is_empty() || order.len() > MAX_TIMELINE_SEGMENTS {
        return false;
    }
    let (mut text_at, mut reasoning_at, mut seen_calls) = (0usize, 0usize, 0usize);
    for segment in order {
        match *segment {
            SpanSegment::Text { bytes } => {
                let end = match text_at.checked_add(bytes) {
                    Some(end) if bytes > 0 && end <= text.len() && text.is_char_boundary(end) => {
                        end
                    }
                    _ => return false,
                };
                text_at = end;
            }
            SpanSegment::Reasoning { bytes } => {
                let end = match reasoning_at.checked_add(bytes) {
                    Some(end)
                        if bytes > 0
                            && end <= reasoning.len()
                            && reasoning.is_char_boundary(end) =>
                    {
                        end
                    }
                    _ => return false,
                };
                reasoning_at = end;
            }
            SpanSegment::Call => seen_calls += 1,
        }
    }
    text_at == text.len() && reasoning_at == reasoning.len() && seen_calls == calls
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// Accumulates one provider response from the turn loop's chunks; `finish`
/// closes it as a [`ResponseSpan`] and starts the next.
#[derive(Debug, Default)]
pub struct ResponseSpanBuilder {
    span: ResponseSpan,
    reasoning: String,
}

impl ResponseSpanBuilder {
    /// Extend the trailing run when it is of the same kind, else open a new one.
    fn extend_order(&mut self, reasoning: bool, bytes: usize) {
        if bytes == 0 {
            return;
        }
        match (self.span.order.last_mut(), reasoning) {
            (Some(SpanSegment::Reasoning { bytes: run }), true)
            | (Some(SpanSegment::Text { bytes: run }), false) => *run += bytes,
            (_, true) => self.span.order.push(SpanSegment::Reasoning { bytes }),
            (_, false) => self.span.order.push(SpanSegment::Text { bytes }),
        }
    }
}

impl ResponseSpanBuilder {
    pub fn text(&mut self, text: &str) {
        self.span.text.push_str(text);
        self.extend_order(false, text.len());
    }
    pub fn reasoning(&mut self, text: &str) {
        self.reasoning.push_str(text);
        self.extend_order(true, text.len());
    }
    pub fn call(&mut self) {
        self.span.tool_calls += 1;
        self.span.order.push(SpanSegment::Call);
    }
    pub fn replay(&mut self) {
        self.span.replay += 1;
    }
    pub fn reasoning_text(&self) -> &str {
        &self.reasoning
    }
    pub fn is_empty(&self) -> bool {
        self.span == ResponseSpan::default() && self.reasoning.is_empty()
    }
    pub fn finish(&mut self) -> ResponseSpan {
        let mut span = std::mem::take(&mut self.span);
        let reasoning = std::mem::take(&mut self.reasoning);
        span.reasoning = (!reasoning.is_empty()).then_some(reasoning);
        span
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ContentBlockType, MAX_TIMELINE_SEGMENTS, ResponseSpanBuilder, SpanSegment, timeline_fits,
    };

    #[test]
    fn acp_notice_serde_round_trip() {
        let value = serde_json::json!({
            "acpNotice": {"text": "Warning: diagnostic", "afterTextBytes": 3}
        });
        let block: ContentBlockType = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(&block).unwrap(), value);
        assert_eq!(block, block.clone());
    }

    fn built() -> (super::ResponseSpan, String) {
        let mut builder = ResponseSpanBuilder::default();
        builder.reasoning("t1");
        builder.reasoning("-t1b");
        builder.text("é");
        builder.text("x");
        builder.call();
        builder.call();
        builder.reasoning("T2");
        builder.text("end");
        builder.replay();
        let reasoning = builder.reasoning_text().to_owned();
        (builder.finish(), reasoning)
    }

    /// Story 22.0c: the builder keeps arrival order, merges same-kind runs and
    /// counts bytes, not characters; replay never appears in the order.
    #[test]
    fn story22_0c_builder_keeps_the_arrival_order_as_byte_runs() {
        let (span, reasoning) = built();
        assert_eq!(
            span.order,
            vec![
                SpanSegment::Reasoning { bytes: 6 },
                SpanSegment::Text { bytes: 3 },
                SpanSegment::Call,
                SpanSegment::Call,
                SpanSegment::Reasoning { bytes: 2 },
                SpanSegment::Text { bytes: 3 },
            ]
        );
        assert_eq!(
            (span.text.as_str(), reasoning.as_str()),
            ("éxend", "t1-t1bT2")
        );
        assert!(timeline_fits(&span.order, &span.text, &reasoning, 2));
        // Lengths only: the text is never stored a second time.
        let json = serde_json::to_string(&span.order).unwrap();
        assert!(!json.contains("end") && !json.contains("t1"), "{json}");
    }

    /// An order that does not tile the row exactly is never used.
    #[test]
    fn story22_0c_a_record_that_does_not_tile_the_row_is_rejected() {
        let (span, reasoning) = built();
        let fits = |order: &[SpanSegment], text: &str, reasoning: &str, calls: usize| {
            timeline_fits(order, text, reasoning, calls)
        };
        assert!(fits(&span.order, &span.text, &reasoning, 2));
        // Wrong call count, short or long text, short or long reasoning.
        assert!(!fits(&span.order, &span.text, &reasoning, 1));
        assert!(!fits(&span.order, "éxen", &reasoning, 2));
        assert!(!fits(&span.order, "éxendd", &reasoning, 2));
        assert!(!fits(&span.order, &span.text, "t1-t1bT", 2));
        assert!(!fits(&span.order, &span.text, "t1-t1bT2!", 2));
        // A cut inside a character, a zero-length run, an empty record, overflow.
        assert!(!fits(
            &[
                SpanSegment::Text { bytes: 1 },
                SpanSegment::Text { bytes: 4 }
            ],
            "éxend",
            "",
            0
        ));
        assert!(!fits(&[SpanSegment::Text { bytes: 0 }], "", "", 0));
        assert!(!fits(&[], "", "", 0));
        assert!(!fits(
            &[
                SpanSegment::Text { bytes: usize::MAX },
                SpanSegment::Text { bytes: 2 }
            ],
            "ab",
            "",
            0
        ));
        let long = vec![SpanSegment::Call; MAX_TIMELINE_SEGMENTS + 1];
        assert!(!fits(&long, "", "", MAX_TIMELINE_SEGMENTS + 1));
    }

    /// The order is additive on disk: an older record without it still loads.
    #[test]
    fn story22_0c_order_is_absent_from_old_spans_and_serializes_only_when_present() {
        let old: super::ResponseSpan =
            serde_json::from_str(r#"{"text":"a","toolCalls":1}"#).unwrap();
        assert!(old.order.is_empty());
        assert!(!serde_json::to_string(&old).unwrap().contains("order"));
        let block = ContentBlockType::Timeline(vec![
            SpanSegment::Reasoning { bytes: 2 },
            SpanSegment::Call,
        ]);
        assert_eq!(
            serde_json::to_value(&block).unwrap(),
            serde_json::json!({"timeline": [{"kind": "reasoning", "bytes": 2}, {"kind": "call"}]})
        );
    }
}
