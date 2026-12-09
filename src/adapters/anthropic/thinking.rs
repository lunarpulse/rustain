//! Anthropic thinking on the Messages wire (Story 22.3): the effort-to-request
//! mapping and the replay rules for signed thinking blocks.
//!
//! Replay rules (one place, so the policy reads as one decision):
//! - A captured block replays only to a request of the same provider, the **same
//!   model id**, the same credential scope and the same prefix digest
//!   (system prompt + tool set). A different model of the same deployment is
//!   dropped: signatures are model-bound and newer models bind them to the
//!   prefix, so there is no safe cross-model reuse. A changed scope, model or
//!   prefix drops the message's blocks; they are never edited, truncated,
//!   reordered or demoted to text.
//! - A message replays all of its blocks or none: a partial prefix is not a
//!   sequence the vendor signed.

use serde::Serialize;
use serde_json::Value;

use crate::adapters::reasoning_catalog::{ThinkingTraits, anthropic_row};
use crate::domain::models::Message;
use crate::domain::models::reasoning::{
    CapabilitySource, Effort, EffortSet, Reasoning, ReasoningCapability, ReasoningFact,
    ReasoningSupport, ThinkingMechanism,
};

pub(super) const PROVIDER_KIND: &str = "anthropic";

/// Manual-mode budgets per tier, weakest first (D4: omp `ANTHROPIC_THINKING`).
const BUDGETS: [u32; 6] = [1024, 4096, 8192, 16384, 32768, 32768];
/// The vendor's minimum manual budget.
const MIN_BUDGET: u32 = 1024;
/// Output kept for the answer: a manual budget never takes the whole limit.
const ANSWER_HEADROOM: u32 = 1024;

/// The request's `thinking` member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "type")]
pub enum ThinkingParam {
    #[serde(rename = "adaptive")]
    Adaptive,
    #[serde(rename = "enabled")]
    Enabled { budget_tokens: u32 },
    #[serde(rename = "disabled")]
    Disabled,
}

/// The request's `output_config` member (effort is not part of `thinking`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct OutputConfig {
    pub effort: &'static str,
}

/// What a resolved effort asks of one request.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub thinking: Option<ThinkingParam>,
    pub output_config: Option<OutputConfig>,
    /// Thinking was asked for but cannot be used for this request.
    pub skipped: bool,
}

impl Plan {
    /// The model thinks on this request (so signed blocks come back and go out).
    pub fn active(&self) -> bool {
        matches!(
            self.thinking,
            Some(ThinkingParam::Adaptive | ThinkingParam::Enabled { .. })
        )
    }

    /// Drop the request's thinking and effort and say so.
    pub fn skip(&mut self) {
        self.thinking = None;
        self.output_config = None;
        self.skipped = true;
    }
}

/// `minimal` has no wire tier of its own; the vendor's nearest is `low`.
fn wire_effort(effort: Effort) -> &'static str {
    match effort {
        Effort::Minimal | Effort::Low => "low",
        other => other.as_str(),
    }
}

/// Map the resolved `reasoning` onto the request. `ModelDefault` sends nothing.
pub fn plan(reasoning: Reasoning, traits: ThinkingTraits, max_tokens: u32) -> Plan {
    match reasoning {
        Reasoning::ModelDefault => Plan::default(),
        Reasoning::Off => Plan {
            thinking: Some(ThinkingParam::Disabled),
            ..Plan::default()
        },
        Reasoning::Effort(effort) => match traits.mode {
            ThinkingMechanism::Adaptive => Plan {
                thinking: Some(ThinkingParam::Adaptive),
                output_config: traits.effort_param.then(|| OutputConfig {
                    effort: wire_effort(effort),
                }),
                skipped: false,
            },
            ThinkingMechanism::Manual => {
                let wanted = BUDGETS[effort as usize];
                let budget = wanted.min(max_tokens.saturating_sub(ANSWER_HEADROOM));
                if budget < MIN_BUDGET {
                    return Plan {
                        skipped: true,
                        ..Plan::default()
                    };
                }
                Plan {
                    thinking: Some(ThinkingParam::Enabled {
                        budget_tokens: budget,
                    }),
                    ..Plan::default()
                }
            }
        },
    }
}

