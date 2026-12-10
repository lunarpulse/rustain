//! OpenAI-compatible API wire-format types.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::domain::models::Reasoning;

use super::profile::{ChatCompat, ChatImages, ChatReasoning};
use crate::domain::models::{CompletionOptions, Message, MessageRole, ToolDefinition};

/// omp `NON_VISION_IMAGE_PLACEHOLDER`, sent once per message in place of its images.
const NON_VISION_IMAGE_PLACEHOLDER: &str = "[image omitted: model does not support vision]";

// ─── Request Types ──────────────────────────────────────────────────────────

/// Declaration order is wire order.
#[derive(Debug, Serialize)]
pub struct OpenAiRequest {
    pub model: String,
    pub messages: Vec<OpenAiMessage>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<OpenAiToolDef>,
    /// Request token-usage statistics in the stream. Per the OpenAI streaming
    /// spec, usage data is NOT sent unless `stream_options.include_usage` is
    /// `true`. Providers that don't recognize the key ignore it (JSON tolerant
    /// deserialization) — worst case is `None` usage, same as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u32>,
    /// OpenAI dialect (Story 22.1a): the tier, or `none` for `Off`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<&'static str>,
    /// OpenRouter dialect: `{"effort": "<tier>"}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningEffortBody>,
    /// DeepSeek, Z.ai and Moonshot (disable): `{"type": "enabled"|"disabled"}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingToggle>,
    /// DashScope: whether the model thinks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enable_thinking: Option<bool>,
}

/// The `thinking` request object of the toggle dialects.
#[derive(Debug, Serialize)]
pub struct ThinkingToggle {
    #[serde(rename = "type")]
    pub kind: &'static str,
}

/// What a Chat dialect puts on the wire for one effort (Story 22.4). Every field
/// is a fixed word chosen here, never text from a provider or a stored value.
#[derive(Debug, Default, PartialEq, Eq)]
struct EffortWire {
    /// Top-level `reasoning_effort`.
    effort: Option<&'static str>,
    /// OpenRouter's `reasoning.effort`.
    object: Option<&'static str>,
    thinking: Option<&'static str>,
    enable_thinking: Option<bool>,
}

/// DeepSeek and Moonshot take `low`/`high`/`max`; the vendor maps the other tiers
/// the same way (minimal/low → low, medium/high/xhigh → high, max → max).
fn low_high_max(effort: crate::domain::models::Effort) -> &'static str {
    use crate::domain::models::Effort;
    match effort {
        Effort::Minimal | Effort::Low => "low",
        Effort::Medium | Effort::High | Effort::Xhigh => "high",
        Effort::Max => "max",
    }
}

