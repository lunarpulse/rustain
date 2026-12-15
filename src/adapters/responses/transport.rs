//! Shared Responses HTTP/SSE transport, adapted from oh-my-pi
//! (openai-codex-responses.ts; generic policy: openai-responses.ts,
//! utils/openai-http.ts, utils/empty-completion-retry.ts).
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

use super::{
    Dialect, WireProfile,
    events::{self, EventError, EventMapper},
    request::ResponsesRequest,
    retry,
};
use crate::{
    adapters::{
        anthropic::sse::SseLineBuffer,
        model_catalog_cache::replay_scope,
        provider::{http_retry::possibly_billed_send, request_profile::Alternate},
    },
    domain::{
        errors::ProviderError,
        models::{CompletionOptions, Message, ResolvedAuth, StopReason, StreamChunk, UsageInfo},
    },
    infrastructure::key_resolver::{CredentialHandle, Resolved},
};
use async_trait::async_trait;
use futures::stream::BoxStream;
use reqwest::{
    Response,
    header::{HeaderMap, HeaderValue},
};
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Adapter-lifetime state the transport borrows for every logical request.
pub trait Host: Send + Sync + 'static {
    /// A client built without redirects.
    fn client(&self) -> &reqwest::Client;
    fn credentials(&self) -> &CredentialHandle;
    /// The registry each request's token is armed from before its credential resolves.
    fn abort_slot(&self) -> &AbortSlot;
}

/// Request-scoped provider half: body policy (`WireProfile`), headers, error
/// mapping and redaction. The transport owns attempts, framing and timeouts.
#[async_trait]
pub trait Wire: WireProfile + Send + Sync + 'static {
    /// Every header of one send. Rebuilt before each open and after a 401 recovery.
    fn headers(&self, model: &str, auth: &ResolvedAuth) -> Result<HeaderMap, ProviderError>;
    /// Headers of a successful response and, under the Codex policy, of
    /// `response.metadata` events.
    async fn capture(&mut self, _headers: &HeaderMap) {}
    /// A non-retried HTTP failure; `request` holds the headers that were sent.
    fn http_error(
        &self,
        status: u16,
        headers: &HeaderMap,
        body: &str,
        request: &HeaderMap,
    ) -> ProviderError;
    /// Removes credential material of `request` from provider-supplied text.
    fn redact(&self, message: &str, request: &HeaderMap) -> String;
    /// A 401 recovery replaced the credential: request-scoped state keyed by it
    /// restarts, and `Some(url)` re-derives an endpoint that depends on it.
    fn recovered(&mut self, _resolved: &Resolved) -> Result<Option<String>, ProviderError> {
        Ok(None)
    }
    /// At most one header-only resend of a denied (400/403) attempt, decided
    /// from this request's state only; `sent` holds the denied attempt's headers.
    fn alternate(&mut self, _status: u16, _body: &str, _sent: &HeaderMap) -> Option<Alternate> {
        None
    }
}

/// What a denied attempt's identity alternate produced.
enum Resent {
    Opened(Opened),
    Answer {
        status: u16,
        headers: HeaderMap,
        body: String,
        complete: bool,
    },
    /// The resend got no answer (`None`: its deadline passed); it settled nothing.
    Unanswered(Option<reqwest::Error>),
}

/// The cancellation tokens of the adapter's in-flight requests. Every logical
/// request arms its own token, so concurrent streams never displace each other.
#[derive(Default)]
pub struct AbortSlot(Arc<Mutex<LiveTokens>>);

#[derive(Default)]
struct LiveTokens {
    next: u64,
    tokens: Vec<(u64, CancellationToken)>,
}

fn live(tokens: &Mutex<LiveTokens>) -> MutexGuard<'_, LiveTokens> {
    tokens.lock().unwrap_or_else(PoisonError::into_inner)
}

impl AbortSlot {
    /// Registers a fresh token for a new logical request. Arm before the
    /// credential resolves; dropping the returned guard deregisters the token.
    pub fn arm(&self) -> Armed {
        let cancel = CancellationToken::new();
        let mut live_tokens = live(&self.0);
        let id = live_tokens.next;
        live_tokens.next += 1;
        live_tokens.tokens.push((id, cancel.clone()));
        drop(live_tokens);
        Armed {
            cancel,
            id,
            slot: Arc::clone(&self.0),
        }
    }
    /// Cancels every request armed before this call; later ones are unaffected.
    pub async fn abort(&self) {
        let tokens = std::mem::take(&mut live(&self.0).tokens);
        for (_, cancel) in tokens {
            cancel.cancel();
        }
    }
    #[cfg(test)]
    pub(crate) fn live(&self) -> usize {
        live(&self.0).tokens.len()
    }
}

/// One logical request's registered cancellation token; derefs to the token and
/// deregisters it from its [`AbortSlot`] when dropped.
pub struct Armed {
    cancel: CancellationToken,
    id: u64,
    slot: Arc<Mutex<LiveTokens>>,
}

impl Armed {
    /// Races `work` (credential resolution or recovery) against this request's abort.
    pub async fn run<T>(
        &self,
        work: impl Future<Output = Result<T, ProviderError>>,
    ) -> Result<T, ProviderError> {
        tokio::select! {biased;()=self.cancel.cancelled()=>Err(ProviderError::Cancelled),result=work=>result}
    }
}

impl std::ops::Deref for Armed {
    type Target = CancellationToken;
    fn deref(&self) -> &CancellationToken {
        &self.cancel
    }
}

impl Drop for Armed {
    fn drop(&mut self) {
        live(&self.slot).tokens.retain(|(id, _)| *id != self.id);
    }
}

/// One credential recovery per logical request: `Ok(true)` when `resolved` was
/// replaced by a refreshed grant and the request may be resent.
pub async fn recover_once(
    handle: &CredentialHandle,
    resolved: &mut Resolved,
    used: &mut bool,
) -> Result<bool, ProviderError> {
    if *used {
        return Ok(false);
    }
    *used = true;
    if let Some(refreshed) = handle.recover(resolved).await? {
        *resolved = refreshed;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Attempts per logical open for both policies (omp: `maxRetries: 5`).
const ATTEMPTS: u32 = 6;

/// Derived from the profile's dialect, so request shape and retry policy agree.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RetryPolicy {
    /// `500·n` backoff, 300 000 ms hint ceiling, per-attempt deadline, ≤5 in-band
    /// replays before commit, whitespace-loop replays, `response.metadata` capture.
    Codex,
    /// omp `fetchWithRetry` + openai-responses: exponential backoff, 60 000 ms hint
    /// ceiling, admission-429 bypass, one first-event watchdog spanning attempts,
    /// ≤1 replay before replay-unsafe output, ≤2 empty-completion retries.
    Generic,
}

struct Texts {
    encode: &'static str,
    reuse: &'static str,
    open_timeout: &'static str,
    error_body: &'static str,
    body_transport: &'static str,
    first_event: &'static str,
    idle: &'static str,
    unterminated: &'static str,
    malformed: &'static str,
}

const CODEX_TEXTS: Texts = Texts {
    encode: "Could not encode Codex request",
    reuse: "Could not reuse Codex request body",
    open_timeout: "Codex request timed out before first event",
    error_body: "Could not read Codex error response",
    body_transport: "Codex transport error reading response body",
    first_event: "Codex stream timed out waiting for an event",
    idle: "Codex stream timed out waiting for an event",
    unterminated: "Codex stream ended before terminal completion event",
    malformed: "Could not parse Codex stream event",
};

const GENERIC_TEXTS: Texts = Texts {
    encode: "Could not encode Responses request",
    reuse: "Could not reuse Responses request body",
    open_timeout: "OpenAI responses stream timed out while waiting for the first event",
    error_body: "Could not read Responses error response",
    body_transport: "Responses transport error reading response body",
    first_event: "OpenAI responses stream timed out while waiting for the first event",
    idle: "OpenAI responses stream stalled while waiting for the next event",
    unterminated: "OpenAI responses stream closed before a terminal response event was received",
    malformed: "Could not parse Responses stream event",
};

impl RetryPolicy {
    fn of(dialect: Dialect) -> Self {
        match dialect {
            Dialect::Codex => Self::Codex,
            Dialect::Generic => Self::Generic,
        }
    }
    fn texts(self) -> &'static Texts {
        match self {
            Self::Codex => &CODEX_TEXTS,
            Self::Generic => &GENERIC_TEXTS,
        }
    }
    /// Backoff before the `n`-th retry (1-based) when no hint applies.
    fn default_delay(self, n: u32) -> u64 {
        match self {
            Self::Codex => 500 * u64::from(n),
            Self::Generic => retry::generic_delay(n),
        }
    }
    fn first_event_timeout(self) -> ProviderError {
        ProviderError::ConnectionFailed(self.texts().open_timeout.into())
    }
    /// Codex waits per attempt; Generic waits are also bounded by the watchdog.
    async fn backoff(
        self,
        cancel: &CancellationToken,
        ms: u64,
        watchdog: Instant,
    ) -> Result<(), ProviderError> {
        match self {
            Self::Codex => wait(cancel, retry::delay(ms)).await,
            Self::Generic => {
                tokio::select! {biased;()=cancel.cancelled()=>Err(ProviderError::Cancelled),slept=tokio::time::timeout_at(watchdog,tokio::time::sleep(retry::delay(ms)))=>slept.map_err(|_|self.first_event_timeout())}
            }
        }
    }
}