/// The reasoning fact one `/v1/models` entry's `capabilities` state (A1/A3), or
/// `None` when it says nothing about thinking. The wire mechanism travels in the
/// fact, so it is cached and published with the catalogue it came from. Fields
/// the vendor does not state fall back to the bundled exact-id row, else to the
/// current API shape.
pub fn discovered(model_id: &str, capabilities: &Value) -> Option<ReasoningFact> {
    let flag = |pointer: &str| capabilities.pointer(pointer)?.as_bool();
    let thinking = flag("/thinking/supported")?;
    let bundled = anthropic_row(model_id);
    let traits = bundled.map_or(ThinkingTraits::UNKNOWN, |(traits, _)| traits);
    if !thinking {
        return Some(ReasoningFact::new(
            ReasoningCapability::NonReasoning,
            CapabilitySource::Discovered,
        ));
    }
    let adaptive = flag("/thinking/types/adaptive/supported");
    let enabled = flag("/thinking/types/enabled/supported");
    let mechanism = match (adaptive, enabled) {
        (Some(true), _) => ThinkingMechanism::Adaptive,
        (_, Some(true)) => ThinkingMechanism::Manual,
        _ => traits.mode,
    };
    let effort = flag("/effort/supported");
    let tiers: EffortSet = match mechanism {
        // A manual model takes every tier as a budget (D4).
        ThinkingMechanism::Manual => Effort::ALL.into_iter().collect(),
        ThinkingMechanism::Adaptive => match effort {
            Some(true) => {
                let listed = |tier: &str| flag(&format!("/effort/{tier}/supported")) == Some(true);
                let mut set: EffortSet = [
                    Effort::Low,
                    Effort::Medium,
                    Effort::High,
                    Effort::Xhigh,
                    Effort::Max,
                ]
                .into_iter()
                .filter(|e| listed(e.as_str()))
                .collect();
                if set.contains(Effort::Low) {
                    // `minimal` is sent as `low`.
                    set = set.iter().chain([Effort::Minimal]).collect();
                }
                set
            }
            Some(false) => EffortSet::default(),
            None => match bundled {
                Some((_, ReasoningCapability::Reasoning(support))) => support.efforts,
                _ => EffortSet::default(),
            },
        },
    };
    let (can_disable, default) = match bundled {
        Some((_, ReasoningCapability::Reasoning(support))) => {
            (support.can_disable, support.default)
        }
        _ => (true, None),
    };
    Some(ReasoningFact::new(
        ReasoningCapability::Reasoning(ReasoningSupport {
            efforts: tiers,
            default,
            can_disable,
            mechanism: Some(mechanism),
        }),
        CapabilitySource::Discovered,
    ))
}

/// The identity of everything a signed block was produced under: the system
/// prompt, the tool set, the effective request profile and every wire message
/// before it, in order. The vendor binds a signature to its prefix, so a
/// response's blocks replay only after the very same prefix; compaction or any
/// rewriting of earlier messages changes the chain and drops them.
#[derive(Clone)]
pub struct PrefixChain(sha2::Sha256);

impl PrefixChain {
    pub fn new(system_prompt: &str, tools: &[u8], profile: Option<&str>) -> Self {
        let mut chain = Self(sha2::Digest::new());
        chain.push(system_prompt.as_bytes());
        chain.push(tools);
        chain.push(profile.unwrap_or("-").as_bytes());
        chain
    }

    /// Absorb one wire message (length-framed, so boundaries cannot shift).
    pub fn push(&mut self, bytes: &[u8]) {
        use sha2::Digest;
        self.0.update((bytes.len() as u64).to_le_bytes());
        self.0.update(bytes);
    }

    /// The digest of the prefix absorbed so far.
    pub fn digest(&self) -> String {
        use sha2::Digest;
        hex::encode(self.0.clone().finalize())
    }
}

/// A captured block as stored in `ProviderReplayItem.payload`.
pub fn payload(block: Value, prefix: &str) -> Value {
    serde_json::json!({ "anthropicBlock": block, "prefix": prefix })
}

/// One block a request replays, borrowed from the stored payload.
#[derive(Debug, PartialEq, Eq)]
pub enum ReplayBlock<'a> {
    Thinking {
        thinking: &'a str,
        signature: &'a str,
    },
    Redacted {
        data: &'a str,
    },
}

fn parse<'a>(payload: &'a Value, prefix: &str) -> Option<ReplayBlock<'a>> {
    if payload.get("prefix")?.as_str()? != prefix {
        return None;
    }
    let block = payload.get("anthropicBlock")?;
    let text = |key: &str| block.get(key)?.as_str();
    match text("type")? {
        "thinking" => Some(ReplayBlock::Thinking {
            thinking: text("thinking")?,
            signature: text("signature").filter(|s| !s.is_empty())?,
        }),
        "redacted_thinking" => Some(ReplayBlock::Redacted {
            data: text("data").filter(|d| !d.is_empty())?,
        }),
        _ => None,
    }
}

