//! `rustain peer probe <alias>` — is the peer there? (Story 26.2, ADR-26-2-01 §5.)
//!
//! A probe is **not** a message. It has no text, asks for no consent, appears in
//! no conversation and never reaches a model, a tool or an approval: it sends one
//! fixed challenge and reports reach only for an answer that carries the peer's
//! own signature over that challenge. [`peer ping`](super::ping) stays the
//! ordinary consent-bearing frame, and there is no fallback from one to the other:
//! a probe that gets no answer has said nothing about consent, and a ping is never
//! used to "check" a peer.
//!
//! # Through the running owner, never a second endpoint
//!
//! A paired peer is reached through the one running transport owner (the daemon):
//! this verb attaches read-only (no writer lease), asks the owner to probe, and
//! prints what it answers. With no owner running it says so and sends nothing; it
//! never binds an ephemeral endpoint of its own.
//!
//! This module is the words only. The rendering takes plain values so the text is
//! the same whichever process did the work.

use crate::adapters::cli::peer::ping::PingRefusal;
use crate::adapters::cli::peer::rows::{ping_refusal_text, sanitize_for_terminal};
use crate::domain::models::PathObservation;

/// What one probe came to, in the terms an operator can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeReport {
    /// A matched, authenticated answer.
    Reached {
        /// Challenge written to answer read, in milliseconds.
        rtt_ms: u128,
        /// How the challenge travelled.
        path: PathObservation,
    },
    /// A matched, authenticated answer from a **paired** peer, but not over the
    /// relay the pairing agreed (a direct path, another relay, or one that could
    /// not be identified). Reach through the agreed route is not shown.
    OffRoute {
        /// The relay(s) the pairing agreed, as saved.
        expected: String,
        /// How the challenge actually travelled.
        path: PathObservation,
    },
    /// A matched, authenticated answer from a **paired** peer whose observed path was not
    /// stable: the selected path changed while the answer was awaited. Reach through the
    /// agreed relay is not credited.
    PathUnknown {
        /// The relay(s) the pairing agreed, as saved.
        expected: String,
    },
    /// A matched, authenticated answer from a peer that is **not** paired, whose observed
    /// path was not stable (it changed while the answer was awaited): reached, with no
    /// path credited.
    ReachedPathUnstable {
        /// Challenge written to answer read, in milliseconds.
        rtt_ms: u128,
    },
    /// The peer answered that it does not admit this host.
    NotAdmitted,
    /// The peer is over its probe rate.
    Busy,
    /// Nothing usable arrived in time.
    NoReply,
    /// An answer arrived that does not match this probe.
    Mismatch,
    /// A probe to this peer is already in flight.
    Outstanding,
    /// No connection could be made.
    Unreachable {
        /// The transport's own diagnosis.
        reason: String,
    },
}

impl ProbeReport {
    /// Whether this is a failure to report the peer reached.
    #[must_use]
    pub fn failed(&self) -> bool {
        !matches!(
            self,
            Self::Reached { .. } | Self::ReachedPathUnstable { .. }
        )
    }
}

/// The path a probe **observed**, in words: what was seen at the moments the challenge
/// was sent and its answer arrived, never a claim about every byte.
#[must_use]
pub fn probe_path_text(path: &PathObservation) -> String {
    match path {
        PathObservation::Direct => {
            "The path observed during the exchange was direct between the two hosts.".to_owned()
        }
        PathObservation::Relayed { host } => format!(
            "The path observed during the exchange was through the relay {host}, which can \
             see that these two endpoints exchange traffic. This is an observation, not proof \
             that every byte took that path."
        ),
        PathObservation::Other => {
            "The path observed during the exchange was a transport this build does not name."
                .to_owned()
        }
    }
}