async fn wait(cancel: &CancellationToken, delay: Duration) -> Result<(), ProviderError> {
    tokio::select! {biased;()=cancel.cancelled()=>Err(ProviderError::Cancelled),()=tokio::time::sleep(delay)=>Ok(())}
}

fn retryable(message: &str) -> EventError {
    EventError {
        message: message.into(),
        retryable: true,
        whitespace_loop: false,
    }
}

/// The final error of an open whose last send got no answer. A refused connection
/// is the typed pre-send proof only when no earlier attempt of this operation may
/// have been delivered (`pending` then holds no accounting-retry marker).
fn final_send_error(error: &reqwest::Error, pending: &VecDeque<StreamChunk>) -> ProviderError {
    if pending
        .iter()
        .any(|chunk| matches!(chunk, StreamChunk::AccountingRetry { .. }))
    {
        crate::adapters::provider::classify_reqwest_error(error)
    } else {
        crate::adapters::provider::classify_send_error(error)
    }
}

fn record_open_retry(pending: &mut VecDeque<StreamChunk>, possibly_billed: bool) {
    if possibly_billed {
        pending.push_back(StreamChunk::AccountingRetry { usage: None });
    }
}

/// Only terminal error envelopes can establish failed-attempt counters.
fn failed_usage(value: &Value, policy: RetryPolicy) -> Option<UsageInfo> {
    let kind = value["type"].as_str()?;
    if !matches!(
        kind,
        "response.failed" | "response.incomplete" | "response.completed" | "response.done"
    ) {
        return None;
    }
    let response = &value["response"];
    let status = response["status"].as_str();
    let failed = kind == "response.failed"
        || matches!(status, Some("failed" | "cancelled"))
        || (policy == RetryPolicy::Generic
            && (kind == "response.incomplete" || status == Some("incomplete"))
            && response["incomplete_details"]["reason"] == "content_filter");
    let usage = events::parse_usage(response.get("usage").filter(|_| failed)?);
    usage.counters_observed.then_some(usage)
}

/// One logical request: its credential, profile and once-encoded body.
struct Exchange<H, W> {
    host: Arc<H>,
    policy: RetryPolicy,
    resolved: Resolved,
    auth_retried: bool,
    wire: W,
    model: String,
    /// Header-less POST carrying the body encoded once per logical request.
    request: reqwest::Request,
    cancel: Armed,
    headers: HeaderMap,
    /// The final 400/422 answer of the last `open`, bounded, for effort
    /// negotiation (Story 22.1b). Never mapped, logged or shown.
    rejected: Option<(u16, String, bool)>,
    /// Every physical send of this logical request charges it (Story 22.1b);
    /// `None` when the request does not negotiate.
    budget: Option<Arc<crate::adapters::provider::http_retry::SendBudget>>,
}

struct Opened {
    response: Response,
    deadline: Instant,
}

impl<H: Host, W: Wire> Exchange<H, W> {
    fn mapper(&self) -> EventMapper {
        // Captured items carry the stamp a later request replays them by: the
        // provider, model and scope of the credential that produced them (the
        // recovered one after a 401 recovery).
        let mapper = match self.wire.capture_provider() {
            Some(provider) => EventMapper::with_replay(
                provider,
                &self.model,
                replay_scope(provider, &self.resolved),
            ),
            None => EventMapper::new(),
        };
        mapper.with_dialect(self.wire.dialect())
    }

    /// One physical send of this logical request; `false` = the budget is spent.
    fn charge(&self) -> bool {
        self.budget.as_ref().is_none_or(|budget| budget.charge())
    }

    async fn open(&mut self, pending: &mut VecDeque<StreamChunk>) -> Result<Opened, ProviderError> {
        let policy = self.policy;
        let texts = policy.texts();
        let mut attempt: u32 = 0;
        // Only headers vary between sends: auth after recovery, captured turn state on replay.
        self.headers = self.wire.headers(&self.model, &self.resolved.auth)?;
        let watchdog = Instant::now() + retry::stream_timeout();
        loop {
            let mut request = self
                .request
                .try_clone()
                .ok_or_else(|| ProviderError::Other(texts.reuse.into()))?;
            *request.headers_mut() = self.headers.clone();
            let deadline = match policy {
                RetryPolicy::Codex => Instant::now() + retry::stream_timeout(),
                RetryPolicy::Generic => watchdog,
            };
            if !self.charge() {
                return Err(policy.first_event_timeout());
            }
            let sent = tokio::select! {biased;()=self.cancel.cancelled()=>return Err(ProviderError::Cancelled),result=tokio::time::timeout_at(deadline,self.host.client().execute(request))=>result};
            let response = match sent {
                Ok(Ok(response)) => response,
                Err(_) if policy == RetryPolicy::Generic => {
                    return Err(policy.first_event_timeout());
                }
                other => {
                    let ambiguous = match &other {
                        Ok(Err(error)) => possibly_billed_send(error),
                        _ => true,
                    };
                    if attempt + 1 < ATTEMPTS
                        && !(ambiguous && crate::adapters::provider::ambiguous_resend_forbidden())
                    {
                        attempt += 1;
                        policy
                            .backoff(&self.cancel, policy.default_delay(attempt), watchdog)
                            .await?;
                        record_open_retry(
                            pending,
                            match &other {
                                Ok(Err(error)) => possibly_billed_send(error),
                                _ => true,
                            },
                        );
                        continue;
                    }
                    return Err(match other {
                        Ok(Err(e)) => final_send_error(&e, pending),
                        _ => policy.first_event_timeout(),
                    });
                }
            };
            let status = response.status().as_u16();
            if response.status().is_success() {
                self.wire.capture(response.headers()).await;
                let deadline = match policy {
                    RetryPolicy::Codex => deadline,
                    // Headers arrived: the first-event timer restarts for the body.
                    RetryPolicy::Generic => Instant::now() + retry::stream_timeout(),
                };
                return Ok(Opened { response, deadline });
            }
            // A recovery may refresh over the network: an abort ends it promptly.
            if status == 401
                && self
                    .cancel
                    .run(recover_once(
                        self.host.credentials(),
                        &mut self.resolved,
                        &mut self.auth_retried,
                    ))
                    .await?
            {
                if let Some(url) = self.wire.recovered(&self.resolved)? {
                    *self.request.url_mut() = url
                        .parse()
                        .map_err(|_| ProviderError::Other(texts.reuse.into()))?;
                }
                self.headers = self.wire.headers(&self.model, &self.resolved.auth)?;
                continue;
            }
            let headers = response.headers().clone();
            let body = tokio::select! {biased;()=self.cancel.cancelled()=>return Err(ProviderError::Cancelled),body=tokio::time::timeout_at(deadline,crate::adapters::provider::http_retry::bounded_text(response))=>body};
            let (body, complete) = match body {
                Ok(Ok(body)) => body,
                Err(_) if policy == RetryPolicy::Generic => {
                    return Err(policy.first_event_timeout());
                }
                _ => {
                    if attempt + 1 < ATTEMPTS
                        && retry::retry_status(status)
                        && !crate::adapters::provider::http_retry::resend_forbidden_after(
                            status, "",
                        )
                    {
                        attempt += 1;
                        policy
                            .backoff(&self.cancel, policy.default_delay(attempt), watchdog)
                            .await?;
                        record_open_retry(
                            pending,
                            status != 429 && !retry::admission_rejection(&headers, ""),
                        );
                        continue;
                    }
                    return Err(ProviderError::ConnectionFailed(texts.error_body.into()));
                }
            };
            let (status, headers, body, complete) = match self
                .resend_alternate(status, headers, body, complete, deadline)
                .await?
            {
                Resent::Opened(opened) => return Ok(opened),
                Resent::Answer {
                    status,
                    headers,
                    body,
                    complete,
                } => (status, headers, body, complete),
                // As an unanswered send above: the denial is not the answer.
                Resent::Unanswered(error) => {
                    if error.is_none() && policy == RetryPolicy::Generic {
                        return Err(policy.first_event_timeout());
                    }
                    let ambiguous = error.as_ref().is_none_or(possibly_billed_send);
                    if attempt + 1 < ATTEMPTS
                        && !(ambiguous && crate::adapters::provider::ambiguous_resend_forbidden())
                    {
                        attempt += 1;
                        policy
                            .backoff(&self.cancel, policy.default_delay(attempt), watchdog)
                            .await?;
                        record_open_retry(pending, error.as_ref().is_none_or(possibly_billed_send));
                        continue;
                    }
                    return Err(match error {
                        Some(e) => final_send_error(&e, pending),
                        None => policy.first_event_timeout(),
                    });
                }
            };
            let hint = retry::hint(&headers, &body, crate::infrastructure::utils::auth_now_ms());
            if attempt + 1 < ATTEMPTS
                && retry::retry_status(status)
                && !crate::adapters::provider::http_retry::resend_forbidden_after(status, &body)
            {
                let delay = match policy {
                    RetryPolicy::Codex => hint
                        .is_none_or(|v| v <= retry::CODEX_MAX_DELAY_MS)
                        .then(|| hint.unwrap_or(policy.default_delay(attempt + 1))),
                    // A hint above the ceiling, a proxy admission rejection or a
                    // body-read timeout of this full-replay request is surfaced.
                    RetryPolicy::Generic => (hint.is_none_or(|v| v <= retry::GENERIC_MAX_DELAY_MS)
                        && !retry::admission_rejection(&headers, &body)
                        && !retry::request_body_read_timeout(status, &body))
                    .then(|| {
                        hint.unwrap_or_else(|| policy.default_delay(attempt + 1))
                            .min(retry::GENERIC_MAX_DELAY_MS)
                    }),
                };
                if let Some(delay) = delay {
                    attempt += 1;
                    policy.backoff(&self.cancel, delay, watchdog).await?;
                    record_open_retry(
                        pending,
                        status != 429
                            && (policy == RetryPolicy::Generic
                                || (!retry::admission_rejection(&headers, &body)
                                    && !retry::request_body_read_timeout(status, &body))),
                    );
                    continue;
                }
            }
            if matches!(status, 400 | 422) {
                self.rejected = Some((status, body.clone(), complete));
            }
            return Err(self.wire.http_error(status, &headers, &body, &self.headers));
        }
    }

