//! Ollama local LLM adapter implementing the `StreamingProvider` trait.
//!
//! Wire format: NDJSON (newline-delimited JSON), NOT SSE.
//! Ollama does not emit `data: ` frames — each line is a complete JSON object.
//! No API key required.
//!
//! # Troubleshooting
//!
//! If you see `404 model '...' not found — try `ollama pull ...``:
//! The model is not downloaded locally. Run `ollama pull <model>` first.

use std::fmt;
use std::sync::Arc;

use arc_swap::ArcSwap;
use async_trait::async_trait;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::adapters::provider::effort_negotiation::{Learning, Negotiation, Route};
use crate::adapters::provider::http_retry;
use crate::adapters::responses::transport::AbortSlot;
use crate::domain::errors::ProviderError;
use crate::domain::models::provider::{ModelCapability, ModelDescriptor};
use crate::domain::models::reasoning::{
    CapabilitySource, Effort, EffortSet, Reasoning, ReasoningCapability, ReasoningFact,
    ReasoningSupport,
};
use crate::domain::models::{CompletionOptions, Message, MessageRole, StreamChunk, UsageInfo};
use crate::domain::ports::StreamingProvider;

/// Ollama API adapter. Implements `StreamingProvider` for local LLM streaming.
pub struct OllamaAdapter {
    client: reqwest::Client,
    model: String,
    base_url: String,
    abort_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    discovered_models: ArcSwap<Vec<ModelDescriptor>>,
    /// Learned effort facts of this endpoint (Story 22.4); no store is opened until
    /// an effort is in use.
    learning: Arc<Learning>,
    /// The cancellation tokens of in-flight requests.
    cancel: AbortSlot,
}

/// The pre-acceptance deadline of a negotiating request passed.
fn deadline_error() -> ProviderError {
    ProviderError::ConnectionFailed("Ollama request stopped: the request's deadline passed".into())
}

/// The one field a rejection may attribute the effort to.
const EFFORT_FIELDS: &[&str] = &["think"];

/// The credential an Ollama request carries: none. The learning scope is the
/// endpoint alone.
fn no_credential() -> crate::infrastructure::key_resolver::Resolved {
    crate::infrastructure::key_resolver::Resolved {
        source: crate::domain::models::AuthSource::Runtime,
        auth: crate::domain::models::ResolvedAuth::ApiKey(
            crate::domain::models::SecretString::new(String::new()),
        ),
        row: None,
        identity: None,
    }
}

impl OllamaAdapter {
    /// Create a new OllamaAdapter.
    ///
    /// # Arguments
    /// * `model` — Model identifier (e.g., `llama3.3:70b`)
    /// * `base_url` — Ollama API base URL (defaults to `http://localhost:11434`)
    pub fn new(model: String, base_url: Option<String>) -> Result<Self, ProviderError> {
        if let Some(base) = &base_url
            && crate::infrastructure::utils::credential_bearing_url(base)
        {
            return Err(ProviderError::Other(
                "the Ollama endpoint must be a plain origin URL without credentials, query or fragment"
                    .into(),
            ));
        }
        // A redirect would carry the request to another origin: follow none.
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| ProviderError::ConnectionFailed(e.to_string()))?;

        let resolved_base_url = crate::infrastructure::utils::normalize_base_url(
            &base_url.unwrap_or_else(|| "http://localhost:11434".to_string()),
        );

        let learning = Learning::new("ollama", "chat", Route::OllamaChat, EFFORT_FIELDS);
        learning.note_key(
            &resolved_base_url,
            &crate::domain::models::SecretString::new(String::new()),
        );
        Ok(Self {
            client,
            model,
            base_url: resolved_base_url,
            abort_handle: Arc::new(Mutex::new(None)),
            discovered_models: ArcSwap::from_pointee(Vec::new()),
            learning,
            cancel: AbortSlot::default(),
        })
    }

    /// The same adapter learning into `store` instead of the process-wide one.
    pub fn with_learned_store(
        mut self,
        store: Arc<crate::adapters::effort_store::LearnedStore>,
    ) -> Self {
        self.learning =
            Learning::with_store(store, "ollama", "chat", Route::OllamaChat, EFFORT_FIELDS);
        self.learning.note_key(
            &self.base_url,
            &crate::domain::models::SecretString::new(String::new()),
        );
        self
    }

    /// The model's catalogue fact below the learned layer (`/api/show`).
    fn catalogue_fact(&self, model: &str) -> Option<ReasoningFact> {
        self.discovered_models
            .load()
            .iter()
            .find(|row| row.model_id == model)
            .and_then(|row| row.reasoning)
    }

    /// The negotiation of one request, for an explicit tier.
    fn negotiation(&self, model: &str, reasoning: Reasoning) -> Option<Negotiation> {
        if !reasoning.is_default() {
            crate::domain::services::turn_reasoning::mark_effort_in_use();
        }
        Negotiation::new(
            Route::OllamaChat,
            EFFORT_FIELDS,
            model,
            reasoning,
            self.catalogue_fact(model).is_some(),
        )
        .map(|n| {
            n.with_key(Some(self.learning.request_key(
                &self.base_url,
                &no_credential(),
                model,
            )))
        })
    }
}

impl OllamaAdapter {
    async fn fetch_model_capabilities(
        &self,
        model_name: &str,
    ) -> Option<(
        std::collections::HashSet<ModelCapability>,
        Option<u32>,
        Option<ReasoningCapability>,
    )> {
        let url = format!("{}/api/show", self.base_url);
        let request_body = OllamaShowRequest {
            model: model_name.to_string(),
        };

        let response = self
            .client
            .post(&url)
            .header("content-type", "application/json")
            .timeout(std::time::Duration::from_secs(5))
            .json(&request_body)
            .send()
            .await
            .ok()?;

        if !response.status().is_success() {
            return None;
        }

        let show_resp: OllamaShowResponse = response.json().await.ok()?;
        let reasoning = thinking_capability(&show_resp);
        let capabilities = show_resp.capabilities?;

        let mut caps = std::collections::HashSet::new();
        for cap in &capabilities {
            match cap.as_str() {
                "tools" => {
                    caps.insert(ModelCapability::ToolUse);
                }
                "vision" => {
                    caps.insert(ModelCapability::Vision);
                }
                "thinking" => {
                    caps.insert(ModelCapability::Thinking);
                }
                _ => {}
            }
        }

        let context_window = show_resp
            .model_info
            .iter()
            .find(|(k, _)| k.ends_with(".context_length"))
            .and_then(|(_, v)| v.as_u64())
            .map(|v| v as u32);

        Some((caps, context_window, reasoning))
    }
}

/// What `/api/show` says about thinking (Story 22.4): `thinking.values` of
/// `[false]` → the model does not think; named levels → exactly those (the values
/// `think` takes), with no way to switch off; `true`/`false` values, or a
/// `thinking` capability without a `values` list → a toggle (no tiers, can be
/// switched off). Anything else, absence included, proves nothing: `None`.
fn thinking_capability(show: &OllamaShowResponse) -> Option<ReasoningCapability> {
    use serde_json::Value;
    let thinks = show
        .capabilities
        .as_ref()
        .is_some_and(|caps| caps.iter().any(|cap| cap == "thinking"));
    let Some(values) = show.thinking.as_ref().and_then(|t| t.values.as_ref()) else {
        return thinks.then_some(ReasoningCapability::Reasoning(ReasoningSupport {
            efforts: EffortSet::default(),
            default: None,
            can_disable: true,
            mechanism: None,
        }));
    };
    if matches!(values.as_slice(), [Value::Bool(false)]) {
        return Some(ReasoningCapability::NonReasoning);
    }
    let efforts: EffortSet = values
        .iter()
        .filter_map(|v| v.as_str()?.parse::<Effort>().ok())
        .collect();
    let toggles = values.iter().any(Value::is_boolean);
    if efforts.is_empty() && !toggles {
        return None;
    }
    let default = show
        .thinking
        .as_ref()
        .and_then(|t| t.default.as_ref())
        .and_then(|d| d.as_str()?.parse::<Effort>().ok())
        .filter(|d| efforts.contains(*d));
    Some(ReasoningCapability::Reasoning(ReasoningSupport {
        efforts,
        default,
        can_disable: toggles,
        mechanism: None,
    }))
}

