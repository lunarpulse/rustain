//! The attached `/sessions` line, shared by the rich and the plain attach clients
//! (Story 27.1, slice 3). A bare `/sessions` reads; `/sessions policy accept|hold|refuse`,
//! `/sessions allow-send <id>` and `/sessions withdraw-send <id>` ask the daemon to change.
//! The client resolves nothing and changes nothing itself: what it shows is the daemon's
//! answer, and the daemon decides who may change what and which session an ID names.

use super::protocol::{
    AgentSendNote, ClientFrame, SendNote, SessionAccept, SessionsAction, SessionsOutcome,
};

/// What the writer is told when the form is wrong.
const USAGE: &str = "Usage: /sessions | /sessions policy accept|hold|refuse | /sessions allow-send <id> | /sessions withdraw-send <id>. An ID is at least eight characters of one that /sessions shows.";

/// Characters of a selector shown as a session's ID: what a peer's label shows too.
const ID_CHARS: usize = 8;

/// What one attached `/sessions` line does.
pub(crate) enum SessionsLine {
    /// Send this frame; the answer arrives as `SessionsResult`.
    Frame(ClientFrame),
    /// Answered here, nothing sent.
    Refused(String),
}

/// Parse the argument of an attached `/sessions` line. A read-only attachment may read;
/// a change is refused here without a frame (the daemon would refuse it too).
pub(crate) fn sessions_line(args: Option<&str>, read_only: bool) -> SessionsLine {
    let words: Vec<&str> = args.unwrap_or_default().split_whitespace().collect();
    let action = match words.as_slice() {
        [] => SessionsAction::Status,
        ["policy", "accept"] => SessionsAction::Policy {
            accept: SessionAccept::Allow,
        },
        ["policy", "hold"] => SessionsAction::Policy {
            accept: SessionAccept::Hold,
        },
        ["policy", "refuse"] => SessionsAction::Policy {
            accept: SessionAccept::Refuse,
        },
        ["allow-send", id] => SessionsAction::AllowSend {
            selector: (*id).to_owned(),
        },
        ["withdraw-send", id] => SessionsAction::WithdrawSend {
            selector: (*id).to_owned(),
        },
        _ => return SessionsLine::Refused(USAGE.to_owned()),
    };
    if read_only && action != SessionsAction::Status {
        return SessionsLine::Refused(
            "Sessions can only be changed from the writable attachment; /sessions shows them."
                .to_owned(),
        );
    }
    SessionsLine::Frame(ClientFrame::SessionsAct { action })
}

/// A selector as the writer reads it: its first characters, hex only.
fn id_of(selector: &str) -> String {
    selector
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(ID_CHARS)
        .collect()
}

fn policy_words(policy: SessionAccept) -> &'static str {
    match policy {
        SessionAccept::Allow => {
            "accept (messages from other sessions reach the agent without a release)"
        }
        SessionAccept::Hold => "hold (each message waits for you to let it through)",
        SessionAccept::Refuse => "refuse (messages from other sessions are turned away)",
    }
}

