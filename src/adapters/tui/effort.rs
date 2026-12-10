//! The effort experience of the TUI (Story 22.2): the `/effort` panel's snapshot,
//! the status chip and the one place that turns an effort value into words.
//!
//! The requested effort belongs to the conversation (`Conversation.effort`, `None`
//! = the configured default). Nothing here stores it: every value shown is read
//! from the conversation and resolved for the model that will serve the next turn.
//!
//! The chip follows the ratified text-first scheme (UX addendum §4.1, owner ruling D5):
//! the word `effort` and a code `D/O/mi/L/M/H/XH/mx`, with the markers `*` adjusted,
//! `?` unverified, `-` not applicable and `>` next turn. Plain ASCII throughout.

use crate::domain::models::reasoning::{Adjustment, Effort, Reasoning, ResolvedReasoning};
use crate::domain::services::turn_reasoning::EffortOptions;

/// The full word of a value (config, CLI and wire spelling).
pub fn name(value: Reasoning) -> &'static str {
    value.as_str()
}

/// The compact status code of a value.
pub fn code(value: Reasoning) -> &'static str {
    match value {
        Reasoning::ModelDefault => "D",
        Reasoning::Off => "O",
        Reasoning::Effort(Effort::Minimal) => "mi",
        Reasoning::Effort(Effort::Low) => "L",
        Reasoning::Effort(Effort::Medium) => "M",
        Reasoning::Effort(Effort::High) => "H",
        Reasoning::Effort(Effort::Xhigh) => "XH",
        Reasoning::Effort(Effort::Max) => "mx",
    }
}

/// What the codes and markers mean, spelled out in the panel (and so in help).
pub const LEGEND: &str = "D default; O off; mi minimal; L low; M medium; H high; XH xhigh; mx max; * adjusted; ? unverified; - not applicable; > next turn";

/// One line on what a level does, relative to the model and never a promise.
pub fn describe(value: Reasoning) -> &'static str {
    match value {
        Reasoning::ModelDefault => "Let the model choose (not off)",
        Reasoning::Off => "Effort disabled",
        Reasoning::Effort(Effort::Minimal) => "Minimal effort",
        Reasoning::Effort(Effort::Low) => "Lower effort",
        Reasoning::Effort(Effort::Medium) => "Intermediate effort",
        Reasoning::Effort(Effort::High) => "Higher effort",
        Reasoning::Effort(Effort::Xhigh) => "Extra-high effort",
        Reasoning::Effort(Effort::Max) => "Maximum effort",
    }
}

/// Whether `adjustment` means the value used is not the value asked for.
fn changes_value(adjustment: Adjustment) -> bool {
    !matches!(adjustment, Adjustment::Unverified)
}

/// Payload of the `/effort` panel: a snapshot taken when it opens, so what the
/// user selects from is what they were shown.
#[derive(Debug, Clone, Default)]
pub struct EffortPanelState {
    /// `provider/model` the next turn will use.
    pub model: String,
    /// What the next turn asks for.
    pub requested: Reasoning,
    /// What the next turn would send, after the model's capability.
    pub effective: Reasoning,
    pub adjustment: Option<Adjustment>,
    /// The supported levels; `None` only before the panel opens.
    pub options: Option<EffortOptions>,
    /// Index into the options' levels.
    pub selected: usize,
    /// The request of the turn that is running, when one is: a change waits for the next.
    pub running_turn: Option<Reasoning>,
}

impl EffortPanelState {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn levels(&self) -> &[Reasoning] {
        self.options
            .as_ref()
            .map_or(&[][..], |options| options.levels.as_slice())
    }

    pub fn selected_value(&self) -> Option<Reasoning> {
        self.levels().get(self.selected).copied()
    }

    /// Move the selection by `delta`, wrapping.
    pub fn navigate(&mut self, delta: isize) {
        let count = self.levels().len();
        if count > 0 {
            self.selected = (self.selected as isize + delta).rem_euclid(count as isize) as usize;
        }
    }
}

/// The facts the cached view depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewFacts {
    pub conversation: String,
    /// The conversation's own choice (`None` = follow the configured default).
    pub own: Option<Reasoning>,
    pub configured: Reasoning,
    pub provider: String,
    pub model: String,
    /// The request of this conversation's latest dispatched turn.
    pub sent: Option<Reasoning>,
    pub running: bool,
}

/// What the status row and the panel read about the next turn, cached against
/// the facts that change it.
#[derive(Debug, Clone, Default)]
pub struct EffortView {
    facts: Option<ViewFacts>,
    pub requested: Reasoning,
    pub effective: Reasoning,
    pub adjustment: Option<Adjustment>,
    /// Why only `default` can be offered on this model, when that is so.
    pub limit: Option<Adjustment>,
}

