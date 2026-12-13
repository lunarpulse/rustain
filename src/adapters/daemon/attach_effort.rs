//! Story 22.5 — the attached `/effort [value]` line, shared by the rich and the plain
//! attach clients. A bare `/effort` inspects; `/effort <value>` asks the daemon to
//! change the conversation's effort. The client changes nothing itself: what it shows
//! is the daemon's answer (commit on acknowledgement), and the daemon, not this
//! client's idea of its grant, decides who may change it.

use std::sync::atomic::{AtomicU32, Ordering};

use super::protocol::{ClientFrame, EffortOutcome, EffortView};
use crate::domain::models::reasoning::{REASONING_VALUES, Reasoning};

static NEXT_REQUEST: AtomicU32 = AtomicU32::new(1);

/// What one attached `/effort` line does.
pub(crate) enum EffortLine {
    /// Send this frame; the answer arrives as `EffortResult`.
    Frame(ClientFrame),
    /// Answered here, nothing sent.
    Refused(String),
}

/// Parse the argument of an attached `/effort` line. A read-only attachment may
/// inspect; setting is refused here without a frame (the daemon would refuse it too).
pub(crate) fn effort_line(args: Option<&str>, read_only: bool) -> EffortLine {
    let request = NEXT_REQUEST.fetch_add(1, Ordering::Relaxed);
    let Some(args) = args else {
        return EffortLine::Frame(ClientFrame::InspectEffort { request });
    };
    match args.parse::<Reasoning>() {
        Err(_) => EffortLine::Refused(format!(
            "Unknown effort value. Valid values: {REASONING_VALUES}. /effort shows the current one."
        )),
        Ok(_) if read_only => EffortLine::Refused(
            "Effort can only be changed from the writable attachment; /effort shows it.".to_owned(),
        ),
        Ok(effort) => EffortLine::Frame(ClientFrame::SetEffort { request, effort }),
    }
}

fn view_text(view: &EffortView) -> String {
    let source = if view.own {
        "this conversation"
    } else {
        "configured default"
    };
    let mut text = format!("requested {} ({source})", view.requested);
    if let Some(effective) = view.effective {
        text.push_str(&format!(
            ", resolves to {effective} for the next turn's model"
        ));
    } else {
        text.push_str("; the model is resolved at the first turn");
    }
    if let Some(note) = &view.note {
        text.push_str(&format!(" — {note}"));
    }
    if !view.levels.is_empty() {
        let levels: Vec<&str> = view.levels.iter().map(|level| level.as_str()).collect();
        text.push_str(&format!(
            "; offered: {}{}",
            levels.join(", "),
            if view.known { "" } else { " (unverified)" }
        ));
    }
    text
}

/// The line the daemon's answer becomes, with whether it is a refusal.
pub(crate) fn outcome_text(outcome: &EffortOutcome) -> (bool, String) {
    match outcome {
        EffortOutcome::Current { view } => (false, format!("Effort: {}.", view_text(view))),
        EffortOutcome::Applied { view } => (
            false,
            format!("Effort set for the next turn: {}.", view_text(view)),
        ),
        EffortOutcome::AppliedUnsaved { view } => (
            true,
            format!(
                "Effort set for the next turn, but NOT saved (lost on a daemon restart): {}.",
                view_text(view)
            ),
        ),
        EffortOutcome::Refused { reason } => (true, reason.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::daemon::protocol::EffortRefusal;
    use crate::domain::models::reasoning::Effort;

    #[test]
    fn story22_5_bare_effort_inspects_a_value_sets_and_nonsense_sends_nothing() {
        assert!(matches!(
            effort_line(None, true),
            EffortLine::Frame(ClientFrame::InspectEffort { .. })
        ));
        assert!(matches!(
            effort_line(Some("HIGH"), false),
            EffortLine::Frame(ClientFrame::SetEffort {
                effort: Reasoning::Effort(Effort::High),
                ..
            })
        ));
        assert!(
            matches!(effort_line(Some("ludicrous\x1b[31m"), false), EffortLine::Refused(text) if !text.contains('\x1b'))
        );
        assert!(matches!(
            effort_line(Some("high"), true),
            EffortLine::Refused(_)
        ));
    }

    #[test]
    fn story22_5_answers_name_the_daemons_view_and_refusals_are_flagged() {
        let view = EffortView {
            requested: Reasoning::Effort(Effort::High),
            own: true,
            effective: Some(Reasoning::Effort(Effort::Medium)),
            note: Some("Effort high -> medium: unsupported by this model.".into()),
            levels: vec![Reasoning::ModelDefault, Reasoning::Effort(Effort::Medium)],
            known: false,
        };
        let (flagged, text) = outcome_text(&EffortOutcome::AppliedUnsaved { view: view.clone() });
        assert!(flagged && text.contains("NOT saved"), "{text}");
        let (refused, text) = outcome_text(&EffortOutcome::Applied { view });
        assert!(!refused);
        assert!(text.contains("requested high (this conversation)") && text.contains("medium"));
        assert!(text.contains("(unverified)"));
        let (refused, text) = outcome_text(&EffortOutcome::Refused {
            reason: EffortRefusal::ReadOnly,
        });
        assert!(refused && text.contains("read-only"));
    }
}
