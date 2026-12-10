//! Effort negotiation (Story 22.1b, D3): when a provider rejects an effort the
//! request carried, correct it at most twice, learn the fact only after a
//! corrected send is accepted, and say what was done.
//!
//! The module is pure: it reads a bounded, already-received rejection and
//! decides the next effort to send. Sending, cancellation (the caller's await
//! points) and persistence stay with the caller. Nothing here keeps or returns
//! provider text: every output is an enum, a number or a fixed string, so a
//! rejection body can reach neither the UI nor a trace through this module.
//!
//! Evidence tiers (research evidence 09 §2): the matchers cover only bodies that
//! were literally reported or documented; every other rejection falls to the
//! attributed or differential fallback. Unknown shapes fail closed.

use std::time::{Duration, Instant};

use serde_json::Value;

use crate::domain::models::reasoning::{
    Effort, EffortSet, Reasoning, ReasoningCapability, ReasoningSupport, resolve_reasoning,
};

/// Corrective resends allowed for one logical request.
pub const MAX_CORRECTIONS: u8 = 2;
/// One absolute deadline for the whole logical request, measured from its start.
pub const NEGOTIATION_DEADLINE: Duration = Duration::from_secs(60);
/// Physical sends one logical request may make in all: the first send, transport
/// retries, identity alternates, replays and the corrected resends together.
pub const MAX_PHYSICAL_SENDS: u32 = 8;
/// Bytes of a rejection body ever inspected.
pub const MAX_INSPECTED_BYTES: usize = 8 * 1024;

/// The wire dialect a rejection came from; selects the matchers that apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    /// OpenAI Chat Completions (`reasoning_effort`).
    OpenAiChat,
    /// OpenAI Responses (`reasoning.effort`).
    OpenAiResponses,
    /// xAI Responses.
    XaiResponses,
    /// A Groq Chat endpoint.
    GroqChat,
    /// Gemini `generateContent` on the native API or Vertex: the G1/G2 matchers.
    /// (Story 22.4: no adapter in this repository speaks it yet.)
    GeminiNative,
    /// Gemini Cloud Code Assist: no body of its own was captured, so only the
    /// attributed and differential fallbacks apply; G1/G2 never do (Story 22.4).
    GeminiCca,
    /// Ollama's native `/api/chat` (the L1 matcher).
    OllamaChat,
    /// Any other route: the attributed and differential fallbacks only.
    Other,
}

/// Which rule produced a correction (stored as the learned fact's provenance).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    OpenAiChatSupportedValues,
    OpenAiResponsesControl,
    XaiControl,
    GroqControl,
    GeminiBudgetAndLevel,
    GeminiBudgetUnsupported,
    OllamaNoThinking,
    AttributedField,
    Differential,
}

impl Rule {
    pub const fn id(self) -> &'static str {
        match self {
            Rule::OpenAiChatSupportedValues => "openai-chat-supported-values",
            Rule::OpenAiResponsesControl => "openai-responses-control",
            Rule::XaiControl => "xai-control",
            Rule::GroqControl => "groq-control",
            Rule::GeminiBudgetAndLevel => "gemini-budget-and-level",
            Rule::GeminiBudgetUnsupported => "gemini-budget-unsupported",
            Rule::OllamaNoThinking => "ollama-no-thinking",
            Rule::AttributedField => "attributed-field",
            Rule::Differential => "differential",
        }
    }
}

/// What a correction teaches, once its corrected send is accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Learn {
    /// The provider listed the levels it takes.
    Levels {
        efforts: EffortSet,
        can_disable: bool,
    },
    /// The effort control itself is not accepted for this model.
    ControlUnsupported,
    /// The server says the model does not think at all (Ollama L1).
    NonReasoning,
}

/// The thinking control a Gemini request carries (native/Vertex): a rejection
/// that names the other one moves the request to this one, the effort unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mechanism {
    /// `thinkingLevel`.
    Level,
    /// `thinkingBudget`.
    Budget,
}

/// A newly learned fact, ready to store and announce.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Learned {
    pub rule: Rule,
    pub learn: Learn,
    /// The effort the request first asked for.
    pub requested: Effort,
    /// What the accepted send carried.
    pub effective: Reasoning,
    /// Learned by inference (the differential fallback) rather than attribution.
    pub inferred: bool,
}

/// One logical request's negotiation. Created only for an explicit effort tier:
/// `default` sends nothing, and `off` is never negotiated or learned from.
#[derive(Debug)]
pub struct Negotiation {
    route: Route,
    /// Field names a rejection may attribute the effort to (`reasoning_effort`, …).
    fields: &'static [&'static str],
    /// The wire model of the request: a rejection must name exactly this one.
    model: String,
    requested: Effort,
    /// Decisions already sent, the original included: never the same one twice.
    sent: Vec<Reasoning>,
    /// No layer knows this model's capability (the differential fallback applies).
    unknown: bool,
    /// The control the caller's profile says this model takes (native Gemini).
    model_mechanism: Option<Mechanism>,
    /// The control a correction moved the request to; sent at most once.
    mechanism: Option<Mechanism>,
    corrections: u8,
    /// Charged by every physical send of this request, wherever it is made.
    budget: std::sync::Arc<crate::adapters::provider::http_retry::SendBudget>,
    /// The immutable key of the endpoint, credential and model this request
    /// started with; a learned fact is stored under it and under no other.
    key: Option<crate::adapters::effort_store::LearnKey>,
    pending: Option<Learned>,
}

