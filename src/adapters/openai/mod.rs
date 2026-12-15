//! OpenAI-compatible API adapter implementing the `StreamingProvider` trait.
//!
//! Works with any provider that implements the OpenAI Chat Completions API:
//! - **Kimi** (Moonshot AI) — `https://api.moonshot.cn/v1`
//! - **OpenAI** — `https://api.openai.com/v1`
//! - **DeepSeek** — `https://api.deepseek.com/v1`
//! - Any other OpenAI-compatible endpoint
//!
//! Wire format: OpenAI Chat Completions with `stream: true`.
//! Auth: `Authorization: Bearer {key}`, resolved per request; a profile may
//! derive the base URL, bearer and headers from the resolved credential.

pub mod allowlists;
pub mod discovery;
pub mod profile;
pub mod stream;
pub mod types;
pub mod variant;

pub use profile::{
    ChatCompat, ChatImages, ChatProfile, ChatReasoning, InBandError, InBandText, StaticChatProfile,
};
pub use variant::OpenAiCompatibleVariant;

use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use reqwest::header::{HeaderMap, HeaderValue};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::adapters::provider::http_retry::{self, Outcome};
use crate::adapters::provider::request_profile::{RequestContext, RequestState};
use crate::adapters::provider::stream_retry;
use crate::domain::errors::ProviderError;
use crate::domain::models::provider::{ModelDescriptor, ModelRecord};
use crate::domain::models::{
    AuthSource, CompletionOptions, Message, ResolvedAuth, SecretString, StreamChunk,
};
use crate::domain::ports::StreamingProvider;
use crate::infrastructure::key_resolver::{CredentialHandle, Resolved};

use self::stream::OpenAiStreamTransformer;
use self::types::OpenAiRequest;
use crate::adapters::anthropic::sse::SseLineBuffer;

/// A fixed key serves candidate-key probes and keyless endpoints (empty: no
/// `Authorization`); production entries resolve their credential per request.
pub enum ChatCredential {
    Fixed(SecretString),
    Resolved(CredentialHandle),
}

/// OpenAI-compatible API adapter. Implements `StreamingProvider` for streaming completions.
///
/// `Debug` is manually implemented to mask credentials (prevent accidental key leakage).
pub struct OpenAiAdapter {
    client: reqwest::Client,
    credential: ChatCredential,
    model: String,
    variant: OpenAiCompatibleVariant,
    profile: Arc<dyn ChatProfile>,
    #[allow(dead_code)] // Used by abort() method
    abort_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    discovered_models: Arc<arc_swap::ArcSwap<Option<Vec<ModelDescriptor>>>>,
    /// Story 22.1b: the learned effort facts of this endpoint's Chat dialect.
    learning: Arc<crate::adapters::provider::effort_negotiation::Learning>,
    /// The cancellation tokens of in-flight logical requests (open phase).
    cancel: crate::adapters::responses::transport::AbortSlot,
    /// The effort dialect an operator named for this endpoint (Story 22.4); absent,
    /// the variant's own applies.
    dialect: Option<ChatReasoning>,
    /// The learned store this adapter was pointed at, if not the process-wide one.
    store: Option<Arc<crate::adapters::effort_store::LearnedStore>>,
}

/// Stamps the origin of a turn's plain thinking on its stream: before the turn's
/// completion, one marker (provider, model, endpoint-and-credential scope) follows
/// any thinking, so the thinking can later be echoed only to a request of the
/// same origin (Story 22.4). The marker carries no thinking text.
fn with_reasoning_origin(
    stream: BoxStream<'static, StreamChunk>,
    provider: String,
    model: String,
    scope: String,
) -> BoxStream<'static, StreamChunk> {
    // The thinking of the response so far; the marker digests exactly this text.
    let thinking = Arc::new(parking_lot::Mutex::new(String::new()));
    Box::pin(stream.flat_map(move |chunk| {
        let out = match &chunk {
            StreamChunk::Thinking { content, .. } => {
                thinking.lock().push_str(content);
                vec![chunk]
            }
            StreamChunk::TurnComplete { .. } if !thinking.lock().is_empty() => {
                let text = std::mem::take(&mut *thinking.lock());
                vec![
                    StreamChunk::ProviderReplay {
                        item: crate::domain::models::ProviderReplayItem::reasoning_origin(
                            &provider, &model, &scope, &text,
                        ),
                    },
                    chunk,
                ]
            }
            _ => vec![chunk],
        };
        futures::stream::iter(out)
    }))
}

/// The effort dialect of a variant: OpenAI's enum for OpenAI and the custom
/// endpoints (Copilot included), OpenRouter's object; nothing for the built-in
/// DeepSeek, Moonshot and Google kinds until an authorized entry names a dialect.
fn variant_dialect(variant: &OpenAiCompatibleVariant) -> ChatReasoning {
    match variant {
        OpenAiCompatibleVariant::OpenAI | OpenAiCompatibleVariant::Custom { .. } => {
            ChatReasoning::OpenAi
        }
        OpenAiCompatibleVariant::OpenRouter => ChatReasoning::OpenRouter,
        // Their dialects arrive through `with_effort_dialect`, from an entry the
        // operator (or the bundled table) authorized; a kind alone selects none.
        OpenAiCompatibleVariant::DeepSeek
        | OpenAiCompatibleVariant::Moonshot
        | OpenAiCompatibleVariant::Google => ChatReasoning::None,
    }
}

/// The learned-store dialect of a Chat dialect: what a fact is learned for is the
/// wire the request spoke, so a fact never crosses to another dialect of the same
/// endpoint (an operator renaming `effort_dialect` starts afresh).
fn dialect_label(dialect: ChatReasoning) -> &'static str {
    match dialect {
        ChatReasoning::None | ChatReasoning::OpenAi | ChatReasoning::OpenRouter => "chat",
        ChatReasoning::DeepSeek => "chat-deepseek",
        ChatReasoning::Zai => "chat-zai",
        ChatReasoning::DashScope => "chat-dashscope",
        ChatReasoning::Moonshot => "chat-moonshot",
    }
}

/// The field names a rejection may attribute an effort to on a Chat dialect.
fn effort_fields(dialect: ChatReasoning) -> &'static [&'static str] {
    match dialect {
        ChatReasoning::OpenRouter => &["reasoning.effort", "reasoning"],
        ChatReasoning::DeepSeek | ChatReasoning::Moonshot => &["reasoning_effort", "thinking"],
        ChatReasoning::Zai => &["thinking"],
        ChatReasoning::DashScope => &["enable_thinking"],
        ChatReasoning::OpenAi | ChatReasoning::None => &["reasoning_effort"],
    }
}

/// Consolidated secret exposure: the `Authorization` value of every request
/// and its construction-time checks. An empty key sends no header.
pub(crate) fn authorization(bearer: &SecretString) -> Result<Option<HeaderValue>, ProviderError> {
    let secret = bearer.expose_secret();
    if secret.is_empty() {
        return Ok(None);
    }
    if secret.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(ProviderError::Other(
            "Credential contains control characters (newlines, tabs, etc.) — check your env var or config".to_string(),
        ));
    }
    let mut value = HeaderValue::try_from(format!("Bearer {secret}"))
        .map_err(|_| ProviderError::Other("Invalid credential".into()))?;
    value.set_sensitive(true);
    Ok(Some(value))
}

/// Today's mapping of a final non-2xx Chat Completions response.
fn legacy_error(status: u16, headers: &HeaderMap, body: &str) -> ProviderError {
    match status {
        401 => ProviderError::AuthenticationFailed,
        429 => {
            let retry_after = headers
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok());
            if let Some(secs) = retry_after {
                tracing::debug!("Rate limited, retry-after: {}s", secs);
            }
            let hint = retry_after.map(|s| s.saturating_mul(1000));
            if crate::adapters::provider::temporary_throttle_evidence(body)
                && !crate::adapters::responses::events::usage_limit(body)
            {
                ProviderError::TemporaryThrottle {
                    retry_after_ms: hint,
                }
            } else {
                ProviderError::RateLimited {
                    retry_after_ms: hint,
                }
            }
        }
        code if code >= 500 => ProviderError::ServerError {
            status: code,
            detail: body.to_owned(),
        },
        code => {
            let status = reqwest::StatusCode::from_u16(code)
                .map(|s| s.to_string())
                .unwrap_or_else(|_| code.to_string());
            ProviderError::Other(format!("HTTP {}: {}", status, body))
        }
    }
}

/// Bytes of a body without a stream event kept for the error text.
const CAPTURE_CAP: usize = 8 * 1024;
/// Bytes read before the first SSE frame: a body that reaches this without one
/// is not a stream (an SSE line buffer would otherwise grow without limit).
const PRE_FRAME_CAP: usize = 1024 * 1024;

/// The final error of a 2xx whose body carried no SSE event: status, content
/// type and either the error object the body carried (whole body captured) or a
/// redacted, bounded prefix of it.
fn zero_event_error(
    errors: &InBandText,
    content_type: Option<&str>,
    mut capture: Vec<u8>,
    truncated: bool,
) -> ProviderError {
    if truncated {
        // A token cut by the capture end must never survive as an
        // unrecognisable prefix: drop the trailing run of non-whitespace.
        while capture.last().is_some_and(|b| !b.is_ascii_whitespace()) {
            capture.pop();
        }
    }
    let body = String::from_utf8_lossy(&capture);
    let parts = if truncated {
        None
    } else {
        serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| stream::error_parts(&value))
    };
    let (code, message) = parts.unwrap_or_default();
    let text = errors.text(&InBandError {
        status: errors.status(),
        content_type,
        code: code.as_deref(),
        message: message.as_deref(),
        raw: &body,
        in_stream: false,
    });
    // A fixed summary: the answer is the provider's text, and only the error
    // returned to the caller (made safe above) carries any of it.
    tracing::warn!(
        status = errors.status(),
        truncated,
        "Chat answer carried no stream event"
    );
    ProviderError::Other(text)
}

/// Reads `response` until its first SSE frame, then streams the decoded chunks.
async fn open_stream(
    response: reqwest::Response,
    errors: Arc<InBandText>,
) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    open_chunks(response.bytes_stream(), content_type, errors).await
}

/// The open path over a body's chunks. A body that ends, or whose first
/// `PRE_FRAME_CAP` bytes complete no SSE frame, is a final error carrying what
/// was sent; a read error before the first frame is the stream's first chunk.
/// A chunk crossing the cap is fed only up to it, and the rest only when a
/// frame completed within the allowance. An in-stream error ends the stream.
async fn open_chunks<S, B, E>(
    mut byte_stream: S,
    content_type: Option<String>,
    errors: Arc<InBandText>,
) -> Result<BoxStream<'static, StreamChunk>, ProviderError>
where
    S: futures::Stream<Item = Result<B, E>> + Unpin + Send + 'static,
    B: AsRef<[u8]> + Send,
    E: fmt::Display + Send + 'static,
{
    let mut sse_buf = SseLineBuffer::new();
    let mut transformer = OpenAiStreamTransformer::with_errors(errors.clone());
    let mut capture = Vec::new();
    let mut read = 0usize;
    let mut ended = false;
    let first = loop {
        match byte_stream.next().await {
            Some(Ok(bytes)) => {
                let bytes = bytes.as_ref();
                let (head, tail) = bytes.split_at(bytes.len().min(PRE_FRAME_CAP - read));
                capture.extend_from_slice(
                    &head[..head.len().min(CAPTURE_CAP.saturating_sub(capture.len()))],
                );
                read += head.len();
                let mut frames = sse_buf.feed(head);
                if !frames.is_empty() {
                    frames.extend(sse_buf.feed(tail));
                    break frames;
                }
                if read >= PRE_FRAME_CAP {
                    let truncated = true;
                    return Err(zero_event_error(
                        &errors,
                        content_type.as_deref(),
                        capture,
                        truncated,
                    ));
                }
            }
            Some(Err(e)) => {
                return Ok(Box::pin(futures::stream::once(async move {
                    StreamChunk::Error {
                        content: format!("Stream read error: {}", e),
                    }
                })));
            }
            None => {
                ended = true;
                let frames = sse_buf.finish();
                if frames.is_empty() {
                    let truncated = read > capture.len();
                    return Err(zero_event_error(
                        &errors,
                        content_type.as_deref(),
                        capture,
                        truncated,
                    ));
                }
                break frames;
            }
        }
    };
    let mut pending = VecDeque::new();
    for frame in &first {
        pending.extend(transformer.transform(frame));
    }
    let stream = futures::stream::unfold(
        (byte_stream, sse_buf, transformer, pending, ended),
        |(mut byte_stream, mut sse_buf, mut transformer, mut pending, mut ended)| async move {
            loop {
                // Drain pending chunks first (FIFO order)
                if let Some(chunk) = pending.pop_front() {
                    return Some((chunk, (byte_stream, sse_buf, transformer, pending, ended)));
                }
                // An in-stream error is the last thing this stream says.
                if ended || transformer.failed() {
                    return None;
                }
                match byte_stream.next().await {
                    Some(Ok(bytes)) => {
                        for frame in sse_buf.feed(bytes.as_ref()) {
                            pending.extend(transformer.transform(&frame));
                        }
                    }
                    Some(Err(e)) => {
                        ended = true;
                        return Some((
                            StreamChunk::Error {
                                content: format!("Stream read error: {}", e),
                            },
                            (byte_stream, sse_buf, transformer, pending, ended),
                        ));
                    }
                    None => {
                        // An unterminated last event is still an event.
                        ended = true;
                        for frame in sse_buf.finish() {
                            pending.extend(transformer.transform(&frame));
                        }
                    }
                }
            }
        },
    );
    Ok(Box::pin(stream))
}

