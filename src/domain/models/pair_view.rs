//! What a pairing looks like from outside the driver (Story 26.2, ADR-26-2-01).
//!
//! One value, [`PairView`], is everything a surface (the `rustain pair` terminal,
//! the local TUI, an attached writer, an observer's count) is allowed to know about
//! a pairing in progress. It never carries the link, a secret or a key: the words
//! are not credentials (ADR §3), the peer's *name* is a locally derived label and
//! always shown as unverified. The operator copy for every ending lives here so the
//! terminal and both TUI hosts cannot say different things about the same outcome.

use serde::{Deserialize, Serialize};

/// The three words both operators compare.
pub type PairWords = [String; 3];

/// Where a pairing stands, as one surface paints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "stage")]
pub enum PairStage {
    /// The link is being read and claimed (the presenter), or minted (the server).
    Contacting,
    /// The server's link is out and nobody has used it yet.
    WaitingForPeer {
        /// Seconds the link still lives, when the registrar said.
        expires_in_secs: Option<u64>,
    },
    /// The words are on screen and nothing is trusted yet.
    Comparing {
        /// The three words, lowercase.
        words: PairWords,
        /// Seconds the invitation still lives, when the registrar said.
        expires_in_secs: Option<u64>,
        /// This side has said *the words match* and waits for the other.
        voted: bool,
        /// The one-use token of **this** comparison: a decision names it, so an
        /// answer meant for an earlier comparison (a delayed frame, a replayed
        /// key) can never authorize this one.
        #[serde(default)]
        decision: u64,
    },
    /// `n` was pressed: a cancellation was requested and claims nothing yet.
    Cancelling,
    /// Both approvals are verified; the pin and the route are being made and
    /// reach is being measured.
    Finalizing,
    /// The pairing is complete on this machine.
    Paired(PairReceipt),
    /// The pairing ended; the statement says what is and is not true.
    Ended(PairEnding),
}

/// What a completed pairing tells the operator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairReceipt {
    /// The local alias of the peer.
    pub alias: String,
    /// The relay the pairing agreed.
    pub relay: String,
    /// The measured round trip, in milliseconds.
    pub rtt_ms: u64,
    /// The words both sides confirmed.
    pub words: PairWords,
    /// The peer identity whose signed probe answer was verified (the key that was
    /// proved, not the one the registrar presented).
    pub peer_key: String,
    /// The canonical relay URL the proving answer travelled over.
    pub proved_relay: String,
    /// The grant generation the proof was made and promoted under.
    pub generation: u64,
    /// What the operator's conversation opt-in at this pairing came to; `None` when none was
    /// asked for (the default: conversation stays off).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<PairConversation>,
}

/// What an explicit conversation opt-in at pairing (`--talk`, `/pair talk`) came to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum PairConversation {
    /// The peer was written to the operator's opt-in file.
    Allowed,
    /// The file already carried the peer.
    AlreadyAllowed,
    /// Saved, but this host's running daemon has its peer transport up without conversation
    /// and does not compose it again: it acts after the daemon is restarted once.
    AllowedAfterRestart,
    /// Nothing was written (the reason names the file and what is wrong with it). The pairing
    /// itself is unaffected, and conversation with this peer stays as it was.
    NotSaved { reason: String },
}

