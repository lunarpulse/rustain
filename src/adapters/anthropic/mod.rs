//! Anthropic API adapter implementing the `StreamingProvider` trait.
//! All Anthropic-specific types and SSE parsing live in this module.
//!
//! Auth recovery and version replay adapted from oh-my-pi.
//!
//! MIT License
//!
//! Copyright (c) 2025 Mario Zechner
//! Copyright (c) 2025-2026 Can Bölük
//! Copyright (c) 2026 Stencil Labs, Inc.
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.

pub mod claude_code;
mod discovery;
#[cfg(feature = "openai")]
mod profiled;
pub mod sse;
pub mod stream;
pub mod thinking;
pub mod types;

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::domain::errors::ProviderError;
use crate::domain::models::{CompletionOptions, Message, StreamChunk};
use crate::domain::ports::StreamingProvider;
use crate::infrastructure::key_resolver::Resolved;

use self::sse::SseLineBuffer;
use self::stream::StreamTransformer;
use self::types::{AnthropicRequest, ThinkingContext};

/// Authentication mode for Anthropic-compatible APIs.
///
/// Direct Anthropic uses `X-Api-Key` header; gateways/proxies (e.g., Z.AI) use `Authorization: Bearer`.
#[derive(Clone)]
pub enum AuthMode {
    /// Standard Anthropic auth: sends `X-Api-Key: {key}` header.
    ApiKey(crate::domain::models::SecretString),
    /// Gateway/proxy auth: sends `Authorization: Bearer {token}` header.
    BearerToken(crate::domain::models::SecretString),
}

/// Fixed credentials are for candidate-key probes; production resolves each request.
pub enum AnthropicCredential {
    Fixed(AuthMode),
    Resolved(crate::infrastructure::key_resolver::CredentialHandle),
}

/// Anthropic API adapter. Implements `StreamingProvider` for streaming completions.
///
/// `Debug` is manually implemented to mask credentials (prevent accidental key leakage).
pub struct AnthropicAdapter {
    client: reqwest::Client,
    credential: AnthropicCredential,
    model: String,
    base_url: String,
    #[allow(dead_code)] // Used by abort() method
    abort_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    discovered_models: arc_swap::ArcSwap<Option<Vec<crate::domain::models::ModelDescriptor>>>,
    /// The tool loop whose "thinking skipped" notice was last shown, so one
    /// loop says it once, not once per request.
    skip_noticed: arc_swap::ArcSwapOption<(Option<String>, usize)>,
    /// A gateway's request policy; `None` keeps the Anthropic and Claude Code rules.
    #[cfg(feature = "openai")]
    request_profile: Option<Arc<dyn crate::adapters::provider::request_profile::RequestProfile>>,
}

impl AnthropicAdapter {
    /// Create a new AnthropicAdapter.
    ///
    /// Returns `ProviderError::Auth` if the credential in `auth_mode` is empty or whitespace-only.
    pub fn new(
        auth_mode: AuthMode,
        model: String,
        base_url: Option<String>,
    ) -> Result<Self, ProviderError> {
        Self::with_credential(AnthropicCredential::Fixed(auth_mode), model, base_url)
    }

    pub fn with_credential(
        credential: AnthropicCredential,
        model: String,
        base_url: Option<String>,
    ) -> Result<Self, ProviderError> {
        if let AnthropicCredential::Fixed(mode) = &credential {
            let secret = match mode {
                AuthMode::ApiKey(s) | AuthMode::BearerToken(s) => s,
            };
            validate_credential(secret.expose_secret())?;
        }

        if let Some(base) = &base_url
            && crate::infrastructure::utils::credential_bearing_url(base)
        {
            return Err(ProviderError::Other(
                "the Anthropic endpoint must be a plain origin URL without credentials, query or fragment"
                    .into(),
            ));
        }
        // A redirect would carry the `x-api-key` header to another origin
        // (reqwest only strips `Authorization`): refuse to follow any (23.6 AC6).
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        Ok(Self {
            client,
            credential,
            model,
            base_url: crate::infrastructure::utils::normalize_base_url(
                &base_url.unwrap_or_else(|| "https://api.anthropic.com".to_string()),
            ),
            abort_handle: Arc::new(Mutex::new(None)),
            discovered_models: arc_swap::ArcSwap::from_pointee(None),
            skip_noticed: arc_swap::ArcSwapOption::empty(),
            #[cfg(feature = "openai")]
            request_profile: None,
        })
    }