impl fmt::Debug for OllamaAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OllamaAdapter")
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .finish()
    }
}

#[async_trait]
impl StreamingProvider for OllamaAdapter {
    async fn stream_completion(
        &self,
        messages: Vec<Message>,
        options: CompletionOptions,
    ) -> Result<futures::stream::BoxStream<'static, StreamChunk>, ProviderError> {
        if messages.is_empty() {
            return Err(ProviderError::Other(
                "Cannot send empty messages list to API".to_string(),
            ));
        }

        let mut options = options;
        // A routed call names its own model; an empty one keeps the entry default.
        let model_name = if options.model.is_empty() {
            self.model.clone()
        } else {
            options.model.clone()
        };
        // Armed before anything is sent: an abort cancels the request from here on,
        // and nothing is sent after it.
        let cancel = self.cancel.arm();
        let mut negotiation = self.negotiation(&model_name, options.reasoning);
        let budget = negotiation.as_ref().map(|n| n.budget());
        let url = format!("{}/api/chat", self.base_url);

        tracing::debug!(
            target_url = %url,
            model = %self.model,
            message_count = messages.len(),
            "Sending Ollama chat request"
        );

        let encode = |options: &CompletionOptions| {
            serde_json::to_vec(&OllamaChatRequest::from((
                messages.as_slice(),
                options,
                model_name.as_str(),
            )))
            .map_err(|_| ProviderError::Other("Could not encode Ollama request".into()))
        };
        let mut body = encode(&options)?;
        let response = loop {
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            // Every physical send of a negotiating request is charged to its budget.
            if budget.as_ref().is_some_and(|b| !b.charge()) {
                return Err(ProviderError::Other(
                    "Ollama request stopped: the effort negotiation's send allowance is spent"
                        .to_string(),
                ));
            }
            let send = self
                .client
                .post(&url)
                .header("content-type", "application/json")
                .timeout(std::time::Duration::from_secs(120))
                .body(body.clone())
                .send();
            // The first send keeps its own timeout; later ones answer to the absolute deadline.
            let later = budget.as_ref().is_some_and(|b| b.used() > 1);
            let sent = tokio::select! {biased;
                () = cancel.cancelled() => return Err(ProviderError::Cancelled),
                sent = http_retry::by_deadline(budget.as_deref().filter(|_| later), send) => sent,
            };
            let response = sent
                .ok_or_else(deadline_error)?
                .map_err(|e| crate::adapters::provider::classify_reqwest_error(&e))?;

            let status = response.status();
            if status.is_success() {
                break response;
            }
            let code = status.as_u16();
            if code == 404 {
                return Err(ProviderError::Other(format!(
                    "model '{}' not found — try `ollama pull {}`",
                    self.model, self.model
                )));
            }
            // Every error body is read through the bounded reader, under the cancel
            // token and the request's absolute deadline; it is evidence for the
            // negotiation only and is never shown or logged.
            let read = tokio::select! {biased;
                () = cancel.cancelled() => return Err(ProviderError::Cancelled),
                read = http_retry::by_deadline(budget.as_deref(), http_retry::bounded_text(response)) => read,
            };
            let (text, complete) = read.and_then(Result::ok).unwrap_or_default();
            // Story 22.4: a rejected think is corrected at most twice, only where a
            // resend after this status is allowed at all, and only when the encoded
            // request actually changes.
            if matches!(code, 400 | 422)
                && !http_retry::resend_forbidden_after(code, &text)
                && let Some(next) = negotiation
                    .as_mut()
                    .and_then(|n| n.on_rejection(code, &text, complete))
            {
                let mut candidate = options.clone();
                candidate.reasoning = next;
                let changed = encode(&candidate)?;
                if changed != body {
                    options = candidate;
                    body = changed;
                    continue;
                }
            }
            // Fixed summaries only: the body is the server's text.
            return Err(if code >= 500 {
                ProviderError::ServerError {
                    status: code,
                    detail: "the Ollama server reported an error".to_string(),
                }
            } else {
                ProviderError::Other(format!("HTTP {status}"))
            });
        };

        let byte_stream = response.bytes_stream();
        let model = self.model.clone();

        let stream = futures::stream::unfold(
            (
                byte_stream,
                NdjsonLineBuffer::new(),
                OllamaStreamTransformer::new(model),
            ),
            |(mut byte_stream, mut ndjson_buf, mut transformer)| async move {
                loop {
                    // Drain pending chunks first (FIFO order)
                    if let Some(chunk) = transformer.pop_pending() {
                        return Some((chunk, (byte_stream, ndjson_buf, transformer)));
                    }
                    // After a read error the stream is over: nothing more is read or flushed.
                    if transformer.aborted {
                        return None;
                    }

                    // Get next bytes from HTTP stream
                    match byte_stream.next().await {
                        Some(Ok(bytes)) => {
                            let lines = ndjson_buf.feed(&bytes);
                            for line in lines {
                                transformer.process_line(&line);
                            }
                            // Loop back to drain pending
                        }
                        Some(Err(_)) => {
                            transformer.abort();
                            return Some((
                                StreamChunk::Error {
                                    content:
                                        "Stream read error: the response body could not be read"
                                            .to_string(),
                                },
                                (byte_stream, ndjson_buf, transformer),
                            ));
                        }
                        None => {
                            // Stream ended without `done:true`: a truncated reply is reported
                            // as an error, never presented as a completed turn.
                            if let Some(chunk) = transformer.take_truncation_error() {
                                return Some((chunk, (byte_stream, ndjson_buf, transformer)));
                            }
                            return None;
                        }
                    }
                }
            },
        );

