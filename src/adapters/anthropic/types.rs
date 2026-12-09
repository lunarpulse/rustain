//! Anthropic API wire-format types (request and response).
//! These types live exclusively in the adapter layer — domain never sees them.

use serde::{Deserialize, Serialize};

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

impl From<(&[Message], &CompletionOptions)> for AnthropicRequest {
    fn from((messages, options): (&[Message], &CompletionOptions)) -> Self {
        let system = if options.system_prompt.is_empty() {
            None
        } else {
            Some(AnthropicSystem::Text(options.system_prompt.clone()))
        };

        let anthropic_messages: Vec<AnthropicMessage> = messages
            .iter()
            .filter_map(|msg| {
                let role = match msg.role {
                    MessageRole::User => "user",
                    MessageRole::Assistant => "assistant",
                    MessageRole::System => "user",
                };

                let mut content = Vec::new();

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
                    content.push(AnthropicContent::Text {
                        text: text_content,
                    });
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
            })
            .collect();

        let tools: Vec<AnthropicToolDef> =
            options.tools.iter().map(AnthropicToolDef::from).collect();

        AnthropicRequest {
            model: options.model.clone(),
            max_tokens: options.max_tokens,
            system,
            messages: anthropic_messages,
            stream: true,
            temperature: options.temperature,
            tools: (!tools.is_empty()).then_some(tools),
            metadata: None,
        }
    }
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
    Thinking { thinking: String },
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