/// The blocks `message` replays to a request for `model` under `scope` and
/// `prefix`, all or none. Items of other providers are not ours to judge; any
/// Anthropic item that does not match (model, scope, prefix, shape) drops the
/// whole message's blocks.
pub fn select<'a>(
    message: &'a Message,
    model: &str,
    scope: &str,
    prefix: &str,
) -> Option<Vec<ReplayBlock<'a>>> {
    let mut blocks = Vec::new();
    for item in message
        .provider_replay
        .iter()
        .filter(|item| item.provider == PROVIDER_KIND)
    {
        if item.model != model || item.scope.as_deref() != Some(scope) {
            return None;
        }
        blocks.push(parse(item.payload.as_ref(), prefix)?);
    }
    (!blocks.is_empty()).then_some(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADAPTIVE: ThinkingTraits = ThinkingTraits::UNKNOWN;
    const MANUAL: ThinkingTraits = ThinkingTraits {
        mode: ThinkingMechanism::Manual,
        effort_param: false,
        rejects_sampling: false,
    };

    fn json(plan: &Plan) -> Value {
        serde_json::json!({
            "thinking": plan.thinking,
            "output_config": plan.output_config,
        })
    }

    #[test]
    fn story22_3_k4_adaptive_sends_the_mechanism_and_the_tier_and_minimal_is_low() {
        let high = plan(Reasoning::Effort(Effort::High), ADAPTIVE, 8192);
        assert_eq!(
            json(&high),
            serde_json::json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"high"}})
        );
        let minimal = plan(Reasoning::Effort(Effort::Minimal), ADAPTIVE, 8192);
        assert_eq!(minimal.output_config.unwrap().effort, "low");
        let max = plan(Reasoning::Effort(Effort::Max), ADAPTIVE, 8192);
        assert_eq!(max.output_config.unwrap().effort, "max");
    }

    #[test]
    fn story22_3_k4_manual_maps_the_tier_to_a_budget_with_answer_headroom() {
        let medium = plan(Reasoning::Effort(Effort::Medium), MANUAL, 32_000);
        assert_eq!(
            medium.thinking,
            Some(ThinkingParam::Enabled {
                budget_tokens: 8192
            })
        );
        assert_eq!(medium.output_config, None);
        // The budget leaves the answer room under the output limit.
        let tight = plan(Reasoning::Effort(Effort::Max), MANUAL, 8192);
        assert_eq!(
            tight.thinking,
            Some(ThinkingParam::Enabled {
                budget_tokens: 8192 - ANSWER_HEADROOM
            })
        );
        // No room for the vendor minimum: thinking is skipped, and says so.
        let none = plan(Reasoning::Effort(Effort::High), MANUAL, 2000);
        assert_eq!((none.thinking, none.skipped), (None, true));
    }

    #[test]
    fn story22_3_k4_off_is_disabled_and_default_sends_nothing() {
        assert_eq!(
            plan(Reasoning::Off, ADAPTIVE, 8192).thinking,
            Some(ThinkingParam::Disabled)
        );
        assert!(!plan(Reasoning::Off, ADAPTIVE, 8192).active());
        assert_eq!(plan(Reasoning::ModelDefault, MANUAL, 8192), Plan::default());
    }

    fn caps(value: Value) -> Option<ReasoningFact> {
        discovered("claude-new-1", &value)
    }

    fn support(fact: ReasoningFact) -> ReasoningSupport {
        match fact.capability {
            ReasoningCapability::Reasoning(support) => support,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn story22_3_k3_models_api_capabilities_feed_the_capability_and_the_wire_mode() {
        let adaptive = caps(serde_json::json!({
            "thinking": {"supported": true, "types": {"adaptive": {"supported": true}, "enabled": {"supported": false}}},
            "effort": {"supported": true, "low": {"supported": true}, "medium": {"supported": true},
                       "high": {"supported": true}, "max": {"supported": true}}
        }))
        .unwrap();
        let tiers: Vec<_> = support(adaptive).efforts.iter().collect();
        // `minimal` rides on `low`; xhigh was not listed.
        assert_eq!(
            tiers,
            [
                Effort::Minimal,
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::Max
            ]
        );
        assert_eq!(adaptive.source, CapabilitySource::Discovered);
        assert_eq!(
            support(adaptive).mechanism,
            Some(ThinkingMechanism::Adaptive)
        );

        let manual = caps(serde_json::json!({
            "thinking": {"supported": true, "types": {"enabled": {"supported": true}}},
            "effort": {"supported": false}
        }))
        .unwrap();
        assert_eq!(support(manual).efforts, Effort::ALL.into_iter().collect());
        assert_eq!(support(manual).mechanism, Some(ThinkingMechanism::Manual));

        let none = caps(serde_json::json!({"thinking": {"supported": false}})).unwrap();
        assert_eq!(none.capability, ReasoningCapability::NonReasoning);
        // A response that does not mention thinking says nothing.
        assert!(caps(serde_json::json!({"image_input": {"supported": true}})).is_none());
        // An adaptive model with no selectable tier is not selectable.
        let flat = caps(serde_json::json!({
            "thinking": {"supported": true, "types": {"adaptive": {"supported": true}}},
            "effort": {"supported": false}
        }))
        .unwrap();
        assert!(support(flat).efforts.is_empty());
    }
}