    /// A Messages transport whose base URL, bearer, headers, errors and attempts
    /// come from `profile`; Claude Code detection never applies. Health checks
    /// and model discovery belong to the owning gateway adapter, so a profiled
    /// instance answers them locally without a request or a credential read.
    #[cfg(feature = "openai")]
    pub(crate) fn with_profile(
        handle: crate::infrastructure::key_resolver::CredentialHandle,
        model: String,
        profile: Arc<dyn crate::adapters::provider::request_profile::RequestProfile>,
    ) -> Result<Self, ProviderError> {
        let mut adapter = Self::with_credential(
            AnthropicCredential::Resolved(handle),
            model,
            Some("https://api.anthropic.com".into()),
        )?;
        adapter.request_profile = Some(profile);
        Ok(adapter)
    }

    /// Resolve once per logical request; only a rejected stored row can be recovered.
    async fn current_auth(&self) -> Result<(Resolved, claude_code::AuthPlan), ProviderError> {
        use crate::domain::models::{AuthHeaderScheme, AuthSource, ResolvedAuth};
        let (resolved, header) = match &self.credential {
            AnthropicCredential::Fixed(mode) => {
                let (secret, scheme) = match mode {
                    AuthMode::ApiKey(s) => (s, AuthHeaderScheme::ApiKey),
                    AuthMode::BearerToken(s) => (s, AuthHeaderScheme::Bearer),
                };
                (
                    Resolved {
                        source: AuthSource::Runtime,
                        auth: ResolvedAuth::ApiKey(secret.clone()),
                        row: None,
                        identity: None,
                    },
                    Some(scheme),
                )
            }
            AnthropicCredential::Resolved(handle) => (handle.current().await?, handle.auth_header),
        };
        validate_auth(&resolved.auth)?;
        let plan = claude_code::anthropic_auth(&resolved.source, &resolved.auth, header);
        Ok((resolved, plan))
    }

    async fn recover_auth(
        &self,
        resolved: &mut Resolved,
        used: &mut bool,
    ) -> Result<bool, ProviderError> {
        if *used {
            return Ok(false);
        }
        *used = true;
        if let AnthropicCredential::Resolved(handle) = &self.credential
            && let Some(refreshed) = handle.recover(resolved).await?
        {
            validate_auth(&refreshed.auth)?;
            *resolved = refreshed;
            return Ok(true);
        }
        Ok(false)
    }

    fn request_auth(
        &self,
        request: reqwest::RequestBuilder,
        auth: &crate::domain::models::ResolvedAuth,
        plan: &claude_code::AuthPlan,
    ) -> reqwest::RequestBuilder {
        let request = request.header("anthropic-version", "2023-06-01");
        match plan.scheme {
            crate::domain::models::AuthHeaderScheme::ApiKey => {
                request.header("x-api-key", auth.bearer_secret().expose_secret())
            }
            crate::domain::models::AuthHeaderScheme::Bearer => {
                request.bearer_auth(auth.bearer_secret().expose_secret())
            }
        }
    }

    fn profile(
        &self,
        auth: &crate::domain::models::ResolvedAuth,
        plan: &claude_code::AuthPlan,
    ) -> Result<Option<claude_code::Profile>, ProviderError> {
        plan.profile
            .then(|| claude_code::Profile::new(account(auth)))
            .transpose()
    }

    fn official(&self) -> bool {
        crate::infrastructure::provider_factory::oauth_allowed("anthropic", &self.base_url)
    }

    /// The Anthropic base URL and health and discovery routes do not apply to a
    /// gateway's Messages transport.
    fn profiled(&self) -> bool {
        #[cfg(feature = "openai")]
        {
            self.request_profile.is_some()
        }
        #[cfg(not(feature = "openai"))]
        {
            false
        }
    }
}