fn with_open_accounting(
    stream: BoxStream<'static, StreamChunk>,
    ambiguous_retries: u8,
) -> BoxStream<'static, StreamChunk> {
    if ambiguous_retries == 0 {
        stream
    } else {
        // Eager opens must retain their existing Result and watchdog behavior.
        // Surface their abandoned sends before any data from the opened body.
        futures::stream::iter(
            (0..ambiguous_retries).map(|_| StreamChunk::AccountingRetry { usage: None }),
        )
        .chain(stream)
        .boxed()
    }
}

/// One logical completion request for one resolved credential: the encoded
/// body, its headers and the request-scoped identity state.
struct ChatAttempt {
    client: reqwest::Client,
    request: reqwest::Request,
    state: Option<Box<dyn RequestState>>,
    profile: Arc<dyn ChatProfile>,
    /// The model id this request sent.
    model: String,
    /// Every physical send of the logical request charges this (Story 22.1b).
    budget: Option<Arc<http_retry::SendBudget>>,
}

impl ChatAttempt {
    /// Re-issues send the stored request, which carries a won identity.
    async fn exchange(&mut self, ambiguous_retries: &mut u8) -> Result<Outcome, ProviderError> {
        http_retry::send_adopting_accounted(
            &self.client,
            &mut self.request,
            self.state
                .as_deref_mut()
                .map(|s| s as &mut dyn RequestState),
            self.profile.retry(),
            ambiguous_retries,
            self.budget.as_deref(),
        )
        .await
        .map_err(|failure| failure.error)
    }
    fn error(&self, status: u16, headers: &HeaderMap, body: &str) -> ProviderError {
        self.profile
            .error(status, headers, body, self.request.headers(), &self.model)
            .unwrap_or_else(|| legacy_error(status, headers, body))
    }
    /// How a 2xx answer of this attempt words an error it carries.
    fn in_band(&self, response: &reqwest::Response) -> Arc<InBandText> {
        Arc::new(InBandText::new(
            self.profile.clone(),
            self.request.headers().clone(),
            self.model.clone(),
            response.status().as_u16(),
        ))
    }
}

#[async_trait]
impl stream_retry::Attempt for ChatAttempt {
    /// Every failed open is final here: the Chat route's HTTP attempts already
    /// ran under `OPENAI_WIRE`.
    async fn open(&mut self) -> Result<BoxStream<'static, StreamChunk>, stream_retry::Rejected> {
        let mut ambiguous_retries = 0;
        match self.exchange(&mut ambiguous_retries).await? {
            Outcome::Success(response) => {
                let errors = self.in_band(&response);
                let opened = open_stream(response, errors).await?;
                Ok(with_open_accounting(opened, ambiguous_retries))
            }
            Outcome::Failure {
                status,
                headers,
                body,
                ..
            } => Err(self.error(status, &headers, &body).into()),
        }
    }
}

impl OpenAiAdapter {
    /// Create a new OpenAiAdapter.
    ///
    /// # Arguments
    /// * `credential` — a fixed key (validated here) or a per-request handle
    /// * `model` — Model identifier (e.g., `moonshot-v1-auto`, `gpt-4o`)
    /// * `profile` — base URL and request policy (`StaticChatProfile` for a fixed base)
    pub fn new(
        variant: OpenAiCompatibleVariant,
        credential: ChatCredential,
        model: String,
        profile: Arc<dyn ChatProfile>,
    ) -> Result<Self, ProviderError> {
        if let ChatCredential::Fixed(key) = &credential {
            let header = authorization(key)?;
            if header.is_none() && !matches!(variant, OpenAiCompatibleVariant::Custom { .. }) {
                return Err(ProviderError::AuthenticationFailed);
            }
        }

        // A redirect would carry the credential to another origin: follow none (23.6 AC6).
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        let learning = Self::init_learning(&variant, None, &credential, &*profile, None);
        Ok(Self {
            client,
            credential,
            model,
            variant,
            profile,
            abort_handle: Arc::new(Mutex::new(None)),
            discovered_models: Arc::new(arc_swap::ArcSwap::from_pointee(None)),
            learning,
            cancel: Default::default(),
            dialect: None,
            store: None,
        })
    }

    /// The learned-effort link of one endpoint: its dialect, and the scope of a
    /// fixed key (known before any request).
    fn init_learning(
        variant: &OpenAiCompatibleVariant,
        named: Option<ChatReasoning>,
        credential: &ChatCredential,
        profile: &dyn ChatProfile,
        store: Option<Arc<crate::adapters::effort_store::LearnedStore>>,
    ) -> Arc<crate::adapters::provider::effort_negotiation::Learning> {
        use crate::adapters::provider::effort_negotiation::{Learning, Route};
        let dialect = named.unwrap_or_else(|| variant_dialect(variant));
        let fields = effort_fields(dialect);
        let label = dialect_label(dialect);
        let learning = match store {
            Some(store) => {
                Learning::with_store(store, variant.provider_id(), label, Route::Other, fields)
            }
            None => Learning::new(variant.provider_id(), label, Route::Other, fields),
        };
        if let ChatCredential::Fixed(key) = credential {
            let fixed = Resolved {
                source: AuthSource::Runtime,
                auth: ResolvedAuth::ApiKey(key.clone()),
                row: None,
                identity: None,
            };
            if let Ok(base) = profile.base_url(&fixed) {
                learning.note_key(&base, key);
            }
        }
        learning
    }

    /// The same adapter learning into `store` instead of the process-wide one.
    pub fn with_learned_store(
        mut self,
        store: Arc<crate::adapters::effort_store::LearnedStore>,
    ) -> Self {
        self.store = Some(store);
        self.learning = Self::init_learning(
            &self.variant,
            self.dialect,
            &self.credential,
            &*self.profile,
            self.store.clone(),
        );
        self
    }

    /// The entry carries no authorized dialect: no effort control is sent and no
    /// negotiation happens, whatever the variant would default to.
    pub fn without_effort_dialect(mut self) -> Self {
        self.dialect = Some(ChatReasoning::None);
        self.learning = Self::init_learning(
            &self.variant,
            self.dialect,
            &self.credential,
            &*self.profile,
            self.store.clone(),
        );
        self
    }

    /// Name the effort dialect of this endpoint (an `openai-compatible` entry's
    /// `effort_dialect`); the built-in variants keep their own.
    pub fn with_effort_dialect(mut self, dialect: crate::domain::models::EffortDialect) -> Self {
        self.dialect = Some(ChatReasoning::named(dialect));
        self.learning = Self::init_learning(
            &self.variant,
            self.dialect,
            &self.credential,
            &*self.profile,
            self.store.clone(),
        );
        self
    }

    /// The credential of one logical request.
    async fn resolve(&self) -> Result<Resolved, ProviderError> {
        match &self.credential {
            ChatCredential::Fixed(key) => Ok(Resolved {
                source: AuthSource::Runtime,
                auth: ResolvedAuth::ApiKey(key.clone()),
                row: None,
                identity: None,
            }),
            ChatCredential::Resolved(handle) => handle.current().await,
        }
    }

    /// One recovery per logical request; only a rejected stored grant can recover.
    async fn recover(
        &self,
        resolved: &mut Resolved,
        used: &mut bool,
    ) -> Result<bool, ProviderError> {
        if *used {
            return Ok(false);
        }
        *used = true;
        if let ChatCredential::Resolved(handle) = &self.credential
            && let Some(refreshed) = handle.recover(resolved).await?
        {
            *resolved = refreshed;
            return Ok(true);
        }
        Ok(false)
    }

    /// `GET <base>/models` with the bearer only, recovering a rejected stored grant once.
    async fn get_models(&self) -> Result<(reqwest::Response, Resolved), ProviderError> {
        let mut resolved = self.resolve().await?;
        let mut recovered = false;
        loop {
            let url = format!("{}/models", self.profile.base_url(&resolved)?);
            let mut req = self
                .client
                .get(&url)
                .timeout(std::time::Duration::from_secs(5));
            if let Some(value) = authorization(&*self.profile.bearer(&resolved)?)? {
                req = req.header("authorization", value);
            }
            let response = req
                .send()
                .await
                .map_err(|e| crate::adapters::provider::classify_reqwest_error(&e))?;
            if response.status().as_u16() == 401
                && self.recover(&mut resolved, &mut recovered).await?
            {
                continue;
            }
            return Ok((response, resolved));
        }
    }

    /// Fetch model catalog from the provider's `/v1/models` endpoint; also returns
    /// the credential the successful request sent.
    async fn fetch_models(
        &self,
        model_filter: &[String],
    ) -> Result<(Vec<ModelRecord>, Resolved), ProviderError> {
        let (resp, resolved) = self.get_models().await?;
        match resp.status().as_u16() {
            200..=299 => {
                let text = resp.text().await.map_err(|e| {
                    ProviderError::Other(format!("Failed to read models response: {}", e))
                })?;
                crate::adapters::openai::discovery::parse_and_filter_models(
                    &text,
                    &self.variant,
                    model_filter,
                )
                .map(|records| (records, resolved))
            }
            401 | 403 => Err(ProviderError::AuthenticationFailed),
            code @ (404 | 405) => Err(ProviderError::EndpointUnsupported(code)),
            _ => Err(ProviderError::Other(format!(
                "Models fetch failed: HTTP {}",
                resp.status()
            ))),
        }
    }

    /// Fetch model catalog from the provider's `/v1/models` endpoint.
    pub async fn fetch_remote_models(
        &self,
        model_filter: &[String],
    ) -> Result<Vec<ModelRecord>, ProviderError> {
        self.fetch_models(model_filter)
            .await
            .map(|(records, _)| records)
    }

    /// Whether this endpoint's Chat dialect requires the stored thinking echoed
    /// back as `reasoning_content` (Story 22.0b): the DeepSeek variant, or a
    /// custom endpoint serving a DeepSeek-family model. Never OpenRouter or
    /// Copilot, which carry reasoning their own way.
    fn echoes_reasoning(&self, model: &str) -> bool {
        match &self.variant {
            OpenAiCompatibleVariant::DeepSeek => true,
            OpenAiCompatibleVariant::Custom { provider_id, .. } => {
                self.dialect == Some(ChatReasoning::DeepSeek)
                    || (provider_id.as_str() != crate::adapters::github_copilot::PROVIDER_ID
                        && crate::domain::services::message_builder::deepseek_family_model(model))
            }
            _ => false,
        }
    }

    /// The opaque scope of the endpoint and credential whose thinking a marker
    /// stamps: another endpoint or another credential is another scope.
    fn reasoning_scope(&self, base: &str, resolved: &Resolved) -> String {
        // Login-generation-aware: a re-login of the same account is another scope.
        crate::adapters::model_catalog_cache::replay_scope(
            &format!("reasoning\0{}\0{}", self.variant.provider_id(), base),
            resolved,
        )
    }

    /// The effort dialect of this endpoint: the one the operator named, else its
    /// variant's (Story 22.1a, 22.4).
    fn reasoning_dialect(&self) -> ChatReasoning {
        self.dialect
            .unwrap_or_else(|| variant_dialect(&self.variant))
    }

    /// Lay this endpoint's learned effort facts over `models` (the Copilot
    /// adapter serves its Chat route's through its own listing).
    pub(crate) fn overlay_learned(&self, models: &mut [ModelDescriptor]) {
        self.learning.overlay(models);
    }

    /// The model's catalogue fact below the learned layer (what a learned fact is
    /// learned against and retired by).
    fn catalogue_fact(
        &self,
        model: &str,
    ) -> Option<crate::domain::models::reasoning::ReasoningFact> {
        let guard = self.discovered_models.load();
        let models = match &**guard {
            Some(models) => models.clone(),
            None => self.variant.known_models(&self.model),
        };
        models
            .into_iter()
            .find(|m| m.model_id == model)
            .and_then(|m| m.reasoning)
    }

    /// The negotiation of one logical request, for an explicit effort this
    /// endpoint's dialect carries; also notes the request's learning scope.
    fn negotiation(
        &self,
        resolved: &Resolved,
        options: &CompletionOptions,
    ) -> Option<crate::adapters::provider::effort_negotiation::Negotiation> {
        use crate::adapters::provider::effort_negotiation::{Negotiation, Route};
        let base = self.profile.base_url(resolved).ok()?;
        self.learning.note_resolved(&base, resolved);
        if !options.reasoning.is_default() {
            crate::domain::services::turn_reasoning::mark_effort_in_use();
        }
        if self.reasoning_dialect() == ChatReasoning::None {
            return None;
        }
        let route = match &self.variant {
            OpenAiCompatibleVariant::OpenAI => Route::OpenAiChat,
            OpenAiCompatibleVariant::Custom { .. }
                if base.contains("://api.groq.com/") || base.ends_with("://api.groq.com") =>
            {
                Route::GroqChat
            }
            _ => Route::Other,
        };
        Negotiation::new(
            route,
            effort_fields(self.reasoning_dialect()),
            &options.model,
            options.reasoning,
            self.catalogue_fact(&options.model).is_some(),
        )
        .map(|n| {
            n.with_key(Some(self.learning.request_key(
                &base,
                resolved,
                &options.model,
            )))
        })
    }

