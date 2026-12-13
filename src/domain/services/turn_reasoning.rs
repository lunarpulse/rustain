//! The per-turn effort of a conversation request (Story 22.1a, I3): resolved once
//! for the turn's effective model and carried in `CompletionOptions.reasoning`.

use crate::domain::models::AppConfig;
use crate::domain::models::reasoning::{
    Adjustment, Effort, ModelReasoningOverride, Reasoning, ReasoningCapability, ReasoningFact,
    ResolvedReasoning, resolve_for_model,
};
use crate::domain::ports::StreamingProvider;

static EFFORT_IN_USE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether any effort has been resolved or listed in this process. Learned
/// effort facts (and their file) are consulted only once it has: with effort
/// unset nothing is read, written or opened.
pub fn effort_in_use() -> bool {
    EFFORT_IN_USE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Record that an effort is in use (an adapter carrying one calls this).
pub fn mark_effort_in_use() {
    EFFORT_IN_USE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Resolve the configured effort for `model` on the provider that serves it.
/// `ModelDefault` short-circuits: no catalogue is read and nothing is adjusted.
pub fn resolve_turn_reasoning(
    config: &AppConfig,
    provider: &dyn StreamingProvider,
    model: &str,
) -> ResolvedReasoning {
    resolve_requested(config.effort, config, provider, model)
}

/// As [`resolve_turn_reasoning`] for an unattended host: the effort and the
/// per-model overrides come from operator-owned configuration layers only.
pub fn resolve_operator_reasoning(
    config: &AppConfig,
    provider: &dyn StreamingProvider,
    model: &str,
) -> ResolvedReasoning {
    resolve_operator_requested(config.operator_effort.effort, config, provider, model)
}

/// As [`resolve_operator_reasoning`] for an explicit `requested` value (Story 22.5: the
/// effort an attached writer chose for the daemon's conversation): the per-model
/// overrides still come from operator-owned layers only.
pub fn resolve_operator_requested(
    requested: Reasoning,
    config: &AppConfig,
    provider: &dyn StreamingProvider,
    model: &str,
) -> ResolvedReasoning {
    let mut operator = config.clone();
    operator.models = config.operator_effort.models.clone();
    resolve_requested(requested, &operator, provider, model)
}

/// The values selectable on the operator-owned layers for `model` (Story 22.5): what the
/// daemon offers an attached client, from the same resolver the local panel uses.
pub fn operator_effort_options(
    config: &AppConfig,
    provider: &dyn StreamingProvider,
    model: &str,
) -> EffortOptions {
    let mut operator = config.clone();
    operator.models = config.operator_effort.models.clone();
    effort_options(&operator, provider, model)
}

/// As [`resolve_turn_reasoning`] for an explicit `requested` value.
pub fn resolve_requested(
    requested: Reasoning,
    config: &AppConfig,
    provider: &dyn StreamingProvider,
    model: &str,
) -> ResolvedReasoning {
    if requested.is_default() {
        return resolve_for_model(requested, None, None);
    }
    match model_reasoning(config, provider, model) {
        Err(gate) => ResolvedReasoning {
            requested,
            effective: Reasoning::ModelDefault,
            adjustment: Some(gate),
        },
        Ok(known) => resolve_for_model(requested, known.fact, known.over),
    }
}

/// As [`resolve_requested`] for a model the provider itself lists: its descriptor is
/// the catalogue row, so nothing is looked up (the model selector's preview).
pub fn resolve_listed(
    requested: Reasoning,
    config: &AppConfig,
    provider: &dyn StreamingProvider,
    descriptor: &crate::domain::models::provider::ModelDescriptor,
) -> ResolvedReasoning {
    if requested.is_default() {
        return resolve_for_model(requested, None, None);
    }
    if let Some(gate) = provider.effort_gate(&descriptor.model_id) {
        return ResolvedReasoning {
            requested,
            effective: Reasoning::ModelDefault,
            adjustment: Some(gate),
        };
    }
    let key = format!("{}/{}", descriptor.provider_id, descriptor.model_id);
    resolve_for_model(requested, descriptor.reasoning, config.models.get(&key))
}

/// What one model on its serving provider is known to do with an effort.
struct ModelReasoning<'a> {
    fact: Option<ReasoningFact>,
    over: Option<&'a ModelReasoningOverride>,
}

/// The catalogue fact and operator override of `model`, or the route's gate when
/// the request cannot carry an effort at all.
fn model_reasoning<'a>(
    config: &'a AppConfig,
    provider: &dyn StreamingProvider,
    model: &str,
) -> Result<ModelReasoning<'a>, Adjustment> {
    EFFORT_IN_USE.store(true, std::sync::atomic::Ordering::Relaxed);
    // A router answers for its delegates; the override key names the real provider.
    let delegate = provider.delegate(None);
    let serving: &dyn StreamingProvider = delegate.as_deref().unwrap_or(provider);
    if let Some(gate) = serving.effort_gate(model) {
        return Err(gate);
    }
    // A routing suffix (`:nitro`, `:floor`, …) is no catalogue row: an id with one
    // reads its base model's row (as the OpenRouter adapter does for its traits).
    let models = serving.list_models();
    let row = |id: &str| models.iter().find(|descriptor| descriptor.model_id == id);
    let fact = row(model)
        .or_else(|| model.rsplit_once(':').and_then(|(base, _)| row(base)))
        .and_then(|descriptor| descriptor.reasoning);
    let key = format!("{}/{}", serving.provider_id(), model);
    Ok(ModelReasoning {
        fact,
        over: config.models.get(&key),
    })
}

