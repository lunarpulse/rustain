//! Reasoning effort: the user-facing intent, the per-model capability fact and
//! the pure resolution between them (Story 22.1a; research §6.2/§6.3).
//!
//! Domain-only: nothing here knows a provider wire format.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A reasoning intensity tier; the derived order is the order of intensity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Effort {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    /// Every tier, weakest first.
    pub const ALL: [Effort; 6] = [
        Effort::Minimal,
        Effort::Low,
        Effort::Medium,
        Effort::High,
        Effort::Xhigh,
        Effort::Max,
    ];

    /// The spelling used by config, the CLI and the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Effort::Minimal => "minimal",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::Xhigh => "xhigh",
            Effort::Max => "max",
        }
    }

    const fn bit(self) -> u8 {
        1 << self as u8
    }
}

impl fmt::Display for Effort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The valid spellings, for error messages.
pub const REASONING_VALUES: &str = "default, off, minimal, low, medium, high, xhigh, max";

/// The effort a delegated child asks for (Story 22.5): the parent turn's requested value, or the
/// agent definition's own when it asks for no more. A definition may come from the workspace, so
/// it can only lower or match the parent's request; where the parent follows the provider default
/// it may not ask for more than `medium`. `None` means the provider default (nothing sent).
#[must_use]
pub fn child_effort(parent: Reasoning, definition: Option<Reasoning>) -> Option<Reasoning> {
    fn rank(value: Reasoning) -> u8 {
        match value {
            Reasoning::Off => 0,
            Reasoning::Effort(Effort::Minimal) => 1,
            Reasoning::Effort(Effort::Low) => 2,
            Reasoning::ModelDefault | Reasoning::Effort(Effort::Medium) => 3,
            Reasoning::Effort(Effort::High) => 4,
            Reasoning::Effort(Effort::Xhigh) => 5,
            Reasoning::Effort(Effort::Max) => 6,
        }
    }
    let chosen = match definition {
        // `default` counts as `medium`: it cannot lift a child above an explicit lower ceiling.
        Some(own) if rank(own) <= rank(parent) => own,
        _ => parent,
    };
    (!chosen.is_default()).then_some(chosen)
}

/// What a stored (config or session) value that is no effort says: fixed text, never the
/// stored value, so a hand-edited file cannot put its own bytes into a diagnostic.
pub const INVALID_VALUE: &str = "not a valid effort value";

/// A string that is not a reasoning value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseReasoningError {
    given: String,
}

impl fmt::Display for ParseReasoningError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown effort '{}'; valid values: {REASONING_VALUES}",
            self.given
        )
    }
}

impl std::error::Error for ParseReasoningError {}

/// What the user asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Reasoning {
    /// Send nothing: the provider's own default.
    #[default]
    ModelDefault,
    /// Reasoning disabled.
    Off,
    Effort(Effort),
}

impl Reasoning {
    pub const fn as_str(self) -> &'static str {
        match self {
            Reasoning::ModelDefault => "default",
            Reasoning::Off => "off",
            Reasoning::Effort(effort) => effort.as_str(),
        }
    }

    pub fn is_default(self) -> bool {
        self == Reasoning::ModelDefault
    }
}

impl fmt::Display for Reasoning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Reasoning {
    type Err = ParseReasoningError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.trim();
        let lowered = text.to_ascii_lowercase();
        match lowered.as_str() {
            "default" => Ok(Reasoning::ModelDefault),
            "off" => Ok(Reasoning::Off),
            other => Effort::ALL
                .into_iter()
                .find(|effort| effort.as_str() == other)
                .map(Reasoning::Effort)
                .ok_or_else(|| ParseReasoningError {
                    given: text.to_owned(),
                }),
        }
    }
}

impl FromStr for Effort {
    type Err = ParseReasoningError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text.parse::<Reasoning>()? {
            Reasoning::Effort(effort) => Ok(effort),
            _ => Err(ParseReasoningError {
                given: text.trim().to_owned(),
            }),
        }
    }
}

impl Serialize for Reasoning {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Reasoning {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse()
            .map_err(|_| serde::de::Error::custom(INVALID_VALUE))
    }
}