    /// The request of one attempt set: headers are the bearer, the profile's,
    /// then the request state's (which override).
    fn attempt(
        &self,
        resolved: &Resolved,
        messages: &[Message],
        options: &CompletionOptions,
    ) -> Result<ChatAttempt, ProviderError> {
        let ctx = RequestContext { messages, options };
        let mut compat = self.profile.compat(resolved, &ctx);
        compat.echo_reasoning_content = self.echoes_reasoning(&options.model);
        compat.reasoning = self.reasoning_dialect();
        let base = self.profile.base_url(resolved)?;
        // Plain thinking is echoed only under a marker of this very provider, model,
        // endpoint and credential scope; an unmarked or foreign one never leaves.
        let scope = self.reasoning_scope(&base, resolved);
        let provider = self.variant.provider_id();
        let admitted: std::borrow::Cow<'_, [Message]> = if compat.echo_reasoning_content
            && messages.iter().any(|m| m.reasoning_content.is_some())
        {
            std::borrow::Cow::Owned(
                messages
                    .iter()
                    .map(|m| {
                        let mut m = m.clone();
                        // Discard a carrier whose marker does not vouch for exactly this
                        // destination and this text (transplanted, edited or unmarked).
                        let verified = m.reasoning_content.as_deref().is_some_and(|text| {
                            m.provider_replay.iter().any(|item| {
                                item.verifies_reasoning_origin(
                                    provider,
                                    &options.model,
                                    &scope,
                                    text,
                                )
                            })
                        });
                        if !verified {
                            m.reasoning_content = None;
                        }
                        m
                    })
                    .collect(),
            )
        } else {
            std::borrow::Cow::Borrowed(messages)
        };
        let request_body = OpenAiRequest::new(&admitted, options, &compat);
        let url = format!("{base}/chat/completions");
        tracing::debug!(
            target_url = %url,
            model = %options.model,
            message_count = messages.len(),
            "Sending OpenAI-compatible completion request"
        );
        let body = serde_json::to_vec(&request_body)
            .map_err(|_| ProviderError::Other("Could not encode completion request".into()))?;
        // Size only: the body carries the system prompt (a profile's persona
        // file) and the conversation, and trace output is persisted.
        tracing::trace!(request_body_bytes = body.len(), "Request body encoded");
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        if let Some(value) = authorization(&*self.profile.bearer(resolved)?)? {
            headers.insert("authorization", value);
        }
        self.profile.headers(resolved, &ctx, &mut headers);
        let state = self.profile.begin(resolved, &base, &ctx);
        if let Some(state) = &state {
            state.headers(&mut headers);
        }
        let request = self
            .client
            .post(&url)
            .headers(headers)
            .body(body)
            .build()
            .map_err(|e| crate::adapters::provider::classify_reqwest_error(&e))?;
        Ok(ChatAttempt {
            client: self.client.clone(),
            request,
            state,
            profile: self.profile.clone(),
            model: options.model.clone(),
            budget: None,
        })
    }
}

impl fmt::Debug for OpenAiAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let credential = match &self.credential {
            ChatCredential::Fixed(_) => "Fixed(***)",
            ChatCredential::Resolved(_) => "Resolved(***)",
        };
        f.debug_struct("OpenAiAdapter")
            .field("variant", &self.variant)
            .field("api_key", &credential)
            .field("model", &self.model)
            .field("profile", &self.profile)
            .finish()
    }
}

impl OpenAiAdapter {
    /// One logical Chat request. `resolved` is the credential a wrapping
    /// adapter already read for this request, so its request shaping and the
    /// request itself come from one store read; `None` resolves here.
    pub(crate) async fn stream_with(
        &self,
        resolved: Option<Resolved>,
        messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<futures::stream::BoxStream<'static, StreamChunk>, ProviderError> {
        if messages.is_empty() {
            return Err(ProviderError::Other(
                "Cannot send empty messages list to API".to_string(),
            ));
        }

        let resilience = self.profile.resilience();
        // Armed before the credential resolves: an abort cancels the request from
        // its first await, and no send starts after it.
        let cancel = self.cancel.arm();
        let mut resolved = match resolved {
            Some(resolved) => resolved,
            None => cancel.run(self.resolve()).await?,
        };
        let mut recovered = false;
        let mut ambiguous_retries = 0;
        let mut options = options;
        let mut negotiation = self.negotiation(&resolved, &options);
        // The logical request's send allowance outlives the negotiation: a credential
        // recovery drops the learning, never the budget.
        let budget = negotiation.as_ref().map(|n| n.budget());
        loop {
            // The first-event watchdog is armed once the credential is read.
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            let deadline = resilience.map(|_| stream_retry::deadline());
            let mut attempt = self.attempt(&resolved, &messages, &options)?;
            attempt.budget = budget.clone();
            let outcome = cancel
                .run(async {
                    match (resilience, deadline) {
                        (Some(policy), Some(deadline)) => {
                            stream_retry::first_open(
                                deadline,
                                policy,
                                attempt.exchange(&mut ambiguous_retries),
                            )
                            .await
                        }
                        _ => attempt.exchange(&mut ambiguous_retries).await,
                    }
                })
                .await?;
            match outcome {
                Outcome::Success(response) => {
                    tracing::debug!(status = %response.status(), "Response received");
                    let errors = attempt.in_band(&response);
                    let first = match (resilience, deadline) {
                        (Some(policy), Some(deadline)) => {
                            stream_retry::first_open(
                                deadline,
                                policy,
                                open_stream(response, errors),
                            )
                            .await?
                        }
                        _ => open_stream(response, errors).await?,
                    };
                    let first = with_open_accounting(first, ambiguous_retries);
                    let stream = match (resilience, deadline) {
                        (Some(policy), Some(deadline)) => {
                            stream_retry::resume(first, Box::new(attempt), policy, deadline)
                        }
                        _ => first,
                    };
                    let stream = match self.profile.base_url(&resolved) {
                        Ok(base) if self.echoes_reasoning(&options.model) => with_reasoning_origin(
                            stream,
                            self.variant.provider_id().to_owned(),
                            options.model.clone(),
                            self.reasoning_scope(&base, &resolved),
                        ),
                        _ => stream,
                    };
                    // A corrected send was accepted: the fact is learned now, once.
                    if let Some(n) = negotiation.as_mut()
                        && let Some(learned) = n.accepted()
                    {
                        let catalogue = self.catalogue_fact(&options.model);
                        let notice = self.learning.learn(n.key(), catalogue, learned);
                        return Ok(Box::pin(
                            futures::stream::once(async move { notice }).chain(stream),
                        ));
                    }
                    return Ok(stream);
                }
                Outcome::Failure { status: 401, .. }
                    if self.recover(&mut resolved, &mut recovered).await? =>
                {
                    // A different credential: nothing learned so far belongs to it.
                    negotiation = None;
                    continue;
                }
                Outcome::Failure {
                    status,
                    headers,
                    body,
                    complete,
                } => {
                    // Story 22.1b: a rejected effort is corrected at most twice, only
                    // where a resend after this status is allowed at all.
                    if let Some(next) = negotiation
                        .as_mut()
                        .filter(|_| !http_retry::resend_forbidden_after(status, &body))
                        .and_then(|n| n.on_rejection(status, &body, complete))
                    {
                        // Only when the encoded control changes: a correction that
                        // would send the same bytes again is no correction.
                        let mut candidate = options.clone();
                        candidate.reasoning = next;
                        let changed = self.attempt(&resolved, &messages, &candidate)?;
                        if changed.request.body().and_then(|b| b.as_bytes())
                            != attempt.request.body().and_then(|b| b.as_bytes())
                        {
                            options = candidate;
                            continue;
                        }
                    }
                    return Err(attempt.error(status, &headers, &body));
                }
            }
        }
    }
}