/// The values the effort panel and the `Ctrl+X f` cycle offer for one model
/// (D9): the supported levels only; an unknown model offers the trio every
/// unknown model offers, marked unverified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortOptions {
    /// Selectable values in display order; always starts with `default`.
    pub levels: Vec<Reasoning>,
    /// `false` = no layer knows this model's tiers (the levels are a guess).
    pub known: bool,
    /// Why nothing but `default` is offered, when that is so.
    pub limit: Option<Adjustment>,
}

/// The effort values selectable for `model` on the provider that serves it.
pub fn effort_options(
    config: &AppConfig,
    provider: &dyn StreamingProvider,
    model: &str,
) -> EffortOptions {
    let default_only = |limit| EffortOptions {
        levels: vec![Reasoning::ModelDefault],
        known: true,
        limit: Some(limit),
    };
    let known = match model_reasoning(config, provider, model) {
        Err(gate) => return default_only(gate),
        Ok(known) => known,
    };
    let fact = match known.over {
        Some(over) => over.apply(known.fact),
        None => known.fact,
    };
    match fact.map(|fact| fact.capability) {
        None | Some(ReasoningCapability::Unknown) => EffortOptions {
            levels: [Effort::Low, Effort::Medium, Effort::High]
                .into_iter()
                .map(Reasoning::Effort)
                .fold(vec![Reasoning::ModelDefault], |mut levels, level| {
                    levels.push(level);
                    levels
                }),
            known: false,
            limit: None,
        },
        Some(ReasoningCapability::NonReasoning) => default_only(Adjustment::NotApplicable),
        Some(ReasoningCapability::Reasoning(support)) => {
            if support.efforts.is_empty() {
                return default_only(Adjustment::NotSelectable);
            }
            let mut levels = vec![Reasoning::ModelDefault];
            if support.can_disable {
                levels.push(Reasoning::Off);
            }
            levels.extend(support.efforts.iter().map(Reasoning::Effort));
            EffortOptions {
                levels,
                known: true,
                limit: None,
            }
        }
    }
}

/// A scripted provider for the tests of the callers that resolve an effort.
#[cfg(test)]
pub mod test_support {
    use crate::domain::errors::ProviderError;
    use crate::domain::models::provider::ModelDescriptor;
    use crate::domain::models::reasoning::{Adjustment, ReasoningFact};
    use crate::domain::models::{CompletionOptions, Message, StreamChunk};
    use crate::domain::ports::StreamingProvider;
    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use std::sync::Arc;

    struct Scripted {
        id: &'static str,
        model: &'static str,
        gate: Option<Adjustment>,
        fact: Option<ReasoningFact>,
    }

