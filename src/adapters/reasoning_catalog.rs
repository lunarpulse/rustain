//! Bundled reasoning facts: exact model ids only, never an id-substring rule
//! (Story 22.1a AC2). A row is listed only where the vendor documents its
//! tiers; every other id stays `Unknown` and is sent as asked, unverified.

use crate::domain::models::reasoning::{
    CapabilitySource, Effort, EffortSet, ReasoningCapability, ReasoningFact, ReasoningSupport,
    ThinkingMechanism,
};

const MINIMAL_TO_HIGH: &[Effort] = &[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High];
const LOW_TO_HIGH: &[Effort] = &[Effort::Low, Effort::Medium, Effort::High];
const LOW_TO_XHIGH: &[Effort] = &[Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh];

fn reasons(efforts: &[Effort], default: Option<Effort>, can_disable: bool) -> ReasoningCapability {
    ReasoningCapability::Reasoning(ReasoningSupport {
        efforts: EffortSet::of(efforts.iter().copied()),
        default,
        can_disable,
        mechanism: None,
    })
}

/// OpenAI model pages (GPT-5 family, o3), shared by the OpenAI API and the
/// Copilot routes that serve the same ids.
fn openai_family(model_id: &str) -> Option<ReasoningCapability> {
    Some(match model_id {
        "gpt-5" => reasons(MINIMAL_TO_HIGH, Some(Effort::Medium), false),
        "gpt-5.1" => reasons(LOW_TO_HIGH, None, true),
        "gpt-5.2" => reasons(LOW_TO_XHIGH, None, true),
        "gpt-5.2-codex" => reasons(LOW_TO_XHIGH, None, false),
        "o3" => reasons(LOW_TO_HIGH, Some(Effort::Medium), false),
        _ => return None,
    })
}

/// The wire traits of one Anthropic model, beside its effort capability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThinkingTraits {
    pub mode: ThinkingMechanism,
    /// Adaptive models carry the tier in `output_config.effort`.
    pub effort_param: bool,
    /// The model rejects non-default sampling parameters whatever the thinking.
    pub rejects_sampling: bool,
}

impl ThinkingTraits {
    /// An id no layer knows: the current API shape (adaptive + effort).
    pub const UNKNOWN: ThinkingTraits = ThinkingTraits {
        mode: ThinkingMechanism::Adaptive,
        effort_param: true,
        rejects_sampling: false,
    };
}

const ADAPTIVE_NO_XHIGH: &[Effort] = &[
    Effort::Minimal,
    Effort::Low,
    Effort::Medium,
    Effort::High,
    Effort::Max,
];
const ADAPTIVE_ALL: &[Effort] = &Effort::ALL;

fn with_mechanism(
    capability: ReasoningCapability,
    mechanism: ThinkingMechanism,
) -> ReasoningCapability {
    match capability {
        ReasoningCapability::Reasoning(support) => {
            ReasoningCapability::Reasoning(ReasoningSupport {
                mechanism: Some(mechanism),
                ..support
            })
        }
        other => other,
    }
}

/// Anthropic's documented thinking matrix (A1/A3/A4), exact ids and the dated
/// snapshots of the same models only. Manual models take every tier as a
/// budget (D4); adaptive ones take the tiers the vendor lists, `minimal`
/// being sent as `low`.
pub fn anthropic_row(model_id: &str) -> Option<(ThinkingTraits, ReasoningCapability)> {
    let manual = (
        ThinkingTraits {
            mode: ThinkingMechanism::Manual,
            effort_param: false,
            rejects_sampling: false,
        },
        with_mechanism(reasons(&Effort::ALL, None, true), ThinkingMechanism::Manual),
    );
    let adaptive = |efforts: &[Effort], rejects_sampling| {
        (
            ThinkingTraits {
                mode: ThinkingMechanism::Adaptive,
                effort_param: true,
                rejects_sampling,
            },
            with_mechanism(
                reasons(efforts, Some(Effort::High), true),
                ThinkingMechanism::Adaptive,
            ),
        )
    };
    Some(match model_id {
        "claude-opus-4-0"
        | "claude-opus-4-20250514"
        | "claude-opus-4-1"
        | "claude-opus-4-1-20250805"
        | "claude-opus-4-5"
        | "claude-opus-4-5-20251101"
        | "claude-sonnet-4-0"
        | "claude-sonnet-4-20250514"
        | "claude-sonnet-4-5"
        | "claude-sonnet-4-5-20250929"
        | "claude-haiku-4-5"
        | "claude-haiku-4-5-20251001" => manual,
        "claude-opus-4-6" | "claude-sonnet-4-6" => adaptive(ADAPTIVE_NO_XHIGH, false),
        "claude-opus-4-7" => adaptive(ADAPTIVE_ALL, true),
        _ => return None,
    })
}