        // A corrected send was accepted: the fact is learned now, once.
        if let Some(n) = negotiation.as_mut()
            && let Some(learned) = n.accepted()
        {
            let notice = self
                .learning
                .learn(n.key(), self.catalogue_fact(&model_name), learned);
            return Ok(Box::pin(
                futures::stream::once(async move { notice }).chain(stream),
            ));
        }
        Ok(Box::pin(stream))
    }

    async fn abort(&self) -> Result<(), ProviderError> {
        self.cancel.abort().await;
        let mut handle = self.abort_handle.lock().await;
        if let Some(h) = handle.take() {
            h.abort();
        }
        Ok(())
    }

    fn forget_learned_effort(&self, model: &str) -> bool {
        self.learning.forget(model)
    }
    fn provider_id(&self) -> String {
        "ollama".to_string()
    }

    fn list_models(&self) -> Vec<ModelDescriptor> {
        let mut models = self.discovered_models.load().as_ref().clone();
        self.learning.overlay(&mut models);
        models
    }

    async fn health_check(&self) -> Result<(), ProviderError> {
        let url = format!("{}/api/tags", self.base_url);
        let response = self
            .client
            .get(&url)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await;

        match response {
            Ok(resp) if resp.status().is_success() => {
                let tags: OllamaTagsResponse = resp.json().await.map_err(|e| {
                    ProviderError::Other(format!("Failed to parse Ollama tags response: {}", e))
                })?;

                let futures: Vec<_> = tags
                    .models
                    .iter()
                    .enumerate()
                    .map(|(idx, m)| async move {
                        let result = self.fetch_model_capabilities(&m.name).await;
                        (idx, result)
                    })
                    .collect();
                let mut indexed_results: Vec<_> = futures::stream::iter(futures)
                    .buffer_unordered(8)
                    .collect()
                    .await;
                indexed_results.sort_by_key(|(idx, _)| *idx);
                let capabilities_results: Vec<_> =
                    indexed_results.into_iter().map(|(_, r)| r).collect();

                let models: Vec<ModelDescriptor> = tags
                    .models
                    .into_iter()
                    .zip(capabilities_results)
                    .map(|(m, caps_result)| {
                        let (capabilities, context_window, reasoning) = match caps_result {
                            Some((caps, ctx, reasoning)) => {
                                let ctx = ctx.unwrap_or_else(|| {
                                    guess_context_from_parameter_size(&m.details.parameter_size)
                                });
                                (caps, ctx, reasoning)
                            }
                            None => {
                                tracing::debug!(
                                    "/api/show unavailable for '{}' — assuming ToolUse",
                                    m.name
                                );
                                let ctx =
                                    guess_context_from_parameter_size(&m.details.parameter_size);
                                let caps =
                                    std::collections::HashSet::from([ModelCapability::ToolUse]);
                                (caps, ctx, None)
                            }
                        };
                        ModelDescriptor {
                            model_id: m.name.clone(),
                            display_name: m.name,
                            provider_id: "ollama".to_string(),
                            context_window,
                            capabilities,
                            pricing_tier: Some("local".to_string()),
                            stale: false,
                            wire_model_id: None,
                            reasoning: reasoning
                                .map(|cap| ReasoningFact::new(cap, CapabilitySource::Discovered)),
                        }
                    })
                    .collect();

                self.discovered_models.store(Arc::new(models));
                Ok(())
            }
            Ok(resp) => Err(ProviderError::Other(format!(
                "Health check failed: HTTP {}",
                resp.status()
            ))),
            Err(e) => Err(crate::adapters::provider::classify_reqwest_error(&e)),
        }
    }

    async fn connectivity_probe(
        &self,
    ) -> Result<crate::domain::ports::ProbeOutcome, ProviderError> {
        use std::time::Instant;
        // Non-billable: GET /api/tags (Ollama's model list endpoint, free).
        let url = format!("{}/api/tags", self.base_url);
        let start = Instant::now();
        let response = self
            .client
            .get(&url)
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await;
        let latency = start.elapsed();
        match response {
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
        }
    }
}

// ─── NDJSON Line Buffer ─────────────────────────────────────────────────────

/// Buffers raw bytes and emits complete NDJSON lines.
/// Unlike SSE, Ollama emits one JSON object per `\n`-delimited line.
struct NdjsonLineBuffer {
    line_buf: String,
}

impl NdjsonLineBuffer {
    fn new() -> Self {
        Self {
            line_buf: String::new(),
        }
    }

    /// Feed raw bytes into the buffer. Returns any complete lines.
    fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        let text = String::from_utf8_lossy(bytes);

        for ch in text.chars() {
            if ch == '\n' {
                let line = std::mem::take(&mut self.line_buf);
                if !line.trim().is_empty() {
                    lines.push(line);
                }
            } else if ch != '\r' {
                self.line_buf.push(ch);
            }
        }

        lines
    }
}

// ─── Stream Transformer ─────────────────────────────────────────────────────

/// Converts NDJSON lines into domain `StreamChunk` values.
struct OllamaStreamTransformer {
    model: String,
    pending: std::collections::VecDeque<StreamChunk>,
    tool_call_counter: usize,
    turn_complete_emitted: bool,
    aborted: bool,
}

impl OllamaStreamTransformer {
    fn new(model: String) -> Self {
        Self {
            model,
            pending: std::collections::VecDeque::new(),
            tool_call_counter: 0,
            turn_complete_emitted: false,
            aborted: false,
        }
    }

    fn pop_pending(&mut self) -> Option<StreamChunk> {
        self.pending.pop_front()
    }

    /// A read error ends the stream: no completion is ever synthesized after it.
    fn abort(&mut self) {
        self.aborted = true;
        self.turn_complete_emitted = true;
    }

    /// EOF without an explicit `done:true` record: an error chunk (the runner treats a
    /// stream without a terminal as failed), never a synthetic successful `EndTurn`.
    fn take_truncation_error(&mut self) -> Option<StreamChunk> {
        if self.turn_complete_emitted {
            return None;
        }
        self.turn_complete_emitted = true;
        Some(StreamChunk::Error {
            content: "Stream ended before the model reported completion".to_string(),
        })
    }

    /// A line the stream cannot be read past: an error chunk, and nothing more is
    /// decoded or completed (a skipped line could have been the `done:true` record or
    /// a piece of the reply, so the stream may not continue without it).
    fn fail(&mut self, content: &str) {
        self.pending.push_back(StreamChunk::Error {
            content: content.to_owned(),
        });
        self.abort();
    }

    fn process_line(&mut self, line: &str) {
        // After a failure or the provider's own `done:true`, later lines change nothing.
        if self.aborted || self.turn_complete_emitted {
            return;
        }
        let response: OllamaChatResponse = match serde_json::from_str(line) {
            Ok(r) => r,
            Err(e) => {
                // Category and position only: the line is the server's text.
                tracing::warn!(
                    category = ?e.classify(),
                    column = e.column(),
                    "Failed to parse an Ollama NDJSON line"
                );
                self.fail("An unreadable line in the response stream");
                return;
            }
        };

        let message = response.message;

        // Thinking leads the text of the same line.
        if let Some(thinking) = message.as_ref().and_then(|m| m.thinking.clone())
            && !thinking.is_empty()
        {
            self.pending.push_back(StreamChunk::Thinking {
                content: thinking,
                parent_tool_use_id: None,
            });
        }

        // Text content
        if let Some(content) = message.as_ref().and_then(|m| m.content.clone()) {
            if !content.is_empty() {
                self.pending.push_back(StreamChunk::Text {
                    content,
                    parent_tool_use_id: None,
                });
            }
        }

        // Tool calls
        if let Some(tool_calls) = message.and_then(|m| m.tool_calls) {
            for tc in tool_calls {
                if let Some(function) = tc.function {
                    // Ollama sends the arguments as a JSON object; a JSON text of one is
                    // read too. Anything else is the model's own defect: the call keeps
                    // the empty input it always had.
                    let input = match function.arguments {
                        serde_json::Value::Object(_) => function.arguments,
                        serde_json::Value::String(text) => serde_json::from_str(&text)
                            .unwrap_or_else(|e| {
                                tracing::warn!(
                                    category = ?e.classify(),
                                    "Failed to parse Ollama tool arguments"
                                );
                                serde_json::Value::Object(serde_json::Map::new())
                            }),
                        _ => serde_json::Value::Object(serde_json::Map::new()),
                    };
                    self.tool_call_counter += 1;
                    self.pending.push_back(StreamChunk::ToolUse {
                        id: tc.id.unwrap_or_else(|| {
                            format!("ollama_tool_{}_{}", self.model, self.tool_call_counter)
                        }),
                        name: function.name,
                        input,
                    });
                }
            }
        }

        // Done — emit TurnComplete with usage
        if response.done {
            self.turn_complete_emitted = true;
            let stop_reason = match response.done_reason.as_deref().unwrap_or("stop") {
                "tool_calls" => crate::domain::models::StopReason::ToolUse,
                "stop" => crate::domain::models::StopReason::EndTurn,
                // An explicitly truncated reply is not a completed one.
                "length" => crate::domain::models::StopReason::MaxTokens,
                // Any other reason (`load`, `unload`, unknown) is not an explicit success.
                _ => crate::domain::models::StopReason::Cancelled,
            };
            self.pending
                .push_back(StreamChunk::provider_terminal(stop_reason));
            // Also emit usage if available
            if response.prompt_eval_count.is_some() || response.eval_count.is_some() {
                self.pending.push_back(StreamChunk::Usage {
                    usage: UsageInfo {
                        input_tokens: response.prompt_eval_count.unwrap_or(0),
                        output_tokens: response.eval_count.unwrap_or(0),
                        cache_creation_input_tokens: None,
                        cache_read_input_tokens: None,
                        reasoning_tokens: None,
                        counters_observed: response.prompt_eval_count.is_some()
                            && response.eval_count.is_some(),
                    },
                    session_id: None,
                });
            }
        }
    }
}