#[async_trait]
impl StreamingProvider for OpenAiAdapter {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<futures::stream::BoxStream<'static, StreamChunk>, ProviderError> {
        self.stream_with(None, messages, options).await
    }

    async fn abort(&self) -> Result<(), ProviderError> {
        self.cancel.abort().await;
        let mut handle = self.abort_handle.lock().await;
        if let Some(h) = handle.take() {
            h.abort();
        }
        Ok(())
    }

    fn effort_gate(&self, _model: &str) -> Option<crate::domain::models::reasoning::Adjustment> {
        (self.reasoning_dialect() == ChatReasoning::None)
            .then_some(crate::domain::models::reasoning::Adjustment::NotYetSupported)
    }
    fn forget_learned_effort(&self, model: &str) -> bool {
        self.learning.forget(model)
    }
    fn provider_id(&self) -> String {
        self.variant.provider_id().to_string()
    }

    /// Only a fixed key is known before a request resolves one.
    fn discovery_credential_fingerprint(&self, context: &str) -> Option<String> {
        use crate::adapters::model_catalog_cache::{ScopeCredential, credential_scope};
        match &self.credential {
            ChatCredential::Fixed(key) => {
                Some(credential_scope(context, ScopeCredential::Secret(key)))
            }
            ChatCredential::Resolved(_) => None,
        }
    }

    /// Credentials resolve per request, so the scope is read through that same path.
    async fn discovery_scope(&self, scope_context: &str) -> Option<String> {
        let resolved = self.resolve().await.ok()?;
        Some(crate::adapters::model_catalog_cache::request_scope(
            scope_context,
            &resolved,
        ))
    }

    fn default_context_window(&self, model_id: &str) -> Option<u32> {
        Some(
            self.variant
                .context_window_for(model_id)
                .unwrap_or_else(|| allowlists::variant_default_context(&self.variant)),
        )
    }

    async fn discover_models(
        &self,
        model_filter: &[String],
        scope_context: &str,
    ) -> Option<Result<crate::domain::models::provider::DiscoveredModels, ProviderError>> {
        // The records are stamped with the scope of the credential actually sent.
        Some(
            self.fetch_models(model_filter)
                .await
                .map(
                    |(records, resolved)| crate::domain::models::provider::DiscoveredModels {
                        records,
                        credential_scope: crate::adapters::model_catalog_cache::request_scope(
                            scope_context,
                            &resolved,
                        ),
                    },
                ),
        )
    }

    fn set_discovered_models(&self, models: Vec<ModelDescriptor>) {
        self.discovered_models.store(Arc::new(Some(models)));
    }

    fn list_models(&self) -> Vec<ModelDescriptor> {
        let guard = self.discovered_models.load();
        let mut models = match &**guard {
            Some(models) => models.clone(),
            None => self.variant.known_models(&self.model),
        };
        self.learning.overlay(&mut models);
        models
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        let (resp, _) = self.get_models().await?;
        match resp.status().as_u16() {
            200..=299 => Ok(()),
            401 | 403 => Err(ProviderError::AuthenticationFailed),
            // A gateway without `/models` still answered: D4, not an outage.
            code @ (404 | 405) => Err(ProviderError::EndpointUnsupported(code)),
            _ => Err(ProviderError::Other(format!(
                "Health check failed: HTTP {}",
                resp.status()
            ))),
        }
    }

    async fn connectivity_probe(
        &self,
    ) -> Result<crate::domain::ports::ProbeOutcome, ProviderError> {
        use std::time::Instant;
        let start = Instant::now();
        // Non-billable: GET /v1/models (free, idempotent, validates auth).
        // base_url is expected to end with "/v1" (e.g. https://api.openai.com/v1).
        let (resp, _) = self.get_models().await?;
        let latency = start.elapsed();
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed-key adapter on `base_url`, or the variant's default base.
    fn fixed(
        variant: OpenAiCompatibleVariant,
        key: String,
        model: String,
        base_url: Option<String>,
    ) -> Result<OpenAiAdapter, ProviderError> {
        let profile = StaticChatProfile::new(
            &base_url.unwrap_or_else(|| variant.default_base_url().to_string()),
        );
        OpenAiAdapter::new(
            variant,
            ChatCredential::Fixed(SecretString::new(key)),
            model,
            profile,
        )
    }

    #[test]
    fn request_serializes_stream_options_include_usage() {
        // The fix for non-Anthropic token tracking: the request must ask the
        // server for usage data via stream_options.include_usage = true.
        use crate::adapters::openai::types::OpenAiRequest;
        use crate::domain::models::{CompletionOptions, Message, MessageRole};

        let msgs: Vec<Message> = vec![Message {
            role: MessageRole::User,
            content: "hi".to_string(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }];
        let opts = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "gpt-4o".to_string(),
            max_tokens: 4096,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        };
        let req: OpenAiRequest = (&msgs[..], &opts).into();

        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["stream"], true, "streaming is always on");
        assert_eq!(
            json["stream_options"]["include_usage"], true,
            "request must request usage stats"
        );
    }

    #[test]
    fn test_openai_adapter_debug_masks_api_key() {
        let adapter = fixed(
            OpenAiCompatibleVariant::Moonshot,
            "sk-test-secret-key".to_string(),
            "moonshot-v1-auto".to_string(),
            None,
        )
        .unwrap();

        let debug_output = format!("{:?}", adapter);
        assert!(!debug_output.contains("sk-test-secret-key"));
        assert!(debug_output.contains("***"));
        assert!(debug_output.contains("moonshot-v1-auto"));
    }

    #[test]
    fn test_openai_adapter_missing_api_key() {
        let result = fixed(
            OpenAiCompatibleVariant::Moonshot,
            String::new(),
            "moonshot-v1-auto".to_string(),
            None,
        );
        assert!(result.is_err());
        match result.unwrap_err() {
            ProviderError::AuthenticationFailed => {}
            other => panic!("Expected AuthenticationFailed, got {:?}", other),
        }
    }

    #[test]
    fn test_openai_adapter_custom_variant_allows_empty_key() {
        let result = fixed(
            OpenAiCompatibleVariant::Custom {
                provider_id: "local".to_string(),
                display_name: "Local".to_string(),
                context_window: None,
                supports_tools: None,
            },
            String::new(),
            "m".to_string(),
            Some("http://localhost:8080/v1".to_string()),
        );
        assert!(result.is_ok());
    }

    /// Story 22.0b AC3: only the DeepSeek family on a DeepSeek or custom Chat
    /// endpoint is sent its stored thinking back.
    #[test]
    fn only_the_deepseek_family_gets_its_thinking_echoed() {
        let custom = |id: &str| OpenAiCompatibleVariant::Custom {
            provider_id: id.to_string(),
            display_name: id.to_string(),
            context_window: None,
            supports_tools: None,
        };
        let adapter = |variant| {
            fixed(
                variant,
                "key".to_string(),
                "m".to_string(),
                Some("http://localhost:8080/v1".to_string()),
            )
            .unwrap()
        };
        assert!(adapter(OpenAiCompatibleVariant::DeepSeek).echoes_reasoning("deepseek-v4-pro"));
        assert!(adapter(custom("local")).echoes_reasoning("deepseek-r1"));
        assert!(adapter(custom("local")).echoes_reasoning("deepseek-ai/DeepSeek-V4"));
        assert!(!adapter(custom("local")).echoes_reasoning("llama-4"));
        assert!(!adapter(custom("github-copilot")).echoes_reasoning("deepseek-r1"));
        for variant in [
            OpenAiCompatibleVariant::OpenAI,
            OpenAiCompatibleVariant::OpenRouter,
            OpenAiCompatibleVariant::Google,
            OpenAiCompatibleVariant::Moonshot,
        ] {
            assert!(!adapter(variant).echoes_reasoning("deepseek-v4-pro"));
        }
    }

    #[test]
    fn test_openai_adapter_provider_id() {
        let adapter = fixed(
            OpenAiCompatibleVariant::Moonshot,
            "test-key".to_string(),
            "moonshot-v1-auto".to_string(),
            None,
        )
        .unwrap();
        assert_eq!(adapter.provider_id(), "moonshot");
    }

    #[test]
    fn test_openai_adapter_custom_base_url() {
        let adapter = fixed(
            OpenAiCompatibleVariant::Moonshot,
            "test-key".to_string(),
            "moonshot-v1-auto".to_string(),
            Some("https://api.moonshot.cn/v1".to_string()),
        )
        .unwrap();
        let debug = format!("{:?}", adapter);
        assert!(debug.contains("api.moonshot.cn"));
    }

    #[test]
    fn test_api_key_never_in_serialized_output() {
        let key = "sk-super-secret-kimi-key-12345";
        let adapter = fixed(
            OpenAiCompatibleVariant::Moonshot,
            key.to_string(),
            "moonshot-v1-auto".to_string(),
            None,
        )
        .unwrap();

        let debug = format!("{:?}", adapter);
        assert!(!debug.contains(key), "API key leaked in Debug output");
    }

    #[test]
    fn test_set_discovered_models_overlay() {
        let adapter = fixed(
            OpenAiCompatibleVariant::OpenAI,
            "test-key".to_string(),
            "gpt-4o".to_string(),
            None,
        )
        .unwrap();

        let m1 = ModelDescriptor {
            model_id: "m1".to_string(),
            display_name: "M1".to_string(),
            provider_id: "openai".to_string(),
            context_window: 128_000,
            capabilities: std::collections::HashSet::new(),
            pricing_tier: None,
            stale: false,
            wire_model_id: None,
            reasoning: None,
        };
        let m2 = ModelDescriptor {
            model_id: "m2".to_string(),
            display_name: "M2".to_string(),
            provider_id: "openai".to_string(),
            context_window: 128_000,
            capabilities: std::collections::HashSet::new(),
            pricing_tier: None,
            stale: false,
            wire_model_id: None,
            reasoning: None,
        };
        let provider: &dyn StreamingProvider = &adapter;
        provider.set_discovered_models(vec![m1, m2]);
        let models = adapter.list_models();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].model_id, "m1");
        assert_eq!(models[1].model_id, "m2");
    }

    #[test]
    fn test_empty_discovered_models_stays_empty() {
        let adapter = fixed(
            OpenAiCompatibleVariant::OpenAI,
            "test-key".to_string(),
            "gpt-4o".to_string(),
            None,
        )
        .unwrap();

        assert!(!adapter.list_models().is_empty());
        adapter.set_discovered_models(vec![]);
        assert!(adapter.list_models().is_empty());
    }

    #[tokio::test]
    async fn discovery_and_health_classify_auth_and_unsupported_endpoints() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for status in [401, 403, 404, 405] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .and(header("authorization", "Bearer test-key"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let adapter = fixed(
                OpenAiCompatibleVariant::OpenAI,
                "test-key".to_string(),
                "gpt-4o".to_string(),
                Some(format!("{}/v1", server.uri())),
            )
            .unwrap();
            let provider: &dyn StreamingProvider = &adapter;
            let error = provider
                .discover_models(&[], "scope")
                .await
                .unwrap()
                .unwrap_err();
            match status {
                401 | 403 => {
                    assert!(matches!(error, ProviderError::AuthenticationFailed));
                    assert!(matches!(
                        provider.health_check().await,
                        Err(ProviderError::AuthenticationFailed)
                    ));
                }
                _ => {
                    assert!(
                        matches!(error, ProviderError::EndpointUnsupported(code) if code == status)
                    );
                    assert!(matches!(
                        provider.health_check().await,
                        Err(ProviderError::EndpointUnsupported(code)) if code == status
                    ));
                }
            }
        }
    }

    #[tokio::test]
    async fn discovery_returns_sparse_records_over_provider_port() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"data": [{"id": "gpt-sparse", "object": "model"}]}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let adapter = fixed(
            OpenAiCompatibleVariant::OpenAI,
            "test-key".to_string(),
            "gpt-4o".to_string(),
            Some(format!("{}/v1", server.uri())),
        )
        .unwrap();
        let provider: &dyn StreamingProvider = &adapter;
        let models = provider
            .discover_models(&["*".to_string()], "scope")
            .await
            .unwrap()
            .unwrap()
            .records;
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].model_id, "gpt-sparse");
        assert!(models[0].display_name.is_none());
        assert!(models[0].context_window.is_none());
        assert!(models[0].capabilities.is_none());
        assert!(models[0].pricing_tier.is_none());
    }

    /// C-2 AD-3 / C2-01: the persona (system prompt) and message contents never
    /// reach the log, not even with trace logging on: the request is logged by
    /// its size only.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn the_request_trace_never_logs_the_system_prompt_or_messages() {
        use crate::domain::models::{Message, MessageRole};
        use futures::StreamExt as _;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const PERSONA: &str = "C2-PERSONA-TRACE-CANARY-5521";
        const USER: &str = "C2-USER-TRACE-CANARY-9913";
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(format!(
                        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        r#"{"choices":[{"index":0,"delta":{"content":"ok"}}]}"#,
                        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#
                    )),
            )
            .mount(&server)
            .await;
        let adapter = fixed(
            OpenAiCompatibleVariant::OpenAI,
            "test-key".to_string(),
            "gpt-4o".to_string(),
            Some(format!("{}/v1", server.uri())),
        )
        .unwrap();
        let messages = vec![Message {
            role: MessageRole::User,
            content: USER.to_string(),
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
            model: "gpt-4o".to_string(),
            max_tokens: 64,
            system_prompt: PERSONA.to_string(),
            temperature: None,
            tools: vec![],
        };
        let provider: &dyn StreamingProvider = &adapter;
        let stream = provider.stream_completion(messages, options).await.unwrap();
        let _: Vec<_> = stream.collect().await;
        assert!(logs_contain("Sending OpenAI-compatible completion request"));
        assert!(
            logs_contain("Request body encoded"),
            "the size-only trace ran"
        );
        assert!(!logs_contain(PERSONA), "the persona must never be logged");
        assert!(!logs_contain(USER), "message content must never be logged");
    }

    mod tool_call_ordering {
        use super::*;
        use crate::domain::models::{MessageRole, ToolResultMessage, ToolUseMessage};

        fn make_options() -> CompletionOptions {
            CompletionOptions {
                reasoning: Default::default(),
                session_id: None,
                model: "test-model".to_string(),
                max_tokens: 4096,
                system_prompt: String::new(),
                temperature: None,
                tools: vec![],
            }
        }

        #[test]
        fn test_tool_results_emitted_before_user_text() {
            // Reproduce the bug scenario: build_api_messages produces
            // [User, Assistant(tool_uses), User(text + tool_results)]
            // The OpenAI adapter must emit tool messages BEFORE the user text
            // so the API sees: [user, assistant(tool_calls), tool, user]
            let tool_use = ToolUseMessage {
                id: "call_1".to_string(),
                name: "bash".to_string(),
                input: serde_json::json!({"command": "ls"}),
            };
            let tool_result = ToolResultMessage {
                tool_use_id: "call_1".to_string(),
                content: "src/ tests/".to_string(),
                is_error: false,
                images: Vec::new(),
            };

            let messages = [
                Message {
                    role: MessageRole::User,
                    content: "what files are in .?".to_string(),
                    images: vec![],
                    tool_results: vec![],
                    tool_uses: vec![],
                    context_prefix: None,
                    reasoning_content: None,
                    provider_replay: vec![],
                },
                Message {
                    role: MessageRole::Assistant,
                    content: "Let me check".to_string(),
                    images: vec![],
                    tool_results: vec![],
                    tool_uses: vec![tool_use],
                    context_prefix: None,
                    reasoning_content: None,
                    provider_replay: vec![],
                },
                Message {
                    role: MessageRole::User,
                    content: "what about hidden files?".to_string(),
                    images: vec![],
                    tool_results: vec![tool_result],
                    tool_uses: vec![],
                    context_prefix: None,
                    reasoning_content: None,
                    provider_replay: vec![],
                },
            ];

            let request = OpenAiRequest::from((&messages[..], &make_options()));

            assert_eq!(
                request.messages.len(),
                4,
                "expected 4 messages: [user, assistant(tool_calls), tool, user]"
            );

            assert_eq!(request.messages[0].role, "user");
            assert_eq!(request.messages[0].content, "what files are in .?");

            assert_eq!(request.messages[1].role, "assistant");
            assert_eq!(request.messages[1].content, "Let me check");
            let tc = request.messages[1].tool_calls.as_ref().unwrap();
            assert_eq!(tc.len(), 1);
            assert_eq!(tc[0].id, "call_1");

            // Tool message MUST come before the follow-up user text
            assert_eq!(request.messages[2].role, "tool");
            assert_eq!(request.messages[2].tool_call_id.as_deref(), Some("call_1"));
            assert_eq!(request.messages[2].content, "src/ tests/");

            assert_eq!(request.messages[3].role, "user");
            assert_eq!(request.messages[3].content, "what about hidden files?");
        }

        #[test]
        fn test_tool_results_empty_content_skips_text_message() {
            // Reproduce the inner turn loop pattern: User message with empty
            // content and tool_results. The adapter should only emit tool
            // messages (no empty user text message).
            let tool_use = ToolUseMessage {
                id: "call_1".to_string(),
                name: "bash".to_string(),
                input: serde_json::json!({"command": "ls"}),
            };
            let tool_result = ToolResultMessage {
                tool_use_id: "call_1".to_string(),
                content: "src/ tests/".to_string(),
                is_error: false,
                images: Vec::new(),
            };

            let messages = [
                Message {
                    role: MessageRole::User,
                    content: "what files are in .?".to_string(),
                    images: vec![],
                    tool_results: vec![],
                    tool_uses: vec![],
                    context_prefix: None,
                    reasoning_content: None,
                    provider_replay: vec![],
                },
                Message {
                    role: MessageRole::Assistant,
                    content: "Let me check".to_string(),
                    images: vec![],
                    tool_results: vec![],
                    tool_uses: vec![tool_use],
                    context_prefix: None,
                    reasoning_content: None,
                    provider_replay: vec![],
                },
                Message {
                    role: MessageRole::User,
                    content: String::new(), // empty — inner-loop pattern
                    images: vec![],
                    tool_results: vec![tool_result],
                    tool_uses: vec![],
                    context_prefix: None,
                    reasoning_content: None,
                    provider_replay: vec![],
                },
            ];

            let request = OpenAiRequest::from((&messages[..], &make_options()));

            assert_eq!(
                request.messages.len(),
                3,
                "expected 3 messages: [user, assistant(tool_calls), tool] — no empty user"
            );

            assert_eq!(request.messages[0].role, "user");
            assert_eq!(request.messages[1].role, "assistant");
            assert_eq!(request.messages[2].role, "tool");
            assert_eq!(request.messages[2].tool_call_id.as_deref(), Some("call_1"));
        }

        #[test]
        fn test_tool_results_with_error_flag() {
            let tool_use = ToolUseMessage {
                id: "call_err".to_string(),
                name: "broken_tool".to_string(),
                input: serde_json::json!({}),
            };
            let tool_result = ToolResultMessage {
                tool_use_id: "call_err".to_string(),
                content: "command not found".to_string(),
                is_error: true,
                images: Vec::new(),
            };

            let messages = [
                Message {
                    role: MessageRole::Assistant,
                    content: String::new(),
                    images: vec![],
                    tool_results: vec![],
                    tool_uses: vec![tool_use],
                    context_prefix: None,
                    reasoning_content: None,
                    provider_replay: vec![],
                },
                Message {
                    role: MessageRole::User,
                    content: String::new(),
                    images: vec![],
                    tool_results: vec![tool_result],
                    tool_uses: vec![],
                    context_prefix: None,
                    reasoning_content: None,
                    provider_replay: vec![],
                },
            ];

            let request = OpenAiRequest::from((&messages[..], &make_options()));

            assert_eq!(request.messages.len(), 2);
            assert_eq!(request.messages[1].role, "tool");
            assert_eq!(
                request.messages[1].tool_call_id.as_deref(),
                Some("call_err")
            );
            assert!(request.messages[1].content.text().starts_with("Error: "));
        }
    }
}