/// The documented capability of `model_id` on the provider `kind`, if any.
pub fn bundled_reasoning(kind: &str, model_id: &str) -> Option<ReasoningFact> {
    let capability = match kind {
        "openai" => openai_family(model_id),
        "anthropic" => anthropic_row(model_id).map(|(_, capability)| capability),
        "github-copilot" => match model_id {
            "gpt-4.1" | "gpt-4o" => Some(ReasoningCapability::NonReasoning),
            other => openai_family(other),
        },
        // xAI docs: Grok 4.5 takes low-high, 4.6/4.7 low-xhigh; none can be
        // switched off. The `-non-reasoning` rows never reason.
        "xai" | "xai-oauth" => match model_id {
            "grok-4.5" => Some(reasons(LOW_TO_HIGH, None, false)),
            "grok-4.6" | "grok-4.7" => Some(reasons(LOW_TO_XHIGH, None, false)),
            "grok-4-fast-non-reasoning"
            | "grok-4-1-fast-non-reasoning"
            | "grok-4.20-0309-non-reasoning"
            | "grok-4.20-beta-latest-non-reasoning" => Some(ReasoningCapability::NonReasoning),
            _ => None,
        },
        // DeepSeek V4 documents `low`/`high`/`max`, mapping the other tiers (minimal →
        // low, medium/xhigh → high); thinking can be switched off. Moonshot Kimi
        // K2.6 documents `thinking.type` only: a toggle, no tiers.
        "deepseek" => match model_id {
            "deepseek-v4-pro" | "deepseek-v4-flash" | "deepseek-flash" => {
                Some(reasons(&Effort::ALL, Some(Effort::High), true))
            }
            _ => None,
        },
        "moonshot" => match model_id {
            "kimi-k2.6" => Some(reasons(&[], None, true)),
            _ => None,
        },
        _ => None,
    }?;
    Some(ReasoningFact::new(capability, CapabilitySource::Bundled))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn story22_1a_bundled_rows_are_exact_ids() {
        let get = |kind, id| bundled_reasoning(kind, id).map(|f| f.capability);
        assert_eq!(
            get("openai", "gpt-5"),
            Some(reasons(MINIMAL_TO_HIGH, Some(Effort::Medium), false))
        );
        // No substring heuristics: a longer id, or the same id on another kind, is unknown.
        assert_eq!(get("openai", "gpt-5-mini"), None);
        assert_eq!(get("openai", "gpt-5.2-pro"), None);
        assert_eq!(get("google", "gpt-5"), None);
        assert_eq!(
            get("github-copilot", "gpt-4o"),
            Some(ReasoningCapability::NonReasoning)
        );
        assert_eq!(get("xai", "grok-4.3"), None);
        assert_eq!(
            get("xai", "grok-4.5"),
            Some(reasons(LOW_TO_HIGH, None, false))
        );
        assert_eq!(get("openai-codex", "gpt-6-sol"), None);
    }

    #[test]
    fn story22_3_anthropic_rows_are_exact_ids_with_their_wire_mode() {
        let row = |id| anthropic_row(id).map(|(traits, _)| traits.mode);
        assert_eq!(row("claude-haiku-4-5"), Some(ThinkingMechanism::Manual));
        assert_eq!(row("claude-sonnet-4-6"), Some(ThinkingMechanism::Adaptive));
        // No family-substring rule: a longer or newer id is unknown.
        assert_eq!(row("claude-sonnet-4-6-preview"), None);
        assert_eq!(row("claude-opus-5"), None);
        assert_eq!(bundled_reasoning("anthropic", "claude-opus-5"), None);
        // Only Opus 4.7 offers xhigh among the bundled adaptive rows.
        let tiers = |id| match anthropic_row(id).unwrap().1 {
            ReasoningCapability::Reasoning(support) => support.efforts,
            other => panic!("{other:?}"),
        };
        assert!(tiers("claude-opus-4-7").contains(Effort::Xhigh));
        assert!(!tiers("claude-opus-4-6").contains(Effort::Xhigh));
        assert!(anthropic_row("claude-opus-4-7").unwrap().0.rejects_sampling);
        assert_eq!(bundled_reasoning("openai", "claude-opus-4-7"), None);
    }

    #[test]
    fn story22_4_deepseek_and_moonshot_rows_are_exact_ids() {
        let get = |kind, id| bundled_reasoning(kind, id).map(|f| f.capability);
        for id in ["deepseek-v4-pro", "deepseek-v4-flash", "deepseek-flash"] {
            assert_eq!(
                get("deepseek", id),
                Some(reasons(&Effort::ALL, Some(Effort::High), true)),
                "{id}"
            );
        }
        assert_eq!(get("deepseek", "deepseek-v4-pro-max"), None);
        assert_eq!(get("deepseek", "deepseek-chat"), None);
        // Kimi K2.6 takes the thinking object only: it reasons, offers no tier, can be disabled.
        assert_eq!(get("moonshot", "kimi-k2.6"), Some(reasons(&[], None, true)));
        assert_eq!(get("moonshot", "kimi-k2.7-code"), None);
        assert_eq!(get("openai", "deepseek-v4-pro"), None);
    }
}