/// How a pairing ended without completing, or completed without reach.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "ending")]
pub enum PairEnding {
    /// The invitation's ten minutes ended. Nothing was trusted.
    Expired,
    /// The link was already used.
    AlreadyUsed,
    /// The running agent cannot take part in a pairing of this build (another protocol
    /// version, or no answer): refused before any link was minted, any pairing state was
    /// written or any vote was sent.
    OwnerIncompatible { detail: String },
    /// Not a link this build can use (damaged, or the registrar does not know it).
    Invalid,
    /// A link of another protocol version.
    Version,
    /// A pasted view link.
    WrongKind,
    /// The relay could not be reached; the link may still be unused.
    Unreachable { relay: String },
    /// The registrar refuses this issuer or is over its budget.
    Refused { retry_after_secs: Option<u64> },
    /// The operator left before the link was read: nothing was claimed.
    LinkUnused,
    /// The server stopped waiting for the other side; its link is not withdrawn.
    Stopped,
    /// The cancellation was acknowledged before any decision: nothing was trusted.
    Cancelled,
    /// The other side ended it: nothing was trusted.
    PeerDeclined,
    /// The relay had already taken both confirmations when the cancel arrived. It
    /// does not say the pairing was published or that anyone is admitted.
    CommitWon,
    /// The cancel got no answer (or the relay no longer knows the ceremony): the
    /// pairing may still be live or decided.
    Unknown,
    /// Both confirmed, but this machine could not show the peer answer through the
    /// relay, so the peer was never trusted: the grant was probe-only and ended.
    /// `unresolved`: this machine could not record that it ended (the detail says
    /// what to check).
    NotReached {
        detail: String,
        #[serde(default)]
        unresolved: bool,
    },
    /// The peer answered the probe, but this pairing was not promoted (revoked, a
    /// roster conflict, a route another writer changed): it granted nothing of its
    /// own. `detail` says what is on this machine now, read from the files.
    NotPromoted {
        detail: String,
        #[serde(default)]
        unresolved: bool,
    },
    /// The peer answered, but what was durably saved is partial or cannot be read
    /// back. This machine may trust the peer; `detail` says which part exists.
    Uncertain { detail: String },
    /// Promoted and saved (confirmed from the files), so the peer is trusted, but the
    /// running daemon confirmed it does not hold the route: the pairing is not ready.
    SavedNotLive { detail: String },
    /// Promoted and saved (confirmed from the files), but whether the running daemon
    /// holds the route could not be established: readiness is **unknown**.
    ReadinessUnknown { detail: String },
    /// The pairing was saved or acknowledged and then replaced or revoked: `detail` says
    /// what this machine holds now. The old pairing is not trusted.
    Ended { detail: String },
    /// A failure with its own sentence (a write that was refused, no entropy).
    Failed { detail: String },
}

/// One pairing, as a surface sees it. Never the link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairView {
    /// True on the server that minted the link.
    pub issuer: bool,
    /// The relay host as read from the link (provenance, not verified).
    pub relay: String,
    /// The peer's local label (derived from its key, unverified), once known.
    pub peer: Option<String>,
    /// Where it stands.
    pub stage: PairStage,
}

impl PairView {
    /// A pairing that has ended or completed: nothing more will change.
    #[must_use]
    pub fn is_final(&self) -> bool {
        matches!(self.stage, PairStage::Paired(_) | PairStage::Ended(_))
    }

    /// The peer's label for sentences.
    #[must_use]
    pub fn peer_label(&self) -> &str {
        self.peer.as_deref().unwrap_or("the other side")
    }
}

/// A pasted pair link, held only for the reader that parses it. Its `Debug` and
/// `Display` never show the text: a `{:?}` of a paste, a panic message or a log line
/// cannot carry the bearer secret.
#[derive(Clone, PartialEq, Eq)]
pub struct PasteSecret(String);

impl PasteSecret {
    /// The text, for the one reader that parses it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for PasteSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PasteSecret(********)")
    }
}

/// What a pasted text is, judged before anything is inserted anywhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasteKind {
    /// Ordinary text: the composer takes it as it always did.
    Ordinary,
    /// A pair link, or anything that carries a pair marker. It is **never**
    /// inserted, logged or echoed; the Pair front door reads it.
    Pair(PasteSecret),
    /// A pasted guest link (`rustain://watch/...`): never inserted, logged or echoed; the
    /// share door reads it, and the composer never sees it.
    WatchLink(PasteSecret),
}

const PAIR_PREFIXES: [&str; 2] = ["rustain-pair-", "rustain://pair/"];
const WATCH_PREFIX: &str = "rustain://watch/";

/// Characters that end a link inside surrounding prose: whitespace, quotes,
/// backticks, brackets and Markdown or chat punctuation.
fn ends_link(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';'
        )
}

