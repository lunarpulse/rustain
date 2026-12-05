//! Pure policy for the one-shot agent-model fallback and agent-activation
//! notices, kept out of `event_loop::run` (which owns every await and effect).

use crate::adapters::agent_activation::AgentActivationError;
use crate::domain::models::NoticeLevel;

/// The provider error text says the requested model does not exist.
pub(crate) fn rejects_model(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("model")
        && (lower.contains("not found")
            || lower.contains("does not exist")
            || lower.contains("model_not_found")
            || lower.contains("invalid_request_error"))
}

/// One-shot: the retry is eligible only when the failed LIVE producer itself was
/// admitted on the agent's pinned model (`failed_pin`), the pin is not the
/// default and not a user selection.
pub(crate) fn pin_retry_eligible(
    failed_pin: Option<&str>,
    agent_model: &str,
    selected_model: Option<&str>,
    default_model: &str,
) -> bool {
    !agent_model.is_empty()
        && agent_model != default_model
        && failed_pin == Some(agent_model)
        && selected_model != Some(agent_model)
}

/// Advisory shown after the replacement turn is submitted; `target` is the
/// replacement's actual resolved model, if known.
pub(crate) fn retry_advisory(agent: &str, agent_model: &str, target: Option<&str>) -> String {
    match target {
        Some(target) => format!(
            "Agent '{agent}' specifies unknown model '{agent_model}' — retrying once with '{target}'"
        ),
        None => format!(
            "Agent '{agent}' specifies unknown model '{agent_model}' — retrying once without it"
        ),
    }
}

pub(crate) fn activation_failure_level(error: &AgentActivationError) -> NoticeLevel {
    match error {
        AgentActivationError::FileMissing { .. } | AgentActivationError::FileTooLarge { .. } => {
            NoticeLevel::Error
        }
        _ => NoticeLevel::Warning,
    }
}

pub(crate) fn active_agent_message(name: &str, prior: Option<&str>) -> String {
    match prior {
        Some(prior) => format!("Active agent: {name} (was {prior})"),
        None => format!("Active agent: {name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eligibility_requires_live_pin_and_no_user_selection() {
        assert!(pin_retry_eligible(Some("m"), "m", None, "d"));
        assert!(!pin_retry_eligible(None, "m", None, "d"));
        assert!(!pin_retry_eligible(Some("x"), "m", None, "d"));
        assert!(!pin_retry_eligible(Some("m"), "m", Some("m"), "d"));
        assert!(!pin_retry_eligible(Some("d"), "d", None, "d"));
        assert!(!pin_retry_eligible(Some(""), "", None, "d"));
    }

    #[test]
    fn model_rejection_text_and_messages() {
        assert!(rejects_model("Model X NOT FOUND"));
        assert!(!rejects_model("rate limited"));
        assert!(retry_advisory("a", "m", None).ends_with("without it"));
        assert!(retry_advisory("a", "m", Some("t")).ends_with("with 't'"));
        assert_eq!(
            active_agent_message("a", Some("b")),
            "Active agent: a (was b)"
        );
    }
}
