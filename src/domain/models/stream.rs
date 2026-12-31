#![allow(dead_code)]
use serde::{Deserialize, Serialize};

use super::diff::WriteDiffState;
use super::usage::UsageInfo;

/// Reason the model stopped generating.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Cancelled,
}

impl StopReason {
    /// The reason a consumer may act on: a reason the provider did not itself
    /// terminate with (`explicit_terminal == false`) is never a completion, so
    /// it reads as `Cancelled`.
    pub fn when_explicit(self, explicit_terminal: bool) -> Self {
        if explicit_terminal {
            self
        } else {
            Self::Cancelled
        }
    }
}

/// A single chunk in a streaming response from a provider.
/// The adapter converts wire-format events into these domain chunks.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamChunk {
    Text {
        content: String,
        parent_tool_use_id: Option<String>,
    },
    Thinking {
        content: String,
        parent_tool_use_id: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        /// Story 19.20c `A6`: may be absent on a withheld attach projection.
        #[serde(default)]
        input: serde_json::Value,
    },
    ToolResult {
        id: String,
        content: String,
        is_error: bool,
        /// Runtime-only visibility, bound by the scheduler's named request.
        /// Internal consumers retain the exact result; public projections omit it.
        #[serde(skip)]
        operator_private: bool,
        /// Runtime-only (Story 26.11): the result is the writer's alone. It is streamed to the
        /// attached writer and to nobody else, though it stays in the retained history: a
        /// delegated worker's answer may quote what the operator told it in private.
        #[serde(skip)]
        writer_only: bool,
        /// UI-only display-diff state for completed Write calls (Story 19.1
        /// A3 — populated at the one infrastructure site, turn.rs, by reading
        /// the pre-write snapshot back through `StoragePort::read_snapshot`).
        /// Journaled with the raw event → `#[serde(default)]` for replays,
        /// resolving to `NotCaptured { HistoricalOrReattached }`.
        #[serde(default)]
        diff: WriteDiffState,
        /// Result images for the operator's own history (Story 20.1d4a T1);
        /// every observer projection empties them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<super::message::ImageAttachment>,
    },
    Error {
        content: String,
    },
    Blocked {
        content: String,
    },
    /// End of one model response.
    ///
    /// `explicit_terminal` is set ONLY by a provider decoder that read the
    /// provider's own affirmative terminal record (a stop reason on
    /// `message_stop`, a recognised `finish_reason` or `[DONE]`, `done:true`, a
    /// consistent `response.completed`, a Gemini `STOP`). A completion the
    /// runtime inferred (end of stream, abort, an empty tool-use) carries
    /// `false`. A consumer treats a reply as complete only when the flag is set
    /// and the stop reason is `EndTurn` or `ToolUse`; see [`StreamChunk::completes_reply`].
    ///
    /// Wire: a chunk that was accepted as explicit omits the field, and a chunk
    /// without it (a journal or peer written before the field existed) reads as
    /// explicit, because only an already accepted chunk was ever journaled or relayed.
    TurnComplete {
        stop_reason: StopReason,
        #[serde(
            default = "explicit_terminal_default",
            skip_serializing_if = "is_explicit_terminal"
        )]
        explicit_terminal: bool,
    },
    Usage {
        usage: UsageInfo,
        session_id: Option<String>,
    },
    /// Latest proved usage for this attempt. Runtime consumes it without
    /// forwarding a provider event.
    #[serde(skip)]
    AccountingUsage {
        usage: UsageInfo,
    },
    /// The preceding attempt's terminal usage, or `None` if it may have
    /// incurred unverified spend. Starts a fresh accounting attempt.
    #[serde(skip)]
    AccountingRetry {
        usage: Option<UsageInfo>,
    },
    /// Provider-owned replay state from a completed response (Story 20.1d1b
    /// E1). Operator-private: kept in the operator's own history only.
    ProviderReplay {
        item: ProviderReplayItem,
    },
    /// The turn's effort was adjusted or sent unverified (Story 22.1a).
    Notice {
        notice: super::reasoning::ReasoningNotice,
    },
    // v0.5+:
    // CompactBoundary,
    // SdkUserUuid { uuid: String },
    // SdkUserSent { uuid: String },
    // SdkAssistantUuid { uuid: String },
    // ContextWindowUpdate { context_window: u32 },
}