impl AnthropicAdapter {
    /// How `model` takes thinking: the mechanism in the published catalogue fact
    /// (live, cached or bundled: one source, the one the catalogue was published
    /// with), else the bundled exact-id row, else the current API shape.
    fn thinking_traits_for(
        &self,
        model: &str,
    ) -> crate::adapters::reasoning_catalog::ThinkingTraits {
        use crate::adapters::reasoning_catalog::{ThinkingTraits, anthropic_row};
        use crate::domain::models::reasoning::{ReasoningCapability, ThinkingMechanism};
        let fact = |models: &[crate::domain::models::ModelDescriptor]| {
            models
                .iter()
                .find(|descriptor| descriptor.model_id == model)
                .and_then(|descriptor| descriptor.reasoning)
        };
        let published = match &**self.discovered_models.load() {
            Some(models) => fact(models),
            None => crate::adapters::model_catalog_cache::load_embedded_seed()
                .and_then(|catalog| catalog.providers.get(thinking::PROVIDER_KIND))
                .and_then(|entry| {
                    entry
                        .models
                        .iter()
                        .find(|m| m.descriptor.model_id == model)
                        .and_then(|m| m.descriptor.reasoning)
                }),
        };
        let base = anthropic_row(model).map_or(ThinkingTraits::UNKNOWN, |row| row.0);
        let mode = match published.map(|fact| fact.capability) {
            Some(ReasoningCapability::Reasoning(support)) => support.mechanism,
            _ => None,
        }
        .unwrap_or(base.mode);
        ThinkingTraits {
            mode,
            effort_param: mode == ThinkingMechanism::Adaptive,
            rejects_sampling: base.rejects_sampling,
        }
    }

    /// Whether this loop's skip notice has not been shown yet (and mark it shown).
    fn first_skip_notice(&self, session: Option<&String>, loop_start: usize) -> bool {
        let key = (session.cloned(), loop_start);
        if self.skip_noticed.load().as_deref() == Some(&key) {
            return false;
        }
        self.skip_noticed.store(Some(Arc::new(key)));
        true
    }

    /// Replay scope of the grant a request sends: signed thinking is stored
    /// under it and replays only to it, on this endpoint.
    fn replay_scope(&self, resolved: &Resolved) -> String {
        crate::adapters::model_catalog_cache::replay_scope(
            &format!("{}\0{}", thinking::PROVIDER_KIND, self.base_url),
            resolved,
        )
    }
}

fn account(auth: &crate::domain::models::ResolvedAuth) -> Option<&str> {
    match auth {
        crate::domain::models::ResolvedAuth::OAuth { account_id, .. } => account_id.as_deref(),
        _ => None,
    }
}

fn validate_auth(auth: &crate::domain::models::ResolvedAuth) -> Result<(), ProviderError> {
    validate_credential(auth.bearer_secret().expose_secret())
}

fn validate_credential(value: &str) -> Result<(), ProviderError> {
    if value.trim().is_empty() {
        return Err(ProviderError::AuthenticationFailed);
    }
    if value.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ProviderError::Other("Credential contains control characters (newlines, tabs, etc.) — check your env var or config".into()));
    }
    Ok(())
}

/// The one exposure of a profiled transport's bearer: a sensitive header value.
#[cfg(feature = "openai")]
fn bearer_header(
    secret: &crate::domain::models::SecretString,
) -> Result<reqwest::header::HeaderValue, ProviderError> {
    let value = secret.expose_secret();
    validate_credential(value)?;
    let mut header = reqwest::header::HeaderValue::try_from(format!("Bearer {value}"))
        .map_err(|_| ProviderError::Other("Invalid credential".into()))?;
    header.set_sensitive(true);
    Ok(header)
}

impl fmt::Debug for AnthropicAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let auth_display = match &self.credential {
            AnthropicCredential::Fixed(AuthMode::ApiKey(_)) => "ApiKey(***)",
            AnthropicCredential::Fixed(AuthMode::BearerToken(_)) => "BearerToken(***)",
            AnthropicCredential::Resolved(_) => "Resolved(***)",
        };
        f.debug_struct("AnthropicAdapter")
            .field("auth_mode", &auth_display)
            .field("model", &self.model)
            .field(
                "base_url",
                // Validated at construction: no userinfo, query or fragment.
                &self.base_url,
            )
            .finish()
    }
}

#[async_trait]
impl StreamingProvider for AnthropicAdapter {
    fn supports_request_evidence(&self) -> bool {
        true
    }

    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<futures::stream::BoxStream<'static, StreamChunk>, ProviderError> {
        if messages.is_empty() {
            return Err(ProviderError::Other(
                "Cannot send empty messages list to Anthropic API".to_string(),
            ));
        }

        #[cfg(feature = "openai")]
        if let Some(profile) = &self.request_profile {
            return self.stream_profiled(profile, None, messages, options).await;
        }

