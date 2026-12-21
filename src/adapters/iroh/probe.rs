//! The content-free liveness probe (Story 26.2, ADR-26-2-01 §5).
//!
//! A probe answers one question — *is the peer I pinned there, admitting me, on
//! this path?* — and **nothing else**. It is not a message: it has no sender
//! sequence, no feed position, no application text, no tool or approval, and no
//! way to reach the delivery front door. Structurally:
//!
//! * the receiver side lives entirely in the transport's accept loop and answers
//!   from a [`ProbeGate`] verdict; the frame channel that feeds ingress, the
//!   consent wait, the conversation and the model is never touched, so no probe
//!   can create a user node, a dialog or a model request;
//! * the challenge is fixed (`{"probe":1,"nonce":…}`, 16 random bytes), the reply
//!   is a closed set of classes or the responder's signature over that nonce and
//!   both identities, and both are a few hundred bytes at most;
//! * the verdict is the **same** per-frame pin check every ordinary frame gets,
//!   re-read each time (so a revoked peer is refused on a warm connection), and a
//!   peer is answered at most [`PROBES_PER_PEER_PER_SECOND`] times a second.
//!
//! There is no fallback to a `PeerMessage("ping")`: a peer that cannot answer a
//! probe has not been reached, and says nothing about consent.

use std::time::Duration;

use async_trait::async_trait;
use ed25519_dalek::{Signer as _, SigningKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::domain::models::{PathObservation, PeerId};

/// How long a challenger waits for the answer once the challenge is on the wire.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Accepted probes per peer per second.
pub const PROBES_PER_PEER_PER_SECOND: u32 = 4;

/// Probes one connection may send in a second before it is closed.
pub(super) const PROBES_PER_CONNECTION_PER_SECOND: u32 = 8;

/// Probes the whole responder evaluates in a second (each costs a roster read);
/// the rest are shed.
pub const PROBES_GLOBAL_PER_SECOND: u32 = 256;

/// Challenges remembered per connection, so a repeated one is refused.
pub(super) const REMEMBERED_NONCES: usize = 256;

/// A one-second counting window.
#[derive(Debug, Default)]
pub struct Budget {
    started: Option<std::time::Instant>,
    used: u32,
}

impl Budget {
    /// Spend one unit at `now`; `false` when the current second is already spent.
    pub fn charge(&mut self, now: std::time::Instant, limit: u32) -> bool {
        match self.started {
            Some(started) if now.duration_since(started) < Duration::from_secs(1) => {}
            _ => {
                self.started = Some(now);
                self.used = 0;
            }
        }
        if self.used >= limit {
            return false;
        }
        self.used += 1;
        true
    }
}

/// Longest probe message either way, in bytes.
pub(super) const MAX_PROBE_BYTES: usize = 1024;

/// What the receiver's gate decided about one challenge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeAdmission {
    /// The peer is pinned right now and within its rate.
    Admit,
    /// The peer is not admitted right now.
    NotAdmitted,
    /// Admitted, but over its rate: no answer is given this time.
    Busy,
    /// The responder is over its own probe budget: nothing is read or answered and
    /// the connection is closed.
    Shed,
}

/// The receiver-side decision: the per-frame pin verdict and the rate cap. The
/// production gate is `WorkspaceProbeGate`; with none installed a probe is
/// treated exactly like any other unreadable frame.
#[async_trait]
pub trait ProbeGate: Send + Sync {
    /// Decide whether to answer a probe from `peer` (the identity QUIC bound to
    /// the connection) now.
    async fn admit(&self, peer: &PeerId) -> ProbeAdmission;
}

/// A fixed challenge.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Challenge {
    pub(super) probe: u8,
    pub(super) nonce: String,
}

/// The closed set of answers.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Answer {
    pub(super) probe: u8,
    pub(super) result: AnswerResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sig: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AnswerResult {
    Ok,
    NotAdmitted,
    Busy,
}

/// The bytes the responder signs: this nonce, from this challenger, to this
/// responder. A reply cannot be replayed to another challenger or answered for
/// another nonce.
pub(super) fn reply_digest(
    nonce: &[u8; 16],
    challenger: &[u8; 32],
    responder: &[u8; 32],
) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"rustain-probe-v1");
    hash.update(nonce);
    hash.update(challenger);
    hash.update(responder);
    hash.finalize().into()
}