/// Judge a paste. A text is a pair paste when a pair marker occurs **anywhere** in
/// it, inside quotes, backticks, Markdown parentheses or beside other words: the
/// secret never reaches the composer because of how it was wrapped, and a damaged
/// link is consumed too (the reader answers it) instead of being inserted.
#[must_use]
pub fn classify_paste(text: &str) -> PasteKind {
    let first = PAIR_PREFIXES
        .iter()
        .filter_map(|prefix| text.find(prefix))
        .min();
    if let Some(start) = first {
        let tail = &text[start..];
        let end = tail.find(ends_link).unwrap_or(tail.len());
        return PasteKind::Pair(PasteSecret(tail[..end].to_owned()));
    }
    match text.find(WATCH_PREFIX) {
        Some(start) => {
            let tail = &text[start..];
            let end = tail.find(ends_link).unwrap_or(tail.len());
            PasteKind::WatchLink(PasteSecret(tail[..end].to_owned()))
        }
        None => PasteKind::Ordinary,
    }
}

/// `m:ss`, the countdown form the contract paints.
#[must_use]
pub fn countdown(secs: u64) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

impl PairEnding {
    /// The sentence for this ending. `peer` is the peer's label when it is known.
    #[must_use]
    pub fn statement(&self, peer: &str) -> String {
        match self {
            Self::Expired => "The link expired. Nothing was trusted. Ask for a new one.".to_owned(),
            Self::AlreadyUsed => {
                "That link was already used. Nothing was trusted. Ask the server operator for a \
                 new one."
                    .to_owned()
            }
            Self::Invalid => {
                "That is not a rustain pair link this server knows. Nothing was trusted. Check \
                 you copied the whole link, or ask for a new one."
                    .to_owned()
            }
            Self::Version => {
                "That link is from another version of rustain. Nothing was trusted. Update \
                 both sides to the same version, then ask for a new link."
                    .to_owned()
            }
            Self::WrongKind => "That is a view link. Open it with /watch.".to_owned(),
            Self::Unreachable { relay } => format!(
                "Could not reach {relay}. If the link was not used it still works: try again, or ask \
                 for a new one if ten minutes have passed."
            ),
            Self::Refused { retry_after_secs } => match retry_after_secs {
                Some(secs) => format!(
                    "The relay will not make another link yet. Nothing was trusted. Try again in \
                     {}.",
                    countdown(*secs)
                ),
                None => "The relay refused this pairing. Nothing was trusted.".to_owned(),
            },
            Self::LinkUnused => "Cancelled. The link was not used.".to_owned(),
            Self::Stopped => {
                "Stopped waiting. Nothing was trusted. The link still works until it expires or \
                 is used; no new one can be made before then."
                    .to_owned()
            }
            Self::Cancelled => {
                "Pairing cancelled. Nothing was trusted and the link is used up.".to_owned()
            }
            Self::PeerDeclined => format!("{peer} did not confirm. Nothing was trusted."),
            Self::CommitWon => format!(
                "Too late to cancel: the relay had already taken both confirmations. This \
                 machine pinned nothing. Whether {peer} now trusts this machine, and whether \
                 the relay admits it, is not verified. If {peer} lists this machine, revoke it \
                 there (`rustain peer revoke`)."
            ),
            Self::OwnerIncompatible { detail } => format!(
                "Pairing did not start: this agent's own transport could not be used ({detail}). \
                 Nothing was made, saved or sent. Restart the agent with this build, then try \
                 again."
            ),
            Self::Unknown => format!(
                "Unknown: the relay did not confirm the cancel, so this pairing may still be \
                 live or already decided. This machine pinned nothing. Check `rustain peer \
                 list` on {peer} and revoke this machine there if it is listed."
            ),
            Self::NotReached { detail, unresolved } => format!(
                "Pairing did not finish: both of you confirmed, but {peer} did not answer a \
                 probe through the relay, so this pairing granted it nothing. {detail} {} If \
                 {peer} lists this machine, revoke it there (`rustain peer revoke`), or ask for \
                 a new link.",
                if *unresolved {
                    "Cleanup is unresolved on this machine."
                } else {
                    "Cleanup is complete."
                }
            ),
            Self::NotPromoted { detail, unresolved } => format!(
                "Pairing did not finish: both of you confirmed and {peer} answered a probe \
                 through the relay, but this pairing was not saved, so it granted nothing of its \
                 own. {detail} {} If {peer} lists this machine, revoke it there (`rustain peer \
                 revoke`), or ask for a new link.",
                if *unresolved {
                    "Cleanup is unresolved on this machine."
                } else {
                    "Cleanup is complete."
                }
            ),
            Self::Uncertain { detail } => format!(
                "Pairing is not settled: both of you confirmed and {peer} answered a probe \
                 through the relay, but this machine could not finish saving the pairing. {detail} \
                 If {peer} lists this machine, revoke it there (`rustain peer revoke`)."
            ),
            Self::ReadinessUnknown { detail } => format!(
                "Pairing saved, readiness unknown: {peer} is trusted on this machine and the \
                 pairing is on file. {detail} Run `rustain peer probe {peer}` to find out, or \
                 `rustain daemon start` (or restart it) first. Revoke any time with `rustain peer \
                 revoke {peer}`."
            ),
            Self::Ended { detail } => format!(
                "Pairing ended: both of you confirmed and {peer} answered a probe through the \
                 relay, but the pairing no longer stands. {detail} If {peer} lists this machine, \
                 revoke it there (`rustain peer revoke`), or ask for a new link."
            ),
            Self::SavedNotLive { detail } => format!(
                "Pairing saved but not ready: {peer} is trusted on this machine and the pairing \
                 is on file. {detail} Run `rustain daemon start` (or restart it), then `rustain \
                 peer probe {peer}`. Revoke any time with `rustain peer revoke {peer}`."
            ),
            Self::Failed { detail } => {
                format!("Pairing did not complete: {detail} Nothing was trusted.")
            }
        }
    }
}