impl EffortView {
    /// Forget the cache: a catalogue refresh can change the capability.
    pub fn invalidate(&mut self) {
        self.facts = None;
    }

    /// `true` when the stored resolution answers for exactly these facts.
    pub fn is_current(&self, facts: &ViewFacts) -> bool {
        self.facts.as_ref() == Some(facts)
    }

    pub fn store(
        &mut self,
        facts: ViewFacts,
        resolved: ResolvedReasoning,
        limit: Option<Adjustment>,
    ) {
        self.facts = Some(facts);
        self.requested = resolved.requested;
        self.effective = resolved.effective;
        self.adjustment = resolved.adjustment;
        self.limit = limit;
    }

    /// The status chip, or `None` before anything was resolved (the attached host
    /// has no authoritative state to show).
    pub fn chip(&self) -> Option<EffortChip> {
        let facts = self.facts.as_ref()?;
        Some(EffortChip {
            requested: self.requested,
            effective: self.effective,
            adjustment: self.adjustment,
            limit: self.limit,
            sent: facts.sent == Some(self.requested),
            current: facts
                .running
                .then_some(facts.sent)
                .flatten()
                .filter(|running| *running != self.requested),
        })
    }
}

/// The status-row chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffortChip {
    pub requested: Reasoning,
    pub effective: Reasoning,
    pub adjustment: Option<Adjustment>,
    pub limit: Option<Adjustment>,
    /// The latest dispatched turn carried this request.
    pub sent: bool,
    /// The running turn's request, when the next turn will differ (`>`).
    pub current: Option<Reasoning>,
}

impl EffortChip {
    /// The compact form: `effort H`, `effort XH*`, `effort L?>`, `effort -`.
    pub fn compact(&self) -> String {
        let explicit = !self.requested.is_default();
        let pending = if self.current.is_some() { ">" } else { "" };
        match self.limit {
            Some(Adjustment::NotApplicable) => "effort -".to_owned(),
            Some(_) => format!("effort D{}{pending}", if explicit { "*" } else { "" }),
            None => {
                let adjusted = self.adjustment.is_some_and(changes_value);
                let unverified = self.adjustment == Some(Adjustment::Unverified);
                format!(
                    "effort {}{}{}{pending}",
                    code(self.effective),
                    if adjusted { "*" } else { "" },
                    if unverified { "?" } else { "" },
                )
            }
        }
    }

    /// The full-word form for a wide row and plain readers.
    pub fn wide(&self) -> String {
        let mut text = match self.limit {
            Some(Adjustment::NotApplicable) => {
                return "effort n/a (non-reasoning model)".to_owned();
            }
            Some(Adjustment::NotYetSupported) => "effort not wired".to_owned(),
            Some(_) => "effort model default (not adjustable)".to_owned(),
            None => match self.adjustment {
                Some(adjustment) if changes_value(adjustment) => format!(
                    "effort {} -> {}*",
                    name(self.requested),
                    name(self.effective)
                ),
                Some(_) => format!(
                    "effort {} {}, unverified",
                    name(self.effective),
                    if self.sent { "sent" } else { "selected" }
                ),
                None => format!("effort {}", name(self.effective)),
            },
        };
        if let Some(current) = self.current {
            text.push_str(&format!(" next turn; current {}", name(current)));
        }
        text
    }
}