impl Negotiation {
    /// `None` unless `sent` is an explicit tier.
    pub fn new(
        route: Route,
        fields: &'static [&'static str],
        model: &str,
        sent: Reasoning,
        capability_known: bool,
    ) -> Option<Self> {
        let Reasoning::Effort(requested) = sent else {
            return None;
        };
        Some(Self {
            route,
            fields,
            model: model.to_owned(),
            requested,
            sent: vec![sent],
            unknown: !capability_known,
            model_mechanism: None,
            mechanism: None,
            corrections: 0,
            budget: std::sync::Arc::new(crate::adapters::provider::http_retry::SendBudget::new(
                Instant::now() + NEGOTIATION_DEADLINE,
                MAX_PHYSICAL_SENDS,
            )),
            key: None,
            pending: None,
        })
    }

    /// Bind the request's own learning key (computed from the credential it
    /// resolved, before its first send).
    pub fn with_key(mut self, key: Option<crate::adapters::effort_store::LearnKey>) -> Self {
        self.key = key;
        self
    }

    pub fn key(&self) -> Option<&crate::adapters::effort_store::LearnKey> {
        self.key.as_ref()
    }

    /// The thinking control this model's profile takes (native/Vertex Gemini):
    /// what a "both controls together" rejection (G1) moves the request to.
    pub fn with_model_mechanism(mut self, mechanism: Mechanism) -> Self {
        self.model_mechanism = Some(mechanism);
        self
    }

    /// The control the last correction moved the request to, if it was a
    /// mechanism correction (the effort stays what was sent).
    pub fn mechanism(&self) -> Option<Mechanism> {
        self.mechanism
    }

    /// The send budget every physical send of this request charges.
    pub fn budget(&self) -> std::sync::Arc<crate::adapters::provider::http_retry::SendBudget> {
        self.budget.clone()
    }

    /// The effort to resend after a rejection, or `None` when the rejection is
    /// not one this module may correct (the caller then surfaces the original
    /// error unchanged). Counts as one correction when it answers.
    pub fn on_rejection(&mut self, status: u16, body: &str, complete: bool) -> Option<Reasoning> {
        if self.corrections >= MAX_CORRECTIONS
            || Instant::now() >= self.budget.deadline()
            || self.budget.used() >= MAX_PHYSICAL_SENDS
        {
            return None;
        }
        // Only an unambiguous pre-output request rejection is eligible, and only
        // a body that was read whole and within the bound is evidence.
        if !complete || !matches!(status, 400 | 422) {
            return None;
        }
        let inspected = bounded(body);
        let parsed = parse(inspected);
        let current = *self.sent.last()?;
        let Reasoning::Effort(current_tier) = current else {
            return None;
        };
        // A mechanism correction changes the control, not the effort; the effort
        // stays and nothing is learned from it (it names no capability).
        if let Some(mechanism) = self.mechanism_correction(&parsed, inspected) {
            if self.mechanism.is_some() {
                return None;
            }
            self.corrections += 1;
            self.mechanism = Some(mechanism);
            return Some(current);
        }
        let (rule, learn, next) = self.decide(&parsed, inspected, current_tier, status)?;
        // A correction must change the request, and never repeat a decision.
        if next == current || self.sent.contains(&next) {
            return None;
        }
        self.corrections += 1;
        self.sent.push(next);
        self.pending = Some(Learned {
            rule,
            learn,
            requested: self.requested,
            effective: next,
            inferred: rule == Rule::Differential,
        });
        Some(next)
    }

    /// The corrected send was accepted: the fact to learn, once.
    pub fn accepted(&mut self) -> Option<Learned> {
        self.pending.take()
    }

    fn decide(
        &self,
        parsed: &Parsed,
        text: &str,
        current: Effort,
        status: u16,
    ) -> Option<(Rule, Learn, Reasoning)> {
        // No route, attribution or fallback ever overrides a never-match class.
        if never_match(parsed, text) {
            return None;
        }
        // 1. Route matchers (evidence-backed shapes only).
        if let Some(found) = self.route_matcher(parsed, current, status) {
            return Some(found);
        }
        // A rejection of another value than the one sent is not this request's.
        if let Some(message) = parsed.message.as_deref()
            && let Some(rest) =
                message.strip_prefix("Unsupported value: 'reasoning_effort' does not support '")
            && rest
                .split_once('\'')
                .is_some_and(|(value, _)| value != current.as_str())
        {
            return None;
        }
        // Another field named by the rejection is never an effort rejection
        // (`tool_choice`, `reasoning.summary`, verbosity, …).
        if parsed
            .param
            .as_deref()
            .is_some_and(|p| !self.names_effort(p))
        {
            return None;
        }
        // 2. Attributed fallback: the structured param, or the message, names
        // the exact effort field this route sent.
        let attributed = parsed
            .param
            .as_deref()
            .is_some_and(|p| self.names_effort(p))
            || (parsed.param.is_none() && self.message_names_effort(parsed, text));
        if attributed && !never_match(parsed, text) {
            return Some((
                Rule::AttributedField,
                Learn::ControlUnsupported,
                Reasoning::ModelDefault,
            ));
        }
        // 3. Differential fallback: an unknown model, an unattributed rejection
        // that no never-match class explains, and a request that carried effort.
        if self.unknown && !attributed && !never_match(parsed, text) {
            return Some((
                Rule::Differential,
                Learn::ControlUnsupported,
                Reasoning::ModelDefault,
            ));
        }
        None
    }

    fn route_matcher(
        &self,
        parsed: &Parsed,
        current: Effort,
        status: u16,
    ) -> Option<(Rule, Learn, Reasoning)> {
        let message = parsed.message.as_deref()?;
        match self.route {
            Route::OpenAiChat => {
                // `Unsupported value: 'reasoning_effort' does not support '<v>' with
                // this model. Supported values are: 'a', 'b', and 'c'.` [reported]
                let rest = message
                    .strip_prefix("Unsupported value: 'reasoning_effort' does not support '")?;
                let (rejected, rest) = rest.split_once('\'')?;
                if rejected != current.as_str() {
                    return None;
                }
                if parsed
                    .param
                    .as_deref()
                    .is_some_and(|p| p != "reasoning_effort")
                {
                    return None;
                }
                let (_, list) = rest.split_once("Supported values are:")?;
                let (efforts, can_disable) = levels(list)?;
                let support = ReasoningSupport {
                    efforts,
                    default: None,
                    mechanism: None,
                    can_disable,
                };
                let resolved = resolve_reasoning(
                    Reasoning::Effort(current),
                    &ReasoningCapability::Reasoning(support),
                );
                Some((
                    Rule::OpenAiChatSupportedValues,
                    Learn::Levels {
                        efforts,
                        can_disable,
                    },
                    resolved.effective,
                ))
            }
            Route::OpenAiResponses => {
                // `Unsupported parameter: 'reasoning.effort' is not supported with this model.` [reported]
                message
                    .starts_with("Unsupported parameter: 'reasoning.effort' is not supported")
                    .then_some((
                        Rule::OpenAiResponsesControl,
                        Learn::ControlUnsupported,
                        Reasoning::ModelDefault,
                    ))
            }
            // xAI answers a top-level string `error` (no OpenAI envelope), which
            // `parse` surfaces as the message: `Model <m> does not support
            // parameter reasoningEffort.` [reported]. The model is the caller's:
            // the rejection must name it, so another model's text never matches.
            Route::XaiResponses => (parsed.top_level_string_error
                && message
                    == format!(
                        "Model {} does not support parameter reasoningEffort.",
                        self.model
                    ))
            .then_some((
                Rule::XaiControl,
                Learn::ControlUnsupported,
                Reasoning::ModelDefault,
            )),
            // Groq's own inner error: `unrecognized_parameter` naming the field.
            Route::GroqChat => (parsed.code.as_deref() == Some("unrecognized_parameter")
                && message.contains("reasoning_effort"))
            .then_some((
                Rule::GroqControl,
                Learn::ControlUnsupported,
                Reasoning::ModelDefault,
            )),
            // Ollama's server source: HTTP 400 and the sole string `error`
            // `"<model>" does not support thinking`, the model Go-quoted [S]. The
            // text must be exactly that for the model this request named.
            Route::OllamaChat => (status == 400
                && parsed.top_level_string_error
                && parsed.only_error_member
                && go_quoted(&self.model).is_some_and(|quoted| {
                    message == format!("{quoted} does not support thinking")
                }))
            .then_some((
                Rule::OllamaNoThinking,
                Learn::NonReasoning,
                Reasoning::ModelDefault,
            )),
            // G1/G2 are mechanism corrections (`mechanism_correction`); CCA has no
            // captured body, so both fall to the attributed/differential fallbacks.
            Route::GeminiNative | Route::GeminiCca | Route::Other => None,
        }
    }

    /// Gemini native/Vertex only (evidence 09 G1, G2): the rejection names the
    /// thinking control the request carried; the other one is used instead.
    fn mechanism_correction(&self, parsed: &Parsed, text: &str) -> Option<Mechanism> {
        if self.route != Route::GeminiNative || never_match(parsed, text) {
            return None;
        }
        let message = parsed.message.as_deref()?;
        // G2 [reported; literal JSON]: `error.status` INVALID_ARGUMENT.
        if parsed.status.as_deref() == Some("INVALID_ARGUMENT")
            && message.starts_with(
                "Thinking budget is not supported for this model. Use thinking level instead.",
            )
        {
            return Some(Mechanism::Level);
        }
        // G1 [reported; application-wrapped]: the message is an SSE frame carrying the
        // provider's own error; both controls were sent, the model's own one stays.
        let inner = message
            .strip_prefix("data:")
            .and_then(|frame| serde_json::from_str::<Value>(frame.trim()).ok())
            .and_then(|frame| {
                frame
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        inner
            .as_deref()
            .unwrap_or(message)
            .starts_with(
                "Unable to submit request because thinking_budget and thinking_level are not supported together",
            )
            .then_some(self.model_mechanism)
            .flatten()
    }

    fn names_effort(&self, param: &str) -> bool {
        self.fields.contains(&param)
    }

    fn message_names_effort(&self, parsed: &Parsed, text: &str) -> bool {
        let message = parsed.message.as_deref().unwrap_or(text);
        self.fields.iter().any(|field| {
            message.contains(&format!("'{field}'")) || message.contains(&format!("`{field}`"))
        })
    }
}

/// `'none', 'low', 'medium', 'high', and 'xhigh'.` → the listed tiers and
/// whether `none` is among them. A list with no recognised tier is no match.
fn levels(list: &str) -> Option<(EffortSet, bool)> {
    let mut efforts = Vec::new();
    let mut none = false;
    for word in list.split(|c: char| !c.is_ascii_alphanumeric()) {
        match word {
            "" | "and" | "or" => {}
            "none" => none = true,
            other => {
                if let Ok(effort) = other.parse::<Effort>() {
                    efforts.push(effort);
                } else {
                    // An unknown word means this is not an effort-only vocabulary.
                    return None;
                }
            }
        }
    }
    (!efforts.is_empty()).then(|| (EffortSet::of(efforts), none))
}

/// Go's `%q` of a model id, only for ids made of characters it never escapes;
/// any other id is no match (fails closed rather than re-implementing escaping).
fn go_quoted(model: &str) -> Option<String> {
    let plain = !model.is_empty()
        && model.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':' | b'/' | b'@' | b'+')
        });
    plain.then(|| format!("\"{model}\""))
}