    #[async_trait]
    impl StreamingProvider for Scripted {
        async fn stream_completion(
            &self,
            _: Vec<Message>,
            _: CompletionOptions,
        ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
            unreachable!("resolution never sends a request")
        }
        async fn abort(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn provider_id(&self) -> String {
            self.id.into()
        }
        fn effort_gate(&self, _model: &str) -> Option<Adjustment> {
            self.gate
        }
        fn list_models(&self) -> Vec<ModelDescriptor> {
            vec![ModelDescriptor {
                model_id: self.model.into(),
                display_name: self.model.into(),
                provider_id: self.id.into(),
                context_window: 1,
                capabilities: Default::default(),
                pricing_tier: None,
                stale: false,
                wire_model_id: None,
                reasoning: self.fact,
            }]
        }
        async fn health_check(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn connectivity_probe(
            &self,
        ) -> Result<crate::domain::ports::ProbeOutcome, ProviderError> {
            unreachable!()
        }
    }

    /// A provider-info port serving one scripted provider as the active delegate.
    pub struct ScriptedInfo {
        pub provider: Arc<dyn StreamingProvider>,
    }

    impl crate::domain::ports::ProviderInfoPort for ScriptedInfo {
        fn active_delegate_id(&self) -> String {
            self.provider.provider_id()
        }
        fn get_model(
            &self,
            _: &str,
            _: &str,
        ) -> Option<crate::domain::models::provider::ModelDescriptor> {
            None
        }
        fn get_model_provider(&self, _: &str, _: Option<&str>) -> Option<String> {
            None
        }
        fn list_providers(&self) -> Vec<crate::domain::models::provider::ProviderDescriptor> {
            vec![]
        }
        fn list_models_by_provider(
            &self,
            _: &str,
        ) -> Vec<crate::domain::models::provider::ModelDescriptor> {
            vec![]
        }
        fn get_provider(&self, _: &str) -> Option<Arc<dyn StreamingProvider>> {
            Some(self.provider.clone())
        }
        fn set_active_provider(&self, _: &str) -> Result<(), ProviderError> {
            Ok(())
        }
        fn now_unix(&self) -> i64 {
            0
        }
        fn today_start_unix_ms(&self) -> i64 {
            0
        }
    }

    /// A provider `id` listing one model `model` with the given effort gate and fact.
    pub fn provider(
        id: &'static str,
        model: &'static str,
        gate: Option<Adjustment>,
        fact: Option<ReasoningFact>,
    ) -> Arc<dyn StreamingProvider> {
        Arc::new(Scripted {
            id,
            model,
            gate,
            fact,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::errors::ProviderError;
    use crate::domain::models::provider::ModelDescriptor;
    use crate::domain::models::reasoning::{
        Adjustment, CapabilitySource, Effort, EffortSet, ModelReasoningOverride,
        ReasoningCapability, ReasoningFact, ReasoningSupport,
    };
    use crate::domain::models::{CompletionOptions, Message, StreamChunk};
    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fake {
        id: &'static str,
        gate: Option<Adjustment>,
        fact: Option<ReasoningFact>,
        listed: AtomicUsize,
    }

    #[async_trait]
    impl StreamingProvider for Fake {
        async fn stream_completion(
            &self,
            _: Vec<Message>,
            _: CompletionOptions,
        ) -> Result<BoxStream<'static, StreamChunk>, ProviderError> {
            unreachable!("resolution never sends a request")
        }
        async fn abort(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        fn provider_id(&self) -> String {
            self.id.into()
        }
        fn effort_gate(&self, _model: &str) -> Option<Adjustment> {
            self.gate
        }
        fn list_models(&self) -> Vec<ModelDescriptor> {
            self.listed.fetch_add(1, Ordering::SeqCst);
            vec![ModelDescriptor {
                model_id: "m".into(),
                display_name: "m".into(),
                provider_id: self.id.into(),
                context_window: 1,
                capabilities: Default::default(),
                pricing_tier: None,
                stale: false,
                wire_model_id: None,
                reasoning: self.fact,
            }]
        }
        async fn health_check(&self) -> Result<(), ProviderError> {
            Ok(())
        }
        async fn connectivity_probe(
            &self,
        ) -> Result<crate::domain::ports::ProbeOutcome, ProviderError> {
            unreachable!()
        }
    }

    fn fake(gate: Option<Adjustment>, capability: Option<ReasoningCapability>) -> Fake {
        Fake {
            id: "prov",
            gate,
            fact: capability.map(|c| ReasoningFact::new(c, CapabilitySource::Discovered)),
            listed: AtomicUsize::new(0),
        }
    }

    fn config(effort: Reasoning) -> AppConfig {
        AppConfig {
            effort,
            ..AppConfig::default()
        }
    }

    fn tiers(efforts: &[Effort]) -> ReasoningCapability {
        ReasoningCapability::Reasoning(ReasoningSupport {
            efforts: EffortSet::of(efforts.iter().copied()),
            default: None,
            can_disable: true,
            mechanism: None,
        })
    }

    #[test]
    fn story22_1a_the_default_reads_no_catalogue_and_adjusts_nothing() {
        let provider = fake(None, Some(ReasoningCapability::NonReasoning));
        let got = resolve_turn_reasoning(&config(Reasoning::ModelDefault), &provider, "m");
        assert_eq!(
            (got.effective, got.adjustment),
            (Reasoning::ModelDefault, None)
        );
        assert_eq!(provider.listed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn story22_1a_k1_a_known_non_reasoning_model_is_sent_nothing_but_off_is_quiet() {
        let provider = fake(None, Some(ReasoningCapability::NonReasoning));
        let high = resolve_turn_reasoning(&config(Reasoning::Effort(Effort::High)), &provider, "m");
        assert_eq!(high.effective, Reasoning::ModelDefault);
        assert!(high.notice().is_some());
        let off = resolve_turn_reasoning(&config(Reasoning::Off), &provider, "m");
        assert_eq!(
            (off.effective, off.notice()),
            (Reasoning::ModelDefault, None)
        );
    }

    #[test]
    fn story22_1a_an_unknown_model_gets_the_request_and_an_unverified_notice() {
        let provider = fake(None, None);
        let got = resolve_turn_reasoning(&config(Reasoning::Effort(Effort::Max)), &provider, "m");
        assert_eq!(got.effective, Reasoning::Effort(Effort::Max));
        assert_eq!(got.adjustment, Some(Adjustment::Unverified));
        // An id the catalogue lacks is just as unknown.
        let got = resolve_turn_reasoning(&config(Reasoning::Off), &provider, "other");
        assert_eq!(got.effective, Reasoning::Off);
    }

    #[test]
    fn story22_1a_a_backend_that_cannot_carry_an_effort_publishes_not_selectable() {
        for gate in [Adjustment::NotSelectable, Adjustment::NotYetSupported] {
            let provider = fake(Some(gate), Some(tiers(&[Effort::High])));
            let got =
                resolve_turn_reasoning(&config(Reasoning::Effort(Effort::High)), &provider, "m");
            assert_eq!(got.effective, Reasoning::ModelDefault);
            assert_eq!(got.adjustment, Some(gate));
        }
    }

    #[test]
    fn story22_1a_k3_the_per_model_override_is_keyed_by_provider_and_model() {
        let provider = fake(None, Some(ReasoningCapability::NonReasoning));
        let mut config = config(Reasoning::Effort(Effort::High));
        config.models.insert(
            "prov/m".into(),
            ModelReasoningOverride {
                effort: Some(vec![Effort::High]),
                ..Default::default()
            },
        );
        let got = resolve_turn_reasoning(&config, &provider, "m");
        assert_eq!(got.effective, Reasoning::Effort(Effort::High));
        assert_eq!(got.adjustment, None);
        // A key for another provider does not apply.
        let mut other = config.clone();
        other.models = [("elsewhere/m".to_string(), other.models["prov/m"].clone())].into();
        assert_eq!(
            resolve_turn_reasoning(&other, &provider, "m").effective,
            Reasoning::ModelDefault
        );
    }

    #[test]
    fn story22_1a_an_unattended_host_reads_the_operator_view_only() {
        let provider = fake(None, Some(tiers(&[Effort::Low])));
        let mut cfg = config(Reasoning::Effort(Effort::High));
        cfg.models.insert(
            "prov/m".into(),
            ModelReasoningOverride {
                effort: Some(vec![Effort::High]),
                ..Default::default()
            },
        );
        // Nothing operator-owned: the workspace's `high` and its override are ignored.
        let got = resolve_operator_reasoning(&cfg, &provider, "m");
        assert_eq!(
            (got.requested, got.effective),
            (Reasoning::ModelDefault, Reasoning::ModelDefault)
        );
        // An operator effort is resolved against the operator's overrides, not the workspace's.
        cfg.operator_effort.effort = Reasoning::Effort(Effort::High);
        let got = resolve_operator_reasoning(&cfg, &provider, "m");
        assert_eq!(got.effective, Reasoning::Effort(Effort::Low));
        assert!(got.notice().is_some(), "the clamp is disclosed");
    }

    #[test]
    fn story22_1a_a_routing_suffix_reads_the_base_models_row() {
        let provider = fake(None, Some(ReasoningCapability::NonReasoning));
        let got = resolve_turn_reasoning(
            &config(Reasoning::Effort(Effort::High)),
            &provider,
            "m:nitro",
        );
        assert_eq!(got.adjustment, Some(Adjustment::NotApplicable));
        // An exact id wins over the suffix rule, and an unrelated id stays unknown.
        let got =
            resolve_turn_reasoning(&config(Reasoning::Effort(Effort::High)), &provider, "z:x");
        assert_eq!(got.adjustment, Some(Adjustment::Unverified));
    }

    #[test]
    fn story22_1a_off_is_not_acknowledged_on_an_aggregators_word_alone() {
        let third = Fake {
            fact: Some(ReasoningFact::new(
                ReasoningCapability::NonReasoning,
                CapabilitySource::ThirdParty,
            )),
            ..fake(None, None)
        };
        let got = resolve_turn_reasoning(&config(Reasoning::Off), &third, "m");
        assert_eq!(got.effective, Reasoning::ModelDefault);
        assert_eq!(got.adjustment, Some(Adjustment::NotApplicable));
        // A vendor/discovered NonReasoning fact still satisfies `off` quietly.
        let verified = fake(None, Some(ReasoningCapability::NonReasoning));
        assert_eq!(
            resolve_turn_reasoning(&config(Reasoning::Off), &verified, "m").notice(),
            None
        );
        // The operator's own `reasoning = false` also does.
        let mut cfg = config(Reasoning::Off);
        cfg.models.insert(
            "prov/m".into(),
            ModelReasoningOverride {
                reasoning: Some(false),
                ..Default::default()
            },
        );
        assert_eq!(resolve_turn_reasoning(&cfg, &third, "m").notice(), None);
    }

    /// Story 22.5: the same requested value, carried to a child, resolves against the CHILD's
    /// model and provider: each gets its own adjustment, and the parent's is untouched.
    #[test]
    fn story22_5_child_resolves_with_its_own_model() {
        let high = Reasoning::Effort(Effort::High);
        let tiers = |efforts: &[Effort]| {
            ReasoningCapability::Reasoning(ReasoningSupport {
                efforts: EffortSet::of(efforts.iter().copied()),
                default: None,
                can_disable: true,
                mechanism: None,
            })
        };
        let parent = fake(
            None,
            Some(tiers(&[Effort::Low, Effort::Medium, Effort::High])),
        );
        let child_small = fake(None, Some(tiers(&[Effort::Low, Effort::Medium])));
        let child_plain = fake(None, Some(ReasoningCapability::NonReasoning));
        let cfg = config(Reasoning::ModelDefault);
        let requested = |provider: &Fake| resolve_requested(high, &cfg, provider, "m");
        assert_eq!(requested(&parent).effective, high);
        let small = requested(&child_small);
        assert_eq!(
            small.effective,
            Reasoning::Effort(Effort::Medium),
            "nearest lower tier"
        );
        assert!(small.notice().is_some());
        assert_eq!(requested(&child_plain).effective, Reasoning::ModelDefault);
        assert_eq!(
            requested(&parent).effective,
            high,
            "the parent is unchanged"
        );
    }
}