impl EffortWire {
    fn of(dialect: ChatReasoning, reasoning: Reasoning) -> Self {
        let on = "enabled";
        let off = "disabled";
        match (dialect, reasoning) {
            (ChatReasoning::None, _) | (_, Reasoning::ModelDefault) => Self::default(),
            (ChatReasoning::OpenAi, Reasoning::Off) => Self {
                effort: Some("none"),
                ..Self::default()
            },
            (ChatReasoning::OpenAi, Reasoning::Effort(effort)) => Self {
                effort: Some(effort.as_str()),
                ..Self::default()
            },
            (ChatReasoning::OpenRouter, Reasoning::Off) => Self {
                object: Some("none"),
                ..Self::default()
            },
            (ChatReasoning::OpenRouter, Reasoning::Effort(effort)) => Self {
                object: Some(effort.as_str()),
                ..Self::default()
            },
            (ChatReasoning::DeepSeek, Reasoning::Off)
            | (ChatReasoning::Zai, Reasoning::Off)
            | (ChatReasoning::Moonshot, Reasoning::Off) => Self {
                thinking: Some(off),
                ..Self::default()
            },
            (ChatReasoning::DeepSeek, Reasoning::Effort(effort)) => Self {
                effort: Some(low_high_max(effort)),
                thinking: Some(on),
                ..Self::default()
            },
            (ChatReasoning::Zai, Reasoning::Effort(_)) => Self {
                thinking: Some(on),
                ..Self::default()
            },
            (ChatReasoning::Moonshot, Reasoning::Effort(effort)) => Self {
                effort: Some(low_high_max(effort)),
                ..Self::default()
            },
            (ChatReasoning::DashScope, Reasoning::Off) => Self {
                enable_thinking: Some(false),
                ..Self::default()
            },
            (ChatReasoning::DashScope, Reasoning::Effort(_)) => Self {
                enable_thinking: Some(true),
                ..Self::default()
            },
        }
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// OpenRouter's `reasoning` request object.
#[derive(Debug, Serialize)]
pub struct ReasoningEffortBody {
    pub effort: &'static str,
}

/// `stream_options` payload — currently only `include_usage` is defined by the
/// OpenAI spec. Sent as `{"include_usage": true}` when streaming.
#[derive(Debug, Serialize)]
pub struct StreamOptions {
    pub include_usage: bool,
}

#[derive(Debug, Serialize)]
pub struct OpenAiToolDef {
    #[serde(rename = "type")]
    pub tool_type: String,
    pub function: OpenAiFunctionDef,
}

#[derive(Debug, Serialize)]
pub struct OpenAiFunctionDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

impl From<&ToolDefinition> for OpenAiToolDef {
    fn from(td: &ToolDefinition) -> Self {
        Self {
            tool_type: "function".to_string(),
            function: OpenAiFunctionDef {
                name: td.name.clone(),
                description: td.description.clone(),
                parameters: td.input_schema.clone(),
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct OpenAiMessage {
    pub role: String,
    pub content: OpenAiContent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<OpenAiToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// DeepSeek v4 thinking mode: echoed back verbatim on assistant messages.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

/// A message's content: plain text, or typed parts when images are encoded.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum OpenAiContent {
    Text(String),
    Parts(Vec<Value>),
}

impl OpenAiContent {
    /// The plain text; empty for typed parts.
    pub fn text(&self) -> &str {
        match self {
            Self::Text(text) => text,
            Self::Parts(_) => "",
        }
    }
    fn is_empty(&self) -> bool {
        match self {
            Self::Text(text) => text.is_empty(),
            Self::Parts(parts) => parts.is_empty(),
        }
    }
}

impl PartialEq<&str> for OpenAiContent {
    fn eq(&self, other: &&str) -> bool {
        matches!(self, Self::Text(text) if text == other)
    }
}

#[derive(Debug, Serialize)]
pub struct OpenAiToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub call_type: String,
    pub function: OpenAiToolCallFunction,
}

#[derive(Debug, Serialize)]
pub struct OpenAiToolCallFunction {
    pub name: String,
    pub arguments: String,
}

impl From<(&[Message], &CompletionOptions)> for OpenAiRequest {
    fn from((messages, options): (&[Message], &CompletionOptions)) -> Self {
        Self::new(messages, options, &ChatCompat::default())
    }
}

/// One message's text and images under the profile's image encoding.
fn content(msg: &Message, images: ChatImages) -> OpenAiContent {
    let text = match &msg.context_prefix {
        Some(prefix) if !prefix.is_empty() => {
            let mut content = String::with_capacity(prefix.len() + 2 + msg.content.len());
            content.push_str(prefix);
            content.push_str("\n\n");
            content.push_str(&msg.content);
            content
        }
        _ => msg.content.clone(),
    };
    if msg.images.is_empty() {
        return OpenAiContent::Text(text);
    }
    match images {
        ChatImages::Legacy => {
            let mut text = text;
            for img in &msg.images {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&format!("[Image: {}]", img.media_type));
            }
            OpenAiContent::Text(text)
        }
        ChatImages::Parts => {
            let mut parts = Vec::with_capacity(1 + msg.images.len());
            if !text.is_empty() {
                parts.push(json!({"type":"text","text":text}));
            }
            for img in &msg.images {
                parts.push(json!({"type":"image_url","image_url":{"url":format!("data:{};base64,{}", img.media_type, img.data)}}));
            }
            OpenAiContent::Parts(parts)
        }
        ChatImages::Omitted => {
            let mut parts = Vec::with_capacity(2);
            if !text.is_empty() {
                parts.push(json!({"type":"text","text":text}));
            }
            parts.push(json!({"type":"text","text":NON_VISION_IMAGE_PLACEHOLDER}));
            OpenAiContent::Parts(parts)
        }
    }
}

impl OpenAiRequest {
    pub fn new(messages: &[Message], options: &CompletionOptions, compat: &ChatCompat) -> Self {
        let mut openai_messages: Vec<OpenAiMessage> = Vec::new();
        // The turn's system prompt leads the conversation.
        if !options.system_prompt.trim().is_empty() {
            openai_messages.push(OpenAiMessage {
                role: "system".to_string(),
                content: OpenAiContent::Text(options.system_prompt.clone()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
            });
        }

        // Story 22.0b: plain thinking is echoed only where the Chat dialect
        // requires it (DeepSeek-family thinking mode with tools: every prior
        // assistant turn). Everywhere else it never reaches the request.
        let echo_reasoning = compat.echo_reasoning_content
            && (!options.tools.is_empty() || messages.iter().any(|m| !m.tool_uses.is_empty()));
        // Only a message that carries a reasoning-origin marker (the adapter matched
        // it to this request's provider, model and scope) is echoed.
        let echoes = |msg: &Message| {
            echo_reasoning && msg.provider_replay.iter().any(|i| i.is_reasoning_origin())
        };
        for msg in messages {
            let role = match msg.role {
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::System => "system",
            };

            // Build text content (text + images only; tool results are
            // emitted as separate role:"tool" messages per the OpenAI spec).
            // Typed image parts are a user-message encoding.
            let images = if msg.role == MessageRole::User {
                compat.images
            } else {
                ChatImages::Legacy
            };
            let content = content(msg, images);

            let has_tool_results = !msg.tool_results.is_empty();
            let has_text = !content.is_empty();
            let has_tool_uses = !msg.tool_uses.is_empty();

            if has_tool_results {
                // Emit role:"tool" messages FIRST (before any role-carrying
                // text message) so they immediately follow the assistant
                // message with tool_calls. The OpenAI API requires that
                // every assistant message with tool_calls is IMMEDIATELY
                // followed by role:"tool" messages with matching tool_call_id.
                for tr in &msg.tool_results {
                    let tool_content = if tr.is_error {
                        format!("Error: {}", tr.content)
                    } else {
                        tr.content.clone()
                    };
                    openai_messages.push(OpenAiMessage {
                        role: "tool".to_string(),
                        content: OpenAiContent::Text(tool_content),
                        tool_calls: None,
                        tool_call_id: Some(tr.tool_use_id.clone()),
                        reasoning_content: None,
                    });
                }

                // Then emit the role-carrying text message (if any text or tool_uses)
                if has_text || has_tool_uses {
                    let tool_calls = if has_tool_uses {
                        Some(
                            msg.tool_uses
                                .iter()
                                .map(|tu| OpenAiToolCall {
                                    id: tu.id.clone(),
                                    call_type: "function".to_string(),
                                    function: OpenAiToolCallFunction {
                                        name: tu.name.clone(),
                                        arguments: tu.input.to_string(),
                                    },
                                })
                                .collect(),
                        )
                    } else {
                        None
                    };
                    openai_messages.push(OpenAiMessage {
                        role: role.to_string(),
                        content,
                        tool_calls,
                        tool_call_id: None,
                        reasoning_content: msg.reasoning_content.clone().filter(|_| echoes(msg)),
                    });
                }
            } else {
                // No tool results: single message as before
                if content.is_empty() && !has_tool_uses {
                    continue;
                }
                let tool_calls = if has_tool_uses {
                    Some(
                        msg.tool_uses
                            .iter()
                            .map(|tu| OpenAiToolCall {
                                id: tu.id.clone(),
                                call_type: "function".to_string(),
                                function: OpenAiToolCallFunction {
                                    name: tu.name.clone(),
                                    arguments: tu.input.to_string(),
                                },
                            })
                            .collect(),
                    )
                } else {
                    None
                };
                openai_messages.push(OpenAiMessage {
                    role: role.to_string(),
                    content,
                    tool_calls,
                    tool_call_id: None,
                    reasoning_content: msg.reasoning_content.clone().filter(|_| echoes(msg)),
                });
            }
        }

        if compat.anthropic_cache_control {
            anthropic_cache_breakpoint(&mut openai_messages);
        }

        let tools: Vec<OpenAiToolDef> = options.tools.iter().map(OpenAiToolDef::from).collect();

        // What the dialect carries for the effort; `ModelDefault` sends nothing and an
        // effort tier replaces `temperature`.
        let wire = EffortWire::of(compat.reasoning, options.reasoning);
        let drops_temperature =
            matches!(options.reasoning, Reasoning::Effort(_)) && !wire.is_empty();

        OpenAiRequest {
            model: options.model.clone(),
            messages: openai_messages,
            stream: true,
            store: compat.store_false.then_some(false),
            temperature: options.temperature.filter(|_| !drops_temperature),
            tools,
            // Always ask for usage stats when streaming. Providers that don't
            // support `stream_options` ignore the key (no error); supported
            // providers (OpenAI, DeepSeek, OpenRouter) return usage on the
            // final SSE chunk. See case file: openai-usage-calculation.
            stream_options: Some(StreamOptions {
                include_usage: true,
            }),
            max_completion_tokens: compat.max_completion_tokens,
            reasoning_effort: wire.effort,
            reasoning: wire.object.map(|effort| ReasoningEffortBody { effort }),
            thinking: wire.thinking.map(|kind| ThinkingToggle { kind }),
            enable_thinking: wire.enable_thinking,
        }
    }
}

/// omp `maybeAddAnthropicCacheControl`: walking back from the last message, the
/// first user or assistant message with a non-blank text part gets an ephemeral
/// breakpoint on its last such part; plain text becomes one text part.
fn anthropic_cache_breakpoint(messages: &mut [OpenAiMessage]) {
    let breakpoint = || json!({"type": "ephemeral"});
    for msg in messages.iter_mut().rev() {
        if msg.role != "user" && msg.role != "assistant" {
            continue;
        }
        match &mut msg.content {
            OpenAiContent::Text(text) => {
                if text.trim().is_empty() {
                    continue;
                }
                let text = std::mem::take(text);
                msg.content = OpenAiContent::Parts(vec![
                    json!({"type": "text", "text": text, "cache_control": breakpoint()}),
                ]);
                return;
            }
            OpenAiContent::Parts(parts) => {
                let last = parts.iter_mut().rev().find(|part| {
                    part["type"] == "text"
                        && part["text"].as_str().is_some_and(|t| !t.trim().is_empty())
                });
                if let Some(part) = last {
                    part["cache_control"] = breakpoint();
                    return;
                }
            }
        }
    }
}

// ─── SSE Response Event Types ───────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub struct OpenAiStreamEvent {
    #[allow(dead_code)]
    pub id: Option<String>,
    #[allow(dead_code)]
    #[serde(default)]
    pub object: Option<String>,
    #[allow(dead_code)]
    pub created: Option<u64>,
    #[allow(dead_code)]
    pub model: Option<String>,
    pub choices: Vec<OpenAiChoice>,
    /// Token usage. Only present on the final SSE chunk when the request set
    /// `stream_options.include_usage = true`. `#[serde(default)]` ensures every
    /// non-final chunk (which omits the key) deserializes as `None`.
    #[serde(default)]
    pub usage: Option<OpenAiUsage>,
    /// A provider error beside (or instead of) the chunk; read through serde's
    /// decoded key matching, so an escaped `"err\u006fr"` is found too.
    #[serde(default)]
    pub error: Option<serde_json::Value>,
}

/// Token usage payload sent by OpenAI-compatible providers on the final stream
/// chunk. All sub-fields are permissive (`#[serde(default)]`) for cross-provider
/// compatibility (DeepSeek, Gemini compat shim, OpenRouter passthrough).
#[derive(Debug, Deserialize, Default)]
pub struct OpenAiUsage {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    /// Redundant sum (prompt + completion). Not all providers populate it
    /// correctly — never read; totals are derived in the ledger/cost layer.
    #[serde(default)]
    pub total_tokens: Option<u32>,
    #[serde(default)]
    pub prompt_tokens_details: Option<OpenAiPromptTokensDetails>,
    #[serde(default)]
    pub completion_tokens_details: Option<OpenAiCompletionTokensDetails>,
}

/// Breakdown of prompt-side token usage. `cached_tokens` is the part of
/// `prompt_tokens` served from the prompt cache; the stream decoder maps it to
/// `cache_read_input_tokens` and subtracts it from the input count.
#[derive(Debug, Deserialize, Default)]
pub struct OpenAiPromptTokensDetails {
    #[serde(default)]
    pub cached_tokens: Option<u32>,
}

/// Breakdown of completion-side token usage. `reasoning_tokens` carries the
/// o1/o3/DeepSeek-R1 reasoning effort and is mapped into `UsageInfo`.
#[derive(Debug, Deserialize, Default)]
pub struct OpenAiCompletionTokensDetails {
    #[serde(default)]
    pub reasoning_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct OpenAiChoice {
    pub index: usize,
    pub delta: OpenAiDelta,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct OpenAiDelta {
    pub role: Option<String>,
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<OpenAiDeltaToolCall>>,
    /// DeepSeek v4 thinking mode: reasoning/thinking content in deltas.
    #[serde(default)]
    pub reasoning_content: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct OpenAiDeltaToolCall {
    pub index: usize,
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub call_type: Option<String>,
    pub function: Option<OpenAiDeltaFunction>,
}

#[derive(Debug, Deserialize)]
pub struct OpenAiDeltaFunction {
    pub name: Option<String>,
    pub arguments: Option<String>,
}

// ─── Models List Response Types (Story 7.6 AC3) ────────────────────────────

/// Wire format for OpenAI-compatible `/v1/models` endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsListResponse {
    pub data: Vec<ModelsListItem>,
}

/// Individual model entry from `/v1/models`.
/// Permissive — only `id` is required; other fields are provider-specific.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsListItem {
    pub id: String,
    /// Friendly display name (OpenRouter populates this; most providers do not).
    pub name: Option<String>,
    /// Context window length in tokens (OpenRouter).
    pub context_length: Option<u32>,
    /// Supported parameter names, e.g. `["tools", "top_p"]` (OpenRouter).
    pub supported_parameters: Option<Vec<String>>,
    /// Object type literal, e.g. `"model"` (OpenAI).
    pub object: Option<String>,
    /// Input modalities (OpenRouter).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<ModelsArchitecture>,
    /// OpenRouter's reasoning metadata (`supported_efforts`, `default_effort`,
    /// `mandatory`); kept raw so an unexpected shape never fails the roster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<serde_json::Value>,
}

/// OpenRouter's `architecture` object: the modern `input_modalities` list, or
/// the older `modality` string such as `"text+image->text"`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelsArchitecture {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modality: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::ToolResultMessage;

    #[test]
    fn story19_19_review_context_prefix_reaches_openai_user_message_and_preserves_tool_order() {
        let messages = [
            Message {
                role: MessageRole::Assistant,
                content: String::new(),
                images: vec![],
                tool_results: vec![],
                tool_uses: vec![crate::domain::models::ToolUseMessage {
                    id: "call-1".into(),
                    name: "lookup".into(),
                    input: serde_json::json!({}),
                }],
                context_prefix: None,
                reasoning_content: None,
                provider_replay: vec![],
            },
            Message {
                role: MessageRole::User,
                content: "ordinary prompt".into(),
                images: vec![],
                tool_results: vec![ToolResultMessage {
                    tool_use_id: "call-1".into(),
                    content: "result".into(),
                    is_error: false,
                    images: vec![],
                }],
                tool_uses: vec![],
                context_prefix: Some("[selected-recipient-item]".into()),
                reasoning_content: None,
                provider_replay: vec![],
            },
        ];
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "model".into(),
            max_tokens: 64,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        };
        let json = serde_json::to_value(OpenAiRequest::from((&messages[..], &options))).unwrap();
        let wire_messages = json["messages"].as_array().unwrap();
        assert_eq!(wire_messages.len(), 3);
        assert_eq!(wire_messages[0]["role"], "assistant");
        assert_eq!(wire_messages[1]["role"], "tool");
        assert_eq!(wire_messages[2]["role"], "user");
        let text = wire_messages[2]["content"].as_str().unwrap();
        assert!(text.contains("[selected-recipient-item]"));
        assert!(text.ends_with("\n\nordinary prompt"));
    }

    fn message(role: MessageRole, content: &str) -> Message {
        Message {
            role,
            content: content.into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }
    }

    fn options() -> CompletionOptions {
        CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "anthropic/claude-sonnet-4.6".into(),
            max_tokens: 8_192,
            system_prompt: "system".into(),
            temperature: None,
            tools: vec![],
        }
    }

    fn image() -> crate::domain::models::ImageAttachment {
        crate::domain::models::ImageAttachment {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        }
    }

    #[test]
    fn omitted_images_become_one_placeholder_text_part() {
        let mut user = message(MessageRole::User, "look");
        user.images = vec![image(), image()];
        let compat = ChatCompat {
            images: ChatImages::Omitted,
            ..ChatCompat::default()
        };
        let json = serde_json::to_value(OpenAiRequest::new(&[user], &options(), &compat)).unwrap();
        assert_eq!(
            json["messages"][1]["content"],
            serde_json::json!([
                {"type":"text","text":"look"},
                {"type":"text","text":"[image omitted: model does not support vision]"}
            ])
        );
    }

    #[test]
    fn the_default_compat_is_the_historical_body() {
        assert_eq!(
            ChatCompat::default(),
            ChatCompat {
                store_false: false,
                max_completion_tokens: None,
                images: ChatImages::Legacy,
                anthropic_cache_control: false,
                reasoning: ChatReasoning::None,
                echo_reasoning_content: false,
            }
        );
        let mut user = message(MessageRole::User, "look");
        user.images = vec![image()];
        let json = serde_json::to_value(OpenAiRequest::new(
            &[user, message(MessageRole::Assistant, "ok")],
            &options(),
            &ChatCompat::default(),
        ))
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "model": "anthropic/claude-sonnet-4.6",
                "messages": [
                    {"role":"system","content":"system"},
                    {"role":"user","content":"look\n[Image: image/png]"},
                    {"role":"assistant","content":"ok"}
                ],
                "stream": true,
                "stream_options": {"include_usage": true}
            })
        );
    }

    #[test]
    fn the_cache_breakpoint_lands_on_the_last_user_or_assistant_text() {
        let compat = ChatCompat {
            anthropic_cache_control: true,
            ..ChatCompat::default()
        };
        let breakpoint = serde_json::json!({"type": "ephemeral"});
        // A tool-call-only assistant turn is skipped; the user turn before it
        // gets the breakpoint, as one text part.
        let mut call = message(MessageRole::Assistant, "");
        call.tool_uses = vec![crate::domain::models::ToolUseMessage {
            id: "c1".into(),
            name: "read".into(),
            input: serde_json::json!({}),
        }];
        let json = serde_json::to_value(OpenAiRequest::new(
            &[
                message(MessageRole::User, "first"),
                message(MessageRole::User, "second"),
                call,
            ],
            &options(),
            &compat,
        ))
        .unwrap();
        let messages = json["messages"].as_array().unwrap();
        assert_eq!(messages[0]["content"], "system");
        assert_eq!(messages[1]["content"], "first");
        assert_eq!(
            messages[2]["content"],
            serde_json::json!([{"type":"text","text":"second","cache_control":breakpoint}])
        );
        assert_eq!(messages[3]["content"], "");
        // Typed parts: the last non-blank text part of the last eligible message.
        let mut user = message(MessageRole::User, "with image");
        user.images = vec![image()];
        let compat = ChatCompat {
            images: ChatImages::Omitted,
            anthropic_cache_control: true,
            ..ChatCompat::default()
        };
        let json = serde_json::to_value(OpenAiRequest::new(&[user], &options(), &compat)).unwrap();
        let parts = json["messages"][1]["content"].as_array().unwrap();
        assert!(parts[0].get("cache_control").is_none());
        assert_eq!(parts[1]["cache_control"], breakpoint);
        // Off by default: no message changes shape.
        let json = serde_json::to_value(OpenAiRequest::new(
            &[message(MessageRole::User, "plain")],
            &options(),
            &ChatCompat::default(),
        ))
        .unwrap();
        assert_eq!(json["messages"][1]["content"], "plain");
    }
}