fn explicit_terminal_default() -> bool {
    true
}

fn is_explicit_terminal(explicit: &bool) -> bool {
    *explicit
}

impl StreamChunk {
    /// A completion read from the provider's own terminal record.
    pub fn provider_terminal(stop_reason: StopReason) -> Self {
        Self::TurnComplete {
            stop_reason,
            explicit_terminal: true,
        }
    }

    /// A completion the runtime inferred (never a provider's own word).
    pub fn inferred_terminal(stop_reason: StopReason) -> Self {
        Self::TurnComplete {
            stop_reason,
            explicit_terminal: false,
        }
    }

    /// The stop reason of a terminal chunk as a consumer must read it: an
    /// inferred (non-explicit) terminal is `Cancelled`, whatever it carries.
    pub fn effective_stop_reason(&self) -> Option<StopReason> {
        match self {
            Self::TurnComplete {
                stop_reason,
                explicit_terminal,
            } => Some(stop_reason.clone().when_explicit(*explicit_terminal)),
            _ => None,
        }
    }

    /// Whether this chunk proves the response completed: the provider's own
    /// terminal record with a reason that finishes a reply or hands off tools.
    pub fn completes_reply(&self) -> bool {
        matches!(
            self,
            Self::TurnComplete {
                stop_reason: StopReason::EndTurn | StopReason::ToolUse,
                explicit_terminal: true,
            }
        )
    }

    /// Whether this chunk is for the attached writer alone (Story 26.11).
    pub fn is_writer_only(&self) -> bool {
        matches!(
            self,
            Self::ToolResult {
                writer_only: true,
                ..
            }
        )
    }

    /// Proposal arguments and results belong to the operator review surface,
    /// not the tier-agnostic observer stream. Provider replay state and
    /// runtime-only accounting are likewise excluded from observers.
    pub fn is_operator_private(&self) -> bool {
        match self {
            Self::ToolUse { name, .. } => name == super::team_proposal::TEAM_PROPOSAL_TOOL_NAME,
            Self::ToolResult {
                operator_private, ..
            } => *operator_private,
            Self::ProviderReplay { .. }
            | Self::AccountingUsage { .. }
            | Self::AccountingRetry { .. } => true,
            _ => false,
        }
    }
}

/// One provider-native response item kept for replay to the same provider kind
/// and model (Story 20.1d1b E1). `payload` is the provider's reduced item, e.g.
/// Codex `{type, summary, content, encrypted_content}`. It is shared, not
/// copied, as the item moves through the turn loop, reducer mirror and keepers.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderReplayItem {
    pub provider: String,
    pub model: String,
    #[serde(with = "shared_value")]
    pub payload: std::sync::Arc<serde_json::Value>,
    /// Opaque replay scope (`model_catalog_cache::replay_scope` over `provider`)
    /// of the credential that produced the item. Replay sends an item only to
    /// a request of the same scope, so it never follows a conversation to
    /// another account; an unscoped item (written before scoping) is never
    /// replayed. Additive: readers without the field ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

mod shared_value {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(
        value: &Arc<serde_json::Value>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Arc<serde_json::Value>, D::Error> {
        serde_json::Value::deserialize(deserializer).map(Arc::new)
    }
}

/// Payload key of a reasoning-origin marker.
const REASONING_ORIGIN_KEY: &str = "reasoningOrigin";

/// The digest that binds a reasoning-origin marker to its destination, its own
/// response and the thinking text it vouches for.
fn origin_digest(provider: &str, model: &str, scope: &str, nonce: &str, thinking: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"rustain reasoning-origin v1");
    for part in [provider, model, scope, nonce, thinking] {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hex::encode(hash.finalize())
}

impl ProviderReplayItem {
    /// A marker that the plain thinking `thinking` of the response it rides on was
    /// produced by `provider`/`model` under the credential and endpoint `scope`.
    /// It carries a digest over the destination, a nonce naming this response and
    /// the text, never the text itself: the thinking stays in the turn, and a Chat
    /// adapter echoes it back only to a request of the same origin whose text still
    /// verifies (22.4). A pair transplanted from another session or edited in place
    /// no longer matches.
    pub fn reasoning_origin(provider: &str, model: &str, scope: &str, thinking: &str) -> Self {
        let nonce = nanoid::nanoid!(21);
        let digest = origin_digest(provider, model, scope, &nonce, thinking);
        Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
            payload: std::sync::Arc::new(
                serde_json::json!({ REASONING_ORIGIN_KEY: true, "nonce": nonce, "digest": digest }),
            ),
            scope: Some(scope.to_owned()),
        }
    }

