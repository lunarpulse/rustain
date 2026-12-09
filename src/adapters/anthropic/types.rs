//! Anthropic API wire-format types (request and response).
//! These types live exclusively in the adapter layer — domain never sees them.

use serde::{Deserialize, Serialize};

use super::thinking::{self, OutputConfig, ReplayBlock, ThinkingParam};
use crate::adapters::reasoning_catalog::ThinkingTraits;
use crate::domain::models::{CompletionOptions, Message, MessageRole, ToolDefinition};

// ─── Request Types ──────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct AnthropicRequest {
    pub model: String,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<AnthropicSystem>,
    pub messages: Vec<AnthropicMessage>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<AnthropicToolDef>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<AnthropicMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_config: Option<OutputConfig>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum AnthropicSystem {
    Text(String),
    Blocks(Vec<SystemBlock>),
}

#[derive(Debug, Serialize)]
pub struct SystemBlock {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CacheControl {
    #[serde(rename = "type")]
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct AnthropicToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControl>,
}

impl From<&ToolDefinition> for AnthropicToolDef {
    fn from(td: &ToolDefinition) -> Self {
        Self {
            name: td.name.clone(),
            description: td.description.clone(),
            input_schema: td.input_schema.clone(),
            cache_control: None,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct AnthropicMessage {
    pub role: String,
    pub content: Vec<AnthropicContent>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
pub enum AnthropicContent {
    /// A signed thinking block replayed byte-for-byte (Story 22.3). It never
    /// carries `cache_control`: no breakpoint sits on thinking.
    #[serde(rename = "thinking")]
    Thinking { thinking: String, signature: String },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image { source: ImageSource },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: String,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

/// Image source for the Anthropic API image content block.
// Covers: FR112
#[derive(Debug, Serialize)]
pub struct ImageSource {
    #[serde(rename = "type")]
    pub source_type: String,
    pub media_type: String,
    pub data: String,
}

#[derive(Debug, Serialize)]
pub struct AnthropicMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
}

/// What a request needs to carry thinking: the model's wire traits and the
/// replay scope of the credential that sends it.
pub struct ThinkingContext<'a> {
    pub traits: ThinkingTraits,
    pub scope: &'a str,
    /// The effective request profile (Claude Code version), part of what a
    /// signature is bound to; `None` for the plain request.
    pub profile: Option<&'a str>,
}

/// A built request and what the thinking plan decided about it.
pub struct Built {
    pub request: AnthropicRequest,
    /// Thinking was asked for and not sent (the caller tells the user).
    pub skipped: bool,
    /// Index of the first message of the in-flight tool loop.
    pub loop_start: usize,
    /// Present while thinking is on: the prefix digest that binds the blocks
    /// this request's response produces.
    pub prefix: Option<String>,
}

impl From<(&[Message], &CompletionOptions)> for AnthropicRequest {
    /// The plain request: no thinking, no replay (health checks, gateways).
    fn from((messages, options): (&[Message], &CompletionOptions)) -> Self {
        Self::build(messages, options, None).request
    }
}

impl AnthropicRequest {
    /// Build the request. With a `ThinkingContext` the resolved
    /// `options.reasoning` is mapped onto it and signed thinking replays as
    /// `thinking` documents; without one, no thinking member and no replay.
    pub fn build(
        messages: &[Message],
        options: &CompletionOptions,
        thinking: Option<ThinkingContext<'_>>,
    ) -> Built {
        let system = if options.system_prompt.is_empty() {
            None
        } else {
            Some(AnthropicSystem::Text(options.system_prompt.clone()))
        };

        let tools: Vec<AnthropicToolDef> =
            options.tools.iter().map(AnthropicToolDef::from).collect();

        let mut plan = thinking
            .as_ref()
            .map(|t| thinking::plan(options.reasoning, t.traits, options.max_tokens))
            .unwrap_or_default();
        let loop_start = loop_start(messages);
        let thinks = thinking.is_some() && plan.active();
        // The prefix chain binds each response's blocks to everything sent
        // before them; it is only kept while thinking is on.
        let mut chain = thinks.then(|| {
            // Serializing plain wire types cannot fail; an empty input would
            // only make every replay of this request fail to match.
            let tools = serde_json::to_vec(&tools).unwrap_or_default();
            let profile = thinking.as_ref().and_then(|t| t.profile);
            thinking::PrefixChain::new(&options.system_prompt, &tools, profile)
        });
        let mut replays: Vec<Option<Vec<ReplayBlock<'_>>>> = Vec::new();
        let mut anthropic_messages: Vec<AnthropicMessage> = Vec::with_capacity(messages.len());
        for msg in messages {
            let selected = match (&thinking, &chain) {
                (Some(t), Some(chain)) if msg.role == MessageRole::Assistant => {
                    thinking::select(msg, &options.model, t.scope, &chain.digest())
                }
                _ => None,
            };
            let wired = wire_message(msg, selected.as_deref());
            if let (Some(chain), Some(wired)) = (&mut chain, &wired) {
                chain.push(&serde_json::to_vec(wired).unwrap_or_default());
            }
            if chain.is_some() {
                replays.push(selected);
            }
            anthropic_messages.extend(wired);
        }
        let mut prefix = chain.map(|chain| chain.digest());
        // Thinking on needs the in-flight tool loop's thinking back (vendor
        // 400 otherwise). When it cannot be replayed (another account, model or
        // prefix), run this request without thinking rather than fail it.
        if thinks && loop_lacks_thinking(messages, loop_start, &replays) {
            plan.skip();
            prefix = None;
            anthropic_messages = messages
                .iter()
                .filter_map(|msg| wire_message(msg, None))
                .collect();
        }

        // Sampling is omitted whenever thinking is on or the model rejects
        // non-default sampling.
        let temperature = match &thinking {
            Some(t) if plan.active() || t.traits.rejects_sampling => None,
            _ => options.temperature,
        };

        Built {
            request: AnthropicRequest {
                model: options.model.clone(),
                max_tokens: options.max_tokens,
                system,
                messages: anthropic_messages,
                stream: true,
                temperature,
                tools: (!tools.is_empty()).then_some(tools),
                metadata: None,
                thinking: plan.thinking,
                output_config: plan.output_config,
            },
            skipped: plan.skipped,
            loop_start,
            prefix,
        }
    }
}

/// One message as it goes on the wire; `replay` (signed thinking) leads it.
fn wire_message(msg: &Message, replay: Option<&[ReplayBlock<'_>]>) -> Option<AnthropicMessage> {
    let role = match msg.role {
        MessageRole::User => "user",
        MessageRole::Assistant => "assistant",
        MessageRole::System => "user",
    };

    let mut content = Vec::new();

    // Signed thinking leads the assistant message, ahead of text and tool_use.
    if let Some(blocks) = replay {
        content.extend(blocks.iter().map(|block| match block {
            ReplayBlock::Thinking {
                thinking,
                signature,
            } => AnthropicContent::Thinking {
                thinking: (*thinking).to_owned(),
                signature: (*signature).to_owned(),
            },
            ReplayBlock::Redacted { data } => AnthropicContent::RedactedThinking {
                data: (*data).to_owned(),
            },
        }));
    }

    // Add tool results first (they're part of a user message in Anthropic's format)
    for tr in &msg.tool_results {
        content.push(AnthropicContent::ToolResult {
            tool_use_id: tr.tool_use_id.clone(),
            content: tr.content.clone(),
            is_error: tr.is_error,
        });
    }

    // Add image content blocks (after tool_results, before text)
    // Covers: FR112 (AC1, AC2)
    for img in &msg.images {
        content.push(AnthropicContent::Image {
            source: ImageSource {
                source_type: "base64".to_string(),
                media_type: img.media_type.clone(),
                data: img.data.clone(),
            },
        });
    }

    // Add text content (skip empty to avoid API rejection)
    // Prepend context_prefix if present (used for session expiry rebuild)
    let text_content = match &msg.context_prefix {
        Some(prefix) if !prefix.is_empty() => {
            format!("{}\n\n{}", prefix, msg.content)
        }
        _ => msg.content.clone(),
    };
    if !text_content.is_empty() {
        content.push(AnthropicContent::Text { text: text_content });
    }

    // Add tool_use blocks (assistant messages in multi-turn tool conversations)
    for tu in &msg.tool_uses {
        content.push(AnthropicContent::ToolUse {
            id: tu.id.clone(),
            name: tu.name.clone(),
            input: tu.input.clone(),
        });
    }

    // Safety: skip messages with truly empty content (programming error).
    // The Anthropic API rejects empty text blocks, so never synthesize one.
    if content.is_empty() {
        tracing::warn!(
            "Skipping message with empty content (role={:?}) — this indicates a bug in message construction",
            msg.role
        );
        return None;
    }

    Some(AnthropicMessage {
        role: role.to_string(),
        content,
    })
}

/// Index of the first message of the in-flight tool loop: the one after the
/// last real prompt. A real prompt is a non-assistant message that is not a
/// results-only continuation (a prompt may carry results the builder merged
/// into it; a continuation has no text or images of its own).
fn loop_start(messages: &[Message]) -> usize {
    messages
        .iter()
        .rposition(|m| {
            m.role != MessageRole::Assistant
                && (m.tool_results.is_empty()
                    || !m.content.trim().is_empty()
                    || !m.images.is_empty())
        })
        .map_or(0, |last_prompt| last_prompt + 1)
}

/// Whether an assistant message of the in-flight tool loop used a tool and has
/// no thinking to replay.
fn loop_lacks_thinking(
    messages: &[Message],
    start: usize,
    replays: &[Option<Vec<ReplayBlock<'_>>>],
) -> bool {
    messages.iter().enumerate().skip(start).any(|(index, msg)| {
        msg.role == MessageRole::Assistant
            && !msg.tool_uses.is_empty()
            && replays.get(index).is_none_or(Option::is_none)
    })
}

// ─── SSE Response Event Types ───────────────────────────────────────────────

/// Top-level SSE event parsed from the `data:` field.
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub enum AnthropicEvent {
    #[serde(rename = "message_start")]
    MessageStart { message: MessageStartPayload },
    #[serde(rename = "content_block_start")]
    ContentBlockStart {
        index: usize,
        content_block: ContentBlockInfo,
    },
    #[serde(rename = "content_block_delta")]
    ContentBlockDelta { index: usize, delta: DeltaType },
    #[serde(rename = "content_block_stop")]
    ContentBlockStop { index: usize },
    #[serde(rename = "message_delta")]
    MessageDelta {
        delta: MessageDeltaPayload,
        usage: Option<OutputUsage>,
    },
    #[serde(rename = "message_stop")]
    MessageStop {},
    #[serde(rename = "ping")]
    Ping {},
    #[serde(rename = "error")]
    Error { error: ErrorPayload },
}

#[derive(Debug, Deserialize)]
pub struct MessageStartPayload {
    pub usage: Option<InputUsage>,
}

#[derive(Debug, Deserialize)]
pub struct InputUsage {
    /// Required if a message_start usage object is present, including zero.
    pub input_tokens: u32,
    #[serde(default)]
    pub cache_creation_input_tokens: Option<u32>,
    #[serde(default)]
    pub cache_read_input_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct OutputUsage {
    /// Required if a message_delta usage object is present. The provisional
    /// output count in message_start is deliberately not used here.
    pub output_tokens: u32,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
#[allow(dead_code)] // Fields used via serde deserialization + pattern matching
pub enum ContentBlockInfo {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse { id: String, name: String },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        #[serde(default)]
        signature: Option<String>,
    },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking { data: String },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
#[allow(clippy::enum_variant_names)] // Variants mirror Anthropic API naming
#[allow(dead_code)] // Fields used via serde deserialization + pattern matching
pub enum DeltaType {
    #[serde(rename = "text_delta")]
    TextDelta { text: String },
    #[serde(rename = "input_json_delta")]
    InputJsonDelta { partial_json: String },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta { thinking: String },
    #[serde(rename = "signature_delta")]
    SignatureDelta { signature: String },
}

#[derive(Debug, Deserialize)]
pub struct MessageDeltaPayload {
    #[serde(default)]
    pub stop_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ErrorPayload {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::ToolResultMessage;

    #[test]
    fn test_anthropic_request_from_messages_basic() {
        let messages = vec![Message {
            role: MessageRole::User,
            content: "hello".into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }];
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "claude-sonnet-4-6".into(),
            max_tokens: 8192,
            system_prompt: "You are helpful.".into(),
            temperature: None,
            tools: vec![],
        };

        let req = AnthropicRequest::from((messages.as_slice(), &options));

        assert_eq!(req.model, "claude-sonnet-4-6");
        assert_eq!(req.max_tokens, 8192);
        assert!(
            matches!(&req.system, Some(AnthropicSystem::Text(text)) if text == "You are helpful.")
        );
        assert!(req.stream);
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].role, "user");

        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["messages"][0]["content"][0]["type"], "text");
        assert_eq!(json["messages"][0]["content"][0]["text"], "hello");
        assert!(json.get("temperature").is_none());
    }

    #[test]
    fn test_anthropic_request_empty_system_prompt_omitted() {
        let messages = vec![Message {
            role: MessageRole::User,
            content: "hi".into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }];
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "claude-sonnet-4-6".into(),
            max_tokens: 1024,
            system_prompt: String::new(),
            temperature: Some(0.7),
            tools: vec![],
        };

        let req = AnthropicRequest::from((messages.as_slice(), &options));
        assert!(req.system.is_none());
        assert_eq!(req.temperature, Some(0.7));

        let json = serde_json::to_value(&req).unwrap();
        assert!(json.get("system").is_none());
        let temp = json["temperature"].as_f64().unwrap();
        assert!((temp - 0.7).abs() < 0.01);
    }

    #[test]
    fn test_anthropic_request_with_tool_results() {
        let messages = vec![Message {
            role: MessageRole::User,
            content: String::new(),
            images: vec![],
            tool_results: vec![ToolResultMessage {
                tool_use_id: "tool_abc".into(),
                content: "file contents here".into(),
                is_error: false,
                images: vec![],
            }],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }];
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "claude-sonnet-4-6".into(),
            max_tokens: 8192,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        };

        let req = AnthropicRequest::from((messages.as_slice(), &options));
        let json = serde_json::to_value(&req).unwrap();

        assert_eq!(json["messages"][0]["content"][0]["type"], "tool_result");
        assert_eq!(json["messages"][0]["content"][0]["tool_use_id"], "tool_abc");
    }

    #[test]
    fn test_anthropic_event_deserialization_text_delta() {
        let json = r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#;
        let event: AnthropicEvent = serde_json::from_str(json).unwrap();
        match event {
            AnthropicEvent::ContentBlockDelta {
                index,
                delta: DeltaType::TextDelta { text },
            } => {
                assert_eq!(index, 0);
                assert_eq!(text, "Hello");
            }
            _ => panic!("Expected ContentBlockDelta with TextDelta"),
        }
    }

    #[test]
    fn test_anthropic_event_deserialization_message_delta() {
        let json = r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":42}}"#;
        let event: AnthropicEvent = serde_json::from_str(json).unwrap();
        match event {
            AnthropicEvent::MessageDelta { delta, usage } => {
                assert_eq!(delta.stop_reason.as_deref(), Some("end_turn"));
                assert_eq!(usage.unwrap().output_tokens, 42);
            }
            _ => panic!("Expected MessageDelta"),
        }
    }

    #[test]
    fn anthropic_partial_or_invalid_counted_usage_does_not_decode() {
        for data in [
            r#"{"type":"message_start","message":{"usage":{"output_tokens":0}}}"#,
            r#"{"type":"message_start","message":{"usage":{"input_tokens":0,"cache_read_input_tokens":-1}}}"#,
            r#"{"type":"message_delta","delta":{},"usage":{}}"#,
            r#"{"type":"message_delta","delta":{},"usage":{"output_tokens":4294967296}}"#,
        ] {
            assert!(
                serde_json::from_str::<AnthropicEvent>(data).is_err(),
                "{data}"
            );
        }
    }

    #[test]
    fn test_anthropic_event_deserialization_error() {
        let json = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
        let event: AnthropicEvent = serde_json::from_str(json).unwrap();
        match event {
            AnthropicEvent::Error { error } => {
                assert_eq!(error.error_type, "overloaded_error");
                assert_eq!(error.message, "Overloaded");
            }
            _ => panic!("Expected Error"),
        }
    }

    #[test]
    fn test_empty_content_message_is_filtered_out() {
        // Regression test: empty content messages must not produce empty text blocks
        // (Anthropic API rejects "text content blocks must be non-empty")
        let messages = vec![
            Message {
                role: MessageRole::User,
                content: "hello".into(),
                images: vec![],
                tool_results: vec![],
                tool_uses: vec![],
                context_prefix: None,
                reasoning_content: None,
                provider_replay: vec![],
            },
            Message {
                role: MessageRole::Assistant,
                content: String::new(), // Empty content, no tool_uses
                images: vec![],
                tool_results: vec![],
                tool_uses: vec![],
                context_prefix: None,
                reasoning_content: None,
                provider_replay: vec![],
            },
        ];
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "claude-sonnet-4-6".into(),
            max_tokens: 8192,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        };

        let req = AnthropicRequest::from((messages.as_slice(), &options));

        // Empty assistant message should be filtered out
        assert_eq!(
            req.messages.len(),
            1,
            "Empty message should be filtered out"
        );
        assert_eq!(req.messages[0].role, "user");

        // Verify no empty text blocks exist anywhere in the request
        let json = serde_json::to_value(&req).unwrap();
        for msg in json["messages"].as_array().unwrap() {
            for block in msg["content"].as_array().unwrap() {
                if block["type"] == "text" {
                    assert!(
                        !block["text"].as_str().unwrap().is_empty(),
                        "Found empty text block — this would cause HTTP 400"
                    );
                }
            }
        }
    }

    #[test]
    fn test_assistant_tool_use_blocks_serialized() {
        // Regression test: assistant messages with tool_use blocks must include them
        // for the Anthropic API to match tool_results in the next user message
        use crate::domain::models::ToolUseMessage;

        let messages = vec![
            Message {
                role: MessageRole::User,
                content: "read file.txt".into(),
                images: vec![],
                tool_results: vec![],
                tool_uses: vec![],
                context_prefix: None,
                reasoning_content: None,
                provider_replay: vec![],
            },
            Message {
                role: MessageRole::Assistant,
                content: "I'll read that file.".into(),
                images: vec![],
                tool_results: vec![],
                tool_uses: vec![ToolUseMessage {
                    id: "toolu_123".into(),
                    name: "Read".into(),
                    input: serde_json::json!({"file_path": "file.txt"}),
                }],
                context_prefix: None,
                reasoning_content: None,
                provider_replay: vec![],
            },
            Message {
                role: MessageRole::User,
                content: String::new(),
                images: vec![],
                tool_results: vec![ToolResultMessage {
                    tool_use_id: "toolu_123".into(),
                    content: "file contents here".into(),
                    is_error: false,
                    images: vec![],
                }],
                tool_uses: vec![],
                context_prefix: None,
                reasoning_content: None,
                provider_replay: vec![],
            },
        ];
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "claude-sonnet-4-6".into(),
            max_tokens: 8192,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        };

        let req = AnthropicRequest::from((messages.as_slice(), &options));
        let json = serde_json::to_value(&req).unwrap();

        // Assistant message should have both text and tool_use blocks
        let assistant_content = &json["messages"][1]["content"];
        assert_eq!(assistant_content[0]["type"], "text");
        assert_eq!(assistant_content[0]["text"], "I'll read that file.");
        assert_eq!(assistant_content[1]["type"], "tool_use");
        assert_eq!(assistant_content[1]["id"], "toolu_123");
        assert_eq!(assistant_content[1]["name"], "Read");

        // Tool result user message should have tool_result block
        let tool_result_content = &json["messages"][2]["content"];
        assert_eq!(tool_result_content[0]["type"], "tool_result");
        assert_eq!(tool_result_content[0]["tool_use_id"], "toolu_123");
    }

