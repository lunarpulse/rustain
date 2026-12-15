//! Google Cloud Code Assist (Gemini CLI subscription) adapter: native
//! `v1internal:streamGenerateContent` over SSE, adapted from oh-my-pi
//! (ai/src/providers/google-gemini-cli.ts, utils/src/fetch-retry.ts,
//! utils/src/stream.ts, ai/src/utils/idle-iterator.ts).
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

mod collapse;
mod discovery;
mod errors;
mod events;
pub(crate) mod profile;
mod request;
mod retry;
mod schema;

use crate::adapters::provider::effort_negotiation::{Learning, Negotiation, Route};
use crate::domain::models::reasoning::ReasoningFact;
use crate::{
    adapters::{
        anthropic::sse::SseLineBuffer,
        responses::transport::{AbortSlot, Armed, recover_once},
    },
    domain::{
        errors::ProviderError,
        models::{
            CompletionOptions, Message, ModelDescriptor, ResolvedAuth, StopReason, StreamChunk,
            UsageInfo, provider::DiscoveredModels,
        },
        ports::{ProbeOutcome, StreamingProvider},
    },
    infrastructure::key_resolver::{CredentialHandle, Resolved},
};
use async_trait::async_trait;
use futures::stream::BoxStream;
use reqwest::header::{HeaderMap, HeaderValue};
use std::{
    collections::{HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;

/// Provider kind and replay stamp of captured Gemini parts.
pub(crate) const PROVIDER_KIND: &str = "google-gemini-cli";
/// Payload key of a Gemini replay item: `{"gemini_parts": [...]}`.
pub(crate) const REPLAY_KEY: &str = "gemini_parts";
/// omp `DEFAULT_ENDPOINT`.
pub const DEFAULT_BASE_URL: &str = "https://cloudcode-pa.googleapis.com";

const MISSING_PROJECT: &str = "Missing token or projectId in Google Cloud credentials. Run `rustain auth login google-gemini-cli` to re-authenticate.";
const FIRST_EVENT_TIMEOUT: &str =
    "Cloud Code Assist stream timed out while waiting for the first event";
const INVALID_JSON: &str = "Cloud Code Assist stream returned invalid JSON";
const EMPTY: &str = "Cloud Code Assist API returned an empty response";
const NEGOTIATION_SPENT: &str =
    "Cloud Code Assist request stopped: the effort negotiation's send allowance is spent";
const BODY_TRANSPORT: &str = "Cloud Code Assist transport error reading response body";
/// omp `loadCodeAssist` body without a project (probe and project-less discovery).
const LOAD_CODE_ASSIST_BODY: &str = r#"{"metadata":{"ideType":"IDE_UNSPECIFIED","platform":"PLATFORM_UNSPECIFIED","pluginType":"GEMINI"}}"#;

/// The API base without a trailing `/`: the configured one, else the default.
pub fn base_url(configured: Option<&str>) -> String {
    configured
        .map(|base| base.trim().trim_end_matches('/'))
        .filter(|base| !base.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            crate::adapters::auth::policies::endpoint(DEFAULT_BASE_URL)
                .trim_end_matches('/')
                .to_owned()
        })
}

/// One consolidated exposure: the bearer header of every Cloud Code Assist request,
/// marked sensitive. Redaction reads it back from the sent header map.
fn bearer(auth: &ResolvedAuth) -> Result<HeaderValue, ProviderError> {
    let secret = auth.bearer_secret().expose_secret();
    if secret.trim().is_empty() {
        return Err(ProviderError::AuthenticationFailed);
    }
    let mut value = HeaderValue::try_from(format!("Bearer {secret}"))
        .map_err(|_| ProviderError::Other("Invalid Google Cloud credential".into()))?;
    value.set_sensitive(true);
    Ok(value)
}

/// The project of the grant whose bearer is sent; never read from the environment.
fn project(resolved: &Resolved) -> Result<&str, ProviderError> {
    match &resolved.auth {
        ResolvedAuth::OAuth {
            project_id: Some(project),
            ..
        } if !project.trim().is_empty() => Ok(project),
        _ => Err(ProviderError::Other(MISSING_PROJECT.into())),
    }
}

/// The stored login email of the grant; Gemini rows carry no account id, so the
/// resolver's identity key is `email:<email>` whenever an email exists.
fn email(resolved: &Resolved) -> Option<&str> {
    resolved.identity.as_deref()?.strip_prefix("email:")
}

/// omp `getGeminiCliHeaders(model)` plus the request headers of P:594-605.
fn headers(auth: &ResolvedAuth, model: &str, stream: bool) -> Result<HeaderMap, ProviderError> {
    use crate::adapters::auth::gemini_cli_project::{CLIENT_METADATA, user_agent};
    let mut headers = HeaderMap::new();
    headers.insert("authorization", bearer(auth)?);
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    if stream {
        headers.insert("accept", HeaderValue::from_static("text/event-stream"));
    }
    headers.insert(
        "user-agent",
        HeaderValue::try_from(user_agent(model))
            .map_err(|_| ProviderError::Other("Invalid Gemini CLI model id".into()))?,
    );
    headers.insert("client-metadata", HeaderValue::from_static(CLIENT_METADATA));
    Ok(headers)
}

struct Inner {
    client: reqwest::Client,
    handle: CredentialHandle,
    base: String,
    abort: AbortSlot,
    discovered_models: arc_swap::ArcSwap<Option<Vec<ModelDescriptor>>>,
    /// Learned effort facts (Story 22.4); the store is not opened until an effort is in use.
    learning: Arc<Learning>,
}

/// The fields a Cloud Code Assist rejection may attribute the thinking control to.
const EFFORT_FIELDS: &[&str] = &[
    "thinkingConfig",
    "thinkingLevel",
    "thinkingBudget",
    "thinking_config",
    "thinking_level",
    "thinking_budget",
];

impl Inner {
    /// The catalogue rows served now: the live roster, else the bundled seed, each
    /// carrying the capability this adapter's own profile table publishes where
    /// no layer said anything (a positive one, or an exact bundled row).
    fn catalogue(&self) -> Vec<ModelDescriptor> {
        let mut models = match &**self.discovered_models.load() {
            Some(models) => models.clone(),
            None => self
                .seed()
                .iter()
                .map(|entry| entry.descriptor.clone())
                .collect(),
        };
        for model in &mut models {
            if model.reasoning.is_none() {
                let profile = self.profile(&model.model_id);
                if profile.reasoning || profile::GeminiModelProfile::is_bundled(&model.model_id) {
                    model.reasoning = Some(profile.fact());
                }
            }
        }
        models
    }

    /// The model's catalogue fact below the learned layer.
    fn catalogue_fact(&self, model: &str) -> Option<ReasoningFact> {
        self.catalogue()
            .into_iter()
            .find(|row| row.model_id == model)
            .and_then(|row| row.reasoning)
    }

    fn seed(&self) -> &'static [crate::adapters::model_catalog_cache::CachedModelEntry] {
        crate::adapters::model_catalog_cache::load_embedded_seed()
            .and_then(|catalog| catalog.providers.get(PROVIDER_KIND))
            .map(|entry| entry.models.as_slice())
            .unwrap_or_default()
    }

    /// The wire profile of `model`, read against the served catalogue (R3/R4): a
    /// served row naming a wire id is a collapsed one.
    fn profile(&self, model: &str) -> profile::GeminiModelProfile {
        use crate::domain::models::provider::ModelCapability;
        let served = self.discovered_models.load();
        let row = (**served)
            .as_deref()
            .and_then(|models| models.iter().find(|row| row.model_id == model));
        profile::resolve(
            model,
            match row {
                None => profile::Served::Absent,
                Some(row) => match row.wire_model_id.as_deref() {
                    Some(wire) => profile::Served::Collapsed {
                        wire,
                        reasoning: row.capabilities.contains(&ModelCapability::Thinking),
                    },
                    None => profile::Served::Row,
                },
            },
        )
    }

    /// `POST <base>/v1internal:loadCodeAssist`, status only; a stored row's 401
    /// recovers once.
    async fn probe_status(&self) -> Result<(u16, std::time::Duration), ProviderError> {
        let start = std::time::Instant::now();
        let mut resolved = self.handle.current().await?;
        let mut retried = false;
        let url = format!("{}/v1internal:loadCodeAssist", self.base);
        let body = LOAD_CODE_ASSIST_BODY;
        loop {
            let headers = headers(
                &resolved.auth,
                crate::adapters::auth::gemini_cli_project::DEFAULT_HEADER_MODEL,
                false,
            )?;
            let response = self
                .client
                .post(&url)
                .headers(headers)
                .body(body)
                .timeout(Duration::from_secs(5))
                .send()
                .await
                .map_err(|e| crate::adapters::provider::classify_reqwest_error(&e))?;
            let status = response.status().as_u16();
            drop(response);
            if status == 401 && recover_once(&self.handle, &mut resolved, &mut retried).await? {
                continue;
            }
            return Ok((status, start.elapsed()));
        }
    }
}