        let (mut resolved, plan) = self.current_auth().await?;
        let mut auth_retried = false;
        let mut negotiated = false;
        // Thinking applies only when an effort was resolved (unset keeps the
        // request, and the stored history, exactly as before).
        let traits =
            (!options.reasoning.is_default()).then(|| self.thinking_traits_for(&options.model));
        let (response, skipped, loop_start, prefix, scope, exchange) = loop {
            let auth = &resolved.auth;
            let profile = self.profile(auth, &plan)?;
            let scope = if traits.is_some() {
                self.replay_scope(&resolved)
            } else {
                String::new()
            };
            let built = AnthropicRequest::build(
                &messages,
                &options,
                traits.map(|traits| ThinkingContext {
                    traits,
                    scope: &scope,
                    profile: profile.as_ref().map(|p| p.version.as_str()),
                }),
            );
            let (skipped, loop_start, prefix) = (built.skipped, built.loop_start, built.prefix);
            let mut request_body = built.request;
            if let Some(profile) = &profile {
                profile.apply(&mut request_body, account(auth), self.official())?;
            }
            let url = format!(
                "{}/v1/messages{}",
                self.base_url,
                if plan.profile { "?beta=true" } else { "" }
            );
            let request = self.request_auth(self.client.post(&url), auth, &plan);
            // reqwest appends headers; the profile owns content-type when it applies.
            let request = match &profile {
                Some(profile) => profile.headers(request, !options.tools.is_empty()),
                None => request.header("content-type", "application/json"),
            };
            let mut bytes = serde_json::to_vec(&request_body).map_err(|_| {
                ProviderError::Other("Could not serialize Anthropic request".into())
            })?;
            if plan.profile {
                claude_code::attest(&mut bytes);
            }
            let exchange = crate::adapters::provider::request_evidence::bind_current(&bytes);
            let sent = request.body(bytes).send().await;
            if let Some(exchange) = &exchange {
                exchange.sent(sent.as_ref().map_or_else(
                    crate::adapters::provider::request_evidence::send_may_have_reached,
                    |_| true,
                ));
            }
            let response = sent.map_err(|e| crate::adapters::provider::classify_send_error(&e))?;
            let status = response.status();
            tracing::debug!(status = %status, "Response received from {}", crate::domain::models::RedactedUrl::new(self.base_url.clone()).origin_display());
            if status.is_success() {
                break (response, skipped, loop_start, prefix, scope, exchange);
            }
            if status.as_u16() == 401 && self.recover_auth(&mut resolved, &mut auth_retried).await?
            {
                continue;
            }
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            // Only a profile rejection can name a version to adopt; other 401/429
            // responses keep their immediate mapping without reading the body.
            let body = if profile.is_some() || status.as_u16() != 401 {
                response.text().await.unwrap_or_else(|_| "unknown".into())
            } else {
                String::new()
            };
            if let Some(profile) = &profile
                && claude_code::may_negotiate(
                    status.as_u16(),
                    negotiated,
                    crate::adapters::provider::ambiguous_resend_forbidden() || exchange.is_some(),
                )
                && claude_code::adopt_required(&body, &profile.version)
            {
                negotiated = true;
                continue;
            }
            return match status.as_u16() {
                401 => Err(ProviderError::AuthenticationFailed),
                429 => {
                    if let Some(secs) = retry_after {
                        tracing::debug!("Rate limited, retry-after: {}s", secs);
                    }
                    let hint = retry_after.map(|s| s.saturating_mul(1000));
                    if crate::adapters::provider::temporary_throttle_evidence(&body) {
                        Err(ProviderError::TemporaryThrottle {
                            retry_after_ms: hint,
                        })
                    } else {
                        Err(ProviderError::RateLimited {
                            retry_after_ms: hint,
                        })
                    }
                }
                code if code >= 500 => Err(ProviderError::ServerError {
                    status: code,
                    detail: body,
                }),
                _ => Err(ProviderError::Other(format!("HTTP {}: {}", status, body))),
            };
        };

        // Stream the response bytes through SseLineBuffer -> StreamTransformer
        let byte_stream = response.bytes_stream();
        let mut transformer = StreamTransformer::with_profile(plan.profile).with_evidence(exchange);
        if let Some(prefix) = prefix {
            transformer = transformer.capturing(stream::ReplayOwner {
                model: options.model.clone(),
                scope,
                prefix,
            });
        }