    // ── Image content block tests (Story 3-4, Task 10) ─────────────────

    #[test]
    fn test_image_content_serialization() {
        // 10.4: Verify correct JSON structure matching Anthropic API spec
        use crate::domain::models::ImageAttachment;

        let messages = vec![Message {
            role: MessageRole::User,
            content: "What is in this image?".into(),
            images: vec![ImageAttachment {
                media_type: "image/png".into(),
                data: "iVBORw0KGgo=".into(),
            }],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }];
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "claude-sonnet-4-6".into(),
            max_tokens: 8192,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        };

        let req = AnthropicRequest::from((messages.as_slice(), &options));
        let json = serde_json::to_value(&req).unwrap();

        let content = &json["messages"][0]["content"];
        // Image block should be first, text second
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["source"]["type"], "base64");
        assert_eq!(content[0]["source"]["media_type"], "image/png");
        assert_eq!(content[0]["source"]["data"], "iVBORw0KGgo=");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "What is in this image?");
    }

    #[test]
    fn test_image_content_ordering() {
        // 10.5: Images come after tool_results but before text in content array
        use crate::domain::models::ImageAttachment;

        let messages = vec![Message {
            role: MessageRole::User,
            content: "Describe this".into(),
            images: vec![
                ImageAttachment {
                    media_type: "image/jpeg".into(),
                    data: "base64data1".into(),
                },
                ImageAttachment {
                    media_type: "image/png".into(),
                    data: "base64data2".into(),
                },
            ],
            tool_results: vec![ToolResultMessage {
                tool_use_id: "tool_1".into(),
                content: "result here".into(),
                is_error: false,
                images: vec![],
            }],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }];
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "claude-sonnet-4-6".into(),
            max_tokens: 8192,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        };

        let req = AnthropicRequest::from((messages.as_slice(), &options));
        let json = serde_json::to_value(&req).unwrap();

        let content = &json["messages"][0]["content"];
        // Order: tool_result → image → image → text
        assert_eq!(content[0]["type"], "tool_result");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["media_type"], "image/jpeg");
        assert_eq!(content[2]["type"], "image");
        assert_eq!(content[2]["source"]["media_type"], "image/png");
        assert_eq!(content[3]["type"], "text");
    }

    #[test]
    fn test_message_without_images_unchanged() {
        // Regression: Messages without images should still work exactly as before
        let messages = vec![Message {
            role: MessageRole::User,
            content: "hello".into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }];
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "claude-sonnet-4-6".into(),
            max_tokens: 8192,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        };

        let req = AnthropicRequest::from((messages.as_slice(), &options));
        let json = serde_json::to_value(&req).unwrap();

        let content = &json["messages"][0]["content"];
        assert_eq!(content.as_array().unwrap().len(), 1);
        assert_eq!(content[0]["type"], "text");
    }
}