pub struct GeminiCliAdapter {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for GeminiCliAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GeminiCliAdapter")
            .field("credentials", &"[redacted]")
            .finish_non_exhaustive()
    }
}

impl GeminiCliAdapter {
    /// The same adapter learning into `store` instead of the process-wide one.
    pub fn with_learned_store(
        mut self,
        store: Arc<crate::adapters::effort_store::LearnedStore>,
    ) -> Self {
        let inner = Arc::get_mut(&mut self.inner).expect("the adapter is not shared yet");
        inner.learning = Learning::with_store(
            store,
            PROVIDER_KIND,
            "generate",
            Route::GeminiCca,
            EFFORT_FIELDS,
        );
        self
    }

    /// `base` is the configured `base_url` or the default endpoint ([`base_url`]).
    pub fn new(handle: CredentialHandle, base: String) -> Result<Self, ProviderError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| {
                ProviderError::ConnectionFailed("Could not create Gemini CLI HTTP client".into())
            })?;
        Ok(Self {
            inner: Arc::new(Inner {
                client,
                handle,
                base: base.trim_end_matches('/').to_owned(),
                abort: AbortSlot::default(),
                discovered_models: arc_swap::ArcSwap::from_pointee(None),
                learning: Learning::new(PROVIDER_KIND, "generate", Route::GeminiCca, EFFORT_FIELDS),
            }),
        })
    }
}

/// One logical request: history, options and the grant that is sent. The body is
/// encoded once per project; a recovery that changes the project re-encodes it.
struct Call {
    inner: Arc<Inner>,
    url: String,
    messages: Vec<Message>,
    options: CompletionOptions,
    profile: profile::GeminiModelProfile,
    tool_names: HashSet<String>,
    resolved: Resolved,
    auth_retried: bool,
    /// The header-less POST carrying the body encoded for the current project.
    request: Option<reqwest::Request>,
    headers: HeaderMap,
    cancel: Armed,
    /// The effort negotiation of this request's first open; dropped once the response
    /// opened (nothing is corrected after output starts) and by a credential change.
    negotiation: Option<Negotiation>,
    /// The send allowance and absolute deadline of this logical request: charged by
    /// every send (retries, credential recovery, empty-response replays), whatever
    /// the negotiation's state, so no recovery path adds sends.
    budget: Option<Arc<crate::adapters::provider::http_retry::SendBudget>>,
}

impl Call {
    /// Replay scope of the grant this call sends: stored parts replay only to
    /// it, and parts this call produces are stamped with it.
    fn replay_scope(&self) -> String {
        crate::adapters::model_catalog_cache::replay_scope(PROVIDER_KIND, &self.resolved)
    }

    fn encode(&mut self) -> Result<(), ProviderError> {
        let body = request::encode(
            &self.messages,
            &self.options,
            &self.profile,
            project(&self.resolved)?,
            &self.replay_scope(),
        )
        .map_err(|_| ProviderError::Other("Could not encode Cloud Code Assist request".into()))?;
        self.request = Some(
            self.inner
                .client
                .post(&self.url)
                .body(body)
                .build()
                .map_err(|e| crate::adapters::provider::classify_reqwest_error(&e))?,
        );
        self.headers = headers(&self.resolved.auth, &self.options.model, true)?;
        Ok(())
    }

    /// omp `fetchWithRetry` under one pre-response watchdog that spans every
    /// attempt and backoff until headers arrive. `attempts` is 1 for the plain
    /// empty-response re-POST.
    /// The latest instant a wait may end: the pre-response watchdog, and, for a
    /// negotiating request's later sends, body reads and backoffs, its absolute
    /// deadline.
    fn horizon(&self, watchdog: Instant, bounded: bool) -> Instant {
        match &self.budget {
            Some(budget) if bounded => watchdog.min(Instant::from_std(budget.deadline())),
            _ => watchdog,
        }
    }