        let stream = futures::stream::unfold(
            (
                byte_stream,
                SseLineBuffer::with_limit(sse::MAX_FRAME_BYTES),
                transformer,
                std::collections::VecDeque::new(),
                false,
            ),
            |(mut byte_stream, mut sse_buf, mut transformer, mut pending, done)| async move {
                loop {
                    // Drain pending chunks first (FIFO order)
                    if let Some(chunk) = pending.pop_front() {
                        return Some((chunk, (byte_stream, sse_buf, transformer, pending, done)));
                    }
                    if done {
                        return None;
                    }

                    // Get next bytes from HTTP stream
                    match byte_stream.next().await {
                        Some(Ok(bytes)) => {
                            let frames = sse_buf.feed(&bytes);
                            for frame in frames {
                                let chunks = transformer.transform(&frame);
                                pending.extend(chunks);
                            }
                            if sse_buf.overflowed() {
                                // One event larger than any honest one: the
                                // stream ends here, nothing of it is kept.
                                pending.push_back(StreamChunk::Error {
                                    content: "Stream event exceeded the size limit".into(),
                                });
                                return Some((
                                    pending.pop_front().expect("just pushed"),
                                    (byte_stream, sse_buf, transformer, pending, true),
                                ));
                            }
                            // Loop back to drain pending
                        }
                        Some(Err(e)) => {
                            return Some((
                                StreamChunk::Error {
                                    content: format!("Stream read error: {}", e),
                                },
                                (byte_stream, sse_buf, transformer, pending, done),
                            ));
                        }
                        None => return None, // Stream ended
                    }
                }
            },
        );