impl Serialize for Effort {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Effort {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse()
            .map_err(|_| serde::de::Error::custom(INVALID_VALUE))
    }
}

/// A set of tiers, iterated weakest first.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct EffortSet(u8);

impl EffortSet {
    pub fn of(efforts: impl IntoIterator<Item = Effort>) -> Self {
        Self(efforts.into_iter().fold(0, |bits, e| bits | e.bit()))
    }

    pub fn contains(self, effort: Effort) -> bool {
        self.0 & effort.bit() != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn iter(self) -> impl Iterator<Item = Effort> {
        Effort::ALL.into_iter().filter(move |e| self.contains(*e))
    }

    pub fn lowest(self) -> Option<Effort> {
        self.iter().next()
    }
}

impl fmt::Debug for EffortSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl FromIterator<Effort> for EffortSet {
    fn from_iter<T: IntoIterator<Item = Effort>>(iter: T) -> Self {
        Self::of(iter)
    }
}

impl Serialize for EffortSet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

impl<'de> Deserialize<'de> for EffortSet {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self::of(Vec::<Effort>::deserialize(deserializer)?))
    }
}

/// How a provider that has more than one takes thinking on its wire. Part of the
/// capability fact so it is cached and published with the catalogue it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ThinkingMechanism {
    /// The model decides; the tier is a separate effort field.
    Adaptive,
    /// The caller gives a token budget.
    Manual,
}

/// What a model is known to do with reasoning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReasoningSupport {
    /// User-selectable tiers; empty = the model reasons but offers no choice.
    pub efforts: EffortSet,
    /// Display only; `None` = unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Effort>,
    /// `false` = mandatory reasoning.
    pub can_disable: bool,
    /// The wire mechanism, where the provider offers more than one (Anthropic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mechanism: Option<ThinkingMechanism>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ReasoningCapability {
    /// No layer said anything: NOT the same as `NonReasoning`.
    #[default]
    Unknown,
    NonReasoning,
    Reasoning(ReasoningSupport),
}

/// Where a capability fact came from, strongest first (D11 order, with the
/// learned layer a slot until Story 22.1b).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapabilitySource {
    Configured,
    Learned,
    Discovered,
    Bundled,
    /// An aggregator's claim (models.dev): never trusted alone to say a model
    /// does not reason, and outranked by the vendor's own documented facts.
    ThirdParty,
}

/// A capability with its provenance: what one catalogue layer says.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReasoningFact {
    pub capability: ReasoningCapability,
    pub source: CapabilitySource,
}

impl ReasoningFact {
    pub fn new(capability: ReasoningCapability, source: CapabilitySource) -> Self {
        Self { capability, source }
    }
}

/// `[models."<provider>/<model>"]`: the operator's own word on one model's
/// reasoning. It wins over every catalogue layer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelReasoningOverride {
    /// The selectable tiers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Vec<Effort>>,
    /// Whether reasoning can be switched off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub can_disable: Option<bool>,
    /// `false`: the model never reasons (wins over `effort`/`can_disable`).
    /// `true` asserts nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
}

impl ModelReasoningOverride {
    /// The fact to use for a model whose catalogue says `base`.
    pub fn apply(&self, base: Option<ReasoningFact>) -> Option<ReasoningFact> {
        if self.reasoning == Some(false) {
            return Some(ReasoningFact::new(
                ReasoningCapability::NonReasoning,
                CapabilitySource::Configured,
            ));
        }
        if self.effort.is_none() && self.can_disable.is_none() {
            return base;
        }
        let known = match base.map(|fact| fact.capability) {
            Some(ReasoningCapability::Reasoning(support)) => Some(support),
            _ => None,
        };
        // No tiers known anywhere: offer the trio every unknown model offers (D9).
        let efforts = match &self.effort {
            Some(list) => EffortSet::of(list.iter().copied()),
            None => known.map_or_else(
                || EffortSet::of([Effort::Low, Effort::Medium, Effort::High]),
                |support| support.efforts,
            ),
        };
        let can_disable = self
            .can_disable
            .or(known.map(|support| support.can_disable))
            .unwrap_or(false);
        Some(ReasoningFact::new(
            ReasoningCapability::Reasoning(ReasoningSupport {
                efforts,
                default: known.and_then(|support| support.default),
                can_disable,
                mechanism: known.and_then(|support| support.mechanism),
            }),
            CapabilitySource::Configured,
        ))
    }
}

