//! Story 23.6 — provider failover and model per agent role.
//!
//! Two pieces live here and nothing else: the operator-owned route table
//! ([`FailoverConfig`], validated without any I/O) and the pure failure matrix
//! ([`decide`]) that says whether one settled provider attempt may be followed
//! by the next permitted candidate. Resolving candidates to live providers,
//! accounting and notices are infrastructure.
//!
//! A *target* is a provider entry (`[provider.<id>]`) plus a model. A *route* is
//! keyed by its primary target and lists, in order, the other targets allowed to
//! receive the same turn. A *role* maps a resolved agent definition name to the
//! target its requests start on. Nothing is inferred from discovered models.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::domain::errors::ProviderError;
use crate::domain::models::config::ProviderConfig;

/// A finite route: at most this many alternatives follow the primary.
pub const MAX_ALTERNATIVES: usize = 8;

/// Fixed lead of every body-free switch notice.
pub const SWITCH_NOTICE_PREFIX: &str = "Provider switch";

/// Fixed lead of every body-free failover stop notice.
pub const STOP_NOTICE_PREFIX: &str = "Provider failover stopped";
/// The only text a routed call's in-stream provider failure is allowed to show:
/// provider bodies and URLs never reach events, spools or tool results.
pub const SAFE_STREAM_ERROR: &str = "The provider stream failed (details withheld).";

/// Fixed lead of the notice of a route refused before any request.
pub const REFUSAL_NOTICE_PREFIX: &str = "Provider failover refused";

/// One provider entry and one model on it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelTarget {
    /// The `[provider.<id>]` table name.
    pub provider: String,
    pub model: String,
}

impl ModelTarget {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
        }
    }
}

impl fmt::Display for ModelTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

/// The ordered alternatives of one primary target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailoverRouteConfig {
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub alternatives: Vec<ModelTarget>,
}

/// `[failover]`: read only from operator-owned layers (see `ConfigSnapshot::load`).
///
/// ```toml
/// [failover.roles]
/// search = { provider = "cheap", model = "small-1" }
///
/// [[failover.routes]]
/// provider = "primary"
/// model = "large-1"
/// alternatives = [
///     { provider = "backup", model = "large-2" },
///     { provider = "primary", model = "medium-1" },
/// ]
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailoverConfig {
    /// Resolved agent definition name → the target its requests start on.
    #[serde(default)]
    pub roles: BTreeMap<String, ModelTarget>,
    #[serde(default)]
    pub routes: Vec<FailoverRouteConfig>,
}

impl FailoverConfig {
    pub fn is_empty(&self) -> bool {
        self.roles.is_empty() && self.routes.is_empty()
    }

    /// The route whose primary is exactly `(provider, model)`.
    pub fn route_for(&self, provider: &str, model: &str) -> Option<&FailoverRouteConfig> {
        self.routes
            .iter()
            .find(|route| route.provider == provider && route.model == model)
    }

    /// The target a resolved definition name is mapped to, if any.
    pub fn role_target(&self, role: &str) -> Option<&ModelTarget> {
        self.roles.get(role)
    }

    /// The precedence matrix of AC4: an explicit model on the resolved definition
    /// wins (on the active provider), then the role mapping for the definition's
    /// own name, then the tier/default model on the active provider. The flag is
    /// true when the role mapping decided.
    pub fn select_target(
        &self,
        definition: &str,
        explicit_model: Option<&str>,
        active_provider: &str,
        tier_model: &str,
    ) -> (ModelTarget, bool) {
        match (explicit_model, self.role_target(definition)) {
            (Some(explicit), _) => (ModelTarget::new(active_provider, explicit), false),
            (None, Some(role)) => (role.clone(), true),
            (None, None) => (ModelTarget::new(active_provider, tier_model), false),
        }
    }

    /// `primary` followed by the alternatives of the route keyed by it; just
    /// `primary` when it has no route of its own (an explicit model stays pinned).
    pub fn chain_for(&self, primary: &ModelTarget) -> Vec<ModelTarget> {
        let mut chain = vec![primary.clone()];
        if let Some(route) = self.route_for(&primary.provider, &primary.model) {
            chain.extend(route.alternatives.iter().cloned());
        }
        chain
    }