/// Story 22.0b AC3/AC5: the Chat body for a thinking turn, on the marked-span
/// and fallback history paths, with and without the DeepSeek-family echo.
#[cfg(test)]
mod thinking_goldens {
    use super::*;
    use crate::domain::services::thinking_fixture::{self, ANSWER_1, ANSWER_2, THINK_1, THINK_2};
    use serde_json::json;

    fn options() -> CompletionOptions {
        CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "deepseek-v4-pro".into(),
            max_tokens: 1024,
            system_prompt: "system".into(),
            temperature: None,
            tools: vec![],
        }
    }

    fn body(messages: &[Message], echo: bool) -> serde_json::Value {
        let compat = ChatCompat {
            echo_reasoning_content: echo,
            ..ChatCompat::default()
        };
        serde_json::to_value(OpenAiRequest::new(messages, &options(), &compat)).unwrap()
    }

    fn message(role: MessageRole, content: &str) -> Message {
        Message {
            role,
            content: content.into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }
    }

    fn call() -> serde_json::Value {
        json!([{"id":"A","type":"function","function":{"name":"read","arguments":"{\"p\":1}"}}])
    }

    #[test]
    fn by_default_no_path_sends_plain_thinking() {
        for messages in [thinking_fixture::marked(), thinking_fixture::fallback()] {
            let text = body(&messages, false).to_string();
            assert!(
                !text.contains(THINK_1)
                    && !text.contains(THINK_2)
                    && !text.contains("reasoning_content"),
                "{text}"
            );
        }
    }

    #[test]
    fn deepseek_family_marked_path_echoes_each_response_its_own_thinking() {
        assert_eq!(
            body(&thinking_fixture::marked(), true)["messages"],
            json!([
                {"role":"system","content":"system"},
                {"role":"user","content":"go"},
                {"role":"assistant","content":ANSWER_1,"tool_calls":call(),"reasoning_content":THINK_1},
                {"role":"tool","content":"result-a","tool_call_id":"A"},
                {"role":"assistant","content":ANSWER_2,"reasoning_content":THINK_2}
            ])
        );
    }

    #[test]
    fn deepseek_family_fallback_path_echoes_the_carrier_and_keeps_content_clean() {
        assert_eq!(
            body(&thinking_fixture::fallback(), true)["messages"],
            json!([
                {"role":"system","content":"system"},
                {"role":"user","content":"go"},
                {"role":"assistant","content":format!("{ANSWER_1}{ANSWER_2}"),"tool_calls":call(),"reasoning_content":format!("{THINK_1}{THINK_2}")},
                {"role":"tool","content":"result-a","tool_call_id":"A"}
            ])
        );
    }

    #[test]
    fn a_foreign_unrecorded_or_unstamped_producer_is_never_echoed() {
        // A model NAME admits nothing: `deepseek-r1` on a local endpoint stamped no origin.
        for model in [
            "claude-sonnet-4.6",
            "gpt-6.1-sol",
            "",
            "deepseek-r1",
            "deepseek-v4-pro",
        ] {
            for messages in [
                thinking_fixture::marked_by(model),
                thinking_fixture::fallback_by(model),
            ] {
                let text = body(&messages, true).to_string();
                assert!(
                    !text.contains("reasoning_content")
                        && !text.contains(THINK_1)
                        && !text.contains(THINK_2),
                    "{model:?}: {text}"
                );
            }
        }
    }

    #[test]
    fn the_echo_needs_tools_in_play() {
        // A plain exchange (no tools offered, none in history): nothing to echo.
        let mut answer = message(MessageRole::Assistant, "hi");
        answer.reasoning_content = Some(THINK_1.into());
        let text = body(&[message(MessageRole::User, "q"), answer], true).to_string();
        assert!(
            !text.contains("reasoning_content") && !text.contains(THINK_1),
            "{text}"
        );
    }
}