    /// The identity alternate of a denied attempt: one resend with the state's
    /// headers, settled with its answer. Without one, the denial is the answer.
    async fn resend_alternate(
        &mut self,
        status: u16,
        headers: HeaderMap,
        body: String,
        complete: bool,
        deadline: Instant,
    ) -> Result<Resent, ProviderError> {
        // An identity alternate is a resend: a routed or limited call never makes
        // one after a status that may have been served.
        if !matches!(status, 400 | 403)
            || crate::adapters::provider::http_retry::resend_forbidden_after(status, &body)
        {
            return Ok(Resent::Answer {
                status,
                headers,
                body,
                complete,
            });
        }
        let Some(alternate) = self.wire.alternate(status, &body, &self.headers) else {
            return Ok(Resent::Answer {
                status,
                headers,
                body,
                complete,
            });
        };
        if !self.charge() {
            return Err(self.policy.first_event_timeout());
        }
        let mut request = self
            .request
            .try_clone()
            .ok_or_else(|| ProviderError::Other(self.policy.texts().reuse.into()))?;
        let mut sent = self.headers.clone();
        for (name, value) in &alternate.headers {
            sent.insert(name, value.clone());
        }
        *request.headers_mut() = sent;
        let answer = tokio::select! {biased;()=self.cancel.cancelled()=>return Err(ProviderError::Cancelled),result=tokio::time::timeout_at(deadline,self.host.client().execute(request))=>result};
        let response = match answer {
            Ok(Ok(response)) => response,
            // omp: a resend that never answered settles nothing (the learned
            // identity stays); the attempt loop retries its failure.
            Ok(Err(error)) => return Ok(Resent::Unanswered(Some(error))),
            Err(_) => return Ok(Resent::Unanswered(None)),
        };
        let ok = response.status().is_success();
        (alternate.settle)(ok);
        if ok {
            self.wire.capture(response.headers()).await;
            let deadline = match self.policy {
                RetryPolicy::Codex => deadline,
                RetryPolicy::Generic => Instant::now() + retry::stream_timeout(),
            };
            return Ok(Resent::Opened(Opened { response, deadline }));
        }
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = tokio::select! {biased;()=self.cancel.cancelled()=>return Err(ProviderError::Cancelled),body=tokio::time::timeout_at(deadline,crate::adapters::provider::http_retry::bounded_text(response))=>body};
        let (body, complete) = body.ok().and_then(Result::ok).unwrap_or_default();
        Ok(Resent::Answer {
            status,
            headers,
            body,
            complete,
        })
    }
}

struct StreamState<H, W> {
    ctx: Exchange<H, W>,
    response: Option<Response>,
    buffer: SseLineBuffer,
    mapper: EventMapper,
    pending: VecDeque<StreamChunk>,
    retry_at: Option<Instant>,
    retry_usage: Option<UsageInfo>,
    deadline: Instant,
    /// This attempt parsed an event: later timeouts are idle stalls.
    seen_event: bool,
    /// Generic: this attempt saw replay-unsafe output, so it is never replayed.
    unsafe_seen: bool,
    retries: u8,
    whitespace_retries: u8,
    empty_retries: u8,
    finished: bool,
}

impl<H: Host, W: Wire> StreamState<H, W> {
    /// In-band replay delay for a failed attempt, or `None` when the failure ends the turn.
    fn replay_delay(&mut self, error: &EventError) -> Option<u64> {
        match self.ctx.policy {
            RetryPolicy::Codex => {
                if self.mapper.committed() {
                    None
                } else if error.whitespace_loop {
                    (self.whitespace_retries < 2).then(|| {
                        self.whitespace_retries += 1;
                        250 * u64::from(self.whitespace_retries)
                    })
                } else {
                    (error.retryable && self.retries < 5).then(|| {
                        self.retries += 1;
                        500 * u64::from(self.retries)
                    })
                }
            }
            RetryPolicy::Generic => (!self.unsafe_seen && error.retryable && self.retries < 1)
                .then(|| {
                    self.retries += 1;
                    500
                }),
        }
    }

    /// omp `withReplaySafeStreamRetry`: a plain stop with no committed output,
    /// no error and at most one output token is re-requested, at most twice.
    fn empty_completion(&self, terminal_batch: &[StreamChunk]) -> bool {
        self.ctx.policy == RetryPolicy::Generic
            && self.empty_retries < 2
            && !self.mapper.committed()
            && terminal_batch.iter().any(|chunk| {
                matches!(
                    chunk,
                    StreamChunk::TurnComplete {
                        stop_reason: StopReason::EndTurn,
                        explicit_terminal: true,}
                )
            })
            && !terminal_batch.iter().any(
                |chunk| matches!(chunk, StreamChunk::Usage { usage, .. } if usage.output_tokens > 1),
            )
    }

