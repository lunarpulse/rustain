//! Effort handlers — Story 22.2 (`/effort`, the panel, `Ctrl+X f`, the status chip).
//!
//! The requested effort is the conversation's (`Conversation.effort`); the event
//! loop owns writing it (and saving it). This module reads it, resolves it for
//! the model that will serve the next turn through the one domain resolver
//! (`turn_reasoning`), and builds what the panel, the chip and the notices say.
//! The wire never sees anything from here.

use crate::adapters::tui::effort::{EffortPanelState, ViewFacts, change_notice, name};
use crate::adapters::tui::notifications::{self, NoticeSource};
use crate::adapters::tui::presentation::{Surface, reducer};
use crate::adapters::tui::state::TuiState;
use crate::domain::models::reasoning::{
    Adjustment, REASONING_VALUES, Reasoning, ResolvedReasoning,
};
use crate::domain::models::{AppConfig, Conversation};
use crate::domain::ports::ProviderInfoPort;
use crate::domain::services::turn_reasoning::{
    EffortOptions, effort_options, resolve_listed, resolve_requested,
};

/// The model the next turn will use, as the TUI selects it.
fn next_model<'a>(state: &'a TuiState, config: &'a AppConfig) -> &'a str {
    state.selected_model.as_deref().unwrap_or(&config.model)
}

/// What the next turn will ask for.
pub fn requested(conversation: &Conversation, config: &AppConfig) -> Reasoning {
    conversation.effort.unwrap_or(config.effort)
}

/// The request of this conversation's running turn, when one runs.
fn running_request(
    state: &TuiState,
    conversation: &Conversation,
    turn_running: bool,
) -> Option<Reasoning> {
    turn_running
        .then(|| state.turn_effort.get(&conversation.id).copied())
        .flatten()
}

/// The resolution of `value` for the next turn's model on the active provider.
fn resolve(
    state: &TuiState,
    info: &dyn ProviderInfoPort,
    config: &AppConfig,
    value: Reasoning,
) -> ResolvedReasoning {
    let model = next_model(state, config);
    match info.get_provider(&info.active_delegate_id()) {
        Some(provider) => resolve_requested(value, config, provider.as_ref(), model),
        None => ResolvedReasoning {
            requested: value,
            effective: value,
            adjustment: None,
        },
    }
}

/// The values offered for the next turn's model.
fn options(state: &TuiState, info: &dyn ProviderInfoPort, config: &AppConfig) -> EffortOptions {
    let model = next_model(state, config);
    match info.get_provider(&info.active_delegate_id()) {
        Some(provider) => effort_options(config, provider.as_ref(), model),
        None => EffortOptions {
            levels: vec![Reasoning::ModelDefault],
            known: true,
            limit: None,
        },
    }
}

/// Bring the cached view (the status chip) up to date for the active
/// conversation; cheap when nothing it depends on changed.
pub fn refresh_view(
    state: &mut TuiState,
    info: &dyn ProviderInfoPort,
    config: &AppConfig,
    conversation: &Conversation,
    turn_running: bool,
) {
    let facts = ViewFacts {
        conversation: conversation.id.clone(),
        own: conversation.effort,
        configured: config.effort,
        provider: info.active_delegate_id(),
        model: next_model(state, config).to_owned(),
        sent: state.turn_effort.get(&conversation.id).copied(),
        running: turn_running,
    };
    if state.effort_view.is_current(&facts) {
        return;
    }
    let resolved = resolve(state, info, config, requested(conversation, config));
    let limit = options(state, info, config).limit;
    state.effort_view.store(facts, resolved, limit);
    // An open panel follows the facts (a running turn, a catalogue refresh, a model switch).
    if state.effort_panel.options.is_some()
        && crate::adapters::tui::presentation::is_open(state, Surface::EffortPanel)
    {
        snapshot(state, info, config, conversation, turn_running);
    }
}