#[cfg(test)]
mod story22_1a_chat_wire {
    use super::*;
    use crate::domain::models::Effort;

    fn user() -> Message {
        Message {
            role: MessageRole::User,
            content: "hi".into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }
    }

    fn body(reasoning: Reasoning, dialect: ChatReasoning, temperature: Option<f32>) -> Value {
        let options = CompletionOptions {
            reasoning,
            session_id: None,
            model: "m".into(),
            max_tokens: 1024,
            system_prompt: String::new(),
            temperature,
            tools: vec![],
        };
        let compat = ChatCompat {
            reasoning: dialect,
            ..ChatCompat::default()
        };
        serde_json::to_value(OpenAiRequest::new(&[user()], &options, &compat)).unwrap()
    }

    #[test]
    fn k4_default_is_byte_identical_whatever_the_dialect() {
        let plain = serde_json::to_string(&body(
            Reasoning::ModelDefault,
            ChatReasoning::None,
            Some(0.3),
        ))
        .unwrap();
        for dialect in [
            ChatReasoning::OpenAi,
            ChatReasoning::OpenRouter,
            ChatReasoning::DeepSeek,
            ChatReasoning::Zai,
            ChatReasoning::DashScope,
            ChatReasoning::Moonshot,
        ] {
            let got = body(Reasoning::ModelDefault, dialect, Some(0.3));
            assert_eq!(serde_json::to_string(&got).unwrap(), plain, "{dialect:?}");
            assert_eq!(got["temperature"], 0.3_f32);
        }
    }