    /// Whether this is a reasoning-origin marker (of any destination).
    pub fn is_reasoning_origin(&self) -> bool {
        self.payload.get(REASONING_ORIGIN_KEY) == Some(&serde_json::Value::Bool(true))
    }

    /// Whether this is a marker produced exactly for this destination and still
    /// verifying `thinking`: an unscoped, edited or transplanted one never matches.
    pub fn verifies_reasoning_origin(
        &self,
        provider: &str,
        model: &str,
        scope: &str,
        thinking: &str,
    ) -> bool {
        let text = |key: &str| self.payload.get(key).and_then(serde_json::Value::as_str);
        self.is_reasoning_origin()
            && self.provider == provider
            && self.model == model
            && self.scope.as_deref() == Some(scope)
            && matches!((text("nonce"), text("digest")), (Some(nonce), Some(digest))
                if digest == origin_digest(provider, model, scope, nonce, thinking))
    }

    /// Encoded payload size in bytes, measured without materialising the JSON.
    pub fn encoded_len(&self) -> usize {
        struct Count(usize);
        impl std::io::Write for Count {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 += bytes.len();
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut count = Count(0);
        let _ = serde_json::to_writer(&mut count, self.payload.as_ref());
        count.0
    }
}

/// Never prints `summary`, `content` or `encrypted_content`, so `tracing` and
/// panic messages cannot leak the replayed reasoning.
impl std::fmt::Debug for ProviderReplayItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderReplayItem")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("scoped", &self.scope.is_some())
            .field("type", &self.payload["type"].as_str().unwrap_or(""))
            .field("bytes", &self.encoded_len())
            .finish()
    }
}

/// State machine tracking where we are in the streaming process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamingPhase {
    Idle,
    AccumulatingText,
    InToolCall { tool_id: String },
    InThinking,
    AwaitingToolExecution,
}

/// Transient streaming state (not persisted).
// TODO(S16.4): retire StreamingState alongside chat_pane render flip
#[derive(Debug, Clone)]
pub struct StreamingState {
    pub phase: StreamingPhase,
    pub current_text_buffer: String,
    pub thinking_buffer: String,
    /// Unix millis of the first thinking chunk of the open reasoning part
    /// (Story 21.9 D5); `None` while nothing is thinking. Transient.
    pub thinking_started_ms: Option<i64>,
    pub current_blocks: Vec<super::content::ContentBlockType>,
    pub active_tool_calls: std::collections::HashMap<String, super::tools::ToolCallInfo>,
    pub is_streaming: bool,
}

impl Default for StreamingState {
    fn default() -> Self {
        Self {
            phase: StreamingPhase::Idle,
            current_text_buffer: String::new(),
            thinking_buffer: String::new(),
            thinking_started_ms: None,
            current_blocks: Vec::new(),
            active_tool_calls: std::collections::HashMap::new(),
            is_streaming: false,
        }
    }
}

impl StreamingState {
    /// Clear the thinking buffer (called on tab switch to avoid stale state).
    pub fn reset_thinking_buffer(&mut self) {
        self.thinking_buffer.clear();
        self.thinking_started_ms = None;
    }
}

#[cfg(test)]
mod tests {
    use super::ProviderReplayItem;
    use serde_json::json;
    use std::sync::Arc;

    fn item(scope: Option<&str>) -> ProviderReplayItem {
        ProviderReplayItem {
            provider: "openai-codex".into(),
            model: "m".into(),
            payload: Arc::new(json!({"type":"reasoning","encrypted_content":"ENC-private"})),
            scope: scope.map(str::to_owned),
        }
    }

