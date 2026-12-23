//! Agent launch specification — per-call resolution unit.
//!
//! Mirrors the KIMI-cli `AgentLaunchSpec.effective_model` pattern:
//! each sub-agent dispatch carries its own resolved model, tool allow-list,
//! and parent context size (Story 10.7).
//!
//! For the foreground turn (Story 7.1c) only `effective_model` is consumed;
//! the full struct is constructed as forward-compat documentation.

use crate::domain::models::{ModelTier, ToolPolicy, TraceContext};
use serde::{Deserialize, Serialize};

/// Authority profile used when the runner mints this child's token.
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegationProfile {
    /// Ordinary leaf child.
    #[default]
    Child,
    /// Nested coordinator funded for exactly this many grandchildren.
    Coordinator { grandchild_count: usize },
    /// Story 24.5: a leaf whose work is done by an operator-registered external ACP agent
    /// (the profile name), governed through the same grant, reservation and cancellation as
    /// any child. It holds no coordinator authority and never delegates.
    External { profile: String },
}

impl DelegationProfile {
    const fn is_child(&self) -> bool {
        matches!(self, Self::Child)
    }
}

/// Per-call specification for launching an agent or sub-agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentLaunchSpec {
    /// System prompt / instruction text for this call.
    pub prompt: String,
    /// The resolved model name after tier routing.
    pub effective_model: String,
    /// Cost/quality tier for model selection.
    pub tier: ModelTier,
    /// Tool policy for this agent (narrow-only inheritance).
    pub tools_allow: ToolPolicy,
    /// Tokens consumed by the parent conversation context.
    pub parent_ctx_tokens: u32,
    /// Optional sandbox override (narrowing-only per ADR-10-3).
    pub sandbox_override: Option<crate::domain::models::SandboxPolicy>,
    /// Optional W3C Trace Context for distributed tracing.
    pub parent_trace: Option<TraceContext>,
    /// Run this child in an isolated scratch workspace.
    ///
    /// Internal launch type: `false` omits the field to preserve byte-identical
    /// legacy serialization; consumer-facing output-schema rules do not apply.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub isolated: bool,
    /// Token-budget profile. Omitted for ordinary children to preserve legacy
    /// launch serialization byte-for-byte.
    #[serde(default, skip_serializing_if = "DelegationProfile::is_child")]
    pub delegation: DelegationProfile,
    /// Story 19.29: the delegating turn's skill restriction, carried as a
    /// second axis beside `tools_allow` (never merged into it). Omitted when
    /// absent to preserve legacy launch serialization byte-for-byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_skill_restriction: Option<crate::domain::models::SkillToolRestriction>,
    /// Story 23.6: the provider/model targets this child's requests are pinned to
    /// (role mapping or a route keyed by its model). `None` keeps the legacy
    /// dispatch: the spec's model on the active provider. Omitted when absent to
    /// preserve legacy launch serialization byte-for-byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_route: Option<crate::domain::models::failover::ChildRoute>,
    /// Story 23.6: the resolved agent-definition name this child runs under, when
    /// it has one (fork/join spokes). A spoke with an empty `effective_model` is
    /// unpinned and follows this definition's role mapping. Omitted when absent
    /// to preserve legacy launch serialization byte-for-byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_definition: Option<String>,
    /// Story 22.5: the effort this child requests, resolved against ITS OWN model when it runs
    /// (the parent's requested value, or a definition's that asks for no more). `None` is the
    /// provider default. Omitted when absent to preserve legacy launch serialization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<crate::domain::models::reasoning::Reasoning>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(isolated: bool) -> AgentLaunchSpec {
        AgentLaunchSpec {
            prompt: "p".into(),
            effective_model: "m".into(),
            tier: ModelTier::CheapAgentic,
            tools_allow: ToolPolicy::InheritFromParent,
            parent_ctx_tokens: 0,
            sandbox_override: None,
            parent_trace: None,
            isolated,
            delegation: DelegationProfile::Child,
            inherited_skill_restriction: None,
            model_route: None,
            agent_definition: None,
            effort: None,
        }
    }

    #[test]
    fn isolated_false_serializes_byte_identical_without_key() {
        let json = serde_json::to_string(&spec(false)).unwrap();
        assert!(!json.contains("isolated"));
    }

    #[test]
    fn isolated_true_serializes_explicit_key_and_old_payload_defaults_false() {
        let json = serde_json::to_string(&spec(true)).unwrap();
        assert!(json.contains("\"isolated\":true"));

        let old_payload = r#"{
            "prompt":"p",
            "effective_model":"m",
            "tier":"cheap_agentic",
            "tools_allow":{"kind":"inherit_from_parent"},
            "parent_ctx_tokens":0,
            "sandbox_override":null,
            "parent_trace":null
        }"#;
        let decoded: AgentLaunchSpec = serde_json::from_str(old_payload).unwrap();
        assert!(!decoded.isolated);
    }
}