/// Fill the model selector's "effort if selected" lines for the conversation's
/// current request: nothing while the effort is the provider's own.
pub fn fill_preview(state: &mut TuiState, info: &dyn ProviderInfoPort, config: &AppConfig) {
    let requested = state.effort_view.requested;
    let mut preview = std::collections::HashMap::new();
    if !requested.is_default() {
        for column in &state.model_selector.columns {
            let Some(provider) = info.get_provider(&column.provider_id) else {
                continue;
            };
            for model in &column.models {
                let resolved = resolve_listed(requested, config, provider.as_ref(), model);
                preview.insert(
                    (column.provider_id.clone(), model.model_id.clone()),
                    preview_text(&resolved, model),
                );
            }
        }
    }
    state.model_selector.effort_preview = preview;
}

/// What the highlighted model would do with the request.
pub fn preview_text(
    resolved: &ResolvedReasoning,
    model: &crate::domain::models::provider::ModelDescriptor,
) -> String {
    use crate::domain::models::reasoning::ReasoningCapability;
    let (requested, effective) = (name(resolved.requested), name(resolved.effective));
    match resolved.adjustment {
        Some(Adjustment::NotApplicable) => {
            format!(
                "Effort if selected: n/a (non-reasoning). Saved request {requested} is retained."
            )
        }
        Some(Adjustment::NotSelectable) => format!(
            "Effort if selected: default (this model takes no effort setting). Saved request {requested} is retained."
        ),
        Some(Adjustment::NotYetSupported) => format!(
            "Effort if selected: default (effort is not wired for this provider yet). Saved request {requested} is retained."
        ),
        Some(Adjustment::Unverified) => {
            format!("Effort if selected: {effective}? (would send {effective}, unverified)")
        }
        Some(_) => {
            let mut text = format!("Effort if selected: {effective}* (requested {requested}).");
            if let Some(ReasoningCapability::Reasoning(support)) =
                model.reasoning.map(|fact| fact.capability)
            {
                let tiers: Vec<_> = support.efforts.iter().map(|tier| tier.as_str()).collect();
                if !tiers.is_empty() {
                    text.push_str(&format!(" Supports {}.", tiers.join(", ")));
                }
            }
            text
        }
        None => format!("Effort if selected: {effective}."),
    }
}

/// A provider- or config-controlled name as one plain display line of at most `max` cells:
/// control characters and line breaks never reach the terminal, and a long one is clipped.
pub fn display_line(text: &str, max: usize) -> String {
    let clean: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let clean = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::adapters::tui::text_geometry::ellipsize(&clean, max, "...").into_owned()
}

/// Open `/effort`, or refresh it in place when it is already open.
pub fn open_panel(
    state: &mut TuiState,
    info: &dyn ProviderInfoPort,
    config: &AppConfig,
    conversation: &Conversation,
    turn_running: bool,
) {
    reducer::open(state, Surface::EffortPanel);
    if !reducer::initialize_surface(state, Surface::EffortPanel) {
        return;
    }
    snapshot(state, info, config, conversation, turn_running);
}

/// Re-read the panel's facts (after a change made from another surface).
pub fn snapshot(
    state: &mut TuiState,
    info: &dyn ProviderInfoPort,
    config: &AppConfig,
    conversation: &Conversation,
    turn_running: bool,
) {
    let value = requested(conversation, config);
    let resolved = resolve(state, info, config, value);
    let options = options(state, info, config);
    // The cursor stays on the level it was on (by value) when the facts change under it.
    let kept = state.effort_panel.selected_value();
    let selected = [kept, Some(value)]
        .into_iter()
        .flatten()
        .find_map(|wanted| options.levels.iter().position(|level| *level == wanted))
        .unwrap_or(0);
    state.effort_panel = EffortPanelState {
        model: display_line(
            &format!(
                "{}/{}",
                info.active_delegate_id(),
                next_model(state, config)
            ),
            60,
        ),
        requested: resolved.requested,
        effective: resolved.effective,
        adjustment: resolved.adjustment,
        options: Some(options),
        selected,
        running_turn: running_request(state, conversation, turn_running),
    };
    state.needs_redraw = true;
}

