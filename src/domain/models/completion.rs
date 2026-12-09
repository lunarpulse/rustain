#![allow(dead_code)]
use serde::{Deserialize, Serialize};

use super::reasoning::Reasoning;
use super::tools::ToolDefinition;

/// Options for a provider completion request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionOptions {
    /// Stable conversation identity; independent of a UI/runtime session.
    #[serde(default)]
    pub session_id: Option<String>,
    pub model: String,
    pub max_tokens: u32,
    pub system_prompt: String,
    pub temperature: Option<f32>,
    pub tools: Vec<ToolDefinition>,
    /// The effort of this turn, already resolved against the model's capability
    /// (Story 22.1a). `ModelDefault` produces the request bytes of a build without
    /// effort support; older payloads deserialize to it.
    #[serde(default)]
    pub reasoning: Reasoning,
    // v0.5: pub thinking_budget: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_serialized_options_default_to_no_session() {
        let options: CompletionOptions = serde_json::from_value(serde_json::json!({
            "model": "model",
            "maxTokens": 16,
            "systemPrompt": "",
            "temperature": null,
            "tools": []
        }))
        .unwrap();
        assert!(options.session_id.is_none());
        // Story 22.1a K2: a payload from before effort support means "send nothing".
        assert_eq!(options.reasoning, Reasoning::ModelDefault);
        let mut scoped = options;
        scoped.session_id = Some("conversation".into());
        let json = serde_json::to_value(&scoped).unwrap();
        assert_eq!(json["sessionId"], "conversation");
        let restored: CompletionOptions = serde_json::from_value(json).unwrap();
        assert_eq!(restored.session_id.as_deref(), Some("conversation"));
    }

    #[test]
    fn story22_1a_k2_an_effort_survives_a_round_trip() {
        let mut options: CompletionOptions = serde_json::from_value(serde_json::json!({
            "model": "m", "maxTokens": 1, "systemPrompt": "", "temperature": null, "tools": []
        }))
        .unwrap();
        options.reasoning = Reasoning::Effort(super::super::reasoning::Effort::Xhigh);
        let json = serde_json::to_value(&options).unwrap();
        assert_eq!(json["reasoning"], "xhigh");
        let back: CompletionOptions = serde_json::from_value(json).unwrap();
        assert_eq!(back.reasoning, options.reasoning);
    }
}
