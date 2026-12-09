//! Bundled reasoning facts: exact model ids only, never an id-substring rule
//! (Story 22.1a AC2). A row is listed only where the vendor documents its
//! tiers; every other id stays `Unknown` and is sent as asked, unverified.

use crate::domain::models::reasoning::{
    CapabilitySource, Effort, EffortSet, ReasoningCapability, ReasoningFact, ReasoningSupport,
};

const MINIMAL_TO_HIGH: &[Effort] = &[Effort::Minimal, Effort::Low, Effort::Medium, Effort::High];
const LOW_TO_HIGH: &[Effort] = &[Effort::Low, Effort::Medium, Effort::High];
const LOW_TO_XHIGH: &[Effort] = &[Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh];

fn reasons(efforts: &[Effort], default: Option<Effort>, can_disable: bool) -> ReasoningCapability {
    ReasoningCapability::Reasoning(ReasoningSupport {
        efforts: EffortSet::of(efforts.iter().copied()),
        default,
        can_disable,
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

/// The documented capability of `model_id` on the provider `kind`, if any.
pub fn bundled_reasoning(kind: &str, model_id: &str) -> Option<ReasoningFact> {
    let capability = match kind {
        "openai" => openai_family(model_id),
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
}