    #[test]
    fn k4_openai_enum_off_none_and_a_tier_without_temperature() {
        let off = body(Reasoning::Off, ChatReasoning::OpenAi, Some(0.3));
        assert_eq!(off["reasoning_effort"], "none");
        // `none` accepts sampling, so it stays.
        assert_eq!(off["temperature"], 0.3_f32);
        let high = body(
            Reasoning::Effort(Effort::High),
            ChatReasoning::OpenAi,
            Some(0.3),
        );
        assert_eq!(high["reasoning_effort"], "high");
        assert!(high.get("temperature").is_none(), "{high}");
        assert!(high.get("reasoning").is_none());
    }

    #[test]
    fn k4_openrouter_sends_the_object_and_never_the_enum() {
        let high = body(
            Reasoning::Effort(Effort::Xhigh),
            ChatReasoning::OpenRouter,
            Some(0.3),
        );
        assert_eq!(high["reasoning"], json!({"effort": "xhigh"}));
        assert!(high.get("reasoning_effort").is_none());
        assert!(high.get("temperature").is_none());
        let off = body(Reasoning::Off, ChatReasoning::OpenRouter, None);
        assert_eq!(off["reasoning"], json!({"effort": "none"}));
    }

    #[test]
    fn k4_an_endpoint_without_a_dialect_sends_nothing_and_keeps_temperature() {
        let got = body(
            Reasoning::Effort(Effort::High),
            ChatReasoning::None,
            Some(0.3),
        );
        assert!(got.get("reasoning_effort").is_none() && got.get("reasoning").is_none());
        assert_eq!(got["temperature"], 0.3_f32);
    }