pub(super) fn challenge_bytes(nonce: &[u8; 16]) -> Vec<u8> {
    serde_json::to_vec(&Challenge {
        probe: 1,
        nonce: hex::encode(nonce),
    })
    .unwrap_or_default()
}

/// Parse a challenge, if these bytes are one.
pub(super) fn parse_challenge(bytes: &[u8]) -> Option<[u8; 16]> {
    if bytes.len() > MAX_PROBE_BYTES {
        return None;
    }
    let challenge: Challenge = serde_json::from_slice(bytes).ok()?;
    if challenge.probe != 1 {
        return None;
    }
    hex::decode(challenge.nonce).ok()?.try_into().ok()
}

/// The receiver's answer to a challenge.
pub(super) fn answer_bytes(
    admission: ProbeAdmission,
    nonce: &[u8; 16],
    challenger: &[u8; 32],
    key: &SigningKey,
) -> Vec<u8> {
    let answer = match admission {
        ProbeAdmission::Admit => {
            let responder = key.verifying_key().to_bytes();
            let signature = key.sign(&reply_digest(nonce, challenger, &responder));
            Answer {
                probe: 1,
                result: AnswerResult::Ok,
                nonce: Some(hex::encode(nonce)),
                sig: Some(hex::encode(signature.to_bytes())),
            }
        }
        ProbeAdmission::NotAdmitted => Answer {
            probe: 1,
            result: AnswerResult::NotAdmitted,
            nonce: None,
            sig: None,
        },
        // `Shed` is handled by the caller (the connection is closed); if one ever got
        // here it still answers nothing that could be mistaken for reach.
        ProbeAdmission::Busy | ProbeAdmission::Shed => Answer {
            probe: 1,
            result: AnswerResult::Busy,
            nonce: None,
            sig: None,
        },
    };
    serde_json::to_vec(&answer).unwrap_or_default()
}

/// What a matched, authenticated answer reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeOutcome {
    /// Challenge written to answer read, on this host's own clock.
    pub rtt: Duration,
    /// How the exchange travelled: the path selected **after** the answer was read,
    /// which is the path that carried it unless it changed meanwhile
    /// ([`Self::path_stable`]).
    pub path: PathObservation,
    /// The selected path was the same before the challenge was answered and after the
    /// answer was in. When it is not, a path migrated during the exchange and no path
    /// can be credited with the reply.
    pub path_stable: bool,
    /// The one path this exchange's own stream traffic travelled, from per-path counters
    /// read before and after it; `None` when that cannot be told (traffic on two paths,
    /// a path that closed meanwhile, no path at all). Equal samples of the selected path
    /// are **not** evidence of this, so a relay is credited with an exchange only
    /// through this field.
    pub attributed: Option<PathObservation>,
}

/// Why a probe did not report the peer reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeFailure {
    /// No connection could be made, or no route exists for this peer.
    Unreachable(String),
    /// The peer answered that it does not admit this host.
    NotAdmitted,
    /// The peer answered that it is over its probe rate.
    Busy,
    /// A probe to this peer is already outstanding.
    Outstanding,
    /// Nothing usable arrived in time: the outcome is unknown.
    NoReply,
    /// An answer arrived that does not match this challenge or this peer.
    Mismatch,
}

