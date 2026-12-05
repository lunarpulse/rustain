//! `/steer` slash command handler — keeps the dispatch arm in event_loop.rs to one call.

use crate::adapters::tui::notifications::NoticeSeverity;

/// The text of the `ordinal`-th `/steer` command's outcome: the first command of a conversation
/// keeps `base` as is, every later one carries ` (n)` so the notification store never coalesces
/// two commands' notices.
fn numbered(base: &str, ordinal: u32) -> String {
    if ordinal <= 1 {
        base.to_string()
    } else {
        format!("{base} ({ordinal})")
    }
}

/// Outcome of one submitted `/steer` command, the `ordinal`-th of its conversation.
pub(crate) fn steer_notice(
    read_only: bool,
    text: Option<&str>,
    ordinal: u32,
    queue: impl FnOnce(String) -> Result<(), &'static str>,
) -> (NoticeSeverity, String) {
    if read_only {
        return (
            NoticeSeverity::Warning,
            numbered("Steering needs this writable tab", ordinal),
        );
    }
    let Some(text) = text.map(str::trim).filter(|s| !s.is_empty()) else {
        return (
            NoticeSeverity::Warning,
            numbered("Usage: /steer <text>", ordinal),
        );
    };
    match queue(text.to_string()) {
        Ok(()) => (NoticeSeverity::Info, numbered("Steering queued", ordinal)),
        Err(refusal) => (NoticeSeverity::Warning, numbered(refusal, ordinal)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(
        read_only: bool,
        text: Option<&str>,
        ordinal: u32,
        queue: Result<(), &'static str>,
    ) -> String {
        steer_notice(read_only, text, ordinal, |_| queue).1
    }

    /// Runs a case that must refuse before queueing: the queue closure records that it ran.
    fn run_refused(read_only: bool, text: Option<&str>, ordinal: u32) -> String {
        let queued = std::cell::Cell::new(false);
        let (severity, message) = steer_notice(read_only, text, ordinal, |_| {
            queued.set(true);
            Ok(())
        });
        assert!(!queued.get(), "a refused /steer must not queue");
        assert!(matches!(severity, NoticeSeverity::Warning));
        message
    }

    #[test]
    fn first_command_keeps_every_unsuffixed_text() {
        assert_eq!(
            run_refused(true, Some("x"), 1),
            "Steering needs this writable tab"
        );
        assert_eq!(run_refused(false, None, 1), "Usage: /steer <text>");
        assert_eq!(run_refused(false, Some("  "), 1), "Usage: /steer <text>");
        assert_eq!(run(false, Some("x"), 1, Ok(())), "Steering queued");
        assert_eq!(
            run(false, Some("x"), 1, Err("No active turn to steer.")),
            "No active turn to steer."
        );
    }

    #[test]
    fn later_commands_carry_their_ordinal_for_every_outcome() {
        assert_eq!(
            run_refused(true, Some("x"), 2),
            "Steering needs this writable tab (2)"
        );
        assert_eq!(run_refused(false, None, 2), "Usage: /steer <text> (2)");
        assert_eq!(run(false, Some("x"), 2, Ok(())), "Steering queued (2)");
        assert_eq!(
            run(false, Some("x"), 3, Err("No active turn to steer.")),
            "No active turn to steer. (3)"
        );
    }

    #[test]
    fn severities_and_no_text_leak() {
        let (severity, message) = steer_notice(false, Some("SECRET"), 2, |_| Ok(()));
        assert!(matches!(severity, NoticeSeverity::Info));
        assert!(!message.contains("SECRET"));
        let (severity, message) = steer_notice(false, Some("SECRET"), 2, |_| {
            Err("Steering text is too long.")
        });
        assert!(matches!(severity, NoticeSeverity::Warning));
        assert!(!message.contains("SECRET"));
    }
}