/// What a change tells the user, once: `(is_warning, text)`.
pub fn change_notice(resolved: &ResolvedReasoning, running: Option<Reasoning>) -> (bool, String) {
    let requested = name(resolved.requested);
    match resolved.adjustment {
        Some(Adjustment::Clamped { from, to }) => (
            true,
            format!("Effort {from} -> {to}: unsupported by this model."),
        ),
        Some(Adjustment::CannotDisable { to }) => (
            true,
            format!(
                "Effort off -> {}: this model cannot disable effort.",
                name(to)
            ),
        ),
        Some(Adjustment::NotApplicable) => (
            false,
            "No effort control on this model; chat is unchanged.".to_owned(),
        ),
        Some(Adjustment::NotSelectable) => (
            false,
            format!("Effort: {requested} is saved; this model takes no effort setting."),
        ),
        Some(Adjustment::NotYetSupported) => (
            false,
            format!("Effort: {requested} is saved; effort is not wired for this provider yet."),
        ),
        Some(Adjustment::Unverified) => (
            false,
            format!("Effort: {requested}, unverified; next turn."),
        ),
        // A request-time outcome (shown once per loop by the provider), never a
        // change result; the same fixed reason as the CLI and ACP notices.
        Some(
            adjustment @ (Adjustment::ThinkingSkipped
            | Adjustment::ProviderListedLevels
            | Adjustment::ProviderRejectedEffort),
        ) => (
            false,
            format!("Effort {requested}: {}.", adjustment.reason()),
        ),
        None => match running.filter(|current| *current != resolved.requested) {
            Some(current) => (
                false,
                format!("Effort: {requested} next turn; current {}.", name(current)),
            ),
            None => (false, format!("Effort: {requested}.")),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIGH: Reasoning = Reasoning::Effort(Effort::High);
    const MEDIUM: Reasoning = Reasoning::Effort(Effort::Medium);

    fn facts(own: Option<Reasoning>, sent: Option<Reasoning>, running: bool) -> ViewFacts {
        ViewFacts {
            conversation: "c".into(),
            own,
            configured: Reasoning::ModelDefault,
            provider: "p".into(),
            model: "m".into(),
            sent,
            running,
        }
    }

    fn resolved(
        requested: Reasoning,
        effective: Reasoning,
        adjustment: Option<Adjustment>,
    ) -> ResolvedReasoning {
        ResolvedReasoning {
            requested,
            effective,
            adjustment,
        }
    }

    fn chip(
        facts: ViewFacts,
        resolved: ResolvedReasoning,
        limit: Option<Adjustment>,
    ) -> EffortChip {
        let mut view = EffortView::default();
        view.store(facts, resolved, limit);
        view.chip().expect("a resolved view has a chip")
    }

    #[test]
    fn story22_2_every_value_has_its_ratified_code() {
        let codes: Vec<_> = [Reasoning::ModelDefault, Reasoning::Off]
            .into_iter()
            .chain(Effort::ALL.into_iter().map(Reasoning::Effort))
            .map(code)
            .collect();
        assert_eq!(codes, ["D", "O", "mi", "L", "M", "H", "XH", "mx"]);
        for token in ["D default", "O off", "mi minimal", "XH xhigh", "mx max"] {
            assert!(LEGEND.contains(token), "{token}");
        }
    }

    #[test]
    fn story22_2_nothing_resolved_means_no_chip_and_a_default_session_says_effort_d() {
        assert_eq!(EffortView::default().chip(), None);
        let default = chip(
            facts(None, None, false),
            resolved(Reasoning::ModelDefault, Reasoning::ModelDefault, None),
            None,
        );
        assert_eq!(default.compact(), "effort D");
        assert_eq!(default.wide(), "effort default");
    }

    #[test]
    fn story22_2_the_chip_marks_adjusted_unverified_and_not_applicable_apart() {
        let plain = chip(
            facts(Some(HIGH), None, false),
            resolved(HIGH, HIGH, None),
            None,
        );
        assert_eq!(
            (plain.compact().as_str(), plain.wide().as_str()),
            ("effort H", "effort high")
        );
        let clamped = chip(
            facts(Some(Reasoning::Effort(Effort::Xhigh)), None, false),
            resolved(
                Reasoning::Effort(Effort::Xhigh),
                HIGH,
                Some(Adjustment::Clamped {
                    from: Effort::Xhigh,
                    to: Effort::High,
                }),
            ),
            None,
        );
        assert_eq!(clamped.compact(), "effort H*");
        assert_eq!(clamped.wide(), "effort xhigh -> high*");
        let unverified = resolved(HIGH, HIGH, Some(Adjustment::Unverified));
        let selected = chip(facts(Some(HIGH), None, false), unverified, None);
        assert_eq!(selected.compact(), "effort H?");
        assert_eq!(selected.wide(), "effort high selected, unverified");
        let sent = chip(facts(Some(HIGH), Some(HIGH), false), unverified, None);
        assert_eq!(sent.wide(), "effort high sent, unverified");
        let none = chip(
            facts(Some(HIGH), None, false),
            resolved(
                HIGH,
                Reasoning::ModelDefault,
                Some(Adjustment::NotApplicable),
            ),
            Some(Adjustment::NotApplicable),
        );
        assert_eq!(none.compact(), "effort -");
        assert_eq!(none.wide(), "effort n/a (non-reasoning model)");
        // A non-reasoning model is `-` even while the request is the provider's own.
        let quiet = chip(
            facts(None, None, false),
            resolved(Reasoning::ModelDefault, Reasoning::ModelDefault, None),
            Some(Adjustment::NotApplicable),
        );
        assert_eq!(quiet.compact(), "effort -");
        let fixed = chip(
            facts(Some(HIGH), None, false),
            resolved(
                HIGH,
                Reasoning::ModelDefault,
                Some(Adjustment::NotSelectable),
            ),
            Some(Adjustment::NotSelectable),
        );
        assert_eq!(fixed.compact(), "effort D*");
        assert_eq!(fixed.wide(), "effort model default (not adjustable)");
        let unwired = chip(
            facts(Some(HIGH), None, false),
            resolved(
                HIGH,
                Reasoning::ModelDefault,
                Some(Adjustment::NotYetSupported),
            ),
            Some(Adjustment::NotYetSupported),
        );
        assert_eq!(unwired.wide(), "effort not wired");
        for text in [
            plain.compact(),
            clamped.wide(),
            selected.wide(),
            none.wide(),
            fixed.compact(),
        ] {
            assert!(text.is_ascii(), "{text}");
        }
    }

    #[test]
    fn story22_2_a_running_turn_at_another_effort_makes_the_next_turns_value_pending() {
        let running = facts(Some(HIGH), Some(MEDIUM), true);
        let pending = chip(running.clone(), resolved(HIGH, HIGH, None), None);
        assert_eq!(pending.compact(), "effort H>");
        assert_eq!(pending.wide(), "effort high next turn; current medium");
        // Markers compose: a pending unverified value.
        let composed = chip(
            running,
            resolved(HIGH, HIGH, Some(Adjustment::Unverified)),
            None,
        );
        assert_eq!(composed.compact(), "effort H?>");
        // The same request as the running turn's pends nothing; an idle chat pends nothing.
        for settled in [
            facts(Some(HIGH), Some(HIGH), true),
            facts(Some(HIGH), Some(MEDIUM), false),
        ] {
            assert_eq!(
                chip(settled, resolved(HIGH, HIGH, None), None).compact(),
                "effort H"
            );
        }
        // Switching back to the provider's own while one runs: still pending.
        let back = chip(
            facts(Some(Reasoning::ModelDefault), Some(HIGH), true),
            resolved(Reasoning::ModelDefault, Reasoning::ModelDefault, None),
            None,
        );
        assert_eq!(back.compact(), "effort D>");
    }

    #[test]
    fn story22_2_the_view_cache_is_keyed_by_every_fact_that_changes_the_result() {
        let mut view = EffortView::default();
        let base = facts(None, None, false);
        assert!(!view.is_current(&base));
        view.store(base.clone(), resolved(HIGH, HIGH, None), None);
        assert!(view.is_current(&base));
        let changed = [
            ViewFacts {
                conversation: "d".into(),
                ..base.clone()
            },
            ViewFacts {
                own: Some(Reasoning::Off),
                ..base.clone()
            },
            ViewFacts {
                configured: Reasoning::Off,
                ..base.clone()
            },
            ViewFacts {
                provider: "q".into(),
                ..base.clone()
            },
            ViewFacts {
                model: "n".into(),
                ..base.clone()
            },
            ViewFacts {
                sent: Some(HIGH),
                ..base.clone()
            },
            ViewFacts {
                running: true,
                ..base.clone()
            },
        ];
        for stale in changed {
            assert!(!view.is_current(&stale), "{stale:?}");
        }
        view.invalidate();
        assert!(!view.is_current(&base));
    }

    #[test]
    fn story22_2_change_notices_follow_the_ratified_copy() {
        let notice = |resolved: ResolvedReasoning, running| change_notice(&resolved, running);
        assert_eq!(
            notice(resolved(HIGH, HIGH, None), None),
            (false, "Effort: high.".to_owned())
        );
        assert_eq!(
            notice(resolved(HIGH, HIGH, None), Some(MEDIUM)),
            (false, "Effort: high next turn; current medium.".to_owned())
        );
        assert_eq!(
            notice(resolved(HIGH, HIGH, Some(Adjustment::Unverified)), None),
            (false, "Effort: high, unverified; next turn.".to_owned())
        );
        assert_eq!(
            notice(
                resolved(
                    Reasoning::Effort(Effort::Xhigh),
                    HIGH,
                    Some(Adjustment::Clamped {
                        from: Effort::Xhigh,
                        to: Effort::High
                    })
                ),
                None
            ),
            (
                true,
                "Effort xhigh -> high: unsupported by this model.".to_owned()
            )
        );
        assert_eq!(
            notice(
                resolved(
                    Reasoning::Off,
                    Reasoning::Effort(Effort::Low),
                    Some(Adjustment::CannotDisable {
                        to: Reasoning::Effort(Effort::Low)
                    })
                ),
                None
            ),
            (
                true,
                "Effort off -> low: this model cannot disable effort.".to_owned()
            )
        );
        assert_eq!(
            notice(
                resolved(
                    HIGH,
                    Reasoning::ModelDefault,
                    Some(Adjustment::NotApplicable)
                ),
                None
            )
            .1,
            "No effort control on this model; chat is unchanged."
        );
    }
}