    // ── Story 22.4: the named dialects (request goldens) ───────────────────

    /// What a dialect adds to the request beside the plain body.
    fn added(reasoning: Reasoning, dialect: ChatReasoning) -> serde_json::Map<String, Value> {
        let plain = body(Reasoning::ModelDefault, ChatReasoning::None, None);
        let got = body(reasoning, dialect, None);
        got.as_object()
            .unwrap()
            .iter()
            .filter(|(k, v)| plain.get(k.as_str()) != Some(*v))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn golden(pairs: Value) -> serde_json::Map<String, Value> {
        pairs.as_object().unwrap().clone()
    }

    #[test]
    fn story22_4_deepseek_sends_the_thinking_toggle_and_the_documented_levels() {
        let ds = ChatReasoning::DeepSeek;
        assert_eq!(
            added(Reasoning::Off, ds),
            golden(json!({"thinking": {"type": "disabled"}}))
        );
        // minimal/low → low; medium/high/xhigh → high; max → max (the vendor's own mapping).
        for (effort, wire) in [
            (Effort::Minimal, "low"),
            (Effort::Low, "low"),
            (Effort::Medium, "high"),
            (Effort::High, "high"),
            (Effort::Xhigh, "high"),
            (Effort::Max, "max"),
        ] {
            assert_eq!(
                added(Reasoning::Effort(effort), ds),
                golden(json!({"thinking": {"type": "enabled"}, "reasoning_effort": wire})),
                "{effort}"
            );
        }
        // Thinking mode ignores sampling: a tier drops it; `off` keeps it.
        let tier = body(Reasoning::Effort(Effort::High), ds, Some(0.3));
        assert!(tier.get("temperature").is_none());
        assert_eq!(body(Reasoning::Off, ds, Some(0.3))["temperature"], 0.3_f32);
    }

    #[test]
    fn story22_4_zai_and_dashscope_are_toggles_without_tiers() {
        for effort in Effort::ALL {
            assert_eq!(
                added(Reasoning::Effort(effort), ChatReasoning::Zai),
                golden(json!({"thinking": {"type": "enabled"}})),
                "{effort}"
            );
            assert_eq!(
                added(Reasoning::Effort(effort), ChatReasoning::DashScope),
                golden(json!({"enable_thinking": true})),
                "{effort}"
            );
        }
        assert_eq!(
            added(Reasoning::Off, ChatReasoning::Zai),
            golden(json!({"thinking": {"type": "disabled"}}))
        );
        assert_eq!(
            added(Reasoning::Off, ChatReasoning::DashScope),
            golden(json!({"enable_thinking": false}))
        );
    }

    #[test]
    fn story22_4_moonshot_takes_a_level_and_disables_through_the_thinking_object() {
        let moon = ChatReasoning::Moonshot;
        assert_eq!(
            added(Reasoning::Effort(Effort::Medium), moon),
            golden(json!({"reasoning_effort": "high"}))
        );
        assert_eq!(
            added(Reasoning::Effort(Effort::Max), moon),
            golden(json!({"reasoning_effort": "max"}))
        );
        assert_eq!(
            added(Reasoning::Off, moon),
            golden(json!({"thinking": {"type": "disabled"}}))
        );
    }

    #[test]
    fn story22_4_no_dialect_leaks_another_dialects_field() {
        let fields = [
            "reasoning_effort",
            "reasoning",
            "thinking",
            "enable_thinking",
        ];
        let own = [
            (ChatReasoning::OpenAi, vec!["reasoning_effort"]),
            (ChatReasoning::OpenRouter, vec!["reasoning"]),
            (
                ChatReasoning::DeepSeek,
                vec!["reasoning_effort", "thinking"],
            ),
            (ChatReasoning::Zai, vec!["thinking"]),
            (ChatReasoning::DashScope, vec!["enable_thinking"]),
            (
                ChatReasoning::Moonshot,
                vec!["reasoning_effort", "thinking"],
            ),
        ];
        for (dialect, allowed) in own {
            for reasoning in [Reasoning::Off, Reasoning::Effort(Effort::High)] {
                let got = body(reasoning, dialect, None);
                for field in fields {
                    assert!(
                        allowed.contains(&field) || got.get(field).is_none(),
                        "{dialect:?} {reasoning:?} carries {field}"
                    );
                }
            }
        }
    }

    #[test]
    fn story22_4_an_operator_named_dialect_maps_one_to_one() {
        use crate::domain::models::EffortDialect;
        for (named, dialect) in [
            (EffortDialect::OpenAi, ChatReasoning::OpenAi),
            (EffortDialect::DeepSeek, ChatReasoning::DeepSeek),
            (EffortDialect::Zai, ChatReasoning::Zai),
            (EffortDialect::DashScope, ChatReasoning::DashScope),
            (EffortDialect::Moonshot, ChatReasoning::Moonshot),
        ] {
            assert_eq!(ChatReasoning::named(named), dialect);
        }
    }
}