    async fn pull(&mut self) -> Option<StreamChunk> {
        loop {
            if let Some(chunk) = self.pending.pop_front() {
                return Some(chunk);
            }
            if self.finished {
                return None;
            }
            if self.response.is_none() {
                self.reopen().await;
                continue;
            }
            let texts = self.ctx.policy.texts();
            let received = tokio::select! {biased;()=self.ctx.cancel.cancelled()=>{self.finished=true;self.response.take();return Some(StreamChunk::inferred_terminal(StopReason::Cancelled));},value=tokio::time::timeout_at(self.deadline,self.response.as_mut().expect("live response").chunk())=>value};
            let mut failure = None;
            let (frames, eof) = match received {
                Ok(Ok(Some(bytes))) => (self.buffer.feed(&bytes), false),
                // Services do not always close the final event with a blank line.
                Ok(Ok(None)) => (self.buffer.finish(), true),
                Ok(Err(_)) => {
                    failure = Some(retryable(texts.body_transport));
                    (Vec::new(), false)
                }
                Err(_) => {
                    let message = if self.seen_event {
                        texts.idle
                    } else {
                        texts.first_event
                    };
                    // omp aborts the request on its own first-event or idle timeout,
                    // which rules out a Generic replay; Codex keeps its in-band replays.
                    failure = Some(EventError {
                        message: message.into(),
                        retryable: self.ctx.policy == RetryPolicy::Codex,
                        whitespace_loop: false,
                    });
                    (Vec::new(), false)
                }
            };
            let mut empty = false;
            let mut retry_usage = None;
            for frame in frames {
                if frame.data.trim().is_empty() {
                    continue;
                }
                if frame.data.trim() == "[DONE]" {
                    if !self.mapper.terminal() {
                        failure = Some(retryable(texts.unterminated));
                    }
                    break;
                }
                let value: Value = match serde_json::from_str(&frame.data) {
                    Ok(v) => v,
                    Err(_) => {
                        failure = Some(retryable(texts.malformed));
                        break;
                    }
                };
                // Generic timers count only omp's progress events; Codex restarts
                // them on every event.
                if self.ctx.policy == RetryPolicy::Codex || events::progress(&value) {
                    self.deadline = Instant::now() + retry::stream_timeout();
                    self.seen_event = true;
                }
                match self.ctx.policy {
                    RetryPolicy::Codex if value["type"] == "response.metadata" => {
                        let mut headers = HeaderMap::new();
                        if let Some(values) = value["headers"].as_object() {
                            for key in ["x-codex-turn-state", "x-models-etag"] {
                                if let Some(value) = values
                                    .get(key)
                                    .and_then(|v| v.as_str())
                                    .and_then(|v| v.parse::<HeaderValue>().ok())
                                {
                                    headers.insert(key, value);
                                }
                            }
                        }
                        self.ctx.wire.capture(&headers).await;
                    }
                    RetryPolicy::Generic if events::replay_unsafe(&value) => {
                        self.unsafe_seen = true;
                    }
                    _ => {}
                }
                let terminal_usage = failed_usage(&value, self.ctx.policy);
                match self.mapper.event(value) {
                    Ok(chunks) => {
                        // Decide before forwarding: a retried empty completion drops its
                        // whole terminal batch, replay items and usage included.
                        if self.mapper.terminal() && self.empty_completion(&chunks) {
                            if crate::adapters::provider::ambiguous_resend_forbidden() {
                                // An admitted attempt is never reissued: the completed
                                // empty answer and its proved usage are the result.
                                self.pending.extend(chunks);
                                self.finished = true;
                                self.response.take();
                                break;
                            }
                            empty = true;
                            retry_usage = chunks.into_iter().find_map(|chunk| match chunk {
                                StreamChunk::Usage { usage, .. } if usage.counters_observed => {
                                    Some(usage)
                                }
                                _ => None,
                            });
                            self.response.take();
                            break;
                        }
                        self.pending.extend(chunks);
                    }
                    Err(mut error) => {
                        retry_usage = terminal_usage;
                        // Only provider-supplied text crosses this redaction boundary.
                        error.message = self.ctx.wire.redact(&error.message, &self.ctx.headers);
                        failure = Some(error);
                        break;
                    }
                }
                if self.mapper.terminal() {
                    self.finished = true;
                    self.response.take();
                    break;
                }
            }
            if eof && failure.is_none() && !self.finished && !empty {
                failure = Some(retryable(texts.unterminated));
            }
            let delay = if empty {
                self.empty_retries += 1;
                // A fresh request, as omp re-runs the whole attempt: its replay budget restarts.
                self.retries = 0;
                Some(500u64 << (self.empty_retries - 1))
            } else if let Some(error) = failure {
                self.response.take();
                match self
                    .replay_delay(&error)
                    .filter(|_| !crate::adapters::provider::ambiguous_resend_forbidden())
                {
                    Some(delay) => Some(delay),
                    None => {
                        self.finished = true;
                        if let Some(usage) = retry_usage.take() {
                            self.pending
                                .push_back(StreamChunk::AccountingUsage { usage });
                        }
                        self.pending.push_back(StreamChunk::Error {
                            content: error.message,
                        });
                        None
                    }
                }
            } else {
                None
            };
            let Some(delay) = delay else {
                continue;
            };
            self.pending.clear();
            if let Some(usage) = &retry_usage {
                self.pending.push_back(StreamChunk::AccountingUsage {
                    usage: usage.clone(),
                });
            }
            self.retry_usage = retry_usage;
            self.retry_at = Some(Instant::now() + retry::delay(delay));
        }
    }

    async fn reopen(&mut self) {
        if let Some(retry_at) = self.retry_at.take() {
            tokio::select! {biased;
                () = self.ctx.cancel.cancelled() => self.finish_cancelled(),
                () = tokio::time::sleep_until(retry_at) => {
                    self.pending.push_back(StreamChunk::AccountingRetry {
                        usage: self.retry_usage.take(),
                    });
                }
            }
            return;
        }
        match self.ctx.open(&mut self.pending).await {
            Ok(opened) => {
                self.response = Some(opened.response);
                self.deadline = opened.deadline;
                self.buffer = SseLineBuffer::new();
                self.mapper = self.ctx.mapper();
                self.seen_event = false;
                self.unsafe_seen = false;
            }
            Err(ProviderError::Cancelled) => self.finish_cancelled(),
            Err(error) => {
                self.finished = true;
                self.pending.push_back(StreamChunk::Error {
                    content: error.to_string(),
                });
            }
        }
    }

    fn finish_cancelled(&mut self) {
        self.finished = true;
        self.pending
            .push_back(StreamChunk::inferred_terminal(StopReason::Cancelled));
    }
}