    /// Every provider entry id this table names.
    pub fn provider_ids(&self) -> BTreeSet<&str> {
        let mut ids = BTreeSet::new();
        for target in self.roles.values() {
            ids.insert(target.provider.as_str());
        }
        for route in &self.routes {
            ids.insert(route.provider.as_str());
            for alternative in &route.alternatives {
                ids.insert(alternative.provider.as_str());
            }
        }
        ids
    }

    /// Ill-formed tables fail here, before any request: empty or padded names,
    /// unknown or disabled provider entries, duplicate or self pairs, an
    /// unbounded alternative list. Touches no network and no credential.
    pub fn validate(&self, providers: &BTreeMap<String, ProviderConfig>) -> Result<(), String> {
        let check = |what: &str, provider: &str, model: &str| -> Result<(), String> {
            for (field, value) in [("provider", provider), ("model", model)] {
                if value.is_empty() || value.trim() != value || value.chars().any(char::is_control)
                {
                    return Err(format!(
                        "[failover] {what}: `{field}` must be a non-empty name without \
                         surrounding whitespace or control characters"
                    ));
                }
            }
            match providers.get(provider) {
                None => Err(format!(
                    "[failover] {what}: unknown provider entry '{provider}' \
                     (define [provider.{provider}] first)"
                )),
                Some(entry) if !entry.enabled => Err(format!(
                    "[failover] {what}: provider entry '{provider}' is disabled"
                )),
                Some(_) => Ok(()),
            }
        };
        for (role, target) in &self.roles {
            if role.is_empty() || role.trim() != role || role.chars().any(char::is_control) {
                return Err(
                    "[failover.roles]: a role name must be a non-empty definition name".to_owned(),
                );
            }
            check(&format!("role '{role}'"), &target.provider, &target.model)?;
        }
        let mut primaries = BTreeSet::new();
        for route in &self.routes {
            let primary = ModelTarget::new(&route.provider, &route.model);
            let what = format!("route {primary}");
            check(&what, &route.provider, &route.model)?;
            if !primaries.insert(primary.clone()) {
                return Err(format!("[failover] {what}: defined more than once"));
            }
            if route.alternatives.len() > MAX_ALTERNATIVES {
                return Err(format!(
                    "[failover] {what}: at most {MAX_ALTERNATIVES} alternatives are allowed"
                ));
            }
            let mut seen = BTreeSet::new();
            seen.insert(primary);
            for alternative in &route.alternatives {
                check(&what, &alternative.provider, &alternative.model)?;
                if !seen.insert(alternative.clone()) {
                    return Err(format!(
                        "[failover] {what}: {alternative} is the primary or listed twice"
                    ));
                }
            }
        }
        Ok(())
    }
}

/// The targets one delegated child's requests are pinned to, primary first
/// (Story 23.6 AC4). Pure data: the runner resolves each target to its own live
/// provider handle at launch, so no credential or origin travels in a spec.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildRoute {
    /// The resolved definition name (never a prompt, label or requested name).
    pub role: String,
    /// The conversation whose run this child's attempts are accounted to.
    pub session_id: String,
    pub targets: Vec<ModelTarget>,
}

/// Why a settled attempt may be followed by another candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchReason {
    /// A typed rate limit that carries the server's retry hint.
    TemporaryRateLimit,
    /// A 500, 502, 503 or 504 final answer.
    ServiceUnavailable,
    /// The connection was never established, so no request left this host.
    ConnectFailure,
}

impl SwitchReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::TemporaryRateLimit => "temporary rate limit",
            Self::ServiceUnavailable => "service unavailable",
            Self::ConnectFailure => "connection could not be established",
        }
    }
}

