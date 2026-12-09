//! Value objects for provider and model metadata.
//!
//! `ModelDescriptor` and `ProviderDescriptor` are domain value objects that drive
//! model routing (Story 7.1c), token-tracking ledger (Story 7.1c), and the UI
//! model-picker (Story 7.2). They carry business knowledge (context window,
//! capabilities, pricing tier) without depending on any adapter or infrastructure
//! crate — see ADR-07-01 (§Multi-Provider Architecture) in the competitive review.

use serde::{Deserialize, Serialize};

use super::reasoning::{ReasoningCapability, ReasoningFact};

/// Capabilities a model advertises.
///
/// Adapters populate this from provider metadata (API docs or config).
/// The registry filters by capability for tool-use vs vision vs thinking routing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ModelCapability {
    /// Model can accept images in the prompt (e.g., Claude, GPT-4o).
    Vision,
    /// Model supports tool/function calling.
    ToolUse,
    /// Model can emit an internal reasoning/thinking block (Claude extended thinking).
    Thinking,
    /// Model supports multiple parallel tool calls in a single turn.
    ParallelToolCalls,
    /// Forward-compatible catch-all for capabilities not yet known at compile time.
    Unknown(String),
}

/// Metadata for a single model exposed by a provider.
///
/// Lives in the `ProviderRegistry` (adapters/provider/) and is queryable from
/// any call-site that needs model characteristics without crossing the port
/// boundary (AC6). Replaces the legacy `ModelInfo` (which is kept for backward
/// compat until 7.1c migrates all consumers).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDescriptor {
    /// Unique model identifier (e.g., `"claude-sonnet-4-20250514"`).
    pub model_id: String,
    /// Human-readable display name (e.g., `"Claude Sonnet 4"`).
    pub display_name: String,
    /// Provider this model belongs to (e.g., `"anthropic"`).
    pub provider_id: String,
    /// Maximum context window in tokens (e.g., `200_000`).
    pub context_window: u32,
    /// Capabilities this model supports.
    pub capabilities: std::collections::HashSet<ModelCapability>,
    /// Optional pricing tier for UI grouping (`"cheap"`, `"flagship"`, `None`).
    pub pricing_tier: Option<String>,
    /// The credential was rejected; requests require signing in again.
    #[serde(default)]
    pub stale: bool,
    /// The id sent on the wire when it differs from `model_id` (a synthetic
    /// long-context sibling served under its base model's id).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_model_id: Option<String>,
    /// What the merged catalogue knows about this model's reasoning; `None` is
    /// `Unknown` (no layer spoke).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningFact>,
}

impl ModelDescriptor {
    /// The capability fact, `Unknown` when no layer spoke.
    pub fn reasoning_capability(&self) -> ReasoningCapability {
        self.reasoning
            .map_or(ReasoningCapability::Unknown, |fact| fact.capability)
    }
}

/// Lightweight descriptor for a registered provider.
///
/// Used by the provider-selector UI and health-check reporting.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderDescriptor {
    /// Unique provider identifier (e.g., `"anthropic"`).
    pub provider_id: String,
    /// Whether the provider passed `health_check()` at startup.
    pub healthy: bool,
    /// Number of models registered by this provider.
    pub model_count: usize,
    /// Human-readable display name (e.g., `"Anthropic"`).
    pub display_name: String,
}

/// Sparse catalogue metadata. Missing fields must not overwrite earlier layers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRecord {
    pub model_id: String,
    pub display_name: Option<String>,
    pub context_window: Option<u32>,
    pub capabilities: Option<std::collections::HashSet<ModelCapability>>,
    pub pricing_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire_model_id: Option<String>,
    /// Sparse: `None` = this layer says nothing about reasoning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningFact>,
}

/// Live discovery bound to the cache scope of the credential its request sent.
#[derive(Debug, Clone)]
pub struct DiscoveredModels {
    pub records: Vec<ModelRecord>,
    pub credential_scope: String,
}

impl From<&ModelDescriptor> for ModelRecord {
    fn from(model: &ModelDescriptor) -> Self {
        Self {
            model_id: model.model_id.clone(),
            display_name: Some(model.display_name.clone()),
            context_window: Some(model.context_window),
            capabilities: Some(model.capabilities.clone()),
            pricing_tier: model.pricing_tier.clone(),
            wire_model_id: model.wire_model_id.clone(),
            reasoning: model.reasoning,
        }
    }
}

/// Latest discovery outcome, independent from transport reachability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryStatus {
    Idle,
    Ok,
    Empty,
    Cached,
    Unavailable,
    Unauthenticated,
}

/// A visible catalogue that cannot be selected until authentication is configured.
#[derive(Debug, Clone)]
pub struct LockedProvider {
    pub provider_id: String,
    pub display_name: String,
    pub sign_in_hint: String,
    pub models: Vec<ModelDescriptor>,
}
