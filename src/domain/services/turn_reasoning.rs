//! The per-turn effort of a conversation request (Story 22.1a, I3): resolved once
//! for the turn's effective model and carried in `CompletionOptions.reasoning`.

use crate::domain::models::AppConfig;
use crate::domain::models::reasoning::{
    Adjustment, Reasoning, ResolvedReasoning, resolve_for_model,
};
use crate::domain::ports::StreamingProvider;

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
    let mut operator = config.clone();
    operator.models = config.operator_effort.models.clone();
    resolve_requested(config.operator_effort.effort, &operator, provider, model)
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
    // A router answers for its delegates; the override key names the real provider.
    let delegate = provider.delegate(None);
    let serving: &dyn StreamingProvider = delegate.as_deref().unwrap_or(provider);
    if let Some(gate) = serving.effort_gate(model) {
        return ResolvedReasoning {
            requested,
            effective: Reasoning::ModelDefault,
            adjustment: Some(gate),
        };
    }
    // A routing suffix (`:nitro`, `:floor`, …) is no catalogue row: an id with one
    // reads its base model's row (as the OpenRouter adapter does for its traits).
    let models = serving.list_models();
    let row = |id: &str| models.iter().find(|descriptor| descriptor.model_id == id);
    let catalogue = row(model)
        .or_else(|| model.rsplit_once(':').and_then(|(base, _)| row(base)))
        .and_then(|descriptor| descriptor.reasoning);
    let key = format!("{}/{}", serving.provider_id(), model);
    resolve_for_model(requested, catalogue, config.models.get(&key))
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
}