/// The typed failure matrix. Everything not named here (401/403, exhausted
/// quota, a 429 without a retry hint, content policy, bad request, an ambiguous
/// or post-send timeout, cancellation, an unclassified error) is terminal.
pub fn switch_reason(error: &ProviderError) -> Option<SwitchReason> {
    match error {
        ProviderError::TemporaryThrottle { .. } => Some(SwitchReason::TemporaryRateLimit),
        ProviderError::ServerError { status, .. } if matches!(*status, 500 | 502 | 503 | 504) => {
            Some(SwitchReason::ServiceUnavailable)
        }
        ProviderError::ConnectFailed(_) => Some(SwitchReason::ConnectFailure),
        _ => None,
    }
}

/// A body-free class for a failure that is not a switch reason.
fn terminal_label(error: &ProviderError) -> &'static str {
    match error {
        ProviderError::AuthenticationFailed => "the credential was rejected",
        ProviderError::RateLimited { .. } | ProviderError::TemporaryThrottle { .. } => {
            "a rate limit that is not proven temporary"
        }
        ProviderError::Cancelled => "the request was cancelled",
        ProviderError::Offline(_) | ProviderError::ConnectionFailed(_) => {
            "the connection outcome is unknown"
        }
        ProviderError::ServerError { .. } => "a server error that is not a switch class",
        _ => "the provider refused or failed the request",
    }
}