        if skipped && self.first_skip_notice(options.session_id.as_ref(), loop_start) {
            // Asked for thinking, ran without: said, never silent.
            let notice = StreamChunk::Notice {
                notice: crate::domain::models::reasoning::ReasoningNotice {
                    requested: options.reasoning,
                    effective: crate::domain::models::Reasoning::ModelDefault,
                    adjustment: crate::domain::models::reasoning::Adjustment::ThinkingSkipped,
                },
            };
            return Ok(Box::pin(
                futures::stream::once(async move { notice }).chain(stream),
            ));
        }
        Ok(Box::pin(stream))
    }

    async fn abort(&self) -> Result<(), ProviderError> {
        let mut handle = self.abort_handle.lock().await;
        if let Some(h) = handle.take() {
            h.abort();
        }
        Ok(())
    }

    /// Direct Anthropic carries effort (Story 22.3). A gateway's Messages
    /// transport (a request profile) keeps the plain request: nothing is sent
    /// and the run says so.
    fn effort_gate(&self, _model: &str) -> Option<crate::domain::models::reasoning::Adjustment> {
        self.profiled()
            .then_some(crate::domain::models::reasoning::Adjustment::NotYetSupported)
    }
    fn provider_id(&self) -> String {
        "anthropic".to_string()
    }

    fn list_models(&self) -> Vec<crate::domain::models::ModelDescriptor> {
        if let Some(models) = &**self.discovered_models.load() {
            return models.clone();
        }
        if let Some(catalog) = crate::adapters::model_catalog_cache::load_embedded_seed() {
            if let Some(entry) = catalog.providers.get("anthropic") {
                return entry.models.iter().map(|m| m.descriptor.clone()).collect();
            }
        }
        // Fallback: empty catalog (should never happen with a valid JSON seed)
        tracing::warn!("No embedded catalog entry for 'anthropic'; returning empty");
        Vec::new()
    }

    async fn discover_models(
        &self,
        model_filter: &[String],
        scope_context: &str,
    ) -> Option<Result<crate::domain::models::provider::DiscoveredModels, ProviderError>> {
        if self.profiled() {
            return None;
        }
        Some(self.fetch_remote_models(model_filter, scope_context).await)
    }

    /// Credentials resolve per request, so the scope is read through that same path.
    async fn discovery_scope(&self, scope_context: &str) -> Option<String> {
        if self.profiled() {
            return None;
        }
        let (resolved, _) = self.current_auth().await.ok()?;
        Some(crate::adapters::model_catalog_cache::request_scope(
            scope_context,
            &resolved,
        ))
    }

    fn set_discovered_models(&self, models: Vec<crate::domain::models::ModelDescriptor>) {
        self.discovered_models.store(Arc::new(Some(models)));
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        if self.profiled() {
            return Err(ProviderError::EndpointUnsupported(404));
        }
        let (mut resolved, plan) = self.current_auth().await?;
        let mut auth_retried = false;
        loop {
            let auth = &resolved.auth;
            let profile = self.profile(auth, &plan)?;
            let url = format!(
                "{}/v1/messages{}",
                self.base_url,
                if plan.profile { "?beta=true" } else { "" }
            );
            let mut request = self
                .request_auth(self.client.post(&url), auth, &plan)
                .timeout(std::time::Duration::from_secs(5));
            let bytes = if let Some(profile) = &profile {
                let options = CompletionOptions {
                    reasoning: Default::default(),
                    session_id: None,
                    model: self.model.clone(),
                    max_tokens: 1,
                    system_prompt: String::new(),
                    temperature: None,
                    tools: vec![],
                };
                let messages = [Message {
                    role: crate::domain::models::MessageRole::User,
                    content: "hi".into(),
                    images: vec![],
                    tool_results: vec![],
                    tool_uses: vec![],
                    context_prefix: None,
                    reasoning_content: None,
                    provider_replay: vec![],
                }];
                let mut body = AnthropicRequest::from((messages.as_slice(), &options));
                body.stream = false;
                profile.apply(&mut body, account(auth), self.official())?;
                request = profile.headers(request, false);
                let mut bytes = serde_json::to_vec(&body).map_err(|_| {
                    ProviderError::Other("Could not serialize Anthropic request".into())
                })?;
                claude_code::attest(&mut bytes);
                bytes
            } else {
                request = request.header("content-type", "application/json");
                serde_json::to_vec(&serde_json::json!({
                    "model": self.model, "max_tokens": 1,
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .map_err(|_| ProviderError::Other("Could not serialize Anthropic request".into()))?
            };
            let response = request.body(bytes).send().await;
            if let Ok(resp) = &response
                && resp.status().as_u16() == 401
                && self.recover_auth(&mut resolved, &mut auth_retried).await?
            {
                continue;
            }
            return match response {
                Ok(resp) if resp.status().is_success() => Ok(()),
                // D4: 403 is a rejected credential too; only 401 is recoverable.
                Ok(resp) if matches!(resp.status().as_u16(), 401 | 403) => {
                    Err(ProviderError::AuthenticationFailed)
                }
                Ok(resp) => Err(ProviderError::Other(format!(
                    "Health check failed: HTTP {}",
                    resp.status()
                ))),
                Err(e) => Err(crate::adapters::provider::classify_reqwest_error(&e)),
            };
        }
    }

    async fn connectivity_probe(
        &self,
    ) -> Result<crate::domain::ports::ProbeOutcome, ProviderError> {
        use std::time::Instant;
        let start = Instant::now();
        // Non-billable: GET /v1/models (free, idempotent, validates auth).
        // base_url may already end with "/v1" (e.g. proxy); avoid doubling it.
        let url = if self.base_url.ends_with("/v1") {
            format!("{}/models", self.base_url)
        } else {
            format!("{}/v1/models", self.base_url)
        };
        let (mut resolved, plan) = self.current_auth().await?;
        let mut auth_retried = false;
        loop {
            let auth = &resolved.auth;
            let mut req = self
                .request_auth(self.client.get(&url), auth, &plan)
                .timeout(std::time::Duration::from_secs(5));
            if let Some(profile) = self.profile(auth, &plan)? {
                req = profile.headers(req, false);
            }
            let response = req.send().await;
            let latency = start.elapsed();
            if let Ok(resp) = &response
                && resp.status().as_u16() == 401
                && self.recover_auth(&mut resolved, &mut auth_retried).await?
            {
                continue;
            }
            return match response {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    match status {
                        200..=299 => Ok(crate::domain::ports::ProbeOutcome { latency }),
                        401 | 403 => Err(ProviderError::AuthenticationFailed),
                        404 | 405 => Err(ProviderError::EndpointUnsupported(status)),
                        _ => Err(ProviderError::Other(format!(
                            "Probe failed: HTTP {}",
                            status
                        ))),
                    }
                }
                Err(e) => Err(crate::adapters::provider::classify_reqwest_error(&e)),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_anthropic_adapter_debug_masks_api_key() {
        let adapter = AnthropicAdapter::new(
            AuthMode::ApiKey(crate::domain::models::SecretString::new(
                "sk-ant-test-key".to_string(),
            )),
            "claude-sonnet-4-6".to_string(),
            None,
        )
        .unwrap();

        let debug_output = format!("{:?}", adapter);
        assert!(!debug_output.contains("sk-ant-test-key"));
        assert!(debug_output.contains("***"));
        assert!(debug_output.contains("ApiKey"));
        assert!(debug_output.contains("claude-sonnet-4-6"));
    }

    #[test]
    fn story22_3_direct_anthropic_carries_effort_and_the_published_fact_names_the_mode() {
        use crate::adapters::reasoning_catalog::ThinkingTraits;
        use crate::domain::models::reasoning::{
            CapabilitySource, ReasoningCapability, ReasoningFact, ReasoningSupport,
            ThinkingMechanism,
        };
        let adapter = AnthropicAdapter::new(
            AuthMode::ApiKey(crate::domain::models::SecretString::new("k".to_string())),
            "claude-sonnet-4-6".to_string(),
            None,
        )
        .unwrap();
        assert_eq!(adapter.effort_gate("claude-sonnet-4-6"), None);
        // Bundled row, then the current API shape for an id nobody knows.
        assert_eq!(
            adapter.thinking_traits_for("claude-haiku-4-5").mode,
            ThinkingMechanism::Manual
        );
        assert_eq!(
            adapter.thinking_traits_for("claude-future-9"),
            ThinkingTraits::UNKNOWN
        );
        // A catalogue published with a fact (a live fetch or a fresh disk-cache
        // hit alike) is the only source of an unbundled model's mode.
        let mut descriptor = adapter
            .list_models()
            .into_iter()
            .next()
            .expect("the embedded seed lists models");
        descriptor.model_id = "claude-future-9".into();
        descriptor.reasoning = Some(ReasoningFact::new(
            ReasoningCapability::Reasoning(ReasoningSupport {
                efforts: Default::default(),
                default: None,
                can_disable: true,
                mechanism: Some(ThinkingMechanism::Manual),
            }),
            CapabilitySource::Discovered,
        ));
        adapter.set_discovered_models(vec![descriptor]);
        let traits = adapter.thinking_traits_for("claude-future-9");
        assert_eq!(
            (traits.mode, traits.effort_param),
            (ThinkingMechanism::Manual, false)
        );
    }

    #[test]
    fn story22_3_a_skipped_loop_is_noticed_once() {
        let adapter = AnthropicAdapter::new(
            AuthMode::ApiKey(crate::domain::models::SecretString::new("k".to_string())),
            "claude-sonnet-4-6".to_string(),
            None,
        )
        .unwrap();
        let session = Some("s1".to_string());
        assert!(adapter.first_skip_notice(session.as_ref(), 3));
        assert!(!adapter.first_skip_notice(session.as_ref(), 3));
        // The next loop of the same session, or another session, is its own.
        assert!(adapter.first_skip_notice(session.as_ref(), 7));
        assert!(adapter.first_skip_notice(Some(&"s2".to_string()), 7));
    }

    #[test]
    fn test_anthropic_adapter_debug_masks_bearer_token() {
        let adapter = AnthropicAdapter::new(
            AuthMode::BearerToken(crate::domain::models::SecretString::new(
                "my-secret-token".to_string(),
            )),
            "glm-4.7".to_string(),
            None,
        )
        .unwrap();

        let debug_output = format!("{:?}", adapter);
        assert!(!debug_output.contains("my-secret-token"));
        assert!(debug_output.contains("***"));
        assert!(debug_output.contains("BearerToken"));
    }

    #[test]
    fn test_anthropic_adapter_missing_api_key() {
        let result = AnthropicAdapter::new(
            AuthMode::ApiKey(crate::domain::models::SecretString::new(String::new())),
            "claude-sonnet-4-6".to_string(),
            None,
        );
        assert!(result.is_err());
        match result.unwrap_err() {
            ProviderError::AuthenticationFailed => {}
            other => panic!("Expected AuthenticationFailed, got {:?}", other),
        }
    }

    #[test]
    fn test_anthropic_adapter_missing_bearer_token() {
        let result = AnthropicAdapter::new(
            AuthMode::BearerToken(crate::domain::models::SecretString::new(String::new())),
            "claude-sonnet-4-6".to_string(),
            None,
        );
        assert!(result.is_err());
        match result.unwrap_err() {
            ProviderError::AuthenticationFailed => {}
            other => panic!("Expected AuthenticationFailed, got {:?}", other),
        }
    }

    #[test]
    fn test_anthropic_adapter_provider_id() {
        let adapter = AnthropicAdapter::new(
            AuthMode::ApiKey(crate::domain::models::SecretString::new(
                "test-key".to_string(),
            )),
            "claude-sonnet-4-6".to_string(),
            None,
        )
        .unwrap();
        assert_eq!(adapter.provider_id(), "anthropic");
    }

    #[test]
    fn test_anthropic_adapter_custom_base_url() {
        let adapter = AnthropicAdapter::new(
            AuthMode::ApiKey(crate::domain::models::SecretString::new(
                "test-key".to_string(),
            )),
            "claude-sonnet-4-6".to_string(),
            Some("http://localhost:8080".to_string()),
        )
        .unwrap();
        let debug = format!("{:?}", adapter);
        assert!(debug.contains("localhost:8080"));
    }

    #[test]
    fn test_api_key_never_in_serialized_output() {
        let key = "sk-ant-secret-key-12345";
        let adapter = AnthropicAdapter::new(
            AuthMode::ApiKey(crate::domain::models::SecretString::new(key.to_string())),
            "claude-sonnet-4-6".to_string(),
            None,
        )
        .unwrap();

        let debug = format!("{:?}", adapter);
        assert!(!debug.contains(key), "API key leaked in Debug output");

        let debug2 = format!("{:?}", &adapter as &dyn std::fmt::Debug);
        assert!(!debug2.contains(key), "API key leaked in dyn Debug output");
    }

    #[test]
    fn test_bearer_token_never_in_serialized_output() {
        let token = "super-secret-bearer-token-xyz";
        let adapter = AnthropicAdapter::new(
            AuthMode::BearerToken(crate::domain::models::SecretString::new(token.to_string())),
            "glm-4.7".to_string(),
            None,
        )
        .unwrap();

        let debug = format!("{:?}", adapter);
        assert!(
            !debug.contains(token),
            "Bearer token leaked in Debug output"
        );
    }

    #[cfg(feature = "openai")]
    struct NoRefresh;

    #[cfg(feature = "openai")]
    #[async_trait::async_trait]
    impl crate::domain::ports::OAuthRefreshPort for NoRefresh {
        async fn refresh(
            &self,
            _: &str,
            _: &crate::domain::models::OAuthCredential,
        ) -> Result<crate::domain::ports::RefreshedTokens, crate::domain::ports::RefreshFailure>
        {
            Err(crate::domain::ports::RefreshFailure::Transient(
                "never called".into(),
            ))
        }
    }

    /// A gateway profile whose base URL is the loopback stub.
    #[cfg(feature = "openai")]
    #[derive(Debug)]
    struct StubProfile(String);

    #[cfg(feature = "openai")]
    impl crate::adapters::provider::request_profile::RequestProfile for StubProfile {
        fn base_url(&self, _: &Resolved) -> Result<String, ProviderError> {
            Ok(self.0.clone())
        }
    }

    /// A runtime-key handle whose resolver reads its clock once per resolution,
    /// so the counter records every credential resolution.
    #[cfg(feature = "openai")]
    fn recording_handle() -> (
        crate::infrastructure::key_resolver::CredentialHandle,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let resolutions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = resolutions.clone();
        let resolver = crate::infrastructure::key_resolver::compose(
            Arc::new(crate::adapters::noop::NoOpAuthStore),
            Arc::new(NoRefresh),
            Arc::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                0
            }),
        );
        let handle = crate::infrastructure::key_resolver::CredentialHandle::runtime(
            resolver,
            "github-copilot".into(),
            crate::domain::models::SecretString::new("k18-gateway-key".into()),
        );
        (handle, resolutions)
    }

    #[cfg(feature = "openai")]
    async fn answering_stub() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::any())
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data": [], "has_more": false})),
            )
            .mount(&server)
            .await;
        server
    }

    /// K18: a profiled instance answers its health and discovery surface
    /// locally: no request reaches the stub and the credential is never read.
    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn profiled_surface_sends_no_request_and_resolves_no_credential() {
        let server = answering_stub().await;
        let (handle, resolutions) = recording_handle();
        let mut adapter = AnthropicAdapter::with_profile(
            handle,
            "claude-sonnet-4.5".into(),
            Arc::new(StubProfile(server.uri())),
        )
        .unwrap();
        // Any request this instance sent would reach the loopback stub as well.
        adapter.base_url = server.uri();

        assert!(matches!(
            adapter.health_check().await,
            Err(ProviderError::EndpointUnsupported(404))
        ));
        assert!(adapter.discover_models(&[], "k18").await.is_none());
        assert!(adapter.discovery_scope("k18").await.is_none());

        assert_eq!(server.received_requests().await.unwrap().len(), 0);
        assert_eq!(resolutions.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// K18 positive control: the same handle and stub without a profile are
    /// resolved and reached by `health_check`.
    #[cfg(feature = "openai")]
    #[tokio::test]
    async fn unprofiled_health_check_resolves_and_reaches_the_stub() {
        let server = answering_stub().await;
        let (handle, resolutions) = recording_handle();
        let adapter = AnthropicAdapter::with_credential(
            AnthropicCredential::Resolved(handle),
            "claude-sonnet-4-6".into(),
            Some(server.uri()),
        )
        .unwrap();

        adapter.health_check().await.unwrap();

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].url.path(), "/v1/messages");
        assert!(resolutions.load(std::sync::atomic::Ordering::SeqCst) >= 1);
    }
}