    #[test]
    fn scoped_item_serializes_its_scope_and_round_trips() {
        let scoped = item(Some("0123456789abcdef"));
        let encoded = serde_json::to_value(&scoped).unwrap();
        assert_eq!(encoded["scope"], "0123456789abcdef");
        let decoded: ProviderReplayItem = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, scoped);
        // The scope is part of the carrier's identity.
        assert_ne!(scoped, item(Some("fedcba9876543210")));
        assert_ne!(scoped, item(None));
    }

    #[test]
    fn unscoped_item_omits_the_key_and_a_pre_scope_file_reads_as_unscoped() {
        let encoded = serde_json::to_value(item(None)).unwrap();
        assert!(encoded.get("scope").is_none(), "{encoded}");
        let legacy = json!({"provider":"openai-codex","model":"m",
            "payload":{"type":"reasoning","encrypted_content":"ENC-private"}});
        let decoded: ProviderReplayItem = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.scope, None);
        assert_eq!(decoded, item(None));
    }

    /// The reader shape of builds without the field still loads a scoped item.
    #[test]
    fn pre_scope_reader_shape_loads_a_scoped_item() {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct PreScope {
            provider: String,
            model: String,
            payload: serde_json::Value,
        }
        let encoded = serde_json::to_string(&item(Some("0123456789abcdef"))).unwrap();
        assert!(encoded.contains("\"scope\""), "{encoded}");
        let old: PreScope = serde_json::from_str(&encoded).unwrap();
        assert_eq!(old.provider, "openai-codex");
        assert_eq!(old.model, "m");
        assert_eq!(old.payload["encrypted_content"], "ENC-private");
    }

    #[test]
    fn debug_shows_only_scope_presence() {
        let rendered = format!("{:?}", item(Some("0123456789abcdef")));
        assert!(rendered.contains("scoped: true"), "{rendered}");
        assert!(!rendered.contains("0123456789abcdef"), "{rendered}");
        assert!(!rendered.contains("ENC-private"), "{rendered}");
    }

    /// Wire compatibility with v0.8.0 (protocol 17): its frames carry no `explicitTerminal`
    /// and read as explicit; an explicit chunk serializes exactly as v0.8.0 did; only an
    /// inferred terminal adds the field (an unknown field to a v0.8.0 reader, which ignores it).
    #[test]
    fn the_explicit_terminal_field_is_additive_on_the_wire() {
        use super::{StopReason, StreamChunk};
        let old: StreamChunk =
            serde_json::from_value(json!({"turnComplete": {"stop_reason": "endTurn"}})).unwrap();
        assert!(old.completes_reply());
        assert_eq!(
            serde_json::to_value(StreamChunk::provider_terminal(StopReason::EndTurn)).unwrap(),
            json!({"turnComplete": {"stop_reason": "endTurn"}})
        );
        let inferred =
            serde_json::to_value(StreamChunk::inferred_terminal(StopReason::Cancelled)).unwrap();
        assert_eq!(
            inferred,
            json!({"turnComplete": {"stop_reason": "cancelled", "explicit_terminal": false}})
        );
        let back: StreamChunk = serde_json::from_value(inferred).unwrap();
        assert_eq!(back.effective_stop_reason(), Some(StopReason::Cancelled));
        assert!(!back.completes_reply());
        // Every pinned journal line decodes as before.
        for fixture in [
            include_str!("../../../tests/fixtures/conformance/interleaved_streaming.jsonl"),
            include_str!("../../../tests/fixtures/regression/concat_prose_2026_04_22.jsonl"),
        ] {
            for line in fixture.lines().filter(|l| l.contains("turnComplete")) {
                let value: serde_json::Value = serde_json::from_str(line).unwrap();
                let chunk = value.get("chunk").cloned().unwrap_or(value);
                let decoded: Result<StreamChunk, _> = serde_json::from_value(chunk);
                if let Ok(StreamChunk::TurnComplete {
                    explicit_terminal, ..
                }) = decoded
                {
                    assert!(explicit_terminal, "{line}");
                }
            }
        }
    }
}