/// The inspected prefix of a body, cut on a character boundary.
pub(crate) fn bounded(body: &str) -> &str {
    if body.len() <= MAX_INSPECTED_BYTES {
        return body;
    }
    let mut end = MAX_INSPECTED_BYTES;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[..end]
}

/// The fields of a rejection that matter, read once.
#[derive(Debug, Default)]
struct Parsed {
    message: Option<String>,
    param: Option<String>,
    code: Option<String>,
    kind: Option<String>,
    /// `error.status` (Google's canonical status).
    status: Option<String>,
    /// `error` was a bare string at the top level (xAI).
    top_level_string_error: bool,
    /// The body is an object whose only member is `error` (Ollama's shape).
    only_error_member: bool,
}

fn parse(text: &str) -> Parsed {
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Parsed::default();
    };
    let str_of = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
    match value.get("error") {
        Some(Value::String(message)) => Parsed {
            message: Some(message.clone()),
            code: str_of(&value, "code"),
            top_level_string_error: true,
            only_error_member: value.as_object().is_some_and(|members| members.len() == 1),
            ..Parsed::default()
        },
        Some(error @ Value::Object(_)) => Parsed {
            message: str_of(error, "message"),
            param: str_of(error, "param"),
            code: str_of(error, "code"),
            kind: str_of(error, "type"),
            status: str_of(error, "status"),
            top_level_string_error: false,
            only_error_member: false,
        },
        _ => Parsed {
            message: str_of(&value, "message"),
            param: str_of(&value, "param"),
            code: str_of(&value, "code"),
            kind: str_of(&value, "type"),
            status: str_of(&value, "status"),
            top_level_string_error: false,
            only_error_member: false,
        },
    }
}

/// Rejection classes that are never effort rejections (research §11.1): context
/// length, billing/quota, auth, rate/overload, policy/safety, replay integrity.
/// Matched on the structured labels and on the message; unknown shapes are not
/// listed here — they simply do not match any rule.
fn never_match(parsed: &Parsed, text: &str) -> bool {
    const LABELS: &[&str] = &[
        "context_length",
        "insufficient_quota",
        "billing",
        "spend_limit",
        "usage_limit",
        "rate_limit",
        "invalid_api_key",
        "authentication",
        "permission",
        "content_policy",
        "content_filter",
        "safety",
        "overloaded",
        "signature",
    ];
    const PHRASES: &[&str] = &[
        "context length",
        "context window",
        "maximum context",
        "too many tokens",
        "token limit",
        "billing",
        "quota",
        "spend limit",
        "rate limit",
        "api key",
        "unauthorized",
        "content policy",
        "safety",
        "moderation",
        "signature",
        "cannot be modified",
        "overloaded",
    ];
    let label = |s: &Option<String>| {
        s.as_deref()
            .map(str::to_ascii_lowercase)
            .is_some_and(|s| LABELS.iter().any(|l| s.contains(l)))
    };
    if label(&parsed.code) || label(&parsed.kind) {
        return true;
    }
    let message = parsed
        .message
        .as_deref()
        .unwrap_or(text)
        .to_ascii_lowercase();
    PHRASES.iter().any(|p| message.contains(p))
}

/// What a Responses wire hands the transport so it can negotiate one request.
#[derive(Clone)]
pub struct EffortLink {
    pub learning: std::sync::Arc<Learning>,
    /// The model's catalogue fact below the learned layer; `None` = unknown.
    pub catalogue: Option<crate::domain::models::reasoning::ReasoningFact>,
}

/// Where an adapter's learned facts live. The process-wide store is not
/// touched (so its file is not opened) until something asks for it.
enum StoreRef {
    Global,
    Fixed(std::sync::Arc<crate::adapters::effort_store::LearnedStore>),
}

/// One adapter's link to the learned store: where it learns, which dialect and
/// route it speaks, and the endpoint-and-credential scope the overlay serves.
pub struct Learning {
    store: StoreRef,
    provider: String,
    dialect: &'static str,
    pub route: Route,
    pub fields: &'static [&'static str],
    /// The scope the listing overlay reads: set only from an explicitly resolved
    /// credential and endpoint (`note_*`), never inferred. Learning itself does
    /// not use it: a request learns under its own immutable key.
    scope: arc_swap::ArcSwapOption<String>,
}

