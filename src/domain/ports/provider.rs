#![allow(dead_code)]
use async_trait::async_trait;
use futures::stream::BoxStream;

use crate::domain::errors::ProviderError;
use crate::domain::models::provider::{ModelDescriptor, ProviderDescriptor};
use crate::domain::models::{CompletionOptions, Message, StreamChunk};

/// Outcome of a non-billable connectivity probe (Story 13.2 AC8).
/// Proves auth + reachability only — NOT that streaming/messages works.
#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    /// Round-trip latency of the probe request.
    pub latency: std::time::Duration,
}

/// Single port for LLM streaming completions.
///
/// Every provider (Anthropic, OpenAI, Ollama, ...) implements this trait.
/// Adding a new provider requires one trait implementation — no changes to
/// domain or other adapters (OCP). The `ProviderRouter` in Story 7.1b also
/// implements this trait, delegating to the active provider (ISP / decorator).
///
/// # Extension guide
///
/// To add a new provider:
/// 1. Implement `StreamingProvider` in `src/adapters/<name>/mod.rs`.
/// 2. Register the adapter in `src/main.rs`'s `ProviderRegistry`.
/// 3. Add provider config under `[provider.<name>]` in `rustain.toml`.
/// 4. No changes to `AgentCore`, `event_loop`, or domain models needed.
///
/// # v0.5+ methods
///
/// `health_check()`, `list_models()`, `provider_descriptor()` are populated
/// for Anthropic, OpenAI — all providers since S7.1a.
#[async_trait]
pub trait StreamingProvider: Send + Sync {
    /// Stream a single completion. Infrastructure orchestrates multi-turn tool loops.
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<BoxStream<'static, StreamChunk>, ProviderError>;

    /// Abort the current streaming completion.
    async fn abort(&self) -> Result<(), ProviderError>;

    /// Provider identifier (e.g., "anthropic", "openai", "ollama").
    fn provider_id(&self) -> String;

    /// A routing provider's concrete delegate: the one registered under
    /// `provider_id`, or the currently active one for `None`. Only the router
    /// answers; a plain provider has no delegates. Story 23.6: a switched
    /// request is pinned to its destination's own handle (and so its own
    /// credential and origin) instead of being sent through the active selection.
    fn delegate(
        &self,
        _provider_id: Option<&str>,
    ) -> Option<std::sync::Arc<dyn StreamingProvider>> {
        None
    }

    /// Whether this adapter reports, for the exact serialized request, that no
    /// byte left the host, that it may have been delivered, and that the provider
    /// accepted it (Story 26.3). Only then may a peer conversation item ride a
    /// request: no other signal earns `admitted`.
    fn supports_request_evidence(&self) -> bool {
        false
    }

    /// Why this provider's request body cannot carry a reasoning effort
    /// (Story 22.1a), or `None` when it can. The turn publishes that adjustment
    /// instead of an effort the request would drop: `NotSelectable` for a backend
    /// not proven to accept one, `NotYetSupported` for a dialect a later story adds.
    fn effort_gate(&self, _model: &str) -> Option<crate::domain::models::reasoning::Adjustment> {
        None
    }

    /// Forget what was learned about `model`'s effort on this provider's current
    /// endpoint and credential (Story 22.4): `true` when a fact was held. A provider
    /// that learns nothing holds nothing.
    fn forget_learned_effort(&self, _model: &str) -> bool {
        false
    }

    /// Return the metadata of all models available through this provider.
    fn list_models(&self) -> Vec<ModelDescriptor>;

    /// Discover sparse metadata: 401/403 means rejected auth, 404/405 unsupported.
    /// The result carries the cache scope (within `scope_context`) of the
    /// credential the completed request actually sent.
    async fn discover_models(
        &self,
        _model_filter: &[String],
        _scope_context: &str,
    ) -> Option<Result<crate::domain::models::provider::DiscoveredModels, ProviderError>> {
        None
    }

    /// Publish a merged catalogue. `[]` is authoritative, not a missing overlay.
    fn set_discovered_models(&self, _models: Vec<ModelDescriptor>) {}

    /// Bind discovery to a static adapter's captured credential, not a later store read.
    fn discovery_credential_fingerprint(&self, _context: &str) -> Option<String> {
        None
    }

    /// Scope of the credential a discovery request would send now, read through
    /// the adapter's own request path; `None` means no usable credential.
    async fn discovery_scope(&self, scope_context: &str) -> Option<String> {
        self.discovery_credential_fingerprint(scope_context)
    }

    /// Canonical context window for a model id every catalogue layer omits.
    fn default_context_window(&self, _model_id: &str) -> Option<u32> {
        None
    }

    /// Lightweight health check. Returns `Ok(())` if the provider API is
    /// reachable, `Err(ProviderError)` on timeout or auth failure.
    /// Must not block for more than 5 seconds.
    async fn health_check(&self) -> Result<(), ProviderError>;

    /// Non-billable connectivity probe (Story 13.2 AC8).
    ///
    /// Uses a free, idempotent endpoint (`GET /v1/models` for Anthropic/OpenAI,
    /// `GET /api/tags` for Ollama) to validate auth + reachability WITHOUT
    /// costing a token or writing to provider logs.
    ///
    /// Returns `Ok(ProbeOutcome)` with latency on success.
    /// - 401/403 → `Err(ProviderError::AuthenticationFailed)`
    /// - Transport/connect/timeout → `Err(ProviderError::Offline(…))`
    /// - 404/405 → `Err(ProviderError::Other(…))` (endpoint unsupported)
    async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError>;

    /// Return a provider-level descriptor for UI display.
    fn provider_descriptor(&self) -> ProviderDescriptor {
        let models = self.list_models();
        let pid = self.provider_id();
        ProviderDescriptor {
            provider_id: pid.clone(),
            healthy: true, // caller updates after health_check
            model_count: models.len(),
            display_name: pid,
        }
    }
}