/// Story 22.0b AC5: the request body Anthropic gets for a thinking turn, on the
/// marked-span and fallback history paths. The Messages request has no field
/// for plain thinking: neither path may put it in a text block.
#[cfg(test)]
mod thinking_goldens {
    use super::*;
    use crate::domain::services::thinking_fixture::{self, ANSWER_1, ANSWER_2, THINK_1, THINK_2};
    use serde_json::json;

    fn body(messages: &[Message]) -> serde_json::Value {
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "claude-sonnet-4.6".into(),
            max_tokens: 1024,
            system_prompt: "system".into(),
            temperature: None,
            tools: vec![],
        };
        serde_json::to_value(AnthropicRequest::from((messages, &options))).unwrap()
    }

    fn no_thinking(body: &serde_json::Value) {
        let text = body.to_string();
        assert!(!text.contains(THINK_1) && !text.contains(THINK_2), "{text}");
    }

    #[test]
    fn marked_path_body() {
        let body = body(&thinking_fixture::marked());
        no_thinking(&body);
        assert_eq!(
            body["messages"],
            json!([
                {"role":"user","content":[{"type":"text","text":"go"}]},
                {"role":"assistant","content":[
                    {"type":"text","text":ANSWER_1},
                    {"type":"tool_use","id":"A","name":"read","input":{"p":1}}
                ]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"A","content":"result-a"}]},
                {"role":"assistant","content":[{"type":"text","text":ANSWER_2}]}
            ])
        );
    }

    #[test]
    fn fallback_path_body() {
        let body = body(&thinking_fixture::fallback());
        no_thinking(&body);
        assert_eq!(
            body["messages"],
            json!([
                {"role":"user","content":[{"type":"text","text":"go"}]},
                {"role":"assistant","content":[
                    {"type":"text","text":format!("{ANSWER_1}{ANSWER_2}")},
                    {"type":"tool_use","id":"A","name":"read","input":{"p":1}}
                ]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"A","content":"result-a"}]}
            ])
        );
    }
}