// ─── Wire-format Types ──────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
struct OllamaChatRequest {
    model: String,
    messages: Vec<OllamaMessage>,
    stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<OllamaToolDef>,
    /// `false` for `Off`, the exact level name for a tier; absent for the model's
    /// own default (Story 22.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    think: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, Deserialize)]
struct OllamaMessage {
    role: String,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<Vec<OllamaRequestToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct OllamaRequestToolCall {
    id: String,
    #[serde(rename = "type")]
    call_type: String,
    function: OllamaRequestToolCallFunction,
}

#[derive(Debug, Serialize, Deserialize)]
struct OllamaRequestToolCallFunction {
    name: String,
    arguments: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct OllamaToolDef {
    #[serde(rename = "type")]
    tool_type: String,
    function: OllamaToolFunction,
}

#[derive(Debug, Serialize, Deserialize)]
struct OllamaToolFunction {
    name: String,
    description: String,
    parameters: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct OllamaChatResponse {
    #[allow(dead_code)]
    model: String,
    #[serde(default)]
    message: Option<OllamaResponseMessage>,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    done_reason: Option<String>,
    #[serde(default)]
    prompt_eval_count: Option<u32>,
    #[serde(default)]
    eval_count: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct OllamaResponseMessage {
    #[serde(default)]
    content: Option<String>,
    /// The model's thinking, on its own field (`think` requests; Story 22.4).
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<OllamaToolCall>>,
}

#[derive(Debug, Deserialize)]
struct OllamaToolCall {
    id: Option<String>,
    #[serde(rename = "type")]
    #[allow(dead_code)]
    call_type: Option<String>,
    function: Option<OllamaToolCallFunction>,
}

#[derive(Debug, Deserialize)]
struct OllamaToolCallFunction {
    name: String,
    /// A JSON object on the wire (a JSON text of one is also read).
    #[serde(default)]
    arguments: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct OllamaTagsResponse {
    models: Vec<OllamaModelTag>,
}

#[derive(Debug, Deserialize)]
struct OllamaModelTag {
    name: String,
    details: OllamaModelDetails,
}

#[derive(Debug, Deserialize)]
struct OllamaModelDetails {
    #[serde(default)]
    parameter_size: String,
}

#[derive(Debug, Serialize)]
struct OllamaShowRequest {
    model: String,
}

#[derive(Debug, Deserialize)]
struct OllamaShowThinking {
    #[serde(default)]
    values: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    default: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct OllamaShowResponse {
    #[serde(default)]
    capabilities: Option<Vec<String>>,
    #[serde(default)]
    thinking: Option<OllamaShowThinking>,
    #[serde(default)]
    model_info: std::collections::HashMap<String, serde_json::Value>,
}

impl From<(&[Message], &CompletionOptions, &str)> for OllamaChatRequest {
    fn from((messages, options, model): (&[Message], &CompletionOptions, &str)) -> Self {
        let mut ollama_messages: Vec<OllamaMessage> = Vec::new();

        for msg in messages {
            let role = match msg.role {
                MessageRole::User => "user",
                MessageRole::Assistant => "assistant",
                MessageRole::System => "system",
            };

            // Build text content (text + images only; tool results are
            // emitted as separate role:"tool" messages per the OpenAI spec)
            let mut content = match &msg.context_prefix {
                Some(prefix) if !prefix.is_empty() => {
                    let mut content = String::with_capacity(prefix.len() + 2 + msg.content.len());
                    content.push_str(prefix);
                    content.push_str("\n\n");
                    content.push_str(&msg.content);
                    content
                }
                _ => msg.content.clone(),
            };
            for img in &msg.images {
                if !content.is_empty() {
                    content.push('\n');
                }
                content.push_str(&format!("[Image: {}]", img.media_type));
            }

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
                    ollama_messages.push(OllamaMessage {
                        role: "tool".to_string(),
                        content: tool_content,
                        tool_calls: None,
                        tool_call_id: Some(tr.tool_use_id.clone()),
                    });
                }

                // Then emit the role-carrying text message (if any text or tool_uses)
                if has_text || has_tool_uses {
                    let tool_calls = if has_tool_uses {
                        Some(
                            msg.tool_uses
                                .iter()
                                .map(|tu| OllamaRequestToolCall {
                                    id: tu.id.clone(),
                                    call_type: "function".to_string(),
                                    function: OllamaRequestToolCallFunction {
                                        name: tu.name.clone(),
                                        arguments: tu.input.to_string(),
                                    },
                                })
                                .collect(),
                        )
                    } else {
                        None
                    };
                    ollama_messages.push(OllamaMessage {
                        role: role.to_string(),
                        content,
                        tool_calls,
                        tool_call_id: None,
                    });
                }
            } else {
                let tool_calls = if has_tool_uses {
                    Some(
                        msg.tool_uses
                            .iter()
                            .map(|tu| OllamaRequestToolCall {
                                id: tu.id.clone(),
                                call_type: "function".to_string(),
                                function: OllamaRequestToolCallFunction {
                                    name: tu.name.clone(),
                                    arguments: tu.input.to_string(),
                                },
                            })
                            .collect(),
                    )
                } else {
                    None
                };
                ollama_messages.push(OllamaMessage {
                    role: role.to_string(),
                    content,
                    tool_calls,
                    tool_call_id: None,
                });
            }
        }

        let tools: Vec<OllamaToolDef> = options
            .tools
            .iter()
            .map(|td| OllamaToolDef {
                tool_type: "function".to_string(),
                function: OllamaToolFunction {
                    name: td.name.clone(),
                    description: td.description.clone(),
                    parameters: td.input_schema.clone(),
                },
            })
            .collect();

        OllamaChatRequest {
            model: model.to_string(),
            messages: ollama_messages,
            stream: true,
            tools,
            think: match options.reasoning {
                Reasoning::ModelDefault => None,
                Reasoning::Off => Some(serde_json::Value::Bool(false)),
                Reasoning::Effort(effort) => Some(serde_json::Value::from(effort.as_str())),
            },
        }
    }
}

// ─── Helpers ────────────────────────────────────────────────────────────────

/// Guess context window from parameter size string (e.g. "7B", "70B").
fn guess_context_from_parameter_size(param_size: &str) -> u32 {
    let size_lower = param_size.to_lowercase();
    let numeric: String = size_lower
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let billions: u32 = numeric.parse().unwrap_or(0);
    match billions {
        0 => 8_192,
        1..=2 => 2_048,
        3..=5 => 4_096,
        6..=9 => 8_192,
        10..=15 => 16_384,
        16..=35 => 32_768,
        36..=69 => 32_768,
        _ => 32_768,
    }
}

// serde::Serialize is imported at the top of the module

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ollama_adapter_constructor_defaults_to_localhost() {
        let adapter = OllamaAdapter::new("llama3.3:70b".to_string(), None).unwrap();
        assert_eq!(adapter.provider_id(), "ollama");
        assert_eq!(adapter.model, "llama3.3:70b");
        let debug = format!("{:?}", adapter);
        assert!(debug.contains("localhost"));
    }

    #[test]
    fn test_ollama_adapter_debug_works() {
        let adapter = OllamaAdapter::new("llama3.3:70b".to_string(), None).unwrap();
        let debug = format!("{:?}", adapter);
        assert!(debug.contains("OllamaAdapter"));
        assert!(debug.contains("llama3.3:70b"));
    }

    #[test]
    fn test_ollama_adapter_provider_id() {
        let adapter = OllamaAdapter::new("llama3.3:70b".to_string(), None).unwrap();
        assert_eq!(adapter.provider_id(), "ollama");
    }

    #[test]
    fn test_parameter_size_to_context_window() {
        assert_eq!(guess_context_from_parameter_size("7B"), 8_192);
        assert_eq!(guess_context_from_parameter_size("8B"), 8_192);
        assert_eq!(guess_context_from_parameter_size("13B"), 16_384);
        assert_eq!(guess_context_from_parameter_size("70B"), 32_768);
        assert_eq!(guess_context_from_parameter_size("3B"), 4_096);
        assert_eq!(guess_context_from_parameter_size("1B"), 2_048);
        assert_eq!(guess_context_from_parameter_size("unknown"), 8_192);
        assert_eq!(guess_context_from_parameter_size(""), 8_192);
        assert_eq!(guess_context_from_parameter_size("117B"), 32_768);
        assert_eq!(guess_context_from_parameter_size("47B"), 32_768);
        assert_eq!(guess_context_from_parameter_size("14B"), 16_384);
        assert_eq!(guess_context_from_parameter_size("0.5B"), 8_192);
    }

    #[test]
    fn test_ollama_adapter_list_models_empty_before_health_check() {
        let adapter = OllamaAdapter::new("llama3.3:70b".to_string(), None).unwrap();
        assert!(adapter.list_models().is_empty());
    }

    #[test]
    fn test_ndjson_line_buffer_basic() {
        let mut buf = NdjsonLineBuffer::new();
        let lines = buf.feed(b"{\"a\":1}\n{\"b\":2}\n");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], "{\"a\":1}");
        assert_eq!(lines[1], "{\"b\":2}");
    }