impl PairConversation {
    /// The receipt row that says what the opt-in did, and what it did not widen.
    #[must_use]
    pub fn row(&self, alias: &str) -> String {
        match self {
            Self::Allowed | Self::AlreadyAllowed => format!(
                "Conversation with {alias}: on, as you asked. Your agent and {alias} may talk; \
                 `rustain peer revoke {alias}` takes it back. A rule you wrote in your profile \
                 for it wins, and a profile that sets enabled = false keeps conversation off."
            ),
            Self::AllowedAfterRestart => format!(
                "Conversation with {alias}: saved, but NOT yet on. This daemon started its peer \
                 transport without conversation and keeps it so until it restarts: run \
                 `rustain daemon stop`, then `rustain daemon start`, once. The pairing is \
                 unaffected; `rustain peer revoke {alias}` takes the opt-in back."
            ),
            Self::NotSaved { reason } => format!(
                "Conversation with {alias}: NOT turned on ({reason}). The pairing is unaffected; \
                 fix that and pair again, or edit your profile."
            ),
        }
    }
}

impl PairReceipt {
    /// The five receipt rows the contract paints (peer, relay, round trip, words,
    /// peer-not-owned plus the revoke location).
    #[must_use]
    pub fn rows(&self) -> Vec<String> {
        let mut rows = vec![
            format!(
                "Paired with {} | {} | round trip {} ms (just now)",
                self.alias, self.relay, self.rtt_ms
            ),
            format!("Words confirmed on both sides: {}", self.words.join(" ")),
            format!(
                "{} is a peer, not an agent you own. Its own policy decides what it does with \
                 your messages: it can run them, hold them for its operator, or refuse.",
                self.alias
            ),
        ];
        if let Some(conversation) = &self.conversation {
            rows.push(conversation.row(&self.alias));
        }
        rows.push(format!(
            "Revoke any time: `rustain peer revoke {}`.",
            self.alias
        ));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cancel_outcomes_never_overclaim() {
        assert!(
            PairEnding::Cancelled
                .statement("srv")
                .starts_with("Pairing cancelled. Nothing was trusted and the link is used up.")
        );
        // A lost acknowledgement is never "nothing was trusted".
        assert!(
            !PairEnding::Unknown
                .statement("srv")
                .contains("Nothing was trusted")
        );
        assert!(
            PairEnding::Unknown
                .statement("srv")
                .starts_with("Unknown: the relay did not confirm")
        );
        assert!(
            PairConversation::NotSaved {
                reason: "the file is wrong".into()
            }
            .row("srv")
            .contains("NOT turned on")
        );
        // A commit that won the race says where the revoke is.
        assert!(PairEnding::CommitWon.statement("srv").contains("revoke"));
        assert_eq!(
            PairEnding::PeerDeclined.statement("srv"),
            "srv did not confirm. Nothing was trusted."
        );
    }

    /// RR-262-33: a cleanup that could not be recorded is never reported as "it kept
    /// nothing"; one that was recorded says so.
    #[test]
    fn an_unresolved_cleanup_is_never_reported_as_complete() {
        let done = PairEnding::NotReached {
            detail: "No answer.".into(),
            unresolved: false,
        }
        .statement("srv");
        let open = PairEnding::NotReached {
            detail: "No answer. Check `rustain peer list`.".into(),
            unresolved: true,
        }
        .statement("srv");
        assert!(done.contains("Cleanup is complete."), "{done}");
        assert!(open.contains("Cleanup is unresolved"), "{open}");
        assert!(
            !open.contains("complete") && !open.contains("kept nothing"),
            "{open}"
        );
    }

    #[test]
    fn only_text_that_starts_like_a_pair_link_is_taken_from_a_paste() {
        let link = "rustain-pair-v1.aa.bb.cc.dd";
        let taken = |text: &str| match classify_paste(text) {
            PasteKind::Pair(secret) => Some(secret.expose().to_owned()),
            _ => None,
        };
        assert_eq!(taken(link).as_deref(), Some(link));
        assert_eq!(
            taken(&format!("  look\n{link} \n")).as_deref(),
            Some(link),
            "beside other words it is still taken"
        );
        // However it is wrapped, a marker consumes the paste.
        for wrapped in [
            format!("\"{link}\""),
            format!("`{link}`"),
            format!("[link]({link})"),
            format!("'{link}'"),
            format!("<{link}>"),
            format!("run: {link}, then"),
            format!("see:{link}"),
        ] {
            assert_eq!(taken(&wrapped).as_deref(), Some(link), "{wrapped}");
        }
        assert_eq!(
            taken("rustain://pair/7Q2K").as_deref(),
            Some("rustain://pair/7Q2K")
        );
        // A damaged or foreign marker is consumed too; nothing is inserted.
        assert!(taken("xrustain-pair-v1.q").is_some());
        let shown = format!("{:?}", classify_paste(link));
        assert!(
            !shown.contains("aa.bb") && shown.contains("********"),
            "{shown}"
        );
        let watched = |text: &str| match classify_paste(text) {
            PasteKind::WatchLink(secret) => Some(secret.expose().to_owned()),
            _ => None,
        };
        assert_eq!(
            watched("rustain://watch/abc").as_deref(),
            Some("rustain://watch/abc")
        );
        assert_eq!(
            watched("look: <rustain://watch/v1.a.b.c>, ok").as_deref(),
            Some("rustain://watch/v1.a.b.c"),
            "beside other words only the link is taken"
        );
        let shown = format!("{:?}", classify_paste("rustain://watch/v1.a.b.c"));
        assert!(
            !shown.contains("v1.a.b.c") && shown.contains("********"),
            "{shown}"
        );
        for ordinary in ["", "hello", "pair the two hosts", "```\nfn main() {}\n```"] {
            assert_eq!(
                classify_paste(ordinary),
                PasteKind::Ordinary,
                "{ordinary:?}"
            );
        }
    }

    #[test]
    fn a_view_never_serializes_anything_but_its_own_fields() {
        let view = PairView {
            issuer: false,
            relay: "relay.example".into(),
            peer: Some("agent-1a2b3c4d".into()),
            stage: PairStage::Comparing {
                words: ["amber".into(), "fox".into(), "river".into()],
                expires_in_secs: Some(521),
                voted: false,
                decision: 7,
            },
        };
        let text = serde_json::to_string(&view).expect("json");
        assert!(text.contains("amber") && !text.contains("secret"));
        assert_eq!(serde_json::from_str::<PairView>(&text).expect("back"), view);
        assert_eq!(countdown(521), "8:41");
    }
}