/// Story 22.3: signed thinking, offline. Fixture streams → captured replay items
/// → the next request's body, byte for byte; no provider is called.
#[cfg(test)]
mod thinking_replay {
    use super::*;
    use crate::adapters::anthropic::sse::SseFrame;
    use crate::adapters::anthropic::stream::{ReplayOwner, StreamTransformer};
    use crate::adapters::reasoning_catalog::ThinkingTraits;
    use crate::domain::models::reasoning::{Effort, Reasoning, ThinkingMechanism};
    use crate::domain::models::{
        ProviderReplayItem, StreamChunk, ToolResultMessage, ToolUseMessage,
    };
    use serde_json::{Value, json};

    const MODEL: &str = "claude-sonnet-4-6";
    const SCOPE: &str = "scope-a";
    const SYSTEM: &str = "You are helpful.";
    /// Signature text with characters a lossy path would change.
    const SIGNATURE: &str = "EqQBCgIYAhIM+/==\u{00e9} trailing ";
    const THOUGHT: &str = "  Let me check the weather.\n\ttwo lines, trailing space ";

    const ADAPTIVE: ThinkingTraits = ThinkingTraits::UNKNOWN;
    const MANUAL: ThinkingTraits = ThinkingTraits {
        mode: ThinkingMechanism::Manual,
        effort_param: false,
        rejects_sampling: false,
    };