    async fn open(&mut self, attempts: u32) -> Result<(reqwest::Response, u32), ProviderError> {
        let watchdog = Instant::now() + retry::timeout(self.profile.first_event_ms);
        let timed_out = || ProviderError::ConnectionFailed(FIRST_EVENT_TIMEOUT.into());
        let mut attempt = 0;
        let mut ambiguous_retries = 0;
        loop {
            // Cloning a built request shares its encoded body.
            let mut request = self
                .request
                .as_ref()
                .and_then(reqwest::Request::try_clone)
                .ok_or_else(|| {
                    ProviderError::Other("Could not reuse Cloud Code Assist request body".into())
                })?;
            *request.headers_mut() = self.headers.clone();
            if self.budget.as_ref().is_some_and(|b| !b.charge()) {
                return Err(ProviderError::Other(NEGOTIATION_SPENT.into()));
            }
            let later = self.budget.as_ref().is_some_and(|b| b.used() > 1);
            let sent = tokio::select! {biased;()=self.cancel.cancelled()=>return Err(ProviderError::Cancelled),sent=tokio::time::timeout_at(self.horizon(watchdog, later),self.inner.client.execute(request))=>sent};
            let response = match sent {
                Err(_) => return Err(timed_out()),
                Ok(Ok(response)) => response,
                Ok(Err(error)) => {
                    if attempt + 1 >= attempts
                        || (crate::adapters::provider::http_retry::possibly_billed_send(&error)
                            && crate::adapters::provider::ambiguous_resend_forbidden())
                    {
                        // A refused connection proves no spend only when no earlier
                        // attempt of this operation may have been delivered.
                        return Err(if ambiguous_retries > 0 {
                            crate::adapters::provider::classify_reqwest_error(&error)
                        } else {
                            crate::adapters::provider::classify_send_error(&error)
                        });
                    }
                    self.backoff(
                        retry::default_delay_ms(attempt),
                        self.horizon(watchdog, true),
                    )
                    .await?;
                    ambiguous_retries += u32::from(
                        crate::adapters::provider::http_retry::possibly_billed_send(&error),
                    );
                    attempt += 1;
                    continue;
                }
            };
            let status = response.status().as_u16();
            if response.status().is_success() {
                return Ok((response, ambiguous_retries));
            }
            // A recovery may refresh over the network: an abort ends it promptly.
            if status == 401
                && self
                    .cancel
                    .run(recover_once(
                        &self.inner.handle,
                        &mut self.resolved,
                        &mut self.auth_retried,
                    ))
                    .await?
            {
                // The recovered grant supplies both the bearer and the project; what
                // was negotiated so far belonged to the other one.
                self.negotiation = None;
                self.encode()?;
                continue;
            }
            let headers = response.headers().clone();
            let body = tokio::select! {biased;()=self.cancel.cancelled()=>return Err(ProviderError::Cancelled),body=tokio::time::timeout_at(self.horizon(watchdog, true),crate::adapters::provider::http_retry::bounded_text(response))=>body};
            let (body, complete) = match body {
                Err(_) => return Err(timed_out()),
                Ok(body) => body.unwrap_or_default(),
            };
            // Story 22.4: a rejected effort is corrected at most twice, only where a
            // resend after this status is allowed at all (routed/limited calls never).
            let corrected = self
                .negotiation
                .as_mut()
                .filter(|_| {
                    !crate::adapters::provider::http_retry::resend_forbidden_after(status, &body)
                })
                .and_then(|n| n.on_rejection(status, &body, complete));
            // Only when the encoded control changes: a correction that would send the
            // same bytes again is no correction.
            if let Some(next) = corrected {
                let mut candidate = self.options.clone();
                candidate.reasoning = next;
                let changed = request::encode(
                    &self.messages,
                    &candidate,
                    &self.profile,
                    project(&self.resolved)?,
                    &self.replay_scope(),
                )
                .map_err(|_| {
                    ProviderError::Other("Could not encode Cloud Code Assist request".into())
                })?;
                let same = self
                    .request
                    .as_ref()
                    .and_then(|r| r.body())
                    .and_then(|b| b.as_bytes())
                    == Some(changed.as_slice());
                if !same {
                    self.options = candidate;
                    self.encode()?;
                    continue;
                }
            }
            if retry::retry_status(status)
                && attempt + 1 < attempts
                && !crate::adapters::provider::http_retry::resend_forbidden_after(status, &body)
            {
                let hint = crate::adapters::responses::retry::hint(
                    &headers,
                    &body,
                    crate::infrastructure::utils::auth_now_ms(),
                );
                if hint.is_none_or(|hint| hint <= retry::MAX_DELAY_MS) {
                    let delay = hint
                        .unwrap_or_else(|| retry::default_delay_ms(attempt))
                        .min(retry::MAX_DELAY_MS);
                    self.backoff(delay, self.horizon(watchdog, true)).await?;
                    if status != 429
                        && !crate::adapters::responses::retry::admission_rejection(&headers, &body)
                        && !crate::adapters::responses::retry::request_body_read_timeout(
                            status, &body,
                        )
                    {
                        ambiguous_retries += 1;
                    }
                    attempt += 1;
                    continue;
                }
            }
            return Err(errors::http_error(
                status,
                &headers,
                &body,
                &self.headers,
                email(&self.resolved),
            ));
        }
    }

    /// A backoff wait is bounded by the pre-response watchdog and is cancellable.
    async fn backoff(&self, ms: u64, watchdog: Instant) -> Result<(), ProviderError> {
        tokio::select! {biased;()=self.cancel.cancelled()=>Err(ProviderError::Cancelled),slept=tokio::time::timeout_at(watchdog,tokio::time::sleep(retry::delay(ms)))=>slept.map_err(|_|ProviderError::ConnectionFailed(FIRST_EVENT_TIMEOUT.into()))}
    }

    fn mapper(&self) -> events::Mapper {
        events::Mapper::new(
            &self.options.model,
            self.replay_scope(),
            self.profile.flash_leak,
            self.tool_names.clone(),
        )
    }
}

struct StreamState {
    call: Call,
    // A live state with no body has approved an empty-attempt retry.
    response: Option<reqwest::Response>,
    buffer: SseLineBuffer,
    mapper: events::Mapper,
    pending: VecDeque<StreamChunk>,
    attempt_usage: Option<UsageInfo>,
    retry_at: Option<Instant>,
    /// The first-SSE-event allowance of this attempt; `None` once an event arrived.
    /// Gemini CLI has no idle timeout after the first event.
    first_event: Option<Instant>,
    empty_retries: u8,
    finished: bool,
}

impl StreamState {
    fn fail(&mut self, message: String) {
        self.finished = true;
        self.response.take();
        let message = errors::redact(&message, &self.call.headers);
        self.pending
            .push_back(StreamChunk::Error { content: message });
    }

    async fn pull(&mut self) -> Option<StreamChunk> {
        loop {
            if let Some(usage) = self.mapper.take_accounting_usage() {
                self.attempt_usage = Some(usage.clone());
                return Some(StreamChunk::AccountingUsage { usage });
            }
            if let Some(chunk) = self.pending.pop_front() {
                return Some(chunk);
            }
            if self.finished {
                return None;
            }
            // Drain accounting and visible output before a retry can wait for
            // another body. Neither kind changes the mapper's empty decision.
            let Some(response) = self.response.as_mut() else {
                if let Some(retry_at) = self.retry_at.take() {
                    tokio::select! {biased;
                        () = self.call.cancel.cancelled() => {
                            self.finished = true;
                            return Some(StreamChunk::inferred_terminal(StopReason::Cancelled));
                        }
                        () = tokio::time::sleep_until(retry_at) => {
                            return Some(StreamChunk::AccountingRetry {
                                usage: self.attempt_usage.take(),
                            });
                        }
                    }
                }
                match self.call.open(1).await {
                    Ok((response, _)) => self.start(response),
                    Err(ProviderError::Cancelled) => {
                        self.finished = true;
                        self.pending
                            .push_back(StreamChunk::inferred_terminal(StopReason::Cancelled));
                    }
                    Err(error) => self.fail(error.to_string()),
                }
                continue;
            };
            let deadline = self.first_event;
            let cancel = &self.call.cancel;
            let received = tokio::select! {biased;
                ()=cancel.cancelled()=>None,
                read=async {
                    match deadline {
                        Some(deadline) => tokio::time::timeout_at(deadline, response.chunk()).await,
                        None => Ok(response.chunk().await),
                    }
                }=>Some(read),
            };
            let Some(received) = received else {
                self.finished = true;
                self.response.take();
                return Some(StreamChunk::inferred_terminal(StopReason::Cancelled));
            };
            let (frames, eof) = match received {
                Ok(Ok(None)) => (self.buffer.finish(), true),
                Ok(Ok(Some(bytes))) => (self.buffer.feed(&bytes), false),
                Ok(Err(_)) => {
                    self.fail(BODY_TRANSPORT.into());
                    continue;
                }
                Err(_) => {
                    self.fail(FIRST_EVENT_TIMEOUT.into());
                    continue;
                }
            };
            let mut ended = eof;
            let mut failure = None;
            for frame in frames {
                let data = frame.data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    ended = true;
                    break;
                }
                let value: serde_json::Value = match serde_json::from_str(data) {
                    Ok(value) => value,
                    // A container-shaped tail flushed at EOF is a cut-off stream end.
                    Err(_) if eof && data.starts_with(['{', '[']) => {
                        ended = true;
                        break;
                    }
                    Err(_) => {
                        failure = Some(INVALID_JSON.to_owned());
                        break;
                    }
                };
                self.first_event = None;
                match self.mapper.frame(&value) {
                    Ok(chunks) => self.pending.extend(chunks),
                    Err(message) => {
                        failure = Some(message);
                        break;
                    }
                }
            }
            if let Some(message) = failure {
                self.fail(message);
                continue;
            }
            if !ended {
                continue;
            }
            self.response.take();
            match self.mapper.finish() {
                events::Finish::Done(chunks) => {
                    self.pending.extend(chunks);
                    self.finished = true;
                }
                events::Finish::Error { pending, message } => {
                    self.pending.extend(pending);
                    self.fail(message);
                }
                // A re-POST of an admitted request is an ambiguous resend: never
                // under the no-resend policy.
                events::Finish::Empty
                    if self.empty_retries < retry::EMPTY_RETRIES
                        && !crate::adapters::provider::ambiguous_resend_forbidden() =>
                {
                    self.empty_retries += 1;
                    self.retry_at = Some(
                        Instant::now() + retry::delay(retry::empty_delay_ms(self.empty_retries)),
                    );
                }
                events::Finish::Empty => self.fail(EMPTY.into()),
            }
        }
    }

    /// A fresh attempt: its own SSE buffer, mapper and first-event allowance.
    fn start(&mut self, response: reqwest::Response) {
        self.response = Some(response);
        self.buffer = SseLineBuffer::new();
        self.mapper = self.call.mapper();
        self.first_event = Some(Instant::now() + retry::timeout(self.call.profile.first_event_ms));
    }
}