/// The open path of a 2xx answer, fed real `reqwest::Response`s from a loopback
/// stub (cp-free-2 AD-3).
#[cfg(test)]
mod open_tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TOKEN: &str = "SECRETTOKEN12345";

    async fn answer(template: ResponseTemplate) -> (MockServer, reqwest::Response) {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/a"))
            .respond_with(template)
            .mount(&server)
            .await;
        let response = reqwest::get(format!("{}/a", server.uri())).await.unwrap();
        (server, response)
    }

    fn errors() -> Arc<InBandText> {
        let mut sent = HeaderMap::new();
        sent.insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
        );
        Arc::new(InBandText::new(
            StaticChatProfile::new("http://stub.invalid/v1"),
            sent,
            "m".into(),
            200,
        ))
    }

    async fn open(template: ResponseTemplate) -> Result<Vec<StreamChunk>, String> {
        let (_server, response) = answer(template).await;
        match open_stream(response, errors()).await {
            Ok(stream) => Ok(stream.collect().await),
            Err(ProviderError::Other(text)) => Err(text),
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }

    const FRAME: &str = r#"{"choices":[{"index":0,"delta":{"content":"hi"}}]}"#;
    const STOP: &str = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;

    fn text(chunks: &[StreamChunk]) -> String {
        chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::Text { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn an_empty_body_is_an_error_naming_status_and_content_type() {
        let with_type =
            open(ResponseTemplate::new(200).insert_header("content-type", "text/event-stream"))
                .await
                .unwrap_err();
        assert!(
            with_type.contains("200") && with_type.contains("text/event-stream"),
            "{with_type}"
        );
        assert!(with_type.contains("empty body"), "{with_type}");
        let bare = open(ResponseTemplate::new(200)).await.unwrap_err();
        assert!(bare.contains("no content-type"), "{bare}");
    }

    #[tokio::test]
    async fn a_json_error_body_gives_its_code_and_message_without_the_bearer() {
        let text = open(ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"error":{"message":format!("nope {TOKEN}"),"code":"zz_code"}}),
        ))
        .await
        .unwrap_err();
        assert!(text.contains("zz_code") && text.contains("nope"), "{text}");
        assert!(text.contains("application/json"), "{text}");
        assert!(!text.contains(TOKEN), "{text}");
    }

    #[tokio::test]
    async fn an_html_page_is_a_bounded_control_free_prefix() {
        let page = format!(
            "<title>Blocked</title>\u{1b}[2J\u{7}{TOKEN}{}",
            "x".repeat(5000)
        );
        let text = open(ResponseTemplate::new(200).set_body_raw(page.into_bytes(), "text/html"))
            .await
            .unwrap_err();
        assert!(
            text.contains("Blocked") && text.contains("text/html"),
            "{text}"
        );
        assert!(!text.contains(TOKEN), "{text}");
        assert!(!text.chars().any(char::is_control), "{text:?}");
        assert!(text.chars().count() < 700, "{}", text.chars().count());
    }

    #[tokio::test]
    async fn junk_then_a_frame_and_keep_alives_then_a_frame_are_streams() {
        let body = format!(
            ": keep-alive\n\n: still here\n\nnot sse at all\ndata: {FRAME}\n\ndata: {STOP}\n\n"
        );
        let chunks = open(ResponseTemplate::new(200).set_body_string(body))
            .await
            .unwrap();
        assert_eq!(text(&chunks), "hi", "{chunks:?}");
        assert!(
            matches!(chunks.last(), Some(StreamChunk::TurnComplete { .. })),
            "{chunks:?}"
        );
    }

    #[tokio::test]
    async fn a_sole_unterminated_data_line_is_a_frame() {
        let chunks = open(ResponseTemplate::new(200).set_body_string(format!("data: {FRAME}")))
            .await
            .unwrap();
        assert_eq!(text(&chunks), "hi", "{chunks:?}");
    }

    #[tokio::test]
    async fn a_body_past_the_pre_frame_cap_is_not_read_to_its_frame() {
        let body = format!(
            "{}\ndata: {FRAME}\n\n",
            "x".repeat(PRE_FRAME_CAP + 2 * 1024 * 1024)
        );
        let text = open(ResponseTemplate::new(200).set_body_string(body))
            .await
            .unwrap_err();
        assert!(
            text.contains("200") && text.contains("without a stream event"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_bearer_cut_by_the_capture_end_leaves_no_prefix() {
        let pad = format!(
            "{}{}",
            "é".repeat(100),
            "a".repeat(CAPTURE_CAP - 8 - 1 - 200)
        );
        let body = format!("{pad} {TOKEN} and more text after the token");
        let text = open(ResponseTemplate::new(200).set_body_string(body))
            .await
            .unwrap_err();
        for start in 0..=TOKEN.len() - 8 {
            assert!(!text.contains(&TOKEN[start..start + 8]), "{text}");
        }
    }

    #[test]
    fn a_truncated_capture_drops_the_token_it_cuts() {
        let capture = format!("ééé blocked {}", &TOKEN[..8]).into_bytes();
        let ProviderError::Other(text) =
            zero_event_error(&errors(), Some("text/html"), capture, true)
        else {
            panic!("expected the zero-event error");
        };
        assert!(text.contains("blocked"), "{text}");
        assert!(!text.contains(&TOKEN[..8]), "{text}");
        // Whole (not truncated), the same capture keeps its last word.
        let capture = format!("ééé blocked {}", &TOKEN[..8]).into_bytes();
        let ProviderError::Other(text) =
            zero_event_error(&errors(), Some("text/html"), capture, false)
        else {
            panic!("expected the zero-event error");
        };
        assert!(text.contains(&TOKEN[..8]), "{text}");
    }

    // ── patch round 1 ───────────────────────────────────────────────────────

    type Part = Result<Vec<u8>, String>;

    fn body(parts: Vec<Vec<u8>>) -> futures::stream::Iter<std::vec::IntoIter<Part>> {
        futures::stream::iter(parts.into_iter().map(Ok).collect::<Vec<_>>())
    }

    async fn opened<S>(source: S) -> Result<Vec<StreamChunk>, String>
    where
        S: futures::Stream<Item = Part> + Unpin + Send + 'static,
    {
        match open_chunks(source, Some("text/event-stream".into()), errors()).await {
            Ok(stream) => Ok(tokio::time::timeout(
                std::time::Duration::from_secs(30),
                stream.collect(),
            )
            .await
            .expect("an error ends the stream; nothing may keep it pending")),
            Err(ProviderError::Other(text)) => Err(text),
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }

    #[tokio::test]
    async fn chat_accounting_requires_the_usage_to_be_terminal() {
        const EMPTY_FINISH: &str = r#"{"choices":[{"index":0,"delta":{},"finish_reason":""}]}"#;
        let usage = r#"{"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":1}}"#;
        for (frames, observed_display, observed_terminal) in [
            (vec![usage, FRAME, STOP, "[DONE]"], false, false),
            (vec![FRAME, usage], false, false),
            (vec![FRAME, EMPTY_FINISH, usage], false, false),
            (vec![FRAME, STOP, usage], true, false),
            (vec![FRAME, usage, "[DONE]"], false, true),
        ] {
            let sequence = frames
                .into_iter()
                .map(|f| format!("data: {f}\n\n"))
                .collect::<String>();
            let chunks = opened(body(vec![sequence.into_bytes()])).await.unwrap();
            assert_eq!(text(&chunks), "hi");
            let display: Vec<_> = chunks
                .iter()
                .filter_map(|c| match c {
                    StreamChunk::Usage { usage, .. } => Some(usage.counters_observed),
                    _ => None,
                })
                .collect();
            assert_eq!(display, [observed_display]);
            assert_eq!(
                chunks.iter().any(|c| matches!(c,
                    StreamChunk::AccountingUsage { usage } if usage.counters_observed
                        && usage.input_tokens == 7 && usage.output_tokens == 1
                )),
                observed_terminal
            );
        }
    }

    #[tokio::test]
    async fn chat_open_counts_ambiguous_retries_but_not_rate_limit_denials() {
        use crate::adapters::provider::request_profile::RequestProfile;
        use crate::adapters::responses::transport::test_support::{options, user};

        #[derive(Debug)]
        struct RetryingChat(String);
        impl RequestProfile for RetryingChat {
            fn base_url(&self, _: &Resolved) -> Result<String, ProviderError> {
                Ok(self.0.clone())
            }
            fn retry(&self) -> Option<&'static http_retry::HttpRetryPolicy> {
                Some(&http_retry::OPENAI_WIRE)
            }
        }
        impl ChatProfile for RetryingChat {}

        let server = MockServer::start().await;
        for (status, priority) in [(503, 1), (429, 2)] {
            Mock::given(method("POST"))
                .and(path("/chat/completions"))
                .respond_with(ResponseTemplate::new(status).insert_header("retry-after", "0"))
                .with_priority(priority)
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!("data: {FRAME}\n\ndata: {STOP}\n\n")),
            )
            .mount(&server)
            .await;
        let adapter = OpenAiAdapter::new(
            OpenAiCompatibleVariant::OpenAI,
            ChatCredential::Fixed(SecretString::new(TOKEN.into())),
            "m".into(),
            Arc::new(RetryingChat(server.uri())),
        )
        .unwrap();
        let chunks = adapter
            .stream_completion(vec![user("hi")], options("m"))
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
        assert!(matches!(
            chunks.as_slice(),
            [
                StreamChunk::AccountingRetry { usage: None },
                StreamChunk::Text { .. },
                StreamChunk::TurnComplete { .. },
            ]
        ));
    }

    /// CP2-R4: a chunk crossing the cap is fed only up to it; a frame that
    /// completes after the boundary does not count.
    #[tokio::test]
    async fn a_single_chunk_crossing_the_cap_with_its_first_frame_after_it_is_rejected() {
        let mut chunk = "x".repeat(PRE_FRAME_CAP - 5).into_bytes();
        chunk.extend_from_slice(format!("\ndata: {FRAME}\n\n").as_bytes());
        let text = opened(body(vec![chunk])).await.unwrap_err();
        assert!(text.contains("without a stream event"), "{text}");
    }

    /// CP2-R4: a first frame inside the allowance is kept, and the remainder of
    /// the same chunk still streams.
    #[tokio::test]
    async fn a_single_chunk_crossing_the_cap_with_its_first_frame_inside_it_streams_the_rest() {
        let mut chunk = format!("data: {FRAME}\n\n").into_bytes();
        chunk.extend_from_slice("x".repeat(PRE_FRAME_CAP).as_bytes());
        chunk.extend_from_slice(format!("\ndata: {STOP}\n\n").as_bytes());
        let chunks = opened(body(vec![chunk])).await.unwrap();
        assert_eq!(text(&chunks), "hi", "{chunks:?}");
        assert!(
            matches!(chunks.last(), Some(StreamChunk::TurnComplete { .. })),
            "{chunks:?}"
        );
    }

    /// CP2-R2: tool call, error, `[DONE]` is the Error alone, and an error
    /// followed by a body that never ends does not keep the stream pending.
    #[tokio::test]
    async fn an_error_ends_the_stream_without_the_tool_and_without_waiting_for_the_body() {
        let tool = r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"Bash","arguments":"{}"}}]}}]}"#;
        let sequence = format!(
            "data: {tool}\n\ndata: {{\"error\":{{\"message\":\"request rejected\"}}}}\n\ndata: [DONE]\n\n"
        );
        let chunks = opened(body(vec![sequence.into_bytes()])).await.unwrap();
        assert_eq!(chunks.len(), 1, "{chunks:?}");
        assert!(
            matches!(&chunks[0], StreamChunk::Error { .. }),
            "{chunks:?}"
        );

        let held = body(vec![
            b"data: {\"error\":{\"message\":\"request rejected\"}}\n\n".to_vec(),
        ])
        .chain(futures::stream::pending::<Part>());
        let chunks = opened(Box::pin(held)).await.unwrap();
        assert_eq!(chunks.len(), 1, "{chunks:?}");

        // An error in a later chunk ends the stream the same way.
        let held = body(vec![
            format!("data: {FRAME}\n\n").into_bytes(),
            b"data: {\"error\":{\"message\":\"request rejected\"}}\n\n".to_vec(),
        ])
        .chain(futures::stream::pending::<Part>());
        let chunks = opened(Box::pin(held)).await.unwrap();
        assert_eq!(text(&chunks), "hi", "{chunks:?}");
        assert!(
            matches!(chunks.last(), Some(StreamChunk::Error { .. })),
            "{chunks:?}"
        );
    }

    /// CP2-R1: a credential split by an escape sequence is rebuilt by the
    /// normaliser, so it is removed after normalising, in code, message and body.
    #[test]
    fn an_escape_split_credential_does_not_survive_normalising() {
        let split = format!("{}\u{1b}[0m{}", &TOKEN[..6], &TOKEN[6..]);
        let capture = format!("<html>{split}</html>").into_bytes();
        let ProviderError::Other(text) = zero_event_error(&errors(), None, capture, false) else {
            panic!("expected the zero-event error");
        };
        assert!(
            !text.contains(TOKEN) && !text.contains(&TOKEN[..6]),
            "{text}"
        );
        let capture = serde_json::json!({"error":{"code":split,"message":format!("m {split}")}})
            .to_string()
            .into_bytes();
        let ProviderError::Other(text) = zero_event_error(&errors(), None, capture, false) else {
            panic!("expected the zero-event error");
        };
        assert!(
            !text.contains(TOKEN) && !text.contains(&TOKEN[..6]),
            "{text}"
        );
    }

    /// CP2-R6: code and message share ONE 500-character bound.
    #[test]
    fn code_and_message_share_one_bound() {
        let capture =
            serde_json::json!({"error":{"code":"c".repeat(600),"message":"m".repeat(600)}})
                .to_string()
                .into_bytes();
        let ProviderError::Other(long) =
            zero_event_error(&errors(), Some("application/json"), capture, false)
        else {
            panic!("expected the zero-event error");
        };
        let ProviderError::Other(empty) =
            zero_event_error(&errors(), Some("application/json"), Vec::new(), false)
        else {
            panic!("expected the zero-event error");
        };
        let fixed = empty.chars().count() - "empty body".len();
        assert_eq!(
            long.chars().count(),
            fixed + crate::adapters::auth::PROVIDER_TEXT_CAP,
            "{long}"
        );
        // Short code and message stay whole.
        let capture = br#"{"error":{"code":"zz","message":"nope"}}"#.to_vec();
        let ProviderError::Other(short) = zero_event_error(&errors(), None, capture, false) else {
            panic!("expected the zero-event error");
        };
        assert!(short.ends_with("zz: nope"), "{short}");
    }

    /// CP2-R3: the zero-event WARN logs only the safe text: a valid
    /// content-type value carrying the bearer never reaches the log.
    #[tokio::test]
    #[tracing_test::traced_test]
    async fn the_zero_event_warning_never_logs_the_bearer_from_a_header() {
        let template = ResponseTemplate::new(200)
            .insert_header("content-type", format!("text/html; diagnostic={TOKEN}"));
        let shown = open(template).await.unwrap_err();
        assert!(!shown.contains(TOKEN), "{shown}");
        assert!(logs_contain("Chat answer carried no stream event"));
        assert!(!logs_contain(TOKEN));
    }

    /// 22-0a AC5: within one choice/delta Chat emits `Thinking` before `Text`,
    /// whatever the JSON member order; across deltas arrival order holds.
    /// Entered through `stream_completion` over a loopback SSE server.
    mod ac5_sibling_order {
        use super::*;
        use futures::StreamExt as _;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        /// Serve `frames` as one SSE answer, stream it through the production
        /// adapter, and return the public chunks plus the request the server saw.
        async fn stream(frames: &[&str]) -> (Vec<StreamChunk>, serde_json::Value) {
            let server = MockServer::start().await;
            let body: String = frames
                .iter()
                .map(|f| format!("data: {f}\n\n"))
                .chain(std::iter::once("data: [DONE]\n\n".to_string()))
                .collect();
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .insert_header("content-type", "text/event-stream")
                        .set_body_string(body),
                )
                .mount(&server)
                .await;
            let adapter = OpenAiAdapter::new(
                OpenAiCompatibleVariant::OpenAI,
                ChatCredential::Fixed(SecretString::new(TOKEN.into())),
                "m".to_string(),
                StaticChatProfile::new(&format!("{}/v1", server.uri())),
            )
            .unwrap();
            let chunks = adapter
                .stream_completion(
                    vec![crate::adapters::responses::transport::test_support::user(
                        "hi",
                    )],
                    crate::adapters::responses::transport::test_support::options("m"),
                )
                .await
                .unwrap()
                .collect::<Vec<_>>()
                .await;
            let requests = server.received_requests().await.unwrap();
            assert_eq!(requests.len(), 1, "the production request was observed");
            let request: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
            (chunks, request)
        }

        /// `T:body`, `X:body`, `U:name:input`, `END:stop` per public chunk.
        fn shape(chunks: &[StreamChunk]) -> Vec<String> {
            chunks
                .iter()
                .map(|c| match c {
                    StreamChunk::Thinking { content, .. } => format!("T:{content}"),
                    StreamChunk::Text { content, .. } => format!("X:{content}"),
                    StreamChunk::ToolUse { id, name, input } => {
                        format!("U:{id}:{name}:{input}")
                    }
                    StreamChunk::TurnComplete { stop_reason, .. } => format!("END:{stop_reason:?}"),
                    other => panic!("unexpected chunk {other:?}"),
                })
                .collect()
        }

        const STOP: &str = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;

        #[tokio::test]
        async fn simultaneous_siblings_emit_thinking_first_in_either_json_order() {
            for delta in [
                r#"{"content":"ANSWER","reasoning_content":"THOUGHT"}"#,
                r#"{"reasoning_content":"THOUGHT","content":"ANSWER"}"#,
            ] {
                let frame = format!(r#"{{"choices":[{{"index":0,"delta":{delta}}}]}}"#);
                let (chunks, _) = stream(&[&frame, STOP]).await;
                assert_eq!(
                    shape(&chunks),
                    ["T:THOUGHT", "X:ANSWER", "END:EndTurn"],
                    "{delta}"
                );
            }
        }

        #[tokio::test]
        async fn empty_or_omitted_siblings_emit_nothing() {
            let frames = [
                r#"{"choices":[{"index":0,"delta":{"content":"","reasoning_content":"R"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"X1","reasoning_content":""}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"content":"X2"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"reasoning_content":"R2"}}]}"#,
                STOP,
            ];
            let (chunks, _) = stream(&frames).await;
            assert_eq!(
                shape(&chunks),
                ["T:R", "X:X1", "X:X2", "T:R2", "END:EndTurn"]
            );
        }

        #[tokio::test]
        async fn text_in_an_earlier_delta_precedes_thinking_in_a_later_one() {
            let frames = [
                r#"{"choices":[{"index":0,"delta":{"content":"EARLY"}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"reasoning_content":"LATE"}}]}"#,
                STOP,
            ];
            let (chunks, _) = stream(&frames).await;
            assert_eq!(shape(&chunks), ["X:EARLY", "T:LATE", "END:EndTurn"]);
        }

        #[tokio::test]
        async fn mixed_tool_fragments_keep_index_order_and_finish_semantics() {
            let frames = [
                r#"{"choices":[{"index":0,"delta":{"content":"ANSWER","reasoning_content":"THOUGHT","tool_calls":[{"index":1,"id":"c1","function":{"name":"second","arguments":"{\"b\":"}}]}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"c0","function":{"name":"first","arguments":"{\"a\":1}"}}]}}]}"#,
                r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"function":{"arguments":"2}"}}]}}]}"#,
                r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            ];
            let (chunks, request) = stream(&frames).await;
            assert_eq!(
                shape(&chunks),
                [
                    "T:THOUGHT",
                    "X:ANSWER",
                    r#"U:c0:first:{"a":1}"#,
                    r#"U:c1:second:{"b":2}"#,
                    "END:ToolUse",
                ]
            );
            // The loopback server saw the real production request, unchanged by
            // the ordering rule: a streaming chat completion for the model.
            assert_eq!(request["model"], "m");
            assert_eq!(request["stream"], true);
        }
    }
}
#[cfg(test)]
mod negotiation_tests {
    //! Story 22.1b through the real Chat adapter against a loopback server: the
    //! correction ladder, the budget, learning only after an accepted send, reuse
    //! without a rejection, expiry-by-store, and cancellation.

