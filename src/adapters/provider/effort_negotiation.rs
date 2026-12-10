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
/// One logical deadline for the whole negotiation, measured from the first rejection.
pub const NEGOTIATION_DEADLINE: Duration = Duration::from_secs(30);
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
    corrections: u8,
    deadline: Option<Instant>,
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
            corrections: 0,
            deadline: None,
            pending: None,
        })
    }

    /// The effort to resend after a rejection, or `None` when the rejection is
    /// not one this module may correct (the caller then surfaces the original
    /// error unchanged). Counts as one correction when it answers.
    pub fn on_rejection(&mut self, status: u16, body: &str) -> Option<Reasoning> {
        if self.corrections >= MAX_CORRECTIONS {
            return None;
        }
        let now = Instant::now();
        let deadline = *self.deadline.get_or_insert(now + NEGOTIATION_DEADLINE);
        if now > deadline {
            return None;
        }
        // Only an unambiguous pre-output request rejection is eligible.
        if !matches!(status, 400 | 422) {
            return None;
        }
        let inspected = bounded(body);
        let parsed = parse(inspected);
        let current = *self.sent.last()?;
        let Reasoning::Effort(current_tier) = current else {
            return None;
        };
        let (rule, learn, next) = self.decide(&parsed, inspected, current_tier)?;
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
    ) -> Option<(Rule, Learn, Reasoning)> {
        // 1. Route matchers (evidence-backed shapes only).
        if let Some(found) = self.route_matcher(parsed, current) {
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

    fn route_matcher(&self, parsed: &Parsed, current: Effort) -> Option<(Rule, Learn, Reasoning)> {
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
            Route::Other => None,
        }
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
    /// `error` was a bare string at the top level (xAI).
    top_level_string_error: bool,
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
            ..Parsed::default()
        },
        Some(error @ Value::Object(_)) => Parsed {
            message: str_of(error, "message"),
            param: str_of(error, "param"),
            code: str_of(error, "code"),
            kind: str_of(error, "type"),
            top_level_string_error: false,
        },
        _ => Parsed {
            message: str_of(&value, "message"),
            param: str_of(&value, "param"),
            code: str_of(&value, "code"),
            kind: str_of(&value, "type"),
            top_level_string_error: false,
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

/// One adapter's link to the learned store: where it learns, which dialect and
/// route it speaks, and the endpoint-and-credential scope of its last request.
pub struct Learning {
    store: std::sync::Arc<crate::adapters::effort_store::LearnedStore>,
    provider: String,
    dialect: &'static str,
    pub route: Route,
    pub fields: &'static [&'static str],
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
        Self::with_store(
            crate::adapters::effort_store::LearnedStore::global(),
            provider,
            dialect,
            route,
            fields,
        )
    }

    pub fn with_store(
        store: std::sync::Arc<crate::adapters::effort_store::LearnedStore>,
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

    fn context(&self, base: &str) -> String {
        format!("effort\0{}\0{}\0{}", self.provider, self.dialect, base)
    }

    /// Note the scope of the credential and endpoint a request uses.
    pub fn note_resolved(
        &self,
        base: &str,
        resolved: &crate::infrastructure::key_resolver::Resolved,
    ) {
        let scope =
            crate::adapters::model_catalog_cache::request_scope(&self.context(base), resolved);
        self.scope.store(Some(std::sync::Arc::new(scope)));
    }

    /// Note the scope of a fixed key and endpoint (known before any request).
    pub fn note_key(&self, base: &str, key: &crate::domain::models::SecretString) {
        let scope = crate::adapters::model_catalog_cache::credential_scope(
            &self.context(base),
            crate::adapters::model_catalog_cache::ScopeCredential::Secret(key),
        );
        self.scope.store(Some(std::sync::Arc::new(scope)));
    }

    fn key(&self, model: &str) -> Option<crate::adapters::effort_store::LearnKey> {
        let scope = self.scope.load_full()?;
        Some(crate::adapters::effort_store::LearnKey {
            provider: self.provider.clone(),
            scope: (*scope).clone(),
            model: model.to_owned(),
            dialect: self.dialect,
        })
    }

    /// Lay the learned facts over a catalogue listing: a learned fact is
    /// preferred to the discovered and bundled ones, and only while the fact it
    /// was learned against is still the catalogue's.
    pub fn overlay(&self, models: &mut [crate::domain::models::ModelDescriptor]) {
        if self.scope.load().is_none() {
            return;
        }
        for model in models {
            if let Some(key) = self.key(&model.model_id)
                && let Some(fact) = self.store.lookup(&key, model.reasoning.as_ref())
            {
                model.reasoning = Some(fact);
            }
        }
    }

    /// Persist a fact learned after an accepted corrected send and build the one
    /// notice that announces it. `catalogue` is the model's fact before this
    /// overlay.
    pub fn learn(
        &self,
        model: &str,
        catalogue: Option<crate::domain::models::reasoning::ReasoningFact>,
        learned: Learned,
    ) -> crate::domain::models::StreamChunk {
        use crate::adapters::effort_store::LearnedFact;
        use crate::domain::models::reasoning::{Adjustment, ReasoningNotice};
        if let Some(key) = self.key(model) {
            let fact = match learned.learn {
                Learn::Levels {
                    efforts,
                    can_disable,
                } => LearnedFact::Levels {
                    efforts: efforts.iter().collect(),
                    can_disable,
                },
                Learn::ControlUnsupported => LearnedFact::ControlUnsupported,
            };
            self.store
                .record(&key, fact, learned.rule.id(), learned.inferred, catalogue);
        }
        crate::domain::models::StreamChunk::Notice {
            notice: ReasoningNotice {
                requested: Reasoning::Effort(learned.requested),
                effective: learned.effective,
                adjustment: match learned.learn {
                    Learn::Levels { .. } => Adjustment::ProviderListedLevels,
                    Learn::ControlUnsupported => Adjustment::ProviderRejectedEffort,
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
        let next = n.on_rejection(400, &o1("minimal")).unwrap();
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
        assert_eq!(n.on_rejection(400, &o1("max")), None);
        // A vocabulary with a non-effort word is not an effort list.
        let body = serde_json::json!({"error": {"message":
            "Unsupported value: 'reasoning_effort' does not support 'high' with this model. Supported values are: 'auto', 'required'.",
            "param": "reasoning_effort"}})
        .to_string();
        let mut n = negotiation(Route::OpenAiChat, CHAT, Effort::High, true);
        assert_eq!(
            n.on_rejection(400, &body).map(|r| r.as_str()),
            Some("default"),
            "falls to the attributed fallback"
        );
        assert_eq!(n.accepted().unwrap().rule, Rule::AttributedField);
    }

    #[test]
    fn story22_1b_o3_x1_q1_each_match_their_own_route_only() {
        let drop = Some(Reasoning::ModelDefault);
        let mut n = negotiation(Route::OpenAiResponses, RESPONSES, Effort::High, true);
        assert_eq!(n.on_rejection(400, O3), drop);
        assert_eq!(n.accepted().unwrap().rule, Rule::OpenAiResponsesControl);
        let mut n = negotiation(Route::XaiResponses, RESPONSES, Effort::High, true);
        assert_eq!(n.on_rejection(400, X1), drop);
        assert_eq!(n.accepted().unwrap().rule, Rule::XaiControl);
        let mut n = negotiation(Route::GroqChat, CHAT, Effort::High, true);
        assert_eq!(n.on_rejection(400, Q1), drop);
        assert_eq!(n.accepted().unwrap().rule, Rule::GroqControl);
        // The xAI shape on another route, or naming another model, is only an
        // unattributed 400: a known model does not negotiate.
        let mut n = negotiation(Route::Other, RESPONSES, Effort::High, true);
        assert_eq!(n.on_rejection(400, X1), None);
        let mut n = Negotiation::new(
            Route::XaiResponses,
            RESPONSES,
            "grok-4.5",
            Reasoning::Effort(Effort::High),
            true,
        )
        .unwrap();
        assert_eq!(n.on_rejection(400, X1), None);
        // Q1 names the field bare, in its message: no attribution on a route
        // without the Groq matcher; only an unknown model falls to the differential.
        let mut n = negotiation(Route::Other, CHAT, Effort::High, true);
        assert_eq!(n.on_rejection(400, Q1), None);
        let mut n = negotiation(Route::Other, CHAT, Effort::High, false);
        assert_eq!(n.on_rejection(400, Q1), drop);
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
                let got = n.on_rejection(status, body);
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
            known.on_rejection(400, body),
            None,
            "a known model is never guessed at"
        );
        let mut unknown = negotiation(Route::Other, CHAT, Effort::High, false);
        assert_eq!(
            unknown.on_rejection(400, body),
            Some(Reasoning::ModelDefault)
        );
        let learned = unknown.accepted().unwrap();
        assert_eq!((learned.rule, learned.inferred), (Rule::Differential, true));
        // 422 counts as a rejection too.
        let mut unknown = negotiation(Route::Other, CHAT, Effort::High, false);
        assert!(unknown.on_rejection(422, body).is_some());
    }

    #[test]
    fn story22_1b_the_budget_is_two_corrections_and_never_the_same_decision_twice() {
        let mut n = negotiation(Route::OpenAiChat, CHAT, Effort::Max, false);
        // 1st: O1 lists none..xhigh → xhigh is the highest below `max`.
        assert_eq!(
            n.on_rejection(400, &o1("max")),
            Some(Reasoning::Effort(Effort::Xhigh))
        );
        // 2nd: the corrected send is rejected too (xhigh unsupported on this model).
        let narrower = serde_json::json!({"error": {"message":
            "Unsupported value: 'reasoning_effort' does not support 'xhigh' with this model. Supported values are: 'low', 'medium', and 'high'.",
            "param": "reasoning_effort"}})
        .to_string();
        let second = n.on_rejection(400, &narrower);
        assert_eq!(second, Some(Reasoning::Effort(Effort::High)));
        // 3rd: the budget is spent.
        assert_eq!(n.on_rejection(400, &o1("high")), None);
        // And a repeat of an earlier decision is refused even inside the budget.
        let mut n = negotiation(Route::Other, CHAT, Effort::High, false);
        assert_eq!(n.on_rejection(400, "{}"), Some(Reasoning::ModelDefault));
        assert_eq!(n.on_rejection(400, "{}"), None, "default was already sent");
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
        assert_eq!(n.on_rejection(400, &body), None);
        assert!(bounded(&body).len() <= MAX_INSPECTED_BYTES);
    }

    #[test]
    fn story22_1b_outputs_carry_no_provider_text() {
        // `Learned` and `Rule` are enums and numbers; their Debug form is fixed.
        let mut n = negotiation(Route::OpenAiResponses, RESPONSES, Effort::High, true);
        n.on_rejection(400, O3).unwrap();
        let shown = format!("{:?}", n.accepted().unwrap());
        assert!(!shown.contains("not supported with this model"), "{shown}");
    }
}