impl std::fmt::Debug for Learning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Learning")
            .field("provider", &self.provider)
            .field("dialect", &self.dialect)
            .finish_non_exhaustive()
    }
}

impl Learning {
    /// Over the process-wide store.
    pub fn new(
        provider: &str,
        dialect: &'static str,
        route: Route,
        fields: &'static [&'static str],
    ) -> std::sync::Arc<Self> {
        Self::build(StoreRef::Global, provider, dialect, route, fields)
    }

    pub fn with_store(
        store: std::sync::Arc<crate::adapters::effort_store::LearnedStore>,
        provider: &str,
        dialect: &'static str,
        route: Route,
        fields: &'static [&'static str],
    ) -> std::sync::Arc<Self> {
        Self::build(StoreRef::Fixed(store), provider, dialect, route, fields)
    }

    fn build(
        store: StoreRef,
        provider: &str,
        dialect: &'static str,
        route: Route,
        fields: &'static [&'static str],
    ) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            store,
            provider: provider.to_owned(),
            dialect,
            route,
            fields,
            scope: arc_swap::ArcSwapOption::empty(),
        })
    }

    fn store(&self) -> std::sync::Arc<crate::adapters::effort_store::LearnedStore> {
        match &self.store {
            StoreRef::Global => crate::adapters::effort_store::LearnedStore::global(),
            StoreRef::Fixed(store) => store.clone(),
        }
    }

    fn context(&self, base: &str) -> String {
        format!("effort\0{}\0{}\0{}", self.provider, self.dialect, base)
    }

    fn scope_of(
        &self,
        base: &str,
        resolved: &crate::infrastructure::key_resolver::Resolved,
    ) -> String {
        crate::adapters::model_catalog_cache::request_scope(&self.context(base), resolved)
    }

    /// The learning key of a request: its endpoint, the credential it resolved
    /// and its model. Immutable: nothing another request does can change it.
    pub fn request_key(
        &self,
        base: &str,
        resolved: &crate::infrastructure::key_resolver::Resolved,
        model: &str,
    ) -> crate::adapters::effort_store::LearnKey {
        crate::adapters::effort_store::LearnKey {
            provider: self.provider.clone(),
            scope: self.scope_of(base, resolved),
            model: model.to_owned(),
            dialect: self.dialect,
        }
    }

    /// Note the scope of an explicitly resolved credential and endpoint, for the
    /// listing overlay.
    pub fn note_resolved(
        &self,
        base: &str,
        resolved: &crate::infrastructure::key_resolver::Resolved,
    ) {
        self.scope
            .store(Some(std::sync::Arc::new(self.scope_of(base, resolved))));
    }

    /// Note the scope of a fixed key and endpoint (known before any request).
    pub fn note_key(&self, base: &str, key: &crate::domain::models::SecretString) {
        let scope = crate::adapters::model_catalog_cache::credential_scope(
            &self.context(base),
            crate::adapters::model_catalog_cache::ScopeCredential::Secret(key),
        );
        self.scope.store(Some(std::sync::Arc::new(scope)));
    }

    /// Lay the learned facts over a catalogue listing: a learned fact is
    /// preferred to the discovered and bundled ones, and only while the fact it
    /// was learned against is still the catalogue's. Nothing happens, and no
    /// store is opened, until an effort is in use or while no scope was resolved.
    pub fn overlay(&self, models: &mut [crate::domain::models::ModelDescriptor]) {
        self.overlay_if(
            crate::domain::services::turn_reasoning::effort_in_use(),
            models,
        );
    }

    fn overlay_if(&self, in_use: bool, models: &mut [crate::domain::models::ModelDescriptor]) {
        if !in_use {
            return;
        }
        let Some(scope) = self.scope.load_full() else {
            return;
        };
        let store = self.store();
        for model in models {
            let key = crate::adapters::effort_store::LearnKey {
                provider: self.provider.clone(),
                scope: (*scope).clone(),
                model: model.model_id.clone(),
                dialect: self.dialect,
            };
            if let Some(fact) = store.lookup(&key, model.reasoning.as_ref()) {
                model.reasoning = Some(fact);
            }
        }
    }

    /// Forget what was learned about `model` on this endpoint and credential (the
    /// scope an earlier request noted): `true` when a fact was held.
    pub fn forget(&self, model: &str) -> bool {
        let Some(scope) = self.scope.load_full() else {
            return false;
        };
        self.store()
            .clear(&crate::adapters::effort_store::LearnKey {
                provider: self.provider.clone(),
                scope: (*scope).clone(),
                model: model.to_owned(),
                dialect: self.dialect,
            })
    }

    /// Persist a fact learned after an accepted corrected send, under the
    /// request's own `key`, and build the one notice that announces it.
    /// `catalogue` is the model's fact before the overlay.
    pub fn learn(
        &self,
        key: Option<&crate::adapters::effort_store::LearnKey>,
        catalogue: Option<crate::domain::models::reasoning::ReasoningFact>,
        learned: Learned,
    ) -> crate::domain::models::StreamChunk {
        use crate::adapters::effort_store::LearnedFact;
        use crate::domain::models::reasoning::{Adjustment, ReasoningNotice};
        // An inference from an unattributed rejection stays request-local: only an
        // attributed rule's fact is ever persisted.
        if let Some(key) = key.filter(|_| !learned.inferred) {
            let fact = match learned.learn {
                Learn::Levels {
                    efforts,
                    can_disable,
                } => LearnedFact::Levels {
                    efforts: efforts.iter().collect(),
                    can_disable,
                },
                Learn::ControlUnsupported => LearnedFact::ControlUnsupported,
                Learn::NonReasoning => LearnedFact::NonReasoning,
            };
            self.store()
                .record(key, fact, learned.rule.id(), learned.inferred, catalogue);
        }
        crate::domain::models::StreamChunk::Notice {
            notice: ReasoningNotice {
                requested: Reasoning::Effort(learned.requested),
                effective: learned.effective,
                adjustment: match learned.learn {
                    Learn::Levels { .. } => Adjustment::ProviderListedLevels,
                    Learn::ControlUnsupported => Adjustment::ProviderRejectedEffort,
                    Learn::NonReasoning => Adjustment::NotApplicable,
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: &[&str] = &["reasoning_effort"];
    const RESPONSES: &[&str] = &["reasoning.effort", "reasoning"];

    fn negotiation(
        route: Route,
        fields: &'static [&'static str],
        tier: Effort,
        known: bool,
    ) -> Negotiation {
        Negotiation::new(
            route,
            fields,
            "grok-4-1-fast",
            Reasoning::Effort(tier),
            known,
        )
        .unwrap()
    }

    // ── fixtures: labelled by evidence tier (evidence 09 §2). `reported` bodies
    // come from public issue reports and are message-shaped reconstructions where
    // the report gave the message only; `synthetic` ones are ours and are never
    // attributed to a vendor.

    /// O1 [reported; message only; envelope reconstructed].
    fn o1(rejected: &str) -> String {
        serde_json::json!({"error": {"message": format!(
            "Unsupported value: 'reasoning_effort' does not support '{rejected}' with this model. Supported values are: 'none', 'low', 'medium', 'high', and 'xhigh'."
        ), "type": "invalid_request_error", "param": "reasoning_effort", "code": "unsupported_value"}})
        .to_string()
    }
    /// O3 [reported; message only; envelope reconstructed].
    const O3: &str = r#"{"error":{"message":"Unsupported parameter: 'reasoning.effort' is not supported with this model.","type":"invalid_request_error","param":"reasoning.effort","code":"unsupported_parameter"}}"#;
    /// X1 [reported; literal body].
    const X1: &str = r#"{"code":"Client specified an invalid argument","error":"Model grok-4-1-fast does not support parameter reasoningEffort."}"#;
    /// Q1 inner error [reported; the gateway wrapper is not parsed].
    const Q1: &str = r#"{"error":{"message":"Unrecognized request argument supplied: reasoning_effort","type":"invalid_request_error","code":"unrecognized_parameter"}}"#;

    #[test]
    fn story22_1b_o1_lists_the_supported_values_and_clamps_to_the_nearest() {
        let mut n = negotiation(Route::OpenAiChat, CHAT, Effort::Minimal, false);
        let next = n.on_rejection(400, &o1("minimal"), true).unwrap();
        // `minimal` is below every listed tier: the lowest listed tier above it.
        assert_eq!(next, Reasoning::Effort(Effort::Low));
        let learned = n.accepted().unwrap();
        assert_eq!(learned.rule, Rule::OpenAiChatSupportedValues);
        assert_eq!(
            learned.learn,
            Learn::Levels {
                efforts: EffortSet::of([Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh]),
                can_disable: true
            }
        );
        assert!(!learned.inferred);
        assert!(n.accepted().is_none(), "a fact is announced once");
    }

    #[test]
    fn story22_1b_o1_only_matches_the_value_that_was_sent() {
        // The body rejects `max`, but the request carried `high`: not this request's rejection.
        let mut n = negotiation(Route::OpenAiChat, CHAT, Effort::High, true);
        assert_eq!(n.on_rejection(400, &o1("max"), true), None);
        // A vocabulary with a non-effort word is not an effort list.
        let body = serde_json::json!({"error": {"message":
            "Unsupported value: 'reasoning_effort' does not support 'high' with this model. Supported values are: 'auto', 'required'.",
            "param": "reasoning_effort"}})
        .to_string();
        let mut n = negotiation(Route::OpenAiChat, CHAT, Effort::High, true);
        assert_eq!(
            n.on_rejection(400, &body, true).map(|r| r.as_str()),
            Some("default"),
            "falls to the attributed fallback"
        );
        assert_eq!(n.accepted().unwrap().rule, Rule::AttributedField);
    }

    #[test]
    fn story22_1b_o3_x1_q1_each_match_their_own_route_only() {
        let drop = Some(Reasoning::ModelDefault);
        let mut n = negotiation(Route::OpenAiResponses, RESPONSES, Effort::High, true);
        assert_eq!(n.on_rejection(400, O3, true), drop);
        assert_eq!(n.accepted().unwrap().rule, Rule::OpenAiResponsesControl);
        let mut n = negotiation(Route::XaiResponses, RESPONSES, Effort::High, true);
        assert_eq!(n.on_rejection(400, X1, true), drop);
        assert_eq!(n.accepted().unwrap().rule, Rule::XaiControl);
        let mut n = negotiation(Route::GroqChat, CHAT, Effort::High, true);
        assert_eq!(n.on_rejection(400, Q1, true), drop);
        assert_eq!(n.accepted().unwrap().rule, Rule::GroqControl);
        // The xAI shape on another route, or naming another model, is only an
        // unattributed 400: a known model does not negotiate.
        let mut n = negotiation(Route::Other, RESPONSES, Effort::High, true);
        assert_eq!(n.on_rejection(400, X1, true), None);
        let mut n = Negotiation::new(
            Route::XaiResponses,
            RESPONSES,
            "grok-4.5",
            Reasoning::Effort(Effort::High),
            true,
        )
        .unwrap();
        assert_eq!(n.on_rejection(400, X1, true), None);
        // Q1 names the field bare, in its message: no attribution on a route
        // without the Groq matcher; only an unknown model falls to the differential.
        let mut n = negotiation(Route::Other, CHAT, Effort::High, true);
        assert_eq!(n.on_rejection(400, Q1, true), None);
        let mut n = negotiation(Route::Other, CHAT, Effort::High, false);
        assert_eq!(n.on_rejection(400, Q1, true), drop);
        assert_eq!(n.accepted().unwrap().rule, Rule::Differential);
    }

    #[test]
    fn story22_1b_never_match_classes_leave_everything_untouched() {
        let envelopes = [
            // Not 400/422: auth, forbidden, rate, overload, server.
            (
                401,
                r#"{"error":{"message":"Incorrect API key provided: reasoning_effort"}}"#,
            ),
            (
                403,
                r#"{"error":{"message":"forbidden 'reasoning_effort'"}}"#,
            ),
            (
                429,
                r#"{"error":{"message":"Rate limit exceeded","code":"rate_limit_exceeded"}}"#,
            ),
            (500, r#"{"error":{"message":"boom"}}"#),
            (
                529,
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            ),
            // 400 but another class.
            (
                400,
                r#"{"error":{"message":"This model's maximum context length is 128000 tokens.","code":"context_length_exceeded"}}"#,
            ),
            (
                400,
                r#"{"error":{"message":"You exceeded your current quota","type":"insufficient_quota"}}"#,
            ),
            (
                400,
                r#"{"error":{"message":"messages.1.content.0: Invalid `signature` in `thinking` block."}}"#,
            ),
            (
                400,
                r#"{"error":{"message":"Your request was rejected as a result of our safety system.","code":"content_policy_violation"}}"#,
            ),
            // 400 naming a different field (negative fixtures; synthetic).
            (
                400,
                r#"{"error":{"message":"Unsupported value: 'none' is not supported. Supported values are: 'auto', 'required'.","param":"tool_choice","type":"invalid_request_error"}}"#,
            ),
            (
                400,
                r#"{"error":{"message":"bad summary","param":"reasoning.summary"}}"#,
            ),
            (400, "not json at all"),
        ];
        for known in [false, true] {
            for (status, body) in envelopes {
                let mut n = negotiation(Route::OpenAiChat, CHAT, Effort::High, known);
                // Unattributed non-class text may still be differential for an unknown
                // model; every class above must not be.
                let got = n.on_rejection(status, body, true);
                if body == "not json at all" && !known && status == 400 {
                    assert_eq!(
                        got,
                        Some(Reasoning::ModelDefault),
                        "differential on opaque 400"
                    );
                    continue;
                }
                assert_eq!(got, None, "{status} {body}");
                assert!(n.accepted().is_none());
            }
        }
    }

    #[test]
    fn story22_1b_the_differential_fallback_needs_an_unknown_model() {
        let body = r#"{"error":{"message":"Invalid request"}}"#;
        let mut known = negotiation(Route::Other, CHAT, Effort::High, true);
        assert_eq!(
            known.on_rejection(400, body, true),
            None,
            "a known model is never guessed at"
        );
        let mut unknown = negotiation(Route::Other, CHAT, Effort::High, false);
        assert_eq!(
            unknown.on_rejection(400, body, true),
            Some(Reasoning::ModelDefault)
        );
        let learned = unknown.accepted().unwrap();
        assert_eq!((learned.rule, learned.inferred), (Rule::Differential, true));
        // 422 counts as a rejection too.
        let mut unknown = negotiation(Route::Other, CHAT, Effort::High, false);
        assert!(unknown.on_rejection(422, body, true).is_some());
    }

    #[test]
    fn story22_1b_the_budget_is_two_corrections_and_never_the_same_decision_twice() {
        let mut n = negotiation(Route::OpenAiChat, CHAT, Effort::Max, false);
        // 1st: O1 lists none..xhigh → xhigh is the highest below `max`.
        assert_eq!(
            n.on_rejection(400, &o1("max"), true),
            Some(Reasoning::Effort(Effort::Xhigh))
        );
        // 2nd: the corrected send is rejected too (xhigh unsupported on this model).
        let narrower = serde_json::json!({"error": {"message":
            "Unsupported value: 'reasoning_effort' does not support 'xhigh' with this model. Supported values are: 'low', 'medium', and 'high'.",
            "param": "reasoning_effort"}})
        .to_string();
        let second = n.on_rejection(400, &narrower, true);
        assert_eq!(second, Some(Reasoning::Effort(Effort::High)));
        // 3rd: the budget is spent.
        assert_eq!(n.on_rejection(400, &o1("high"), true), None);
        // And a repeat of an earlier decision is refused even inside the budget.
        let mut n = negotiation(Route::Other, CHAT, Effort::High, false);
        assert_eq!(
            n.on_rejection(400, "{}", true),
            Some(Reasoning::ModelDefault)
        );
        assert_eq!(
            n.on_rejection(400, "{}", true),
            None,
            "default was already sent"
        );
    }

    #[test]
    fn story22_1b_default_and_off_are_never_negotiated() {
        for sent in [Reasoning::ModelDefault, Reasoning::Off] {
            assert!(Negotiation::new(Route::OpenAiChat, CHAT, "m", sent, false).is_none());
        }
    }

    #[test]
    fn story22_1b_the_inspected_body_is_bounded_and_char_safe() {
        let mut body = String::from("{\"error\":{\"message\":\"");
        body.push_str(&"é".repeat(MAX_INSPECTED_BYTES));
        body.push_str("'reasoning_effort'\"}}");
        let mut n = negotiation(Route::Other, CHAT, Effort::High, true);
        // The cut falls inside the message: not valid JSON, no attribution, no panic.
        assert_eq!(n.on_rejection(400, &body, true), None);
        assert!(bounded(&body).len() <= MAX_INSPECTED_BYTES);
    }

    #[test]
    fn story22_1b_outputs_carry_no_provider_text() {
        // `Learned` and `Rule` are enums and numbers; their Debug form is fixed.
        let mut n = negotiation(Route::OpenAiResponses, RESPONSES, Effort::High, true);
        n.on_rejection(400, O3, true).unwrap();
        let shown = format!("{:?}", n.accepted().unwrap());
        assert!(!shown.contains("not supported with this model"), "{shown}");
    }

    // ── security-pass pins ──────────────────────────────────────────────────

    fn descriptor(id: &str) -> crate::domain::models::ModelDescriptor {
        crate::domain::models::ModelDescriptor {
            model_id: id.into(),
            display_name: id.into(),
            provider_id: "p".into(),
            context_window: 1,
            capabilities: Default::default(),
            pricing_tier: None,
            stale: false,
            wire_model_id: None,
            reasoning: None,
        }
    }

    fn learned(tier: Effort) -> Learned {
        Learned {
            rule: Rule::AttributedField,
            learn: Learn::ControlUnsupported,
            requested: tier,
            effective: Reasoning::ModelDefault,
            inferred: false,
        }
    }

    #[test]
    fn story22_1b_the_overlay_is_inert_without_an_effort_in_use_or_an_explicit_scope() {
        use crate::adapters::effort_store::LearnedStore;
        let store = std::sync::Arc::new(LearnedStore::open(None));
        let learning = Learning::with_store(store.clone(), "p", "chat", Route::Other, CHAT);
        let key = crate::adapters::effort_store::LearnKey {
            provider: "p".into(),
            scope: "s".into(),
            model: "m".into(),
            dialect: "chat",
        };
        store.record(
            &key,
            crate::adapters::effort_store::LearnedFact::ControlUnsupported,
            "x",
            false,
            None,
        );
        learning
            .scope
            .store(Some(std::sync::Arc::new("s".to_owned())));
        // Effort unset: the listing is untouched and the store is not consulted.
        let mut models = vec![descriptor("m")];
        learning.overlay_if(false, &mut models);
        assert_eq!(models[0].reasoning, None);
        // In use: the fact overlays.
        learning.overlay_if(true, &mut models);
        assert_eq!(
            models[0].reasoning.map(|f| f.source),
            Some(crate::domain::models::reasoning::CapabilitySource::Learned)
        );
        // No explicitly resolved scope: nothing, even with an effort in use.
        let bare = Learning::with_store(store, "p", "chat", Route::Other, CHAT);
        let mut models = vec![descriptor("m")];
        bare.overlay_if(true, &mut models);
        assert_eq!(models[0].reasoning, None);
    }

    #[test]
    fn story22_1b_a_request_learns_under_its_own_key_whatever_another_request_noted() {
        use crate::adapters::effort_store::LearnedStore;
        use crate::domain::models::SecretString;
        let store = std::sync::Arc::new(LearnedStore::open(None));
        let learning = Learning::with_store(store.clone(), "p", "chat", Route::Other, CHAT);
        learning.note_key("https://a", &SecretString::new("key-a".into()));
        let mine = learning.request_key(
            "https://a",
            &crate::infrastructure::key_resolver::Resolved {
                source: crate::domain::models::AuthSource::Runtime,
                auth: crate::domain::models::ResolvedAuth::ApiKey(SecretString::new(
                    "key-a".into(),
                )),
                row: None,
                identity: None,
            },
            "m",
        );
        // Another request (another credential) notes its own scope meanwhile.
        learning.note_key("https://b", &SecretString::new("key-b".into()));
        let _ = learning.learn(Some(&mine), None, learned(Effort::High));
        assert!(
            store.lookup_at(&mine, None, 5).is_some(),
            "stored under the request's key"
        );
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn story22_1b_the_never_match_veto_precedes_every_route_correction() {
        // A body that satisfies the OpenAI Chat matcher but is a billing/quota class.
        let body = serde_json::json!({"error": {"message":
            "Unsupported value: 'reasoning_effort' does not support 'minimal' with this model. Supported values are: 'low', 'high'. Check your billing quota.",
            "param": "reasoning_effort", "type": "insufficient_quota"}})
        .to_string();
        let mut n = negotiation(Route::OpenAiChat, CHAT, Effort::Minimal, false);
        assert_eq!(n.on_rejection(400, &body, true), None);
        // Same for the xAI shape wrapped in a policy message.
        let body = r#"{"code":"x","error":"Model grok-4-1-fast does not support parameter reasoningEffort. Content policy."}"#;
        let mut n = negotiation(Route::XaiResponses, RESPONSES, Effort::High, true);
        assert_eq!(n.on_rejection(400, body, true), None);
    }

    #[test]
    fn story22_1b_an_incomplete_body_is_never_evidence() {
        let mut n = negotiation(Route::OpenAiChat, CHAT, Effort::Minimal, false);
        assert_eq!(n.on_rejection(400, &o1("minimal"), false), None);
        assert!(n.accepted().is_none());
    }

    #[test]
    fn story22_1b_one_budget_covers_every_physical_send_and_the_deadline() {
        let mut n = negotiation(Route::Other, CHAT, Effort::High, false);
        let budget = n.budget();
        // Transport retries and alternates spend the same allowance as corrections.
        for _ in 0..MAX_PHYSICAL_SENDS {
            assert!(budget.charge());
        }
        assert!(!budget.charge(), "the ninth physical send is refused");
        assert_eq!(
            n.on_rejection(400, "{}", true),
            None,
            "and no correction follows an exhausted budget"
        );
        // An elapsed deadline refuses both.
        let expired = crate::adapters::provider::http_retry::SendBudget::new(Instant::now(), 8);
        assert!(!expired.charge());
    }

    // ── Story 22.4: Gemini and Ollama matchers ─────────────────────────────
    // Fixtures carry their evidence tier (evidence 09 §2): G1 [reported;
    // application-wrapped], G2 [reported; literal JSON], L1 [server-source
    // construction; the body is built from the Go format, not captured]; the
    // CCA attribution body is [synthetic] — no Cloud Code Assist rejection has
    // been captured.

    /// G2 [reported; literal JSON; Vertex].
    const G2: &str = r#"{"error":{"code":400,"message":"Thinking budget is not supported for this model. Use thinking level instead. See https://ai.google.dev/gemini-api/docs/thinking for details.","status":"INVALID_ARGUMENT"}}"#;
    /// G1 [reported; the application wrapper around a provider SSE frame].
    fn g1() -> String {
        serde_json::json!({"error": {
            "message": "data: {\"error\": {\"message\": \"Unable to submit request because thinking_budget and thinking_level are not supported together.. Learn more: https://cloud.google.com/vertex-ai/generative-ai/docs/model-reference/gemini\", \"type\": \"api_error\", \"code\": 400}}\n\n",
            "code": 400, "status": "Bad Request"}, "status": 400,
            "modelId": "gemini-3-pro-preview", "providerId": "gemini"})
        .to_string()
    }
    /// L1 [server-source construction].
    fn l1(model: &str) -> String {
        serde_json::json!({"error": format!("\"{model}\" does not support thinking")}).to_string()
    }
    /// [synthetic] An attributed Google-style rejection naming a thinking field.
    const GEMINI_FIELD: &str = r#"{"error":{"code":400,"message":"Unknown name 'thinkingLevel' at 'request.generation_config.thinking_config': Cannot find field.","status":"INVALID_ARGUMENT"}}"#;
    const GEMINI: &[&str] = &["thinkingConfig", "thinkingLevel", "thinkingBudget"];
    const OLLAMA: &[&str] = &["think"];

    fn named(
        route: Route,
        fields: &'static [&'static str],
        model: &str,
        known: bool,
    ) -> Negotiation {
        Negotiation::new(route, fields, model, Reasoning::Effort(Effort::High), known).unwrap()
    }

    #[test]
    fn story22_4_g2_moves_a_native_gemini_request_to_the_level_with_the_effort_unchanged() {
        let mut n = named(Route::GeminiNative, GEMINI, "gemini-3-pro-preview", true);
        assert_eq!(
            n.on_rejection(400, G2, true),
            Some(Reasoning::Effort(Effort::High)),
            "the effort stays; the control changes"
        );
        assert_eq!(n.mechanism(), Some(Mechanism::Level));
        assert!(
            n.accepted().is_none(),
            "a mechanism names no capability: nothing is learned"
        );
        // One mechanism correction per request: the same rejection again is final.
        assert_eq!(n.on_rejection(400, G2, true), None);
    }

    #[test]
    fn story22_4_g1_keeps_the_control_the_models_own_profile_takes() {
        let mut n = named(Route::GeminiNative, GEMINI, "gemini-3-pro-preview", true)
            .with_model_mechanism(Mechanism::Level);
        assert_eq!(
            n.on_rejection(400, &g1(), true),
            Some(Reasoning::Effort(Effort::High))
        );
        assert_eq!(n.mechanism(), Some(Mechanism::Level));
        let mut n = named(Route::GeminiNative, GEMINI, "gemini-2.5-pro", true)
            .with_model_mechanism(Mechanism::Budget);
        assert!(n.on_rejection(400, &g1(), true).is_some());
        assert_eq!(n.mechanism(), Some(Mechanism::Budget));
        // Without the profile's own control there is nothing to keep: no correction.
        let mut n = named(Route::GeminiNative, GEMINI, "gemini-3-pro-preview", true);
        assert_eq!(n.on_rejection(400, &g1(), true), None);
        // A wrapper that is not a provider frame is not G1.
        let other = serde_json::json!({"error": {"message":
            "data: {\"error\": {\"message\": \"something else entirely\"}}"}})
        .to_string();
        let mut n = named(Route::GeminiNative, GEMINI, "gemini-3-pro-preview", true)
            .with_model_mechanism(Mechanism::Level);
        assert_eq!(n.on_rejection(400, &other, true), None);
    }

    #[test]
    fn story22_4_g1_and_g2_never_apply_to_cloud_code_assist_or_other_routes() {
        for route in [Route::GeminiCca, Route::Other, Route::OpenAiChat] {
            for body in [G2.to_owned(), g1()] {
                // A known model is never guessed at.
                let mut n = named(route, GEMINI, "gemini-3-pro-preview", true)
                    .with_model_mechanism(Mechanism::Level);
                assert_eq!(n.on_rejection(400, &body, true), None, "{route:?}");
                assert_eq!(n.mechanism(), None);
                // An unknown one falls to the differential fallback: drop the control.
                let mut n = named(route, GEMINI, "gemini-3-pro-preview", false)
                    .with_model_mechanism(Mechanism::Level);
                assert_eq!(
                    n.on_rejection(400, &body, true),
                    Some(Reasoning::ModelDefault)
                );
                assert_eq!(n.accepted().unwrap().rule, Rule::Differential);
                assert_eq!(n.mechanism(), None);
            }
        }
    }

    #[test]
    fn story22_4_cloud_code_assist_uses_the_attributed_fallback_for_a_named_thinking_field() {
        let mut n = named(Route::GeminiCca, GEMINI, "gemini-3-flash-preview", true);
        assert_eq!(
            n.on_rejection(400, GEMINI_FIELD, true),
            Some(Reasoning::ModelDefault)
        );
        let learned = n.accepted().unwrap();
        assert_eq!(
            (learned.rule, learned.learn),
            (Rule::AttributedField, Learn::ControlUnsupported)
        );
        // A budget or level rejection that names no thinking field on a known row is not ours.
        let mut n = named(Route::GeminiCca, GEMINI, "gemini-3-flash-preview", true);
        assert_eq!(n.on_rejection(400, r#"{"error":{"code":400,"message":"Invalid JSON payload","status":"INVALID_ARGUMENT"}}"#, true), None);
    }

    #[test]
    fn story22_4_l1_matches_only_the_exact_text_for_the_exact_model() {
        let mut n = named(Route::OllamaChat, OLLAMA, "gpt-oss:20b", true);
        assert_eq!(
            n.on_rejection(400, &l1("gpt-oss:20b"), true),
            Some(Reasoning::ModelDefault)
        );
        let learned = n.accepted().unwrap();
        assert_eq!(
            (learned.rule, learned.learn),
            (Rule::OllamaNoThinking, Learn::NonReasoning)
        );
        assert!(
            !learned.inferred,
            "L1 is attributed by the server's own text"
        );
        // Another model's text, a longer message, or the shape on another route is no L1.
        let mut n = named(Route::OllamaChat, OLLAMA, "gpt-oss:20b", true);
        assert_eq!(n.on_rejection(400, &l1("llama3"), true), None);
        let longer =
            serde_json::json!({"error": "\"gpt-oss:20b\" does not support thinking, retry later"})
                .to_string();
        assert_eq!(n.on_rejection(400, &longer, true), None);
        let mut n = named(Route::Other, OLLAMA, "gpt-oss:20b", true);
        assert_eq!(n.on_rejection(400, &l1("gpt-oss:20b"), true), None);
        // The object envelope is not Ollama's.
        let mut n = named(Route::OllamaChat, OLLAMA, "gpt-oss:20b", true);
        let enveloped =
            serde_json::json!({"error": {"message": "\"gpt-oss:20b\" does not support thinking"}})
                .to_string();
        assert_eq!(n.on_rejection(400, &enveloped, true), None);
    }

    #[test]
    fn story22_4_l1_fails_closed_for_a_model_id_go_would_escape() {
        // A model id with a quote or control character would be escaped by `%q`; the
        // matcher does not re-implement the escaping, so it never matches such an id.
        for model in ["we\"ird", "a\\b", "new\nline", "ünï", ""] {
            let body =
                serde_json::json!({"error": format!("\"{model}\" does not support thinking")})
                    .to_string();
            let mut n = named(Route::OllamaChat, OLLAMA, model, true);
            assert_eq!(n.on_rejection(400, &body, true), None, "{model:?}");
        }
    }

    #[test]
    fn story22_4_the_learned_non_reasoning_notice_says_so_in_fixed_words() {
        use crate::adapters::effort_store::LearnedStore;
        let store = std::sync::Arc::new(LearnedStore::open(None));
        let learning =
            Learning::with_store(store.clone(), "ollama", "chat", Route::OllamaChat, OLLAMA);
        let key = crate::adapters::effort_store::LearnKey {
            provider: "ollama".into(),
            scope: "s".into(),
            model: "m".into(),
            dialect: "chat",
        };
        let notice = learning.learn(
            Some(&key),
            None,
            Learned {
                rule: Rule::OllamaNoThinking,
                learn: Learn::NonReasoning,
                requested: Effort::High,
                effective: Reasoning::ModelDefault,
                inferred: false,
            },
        );
        let crate::domain::models::StreamChunk::Notice { notice } = notice else {
            panic!("a notice")
        };
        assert_eq!(
            notice.adjustment,
            crate::domain::models::reasoning::Adjustment::NotApplicable
        );
        assert_eq!(
            store.lookup_at(&key, None, 5).map(|f| f.capability),
            Some(ReasoningCapability::NonReasoning)
        );
    }

    #[test]
    fn story22_4_l1_needs_http_400_and_the_error_to_be_the_only_member() {
        let mut n = named(Route::OllamaChat, OLLAMA, "gpt-oss:20b", true);
        assert_eq!(
            n.on_rejection(422, &l1("gpt-oss:20b"), true),
            None,
            "422 is no L1"
        );
        let extra =
            serde_json::json!({"error": "\"gpt-oss:20b\" does not support thinking", "hint": 1})
                .to_string();
        let mut n = named(Route::OllamaChat, OLLAMA, "gpt-oss:20b", true);
        assert_eq!(
            n.on_rejection(400, &extra, true),
            None,
            "another member is no L1"
        );
        let mut n = named(Route::OllamaChat, OLLAMA, "gpt-oss:20b", true);
        assert!(n.on_rejection(400, &l1("gpt-oss:20b"), true).is_some());
    }

    #[test]
    fn story22_4_an_inferred_fact_is_never_persisted_but_still_announced() {
        use crate::adapters::effort_store::{LearnKey, LearnedStore};
        let store = std::sync::Arc::new(LearnedStore::open(None));
        let learning = Learning::with_store(store.clone(), "p", "chat", Route::Other, CHAT);
        let key = LearnKey {
            provider: "p".into(),
            scope: "s".into(),
            model: "m".into(),
            dialect: "chat",
        };
        let inferred = Learned {
            rule: Rule::Differential,
            learn: Learn::ControlUnsupported,
            requested: Effort::High,
            effective: Reasoning::ModelDefault,
            inferred: true,
        };
        let notice = learning.learn(Some(&key), None, inferred);
        assert!(matches!(
            notice,
            crate::domain::models::StreamChunk::Notice { .. }
        ));
        assert!(store.is_empty(), "request-local");
        // An attributed rule's fact is persisted.
        let attributed = Learned {
            rule: Rule::AttributedField,
            inferred: false,
            ..inferred
        };
        learning.learn(Some(&key), None, attributed);
        assert_eq!(store.len(), 1);
    }

    #[test]
    fn story22_4_forgetting_needs_a_noted_scope_and_clears_only_that_models_fact() {
        use crate::adapters::effort_store::{LearnKey, LearnedFact, LearnedStore};
        use crate::domain::models::SecretString;
        let store = std::sync::Arc::new(LearnedStore::open(None));
        let learning = Learning::with_store(store.clone(), "p", "chat", Route::Other, CHAT);
        assert!(!learning.forget("m"), "no scope noted, nothing to forget");
        learning.note_key("https://a", &SecretString::new("k".into()));
        let key = |model: &str| LearnKey {
            provider: "p".into(),
            scope: learning.scope.load_full().map(|s| (*s).clone()).unwrap(),
            model: model.into(),
            dialect: "chat",
        };
        store.record(&key("m"), LearnedFact::ControlUnsupported, "x", false, None);
        store.record(
            &key("other"),
            LearnedFact::ControlUnsupported,
            "x",
            false,
            None,
        );
        assert!(learning.forget("m"));
        assert!(!learning.forget("m"));
        assert_eq!(store.len(), 1, "the other model's fact stays");
    }
}