    use std::sync::Arc;
    use std::time::Duration;

    use futures::StreamExt as _;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;
    use crate::adapters::effort_store::LearnedStore;
    use crate::domain::models::reasoning::{Adjustment, CapabilitySource, Effort, Reasoning};
    use crate::domain::models::{Message, MessageRole};

    const SSE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\ndata: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    fn o1(rejected: &str, list: &str) -> serde_json::Value {
        serde_json::json!({"error": {"message": format!(
        "Unsupported value: 'reasoning_effort' does not support '{rejected}' with this model. Supported values are: {list}."
    ), "type": "invalid_request_error", "param": "reasoning_effort", "code": "unsupported_value"}})
    }

    fn ok() -> ResponseTemplate {
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(SSE)
    }

    /// Replays `answers` in order, then the last one; records every request body.
    struct Script {
        answers: Vec<ResponseTemplate>,
        bodies: Arc<parking_lot::Mutex<Vec<serde_json::Value>>>,
    }

    impl Respond for Script {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let mut bodies = self.bodies.lock();
            bodies.push(serde_json::from_slice(&request.body).unwrap());
            let index = (bodies.len() - 1).min(self.answers.len() - 1);
            self.answers[index].clone()
        }
    }

    type Bodies = Arc<parking_lot::Mutex<Vec<serde_json::Value>>>;

    async fn serve(answers: Vec<ResponseTemplate>) -> (MockServer, Bodies) {
        let server = MockServer::start().await;
        let bodies: Bodies = Arc::default();
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(Script {
                answers,
                bodies: bodies.clone(),
            })
            .mount(&server)
            .await;
        (server, bodies)
    }

    fn adapter(server: &MockServer, store: &Arc<LearnedStore>) -> OpenAiAdapter {
        OpenAiAdapter::new(
            OpenAiCompatibleVariant::OpenAI,
            ChatCredential::Fixed(SecretString::new("test-key".to_string())),
            "gpt-x".to_string(),
            StaticChatProfile::new(&format!("{}/v1", server.uri())),
        )
        .unwrap()
        .with_learned_store(store.clone())
    }

    fn options(reasoning: Reasoning) -> CompletionOptions {
        CompletionOptions {
            reasoning,
            session_id: None,
            model: "gpt-x".into(),
            max_tokens: 64,
            system_prompt: String::new(),
            temperature: Some(0.3),
            tools: vec![],
        }
    }

    fn user() -> Vec<Message> {
        vec![Message {
            role: MessageRole::User,
            content: "hi".into(),
            images: vec![],
            tool_results: vec![],
            tool_uses: vec![],
            context_prefix: None,
            reasoning_content: None,
            provider_replay: vec![],
        }]
    }

    async fn run(
        adapter: &OpenAiAdapter,
        reasoning: Reasoning,
    ) -> Result<Vec<StreamChunk>, ProviderError> {
        let stream = adapter
            .stream_completion(user(), options(reasoning))
            .await?;
        Ok(stream.collect().await)
    }

    fn efforts(bodies: &Bodies) -> Vec<Option<String>> {
        bodies
            .lock()
            .iter()
            .map(|b| b["reasoning_effort"].as_str().map(str::to_owned))
            .collect()
    }

    fn notice(chunks: &[StreamChunk]) -> Option<ReasoningNotice> {
        chunks.iter().find_map(|c| match c {
            StreamChunk::Notice { notice } => Some(*notice),
            _ => None,
        })
    }

    use crate::domain::models::reasoning::ReasoningNotice;

    #[tokio::test]
    async fn story22_1b_a_listed_rejection_is_corrected_learned_once_and_reused() {
        let rejection = ResponseTemplate::new(400).set_body_json(o1(
            "minimal",
            "'none', 'low', 'medium', 'high', and 'xhigh'",
        ));
        let (server, bodies) = serve(vec![rejection, ok(), ok()]).await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("effort_learned.json");
        let store = Arc::new(LearnedStore::open(Some(file.clone())));
        let adapter = adapter(&server, &store);

        let chunks = run(&adapter, Reasoning::Effort(Effort::Minimal))
            .await
            .unwrap();
        // One rejection, one corrected send: low, with temperature restored by the rebuild
        // only where an effort tier does not suppress it (low still does).
        assert_eq!(
            efforts(&bodies),
            [Some("minimal".into()), Some("low".into())]
        );
        assert!(bodies.lock()[1].get("temperature").is_none());
        // One notice, fixed text, no provider words.
        let notice = notice(&chunks).expect("a newly learned fact is announced");
        assert_eq!(notice.adjustment, Adjustment::ProviderListedLevels);
        assert_eq!(
            (notice.requested, notice.effective),
            (
                Reasoning::Effort(Effort::Minimal),
                Reasoning::Effort(Effort::Low)
            )
        );
        assert!(
            !notice.text().contains("Supported values"),
            "{}",
            notice.text()
        );
        assert!(chunks.iter().any(|c| matches!(c, StreamChunk::Text { .. })));

        // The learned fact is the model's capability now (source Learned) ...
        let listed = adapter.list_models();
        let row = listed.iter().find(|m| m.model_id == "gpt-x");
        assert!(
            row.is_none(),
            "the bundled listing does not carry the test model"
        );
        let mut probe = vec![crate::domain::models::ModelDescriptor {
            model_id: "gpt-x".into(),
            display_name: "x".into(),
            provider_id: "openai".into(),
            context_window: 1,
            capabilities: Default::default(),
            pricing_tier: None,
            stale: false,
            wire_model_id: None,
            reasoning: None,
        }];
        adapter.overlay_learned(&mut probe);
        let fact = probe[0]
            .reasoning
            .expect("learned fact overlays the listing");
        assert_eq!(fact.source, CapabilitySource::Learned);

        // ... so a request resolved against it never meets the rejection again.
        let resolved = crate::domain::models::reasoning::resolve_for_model(
            Reasoning::Effort(Effort::Minimal),
            Some(fact),
            None,
        );
        assert_eq!(resolved.effective, Reasoning::Effort(Effort::Low));
        run(&adapter, resolved.effective).await.unwrap();
        assert_eq!(efforts(&bodies).len(), 3, "one request, no rejection");

        // It survives a restart (a new store over the same file).
        let reopened = Arc::new(LearnedStore::open(Some(file)));
        let adapter = self::adapter(&server, &reopened);
        let mut probe2 = probe;
        probe2[0].reasoning = None;
        adapter.overlay_learned(&mut probe2);
        assert_eq!(
            probe2[0].reasoning.unwrap().source,
            CapabilitySource::Learned
        );
    }

    #[tokio::test]
    async fn story22_1b_the_budget_is_two_corrections_then_the_original_error_surfaces() {
        let narrowing = vec![
            ResponseTemplate::new(400).set_body_json(o1("minimal", "'low', 'medium', and 'high'")),
            ResponseTemplate::new(400).set_body_json(o1("low", "'medium' and 'high'")),
            ResponseTemplate::new(400).set_body_json(o1("medium", "'high'")),
        ];
        let (server, bodies) = serve(narrowing).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = adapter(&server, &store);
        let result = run(&adapter, Reasoning::Effort(Effort::Minimal)).await;
        assert!(result.is_err(), "the third rejection is final");
        assert_eq!(
            efforts(&bodies),
            [
                Some("minimal".into()),
                Some("low".into()),
                Some("medium".into())
            ],
            "1 send + 2 corrections, no more"
        );
        assert!(
            store.is_empty(),
            "nothing is learned from a send that was never accepted"
        );
    }

    #[tokio::test]
    async fn story22_1b_never_match_classes_send_once_and_learn_nothing() {
        for (status, body) in [
            (
                400,
                serde_json::json!({"error":{"message":"maximum context length exceeded","code":"context_length_exceeded"}}),
            ),
            (
                400,
                serde_json::json!({"error":{"message":"You exceeded your current quota","type":"insufficient_quota"}}),
            ),
            (
                400,
                serde_json::json!({"error":{"message":"Unsupported value: 'none' is not supported. Supported values are: 'auto', 'required'.","param":"tool_choice"}}),
            ),
            (
                401,
                serde_json::json!({"error":{"message":"Incorrect API key"}}),
            ),
        ] {
            let (server, bodies) = serve(vec![
                ResponseTemplate::new(status).set_body_json(body.clone()),
            ])
            .await;
            let store = Arc::new(LearnedStore::open(None));
            let adapter = adapter(&server, &store);
            let result = tokio::time::timeout(
                Duration::from_secs(20),
                run(&adapter, Reasoning::Effort(Effort::High)),
            )
            .await
            .expect("no retry loop");
            assert!(result.is_err(), "{status} {body}");
            // A negotiation resend would be a body without the effort field.
            assert!(
                efforts(&bodies)
                    .iter()
                    .all(|e| e.as_deref() == Some("high")),
                "{status}: no corrected body was ever sent: {:?}",
                efforts(&bodies)
            );
            assert!(store.is_empty(), "{status}");
        }
    }

    #[tokio::test]
    async fn story22_1b_an_unknown_model_is_resent_without_effort_and_learns_only_on_success() {
        // Success: the resend without the control is accepted.
        let bad = ResponseTemplate::new(400)
            .set_body_json(serde_json::json!({"error":{"message":"Invalid request"}}));
        let (server, bodies) = serve(vec![bad.clone(), ok()]).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = adapter(&server, &store);
        let chunks = run(&adapter, Reasoning::Effort(Effort::High))
            .await
            .unwrap();
        assert_eq!(efforts(&bodies), [Some("high".into()), None]);
        // The rebuild restores what the tier had suppressed.
        assert_eq!(bodies.lock()[1]["temperature"], 0.3_f32);
        assert_eq!(
            notice(&chunks).unwrap().adjustment,
            Adjustment::ProviderRejectedEffort
        );
        assert!(
            store.is_empty(),
            "an inference from an unattributed 400 is request-local, never persisted"
        );

        // Failure: the resend fails too, so the original error surfaces and nothing is learned.
        let (server, bodies) = serve(vec![bad]).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = self::adapter(&server, &store);
        assert!(
            run(&adapter, Reasoning::Effort(Effort::High))
                .await
                .is_err()
        );
        assert_eq!(efforts(&bodies), [Some("high".into()), None]);
        assert!(
            store.is_empty(),
            "an inferred fact needs an accepted resend"
        );
    }

    #[tokio::test]
    async fn story22_1b_default_and_off_are_never_negotiated() {
        for reasoning in [Reasoning::ModelDefault, Reasoning::Off] {
            let bad = ResponseTemplate::new(400)
                .set_body_json(serde_json::json!({"error":{"message":"Invalid request"}}));
            let (server, bodies) = serve(vec![bad]).await;
            let store = Arc::new(LearnedStore::open(None));
            let adapter = adapter(&server, &store);
            assert!(run(&adapter, reasoning).await.is_err());
            assert_eq!(bodies.lock().len(), 1, "{reasoning:?}: one send");
            assert!(store.is_empty());
        }
    }

    #[tokio::test]
    async fn story22_1b_dropping_the_request_mid_negotiation_sends_nothing_further() {
        let rejection = ResponseTemplate::new(400).set_body_json(o1("minimal", "'low' and 'high'"));
        let stalled = ok().set_delay(Duration::from_secs(30));
        let (server, bodies) = serve(vec![rejection, stalled]).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = adapter(&server, &store);
        // The turn is cancelled while the corrected send is in flight.
        let cancelled = tokio::time::timeout(
            Duration::from_millis(500),
            run(&adapter, Reasoning::Effort(Effort::Minimal)),
        )
        .await;
        assert!(cancelled.is_err(), "the corrected send was still pending");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(bodies.lock().len(), 2, "no third send after the cancel");
        assert!(store.is_empty(), "a send that never opened teaches nothing");
    }

    #[tokio::test]
    async fn story22_1b_an_incomplete_rejection_body_is_never_corrected() {
        let mut body = o1("minimal", "'low' and 'high'").to_string();
        body.push_str(&" ".repeat(crate::adapters::provider::http_retry::MAX_ERROR_BODY * 2));
        let rejection = ResponseTemplate::new(400).set_body_string(body);
        let (server, bodies) = serve(vec![rejection]).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = adapter(&server, &store);
        assert!(
            run(&adapter, Reasoning::Effort(Effort::Minimal))
                .await
                .is_err()
        );
        assert_eq!(bodies.lock().len(), 1, "a truncated body is no evidence");
        assert!(store.is_empty());
    }

    #[tokio::test]
    async fn story22_1b_an_abort_cancels_the_open_and_nothing_is_sent_after_it() {
        let stalled = ok().set_delay(Duration::from_secs(30));
        let (server, bodies) = serve(vec![stalled]).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = Arc::new(adapter(&server, &store));
        let task = tokio::spawn({
            let adapter = adapter.clone();
            async move { run(&adapter, Reasoning::Effort(Effort::Minimal)).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        adapter.abort().await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("the abort ended the request")
            .unwrap();
        assert!(
            matches!(result, Err(ProviderError::Cancelled)),
            "{result:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(bodies.lock().len(), 1);
    }

    #[tokio::test]
    async fn story22_1b_nothing_is_negotiated_after_the_first_committed_chunk() {
        // A 200 stream that errors after content is committed: the answer is partial,
        // and the request is not replayed as an effort correction.
        let committed = ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(format!(
            "data: {}\n\ndata: {}\n\n",
            r#"{"choices":[{"index":0,"delta":{"content":"partial"}}]}"#,
            r#"{"error":{"message":"Unsupported value: 'reasoning_effort' does not support 'high' with this model. Supported values are: 'low'.","param":"reasoning_effort"}}"#
        ));
        let (server, bodies) = serve(vec![committed]).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = adapter(&server, &store);
        let _ = run(&adapter, Reasoning::Effort(Effort::High)).await;
        assert_eq!(bodies.lock().len(), 1);
        assert!(store.is_empty());
    }

    // ── Story 22.4: the named Chat dialects through the adapter ────────────

    fn named(
        server: &MockServer,
        store: &Arc<LearnedStore>,
        dialect: EffortDialect,
    ) -> OpenAiAdapter {
        OpenAiAdapter::new(
            OpenAiCompatibleVariant::Custom {
                provider_id: "gateway".into(),
                display_name: "gateway".into(),
                context_window: None,
                supports_tools: None,
            },
            ChatCredential::Fixed(SecretString::new("test-key".to_string())),
            "gpt-x".to_string(),
            StaticChatProfile::new(&format!("{}/v1", server.uri())),
        )
        .unwrap()
        .with_effort_dialect(dialect)
        .with_learned_store(store.clone())
    }

    use crate::domain::models::EffortDialect;

    #[tokio::test]
    async fn story22_4_a_named_dialect_reaches_the_wire_and_a_rejection_naming_it_drops_it() {
        let rejection = ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": {
            "message": "Unsupported parameter: 'thinking' is not supported by this model.",
            "type": "invalid_request_error", "param": "thinking"}}));
        let (server, bodies) = serve(vec![rejection, ok()]).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = named(&server, &store, EffortDialect::Zai);
        let chunks = run(&adapter, Reasoning::Effort(Effort::High))
            .await
            .unwrap();
        let sent = bodies.lock().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["thinking"], serde_json::json!({"type": "enabled"}));
        assert!(
            sent[0].get("reasoning_effort").is_none(),
            "no other dialect's field"
        );
        assert!(sent[1].get("thinking").is_none());
        assert_eq!(
            notice(&chunks).map(|n| n.adjustment),
            Some(Adjustment::ProviderRejectedEffort)
        );
        // `off` is never negotiated: a rejection of it is the original error.
        let (server, bodies) = serve(vec![ResponseTemplate::new(400).set_body_json(
            serde_json::json!({"error": {"message": "bad", "param": "thinking"}}),
        )])
        .await;
        let adapter = named(&server, &store, EffortDialect::Zai);
        assert!(run(&adapter, Reasoning::Off).await.is_err());
        assert_eq!(bodies.lock().len(), 1);
        assert_eq!(
            bodies.lock()[0]["thinking"],
            serde_json::json!({"type": "disabled"})
        );
    }

    #[tokio::test]
    async fn story22_4_dashscope_attributes_a_rejection_to_its_own_field_only() {
        // A rejection naming another field (`reasoning_effort`) is not DashScope's.
        let other = ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": {
            "message": "bad param", "param": "reasoning_effort"}}));
        let (server, bodies) = serve(vec![other]).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = named(&server, &store, EffortDialect::DashScope);
        assert!(run(&adapter, Reasoning::Effort(Effort::Low)).await.is_err());
        assert_eq!(bodies.lock().len(), 1);
        assert_eq!(bodies.lock()[0]["enable_thinking"], true);
    }

    #[test]
    fn story22_4_the_gate_follows_the_dialect_each_variant_carries() {
        let gate = |variant| {
            OpenAiAdapter::new(
                variant,
                ChatCredential::Fixed(SecretString::new("k".to_string())),
                "m".to_string(),
                StaticChatProfile::new("http://127.0.0.1:1/v1"),
            )
            .unwrap()
            .effort_gate("m")
        };
        // A kind alone carries no dialect: DeepSeek's and Moonshot's come from an
        // authorized entry (`with_effort_dialect`).
        for variant in [
            OpenAiCompatibleVariant::DeepSeek,
            OpenAiCompatibleVariant::Moonshot,
        ] {
            assert_eq!(gate(variant), Some(Adjustment::NotYetSupported));
        }
        // Google's compatibility endpoint carries no dialect yet: nothing is sent, and it says so.
        assert_eq!(
            gate(OpenAiCompatibleVariant::Google),
            Some(Adjustment::NotYetSupported)
        );
    }

    fn deepseek() -> OpenAiAdapter {
        OpenAiAdapter::new(
            OpenAiCompatibleVariant::DeepSeek,
            ChatCredential::Fixed(SecretString::new("k".to_string())),
            "deepseek-v4-pro".to_string(),
            StaticChatProfile::new("http://127.0.0.1:1/v1"),
        )
        .unwrap()
        .with_effort_dialect(EffortDialect::DeepSeek)
    }

    fn key() -> Resolved {
        Resolved {
            source: AuthSource::Runtime,
            auth: ResolvedAuth::ApiKey(SecretString::new("k".into())),
            row: None,
            identity: None,
        }
    }

    /// The Chat body of `messages` sent to the DeepSeek adapter with tools in play.
    fn deepseek_body(messages: &[Message], reasoning: Reasoning) -> serde_json::Value {
        let mut opts = options(reasoning);
        opts.tools = vec![crate::domain::models::ToolDefinition {
            name: "t".into(),
            description: "d".into(),
            input_schema: serde_json::json!({"type": "object"}),
            parallel_safe: false,
        }];
        opts.model = "deepseek-v4-pro".into();
        let attempt = deepseek().attempt(&key(), messages, &opts).unwrap();
        serde_json::from_slice(attempt.request.body().unwrap().as_bytes().unwrap()).unwrap()
    }

    /// An assistant turn with thinking `T`, stamped (or not) with an origin.
    fn thought(origin: Option<crate::domain::models::ProviderReplayItem>) -> Vec<Message> {
        let mut assistant = user().remove(0);
        assistant.role = MessageRole::Assistant;
        assistant.content = "a".into();
        assistant.reasoning_content = Some("T".into());
        assistant.provider_replay = origin.into_iter().collect();
        vec![user().remove(0), assistant]
    }

    fn own_origin() -> crate::domain::models::ProviderReplayItem {
        let scope = deepseek().reasoning_scope("http://127.0.0.1:1/v1", &key());
        crate::domain::models::ProviderReplayItem::reasoning_origin(
            "deepseek",
            "deepseek-v4-pro",
            &scope,
            "T",
        )
    }

    #[test]
    fn story22_4_deepseek_tools_carry_every_prior_reasoning_content_whatever_the_effort() {
        // The all-turn replay the dialect requires is the 22.0b echo, under this
        // request's own origin; a tier does not turn it off.
        for reasoning in [
            Reasoning::ModelDefault,
            Reasoning::Effort(Effort::High),
            Reasoning::Off,
        ] {
            let body = deepseek_body(&thought(Some(own_origin())), reasoning);
            assert_eq!(
                body["messages"][1]["reasoning_content"], "T",
                "{reasoning:?}"
            );
        }
        let high = deepseek_body(
            &thought(Some(own_origin())),
            Reasoning::Effort(Effort::High),
        );
        assert_eq!(high["thinking"], serde_json::json!({"type": "enabled"}));
        assert_eq!(high["reasoning_effort"], "high");
    }

    #[test]
    fn story22_4_thinking_leaves_only_for_the_origin_that_produced_it() {
        use crate::domain::models::ProviderReplayItem as Item;
        let sent = |origin: Option<Item>| {
            deepseek_body(&thought(origin), Reasoning::ModelDefault)["messages"][1]
                .get("reasoning_content")
                .is_some()
        };
        assert!(sent(Some(own_origin())));
        // Unmarked history (an Ollama `deepseek-r1` turn, or a session from before
        // origins) sends no thinking, whatever the model's name.
        assert!(!sent(None));
        // Another endpoint, credential, model or provider is another origin.
        let scope = deepseek().reasoning_scope("http://127.0.0.1:1/v1", &key());
        let other_key = Resolved {
            auth: ResolvedAuth::ApiKey(SecretString::new("other".into())),
            ..key()
        };
        let other_credential = deepseek().reasoning_scope("http://127.0.0.1:1/v1", &other_key);
        let other_endpoint = deepseek().reasoning_scope("http://127.0.0.1:2/v1", &key());
        assert_ne!(scope, other_credential);
        assert_ne!(scope, other_endpoint);
        for stamped in [
            Item::reasoning_origin("deepseek", "deepseek-v4-pro", &other_credential, "T"),
            Item::reasoning_origin("deepseek", "deepseek-v4-pro", &other_endpoint, "T"),
            Item::reasoning_origin("deepseek", "deepseek-r1", &scope, "T"),
            Item::reasoning_origin("ollama", "deepseek-v4-pro", &scope, "T"),
        ] {
            assert!(!sent(Some(stamped)));
        }
        // An unscoped marker (the field absent) never matches.
        let mut unscoped = own_origin();
        unscoped.scope = None;
        assert!(!sent(Some(unscoped)));
    }

    #[tokio::test]
    async fn story22_4_a_deepseek_turn_stamps_its_origin() {
        let thinking =
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":"T"}}]});
        let stop = serde_json::json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
        let sse = format!("data: {thinking}\n\ndata: {stop}\n\ndata: [DONE]\n\n");
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(sse),
            )
            .mount(&server)
            .await;
        let base = format!("{}/v1", server.uri());
        let adapter = OpenAiAdapter::new(
            OpenAiCompatibleVariant::DeepSeek,
            ChatCredential::Fixed(SecretString::new("k".to_string())),
            "deepseek-v4-pro".to_string(),
            StaticChatProfile::new(&base),
        )
        .unwrap();
        let mut opts = options(Reasoning::ModelDefault);
        opts.model = "deepseek-v4-pro".into();
        let chunks: Vec<StreamChunk> = adapter
            .stream_completion(user(), opts)
            .await
            .unwrap()
            .collect()
            .await;
        let marker = chunks
            .iter()
            .position(|c| matches!(c, StreamChunk::ProviderReplay { .. }));
        let done = chunks
            .iter()
            .position(|c| matches!(c, StreamChunk::TurnComplete { .. }));
        assert!(
            marker.is_some() && marker < done,
            "the marker precedes the turn's end"
        );
        let Some(StreamChunk::ProviderReplay { item }) = marker.map(|i| &chunks[i]) else {
            unreachable!()
        };
        assert!(item.verifies_reasoning_origin(
            "deepseek",
            "deepseek-v4-pro",
            &adapter.reasoning_scope(&base, &key()),
            "T",
        ));
        assert!(!item.verifies_reasoning_origin(
            "deepseek",
            "deepseek-v4-pro",
            &adapter.reasoning_scope(&base, &key()),
            "other text",
        ));
        assert!(
            !format!("{item:?}").contains("\"T\""),
            "the marker carries no thinking"
        );
    }

    #[test]
    fn story22_4_a_deepseek_named_local_model_never_leaves_through_a_deepseek_endpoint() {
        // An Ollama turn recorded as `deepseek-r1` stamps no origin: switching the
        // conversation to DeepSeek Chat sends none of its thinking.
        use crate::domain::services::thinking_fixture;
        for messages in [
            thinking_fixture::marked_by("deepseek-r1"),
            thinking_fixture::fallback_by("deepseek-r1"),
        ] {
            let text = deepseek_body(&messages, Reasoning::ModelDefault).to_string();
            assert!(
                !text.contains("reasoning_content")
                    && !text.contains(thinking_fixture::THINK_1)
                    && !text.contains(thinking_fixture::THINK_2),
                "{text}"
            );
        }
    }

    #[test]
    fn story22_4_what_is_learned_is_keyed_by_the_wire_dialect_it_was_learned_for() {
        let store = Arc::new(LearnedStore::open(None));
        let custom = |dialect: Option<EffortDialect>| {
            let adapter = OpenAiAdapter::new(
                OpenAiCompatibleVariant::Custom {
                    provider_id: "gateway".into(),
                    display_name: "gateway".into(),
                    context_window: None,
                    supports_tools: None,
                },
                ChatCredential::Fixed(SecretString::new("k".to_string())),
                "m".to_string(),
                StaticChatProfile::new("http://127.0.0.1:1/v1"),
            )
            .unwrap();
            match dialect {
                Some(dialect) => adapter.with_effort_dialect(dialect),
                None => adapter,
            }
            .with_learned_store(store.clone())
        };
        let label = |dialect| {
            custom(dialect)
                .learning
                .request_key("http://127.0.0.1:1/v1", &key(), "m")
                .dialect
        };
        let labels = [
            label(None),
            label(Some(EffortDialect::DeepSeek)),
            label(Some(EffortDialect::Zai)),
            label(Some(EffortDialect::DashScope)),
            label(Some(EffortDialect::Moonshot)),
        ];
        let distinct: std::collections::HashSet<_> = labels.iter().collect();
        assert_eq!(distinct.len(), labels.len(), "{labels:?}");
        // Naming the OpenAI enum is the endpoint's own default: its facts stay valid.
        assert_eq!(label(Some(EffortDialect::OpenAi)), label(None));
    }

    #[tokio::test]
    async fn story22_4_forgetting_a_learned_effort_fact_is_a_provider_action() {
        let rejection = ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": {
            "message": "Unsupported parameter: 'thinking' is not supported by this model.",
            "param": "thinking"}}));
        let (server, _bodies) = serve(vec![rejection, ok()]).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = named(&server, &store, EffortDialect::Zai);
        run(&adapter, Reasoning::Effort(Effort::High))
            .await
            .unwrap();
        assert_eq!(store.len(), 1);
        assert!(adapter.forget_learned_effort("gpt-x"));
        assert!(store.is_empty());
        assert!(!adapter.forget_learned_effort("gpt-x"));
    }

    #[test]
    fn story22_4r_a_marker_vouches_only_for_the_thinking_it_was_made_for() {
        // A marker transplanted beside other text (another session's thinking), or a
        // carrier whose text was edited, is unverifiable and is discarded.
        let with_text = |text: &str| {
            let mut messages = thought(Some(own_origin()));
            messages[1].reasoning_content = Some(text.into());
            deepseek_body(&messages, Reasoning::ModelDefault)["messages"][1]
                .get("reasoning_content")
                .cloned()
        };
        assert_eq!(with_text("T"), Some(serde_json::json!("T")));
        assert_eq!(with_text("T "), None);
        assert_eq!(with_text("another session's thinking"), None);
        // A marker with its digest or nonce removed verifies nothing.
        for member in ["digest", "nonce"] {
            let mut item = own_origin();
            let mut payload = (*item.payload).clone();
            payload.as_object_mut().unwrap().remove(member);
            item.payload = std::sync::Arc::new(payload);
            let sent = deepseek_body(&thought(Some(item)), Reasoning::ModelDefault)["messages"][1]
                .get("reasoning_content")
                .is_some();
            assert!(!sent, "{member}");
        }
        // Two responses' markers cannot be moved onto each other's text.
        let a = crate::domain::models::ProviderReplayItem::reasoning_origin(
            "deepseek",
            "deepseek-v4-pro",
            "s",
            "one",
        );
        assert!(!a.verifies_reasoning_origin("deepseek", "deepseek-v4-pro", "s", "two"));
        let b = crate::domain::models::ProviderReplayItem::reasoning_origin(
            "deepseek",
            "deepseek-v4-pro",
            "s",
            "one",
        );
        assert_ne!(a.payload, b.payload, "each response has its own nonce");
    }

    #[test]
    fn story22_4r_chat_reasoning_replay_follows_the_login_generation() {
        use crate::domain::models::{CredentialGeneration, CredentialId, CredentialStamp};
        let login = |generation: u8, rev: u64| Resolved {
            source: AuthSource::StoredOAuth,
            auth: ResolvedAuth::OAuth {
                access: format!("access-{rev}").into(),
                account_id: None,
                project_id: None,
                routing: Default::default(),
            },
            row: Some(CredentialStamp {
                id: CredentialId(1),
                rev,
                generation: CredentialGeneration([generation; 16]),
            }),
            identity: Some("account:a".into()),
        };
        let adapter = deepseek();
        let base = "http://127.0.0.1:1/v1";
        // A token refresh keeps the scope; a re-login of the same account does not.
        assert_eq!(
            adapter.reasoning_scope(base, &login(7, 1)),
            adapter.reasoning_scope(base, &login(7, 2))
        );
        assert_ne!(
            adapter.reasoning_scope(base, &login(7, 1)),
            adapter.reasoning_scope(base, &login(8, 1))
        );
    }

    #[tokio::test]
    async fn story22_4r_an_entry_without_an_authorized_dialect_sends_and_negotiates_nothing() {
        let rejection = ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": {
            "message": "Unsupported parameter: 'reasoning_effort'", "param": "reasoning_effort"}}));
        let (server, bodies) = serve(vec![rejection, ok()]).await;
        let store = Arc::new(LearnedStore::open(None));
        let adapter = OpenAiAdapter::new(
            OpenAiCompatibleVariant::Custom {
                provider_id: "gateway".into(),
                display_name: "gateway".into(),
                context_window: None,
                supports_tools: None,
            },
            ChatCredential::Fixed(SecretString::new("test-key".to_string())),
            "gpt-x".to_string(),
            StaticChatProfile::new(&format!("{}/v1", server.uri())),
        )
        .unwrap()
        .without_effort_dialect()
        .with_learned_store(store.clone());
        assert_eq!(
            adapter.effort_gate("gpt-x"),
            Some(Adjustment::NotYetSupported)
        );
        // Even a request that carries an effort sends no control and meets no rejection.
        run(&adapter, Reasoning::Effort(Effort::High))
            .await
            .unwrap_err();
        assert_eq!(bodies.lock().len(), 1, "no negotiation");
        assert!(bodies.lock()[0].get("reasoning_effort").is_none());
        assert!(store.is_empty());
    }
}