/// Encode the body once, open with the profile's retry policy and stream the
/// mapped chunks. Dropping the stream drops the response (closing the
/// connection). `cancel` was armed from `host.abort_slot()` before `resolved`
/// was resolved, so `abort()` cancels the request from its first await; the
/// stream deregisters it when finished or dropped.
pub async fn stream<H: Host, W: Wire>(
    host: Arc<H>,
    url: &str,
    cancel: Armed,
    resolved: Resolved,
    wire: W,
    messages: Vec<Message>,
    options: CompletionOptions,
) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
    let policy = RetryPolicy::of(wire.dialect());
    // History, options and request-scoped metadata fix the body: encode it once,
    // then reuse it across transport attempts, 401 recovery and in-band replays.
    // Stored items replay only to the credential scope that produced them.
    let scope = wire
        .replay_provider()
        .map(|provider| replay_scope(provider, &resolved));
    // Story 22.1b: an explicit effort on a negotiating endpoint keeps its rebuild
    // recipe (history, options, scope) until the response opens; otherwise the
    // history is dropped as before.
    let link = wire.effort_link();
    if link.is_some() {
        crate::domain::services::turn_reasoning::mark_effort_in_use();
    }
    let mut negotiation = link.as_ref().and_then(|link| {
        link.learning.note_resolved(url, &resolved);
        crate::adapters::provider::effort_negotiation::Negotiation::new(
            link.learning.route,
            link.learning.fields,
            &options.model,
            options.reasoning,
            link.catalogue.is_some(),
        )
    });
    let budget = negotiation.as_ref().map(|n| n.budget());
    let encode = |wire: &W, options: &CompletionOptions, messages: &[Message]| {
        serde_json::to_vec(&ResponsesRequest::new(
            messages,
            options,
            wire,
            scope.as_deref(),
        ))
        .map_err(|_| ProviderError::Other(policy.texts().encode.into()))
    };
    let body = encode(&wire, &options, &messages)?;
    let recipe = negotiation.is_some().then_some(messages);
    let mut options = options;
    let request = host
        .client()
        .post(url)
        .body(body)
        .build()
        .map_err(|e| crate::adapters::provider::classify_reqwest_error(&e))?;
    // The request's own immutable learning key: its endpoint (as built), the
    // credential it resolved and its model.
    if let (Some(link), Some(n)) = (&link, negotiation.take()) {
        let key = link
            .learning
            .request_key(request.url().as_str(), &resolved, &options.model);
        negotiation = Some(n.with_key(Some(key)));
    }
    let mut ctx = Exchange {
        host,
        policy,
        resolved,
        auth_retried: false,
        wire,
        model: options.model.clone(),
        request,
        cancel,
        headers: HeaderMap::new(),
        rejected: None,
        budget,
    };
    let mut pending = VecDeque::new();
    let opened = loop {
        let error = match ctx.open(&mut pending).await {
            Ok(opened) => break opened,
            Err(error) => error,
        };
        // A rejected effort is corrected at most twice, never after a cancel and
        // only where a resend after this status is allowed at all, and only while
        // the credential and endpoint the request started with are still in use.
        let same_identity = identity_unchanged(link.as_ref(), negotiation.as_ref(), &ctx);
        let next = ctx.rejected.take().and_then(|(status, body, complete)| {
            if !same_identity
                || ctx.cancel.is_cancelled()
                || crate::adapters::provider::http_retry::resend_forbidden_after(status, &body)
            {
                return None;
            }
            negotiation.as_mut()?.on_rejection(status, &body, complete)
        });
        let (Some(next), Some(messages)) = (next, recipe.as_deref()) else {
            return Err(error);
        };
        options.reasoning = next;
        ctx.wire.set_effort(next);
        let body = encode(&ctx.wire, &options, messages)?;
        replace_body(&mut ctx, body)?;
    };
    // A corrected send was accepted: the fact is learned now, once.
    // ... and only if the accepted send was still the identity it started as.
    let unchanged = identity_unchanged(link.as_ref(), negotiation.as_ref(), &ctx);
    if let (Some(link), Some(n)) = (&link, negotiation.as_mut())
        && let Some(learned) = n.accepted()
        && unchanged
    {
        pending.push_back(link.learning.learn(n.key(), link.catalogue, learned));
    }
    let mapper = ctx.mapper();
    let state = StreamState {
        ctx,
        response: Some(opened.response),
        buffer: SseLineBuffer::new(),
        mapper,
        pending,
        retry_at: None,
        retry_usage: None,
        deadline: opened.deadline,
        seen_event: false,
        unsafe_seen: false,
        retries: 0,
        whitespace_retries: 0,
        empty_retries: 0,
        finished: false,
    };
    Ok(Box::pin(futures::stream::unfold(
        state,
        |mut state| async move {
            let chunk = state.pull().await?;
            Some((chunk, state))
        },
    )))
}

/// Whether the request still sends as the credential and to the endpoint its
/// negotiation started with (a 401 recovery may have changed either).
fn identity_unchanged<H: Host, W: Wire>(
    link: Option<&crate::adapters::provider::effort_negotiation::EffortLink>,
    negotiation: Option<&crate::adapters::provider::effort_negotiation::Negotiation>,
    ctx: &Exchange<H, W>,
) -> bool {
    match (link, negotiation.and_then(|n| n.key())) {
        (Some(link), Some(start)) => {
            link.learning
                .request_key(ctx.request.url().as_str(), &ctx.resolved, &ctx.model)
                == *start
        }
        _ => false,
    }
}

/// Replace the body of the request in flight, keeping its CURRENT URL (a 401
/// recovery may have re-rooted it): a correction never goes back to an origin
/// the request left.
fn replace_body<H: Host, W: Wire>(
    ctx: &mut Exchange<H, W>,
    body: Vec<u8>,
) -> Result<(), ProviderError> {
    let current = ctx.request.url().clone();
    ctx.request = ctx
        .host
        .client()
        .post(current)
        .body(body)
        .build()
        .map_err(|e| crate::adapters::provider::classify_reqwest_error(&e))?;
    Ok(())
}