/// The value after the current one in the supported levels (the `Ctrl+X f`
/// forward cycle), or why nothing can change. A request the model does not
/// offer advances from the value it resolves to; an unknown model's value outside
/// its provisional ladder lands on `default`.
pub fn next_in_cycle(
    state: &TuiState,
    info: &dyn ProviderInfoPort,
    config: &AppConfig,
    conversation: &Conversation,
) -> Result<Reasoning, String> {
    let options = options(state, info, config);
    if let Some(limit) = options.limit {
        return Err(match limit {
            Adjustment::NotApplicable => "No effort control on this model; chat is unchanged.",
            Adjustment::NotSelectable => "This model takes no effort setting; chat is unchanged.",
            _ => "Effort is not wired for this provider yet.",
        }
        .to_owned());
    }
    let current = requested(conversation, config);
    let from = options
        .levels
        .iter()
        .position(|level| *level == current)
        .or_else(|| {
            let effective = resolve(state, info, config, current).effective;
            options.levels.iter().position(|level| *level == effective)
        });
    let next = from.map_or(0, |index| (index + 1) % options.levels.len());
    Ok(options.levels[next])
}

/// Parse the argument of `/effort <value>`: enum values only.
pub fn parse_argument(args: &str) -> Option<Reasoning> {
    args.trim().parse::<Reasoning>().ok()
}

/// The refusal of a value that is no effort: the valid ones, never the input.
pub fn unknown_value_notice() -> String {
    format!("Unknown effort value. Valid values: {REASONING_VALUES}. /effort opens the panel.")
}

/// Tell the user, once, what a change did: call after the conversation holds the
/// new value.
pub fn announce(
    state: &mut TuiState,
    info: &dyn ProviderInfoPort,
    config: &AppConfig,
    conversation: &Conversation,
    turn_running: bool,
) {
    let resolved = resolve(state, info, config, requested(conversation, config));
    let (warn, text) = change_notice(
        &resolved,
        running_request(state, conversation, turn_running),
    );
    if warn {
        notifications::warning(state, NoticeSource::Model, text);
    } else {
        notifications::info(state, NoticeSource::Model, text);
    }
    if crate::adapters::tui::presentation::is_open(state, Surface::EffortPanel) {
        snapshot(state, info, config, conversation, turn_running);
    }
    state.needs_redraw = true;
}

/// `/effort forget`: drop what a provider's rejections taught about the next turn's
/// model on the active endpoint and credential (Story 22.4). The notice is fixed
/// text; the cached chip is recomputed against the catalogue below the learned layer.
pub fn forget_learned(state: &mut TuiState, info: &dyn ProviderInfoPort, config: &AppConfig) {
    let model = next_model(state, config).to_owned();
    let held = info
        .get_provider(&info.active_delegate_id())
        .is_some_and(|provider| {
            let delegate = provider.delegate(None);
            let serving: &dyn crate::domain::ports::StreamingProvider =
                delegate.as_deref().unwrap_or(provider.as_ref());
            serving.forget_learned_effort(&model)
        });
    state.effort_view.invalidate();
    notifications::info(
        state,
        NoticeSource::Model,
        if held {
            "Forgot what was learned about this model's effort."
        } else {
            "Nothing was learned about this model's effort."
        }
        .to_owned(),
    );
    state.needs_redraw = true;
}

/// Say why `Ctrl+X f` / `/effort` changed nothing.
pub fn refuse(state: &mut TuiState, message: String) {
    notifications::info(state, NoticeSource::Model, message);
}

