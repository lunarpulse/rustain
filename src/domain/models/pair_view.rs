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
}

/// How a pairing ended without completing, or completed without reach.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "ending")]
pub enum PairEnding {
    /// The invitation's ten minutes ended. Nothing was trusted.
    Expired,
    /// The link was already used.
    AlreadyUsed,
    /// Not a link this build can use (damaged, or the registrar does not know it).
    Invalid,
    /// A link of another protocol version.
    Version,
    /// A pasted view link.
    WrongKind,
    /// The relay could not be reached; the link is still unused.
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
    /// The decision had already been made when the cancel arrived.
    CommitWon,
    /// The cancel got no answer: the pairing may be complete.
    Unknown,
    /// Both confirmed and the pin is saved, but reach was not shown.
    NotReached { detail: String },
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

/// What a pasted text is, judged before anything is inserted anywhere.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PasteKind {
    /// Ordinary text: the composer takes it as it always did.
    Ordinary,
    /// A pair link, or anything that starts like one. It is **never** inserted,
    /// logged or echoed; the Pair front door reads it. The token is returned only
    /// for that reader.
    Pair(String),
    /// A pasted view link (`/watch`): a pointer, never a silent reroute.
    WatchLink,
}

const PAIR_PREFIXES: [&str; 2] = ["rustain-pair-", "rustain://pair/"];
const WATCH_PREFIX: &str = "rustain://watch/";

/// Judge a paste. A text is a pair paste when **any** whitespace-separated token
/// starts like a pair link: the secret never reaches the composer because it was
/// pasted next to other words, and a damaged or foreign pair prefix is consumed
/// too (the reader answers it) instead of being inserted.
#[must_use]
pub fn classify_paste(text: &str) -> PasteKind {
    let mut tokens = text.split_whitespace();
    let mut watch = false;
    for token in tokens.by_ref() {
        if PAIR_PREFIXES.iter().any(|prefix| token.starts_with(prefix)) {
            return PasteKind::Pair(token.to_owned());
        }
        watch |= token.starts_with(WATCH_PREFIX);
    }
    if watch {
        PasteKind::WatchLink
    } else {
        PasteKind::Ordinary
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
                "Could not reach {relay}. The link is still unused: try again, or ask for a new \
                 one if ten minutes have passed."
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
                "Pairing completed at the relay before the cancel arrived. This machine did not \
                 pin {peer}. If {peer} lists this machine, revoke it there \
                 (`rustain peer revoke`)."
            ),
            Self::Unknown => format!(
                "Unknown: {peer} did not confirm the cancel. This pairing may be complete. Check \
                 `rustain peer list` and revoke {peer} with `rustain peer revoke` if it is listed."
            ),
            Self::NotReached { detail } => format!(
                "Paired: both of you confirmed and {peer} is saved on this machine, but its \
                 reach was not shown. {detail}"
            ),
            Self::Failed { detail } => {
                format!("Pairing did not complete: {detail} Nothing was trusted.")
            }
        }
    }
}

impl PairReceipt {
    /// The five receipt rows the contract paints (peer, relay, round trip, words,
    /// peer-not-owned plus the revoke location).
    #[must_use]
    pub fn rows(&self) -> Vec<String> {
        vec![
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
            format!("Revoke any time: `rustain peer revoke {}`.", self.alias),
        ]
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
                .starts_with("Unknown: srv did not confirm")
        );
        // A commit that won the race says where the revoke is.
        assert!(PairEnding::CommitWon.statement("srv").contains("revoke"));
        assert_eq!(
            PairEnding::PeerDeclined.statement("srv"),
            "srv did not confirm. Nothing was trusted."
        );
    }

    #[test]
    fn only_text_that_starts_like_a_pair_link_is_taken_from_a_paste() {
        let link = "rustain-pair-v1.aa.bb.cc.dd";
        assert_eq!(classify_paste(link), PasteKind::Pair(link.to_owned()));
        assert_eq!(
            classify_paste(&format!("  look\n{link} \n")),
            PasteKind::Pair(link.to_owned()),
            "beside other words it is still taken"
        );
        assert_eq!(
            classify_paste("rustain://pair/7Q2K"),
            PasteKind::Pair("rustain://pair/7Q2K".to_owned())
        );
        assert_eq!(classify_paste("rustain://watch/abc"), PasteKind::WatchLink);
        for ordinary in [
            "",
            "hello",
            "pair the two hosts",
            "xrustain-pair-v1.q",
            "```\nfn main() {}\n```",
        ] {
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
            },
        };
        let text = serde_json::to_string(&view).expect("json");
        assert!(text.contains("amber") && !text.contains("secret"));
        assert_eq!(serde_json::from_str::<PairView>(&text).expect("back"), view);
        assert_eq!(countdown(521), "8:41");
    }
}