/// Why the effective value differs from the requested one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Adjustment {
    /// The tier is not offered; the nearest offered one is used.
    Clamped { from: Effort, to: Effort },
    /// Reasoning is mandatory; `to` is what is used instead of off.
    CannotDisable { to: Reasoning },
    /// The model reasons but offers no selectable tier.
    NotSelectable,
    /// The model is known not to reason.
    NotApplicable,
    /// This provider's request cannot carry an effort yet (a later story's
    /// dialect); nothing is sent.
    NotYetSupported,
    /// The capability is unknown: the request is sent as asked.
    Unverified,
    /// The provider could not use the requested thinking for this request (no
    /// room under the output limit, or earlier thinking of an in-flight tool
    /// loop cannot be replayed to this model and account); it ran without.
    ThinkingSkipped,
    /// The provider rejected the request and listed the levels it takes; the
    /// nearest listed one was sent instead (Story 22.1b).
    ProviderListedLevels,
    /// The provider rejected the effort control itself; the request was sent
    /// without it (Story 22.1b).
    ProviderRejectedEffort,
}

impl Adjustment {
    /// A short, provider-independent reason.
    pub fn reason(self) -> &'static str {
        match self {
            Adjustment::Clamped { .. } => "the model does not offer that effort",
            Adjustment::CannotDisable { .. } => "the model always reasons and cannot turn it off",
            Adjustment::NotSelectable => "the model reasons but does not take an effort",
            Adjustment::NotApplicable => "the model does not reason",
            Adjustment::NotYetSupported => "effort is not supported for this provider yet",
            Adjustment::Unverified => "the model's effort support is not known; sent as asked",
            Adjustment::ProviderListedLevels => "the provider reported the levels it supports",
            Adjustment::ProviderRejectedEffort => {
                "the provider does not accept an effort for this model"
            }
            Adjustment::ThinkingSkipped => {
                "thinking could not be used for this request (no output room, or the earlier thinking of this tool loop cannot be replayed)"
            }
        }
    }
}

/// What a turn tells its observers about an adjusted effort: values and a
/// reason only, never a provider body.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningNotice {
    pub requested: Reasoning,
    pub effective: Reasoning,
    pub adjustment: Adjustment,
}