/// The operator text for one probe. Reach is claimed for exactly one case.
#[must_use]
pub fn probe_text(alias: &str, report: &ProbeReport) -> String {
    let alias = sanitize_for_terminal(alias);
    match report {
        ProbeReport::Reached { rtt_ms, path } => format!(
            "{alias} is reachable: it answered a probe in {rtt_ms} ms. {} No message was sent.",
            probe_path_text(path)
        ),
        ProbeReport::ReachedPathUnstable { rtt_ms } => format!(
            "{alias} is reachable: it answered a probe in {rtt_ms} ms. The selected path \
             changed while the answer was awaited, so no path is reported for it. No message \
             was sent."
        ),
        ProbeReport::OffRoute { expected, path } => format!(
            "{alias} answered a probe, but not through the relay agreed when you paired \
             ({}). {} Reach through the paired relay is not shown. No message was sent.",
            sanitize_for_terminal(expected),
            probe_path_text(path)
        ),
        ProbeReport::PathUnknown { expected } => format!(
            "{alias} answered a probe, but the selected path changed while the answer was \
             awaited, so no path was observed for it and reach through the relay agreed when \
             you paired ({}) is not shown. No message was sent.",
            sanitize_for_terminal(expected)
        ),
        ProbeReport::NotAdmitted => {
            format!("{alias} did not admit this frame. Nothing was delivered.")
        }
        ProbeReport::Busy => format!(
            "{alias} is answering too many probes right now. Nothing was delivered; try again in \
             a moment."
        ),
        ProbeReport::NoReply => format!(
            "{alias} did not answer the probe in time, so whether it is reachable is unknown."
        ),
        ProbeReport::Mismatch => format!(
            "{alias} sent an answer that does not match this probe, so nothing is claimed about \
             it."
        ),
        ProbeReport::Outstanding => {
            format!("A probe to {alias} is already in flight; wait for its answer.")
        }
        ProbeReport::Unreachable { reason } => format!(
            "Cannot reach {alias}: {}. Nothing was delivered.",
            sanitize_for_terminal(reason)
        ),
    }
}

/// A probe refused before anything was sent (unknown alias, no key, no address).
#[must_use]
pub fn probe_refusal_text(alias: &str, refusal: &PingRefusal) -> String {
    ping_refusal_text(alias, refusal).replacen("Cannot ping", "Cannot probe", 1)
}

/// What to say when no daemon is carrying this host's peer transport.
#[must_use]
pub fn no_owner_text() -> String {
    "No running rustain daemon is carrying this host's peer transport, so nothing was sent. \
     A paired peer is reached through that daemon: start it, then try again."
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reach_is_claimed_for_a_matched_answer_and_nothing_else() {
        let reached = ProbeReport::Reached {
            rtt_ms: 42,
            path: PathObservation::Relayed {
                host: "https://relay.example/".to_owned(),
            },
        };
        let text = probe_text("hq", &reached);
        assert!(
            text.contains("reachable") && text.contains("42 ms"),
            "{text}"
        );
        assert!(
            text.contains("https://relay.example/"),
            "the relay is named: {text}"
        );
        assert!(text.contains("No message was sent."), "{text}");
        assert!(!reached.failed());
        for failure in [
            ProbeReport::NotAdmitted,
            ProbeReport::OffRoute {
                expected: "https://relay.example/".to_owned(),
                path: PathObservation::Direct,
            },
            ProbeReport::Busy,
            ProbeReport::NoReply,
            ProbeReport::Mismatch,
            ProbeReport::Outstanding,
            ProbeReport::Unreachable {
                reason: "no route".to_owned(),
            },
        ] {
            let text = probe_text("hq", &failure);
            assert!(failure.failed());
            assert!(!text.contains("is reachable:"), "{failure:?}: {text}");
        }
    }

    #[test]
    fn a_missing_answer_is_unknown_and_a_refusal_says_nothing_was_delivered() {
        assert!(probe_text("hq", &ProbeReport::NoReply).contains("unknown"));
        let refused = probe_text("hq", &ProbeReport::NotAdmitted);
        assert_eq!(
            refused,
            "hq did not admit this frame. Nothing was delivered."
        );
    }

    #[test]
    fn a_pre_send_refusal_is_worded_for_a_probe_and_says_nothing_was_sent() {
        let text = probe_refusal_text("hq", &PingRefusal::UnknownAlias);
        assert!(text.starts_with("Cannot probe hq"), "{text}");
        assert!(text.contains("Nothing was sent."), "{text}");
    }
}