/// Judge an answer to the challenge `nonce` sent to `responder`.
pub(super) fn judge_answer(
    bytes: &[u8],
    nonce: &[u8; 16],
    challenger: &[u8; 32],
    responder: &[u8; 32],
) -> Result<(), ProbeFailure> {
    if bytes.is_empty() || bytes.len() > MAX_PROBE_BYTES {
        return Err(ProbeFailure::NoReply);
    }
    let answer: Answer = serde_json::from_slice(bytes).map_err(|_| ProbeFailure::Mismatch)?;
    if answer.probe != 1 {
        return Err(ProbeFailure::Mismatch);
    }
    match answer.result {
        AnswerResult::NotAdmitted => return Err(ProbeFailure::NotAdmitted),
        AnswerResult::Busy => return Err(ProbeFailure::Busy),
        AnswerResult::Ok => {}
    }
    let echoed = answer
        .nonce
        .and_then(|text| hex::decode(text).ok())
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok());
    if echoed.as_ref() != Some(nonce) {
        return Err(ProbeFailure::Mismatch);
    }
    let signature = answer
        .sig
        .and_then(|text| hex::decode(text).ok())
        .and_then(|bytes| <[u8; 64]>::try_from(bytes).ok())
        .ok_or(ProbeFailure::Mismatch)?;
    ed25519_dalek::VerifyingKey::from_bytes(responder)
        .and_then(|key| {
            key.verify_strict(
                &reply_digest(nonce, challenger, responder),
                &ed25519_dalek::Signature::from_bytes(&signature),
            )
        })
        .map_err(|_| ProbeFailure::Mismatch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn ids() -> ([u8; 32], [u8; 32]) {
        (
            key(1).verifying_key().to_bytes(),
            key(2).verifying_key().to_bytes(),
        )
    }

    #[test]
    fn a_matching_authenticated_answer_is_the_only_reach() {
        let (challenger, responder) = ids();
        let nonce = [7_u8; 16];
        let answer = answer_bytes(ProbeAdmission::Admit, &nonce, &challenger, &key(2));
        assert_eq!(
            judge_answer(&answer, &nonce, &challenger, &responder),
            Ok(())
        );
        // Another nonce, another challenger, another responder, a flipped bit.
        assert_eq!(
            judge_answer(&answer, &[8; 16], &challenger, &responder),
            Err(ProbeFailure::Mismatch)
        );
        assert_eq!(
            judge_answer(
                &answer,
                &nonce,
                &key(3).verifying_key().to_bytes(),
                &responder
            ),
            Err(ProbeFailure::Mismatch)
        );
        assert_eq!(
            judge_answer(
                &answer,
                &nonce,
                &challenger,
                &key(3).verifying_key().to_bytes()
            ),
            Err(ProbeFailure::Mismatch)
        );
        let mut forged = answer.clone();
        let at = forged.windows(3).position(|w| w == b"sig").expect("sig") + 8;
        forged[at] = if forged[at] == b'0' { b'1' } else { b'0' };
        assert_eq!(
            judge_answer(&forged, &nonce, &challenger, &responder),
            Err(ProbeFailure::Mismatch)
        );
    }

    #[test]
    fn refusals_are_classes_and_garbage_is_never_reach() {
        let (challenger, responder) = ids();
        let nonce = [7_u8; 16];
        for (admission, expected) in [
            (ProbeAdmission::NotAdmitted, ProbeFailure::NotAdmitted),
            (ProbeAdmission::Busy, ProbeFailure::Busy),
        ] {
            let answer = answer_bytes(admission, &nonce, &challenger, &key(2));
            assert_eq!(
                judge_answer(&answer, &nonce, &challenger, &responder),
                Err(expected)
            );
        }
        for bad in [
            &b""[..],
            b"{}",
            b"not json",
            br#"{"probe":2,"result":"ok"}"#,
            br#"{"probe":1,"result":"ok"}"#,
        ] {
            assert!(judge_answer(bad, &nonce, &challenger, &responder).is_err());
        }
        // An accepted-looking verdict of the ordinary frame protocol is no answer.
        assert!(
            judge_answer(
                br#"{"outcome":"accepted"}"#,
                &nonce,
                &challenger,
                &responder
            )
            .is_err()
        );
    }

    #[test]
    fn a_challenge_is_fixed_and_a_frame_is_not_one() {
        let nonce = [9_u8; 16];
        assert_eq!(parse_challenge(&challenge_bytes(&nonce)), Some(nonce));
        assert_eq!(
            parse_challenge(br#"{"probe":1,"nonce":"00","text":"hi"}"#),
            None
        );
        assert_eq!(parse_challenge(br#"{"probe":1,"nonce":"00"}"#), None);
        assert_eq!(parse_challenge(br#"{"probe":1,"nonce":"zz"}"#), None);
        assert_eq!(parse_challenge(&vec![b'a'; MAX_PROBE_BYTES + 1]), None);
        assert_eq!(parse_challenge(br#"{"header":{}}"#), None);
    }
}