#[async_trait]
impl StreamingProvider for GeminiCliAdapter {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
        // Armed first: an abort while the credential resolves cancels this request.
        let cancel = self.inner.abort.arm();
        let resolved = cancel.run(self.inner.handle.current()).await?;
        // Checked before any POST.
        project(&resolved)?;
        let profile = self.inner.profile(&options.model);
        let tool_names = options.tools.iter().map(|tool| tool.name.clone()).collect();
        let learning = &self.inner.learning;
        learning.note_resolved(&self.inner.base, &resolved);
        if !options.reasoning.is_default() {
            crate::domain::services::turn_reasoning::mark_effort_in_use();
        }
        let negotiation = Negotiation::new(
            Route::GeminiCca,
            EFFORT_FIELDS,
            &options.model,
            options.reasoning,
            self.inner.catalogue_fact(&options.model).is_some(),
        )
        .map(|n| {
            n.with_key(Some(learning.request_key(
                &self.inner.base,
                &resolved,
                &options.model,
            )))
        });
        let mut call = Call {
            inner: self.inner.clone(),
            url: format!(
                "{}/v1internal:streamGenerateContent?alt=sse",
                self.inner.base
            ),
            messages,
            options,
            profile,
            tool_names,
            resolved,
            auth_retried: false,
            request: None,
            headers: HeaderMap::new(),
            cancel,
            budget: negotiation.as_ref().map(|n| n.budget()),
            negotiation,
        };
        call.encode()?;
        let (response, ambiguous_retries) = call.open(retry::ATTEMPTS).await?;
        // The response opened: a corrected send was accepted, so its fact is learned
        // now, once; nothing is negotiated after this (a later re-POST never is).
        let notice = call.negotiation.take().and_then(|mut n| {
            let learned = n.accepted()?;
            Some(learning.learn(
                n.key(),
                self.inner.catalogue_fact(&call.options.model),
                learned,
            ))
        });
        let mapper = call.mapper();
        let mut state = StreamState {
            call,
            response: None,
            buffer: SseLineBuffer::new(),
            mapper,
            pending: notice
                .into_iter()
                .chain((0..ambiguous_retries).map(|_| StreamChunk::AccountingRetry { usage: None }))
                .collect(),
            attempt_usage: None,
            retry_at: None,
            first_event: None,
            empty_retries: 0,
            finished: false,
        };
        state.start(response);
        Ok(Box::pin(futures::stream::unfold(
            state,
            |mut state| async move {
                let chunk = state.pull().await?;
                Some((chunk, state))
            },
        )))
    }
    async fn abort(&self) -> Result<(), ProviderError> {
        self.inner.abort.abort().await;
        Ok(())
    }
    fn forget_learned_effort(&self, model: &str) -> bool {
        self.inner.learning.forget(model)
    }
    fn provider_id(&self) -> String {
        PROVIDER_KIND.into()
    }
    fn list_models(&self) -> Vec<ModelDescriptor> {
        let mut models = self.inner.catalogue();
        self.inner.learning.overlay(&mut models);
        models
    }
    fn set_discovered_models(&self, models: Vec<ModelDescriptor>) {
        self.inner.discovered_models.store(Arc::new(Some(models)));
    }
    async fn discover_models(
        &self,
        model_filter: &[String],
        scope_context: &str,
    ) -> Option<Result<DiscoveredModels, ProviderError>> {
        Some(self.inner.discover(model_filter, scope_context).await)
    }
    /// Credentials resolve per request, so the scope is read through that same path.
    async fn discovery_scope(&self, scope_context: &str) -> Option<String> {
        let resolved = self.inner.handle.current().await.ok()?;
        Some(crate::adapters::model_catalog_cache::request_scope(
            scope_context,
            &resolved,
        ))
    }
    async fn health_check(&self) -> Result<(), ProviderError> {
        let (status, _) = tokio::time::timeout(Duration::from_secs(5), self.inner.probe_status())
            .await
            .map_err(|_| {
                ProviderError::ConnectionFailed("Cloud Code Assist health check timed out".into())
            })??;
        match status {
            200..=299 => Ok(()),
            401 | 403 => Err(ProviderError::AuthenticationFailed),
            404 | 405 => Err(ProviderError::EndpointUnsupported(status)),
            _ => Err(ProviderError::Other(format!(
                "Cloud Code Assist loadCodeAssist HTTP {status}"
            ))),
        }
    }
    async fn connectivity_probe(&self) -> Result<ProbeOutcome, ProviderError> {
        let (status, latency) =
            tokio::time::timeout(Duration::from_secs(5), self.inner.probe_status())
                .await
                .map_err(|_| ProviderError::Offline("Cloud Code Assist probe timed out".into()))?
                .map_err(|e| {
                    if matches!(
                        e,
                        ProviderError::ConnectionFailed(_) | ProviderError::Offline(_)
                    ) {
                        ProviderError::Offline("Cloud Code Assist probe transport failed".into())
                    } else {
                        e
                    }
                })?;
        match status {
            200..=299 => Ok(ProbeOutcome { latency }),
            401 | 403 => Err(ProviderError::AuthenticationFailed),
            // 404/405 included: the probe endpoint must exist for this provider.
            _ => Err(ProviderError::Other(format!(
                "Cloud Code Assist loadCodeAssist HTTP {status}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        adapters::responses::transport::test_support::{
            accept, hold_open, loopback, options, reject, stored_oauth, user, within,
        },
        domain::models::CredentialIdentity,
    };
    use futures::{FutureExt, StreamExt};
    use tokio::io::AsyncWriteExt;

    fn identity() -> CredentialIdentity {
        CredentialIdentity {
            email: Some("user@example.com".into()),
            project_id: Some("project".into()),
            ..CredentialIdentity::default()
        }
    }

    fn spawn_stream(
        adapter: &Arc<GeminiCliAdapter>,
    ) -> tokio::task::JoinHandle<Result<(), ProviderError>> {
        let adapter = adapter.clone();
        tokio::spawn(async move {
            adapter
                .stream_completion(vec![user("hi")], options("gemini-2.5-pro"))
                .await
                .map(drop)
        })
    }

    /// Keystone (a): an abort while the stored grant refreshes cancels the request.
    #[tokio::test]
    async fn abort_while_the_credential_resolves_cancels_the_stream() {
        let (handle, refresh, _dir) = stored_oauth(PROVIDER_KIND, true, identity()).await;
        let (listener, origin) = loopback().await;
        let adapter = Arc::new(GeminiCliAdapter::new(handle, origin).unwrap());
        let task = spawn_stream(&adapter);
        within(refresh.entered.notified()).await;
        adapter.abort().await.unwrap();
        let result = within(task).await.unwrap();
        assert!(
            matches!(result, Err(ProviderError::Cancelled)),
            "{result:?}"
        );
        assert!(
            listener.accept().now_or_never().is_none(),
            "nothing is sent after the abort"
        );
        assert_eq!(adapter.inner.abort.live(), 0);
    }

    /// Keystone (b): an abort during a 401 refresh ends the open without a resend.
    #[tokio::test]
    async fn abort_during_401_recovery_cancels_before_the_resend() {
        let (handle, refresh, _dir) = stored_oauth(PROVIDER_KIND, false, identity()).await;
        let (listener, origin) = loopback().await;
        let adapter = Arc::new(GeminiCliAdapter::new(handle, origin).unwrap());
        let task = spawn_stream(&adapter);
        let mut socket = within(accept(&listener)).await;
        reject(&mut socket).await;
        within(refresh.entered.notified()).await;
        adapter.abort().await.unwrap();
        let result = within(task).await.unwrap();
        assert!(
            matches!(result, Err(ProviderError::Cancelled)),
            "{result:?}"
        );
        assert_eq!(refresh.calls(), 1);
        assert!(
            listener.accept().now_or_never().is_none(),
            "the rejected request is never resent"
        );
        assert_eq!(adapter.inner.abort.live(), 0);
    }

    #[tokio::test]
    async fn complete_usage_reaches_the_driver_before_the_body_closes() {
        let (handle, _refresh, _dir) = stored_oauth(PROVIDER_KIND, false, identity()).await;
        let (listener, origin) = loopback().await;
        let adapter = GeminiCliAdapter::new(handle, origin).unwrap();
        let (stream, mut socket) = within(async {
            tokio::join!(
                adapter.stream_completion(vec![user("hi")], options("gemini-2.5-pro")),
                async {
                    let mut socket = accept(&listener).await;
                    hold_open(&mut socket).await;
                    socket
                }
            )
        })
        .await;
        let mut stream = stream.unwrap();
        let data = concat!(
            "data: ",
            r#"{"response":{"candidates":[{"content":{"parts":[{"text":"hi"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}}}"#,
            "\n\n",
        );
        socket
            .write_all(format!("{:x}\r\n{data}\r\n", data.len()).as_bytes())
            .await
            .unwrap();

        assert!(matches!(
            within(stream.next()).await,
            Some(StreamChunk::AccountingUsage { usage })
                if usage.counters_observed && usage.input_tokens == 5 && usage.output_tokens == 2
        ));
        assert!(matches!(
            within(stream.next()).await,
            Some(StreamChunk::Text { content, .. }) if content == "hi"
        ));
        assert!(
            stream.next().now_or_never().is_none(),
            "display usage still buffered"
        );

        adapter.abort().await.unwrap();
        assert!(matches!(
            within(stream.next()).await,
            Some(StreamChunk::TurnComplete {
                stop_reason: StopReason::Cancelled,
                explicit_terminal: false,
            })
        ));
        assert!(within(stream.next()).await.is_none());
    }

    #[tokio::test]
    async fn empty_retry_uses_only_usage_at_or_after_the_gemini_finish() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let (handle, _refresh, _dir) = stored_oauth(PROVIDER_KIND, false, identity()).await;
        for terminal in [true, false] {
            let server = MockServer::start().await;
            let mut first = serde_json::json!({"response": {
                "usageMetadata": {"promptTokenCount": 5, "candidatesTokenCount": 1}
            }});
            if terminal {
                first["response"]["candidates"] = serde_json::json!([{"finishReason":"STOP"}]);
            }
            let mut empty = format!("data: {first}\n\n");
            if !terminal {
                empty.push_str(
                    "data: {\"response\":{\"candidates\":[{\"finishReason\":\"STOP\"}]}}\n\n",
                );
            }
            empty.push_str("data: [DONE]\n\n");
            let endpoint = "/v1internal:streamGenerateContent";
            Mock::given(method("POST"))
                .and(path(endpoint))
                .respond_with(ResponseTemplate::new(200).set_body_string(empty))
                .with_priority(1)
                .up_to_n_times(1)
                .mount(&server)
                .await;
            let reply = r#"{"response":{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}}"#;
            Mock::given(method("POST"))
                .and(path(endpoint))
                .respond_with(
                    ResponseTemplate::new(200).set_body_string(format!("data: {reply}\n\n")),
                )
                .mount(&server)
                .await;
            let adapter = GeminiCliAdapter::new(handle.clone(), server.uri()).unwrap();
            let mut stream =
                within(adapter.stream_completion(vec![user("hi")], options("gemini-2.5-pro")))
                    .await
                    .unwrap();
            if terminal {
                assert!(matches!(
                    within(stream.next()).await,
                    Some(StreamChunk::AccountingUsage { .. })
                ));
            }
            let marker = within(stream.next()).await;
            if terminal {
                assert!(
                    matches!(marker, Some(StreamChunk::AccountingRetry { usage: Some(usage) })
                    if usage.counters_observed && usage.input_tokens == 5 && usage.output_tokens == 1)
                );
            } else {
                assert!(matches!(
                    marker,
                    Some(StreamChunk::AccountingRetry { usage: None })
                ));
            }
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
            assert!(matches!(within(stream.next()).await,
                Some(StreamChunk::Text { content, .. }) if content == "ok"));
            assert_eq!(server.received_requests().await.unwrap().len(), 2);
        }
    }

    #[test]
    fn configured_base_wins_and_trailing_slashes_are_trimmed() {
        assert_eq!(
            base_url(Some("https://proxy.example/root//")),
            "https://proxy.example/root"
        );
        assert_eq!(base_url(Some("  ")), base_url(None));
    }

    /// Completion fidelity: the stream completes only from Gemini's own `finishReason`
    /// (`STOP`, `MAX_TOKENS`); a missing finish, any other reason and a broken frame are
    /// stream errors, and never a completion.
    mod completion_fidelity {
        use super::*;
        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        fn text_frame(text: &str) -> String {
            let frame =
                json!({"response": {"candidates": [{"content": {"parts": [{"text": text}]}}]}});
            format!("data: {frame}\n\n")
        }

        fn finish_frame(reason: &str) -> String {
            let frame = json!({"response": {"candidates": [{"finishReason": reason}]}});
            format!("data: {frame}\n\n")
        }

        async fn chunks(body: String) -> Vec<StreamChunk> {
            let (handle, _refresh, _dir) = stored_oauth(PROVIDER_KIND, false, identity()).await;
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1internal:streamGenerateContent"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let adapter = GeminiCliAdapter::new(handle, server.uri()).unwrap();
            within(async {
                adapter
                    .stream_completion(vec![user("hi")], options("gemini-2.5-pro"))
                    .await
                    .unwrap()
                    .collect::<Vec<_>>()
                    .await
            })
            .await
        }

        fn terminals(chunks: &[StreamChunk]) -> Vec<(StopReason, bool)> {
            chunks
                .iter()
                .filter_map(|c| match c {
                    StreamChunk::TurnComplete {
                        stop_reason,
                        explicit_terminal,
                    } => Some((stop_reason.clone(), *explicit_terminal)),
                    _ => None,
                })
                .collect()
        }

        fn errored(chunks: &[StreamChunk]) -> bool {
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Error { .. }))
        }

        #[tokio::test]
        async fn stop_and_max_tokens_are_explicit_completions() {
            let done = chunks(format!("{}{}", text_frame("hi"), finish_frame("STOP"))).await;
            assert_eq!(terminals(&done), [(StopReason::EndTurn, true)], "{done:?}");
            assert!(!errored(&done));
            let cut = chunks(format!(
                "{}{}",
                text_frame("hi"),
                finish_frame("MAX_TOKENS")
            ))
            .await;
            assert_eq!(terminals(&cut), [(StopReason::MaxTokens, true)], "{cut:?}");
        }

        #[tokio::test]
        async fn a_body_that_ends_without_a_finish_reason_is_an_error_not_a_completion() {
            let cut = chunks(text_frame("partial")).await;
            assert!(terminals(&cut).is_empty(), "{cut:?}");
            assert!(errored(&cut), "{cut:?}");
        }

        #[tokio::test]
        async fn a_malformed_frame_is_an_error_not_a_completion() {
            let body = format!(
                "{}data: {{\"response\": not json\n\n{}",
                text_frame("hi"),
                finish_frame("STOP")
            );
            let broken = chunks(body).await;
            assert!(terminals(&broken).is_empty(), "{broken:?}");
            assert!(errored(&broken), "{broken:?}");
        }

        #[tokio::test]
        async fn any_other_finish_reason_is_an_error_not_a_completion() {
            for reason in ["SAFETY", "RECITATION", "OTHER", "BLOCKLIST", "NOVEL_REASON"] {
                let body = format!("{}{}", text_frame("hi"), finish_frame(reason));
                let out = chunks(body).await;
                assert!(terminals(&out).is_empty(), "{reason}: {out:?}");
                assert!(errored(&out), "{reason}: {out:?}");
            }
        }
    }

    /// 22-0a AC6: a thought, call, EOF or `[DONE]` closes the contiguous visible
    /// run before it. Every case enters through `stream_completion` over a
    /// loopback SSE server, so framing, EOF/`[DONE]`, retry and replay are the
    /// production ones.
    mod ac6_run_boundaries {
        use super::*;
        use serde_json::{Value, json};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const FLASH: &str = "gemini-2.5-flash";
        const PRO: &str = "gemini-2.5-pro";

        fn text(t: &str) -> Value {
            json!({ "text": t })
        }
        fn thought(t: &str) -> Value {
            json!({ "text": t, "thought": true })
        }
        fn signed(mut part: Value, signature: &str) -> Value {
            part["thoughtSignature"] = json!(signature);
            part
        }
        fn call(id: &str) -> Value {
            json!({ "functionCall": { "id": id, "name": "read", "args": { "p": 1 } } })
        }

        struct Run {
            /// `X:` Text, `T:` Thinking, `U:` ToolUse, `E:` Error, `END:` stop.
            shape: Vec<String>,
            replay: Option<Value>,
            requests: usize,
        }

        /// One part per frame, then a `STOP` frame; the body ends with `[DONE]`
        /// (`done`) or at EOF.
        async fn run(model: &str, parts: &[Value], done: bool) -> Run {
            let (handle, _refresh, _dir) = stored_oauth(PROVIDER_KIND, false, identity()).await;
            let server = MockServer::start().await;
            let mut body = String::new();
            for part in parts {
                let frame = json!({"response": {"candidates": [{"content": {"parts": [part]}}]}});
                body.push_str(&format!("data: {frame}\n\n"));
            }
            body.push_str(
                "data: {\"response\":{\"candidates\":[{\"finishReason\":\"STOP\"}]}}\n\n",
            );
            if done {
                body.push_str("data: [DONE]\n\n");
            }
            Mock::given(method("POST"))
                .and(path("/v1internal:streamGenerateContent"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let adapter = GeminiCliAdapter::new(handle, server.uri()).unwrap();
            let chunks = within(async {
                adapter
                    .stream_completion(vec![user("hi")], options(model))
                    .await
                    .unwrap()
                    .collect::<Vec<_>>()
                    .await
            })
            .await;
            let mut shape = Vec::new();
            let mut replay = None;
            for chunk in chunks {
                match chunk {
                    StreamChunk::Text { content, .. } => shape.push(format!("X:{content}")),
                    StreamChunk::Thinking { content, .. } => shape.push(format!("T:{content}")),
                    StreamChunk::ToolUse { id, .. } => shape.push(format!("U:{id}")),
                    StreamChunk::Error { content } => shape.push(format!("E:{content}")),
                    StreamChunk::TurnComplete { stop_reason, .. } => {
                        shape.push(format!("END:{stop_reason:?}"));
                    }
                    StreamChunk::ProviderReplay { item } => {
                        replay = Some(item.payload["gemini_parts"].clone());
                    }
                    _ => {}
                }
            }
            let requests = server.received_requests().await.unwrap().len();
            Run {
                shape,
                replay,
                requests,
            }
        }

        const END: &str = "END:EndTurn";

        /// The same expectation on both terminals (real EOF and `[DONE]`).
        async fn both(model: &str, parts: &[Value]) -> Run {
            let eof = run(model, parts, false).await;
            let done = run(model, parts, true).await;
            assert_eq!(eof.shape, done.shape, "EOF and [DONE] agree");
            assert_eq!(eof.replay, done.replay, "EOF and [DONE] agree on replay");
            assert_eq!(eof.requests, done.requests);
            done
        }

        #[tokio::test]
        async fn pending_prefix_resolves_before_a_thought_and_the_next_text_is_a_fresh_run() {
            let r = both(FLASH, &[text("{"), thought("B"), text("answer")]).await;
            assert_eq!(r.shape, ["X:{", "T:B", "X:answer", END]);
            assert_eq!(
                r.replay,
                Some(json!([{"text":"{"},{"thought":true,"text":"B"},{"text":"answer"}]))
            );
        }

        #[tokio::test]
        async fn a_signature_only_frame_stays_with_the_pending_text_not_the_thought_or_call() {
            let sig = json!({ "text": "", "thoughtSignature": "S1" });
            let r = both(FLASH, &[text("{"), sig.clone(), thought("B")]).await;
            assert_eq!(r.shape, ["X:{", "T:B", END]);
            assert_eq!(
                r.replay,
                Some(json!([{"text":"{","thoughtSignature":"S1"},{"thought":true,"text":"B"}]))
            );
            let r = both(FLASH, &[text("{"), sig, call("c1")]).await;
            assert_eq!(r.shape, ["X:{", "U:c1", "END:ToolUse"]);
            assert_eq!(
                r.replay,
                Some(json!([
                    {"text":"{","thoughtSignature":"S1"},
                    {"functionCall":{"name":"read","args":{"p":1}},"callId":"c1"}
                ]))
            );
        }

        #[tokio::test]
        async fn eof_only_release_and_a_call_keep_the_ordinary_prefix() {
            let r = both(FLASH, &[text("{")]).await;
            assert_eq!(r.shape, ["X:{", END]);
            let r = both(FLASH, &[text("{"), call("c1")]).await;
            assert_eq!(r.shape, ["X:{", "U:c1", "END:ToolUse"]);
        }

        #[tokio::test]
        async fn a_recognized_incomplete_leak_is_removed_not_turned_into_thinking() {
            let leak = text(r#"{"thought": "unterminated"#);
            let r = both(FLASH, &[leak.clone(), thought("B"), text("answer")]).await;
            assert_eq!(r.shape, ["T:B", "X:answer", END]);
            assert_eq!(
                r.replay,
                Some(json!([{"thought":true,"text":"B"},{"text":"answer"}]))
            );
            let r = both(FLASH, &[leak, call("c1")]).await;
            assert_eq!(r.shape, ["U:c1", "END:ToolUse"]);
            // A complete leak drops only its recognized prefix.
            let r = both(FLASH, &[text(r#"{"thought":"p"}ok"#), thought("B")]).await;
            assert_eq!(r.shape, ["X:ok", "T:B", END]);
        }

        #[tokio::test]
        async fn a_non_flash_model_never_holds_prose_back() {
            let r = both(PRO, &[text("{"), thought("B"), text("answer")]).await;
            assert_eq!(r.shape, ["X:{", "T:B", "X:answer", END]);
            let r = both(PRO, &[thought("B"), text("answer")]).await;
            assert_eq!(r.shape, ["T:B", "X:answer", END]);
        }

        #[tokio::test]
        async fn same_run_continuation_is_not_split() {
            // `{"thou` stays pending until the object closes, then drops its
            // recognized prefix and keeps the suffix of the same run.
            let r = both(FLASH, &[text("{\"thou"), text("ght\":\"x\"} ok")]).await;
            assert_eq!(r.shape, ["X: ok", END]);
        }

        #[tokio::test]
        async fn the_prelude_table_holds_on_both_terminals_and_both_profiles() {
            for model in [FLASH, PRO] {
                // ws → meaningful thought → meaningful text
                let r = both(model, &[text("\n"), thought("T"), text("A")]).await;
                assert_eq!(r.shape, ["X:\n", "T:T", "X:A", END], "{model}");
                assert_eq!(
                    r.replay,
                    Some(json!([{"text":"\n"},{"thought":true,"text":"T"},{"text":"A"}]))
                );
                // ws → blank thought → meaningful text
                let r = both(model, &[text("\n"), thought(" "), text("A")]).await;
                assert_eq!(r.shape, ["X:\n", "X:A", END], "{model}");
                assert_eq!(
                    r.replay,
                    Some(json!([{"text":"\n"},{"thought":true,"text":" "},{"text":"A"}]))
                );
                // ws → function call
                let r = both(model, &[text("\n"), call("c1")]).await;
                assert_eq!(r.shape, ["X:\n", "U:c1", "END:ToolUse"], "{model}");
                assert_eq!(
                    r.replay,
                    Some(json!([
                        {"text":"\n"},
                        {"functionCall":{"name":"read","args":{"p":1}},"callId":"c1"}
                    ]))
                );
                // blank thought → meaningful text → later meaningful thought
                let r = both(model, &[thought(" "), text("A"), thought("T")]).await;
                assert_eq!(r.shape, ["X:A", "T:T", END], "{model}");
                assert_eq!(
                    r.replay,
                    Some(json!([
                        {"thought":true,"text":" "},{"text":"A"},{"thought":true,"text":"T"}
                    ]))
                );
            }
        }

        #[tokio::test]
        async fn whitespace_then_thinking_only_ends_in_the_existing_outcomes() {
            for model in [FLASH, PRO] {
                // ws → unsigned blank thought: empty attempt, retried, nothing public.
                for done in [false, true] {
                    let r = run(model, &[text("\n"), thought(" ")], done).await;
                    assert_eq!(r.requests, 1 + usize::from(retry::EMPTY_RETRIES), "{model}");
                    assert!(
                        !r.shape
                            .iter()
                            .any(|c| c.starts_with(['X', 'T', 'U']) || c == END),
                        "{:?}",
                        r.shape
                    );
                    assert_eq!(r.replay, None);
                }
                // ws → meaningful thought: the Thinking bytes, then THOUGHT_ONLY.
                for done in [false, true] {
                    let r = run(model, &[text("\n"), thought("T")], done).await;
                    assert_eq!(r.requests, 1);
                    assert_eq!(r.shape.len(), 2, "{:?}", r.shape);
                    assert_eq!(r.shape[0], "T:T");
                    assert!(r.shape[1].starts_with("E:") && r.shape[1].contains("thought-only"));
                    assert_eq!(r.replay, None);
                }
                // ws → signed blank thought: THOUGHT_ONLY, nothing fabricated.
                for done in [false, true] {
                    let r = run(model, &[text("\n"), signed(thought(" "), "S")], done).await;
                    assert_eq!(r.requests, 1);
                    assert_eq!(r.shape.len(), 1, "{:?}", r.shape);
                    assert!(r.shape[0].starts_with("E:") && r.shape[0].contains("thought-only"));
                    assert_eq!(r.replay, None);
                }
            }
        }
    }

    // ── Story 22.4: effort negotiation on Cloud Code Assist ────────────────

    mod negotiation {
        use super::*;
        use crate::adapters::effort_store::LearnedStore;
        use crate::domain::models::reasoning::{Adjustment, CapabilitySource, Effort, Reasoning};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

        type Bodies = Arc<parking_lot::Mutex<Vec<serde_json::Value>>>;

        struct Script {
            answers: Vec<ResponseTemplate>,
            bodies: Bodies,
        }

        impl Respond for Script {
            fn respond(&self, request: &Request) -> ResponseTemplate {
                let mut bodies = self.bodies.lock();
                bodies.push(serde_json::from_slice(&request.body).unwrap());
                self.answers[(bodies.len() - 1).min(self.answers.len() - 1)].clone()
            }
        }

        const SSE: &str = concat!(
            "data: ",
            r#"{"response":{"candidates":[{"content":{"parts":[{"text":"hi"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}}}"#,
            "\n\n",
        );

        fn ok() -> ResponseTemplate {
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(SSE)
        }

        /// [synthetic] A Google-style rejection naming a thinking field; no Cloud
        /// Code Assist rejection body has been captured.
        fn names(field: &str) -> ResponseTemplate {
            ResponseTemplate::new(400).set_body_json(serde_json::json!({"error": {
                "code": 400,
                "message": format!("Unknown name '{field}' at 'request.generation_config.thinking_config': Cannot find field."),
                "status": "INVALID_ARGUMENT"}}))
        }

        async fn serve(answers: Vec<ResponseTemplate>) -> (MockServer, Bodies) {
            let server = MockServer::start().await;
            let bodies: Bodies = Arc::default();
            Mock::given(method("POST"))
                .and(path("/v1internal:streamGenerateContent"))
                .respond_with(Script {
                    answers,
                    bodies: bodies.clone(),
                })
                .mount(&server)
                .await;
            (server, bodies)
        }

        async fn run(
            server: &MockServer,
            store: &Arc<LearnedStore>,
            model: &str,
            reasoning: Reasoning,
        ) -> (GeminiCliAdapter, Result<Vec<StreamChunk>, ProviderError>) {
            let (handle, _refresh, _dir) = stored_oauth(PROVIDER_KIND, false, identity()).await;
            let adapter = GeminiCliAdapter::new(handle, server.uri())
                .unwrap()
                .with_learned_store(store.clone());
            let mut opts = options(model);
            opts.reasoning = reasoning;
            let result = match adapter.stream_completion(vec![user("hi")], opts).await {
                Ok(stream) => Ok(stream.collect().await),
                Err(error) => Err(error),
            };
            (adapter, result)
        }

        fn thinking(bodies: &Bodies) -> Vec<serde_json::Value> {
            bodies
                .lock()
                .iter()
                .map(|b| b["request"]["generationConfig"]["thinkingConfig"].clone())
                .collect()
        }

        #[tokio::test]
        async fn story22_4_a_rejected_thinking_field_is_dropped_once_learned_and_announced() {
            let (server, bodies) = serve(vec![names("thinkingBudget"), ok()]).await;
            let store = Arc::new(LearnedStore::open(None));
            let (adapter, result) = run(
                &server,
                &store,
                "gemini-2.5-flash",
                Reasoning::Effort(Effort::High),
            )
            .await;
            let chunks = result.unwrap();
            // The budget went out, was named in the rejection, and the resend is the
            // model's own default: no thinking configuration at all.
            let sent = thinking(&bodies);
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0]["thinkingBudget"], 16384);
            assert!(sent[1].is_null(), "{sent:?}");
            let notice = chunks
                .iter()
                .find_map(|c| match c {
                    StreamChunk::Notice { notice } => Some(*notice),
                    _ => None,
                })
                .expect("a newly learned fact is announced");
            assert_eq!(notice.adjustment, Adjustment::ProviderRejectedEffort);
            assert!(chunks.iter().any(|c| matches!(c, StreamChunk::Text { .. })));
            // The fact overlays this endpoint's listing for that model, as a learned one.
            let row = adapter
                .list_models()
                .into_iter()
                .find(|m| m.model_id == "gemini-2.5-flash")
                .and_then(|m| m.reasoning)
                .expect("a fact");
            assert_eq!(row.source, CapabilitySource::Learned);
        }

        #[tokio::test]
        async fn story22_4_the_default_and_an_unnamed_rejection_are_sent_once() {
            let unnamed = ResponseTemplate::new(400).set_body_json(serde_json::json!({"error":
                {"code":400,"message":"Invalid JSON payload received.","status":"INVALID_ARGUMENT"}}));
            let (server, bodies) = serve(vec![unnamed]).await;
            let store = Arc::new(LearnedStore::open(None));
            // A known row, an unattributed 400: the original error surfaces after one send.
            let (_, result) = run(
                &server,
                &store,
                "gemini-2.5-flash",
                Reasoning::Effort(Effort::High),
            )
            .await;
            assert!(result.is_err());
            assert_eq!(bodies.lock().len(), 1);
            for reasoning in [Reasoning::ModelDefault, Reasoning::Off] {
                bodies.lock().clear();
                let (_, result) = run(&server, &store, "gemini-2.5-flash", reasoning).await;
                assert!(result.is_err());
                assert_eq!(bodies.lock().len(), 1, "{reasoning:?}");
            }
            assert!(store.is_empty());
        }

        #[tokio::test]
        async fn story22_4_the_listing_publishes_the_profile_capability() {
            let (handle, _refresh, _dir) = stored_oauth(PROVIDER_KIND, false, identity()).await;
            let adapter = GeminiCliAdapter::new(handle, "http://127.0.0.1:1".into()).unwrap();
            let listed = adapter.list_models();
            let fact = |id: &str| {
                listed
                    .iter()
                    .find(|m| m.model_id == id)
                    .and_then(|m| m.reasoning)
                    .map(|f| (f.capability, f.source))
            };
            let (cap, source) = fact("gemini-3.1-pro-preview").expect("published");
            assert_eq!(source, CapabilitySource::Bundled);
            assert!(matches!(
                cap,
                crate::domain::models::reasoning::ReasoningCapability::Reasoning(_)
            ));
            assert_eq!(
                fact("gemini-2.0-flash").map(|f| f.0),
                Some(crate::domain::models::reasoning::ReasoningCapability::NonReasoning)
            );
            assert_eq!(
                adapter.effort_gate("gemini-3.1-pro-preview"),
                None,
                "effort is wired"
            );
        }

        #[tokio::test]
        async fn story22_4_a_correction_that_encodes_the_same_bytes_is_never_sent() {
            // `gemini-2.0-flash` does not think: the effort encodes to the default's
            // bytes, so dropping it changes nothing and no resend is made.
            let (server, bodies) = serve(vec![names("thinkingBudget"), ok()]).await;
            let store = Arc::new(LearnedStore::open(None));
            let (_, result) = run(
                &server,
                &store,
                "gemini-2.0-flash",
                Reasoning::Effort(Effort::High),
            )
            .await;
            assert!(result.is_err(), "the original rejection surfaces");
            assert_eq!(bodies.lock().len(), 1);
            assert!(store.is_empty());
        }

        #[tokio::test]
        async fn story22_4_an_unattributed_recovery_on_an_unlisted_row_is_request_local() {
            let odd = ResponseTemplate::new(400).set_body_json(serde_json::json!({"error":
                {"code":400,"message":"Request contains an invalid argument.","status":"INVALID_ARGUMENT"}}));
            let (server, bodies) = serve(vec![odd, ok()]).await;
            let store = Arc::new(LearnedStore::open(None));
            // An id no table lists: its capability is unknown, so the differential
            // fallback recovers this request and learns nothing.
            let (_, result) = run(
                &server,
                &store,
                "gemini-9-unknown-preview",
                Reasoning::Effort(Effort::High),
            )
            .await;
            let chunks = result.unwrap();
            assert_eq!(bodies.lock().len(), 2);
            assert!(
                chunks
                    .iter()
                    .any(|c| matches!(c, StreamChunk::Notice { .. }))
            );
            assert!(store.is_empty(), "an inference is never persisted");
        }
    }

    // ── Story 22.4 round 2: the request's own allowance, whatever the negotiation does ──

    mod allowance {
        use super::*;
        use crate::adapters::provider::http_retry::SendBudget;

        async fn call(adapter: &GeminiCliAdapter, handle: &CredentialHandle) -> Call {
            let resolved = handle.current().await.unwrap();
            let mut call = Call {
                inner: adapter.inner.clone(),
                url: format!(
                    "{}/v1internal:streamGenerateContent?alt=sse",
                    adapter.inner.base
                ),
                messages: vec![user("hi")],
                options: options("gemini-2.5-flash"),
                profile: adapter.inner.profile("gemini-2.5-flash"),
                tool_names: Default::default(),
                resolved,
                auth_retried: false,
                request: None,
                headers: HeaderMap::new(),
                cancel: adapter.inner.abort.arm(),
                negotiation: None,
                budget: None,
            };
            call.encode().unwrap();
            call
        }

        #[tokio::test]
        async fn story22_4_a_spent_budget_refuses_a_send_with_no_negotiation_left() {
            let (handle, _refresh, _dir) = stored_oauth(PROVIDER_KIND, false, identity()).await;
            let (listener, origin) = loopback().await;
            let adapter = GeminiCliAdapter::new(handle.clone(), origin).unwrap();
            let mut call = call(&adapter, &handle).await;
            // The negotiation is gone (a recovery drops it); the allowance is not.
            call.budget = Some(Arc::new(SendBudget::new(
                std::time::Instant::now() + Duration::from_secs(60),
                0,
            )));
            let result = call.open(1).await;
            assert!(matches!(result, Err(ProviderError::Other(_))), "{result:?}");
            assert!(
                listener.accept().now_or_never().is_none(),
                "nothing was sent"
            );
            // An elapsed deadline refuses just the same (a replay after the window).
            call.budget = Some(Arc::new(SendBudget::new(std::time::Instant::now(), 8)));
            assert!(call.open(1).await.is_err());
            assert!(listener.accept().now_or_never().is_none());
        }

        #[tokio::test]
        async fn story22_4_a_wait_never_outlasts_the_requests_deadline() {
            let (handle, _refresh, _dir) = stored_oauth(PROVIDER_KIND, false, identity()).await;
            let (_listener, origin) = loopback().await;
            let adapter = GeminiCliAdapter::new(handle.clone(), origin).unwrap();
            let mut call = call(&adapter, &handle).await;
            let watchdog = Instant::now() + Duration::from_secs(300);
            assert_eq!(
                call.horizon(watchdog, true),
                watchdog,
                "no budget, no deadline"
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            call.budget = Some(Arc::new(SendBudget::new(deadline, 8)));
            assert!(
                call.horizon(watchdog, true) < watchdog,
                "a later wait answers to the deadline"
            );
            assert_eq!(
                call.horizon(watchdog, false),
                watchdog,
                "the first send keeps its own timeout"
            );
        }
    }
}