/// The line the daemon's answer becomes, with whether it is a refusal.
pub(crate) fn outcome_text(outcome: &SessionsOutcome) -> (bool, String) {
    match outcome {
        SessionsOutcome::Refused { reason } => (true, one_line(reason)),
        SessionsOutcome::Sends { sends, .. } => (false, sends_text(sends)),
        SessionsOutcome::AgentSends { sends, .. } => (false, agent_sends_text(sends)),
        SessionsOutcome::State {
            policy,
            targets,
            sessions,
            own,
            incomplete,
            sends,
            send_counts,
        } => {
            let mut text = match own {
                Some(own) => format!("This session: {}.", id_of(own)),
                None => "This session is not listed right now.".to_owned(),
            };
            text.push_str(&format!(
                " Messages from other sessions: {}.",
                policy_words(*policy)
            ));
            if targets.is_empty() {
                text.push_str(" This session's agent may write to no other session.");
            } else {
                let named: Vec<String> = targets
                    .iter()
                    .map(|target| {
                        if target.live {
                            id_of(&target.selector)
                        } else {
                            format!("{} (ended)", id_of(&target.selector))
                        }
                    })
                    .collect();
                text.push_str(&format!(
                    " This session's agent may write to: {}.",
                    named.join(", ")
                ));
            }
            let others: Vec<String> = sessions
                .iter()
                .filter(|row| !row.own)
                .map(|row| {
                    let state = if row.state == "busy" { "busy" } else { "idle" };
                    if row.allowed {
                        format!("{} ({state}, allowed)", id_of(&row.selector))
                    } else {
                        format!("{} ({state})", id_of(&row.selector))
                    }
                })
                .collect();
            if others.is_empty() {
                text.push_str(" No other session is live.");
            } else {
                text.push_str(&format!(" Live sessions: {}.", others.join(", ")));
            }
            if !sends.is_empty() {
                text.push(' ');
                text.push_str(&sends_text(sends));
            } else if send_counts.total > 0 {
                text.push_str(&format!(
                    " Recent messages this session sent: {} ({} held, {} refused, {} unknown, {} answered).",
                    send_counts.total,
                    send_counts.held,
                    send_counts.refused,
                    send_counts.unknown,
                    send_counts.answered
                ));
            }
            if let Some(note) = incomplete {
                text.push(' ');
                text.push_str(&one_line(note));
            }
            (false, text)
        }
    }
}

/// The recent sends of this session, newest first, each with its last receipt in words.
#[must_use]
pub(crate) fn sends_text(sends: &[SendNote]) -> String {
    if sends.is_empty() {
        return "This session has sent no messages to other sessions.".to_owned();
    }
    let rows: Vec<String> = sends
        .iter()
        .map(|send| {
            one_line(&format!(
                "{} to {}: {}",
                send.kind,
                id_of(&send.target),
                send.words
            ))
        })
        .collect();
    format!(
        "Messages this session sent, newest first: {}.",
        rows.join("; ")
    )
}

/// What this session's agent sent to paired peers, newest first, each with its last
/// receipt in words.
#[must_use]
pub(crate) fn agent_sends_text(sends: &[AgentSendNote]) -> String {
    if sends.is_empty() {
        return "This session's agent has sent no messages to paired peers.".to_owned();
    }
    let rows: Vec<String> = sends
        .iter()
        .map(|send| {
            one_line(&format!(
                "{} to {} [{}]: {}",
                send.kind,
                send.peer,
                crate::adapters::tui::conversation_thread::mode_word(send.mode),
                send.words
            ))
        })
        .collect();
    format!(
        "Messages this session's agent sent, newest first: {}.",
        rows.join("; ")
    )
}