/// Credential and loopback fixtures of the Responses and Gemini CLI cancellation tests.
#[cfg(test)]
pub(crate) mod test_support {
    use crate::{
        adapters::auth_store::FileAuthStore,
        domain::{
            models::{
                CompletionOptions, Credential, CredentialIdentity, CredentialOrigin, Message,
                OAuthCredential,
            },
            ports::{AuthStorePort, OAuthRefreshPort, RefreshFailure, RefreshedTokens},
        },
        infrastructure::key_resolver::{CredentialHandle, KeyResolver},
    };
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::Notify,
    };

    /// The resolver clock of every fixture.
    pub(crate) const NOW: i64 = 1_000_000_000;

    /// Refresh exchanges that never finish; `entered` is signalled on entry.
    #[derive(Default)]
    pub(crate) struct HeldRefresh {
        pub(crate) entered: Notify,
        calls: AtomicUsize,
    }

    impl HeldRefresh {
        pub(crate) fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl OAuthRefreshPort for HeldRefresh {
        async fn refresh(
            &self,
            _: &str,
            _: &OAuthCredential,
        ) -> Result<RefreshedTokens, RefreshFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            std::future::pending().await
        }
    }

    /// A handle over one stored OAuth row of `provider` in a fresh file store. A
    /// `stale` row refreshes before it resolves; a fresh one only on recovery.
    pub(crate) async fn stored_oauth(
        provider: &str,
        stale: bool,
        identity: CredentialIdentity,
    ) -> (CredentialHandle, Arc<HeldRefresh>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FileAuthStore::at(dir.path().join("auth.json")));
        let credential = Credential::OAuth(OAuthCredential {
            access: "STORED-ACCESS".into(),
            refresh: "STORED-REFRESH".into(),
            expires_at_ms: if stale { 0 } else { NOW + 3_600_000 },
            authorized_at_ms: None,
            identity,
            routing: Default::default(),
        });
        store
            .upsert(provider, credential, CredentialOrigin::Login, false)
            .await
            .unwrap();
        let refresh = Arc::new(HeldRefresh::default());
        let resolver = Arc::new(KeyResolver::new(store, refresh.clone(), Arc::new(|| NOW)));
        let handle = CredentialHandle::new(
            resolver,
            provider.to_owned(),
            Vec::new(),
            crate::domain::services::key_cascade::RowPolicy::ANY,
            None,
        );
        (handle, refresh, dir)
    }

    pub(crate) fn user(text: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "role": "user", "content": text, "images": [], "toolResults": [], "toolUses": [],
            "contextPrefix": null
        }))
        .unwrap()
    }

    pub(crate) fn options(model: &str) -> CompletionOptions {
        serde_json::from_value(serde_json::json!({
            "model": model, "maxTokens": 256, "systemPrompt": "policy", "temperature": 0.7,
            "tools": []
        }))
        .unwrap()
    }

    /// A loopback listener and its `http://` origin.
    pub(crate) async fn loopback() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        (listener, origin)
    }

    /// Bounds a structural wait so a regression fails instead of hanging.
    pub(crate) async fn within<F: Future>(future: F) -> F::Output {
        tokio::time::timeout(Duration::from_secs(10), future)
            .await
            .expect("structural gate reached")
    }

    /// Accepts one connection and reads one complete request from it.
    pub(crate) async fn accept(listener: &TcpListener) -> TcpStream {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        let head = loop {
            if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
            let count = socket.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0, "request closed before its head");
            bytes.extend_from_slice(&buffer[..count]);
        };
        let length = String::from_utf8_lossy(&bytes[..head])
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while bytes.len() < head + length {
            let count = socket.read(&mut buffer).await.unwrap();
            assert_ne!(count, 0, "request closed before its body");
            bytes.extend_from_slice(&buffer[..count]);
        }
        socket
    }

    /// Answers 401 and ends the connection, so a resend needs a new one.
    pub(crate) async fn reject(socket: &mut TcpStream) {
        socket
            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
        socket.flush().await.unwrap();
    }

    /// Opens an event stream whose body never arrives.
    pub(crate) async fn hold_open(socket: &mut TcpStream) {
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await
            .unwrap();
        socket.flush().await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::*, *};
    use crate::{
        adapters::noop::NoOpAuthStore,
        domain::models::{CredentialIdentity, SecretString},
        infrastructure::key_resolver::compose,
    };
    use futures::{FutureExt, StreamExt};

    struct TestHost {
        client: reqwest::Client,
        handle: CredentialHandle,
        abort: AbortSlot,
    }

    impl TestHost {
        fn new(handle: CredentialHandle) -> Arc<Self> {
            Arc::new(Self {
                client: reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .unwrap(),
                handle,
                abort: AbortSlot::default(),
            })
        }
    }

    impl Host for TestHost {
        fn client(&self) -> &reqwest::Client {
            &self.client
        }
        fn credentials(&self) -> &CredentialHandle {
            &self.handle
        }
        fn abort_slot(&self) -> &AbortSlot {
            &self.abort
        }
    }

    struct TestWire(Dialect);

    impl WireProfile for TestWire {
        fn dialect(&self) -> Dialect {
            self.0
        }
        fn prompt_cache_key(&self) -> Option<&str> {
            None
        }
        fn client_metadata(&self) -> Option<&Value> {
            None
        }
    }

    #[async_trait]
    impl Wire for TestWire {
        fn headers(&self, _: &str, auth: &ResolvedAuth) -> Result<HeaderMap, ProviderError> {
            let bearer = format!("Bearer {}", auth.bearer_secret().expose_secret());
            let mut headers = HeaderMap::new();
            headers.insert(
                "authorization",
                HeaderValue::try_from(bearer).map_err(|_| ProviderError::AuthenticationFailed)?,
            );
            Ok(headers)
        }
        fn http_error(&self, status: u16, _: &HeaderMap, _: &str, _: &HeaderMap) -> ProviderError {
            ProviderError::Other(format!("HTTP {status}"))
        }
        fn redact(&self, message: &str, _: &HeaderMap) -> String {
            message.to_owned()
        }
    }

    fn runtime_handle() -> CredentialHandle {
        let resolver = compose(
            Arc::new(NoOpAuthStore),
            Arc::new(HeldRefresh::default()),
            Arc::new(|| NOW),
        );
        CredentialHandle::runtime(resolver, "test".into(), SecretString::new("KEY".into()))
    }

    #[tokio::test]
    async fn abort_slot_arms_one_token_per_request() {
        let slot = AbortSlot::default();
        let first = slot.arm();
        let second = slot.arm();
        drop(slot.arm());
        assert_eq!(slot.live(), 2, "a dropped request leaves no stale token");
        slot.abort().await;
        assert!(first.is_cancelled() && second.is_cancelled());
        let later = slot.arm();
        assert!(
            !later.is_cancelled(),
            "an abort never reaches a later request"
        );
        drop((first, second));
        assert_eq!(slot.live(), 1);
        drop(later);
        assert_eq!(slot.live(), 0);
    }

    /// Keystone (c): every stream in flight on one adapter is cancelled.
    #[tokio::test]
    async fn abort_cancels_every_concurrent_stream() {
        let (listener, origin) = loopback().await;
        let url = format!("{origin}/responses");
        let host = TestHost::new(runtime_handle());
        let mut streams = Vec::new();
        let mut sockets = Vec::new();
        for _ in 0..2 {
            let cancel = host.abort_slot().arm();
            let resolved = cancel.run(host.handle.current()).await.unwrap();
            let request = vec![user("hi")];
            let (opened, socket) = tokio::join!(
                stream(
                    host.clone(),
                    &url,
                    cancel,
                    resolved,
                    TestWire(Dialect::Codex),
                    request,
                    options("m")
                ),
                async {
                    let mut socket = within(accept(&listener)).await;
                    hold_open(&mut socket).await;
                    socket
                }
            );
            streams.push(opened.unwrap());
            sockets.push(socket);
        }
        assert_eq!(host.abort.live(), 2, "each stream owns its token");
        host.abort_slot().abort().await;
        for opened in &mut streams {
            let chunk = within(opened.next()).await;
            assert!(
                matches!(
                    chunk,
                    Some(StreamChunk::TurnComplete {
                        stop_reason: StopReason::Cancelled,
                        ..
                    })
                ),
                "every in-flight stream ends cancelled"
            );
            assert!(within(opened.next()).await.is_none());
        }
        let later = host.abort_slot().arm();
        assert!(
            !later.is_cancelled(),
            "an abort never reaches a later request"
        );
        drop(later);
        drop(streams);
        assert_eq!(
            host.abort.live(),
            0,
            "finished streams leave no stale token"
        );
    }

    /// Completion fidelity through the real transport: only a terminal event with a status
    /// consistent with its type completes; EOF, an unreadable frame, an unfinished status and
    /// after committed output end in an error and NO completion.
    #[tokio::test]
    async fn only_a_consistent_terminal_event_completes_the_stream() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        async fn chunks(body: String) -> Vec<StreamChunk> {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(ResponseTemplate::new(200).set_body_string(body))
                .mount(&server)
                .await;
            let host = TestHost::new(runtime_handle());
            let cancel = host.abort_slot().arm();
            let resolved = host.handle.current().await.unwrap();
            within(
                within(stream(
                    host,
                    &format!("{}/responses", server.uri()),
                    cancel,
                    resolved,
                    TestWire(Dialect::Generic),
                    vec![user("hi")],
                    options("m"),
                ))
                .await
                .unwrap()
                .collect::<Vec<_>>(),
            )
            .await
        }
        let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n";
        let completed = |status: &str| {
            format!(
                "data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"{status}\"}}}}\n\n"
            )
        };
        let terminals = |chunks: &[StreamChunk]| {
            chunks
                .iter()
                .filter_map(|c| match c {
                    StreamChunk::TurnComplete {
                        stop_reason,
                        explicit_terminal,
                    } => Some((stop_reason.clone(), *explicit_terminal)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let errored = |chunks: &[StreamChunk]| {
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Error { .. }))
        };

        let done = chunks(format!("{delta}{}", completed("completed"))).await;
        assert_eq!(terminals(&done), [(StopReason::EndTurn, true)], "{done:?}");
        assert!(!errored(&done), "{done:?}");

        // Output, then the body ends: a truncated stream.
        let cut = chunks(delta.to_owned()).await;
        assert!(terminals(&cut).is_empty(), "{cut:?}");
        assert!(errored(&cut), "{cut:?}");

        // Output, then an unreadable frame, then a terminal event that must never count.
        let broken = chunks(format!(
            "{delta}data: {{\"type\":\n\n{}",
            completed("completed")
        ))
        .await;
        assert!(terminals(&broken).is_empty(), "{broken:?}");
        assert!(errored(&broken), "{broken:?}");

        // An unfinished or unknown status in a terminal event is not a completion.
        for status in ["in_progress", "queued", "novel"] {
            let chunks = chunks(format!("{delta}{}", completed(status))).await;
            assert!(terminals(&chunks).is_empty(), "{status}: {chunks:?}");
            assert!(errored(&chunks), "{status}: {chunks:?}");
        }
    }

    #[tokio::test]
    async fn responses_reissues_keep_only_verified_terminal_counters() {
        use serde_json::json;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for (kind, usage, expected) in [
            (
                "response.completed",
                json!({"input_tokens": 9, "output_tokens": 1}),
                Some(9),
            ),
            (
                "response.failed",
                json!({"input_tokens": 11, "output_tokens": 2}),
                Some(11),
            ),
            ("response.failed", json!({"input_tokens": 13}), None),
        ] {
            let server = MockServer::start().await;
            let first = json!({
                "type": kind, "response": {
                    "status": match kind {
                        "response.completed" => "completed",
                        "response.incomplete" => "incomplete",
                        _ => "failed",
                    },
                    "usage": usage,
                    "error": {"code": "server_error", "message": "temporarily overloaded"}
                }
            });
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_string(format!("data: {first}\n\n")),
                )
                .with_priority(1)
                .up_to_n_times(1)
                .mount(&server)
                .await;
            let answer = concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":7,\"output_tokens\":3}}}\n\n",
            );
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(ResponseTemplate::new(200).set_body_string(answer))
                .mount(&server)
                .await;
            let host = TestHost::new(runtime_handle());
            let cancel = host.abort_slot().arm();
            let resolved = host.handle.current().await.unwrap();
            let mut opened = within(stream(
                host,
                &format!("{}/responses", server.uri()),
                cancel,
                resolved,
                TestWire(Dialect::Generic),
                vec![user("hi")],
                options("m"),
            ))
            .await
            .unwrap();
            if let Some(tokens) = expected {
                assert!(matches!(
                    within(opened.next()).await,
                    Some(StreamChunk::AccountingUsage { usage }) if usage.input_tokens == tokens
                ));
            }
            let Some(StreamChunk::AccountingRetry { usage }) = within(opened.next()).await else {
                panic!("expected the retry marker before the second POST");
            };
            assert_eq!(usage.map(|usage| usage.input_tokens), expected);
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
            assert!(
                matches!(within(opened.collect::<Vec<_>>()).await.as_slice(), [
                StreamChunk::Text { .. },
                StreamChunk::Usage { usage, .. },
                StreamChunk::TurnComplete { .. },
            ] if usage.counters_observed && usage.input_tokens == 7)
            );
            assert_eq!(server.received_requests().await.unwrap().len(), 2);
        }
    }

    /// Keystone (b): an abort during a 401 refresh ends the open without a resend.
    #[tokio::test]
    async fn abort_during_401_recovery_cancels_before_the_resend() {
        let (handle, refresh, _dir) =
            stored_oauth("responses-test", false, CredentialIdentity::default()).await;
        let (listener, origin) = loopback().await;
        let host = TestHost::new(handle);
        let task = tokio::spawn({
            let host = host.clone();
            async move {
                let url = format!("{origin}/responses");
                let cancel = host.abort_slot().arm();
                let resolved = cancel.run(host.handle.current()).await.unwrap();
                let request = vec![user("hi")];
                stream(
                    host,
                    &url,
                    cancel,
                    resolved,
                    TestWire(Dialect::Codex),
                    request,
                    options("m"),
                )
                .await
                .map(drop)
            }
        });
        let mut socket = within(accept(&listener)).await;
        reject(&mut socket).await;
        within(refresh.entered.notified()).await;
        host.abort_slot().abort().await;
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
        assert_eq!(host.abort.live(), 0);
    }

    mod negotiation {
        use super::*;
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        // ── Story 22.1b: effort negotiation through the Responses rebuild recipe ──

        /// A Generic wire that carries an effort and links to a learned store.
        struct EffortWire {
            effort: crate::domain::models::Reasoning,
            link: crate::adapters::provider::effort_negotiation::EffortLink,
        }

        impl WireProfile for EffortWire {
            fn dialect(&self) -> Dialect {
                Dialect::Generic
            }
            fn prompt_cache_key(&self) -> Option<&str> {
                None
            }
            fn client_metadata(&self) -> Option<&Value> {
                None
            }
            fn temperature(&self) -> Option<f32> {
                Some(0.4)
            }
            fn reasoning_effort(&self) -> crate::domain::models::Reasoning {
                self.effort
            }
            fn set_effort(&mut self, effort: crate::domain::models::Reasoning) {
                self.effort = effort;
            }
            fn effort_link(
                &self,
            ) -> Option<crate::adapters::provider::effort_negotiation::EffortLink> {
                Some(self.link.clone())
            }
        }

        #[async_trait]
        impl Wire for EffortWire {
            fn headers(&self, _: &str, auth: &ResolvedAuth) -> Result<HeaderMap, ProviderError> {
                TestWire(Dialect::Generic).headers("", auth)
            }
            fn http_error(
                &self,
                status: u16,
                _: &HeaderMap,
                _: &str,
                _: &HeaderMap,
            ) -> ProviderError {
                ProviderError::Other(format!("HTTP {status}"))
            }
            fn redact(&self, message: &str, _: &HeaderMap) -> String {
                message.to_owned()
            }
        }

        struct Answers {
            answers: Vec<ResponseTemplate>,
            bodies: Arc<Mutex<Vec<Value>>>,
        }

        impl wiremock::Respond for Answers {
            fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
                let mut bodies = self.bodies.lock().unwrap();
                bodies.push(serde_json::from_slice(&request.body).unwrap());
                self.answers[(bodies.len() - 1).min(self.answers.len() - 1)].clone()
            }
        }

        const OK: &str = concat!(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":7,\"output_tokens\":3}}}\n\n",
        );

        /// Run one Generic request with `effort` against `answers`; returns the stream's
        /// chunks (or the error), the bodies received and the store used.
        async fn negotiate(
            effort: crate::domain::models::Reasoning,
            route: crate::adapters::provider::effort_negotiation::Route,
            known: bool,
            answers: Vec<ResponseTemplate>,
            timeout: Duration,
        ) -> (
            Option<Result<Vec<StreamChunk>, ProviderError>>,
            Vec<Value>,
            Arc<crate::adapters::effort_store::LearnedStore>,
        ) {
            use crate::adapters::effort_store::LearnedStore;
            use crate::adapters::provider::effort_negotiation::{EffortLink, Learning};
            use crate::domain::models::reasoning::{
                CapabilitySource, ReasoningCapability, ReasoningFact,
            };
            let server = MockServer::start().await;
            let bodies: Arc<Mutex<Vec<Value>>> = Arc::default();
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(Answers {
                    answers,
                    bodies: bodies.clone(),
                })
                .mount(&server)
                .await;
            let store = Arc::new(LearnedStore::open(None));
            let learning = Learning::with_store(
                store.clone(),
                "xai",
                "responses",
                route,
                &["reasoning.effort", "reasoning"],
            );
            let host = TestHost::new(runtime_handle());
            let cancel = host.abort_slot().arm();
            let resolved = host.handle.current().await.unwrap();
            let wire = EffortWire {
                effort,
                link: EffortLink {
                    learning,
                    catalogue: known.then(|| {
                        ReasoningFact::new(
                            ReasoningCapability::NonReasoning,
                            CapabilitySource::Bundled,
                        )
                    }),
                },
            };
            let mut opts = options("grok-4-1-fast");
            opts.reasoning = effort;
            let url = format!("{}/responses", server.uri());
            let run = async {
                let stream =
                    stream(host, &url, cancel, resolved, wire, vec![user("hi")], opts).await?;
                Ok::<_, ProviderError>(stream.collect::<Vec<_>>().await)
            };
            let result = tokio::time::timeout(timeout, run).await.ok();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let bodies = bodies.lock().unwrap().clone();
            (result, bodies, store)
        }

        fn effort_of(body: &Value) -> Option<String> {
            body["reasoning"]["effort"].as_str().map(str::to_owned)
        }

        #[tokio::test]
        async fn story22_1b_x1_drops_the_control_rebuilds_the_body_and_learns_after_the_accepted_resend()
         {
            use crate::adapters::provider::effort_negotiation::Route;
            use crate::domain::models::{Effort, Reasoning};
            let x1 = ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "code": "Client specified an invalid argument",
                "error": "Model grok-4-1-fast does not support parameter reasoningEffort."
            }));
            let ok = ResponseTemplate::new(200).set_body_string(OK);
            let (result, bodies, store) = negotiate(
                Reasoning::Effort(Effort::High),
                Route::XaiResponses,
                true,
                vec![x1, ok],
                Duration::from_secs(10),
            )
            .await;
            let chunks = result.expect("finished").expect("accepted");
            assert_eq!(bodies.len(), 2);
            assert_eq!(effort_of(&bodies[0]), Some("high".into()));
            // The tier had suppressed the temperature; the rebuilt body restores it.
            assert!(bodies[0].get("temperature").is_none());
            assert_eq!(effort_of(&bodies[1]), None);
            assert_eq!(bodies[1]["temperature"], 0.4_f32);
            // History is intact in the rebuilt body.
            assert_eq!(bodies[0]["input"], bodies[1]["input"]);
            // One notice, ahead of the answer, with no provider text.
            let notices: Vec<_> = chunks
                .iter()
                .filter_map(|c| match c {
                    StreamChunk::Notice { notice } => Some(*notice),
                    _ => None,
                })
                .collect();
            assert_eq!(notices.len(), 1);
            assert_eq!(
                notices[0].adjustment,
                crate::domain::models::reasoning::Adjustment::ProviderRejectedEffort
            );
            assert!(!notices[0].text().contains("grok"), "{}", notices[0].text());
            assert!(chunks.iter().any(|c| matches!(c, StreamChunk::Text { .. })));
            // Learned only because the resend was accepted — but no scope exists for a
            // memory-only test link until a request noted one: `stream` noted it.
            assert_eq!(store.len(), 1);
        }

        #[tokio::test]
        async fn story22_1b_a_failed_resend_surfaces_the_original_error_and_learns_nothing() {
            use crate::adapters::provider::effort_negotiation::Route;
            use crate::domain::models::{Effort, Reasoning};
            let x1 = ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "Model grok-4-1-fast does not support parameter reasoningEffort."
            }));
            let (result, bodies, store) = negotiate(
                Reasoning::Effort(Effort::High),
                Route::XaiResponses,
                true,
                vec![x1.clone(), x1],
                Duration::from_secs(10),
            )
            .await;
            let error = result.expect("finished").expect_err("both sends rejected");
            assert!(matches!(error, ProviderError::Other(_)), "{error:?}");
            assert_eq!(
                bodies.len(),
                2,
                "one correction; the dropped decision is never repeated"
            );
            assert!(store.is_empty());
        }

        #[tokio::test]
        async fn story22_1b_other_rejections_and_default_or_off_are_not_negotiated() {
            use crate::adapters::provider::effort_negotiation::Route;
            use crate::domain::models::{Effort, Reasoning};
            let context = ResponseTemplate::new(400).set_body_json(serde_json::json!({
            "error": {"message": "maximum context length exceeded", "code": "context_length_exceeded"}
        }));
            let (result, bodies, store) = negotiate(
                Reasoning::Effort(Effort::High),
                Route::XaiResponses,
                false,
                vec![context],
                Duration::from_secs(10),
            )
            .await;
            assert!(result.expect("finished").is_err());
            assert_eq!(bodies.len(), 1);
            assert!(store.is_empty());
            let opaque = ResponseTemplate::new(400).set_body_string("nope");
            for effort in [Reasoning::ModelDefault, Reasoning::Off] {
                let (result, bodies, _) = negotiate(
                    effort,
                    Route::XaiResponses,
                    false,
                    vec![opaque.clone()],
                    Duration::from_secs(10),
                )
                .await;
                assert!(result.expect("finished").is_err());
                assert_eq!(bodies.len(), 1, "{effort:?}");
            }
        }

        /// An `Exchange` over a fresh host, as `stream` builds it.
        async fn exchange_at(
            url: &str,
        ) -> (
            Exchange<TestHost, TestWire>,
            crate::adapters::provider::effort_negotiation::EffortLink,
        ) {
            use crate::adapters::effort_store::LearnedStore;
            use crate::adapters::provider::effort_negotiation::{EffortLink, Learning, Route};
            let host = TestHost::new(runtime_handle());
            let cancel = host.abort_slot().arm();
            let resolved = host.handle.current().await.unwrap();
            let request = host.client.post(url).body("{}").build().unwrap();
            let learning = Learning::with_store(
                Arc::new(LearnedStore::open(None)),
                "copilot",
                "responses",
                Route::Other,
                &["reasoning.effort", "reasoning"],
            );
            let ctx = Exchange {
                host,
                policy: RetryPolicy::of(Dialect::Generic),
                resolved,
                auth_retried: false,
                wire: TestWire(Dialect::Generic),
                model: "m".into(),
                request,
                cancel,
                headers: HeaderMap::new(),
                rejected: None,
                budget: None,
            };
            (
                ctx,
                EffortLink {
                    learning,
                    catalogue: None,
                },
            )
        }

        #[tokio::test]
        async fn story22_1b_a_correction_keeps_the_current_url_and_a_changed_identity_stops_it() {
            use crate::adapters::provider::effort_negotiation::Negotiation;
            use crate::domain::models::{Effort, Reasoning};
            let (mut ctx, link) = exchange_at("https://old.example/v1/responses").await;
            let key =
                link.learning
                    .request_key(ctx.request.url().as_str(), &ctx.resolved, &ctx.model);
            let negotiation = Negotiation::new(
                link.learning.route,
                link.learning.fields,
                "m",
                Reasoning::Effort(Effort::High),
                false,
            )
            .map(|n| n.with_key(Some(key)));
            assert!(identity_unchanged(Some(&link), negotiation.as_ref(), &ctx));
            // A 401 recovery re-roots the request (`Wire::recovered`).
            *ctx.request.url_mut() = "https://new.example/tenant/responses".parse().unwrap();
            assert!(
                !identity_unchanged(Some(&link), negotiation.as_ref(), &ctx),
                "a rejection of another endpoint is not this negotiation's"
            );
            // Even so, a body replacement never goes back to the original origin.
            replace_body(&mut ctx, b"{\"corrected\":true}".to_vec()).unwrap();
            assert_eq!(
                ctx.request.url().as_str(),
                "https://new.example/tenant/responses"
            );
            assert_eq!(
                ctx.request.body().and_then(|b| b.as_bytes()),
                Some(&b"{\"corrected\":true}"[..])
            );
        }

        #[tokio::test]
        async fn story22_1b_the_open_loop_charges_every_send_to_the_budget() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(ResponseTemplate::new(503).insert_header("retry-after-ms", "0"))
                .mount(&server)
                .await;
            let (mut ctx, _) = exchange_at(&format!("{}/responses", server.uri())).await;
            ctx.budget = Some(Arc::new(
                crate::adapters::provider::http_retry::SendBudget::new(
                    std::time::Instant::now() + Duration::from_secs(30),
                    2,
                ),
            ));
            let mut pending = VecDeque::new();
            let error = within(ctx.open(&mut pending)).await.err().expect("refused");
            assert!(
                matches!(error, ProviderError::ConnectionFailed(_)),
                "{error:?}"
            );
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                2,
                "the retry loop stops at the shared allowance"
            );
        }

        #[tokio::test]
        async fn story22_1b_an_incomplete_rejection_body_is_ineligible() {
            let server = MockServer::start().await;
            let mut body = serde_json::json!({
                "error": "Model grok-4-1-fast does not support parameter reasoningEffort."
            })
            .to_string();
            body.push_str(&" ".repeat(crate::adapters::provider::http_retry::MAX_ERROR_BODY * 2));
            Mock::given(method("POST"))
                .and(path("/responses"))
                .respond_with(ResponseTemplate::new(400).set_body_string(body))
                .mount(&server)
                .await;
            let (mut ctx, _) = exchange_at(&format!("{}/responses", server.uri())).await;
            let mut pending = VecDeque::new();
            let _ = within(ctx.open(&mut pending))
                .await
                .err()
                .expect("rejected");
            let (_, kept, complete) = ctx.rejected.take().expect("400 is kept for negotiation");
            assert!(!complete, "the bound cut it");
            assert!(kept.len() <= crate::adapters::provider::http_retry::MAX_ERROR_BODY);
        }

        #[tokio::test]
        async fn story22_1b_a_cancelled_request_is_never_resent() {
            use crate::adapters::provider::effort_negotiation::Route;
            use crate::domain::models::{Effort, Reasoning};
            let x1 = ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "Model grok-4-1-fast does not support parameter reasoningEffort."
            }));
            let stalled = ResponseTemplate::new(200)
                .set_body_string(OK)
                .set_delay(Duration::from_secs(30));
            // The corrected send hangs; the caller gives up (drops the request).
            let (result, bodies, store) = negotiate(
                Reasoning::Effort(Effort::High),
                Route::XaiResponses,
                true,
                vec![x1, stalled],
                Duration::from_millis(600),
            )
            .await;
            assert!(result.is_none(), "still negotiating when cancelled");
            assert_eq!(bodies.len(), 2, "nothing further after the cancel");
            assert!(store.is_empty());
        }
    }
}