/// Why failover ended without an answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopCause {
    /// Not a switch class.
    Terminal(&'static str),
    /// Every permitted candidate failed in a switch class.
    Exhausted(SwitchReason),
    /// Provider output or a tool effect already happened in this turn.
    NoReplay(SwitchReason),
    /// A message from another session or a background task was attached to the failed
    /// request: it is judged against that destination's evidence once, and no other
    /// candidate is sent it (or the turn without it).
    Carried(SwitchReason),
    /// The next candidate cannot safely receive this request.
    Refused(&'static str),
    /// Story 23.7: the child's own allowance (dimension, configured limit)
    /// cannot cover this request, so nothing was sent.
    Allowance(&'static str, u64),
}

/// What to do with one settled failed open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Switch(SwitchReason),
    Stop(StopCause),
}

/// One decision per settled attempt. `latched` is the irreversible "something
/// was delivered or issued in this turn" bit; a switch never follows it.
pub fn decide(error: &ProviderError, has_next: bool, latched: bool) -> Decision {
    match switch_reason(error) {
        None => Decision::Stop(StopCause::Terminal(terminal_label(error))),
        Some(reason) if latched => Decision::Stop(StopCause::NoReplay(reason)),
        Some(reason) if !has_next => Decision::Stop(StopCause::Exhausted(reason)),
        Some(reason) => Decision::Switch(reason),
    }
}

/// The one notice of an admitted switch. Provider and model names are operator
/// configuration; no URL, credential, prompt, tool data or provider text.
pub fn render_switch(
    subject: Option<&str>,
    from: &ModelTarget,
    to: &ModelTarget,
    reason: SwitchReason,
) -> String {
    let who = subject.map(|s| format!(" ({s})")).unwrap_or_default();
    format!(
        "{SWITCH_NOTICE_PREFIX}{who}: {from} -> {to} after {}. Both attempts count toward this \
         run's limits.",
        reason.label()
    )
}

/// The one notice of a failover that ended without an answer.
pub fn render_stop(
    subject: Option<&str>,
    at: &ModelTarget,
    attempts: usize,
    cause: &StopCause,
) -> String {
    let who = subject.map(|s| format!(" ({s})")).unwrap_or_default();
    let why = match cause {
        StopCause::Terminal(label) => {
            format!("{at} failed and {label}; no other candidate was tried")
        }
        StopCause::Exhausted(reason) => format!(
            "all {attempts} permitted candidates failed, the last ({at}) after {}",
            reason.label()
        ),
        StopCause::NoReplay(reason) => format!(
            "{at} failed after {} but output or a tool effect already happened in this turn, so \
             no other candidate received it",
            reason.label()
        ),
        StopCause::Carried(reason) => format!(
            "{at} failed after {} with a message from another session or a background task \
             attached, so no other candidate received it",
            reason.label()
        ),
        StopCause::Refused(label) => {
            format!("the next candidate after {at} cannot receive this request: {label}")
        }
        StopCause::Allowance(dimension, limit) => format!(
            "the {dimension} allowance of {limit} cannot cover the next request to {at}; it was \
             not sent"
        ),
    };
    format!("{STOP_NOTICE_PREFIX}{who}: {why}.")
}

/// Whether a notice was produced by this module (surfaces that only show
/// failover notices on a side channel recognise them by their fixed lead).
pub fn is_failover_notice(message: &str) -> bool {
    [
        SWITCH_NOTICE_PREFIX,
        STOP_NOTICE_PREFIX,
        REFUSAL_NOTICE_PREFIX,
    ]
    .iter()
    .any(|prefix| message.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(enabled: bool) -> ProviderConfig {
        ProviderConfig {
            provider_id: String::new(),
            model_id: "m".into(),
            api_key_env: String::new(),
            auth_header: None,
            enabled,
            kind: Some("openai-compatible".into()),
            base_url: None,
            context_window: Some(1000),
            supports_tools: None,
            discover_models: false,
            model_filter: vec!["*".into()],
            cache_ttl_seconds: 3600,
            effort_dialect: None,
        }
    }

    fn providers(ids: &[&str]) -> BTreeMap<String, ProviderConfig> {
        ids.iter()
            .map(|id| ((*id).to_owned(), entry(true)))
            .collect()
    }

    fn route(alternatives: Vec<ModelTarget>) -> FailoverConfig {
        FailoverConfig {
            roles: BTreeMap::new(),
            routes: vec![FailoverRouteConfig {
                provider: "a".into(),
                model: "m1".into(),
                alternatives,
            }],
        }
    }

    #[test]
    fn the_documented_shape_parses_and_validates() {
        let config: FailoverConfig = toml::from_str(
            r#"
            [roles]
            search = { provider = "cheap", model = "small-1" }

            [[routes]]
            provider = "a"
            model = "m1"
            alternatives = [
                { provider = "b", model = "m2" },
                { provider = "a", model = "m3" },
            ]
            "#,
        )
        .unwrap();
        assert!(config.validate(&providers(&["a", "b", "cheap"])).is_ok());
        assert_eq!(config.routes[0].alternatives.len(), 2);
        assert_eq!(
            config.role_target("search"),
            Some(&ModelTarget::new("cheap", "small-1"))
        );
        assert_eq!(config.role_target("worker"), None);
    }

    #[test]
    fn role_precedence_matrix_tier_below_role_below_explicit() {
        let mut config = FailoverConfig::default();
        config
            .roles
            .insert("search".into(), ModelTarget::new("cheap", "small"));
        let select =
            |definition, explicit| config.select_target(definition, explicit, "main", "tier-model");
        // tier/default only
        assert_eq!(
            select("worker", None),
            (ModelTarget::new("main", "tier-model"), false)
        );
        // an unmapped definition ignores the other role's mapping
        assert_eq!(
            select("other", None).0,
            ModelTarget::new("main", "tier-model")
        );
        // role beats tier
        assert_eq!(
            select("search", None),
            (ModelTarget::new("cheap", "small"), true)
        );
        // explicit beats role (and stays on the active provider)
        assert_eq!(
            select("search", Some("pinned")),
            (ModelTarget::new("main", "pinned"), false)
        );
        // explicit beats tier
        assert_eq!(
            select("worker", Some("pinned")).0,
            ModelTarget::new("main", "pinned")
        );
    }

    #[test]
    fn two_models_on_one_provider_are_distinct_candidates() {
        let config = route(vec![ModelTarget::new("a", "m2")]);
        assert!(config.validate(&providers(&["a"])).is_ok());
    }

    #[test]
    fn ill_formed_tables_are_refused_before_any_request() {
        let known = providers(&["a", "b"]);
        let unknown_key = toml::from_str::<FailoverConfig>("surprise = 1");
        assert!(unknown_key.is_err(), "unknown keys are not ignored");
        let cases = [
            route(vec![ModelTarget::new("a", "m1")]),
            route(vec![
                ModelTarget::new("b", "m2"),
                ModelTarget::new("b", "m2"),
            ]),
            route(vec![ModelTarget::new("ghost", "m2")]),
            route(vec![ModelTarget::new("b", "")]),
            route(vec![ModelTarget::new("b", " m2")]),
            route(
                (0..=MAX_ALTERNATIVES)
                    .map(|n| ModelTarget::new("b", format!("m{n}")))
                    .collect(),
            ),
        ];
        for (index, config) in cases.into_iter().enumerate() {
            assert!(config.validate(&known).is_err(), "case {index}");
        }
        let mut twice = route(Vec::new());
        twice.routes.push(twice.routes[0].clone());
        assert!(twice.validate(&known).is_err());
        let mut disabled = providers(&["a", "b"]);
        disabled.insert("b".into(), entry(false));
        assert!(
            route(vec![ModelTarget::new("b", "m2")])
                .validate(&disabled)
                .is_err()
        );
        let mut role = FailoverConfig::default();
        role.roles.insert("".into(), ModelTarget::new("a", "m"));
        assert!(role.validate(&known).is_err());
    }

    #[test]
    fn only_the_typed_transient_classes_may_switch() {
        let switch = |error: ProviderError| switch_reason(&error);
        assert_eq!(
            switch(ProviderError::TemporaryThrottle {
                retry_after_ms: Some(1000)
            }),
            Some(SwitchReason::TemporaryRateLimit)
        );
        for status in [500, 502, 503, 504] {
            assert_eq!(
                switch(ProviderError::ServerError {
                    status,
                    detail: String::new()
                }),
                Some(SwitchReason::ServiceUnavailable),
                "{status}"
            );
        }
        assert_eq!(
            switch(ProviderError::ConnectFailed("refused".into())),
            Some(SwitchReason::ConnectFailure)
        );
        let terminal = [
            ProviderError::AuthenticationFailed,
            ProviderError::RateLimited {
                retry_after_ms: None,
            },
            // A delay hint alone never proves temporary throttling.
            ProviderError::RateLimited {
                retry_after_ms: Some(1000),
            },
            ProviderError::ServerError {
                status: 501,
                detail: String::new(),
            },
            ProviderError::ServerError {
                status: 529,
                detail: String::new(),
            },
            ProviderError::Offline("timed out".into()),
            ProviderError::ConnectionFailed("first event".into()),
            ProviderError::StreamError("cut".into()),
            ProviderError::Cancelled,
            ProviderError::Other("HTTP 400 Bad Request: content policy".into()),
        ];
        for error in terminal {
            assert_eq!(switch(error), None);
        }
    }

    #[test]
    fn a_switch_never_follows_delivered_output_or_leaves_the_route() {
        let transient = ProviderError::ConnectFailed("x".into());
        assert_eq!(
            decide(&transient, true, false),
            Decision::Switch(SwitchReason::ConnectFailure)
        );
        assert_eq!(
            decide(&transient, true, true),
            Decision::Stop(StopCause::NoReplay(SwitchReason::ConnectFailure))
        );
        assert_eq!(
            decide(&transient, false, false),
            Decision::Stop(StopCause::Exhausted(SwitchReason::ConnectFailure))
        );
        assert!(matches!(
            decide(&ProviderError::AuthenticationFailed, true, false),
            Decision::Stop(StopCause::Terminal(_))
        ));
    }

    #[test]
    fn notices_are_body_free_and_recognisable() {
        let from = ModelTarget::new("a", "m1");
        let to = ModelTarget::new("b", "m2");
        let switch = render_switch(
            Some("subagent 'search'"),
            &from,
            &to,
            SwitchReason::ServiceUnavailable,
        );
        assert!(switch.contains("a/m1 -> b/m2"));
        assert!(switch.contains("subagent 'search'"));
        assert!(is_failover_notice(&switch));
        let stop = render_stop(
            None,
            &to,
            2,
            &StopCause::Exhausted(SwitchReason::ServiceUnavailable),
        );
        assert!(is_failover_notice(&stop));
        assert!(!is_failover_notice("Rate limited"));
    }
}