impl ReasoningNotice {
    /// One line for the TUI, `ask` stderr and ACP.
    pub fn text(&self) -> String {
        format!(
            "Effort {} requested, {} used: {}.",
            self.requested,
            self.effective,
            self.adjustment.reason()
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedReasoning {
    pub requested: Reasoning,
    pub effective: Reasoning,
    pub adjustment: Option<Adjustment>,
}

impl ResolvedReasoning {
    /// The notice to show, when the effective value differs from the request
    /// or is sent unverified.
    pub fn notice(&self) -> Option<ReasoningNotice> {
        self.adjustment.map(|adjustment| ReasoningNotice {
            requested: self.requested,
            effective: self.effective,
            adjustment,
        })
    }

    fn plain(requested: Reasoning, effective: Reasoning) -> Self {
        Self {
            requested,
            effective,
            adjustment: None,
        }
    }

    fn adjusted(requested: Reasoning, effective: Reasoning, adjustment: Adjustment) -> Self {
        Self {
            requested,
            effective,
            adjustment: Some(adjustment),
        }
    }
}

/// Resolve what to send for `requested` on a model with `capability`
/// (research §6.3). Runs after the effective model is chosen.
pub fn resolve_reasoning(
    requested: Reasoning,
    capability: &ReasoningCapability,
) -> ResolvedReasoning {
    use Reasoning::{Effort as Pick, ModelDefault, Off};
    if requested == ModelDefault {
        return ResolvedReasoning::plain(requested, ModelDefault);
    }
    let support = match capability {
        ReasoningCapability::Unknown => {
            return ResolvedReasoning::adjusted(requested, requested, Adjustment::Unverified);
        }
        // `Off` is already satisfied by a model that never reasons.
        ReasoningCapability::NonReasoning if requested == Off => {
            return ResolvedReasoning::plain(requested, ModelDefault);
        }
        ReasoningCapability::NonReasoning => {
            return ResolvedReasoning::adjusted(requested, ModelDefault, Adjustment::NotApplicable);
        }
        ReasoningCapability::Reasoning(support) => support,
    };
    match requested {
        ModelDefault => unreachable!("handled above"),
        Off if support.can_disable => ResolvedReasoning::plain(requested, Off),
        Off => {
            let to = support.efforts.lowest().map_or(ModelDefault, Pick);
            ResolvedReasoning::adjusted(requested, to, Adjustment::CannotDisable { to })
        }
        Pick(_) if support.efforts.is_empty() => {
            ResolvedReasoning::adjusted(requested, ModelDefault, Adjustment::NotSelectable)
        }
        Pick(effort) if support.efforts.contains(effort) => {
            ResolvedReasoning::plain(requested, requested)
        }
        Pick(effort) => {
            // Highest supported below the request, else the lowest above it.
            let to = support
                .efforts
                .iter()
                .filter(|e| *e < effort)
                .last()
                .or_else(|| support.efforts.iter().find(|e| *e > effort))
                .expect("a non-empty set has a tier below or above any tier");
            ResolvedReasoning::adjusted(
                requested,
                Pick(to),
                Adjustment::Clamped { from: effort, to },
            )
        }
    }
}

/// Resolve `requested` for a model whose catalogue fact is `catalogue`, after the
/// operator's override (if any) has had its say.
pub fn resolve_for_model(
    requested: Reasoning,
    catalogue: Option<ReasoningFact>,
    over: Option<&ModelReasoningOverride>,
) -> ResolvedReasoning {
    let fact = match over {
        Some(over) => over.apply(catalogue),
        None => catalogue,
    };
    // `off` is never acknowledged as already satisfied on an aggregator's word
    // alone: the user is told nothing was sent and why.
    if requested == Reasoning::Off
        && fact.is_some_and(|fact| {
            fact.source == CapabilitySource::ThirdParty
                && fact.capability == ReasoningCapability::NonReasoning
        })
    {
        return ResolvedReasoning::adjusted(
            requested,
            Reasoning::ModelDefault,
            Adjustment::NotApplicable,
        );
    }
    resolve_reasoning(
        requested,
        &fact.map_or(ReasoningCapability::Unknown, |fact| fact.capability),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn support(efforts: &[Effort], can_disable: bool) -> ReasoningCapability {
        ReasoningCapability::Reasoning(ReasoningSupport {
            efforts: EffortSet::of(efforts.iter().copied()),
            default: None,
            can_disable,
            mechanism: None,
        })
    }

    #[test]
    fn story22_1a_k1_every_spelling_parses_and_an_unknown_lists_the_valid_ones() {
        for (text, want) in [
            ("default", Reasoning::ModelDefault),
            ("off", Reasoning::Off),
            ("minimal", Reasoning::Effort(Effort::Minimal)),
            ("low", Reasoning::Effort(Effort::Low)),
            ("medium", Reasoning::Effort(Effort::Medium)),
            ("high", Reasoning::Effort(Effort::High)),
            ("xhigh", Reasoning::Effort(Effort::Xhigh)),
            ("max", Reasoning::Effort(Effort::Max)),
            (" HIGH ", Reasoning::Effort(Effort::High)),
        ] {
            assert_eq!(text.parse::<Reasoning>(), Ok(want), "{text}");
            assert_eq!(want.as_str().parse::<Reasoning>(), Ok(want));
        }
        let error = "turbo".parse::<Reasoning>().unwrap_err().to_string();
        assert!(
            error.contains("'turbo'") && error.contains(REASONING_VALUES),
            "{error}"
        );
        assert!(Effort::Low < Effort::Medium && Effort::Xhigh < Effort::Max);
        assert!("off".parse::<Effort>().is_err());
    }

    #[test]
    fn story22_1a_k1_serde_uses_the_config_spellings() {
        assert_eq!(
            serde_json::to_string(&Reasoning::Effort(Effort::Xhigh)).unwrap(),
            "\"xhigh\""
        );
        assert_eq!(
            serde_json::from_str::<Reasoning>("\"off\"").unwrap(),
            Reasoning::Off
        );
        assert!(serde_json::from_str::<Reasoning>("\"nope\"").is_err());
        let fact = ReasoningFact::new(
            support(&[Effort::Low, Effort::High], true),
            CapabilitySource::Bundled,
        );
        let back: ReasoningFact =
            serde_json::from_str(&serde_json::to_string(&fact).unwrap()).unwrap();
        assert_eq!(back, fact);
    }

    #[test]
    fn story22_1a_k1_resolver_rows() {
        use Effort::*;
        let lmh = support(&[Low, Medium, High], true);
        let mandatory = support(&[Medium, High], false);
        let unselectable = support(&[], true);
        let r = |requested, cap: &ReasoningCapability| resolve_reasoning(requested, cap);

        // ModelDefault is never adjusted, whatever the capability.
        for cap in [
            ReasoningCapability::Unknown,
            ReasoningCapability::NonReasoning,
            lmh,
        ] {
            assert_eq!(
                r(Reasoning::ModelDefault, &cap),
                ResolvedReasoning::plain(Reasoning::ModelDefault, Reasoning::ModelDefault)
            );
        }
        // Unknown: sent as asked, unverified.
        for ask in [Reasoning::Off, Reasoning::Effort(Max)] {
            let got = r(ask, &ReasoningCapability::Unknown);
            assert_eq!(
                (got.effective, got.adjustment),
                (ask, Some(Adjustment::Unverified))
            );
        }
        // NonReasoning: nothing sent; `off` is already satisfied.
        let got = r(Reasoning::Effort(High), &ReasoningCapability::NonReasoning);
        assert_eq!(
            (got.effective, got.adjustment),
            (Reasoning::ModelDefault, Some(Adjustment::NotApplicable))
        );
        let got = r(Reasoning::Off, &ReasoningCapability::NonReasoning);
        assert_eq!(
            (got.effective, got.adjustment),
            (Reasoning::ModelDefault, None)
        );
        // Supported tier passes through.
        let got = r(Reasoning::Effort(Medium), &lmh);
        assert_eq!(
            (got.effective, got.adjustment),
            (Reasoning::Effort(Medium), None)
        );
        // Unsupported tier: highest below first, else lowest above.
        let sparse = support(&[Low, High], true);
        let got = r(Reasoning::Effort(Medium), &sparse);
        assert_eq!(
            (got.effective, got.adjustment),
            (
                Reasoning::Effort(Low),
                Some(Adjustment::Clamped {
                    from: Medium,
                    to: Low
                })
            )
        );
        let got = r(Reasoning::Effort(Minimal), &sparse);
        assert_eq!(got.effective, Reasoning::Effort(Low));
        let got = r(Reasoning::Effort(Max), &sparse);
        assert_eq!(got.effective, Reasoning::Effort(High));
        let above = support(&[Medium, High], true);
        let got = r(Reasoning::Effort(Minimal), &above);
        assert_eq!(got.effective, Reasoning::Effort(Medium));
        // No selectable tier.
        let got = r(Reasoning::Effort(High), &unselectable);
        assert_eq!(
            (got.effective, got.adjustment),
            (Reasoning::ModelDefault, Some(Adjustment::NotSelectable))
        );
        // Off: honoured when allowed, otherwise the lowest tier (never ModelDefault
        // while a tier exists).
        let got = r(Reasoning::Off, &lmh);
        assert_eq!((got.effective, got.adjustment), (Reasoning::Off, None));
        let got = r(Reasoning::Off, &mandatory);
        assert_eq!(
            (got.effective, got.adjustment),
            (
                Reasoning::Effort(Medium),
                Some(Adjustment::CannotDisable {
                    to: Reasoning::Effort(Medium)
                })
            )
        );
        let bare = support(&[], false);
        let got = r(Reasoning::Off, &bare);
        assert_eq!(got.effective, Reasoning::ModelDefault);
        assert!(matches!(
            got.adjustment,
            Some(Adjustment::CannotDisable { .. })
        ));
    }

    #[test]
    fn story22_1a_k3_an_override_wins_and_keeps_what_it_does_not_name() {
        use Effort::*;
        let catalogue = Some(ReasoningFact::new(
            support(&[Low, Medium, High], true),
            CapabilitySource::Discovered,
        ));
        // `reasoning = false` beats every layer, including listed tiers.
        let off = ModelReasoningOverride {
            reasoning: Some(false),
            effort: Some(vec![High]),
            ..Default::default()
        };
        let got = resolve_for_model(Reasoning::Effort(High), catalogue, Some(&off));
        assert_eq!(
            (got.effective, got.adjustment),
            (Reasoning::ModelDefault, Some(Adjustment::NotApplicable))
        );
        // `effort = [..]` replaces the tiers; `can_disable` and the default survive.
        let tiers = ModelReasoningOverride {
            effort: Some(vec![Max]),
            ..Default::default()
        };
        let fact = tiers.apply(catalogue).unwrap();
        assert_eq!(fact.source, CapabilitySource::Configured);
        let ReasoningCapability::Reasoning(kept) = fact.capability else {
            panic!("an override with tiers reasons")
        };
        assert_eq!(kept.efforts, EffortSet::of([Max]));
        assert!(kept.can_disable);
        let got = resolve_for_model(Reasoning::Effort(High), catalogue, Some(&tiers));
        assert_eq!(got.effective, Reasoning::Effort(Max));
        // `can_disable` alone flips only that bit.
        let mandatory = ModelReasoningOverride {
            can_disable: Some(false),
            ..Default::default()
        };
        let got = resolve_for_model(Reasoning::Off, catalogue, Some(&mandatory));
        assert_eq!(got.effective, Reasoning::Effort(Low));
        // With no catalogue fact at all, the trio every unknown model offers.
        let got = resolve_for_model(Reasoning::Effort(Max), None, Some(&mandatory));
        assert_eq!(got.effective, Reasoning::Effort(High));
        // An override that says nothing leaves the catalogue alone.
        let silent = ModelReasoningOverride {
            reasoning: Some(true),
            ..Default::default()
        };
        assert_eq!(silent.apply(catalogue), catalogue);
        assert_eq!(silent.apply(None), None);
    }

    /// Story 22.5: a definition can lower or match the parent's request, never raise it, and a
    /// parent on the provider default keeps a definition at `medium` or below.
    #[test]
    fn story22_5_a_definition_never_raises_the_parents_request() {
        let high = Reasoning::Effort(Effort::High);
        let low = Reasoning::Effort(Effort::Low);
        let max = Reasoning::Effort(Effort::Max);
        assert_eq!(child_effort(high, None), Some(high), "inherits");
        assert_eq!(
            child_effort(Reasoning::ModelDefault, None),
            None,
            "default stays invisible"
        );
        assert_eq!(child_effort(high, Some(low)), Some(low), "lowers");
        assert_eq!(child_effort(high, Some(high)), Some(high));
        assert_eq!(
            child_effort(low, Some(max)),
            Some(low),
            "a workspace file cannot raise it"
        );
        assert_eq!(child_effort(Reasoning::ModelDefault, Some(max)), None);
        assert_eq!(
            child_effort(
                Reasoning::ModelDefault,
                Some(Reasoning::Effort(Effort::Medium))
            ),
            Some(Reasoning::Effort(Effort::Medium))
        );
        assert_eq!(
            child_effort(high, Some(Reasoning::ModelDefault)),
            None,
            "may ask for the default"
        );
        assert_eq!(
            child_effort(high, Some(Reasoning::Off)),
            Some(Reasoning::Off)
        );
        assert_eq!(
            child_effort(low, Some(Reasoning::ModelDefault)),
            Some(low),
            "`default` is not a way past an explicit low ceiling"
        );
        assert_eq!(
            child_effort(Reasoning::Off, Some(Reasoning::ModelDefault)),
            Some(Reasoning::Off)
        );
    }
}