/// A value that is no effort changes nothing and says so as a warning.
pub fn refuse_value(state: &mut TuiState) {
    notifications::warning(state, NoticeSource::Model, unknown_value_notice());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::models::provider::ModelDescriptor;
    use crate::domain::models::reasoning::{
        CapabilitySource, Effort, EffortSet, ReasoningCapability, ReasoningFact, ReasoningSupport,
    };
    use crate::domain::ports::StreamingProvider;
    use crate::domain::services::turn_reasoning::test_support::ScriptedInfo as Info;
    use std::sync::Arc;

    fn provider(fact: Option<ReasoningFact>) -> Arc<dyn StreamingProvider> {
        crate::domain::services::turn_reasoning::test_support::provider("prov", "m", None, fact)
    }

    fn tiers(efforts: &[Effort], can_disable: bool) -> ReasoningFact {
        ReasoningFact::new(
            ReasoningCapability::Reasoning(ReasoningSupport {
                efforts: EffortSet::of(efforts.iter().copied()),
                default: None,
                can_disable,
                mechanism: None,
            }),
            CapabilitySource::Bundled,
        )
    }

    fn config_with_model() -> AppConfig {
        AppConfig {
            model: "m".into(),
            ..AppConfig::default()
        }
    }

    const HIGH: Reasoning = Reasoning::Effort(Effort::High);

    fn cycle_from(
        info: &Info,
        config: &AppConfig,
        start: Option<Reasoning>,
        steps: usize,
    ) -> Vec<&'static str> {
        let state = TuiState::new(80, 24);
        let mut conversation = Conversation {
            effort: start,
            ..Conversation::default()
        };
        (0..steps)
            .map(|_| {
                let next = next_in_cycle(&state, info, config, &conversation).expect("next");
                conversation.effort = Some(next);
                next.as_str()
            })
            .collect()
    }

    #[test]
    fn story22_2_the_cycle_walks_the_supported_levels_and_wraps_to_default() {
        let info = Info {
            provider: provider(Some(tiers(&[Effort::Low, Effort::High], true))),
        };
        assert_eq!(
            cycle_from(&info, &config_with_model(), None, 5),
            ["off", "low", "high", "default", "off"]
        );
        // A mandatory-effort model has no `off`; one tier is `default -> high -> default`.
        let mandatory = Info {
            provider: provider(Some(tiers(
                &[Effort::Low, Effort::Medium, Effort::High],
                false,
            ))),
        };
        assert_eq!(
            cycle_from(&mandatory, &config_with_model(), None, 5),
            ["low", "medium", "high", "default", "low"]
        );
        let single = Info {
            provider: provider(Some(tiers(&[Effort::High], false))),
        };
        assert_eq!(
            cycle_from(&single, &config_with_model(), None, 3),
            ["high", "default", "high"]
        );
    }

    #[test]
    fn story22_2_a_request_the_model_lacks_advances_from_the_value_it_resolves_to() {
        let info = Info {
            provider: provider(Some(tiers(
                &[Effort::Low, Effort::Medium, Effort::High],
                false,
            ))),
        };
        let config = config_with_model();
        // xhigh clamps to high; the next press is `default`, the end of the ladder.
        assert_eq!(
            cycle_from(&info, &config, Some(Reasoning::Effort(Effort::Xhigh)), 1),
            ["default"]
        );
        // off on a mandatory model resolves to low; the next press is medium.
        assert_eq!(
            cycle_from(&info, &config, Some(Reasoning::Off), 1),
            ["medium"]
        );
        // An unknown model: a typed value outside its provisional ladder lands on default.
        let unknown = Info {
            provider: provider(None),
        };
        assert_eq!(
            cycle_from(&unknown, &config, Some(Reasoning::Effort(Effort::Max)), 2),
            ["default", "low"]
        );
    }

    #[test]
    fn story22_2_an_unknown_model_offers_the_trio_and_a_known_one_only_its_tiers() {
        let state = TuiState::new(80, 24);
        let config = config_with_model();
        let unknown = Info {
            provider: provider(None),
        };
        let options = options(&state, &unknown, &config);
        assert_eq!(
            options
                .levels
                .iter()
                .map(|level| level.as_str())
                .collect::<Vec<_>>(),
            ["default", "low", "medium", "high"]
        );
        assert!(!options.known);
        let mandatory = Info {
            provider: provider(Some(tiers(&[Effort::Medium, Effort::High], false))),
        };
        let options = super::options(&state, &mandatory, &config);
        assert_eq!(
            options
                .levels
                .iter()
                .map(|level| level.as_str())
                .collect::<Vec<_>>(),
            ["default", "medium", "high"],
            "no `off` on a model that cannot disable reasoning, and no tier it lacks"
        );
        assert!(options.known);
    }

    #[test]
    fn story22_2_a_model_that_does_not_reason_cannot_be_cycled_and_says_why() {
        let info = Info {
            provider: provider(Some(ReasoningFact::new(
                ReasoningCapability::NonReasoning,
                CapabilitySource::Bundled,
            ))),
        };
        let state = TuiState::new(80, 24);
        let error = next_in_cycle(
            &state,
            &info,
            &config_with_model(),
            &Conversation::default(),
        )
        .expect_err("nothing to cycle");
        assert_eq!(error, "No effort control on this model; chat is unchanged.");
    }

    #[test]
    fn story22_2_the_conversations_choice_wins_over_the_configured_default() {
        let config = AppConfig {
            effort: HIGH,
            ..config_with_model()
        };
        let mut conversation = Conversation::default();
        assert_eq!(requested(&conversation, &config), HIGH);
        conversation.effort = Some(Reasoning::ModelDefault);
        assert_eq!(requested(&conversation, &config), Reasoning::ModelDefault);
    }

    #[test]
    fn story22_2_the_panel_snapshot_marks_the_current_value_and_the_view_follows_the_model() {
        let info = Info {
            provider: provider(Some(tiers(&[Effort::Low, Effort::High], true))),
        };
        let mut state = TuiState::new(80, 24);
        let config = config_with_model();
        let conversation = Conversation {
            effort: Some(HIGH),
            ..Conversation::default()
        };
        open_panel(&mut state, &info, &config, &conversation, false);
        let panel = &state.effort_panel;
        assert_eq!(panel.model, "prov/m");
        assert_eq!(panel.selected_value(), Some(HIGH));
        assert_eq!(panel.effective, HIGH);
        refresh_view(&mut state, &info, &config, &conversation, false);
        assert_eq!(
            state.effort_view.chip().expect("chip").compact(),
            "effort H"
        );
        // The same conversation on a model that lacks the tier: the next turn clamps.
        let narrow = Info {
            provider: provider(Some(tiers(&[Effort::Low], true))),
        };
        refresh_view(&mut state, &narrow, &config, &conversation, false);
        assert_eq!(
            state.effort_view.chip().expect("chip").compact(),
            "effort H",
            "cached until a fact changes"
        );
        state.effort_view.invalidate();
        refresh_view(&mut state, &narrow, &config, &conversation, false);
        assert_eq!(
            state.effort_view.chip().expect("chip").compact(),
            "effort L*"
        );
    }

    #[test]
    fn story22_2_a_running_turn_keeps_its_effort_and_the_chip_points_at_the_next_turns() {
        let info = Info {
            provider: provider(Some(tiers(
                &[Effort::Low, Effort::Medium, Effort::High],
                true,
            ))),
        };
        let mut state = TuiState::new(80, 24);
        let config = config_with_model();
        let mut conversation = Conversation {
            id: "c".into(),
            effort: Some(HIGH),
            ..Conversation::default()
        };
        // The turn in flight was sent at medium (turn_driver records it per conversation).
        state
            .turn_effort
            .insert("c".into(), Reasoning::Effort(Effort::Medium));
        refresh_view(&mut state, &info, &config, &conversation, true);
        assert_eq!(
            state.effort_view.chip().expect("chip").compact(),
            "effort H>"
        );
        // The turn ended: nothing pends.
        refresh_view(&mut state, &info, &config, &conversation, false);
        assert_eq!(
            state.effort_view.chip().expect("chip").compact(),
            "effort H"
        );
        // Another conversation's running turn is not this one's.
        conversation.id = "d".into();
        refresh_view(&mut state, &info, &config, &conversation, true);
        assert_eq!(
            state.effort_view.chip().expect("chip").compact(),
            "effort H"
        );
    }

    #[test]
    fn story22_2_the_model_picker_previews_what_each_model_would_do_with_the_request() {
        use crate::adapters::tui::state::ProviderColumn;
        let model = |id: &str, fact: Option<ReasoningFact>| ModelDescriptor {
            model_id: id.into(),
            display_name: id.into(),
            provider_id: "prov".into(),
            context_window: 1,
            capabilities: Default::default(),
            pricing_tier: None,
            stale: false,
            wire_model_id: None,
            reasoning: fact,
        };
        let info = Info {
            provider: provider(None),
        };
        let mut state = TuiState::new(80, 24);
        state.model_selector.columns = vec![ProviderColumn {
            provider_id: "prov".into(),
            display_name: "Prov".into(),
            healthy: true,
            models: vec![
                model("narrow", Some(tiers(&[Effort::Low, Effort::Medium], true))),
                model(
                    "plain",
                    Some(ReasoningFact::new(
                        ReasoningCapability::NonReasoning,
                        CapabilitySource::Bundled,
                    )),
                ),
                model("unknown", None),
                model("exact", Some(tiers(&[Effort::High], true))),
            ],
            discovery: None,
            sign_in_hint: None,
            locked_hint: None,
        }];
        // The provider's own effort: nothing to preview, nothing allocated.
        fill_preview(&mut state, &info, &config_with_model());
        assert!(state.model_selector.effort_preview.is_empty());
        let conversation = Conversation {
            effort: Some(HIGH),
            ..Conversation::default()
        };
        refresh_view(
            &mut state,
            &info,
            &config_with_model(),
            &conversation,
            false,
        );
        fill_preview(&mut state, &info, &config_with_model());
        let preview = |id: &str| {
            state
                .model_selector
                .effort_preview
                .get(&("prov".to_string(), id.to_string()))
                .cloned()
                .expect(id)
        };
        assert_eq!(
            preview("narrow"),
            "Effort if selected: medium* (requested high). Supports low, medium."
        );
        assert_eq!(
            preview("plain"),
            "Effort if selected: n/a (non-reasoning). Saved request high is retained."
        );
        assert_eq!(
            preview("unknown"),
            "Effort if selected: high? (would send high, unverified)"
        );
        assert_eq!(preview("exact"), "Effort if selected: high.");
    }

    #[test]
    fn story22_2_a_provider_controlled_model_id_is_one_clipped_plain_line() {
        let line = display_line("evil\u{1b}[31m\nsecond\tline\u{7}", 60);
        assert_eq!(line, "evil [31m second line");
        let long = display_line(&"m".repeat(200), 40);
        assert!(
            long.chars().count() <= 40 && long.ends_with("..."),
            "{long}"
        );
    }

    #[test]
    fn story22_2_an_open_panel_follows_the_facts_and_keeps_its_cursor_by_value() {
        let info = Info {
            provider: provider(Some(tiers(
                &[Effort::Low, Effort::Medium, Effort::High],
                true,
            ))),
        };
        let mut state = TuiState::new(80, 24);
        let config = config_with_model();
        let mut conversation = Conversation {
            id: "c".into(),
            ..Conversation::default()
        };
        open_panel(&mut state, &info, &config, &conversation, false);
        let high = state
            .effort_panel
            .levels()
            .iter()
            .position(|level| *level == HIGH)
            .expect("high");
        state.effort_panel.selected = high;
        state
            .turn_effort
            .insert("c".into(), Reasoning::Effort(Effort::Low));
        refresh_view(&mut state, &info, &config, &conversation, true);
        assert_eq!(
            state.effort_panel.running_turn,
            Some(Reasoning::Effort(Effort::Low))
        );
        assert_eq!(
            state.effort_panel.selected_value(),
            Some(HIGH),
            "cursor kept by value"
        );
        // The catalogue refresh drops `high` from the model: the cursor falls back to the request.
        let narrow = Info {
            provider: provider(Some(tiers(&[Effort::Low], true))),
        };
        conversation.effort = Some(Reasoning::Effort(Effort::Low));
        state.effort_view.invalidate();
        refresh_view(&mut state, &narrow, &config, &conversation, true);
        assert_eq!(
            state.effort_panel.selected_value(),
            Some(Reasoning::Effort(Effort::Low))
        );
        assert!(!state.effort_panel.levels().contains(&HIGH));
    }

    #[test]
    fn story22_2_only_enum_values_parse_and_a_refusal_lists_them_without_the_input() {
        assert_eq!(parse_argument(" HIGH "), Some(HIGH));
        assert_eq!(parse_argument("default"), Some(Reasoning::ModelDefault));
        assert_eq!(parse_argument("ludicrous"), None);
        assert_eq!(parse_argument("high; rm -rf /"), None);
        let notice = unknown_value_notice();
        assert!(
            notice.contains("xhigh") && !notice.contains("ludicrous"),
            "{notice}"
        );
    }
}