    fn options(reasoning: Reasoning) -> CompletionOptions {
        CompletionOptions {
            reasoning,
            session_id: None,
            model: MODEL.into(),
            max_tokens: 32_000,
            system_prompt: SYSTEM.into(),
            temperature: Some(0.5),
            tools: vec![],
        }
    }

    fn frame(data: Value) -> SseFrame {
        SseFrame {
            event: data["type"].as_str().unwrap().into(),
            data: data.to_string(),
        }
    }

    /// The fixture response of an assistant turn that thinks, then calls a tool.
    fn response(thinking_first: bool) -> Vec<SseFrame> {
        let mut frames = vec![frame(
            json!({"type":"message_start","message":{"usage":{"input_tokens":3}}}),
        )];
        let mut index = 0;
        let thinking = |frames: &mut Vec<SseFrame>, index: usize| {
            frames.push(frame(json!({"type":"content_block_start","index":index,
                "content_block":{"type":"thinking","thinking":""}})));
            let (a, b) = THOUGHT.split_at(10);
            for part in [a, b] {
                frames.push(frame(json!({"type":"content_block_delta","index":index,
                    "delta":{"type":"thinking_delta","thinking":part}})));
            }
            let (s1, s2) = SIGNATURE.split_at(7);
            for part in [s1, s2] {
                frames.push(frame(json!({"type":"content_block_delta","index":index,
                    "delta":{"type":"signature_delta","signature":part}})));
            }
            frames.push(frame(json!({"type":"content_block_stop","index":index})));
        };
        let tool = |frames: &mut Vec<SseFrame>, index: usize| {
            frames.push(frame(json!({"type":"content_block_start","index":index,
                "content_block":{"type":"tool_use","id":"toolu_1","name":"weather"}})));
            frames.push(frame(json!({"type":"content_block_delta","index":index,
                "delta":{"type":"input_json_delta","partial_json":"{\"city\":\"Seoul\"}"}})));
            frames.push(frame(json!({"type":"content_block_stop","index":index})));
        };
        if thinking_first {
            thinking(&mut frames, index);
            index += 1;
            // A safety-redacted block follows, preserved verbatim too.
            frames.push(frame(json!({"type":"content_block_start","index":index,
                "content_block":{"type":"redacted_thinking","data":"EmwKAhgB/opaque=="}})));
            frames.push(frame(json!({"type":"content_block_stop","index":index})));
            index += 1;
            tool(&mut frames, index);
        } else {
            tool(&mut frames, index);
            thinking(&mut frames, index + 1);
        }
        frames.push(frame(json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}})));
        frames.push(frame(json!({"type":"message_stop"})));
        frames
    }

    /// What the first request of the loop (just the user prompt) binds its response to.
    fn owner(scope: &str) -> ReplayOwner {
        owner_after(&loop_messages(vec![])[..1], scope)
    }

    /// What a request of exactly `sent` binds its response to.
    fn owner_after(sent: &[Message], scope: &str) -> ReplayOwner {
        let opts = options(Reasoning::Effort(Effort::High));
        let built = AnthropicRequest::build(
            sent,
            &opts,
            Some(ThinkingContext {
                traits: ADAPTIVE,
                scope,
                profile: None,
            }),
        );
        ReplayOwner {
            model: MODEL.into(),
            scope: scope.into(),
            prefix: built.prefix.expect("thinking is on"),
        }
    }

    fn replay_of(
        frames: &[SseFrame],
        owner: ReplayOwner,
    ) -> (Vec<ProviderReplayItem>, Vec<StreamChunk>) {
        let mut transformer = StreamTransformer::new().capturing(owner);
        let chunks: Vec<StreamChunk> = frames
            .iter()
            .flat_map(|f| transformer.transform(f))
            .collect();
        let items = chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::ProviderReplay { item } => Some(item.clone()),
                _ => None,
            })
            .collect();
        (items, chunks)
    }

    /// user → assistant (tool_use + its replay) → user (tool_result).
    fn loop_messages(items: Vec<ProviderReplayItem>) -> Vec<Message> {
        let blank = |role| Message {
            role,
            content: String::new(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        };
        vec![
            Message {
                content: "Weather in Seoul?".into(),
                ..blank(MessageRole::User)
            },
            Message {
                tool_uses: vec![ToolUseMessage {
                    id: "toolu_1".into(),
                    name: "weather".into(),
                    input: json!({"city":"Seoul"}),
                }],
                provider_replay: items,
                ..blank(MessageRole::Assistant)
            },
            Message {
                tool_results: vec![ToolResultMessage {
                    tool_use_id: "toolu_1".into(),
                    content: "sunny".into(),
                    is_error: false,
                    images: vec![],
                }],
                ..blank(MessageRole::User)
            },
        ]
    }

    fn body(
        messages: &[Message],
        options: &CompletionOptions,
        traits: ThinkingTraits,
        scope: &str,
    ) -> (Value, bool) {
        let built = AnthropicRequest::build(
            messages,
            options,
            Some(ThinkingContext {
                traits,
                scope,
                profile: None,
            }),
        );
        (serde_json::to_value(&built.request).unwrap(), built.skipped)
    }

    fn thinking_block() -> Value {
        json!({"type":"thinking","thinking":THOUGHT,"signature":SIGNATURE})
    }

    #[test]
    fn story22_3_k1_capture_keeps_blocks_in_stream_order_byte_intact() {
        let (items, chunks) = replay_of(&response(true), owner(SCOPE));
        assert_eq!(items.len(), 2);
        let payload = |i: usize| items[i].payload.as_ref().clone();
        assert_eq!(payload(0)["anthropicBlock"], thinking_block());
        assert_eq!(
            payload(1)["anthropicBlock"],
            json!({"type":"redacted_thinking","data":"EmwKAhgB/opaque=="})
        );
        for item in &items {
            assert_eq!(
                (item.provider.as_str(), item.model.as_str()),
                ("anthropic", MODEL)
            );
            assert_eq!(item.scope.as_deref(), Some(SCOPE));
        }
        // Released with the completed message, before its terminal.
        let last = chunks.len() - 1;
        assert!(matches!(chunks[last], StreamChunk::TurnComplete { .. }));
        assert!(matches!(
            chunks[last - 1],
            StreamChunk::ProviderReplay { .. }
        ));
        // The readable thinking still streams; the signature never does.
        let shown: String = chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::Thinking { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(shown, THOUGHT);
        assert!(!format!("{chunks:?}").contains("EqQBCgIY"));
    }

    #[test]
    fn story22_3_k1_a_response_that_cannot_be_kept_intact_stores_nothing() {
        // Interleaved: thinking after a tool_use cannot lead its message.
        assert!(replay_of(&response(false), owner(SCOPE)).0.is_empty());
        // No terminal event (stream cut): nothing is stored.
        let mut cut = response(true);
        cut.truncate(cut.len() - 2);
        assert!(replay_of(&cut, owner(SCOPE)).0.is_empty());
        // A signature-less block is not replayable state.
        let mut unsigned = response(true);
        unsigned.retain(|f| !f.data.contains("signature_delta"));
        assert!(replay_of(&unsigned, owner(SCOPE)).0.is_empty());
        // Without a capture owner (effort unset) nothing is captured at all.
        let mut plain = StreamTransformer::new();
        let chunks: Vec<StreamChunk> = response(true)
            .iter()
            .flat_map(|f| plain.transform(f))
            .collect();
        assert!(
            !chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::ProviderReplay { .. }))
        );
    }

    #[test]
    fn story22_3_k2_a_tool_loop_replays_the_signed_blocks_ahead_of_tool_use_for_both_modes() {
        let (items, _) = replay_of(&response(true), owner(SCOPE));
        for (traits, thinking) in [
            (ADAPTIVE, json!({"type":"adaptive"})),
            (MANUAL, json!({"type":"enabled","budget_tokens":16384})),
        ] {
            let messages = loop_messages(items.clone());
            let (body, skipped) = body(
                &messages,
                &options(Reasoning::Effort(Effort::High)),
                traits,
                SCOPE,
            );
            assert!(!skipped);
            assert_eq!(body["thinking"], thinking);
            let content = &body["messages"][1]["content"];
            assert_eq!(content[0], thinking_block());
            assert_eq!(
                content[1],
                json!({"type":"redacted_thinking","data":"EmwKAhgB/opaque=="})
            );
            assert_eq!(content[2]["type"], "tool_use");
            // Bytes survive the whole serialization, not just the value tree.
            let wire = serde_json::to_string(&body).unwrap();
            assert!(wire.contains(&serde_json::to_string(THOUGHT).unwrap()));
            assert!(wire.contains(&serde_json::to_string(SIGNATURE).unwrap()));
        }
    }

    #[test]
    fn story22_3_k2_a_changed_scope_model_or_prefix_drops_the_blocks_and_the_request_says_so() {
        let (items, _) = replay_of(&response(true), owner(SCOPE));
        let high = options(Reasoning::Effort(Effort::High));
        let mut other_model = items.clone();
        other_model
            .iter_mut()
            .for_each(|i| i.model = "claude-opus-4-6".into());
        let mut unscoped = items.clone();
        unscoped.iter_mut().for_each(|i| i.scope = None);
        let mut changed_prompt = high.clone();
        changed_prompt.system_prompt = "A different prompt.".into();
        let cases: [(Vec<ProviderReplayItem>, &CompletionOptions, &str); 4] = [
            (items.clone(), &high, "scope-b"),       // another account
            (other_model, &high, SCOPE),             // another model of the same deployment
            (unscoped, &high, SCOPE),                // written before scoping
            (items.clone(), &changed_prompt, SCOPE), // prefix no longer matches
        ];
        for (stored, options, scope) in cases {
            let messages = loop_messages(stored);
            let (body, skipped) = body(&messages, options, ADAPTIVE, scope);
            // The blocks are gone, never demoted to text, and the loop that
            // would 400 without them runs without thinking instead.
            let wire = body.to_string();
            assert!(!wire.contains("signature") && !wire.contains("redacted_thinking"));
            assert!(!wire.contains("Let me check"));
            assert!(body.get("thinking").is_none() && body.get("output_config").is_none());
            assert!(skipped);
            assert_eq!(body["messages"][1]["content"].as_array().unwrap().len(), 1);
        }
    }

    #[test]
    fn story22_3_k2_a_malformed_stored_block_drops_the_whole_message() {
        let (mut items, _) = replay_of(&response(true), owner(SCOPE));
        // The second block loses its data: replaying only the first would be a
        // sequence the vendor never signed.
        items[1] = ProviderReplayItem {
            payload: std::sync::Arc::new(json!({"anthropicBlock":{"type":"redacted_thinking"},
                "prefix": items[1].payload["prefix"]})),
            ..items[1].clone()
        };
        let (body, skipped) = body(
            &loop_messages(items),
            &options(Reasoning::Effort(Effort::High)),
            ADAPTIVE,
            SCOPE,
        );
        assert!(skipped && !body.to_string().contains("signature"));
    }

    #[test]
    fn story22_3_k2_thinking_never_reaches_a_request_that_does_not_think_or_a_foreign_provider() {
        let (mut items, _) = replay_of(&response(true), owner(SCOPE));
        // Effort unset: the plain request, no replay, whatever is stored.
        let messages = loop_messages(items.clone());
        let plain = serde_json::to_value(AnthropicRequest::from((
            messages.as_slice(),
            &options(Reasoning::ModelDefault),
        )))
        .unwrap();
        assert!(!plain.to_string().contains("signature"));
        assert!(plain.get("thinking").is_none());
        // Off: disabled, and the stored blocks stay home.
        let (off, skipped) = body(&messages, &options(Reasoning::Off), ADAPTIVE, SCOPE);
        assert_eq!(off["thinking"], json!({"type":"disabled"}));
        assert!(!skipped && !off.to_string().contains("signature"));
        // Another provider's items are not ours: not replayed, not judged.
        items
            .iter_mut()
            .for_each(|i| i.provider = "gemini-cli".into());
        let (foreign, _) = body(
            &loop_messages(items),
            &options(Reasoning::Effort(Effort::High)),
            ADAPTIVE,
            SCOPE,
        );
        assert!(!foreign.to_string().contains("signature"));
    }

    #[test]
    fn story22_3_k2_an_earlier_turn_without_thinking_does_not_block_a_thinking_request() {
        // The tool loop is the one after the last real prompt; a tool call from
        // before it (no stored thinking) needs none.
        let mut history = loop_messages(vec![]);
        history.push(loop_messages(vec![]).remove(0)); // the next real prompt
        let (items, _) = replay_of(&response(true), owner_after(&history, SCOPE));
        history.extend(loop_messages(items).drain(1..));
        let (body, skipped) = body(
            &history,
            &options(Reasoning::Effort(Effort::High)),
            ADAPTIVE,
            SCOPE,
        );
        assert!(!skipped);
        assert_eq!(body["thinking"], json!({"type":"adaptive"}));
        assert_eq!(body["messages"][4]["content"][0], thinking_block());
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
    }

    #[test]
    fn story22_3_k4_the_request_carries_the_mapping_and_unset_stays_byte_identical() {
        let messages = loop_messages(vec![]);
        let plain = serde_json::to_vec(&AnthropicRequest::from((
            &messages[..1],
            &options(Reasoning::ModelDefault),
        )))
        .unwrap();
        // With a context and no effort the bytes are the plain request's.
        let ctx = |traits| {
            Some(ThinkingContext {
                traits,
                scope: SCOPE,
                profile: None,
            })
        };
        let built = AnthropicRequest::build(
            &messages[..1],
            &options(Reasoning::ModelDefault),
            ctx(ADAPTIVE),
        );
        assert_eq!(serde_json::to_vec(&built.request).unwrap(), plain);
        assert!(!built.skipped && built.prefix.is_none());
        let (adaptive, _) = body(
            &messages[..1],
            &options(Reasoning::Effort(Effort::Minimal)),
            ADAPTIVE,
            SCOPE,
        );
        assert_eq!(adaptive["thinking"], json!({"type":"adaptive"}));
        assert_eq!(adaptive["output_config"], json!({"effort":"low"}));
        let (manual, _) = body(
            &messages[..1],
            &options(Reasoning::Effort(Effort::Low)),
            MANUAL,
            SCOPE,
        );
        assert_eq!(
            manual["thinking"],
            json!({"type":"enabled","budget_tokens":4096})
        );
        assert!(manual.get("output_config").is_none());
    }

    #[test]
    fn story22_3_k5_sampling_is_omitted_when_thinking_is_on_or_the_model_rejects_it() {
        let messages = loop_messages(vec![]);
        let temp = |reasoning, traits| {
            body(&messages[..1], &options(reasoning), traits, SCOPE)
                .0
                .get("temperature")
                .cloned()
        };
        assert_eq!(temp(Reasoning::Effort(Effort::High), ADAPTIVE), None);
        assert_eq!(temp(Reasoning::Effort(Effort::High), MANUAL), None);
        // Off: not thinking, a model that takes sampling keeps it.
        assert_eq!(temp(Reasoning::Off, ADAPTIVE), Some(json!(0.5)));
        let rejecting = ThinkingTraits {
            rejects_sampling: true,
            ..ADAPTIVE
        };
        assert_eq!(temp(Reasoning::Off, rejecting), None);
        // No effort at all: untouched (the plain request).
        let plain = AnthropicRequest::from((&messages[..1], &options(Reasoning::ModelDefault)));
        assert_eq!(plain.temperature, Some(0.5));
    }

    #[test]
    fn story22_3_k7_no_cache_breakpoint_sits_on_thinking() {
        let (items, _) = replay_of(&response(true), owner(SCOPE));
        let (body, _) = body(
            &loop_messages(items),
            &options(Reasoning::Effort(Effort::High)),
            ADAPTIVE,
            SCOPE,
        );
        for block in body["messages"][1]["content"].as_array().unwrap() {
            if block["type"] == "thinking" || block["type"] == "redacted_thinking" {
                assert!(block.get("cache_control").is_none());
            }
        }
        assert!(!body["messages"].to_string().contains("cache_control"));
    }

    #[test]
    fn story22_3_k2_rewritten_history_drops_the_replay_of_everything_after_it() {
        let mut messages = loop_messages(vec![]);
        let (items, _) = replay_of(&response(true), owner(SCOPE));
        messages[1].provider_replay = items;
        let high = options(Reasoning::Effort(Effort::High));
        let (intact, skipped) = body(&messages, &high, ADAPTIVE, SCOPE);
        assert!(!skipped && intact["messages"][1]["content"][0] == thinking_block());
        // Compaction rewrote the prompt that preceded the response: the blocks
        // were signed under the old prefix and are not sent under the new one.
        let mut compacted = messages.clone();
        compacted[0].content = "Summary of earlier work.".into();
        let (body, skipped) = body(&compacted, &high, ADAPTIVE, SCOPE);
        assert!(skipped && !body.to_string().contains("signature"));
        // So does a different effective request profile (e.g. a new Claude Code version).
        let built = AnthropicRequest::build(
            &messages,
            &high,
            Some(ThinkingContext {
                traits: ADAPTIVE,
                scope: SCOPE,
                profile: Some("9.9.9"),
            }),
        );
        assert!(built.skipped);
    }

    #[test]
    fn story22_3_k2_a_prompt_that_carries_results_starts_a_new_loop_and_a_continuation_does_not() {
        // An old unsigned tool call, then a real prompt carrying merged results.
        let mut history = loop_messages(vec![]);
        history[2].content = "Now the weather in Busan?".into();
        let high = options(Reasoning::Effort(Effort::High));
        let (first, skipped) = body(&history, &high, ADAPTIVE, SCOPE);
        // The earlier unsigned call belongs to a finished loop: thinking stays on.
        assert!(!skipped);
        assert_eq!(first["thinking"], json!({"type":"adaptive"}));
        // The same shape as a results-only continuation is the same loop.
        history[2].content = String::new();
        let (body, skipped) = body(&history, &high, ADAPTIVE, SCOPE);
        assert!(skipped && body.get("thinking").is_none());
    }
}