/// A daemon sentence as one terminal-safe line.
fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::daemon::protocol::{AllowedTarget, SendCounts, SessionRow};

    fn action_of(line: SessionsLine) -> SessionsAction {
        match line {
            SessionsLine::Frame(ClientFrame::SessionsAct { action }) => action,
            SessionsLine::Frame(other) => panic!("another frame: {other:?}"),
            SessionsLine::Refused(text) => panic!("refused: {text}"),
        }
    }

    #[test]
    fn every_form_becomes_its_action_and_the_id_is_sent_as_typed() {
        assert_eq!(
            action_of(sessions_line(None, false)),
            SessionsAction::Status
        );
        assert_eq!(
            action_of(sessions_line(Some("  "), true)),
            SessionsAction::Status
        );
        for (word, accept) in [
            ("accept", SessionAccept::Allow),
            ("hold", SessionAccept::Hold),
            ("refuse", SessionAccept::Refuse),
        ] {
            assert_eq!(
                action_of(sessions_line(Some(&format!("policy {word}")), false)),
                SessionsAction::Policy { accept }
            );
        }
        assert_eq!(
            action_of(sessions_line(Some("allow-send  0123abcd "), false)),
            SessionsAction::AllowSend {
                selector: "0123abcd".into()
            }
        );
        assert_eq!(
            action_of(sessions_line(Some("withdraw-send 0123ABCD"), false)),
            SessionsAction::WithdrawSend {
                selector: "0123ABCD".into()
            }
        );
    }

    #[test]
    fn every_wrong_form_sends_nothing_and_shows_the_usage() {
        for wrong in [
            "policy",
            "policy allow",
            "policy accept now",
            "allow-send",
            "allow-send a b",
            "withdraw-send",
            "withdraw-send a b",
            "allow",
            "list",
            "status",
        ] {
            match sessions_line(Some(wrong), false) {
                SessionsLine::Refused(text) => {
                    assert!(text.starts_with("Usage: /sessions"), "{wrong}");
                }
                SessionsLine::Frame(frame) => panic!("{wrong} sent {frame:?}"),
            }
        }
    }

    #[test]
    fn a_read_only_attachment_reads_and_sends_no_change() {
        for change in [
            "policy hold",
            "allow-send 0123abcd",
            "withdraw-send 0123abcd",
        ] {
            let line = sessions_line(Some(change), true);
            assert!(
                matches!(&line, SessionsLine::Refused(text) if text.contains("writable attachment")),
                "{change}"
            );
        }
    }

    fn state() -> SessionsOutcome {
        SessionsOutcome::State {
            policy: SessionAccept::Hold,
            targets: vec![
                AllowedTarget {
                    selector: "aaaaaaaa11112222333344445555666\u{1b}".into(),
                    live: true,
                },
                AllowedTarget {
                    selector: "bbbbbbbb11112222333344445555666".into(),
                    live: false,
                },
            ],
            sessions: vec![
                SessionRow {
                    selector: "cccccccc11112222333344445555666".into(),
                    state: "idle".into(),
                    own: true,
                    allowed: false,
                },
                SessionRow {
                    selector: "aaaaaaaa11112222333344445555666".into(),
                    state: "busy".into(),
                    own: false,
                    allowed: true,
                },
            ],
            own: Some("cccccccc11112222333344445555666".into()),
            incomplete: Some("Only the first 32 sessions are shown.\u{1b}[2J".into()),
            sends: Vec::new(),
            send_counts: SendCounts::default(),
        }
    }

    #[test]
    fn the_state_names_the_id_the_policy_the_targets_and_the_live_sessions() {
        let (refused, text) = outcome_text(&state());
        assert!(!refused);
        assert!(text.contains("This session: cccccccc."), "{text}");
        assert!(text.contains("hold (each message waits for you"), "{text}");
        assert!(
            text.contains("may write to: aaaaaaaa, bbbbbbbb (ended)."),
            "{text}"
        );
        assert!(
            text.contains("Live sessions: aaaaaaaa (busy, allowed)."),
            "{text}"
        );
        assert!(
            text.contains("Only the first 32 sessions are shown."),
            "{text}"
        );
        assert!(
            !text.chars().any(char::is_control),
            "terminal-safe: {text:?}"
        );
    }

    #[test]
    fn a_refusal_is_flagged_and_an_empty_state_says_so() {
        let (refused, text) = outcome_text(&SessionsOutcome::Refused {
            reason: "No live session matches that ID.\n\u{1b}[31m".into(),
        });
        assert!(refused && !text.chars().any(char::is_control), "{text:?}");
        let (_, text) = outcome_text(&SessionsOutcome::State {
            policy: SessionAccept::Refuse,
            targets: Vec::new(),
            sessions: Vec::new(),
            own: None,
            incomplete: None,
            sends: Vec::new(),
            send_counts: SendCounts::default(),
        });
        assert!(text.contains("not listed right now"), "{text}");
        assert!(text.contains("write to no other session"), "{text}");
        assert!(text.contains("No other session is live."), "{text}");
    }
}