    #[test]
    fn test_ndjson_line_buffer_partial_line() {
        let mut buf = NdjsonLineBuffer::new();
        let l1 = buf.feed(b"{\"a\":1}");
        assert!(l1.is_empty());
        let l2 = buf.feed(b"\n{\"b\":2}\n");
        assert_eq!(l2.len(), 2);
    }

    #[test]
    fn test_ollama_stream_transformer_text() {
        let mut t = OllamaStreamTransformer::new("llama3".to_string());
        t.process_line(
            r#"{"model":"llama3","message":{"role":"assistant","content":"Hello"},"done":false}"#,
        );
        let chunk = t.pop_pending().unwrap();
        match chunk {
            StreamChunk::Text { content, .. } => assert_eq!(content, "Hello"),
            _ => panic!("Expected Text chunk"),
        }
    }

    /// R17: EOF without `done:true` is an error, never a synthetic EndTurn; a read error ends
    /// the stream without a completion; a `done:true` stream is unchanged (no extra chunk).
    #[test]
    fn a_truncated_stream_never_synthesizes_a_successful_completion() {
        let mut t = OllamaStreamTransformer::new("llama3".to_string());
        t.process_line(
            r#"{"model":"llama3","message":{"role":"assistant","content":"partial"},"done":false}"#,
        );
        assert!(matches!(t.pop_pending(), Some(StreamChunk::Text { .. })));
        assert!(matches!(
            t.take_truncation_error(),
            Some(StreamChunk::Error { .. })
        ));
        assert!(t.take_truncation_error().is_none());

        let mut t = OllamaStreamTransformer::new("llama3".to_string());
        t.abort();
        assert!(t.aborted);
        assert!(
            t.take_truncation_error().is_none(),
            "no completion after a read error"
        );

        let mut t = OllamaStreamTransformer::new("llama3".to_string());
        t.process_line(r#"{"model":"llama3","done":true,"done_reason":"stop"}"#);
        assert!(matches!(
            t.pop_pending(),
            Some(StreamChunk::TurnComplete { .. })
        ));
        assert!(
            t.take_truncation_error().is_none(),
            "a completed stream adds nothing"
        );
    }

    /// R18: `length` is `MaxTokens`; only `stop` (or absent) is `EndTurn`; any other reason is
    /// not an explicit success.
    #[test]
    fn an_incomplete_done_reason_is_never_reported_as_a_completed_turn() {
        use crate::domain::models::StopReason;
        for (reason, expected) in [
            (r#","done_reason":"stop""#, StopReason::EndTurn),
            ("", StopReason::EndTurn),
            (r#","done_reason":"tool_calls""#, StopReason::ToolUse),
            (r#","done_reason":"length""#, StopReason::MaxTokens),
            (r#","done_reason":"load""#, StopReason::Cancelled),
            (r#","done_reason":"novel""#, StopReason::Cancelled),
        ] {
            let mut t = OllamaStreamTransformer::new("llama3".to_string());
            t.process_line(&format!(r#"{{"model":"llama3","done":true{reason}}}"#));
            assert!(
                matches!(t.pop_pending(), Some(StreamChunk::TurnComplete { stop_reason, .. }) if stop_reason == expected),
                "{reason}"
            );
        }
    }

    fn drain(t: &mut OllamaStreamTransformer) -> Vec<StreamChunk> {
        std::iter::from_fn(|| t.pop_pending()).collect()
    }

    /// `done:true` is the provider's own terminal record and is marked explicit; the usage
    /// that follows it is unchanged.
    #[test]
    fn a_done_record_is_an_explicit_completion() {
        let mut t = OllamaStreamTransformer::new("llama3".to_string());
        t.process_line(
            r#"{"model":"llama3","message":{"role":"assistant","content":"hi"},"done":false}"#,
        );
        t.process_line(r#"{"model":"llama3","done":true,"done_reason":"stop","prompt_eval_count":3,"eval_count":1}"#);
        let chunks = drain(&mut t);
        assert!(
            matches!(
                chunks.as_slice(),
                [
                    StreamChunk::Text { .. },
                    StreamChunk::TurnComplete {
                        stop_reason: crate::domain::models::StopReason::EndTurn,
                        explicit_terminal: true
                    },
                    StreamChunk::Usage { .. }
                ]
            ),
            "{chunks:?}"
        );
    }

    /// A line that is not a decodable chunk may have been the `done:true` record or a piece
    /// of the reply: the stream fails there, nothing after it is decoded, and the stream can
    /// never complete (the old behaviour logged and skipped the line).
    #[test]
    fn a_malformed_line_fails_the_stream_and_nothing_completes_after_it() {
        for broken in [
            r#"{"model":"llama3","message":{"role":"assistant","content":"cu"#,
            "not json",
            r#"{"model":"llama3","done":"yes"}"#,
            r#"{"error":"model runner crashed"}"#,
        ] {
            let mut t = OllamaStreamTransformer::new("llama3".to_string());
            t.process_line(
                r#"{"model":"llama3","message":{"role":"assistant","content":"hi"},"done":false}"#,
            );
            t.process_line(broken);
            t.process_line(r#"{"model":"llama3","done":true,"done_reason":"stop"}"#);
            assert!(t.aborted, "{broken}");
            let chunks = drain(&mut t);
            assert!(
                matches!(
                    chunks.as_slice(),
                    [StreamChunk::Text { .. }, StreamChunk::Error { .. }]
                ),
                "{broken}: {chunks:?}"
            );
            assert!(
                t.take_truncation_error().is_none(),
                "{broken}: one error only"
            );
        }
    }

    /// After the provider's own `done:true`, trailing lines (even broken ones) change nothing.
    #[test]
    fn lines_after_done_are_ignored() {
        let mut t = OllamaStreamTransformer::new("llama3".to_string());
        t.process_line(r#"{"model":"llama3","done":true,"done_reason":"stop"}"#);
        t.process_line("garbage after the end");
        let chunks = drain(&mut t);
        assert!(
            matches!(
                chunks.as_slice(),
                [StreamChunk::TurnComplete {
                    explicit_terminal: true,
                    ..
                }]
            ),
            "{chunks:?}"
        );
    }

    /// Ollama sends tool arguments as an object (a JSON text of one is read too): such a line
    /// decodes instead of being dropped as unreadable.
    #[test]
    fn tool_arguments_as_an_object_or_a_json_text_decode() {
        for arguments in [
            r#"{"path":"a"}"#.to_string(),
            serde_json::json!(r#"{"path":"a"}"#).to_string(),
        ] {
            let mut t = OllamaStreamTransformer::new("llama3".to_string());
            t.process_line(&format!(
                r#"{{"model":"llama3","message":{{"role":"assistant","tool_calls":[{{"function":{{"name":"read","arguments":{arguments}}}}}]}},"done":false}}"#
            ));
            let chunks = drain(&mut t);
            assert!(
                matches!(
                    chunks.as_slice(),
                    [StreamChunk::ToolUse { input, .. }] if input == &serde_json::json!({"path":"a"})
                ),
                "{arguments}: {chunks:?}"
            );
        }
    }

    #[test]
    fn test_ollama_stream_transformer_done() {
        let mut t = OllamaStreamTransformer::new("llama3".to_string());
        t.process_line(r#"{"model":"llama3","done":true,"done_reason":"stop","prompt_eval_count":10,"eval_count":2}"#);
        let chunk = t.pop_pending().unwrap();
        match chunk {
            StreamChunk::TurnComplete { .. } => {}
            _ => panic!("Expected TurnComplete chunk"),
        }
        let chunk2 = t.pop_pending().unwrap();
        match chunk2 {
            StreamChunk::Usage { usage, .. } => {
                assert_eq!(usage.input_tokens, 10);
                assert_eq!(usage.output_tokens, 2);
                assert!(usage.counters_observed);
            }
            _ => panic!("Expected Usage chunk"),
        }
    }

    #[test]
    fn ollama_usage_distinguishes_missing_and_reported_zero() {
        for (counts, observed) in [
            (r#""eval_count":2"#, false),
            (r#""prompt_eval_count":0,"eval_count":2"#, true),
        ] {
            let mut t = OllamaStreamTransformer::new("llama3".to_owned());
            t.process_line(&format!(r#"{{"model":"llama3","done":true,{counts}}}"#));
            assert!(matches!(
                t.pop_pending(),
                Some(StreamChunk::TurnComplete { .. })
            ));
            assert!(matches!(
                t.pop_pending(),
                Some(StreamChunk::Usage { usage, .. })
                    if usage.input_tokens == 0
                        && usage.output_tokens == 2
                        && usage.counters_observed == observed
            ));
        }

        let mut t = OllamaStreamTransformer::new("llama3".to_owned());
        t.process_line(
            r#"{"model":"llama3","done":true,"prompt_eval_count":4294967296,"eval_count":2}"#,
        );
        // Counters that do not fit are an unreadable line: the stream fails, never completes.
        assert!(matches!(t.pop_pending(), Some(StreamChunk::Error { .. })));
        assert!(t.pop_pending().is_none());
    }
    #[test]
    fn story19_19_review_context_prefix_reaches_ollama_user_message_and_preserves_tool_order() {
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
                tool_results: vec![crate::domain::models::ToolResultMessage {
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
        let json =
            serde_json::to_value(OllamaChatRequest::from((&messages[..], &options, "model")))
                .unwrap();
        let wire_messages = json["messages"].as_array().unwrap();
        assert_eq!(wire_messages.len(), 3);
        assert_eq!(wire_messages[0]["role"], "assistant");
        assert_eq!(wire_messages[1]["role"], "tool");
        assert_eq!(wire_messages[2]["role"], "user");
        let text = wire_messages[2]["content"].as_str().unwrap();
        assert!(text.contains("[selected-recipient-item]"));
        assert!(text.ends_with("\n\nordinary prompt"));
    }
}

/// Story 22.0b AC5: the Ollama chat body for a thinking turn, on the
/// marked-span and fallback history paths. The wire message has no thinking
/// field, so neither path may carry it.
#[cfg(test)]
mod thinking_goldens {
    use super::*;
    use crate::domain::services::thinking_fixture::{self, ANSWER_1, ANSWER_2, THINK_1, THINK_2};
    use serde_json::json;

    fn body(messages: &[Message]) -> serde_json::Value {
        let options = CompletionOptions {
            reasoning: Default::default(),
            session_id: None,
            model: "model".into(),
            max_tokens: 64,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        };
        serde_json::to_value(OllamaChatRequest::from((messages, &options, "model"))).unwrap()
    }

    #[test]
    fn marked_path_body() {
        let body = body(&thinking_fixture::marked());
        let text = body.to_string();
        assert!(!text.contains(THINK_1) && !text.contains(THINK_2), "{text}");
        let contents: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["role"].clone(), m["content"].clone()))
            .collect();
        assert_eq!(
            contents,
            [
                (json!("user"), json!("go")),
                (json!("assistant"), json!(ANSWER_1)),
                (json!("tool"), json!("result-a")),
                (json!("assistant"), json!(ANSWER_2)),
            ]
        );
    }

    #[test]
    fn fallback_path_body() {
        let body = body(&thinking_fixture::fallback());
        let text = body.to_string();
        assert!(!text.contains(THINK_1) && !text.contains(THINK_2), "{text}");
        let contents: Vec<_> = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["role"].clone(), m["content"].clone()))
            .collect();
        assert_eq!(
            contents,
            [
                (json!("user"), json!("go")),
                (json!("assistant"), json!(format!("{ANSWER_1}{ANSWER_2}"))),
                (json!("tool"), json!("result-a")),
            ]
        );
    }

    // ── Story 22.4: effort ─────────────────────────────────────────────────

    fn effort_body(reasoning: Reasoning) -> serde_json::Value {
        let options = CompletionOptions {
            reasoning,
            session_id: None,
            model: "m".into(),
            max_tokens: 64,
            system_prompt: String::new(),
            temperature: None,
            tools: vec![],
        };
        serde_json::to_value(OllamaChatRequest::from((
            [Message {
                role: MessageRole::User,
                content: "hi".into(),
                images: vec![],
                tool_results: vec![],
                tool_uses: vec![],
                context_prefix: None,
                reasoning_content: None,
                provider_replay: vec![],
            }]
            .as_slice(),
            &options,
            "m",
        )))
        .unwrap()
    }

    #[test]
    fn story22_4_think_is_absent_false_or_the_exact_level_name() {
        // The default is today's request: no `think` key at all.
        assert!(effort_body(Reasoning::ModelDefault).get("think").is_none());
        assert_eq!(
            effort_body(Reasoning::Off)["think"],
            serde_json::json!(false)
        );
        for effort in Effort::ALL {
            assert_eq!(
                effort_body(Reasoning::Effort(effort))["think"],
                serde_json::json!(effort.as_str())
            );
        }
    }

    #[test]
    fn story22_4_message_thinking_is_ingested_as_thinking_ahead_of_the_text() {
        let mut transformer = OllamaStreamTransformer::new("m".into());
        transformer.process_line(
            r#"{"model":"m","message":{"role":"assistant","content":"","thinking":"hm"},"done":false}"#,
        );
        transformer.process_line(
            r#"{"model":"m","message":{"role":"assistant","content":"hi","thinking":"ok"},"done":false}"#,
        );
        let mut seen = Vec::new();
        while let Some(chunk) = transformer.pop_pending() {
            seen.push(match chunk {
                StreamChunk::Thinking { content, .. } => format!("thinking:{content}"),
                StreamChunk::Text { content, .. } => format!("text:{content}"),
                other => panic!("{other:?}"),
            });
        }
        assert_eq!(seen, ["thinking:hm", "thinking:ok", "text:hi"]);
    }

    fn show(json: serde_json::Value) -> Option<ReasoningCapability> {
        thinking_capability(&serde_json::from_value(json).unwrap())
    }

    fn levels(cap: Option<ReasoningCapability>) -> Option<(Vec<Effort>, Option<Effort>, bool)> {
        match cap {
            Some(ReasoningCapability::Reasoning(s)) => {
                Some((s.efforts.iter().collect(), s.default, s.can_disable))
            }
            _ => None,
        }
    }

    #[test]
    fn story22_4_show_values_feed_the_capability() {
        // `[false]` is the one proof the model does not think.
        assert_eq!(
            show(serde_json::json!({"capabilities":["completion"],"thinking":{"values":[false]}})),
            Some(ReasoningCapability::NonReasoning)
        );
        // Named levels are exactly what `think` takes; they cannot be switched off.
        let named = show(serde_json::json!({"capabilities":["thinking"],
            "thinking":{"values":["low","medium","high"],"default":"medium"}}));
        assert_eq!(
            levels(named),
            Some((
                vec![Effort::Low, Effort::Medium, Effort::High],
                Some(Effort::Medium),
                false
            ))
        );
        // A boolean model toggles: no tiers, can be switched off.
        assert_eq!(
            levels(show(
                serde_json::json!({"capabilities":["thinking"],"thinking":{"values":[true,false]}})
            )),
            Some((vec![], None, true))
        );
        assert_eq!(
            levels(show(
                serde_json::json!({"capabilities":["completion","thinking"]})
            )),
            Some((vec![], None, true)),
            "the capability without a values list is a toggle"
        );
        // Absent metadata proves nothing; neither does a vocabulary rustain has no name for.
        assert_eq!(
            show(serde_json::json!({"capabilities":["completion"]})),
            None
        );
        assert_eq!(show(serde_json::json!({})), None);
        assert_eq!(
            show(serde_json::json!({"capabilities":["thinking"],"thinking":{"values":["ultra"]}})),
            None
        );
        // A default the model does not list is not shown.
        assert_eq!(
            levels(show(
                serde_json::json!({"thinking":{"values":["low","high"],"default":"medium"}})
            )),
            Some((vec![Effort::Low, Effort::High], None, false))
        );
    }

    mod negotiation {
        use super::*;
        use crate::adapters::effort_store::LearnedStore;
        use crate::domain::models::reasoning::{Adjustment, ReasoningNotice};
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

        const NDJSON: &str = concat!(
            r#"{"model":"m","message":{"role":"assistant","content":"hi"},"done":false}"#,
            "\n",
            r#"{"model":"m","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop"}"#,
            "\n"
        );

        fn ok() -> ResponseTemplate {
            ResponseTemplate::new(200).set_body_string(NDJSON)
        }

        fn l1(model: &str) -> ResponseTemplate {
            ResponseTemplate::new(400).set_body_json(
                serde_json::json!({"error": format!("\"{model}\" does not support thinking")}),
            )
        }

        async fn serve(answers: Vec<ResponseTemplate>) -> (MockServer, Bodies) {
            let server = MockServer::start().await;
            let bodies: Bodies = Arc::default();
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .respond_with(Script {
                    answers,
                    bodies: bodies.clone(),
                })
                .mount(&server)
                .await;
            (server, bodies)
        }

        fn adapter(server: &MockServer, store: &Arc<LearnedStore>) -> OllamaAdapter {
            OllamaAdapter::new("m".into(), Some(server.uri()))
                .unwrap()
                .with_learned_store(store.clone())
        }

        async fn run(
            adapter: &OllamaAdapter,
            reasoning: Reasoning,
        ) -> Result<Vec<StreamChunk>, ProviderError> {
            let options = CompletionOptions {
                reasoning,
                session_id: None,
                model: "m".into(),
                max_tokens: 64,
                system_prompt: String::new(),
                temperature: None,
                tools: vec![],
            };
            let message = Message {
                role: MessageRole::User,
                content: "hi".into(),
                images: vec![],
                tool_results: vec![],
                tool_uses: vec![],
                context_prefix: None,
                reasoning_content: None,
                provider_replay: vec![],
            };
            let stream = adapter.stream_completion(vec![message], options).await?;
            Ok(stream.collect().await)
        }

        fn thinks(bodies: &Bodies) -> Vec<Option<serde_json::Value>> {
            bodies
                .lock()
                .iter()
                .map(|b| b.get("think").cloned())
                .collect()
        }

        /// R17: through the real adapter, a body that ends without `done:true` finishes with
        /// an error and NO completion record; a `done:true` body still completes.
        #[tokio::test]
        async fn a_truncated_body_ends_in_an_error_and_never_a_completion() {
            let truncated =
                r#"{"model":"m","message":{"role":"assistant","content":"partial"},"done":false}"#;
            let (server, _bodies) = serve(vec![
                ResponseTemplate::new(200).set_body_string(format!("{truncated}\n")),
                ok(),
            ])
            .await;
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(LearnedStore::open(Some(
                dir.path().join("effort_learned.json"),
            )));
            let adapter = adapter(&server, &store);
            let chunks = run(&adapter, Reasoning::ModelDefault).await.unwrap();
            assert!(chunks.iter().any(|c| matches!(c, StreamChunk::Text { .. })));
            assert!(
                matches!(chunks.last(), Some(StreamChunk::Error { .. })),
                "{chunks:?}"
            );
            assert!(
                !chunks
                    .iter()
                    .any(|c| matches!(c, StreamChunk::TurnComplete { .. })),
                "a truncated reply is never presented as complete"
            );
            let chunks = run(&adapter, Reasoning::ModelDefault).await.unwrap();
            assert!(
                chunks
                    .iter()
                    .any(|c| matches!(c, StreamChunk::TurnComplete { .. }))
            );
            assert!(
                !chunks
                    .iter()
                    .any(|c| matches!(c, StreamChunk::Error { .. }))
            );
        }

        /// Through the real adapter, a body whose middle line is unreadable ends in an error
        /// and no completion, even though a `done:true` line follows it.
        #[tokio::test]
        async fn a_malformed_line_in_a_body_ends_in_an_error_and_never_a_completion() {
            let text =
                r#"{"model":"m","message":{"role":"assistant","content":"partial"},"done":false}"#;
            let done = r#"{"model":"m","done":true,"done_reason":"stop"}"#;
            let (server, _bodies) =
                serve(vec![ResponseTemplate::new(200).set_body_string(format!(
                    "{text}\n{{\"model\":\"m\",\"mess\n{done}\n"
                ))])
                .await;
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(LearnedStore::open(Some(
                dir.path().join("effort_learned.json"),
            )));
            let adapter = adapter(&server, &store);
            let chunks = run(&adapter, Reasoning::ModelDefault).await.unwrap();
            assert!(
                matches!(chunks.last(), Some(StreamChunk::Error { .. })),
                "{chunks:?}"
            );
            assert!(
                !chunks
                    .iter()
                    .any(|c| matches!(c, StreamChunk::TurnComplete { .. })),
                "{chunks:?}"
            );
        }

        #[tokio::test]
        async fn story22_4_l1_resends_without_think_and_learns_non_reasoning_once() {
            let (server, bodies) = serve(vec![l1("m"), ok(), ok()]).await;
            let dir = tempfile::tempdir().unwrap();
            let store = Arc::new(LearnedStore::open(Some(
                dir.path().join("effort_learned.json"),
            )));
            let adapter = adapter(&server, &store);
            let chunks = run(&adapter, Reasoning::Effort(Effort::High))
                .await
                .unwrap();
            assert_eq!(thinks(&bodies), [Some(serde_json::json!("high")), None]);
            let notice = chunks
                .iter()
                .find_map(|c| match c {
                    StreamChunk::Notice { notice } => Some(*notice),
                    _ => None,
                })
                .expect("a newly learned fact is announced");
            assert_eq!(
                notice,
                ReasoningNotice {
                    requested: Reasoning::Effort(Effort::High),
                    effective: Reasoning::ModelDefault,
                    adjustment: Adjustment::NotApplicable
                }
            );
            assert!(chunks.iter().any(|c| matches!(c, StreamChunk::Text { .. })));
            // The listing now says so, and the fact is the learned one.
            adapter
                .discovered_models
                .store(Arc::new(vec![ModelDescriptor {
                    model_id: "m".into(),
                    display_name: "m".into(),
                    provider_id: "ollama".into(),
                    context_window: 1,
                    capabilities: Default::default(),
                    pricing_tier: None,
                    stale: false,
                    wire_model_id: None,
                    reasoning: None,
                }]));
            let fact = adapter.list_models()[0].reasoning.expect("learned overlay");
            assert_eq!(fact.capability, ReasoningCapability::NonReasoning);
            assert_eq!(fact.source, CapabilitySource::Learned);
            // A second request resolved against it sends no think and meets no rejection.
            run(&adapter, Reasoning::ModelDefault).await.unwrap();
            assert_eq!(bodies.lock().len(), 3);
        }

        #[tokio::test]
        async fn story22_4_another_models_l1_text_and_default_or_off_are_never_corrected() {
            let (server, bodies) = serve(vec![l1("other")]).await;
            let store = Arc::new(LearnedStore::open(None));
            let adapter = adapter(&server, &store);
            // Known capability is absent, so the differential fallback may drop think for
            // a non-matching 400 — but only an unattributed one; L1 for another model
            // is still an unattributed 400 on an unknown model.
            let _ = run(&adapter, Reasoning::Effort(Effort::High)).await;
            for reasoning in [Reasoning::ModelDefault, Reasoning::Off] {
                bodies.lock().clear();
                assert!(run(&adapter, reasoning).await.is_err());
                assert_eq!(
                    bodies.lock().len(),
                    1,
                    "{reasoning:?} is sent once and never negotiated"
                );
            }
        }

        #[tokio::test]
        async fn story22_4_a_known_model_with_an_unmatched_400_surfaces_the_original_error() {
            let rejection = ResponseTemplate::new(400)
                .set_body_json(serde_json::json!({"error": "invalid message role"}));
            let (server, bodies) = serve(vec![rejection]).await;
            let store = Arc::new(LearnedStore::open(None));
            let adapter = adapter(&server, &store);
            adapter
                .discovered_models
                .store(Arc::new(vec![ModelDescriptor {
                    model_id: "m".into(),
                    display_name: "m".into(),
                    provider_id: "ollama".into(),
                    context_window: 1,
                    capabilities: Default::default(),
                    pricing_tier: None,
                    stale: false,
                    wire_model_id: None,
                    reasoning: Some(ReasoningFact::new(
                        ReasoningCapability::Reasoning(ReasoningSupport {
                            efforts: EffortSet::of([Effort::Low, Effort::High]),
                            default: None,
                            can_disable: false,
                            mechanism: None,
                        }),
                        CapabilitySource::Discovered,
                    )),
                }]));
            let error = run(&adapter, Reasoning::Effort(Effort::High))
                .await
                .unwrap_err();
            // The server's text is never shown: the error is a fixed summary.
            assert!(
                !error.to_string().contains("invalid message role"),
                "{error}"
            );
            assert!(error.to_string().contains("HTTP 400"), "{error}");
            assert_eq!(bodies.lock().len(), 1);
            assert!(store.is_empty());
        }

        #[tokio::test]
        async fn story22_4_forgetting_drops_the_learned_fact_and_says_whether_one_was_held() {
            let (server, _bodies) = serve(vec![l1("m"), ok()]).await;
            let store = Arc::new(LearnedStore::open(None));
            let adapter = adapter(&server, &store);
            assert!(!adapter.forget_learned_effort("m"), "nothing learned yet");
            run(&adapter, Reasoning::Effort(Effort::High))
                .await
                .unwrap();
            assert_eq!(store.len(), 1);
            assert!(adapter.forget_learned_effort("m"));
            assert!(store.is_empty());
            assert!(
                !adapter.forget_learned_effort("m"),
                "a second forget holds nothing"
            );
        }

        #[tokio::test]
        async fn story22_4_l1_needs_http_400_and_nothing_beside_the_error_member() {
            // 422, or a body with another member, is not Ollama's L1.
            for (status, body) in [
                (
                    422,
                    serde_json::json!({"error": "\"m\" does not support thinking"}),
                ),
                (
                    400,
                    serde_json::json!({"error": "\"m\" does not support thinking", "hint": 1}),
                ),
            ] {
                let (server, bodies) =
                    serve(vec![ResponseTemplate::new(status).set_body_json(body)]).await;
                let store = Arc::new(LearnedStore::open(None));
                let adapter = adapter(&server, &store);
                adapter.discovered_models.store(Arc::new(vec![known("m")]));
                assert!(
                    run(&adapter, Reasoning::Effort(Effort::High))
                        .await
                        .is_err()
                );
                assert_eq!(bodies.lock().len(), 1, "{status}");
                assert!(store.is_empty());
            }
        }

        fn known(id: &str) -> ModelDescriptor {
            ModelDescriptor {
                model_id: id.into(),
                display_name: id.into(),
                provider_id: "ollama".into(),
                context_window: 1,
                capabilities: Default::default(),
                pricing_tier: None,
                stale: false,
                wire_model_id: None,
                reasoning: Some(ReasoningFact::new(
                    ReasoningCapability::Reasoning(ReasoningSupport {
                        efforts: EffortSet::of([Effort::Low, Effort::High]),
                        default: None,
                        can_disable: false,
                        mechanism: None,
                    }),
                    CapabilitySource::Discovered,
                )),
            }
        }

        #[tokio::test]
        async fn story22_4_an_unattributed_recovery_is_request_local_and_never_persisted() {
            // An unknown model, an unattributed 400, a corrected send that passes: the
            // request recovers (and says so) but nothing is stored.
            let odd = ResponseTemplate::new(400)
                .set_body_json(serde_json::json!({"error": "bad request"}));
            let (server, bodies) = serve(vec![odd, ok()]).await;
            let store = Arc::new(LearnedStore::open(None));
            let adapter = adapter(&server, &store);
            let chunks = run(&adapter, Reasoning::Effort(Effort::High))
                .await
                .unwrap();
            assert_eq!(thinks(&bodies), [Some(serde_json::json!("high")), None]);
            assert!(
                chunks
                    .iter()
                    .any(|c| matches!(c, StreamChunk::Notice { .. }))
            );
            assert!(store.is_empty(), "an inference is never persisted");
        }

        #[tokio::test]
        async fn story22_4_error_text_never_reaches_the_error_and_a_huge_body_is_bounded() {
            for (status, body) in [
                (400, "SECRET-SERVER-TEXT".to_owned()),
                (500, "SECRET-SERVER-TEXT".to_owned()),
                (503, "x".repeat(4 * 1024 * 1024)),
            ] {
                let (server, _bodies) =
                    serve(vec![ResponseTemplate::new(status).set_body_string(body)]).await;
                let store = Arc::new(LearnedStore::open(None));
                let adapter = adapter(&server, &store);
                let error = run(&adapter, Reasoning::ModelDefault)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    !error.contains("SECRET-SERVER-TEXT") && !error.contains("xxxx"),
                    "{status}: {error}"
                );
                assert!(error.len() < 200, "{status}: {error}");
            }
        }

        #[tokio::test]
        async fn story22_4_an_abort_cancels_a_request_that_is_waiting_for_the_server() {
            let slow = ResponseTemplate::new(200)
                .set_delay(std::time::Duration::from_secs(30))
                .set_body_string(NDJSON);
            let (server, bodies) = serve(vec![slow]).await;
            let store = Arc::new(LearnedStore::open(None));
            let adapter = Arc::new(adapter(&server, &store));
            let task = {
                let adapter = adapter.clone();
                tokio::spawn(async move { run(&adapter, Reasoning::Effort(Effort::High)).await })
            };
            while bodies.lock().is_empty() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            adapter.abort().await.unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(10), task)
                .await
                .expect("the abort ended the wait")
                .unwrap();
            assert!(
                matches!(result, Err(ProviderError::Cancelled)),
                "{result:?}"
            );
            assert_eq!(bodies.lock().len(), 1, "nothing is sent after the abort");
        }
    }
}
