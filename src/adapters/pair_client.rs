//! The endpoint's typed view of the rendezvous (Story 26.2, ADR-26-2-01 §3).
//!
//! Every message an endpoint sends is built here from the domain's own signature
//! constructors, and the words an endpoint shows are derived **here, from the
//! registrar's public status, by the endpoint itself**: both commitments and both
//! openings are re-verified under the keys the link and the claim bound, and the
//! transcript is recomputed rather than copied. A registrar that shows the two
//! screens different histories gets two different word triples, and the humans
//! comparing them decline.

use ed25519_dalek::{Signer as _, SigningKey};
use rand_core::RngCore as _;

use crate::adapters::pair_rendezvous::{CallError, Rendezvous};
use crate::adapters::pair_wire::{
    CancelRequest, ClaimRequest, CommitRequest, MintChallengeReply, MintReply, MintRequest,
    PairLink, RevealRequest, Route, StatusReply, StatusRequest, VoteRequest,
};
use crate::domain::services::pairing::{
    CeremonyId, Hex, PublicKey, Role, SignedCommitment, TranscriptInputs, Vote, cancel_message,
    claim_message, commitment_message, commitment_of, link_digest, mint_message, transcript_digest,
    verify, vote_message, words_of,
};

/// An endpoint's public key as the pairing protocol writes it.
#[must_use]
pub fn public_key(key: &SigningKey) -> PublicKey {
    Hex(key.verifying_key().to_bytes())
}

fn sign(key: &SigningKey, message: [u8; 32]) -> Hex<64> {
    Hex(key.sign(&message).to_bytes())
}

/// A fresh 256-bit contribution. `None` only if the OS has no entropy.
#[must_use]
pub fn fresh_contribution() -> Option<[u8; 32]> {
    let mut bytes = [0_u8; 32];
    rand_core::OsRng.try_fill_bytes(&mut bytes).ok()?;
    Some(bytes)
}

/// What both endpoints derive and compare.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Derived {
    /// The transcript digest both sides sign a yes for.
    pub transcript: [u8; 32],
    /// Its three words.
    pub words: [&'static str; 3],
}

/// Recompute the transcript from public status, verifying every proof in it.
/// `None` unless both commitments are signed by the right keys, both openings
/// match them, and the registrar's own transcript agrees.
#[must_use]
pub fn derive(ceremony: &CeremonyId, status: &StatusReply) -> Option<Derived> {
    let presenter = status.presenter?;
    let [Some(issuer_commit), Some(presenter_commit)] = status.commitments else {
        return None;
    };
    let [Some(issuer_open), Some(presenter_open)] = status.openings else {
        return None;
    };
    for (role, key, signed, opening) in [
        (Role::Issuer, status.issuer, issuer_commit, issuer_open),
        (Role::Presenter, presenter, presenter_commit, presenter_open),
    ] {
        if !verify(
            &key,
            &commitment_message(ceremony, role, &signed.commitment.0),
            &signed.signature,
        ) || commitment_of(ceremony, role, &key, &opening.0) != signed.commitment.0
        {
            return None;
        }
    }
    let transcript = transcript_digest(&TranscriptInputs {
        ceremony,
        origin: &status.origin,
        deadline: &status.deadline,
        issuer: &status.issuer,
        presenter: &presenter,
        commitments: [&issuer_commit.commitment.0, &presenter_commit.commitment.0],
        contributions: [&issuer_open.0, &presenter_open.0],
    });
    if status
        .transcript
        .is_some_and(|theirs| theirs.0 != transcript)
    {
        return None;
    }
    Some(Derived {
        transcript,
        words: words_of(&transcript),
    })
}

/// What an endpoint saved locally when it showed the words, and judges every later
/// status against: the ceremony, its origin and deadline, both keys, the transcript
/// it derived, and the generation of its own pending grant. Verification uses
/// **these**, never keys or a transcript taken from a later status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedCeremony {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// The origin the link named.
    pub origin: String,
    /// The registrar's deadline.
    pub deadline: crate::domain::services::pairing::Deadline,
    /// The issuer's key.
    pub issuer: PublicKey,
    /// The presenter's key.
    pub presenter: PublicKey,
    /// The transcript the words were derived from.
    pub transcript: [u8; 32],
    /// The generation of the local pending grant this ceremony belongs to.
    pub generation: u64,
}

impl SavedCeremony {
    /// Save what a status showed at the moment the words were derived from it.
    #[must_use]
    pub fn bind(
        ceremony: &CeremonyId,
        status: &StatusReply,
        derived: &Derived,
        generation: u64,
    ) -> Option<Self> {
        Some(Self {
            ceremony: *ceremony,
            origin: status.origin.clone(),
            deadline: status.deadline,
            issuer: status.issuer,
            presenter: status.presenter?,
            transcript: derived.transcript,
            generation,
        })
    }
}

/// Which approvals this endpoint has **verified itself** against what it saved: the
/// status must still describe the same ceremony (origin, deadline, both keys), and
/// each role's signed vote must carry that role, the saved transcript and a
/// signature that verifies under that role's saved key. The status's `voted`
/// booleans and its `publication` are claims of the registrar and prove neither.
#[must_use]
pub fn approvals(saved: &SavedCeremony, status: &StatusReply) -> [bool; 2] {
    if status.origin != saved.origin
        || status.deadline != saved.deadline
        || status.issuer != saved.issuer
        || status.presenter != Some(saved.presenter)
    {
        return [false, false];
    }
    let check = |role: Role, key: PublicKey, vote: &Option<Vote>| {
        vote.as_ref().is_some_and(|vote| {
            vote.role == role
                && vote.transcript.0 == saved.transcript
                && verify(
                    &key,
                    &vote_message(role, &vote.transcript.0),
                    &vote.signature,
                )
        })
    };
    [
        check(Role::Issuer, saved.issuer, &status.votes[0]),
        check(Role::Presenter, saved.presenter, &status.votes[1]),
    ]
}

/// The registrar's routes, typed.
pub struct PairApi {
    rendezvous: Rendezvous,
}

fn nothing(_: serde_json::Value) {}

impl PairApi {
    /// Talk to `rendezvous`.
    #[must_use]
    pub fn new(rendezvous: Rendezvous) -> Self {
        Self { rendezvous }
    }

    /// Mint an invitation as the delegated issuer `key`.
    pub fn mint(&self, key: &SigningKey) -> Result<PairLink, CallError> {
        let challenge: MintChallengeReply = self
            .rendezvous
            .call(Route::MintChallenge, &serde_json::json!({}))?;
        let issuer = public_key(key);
        let reply: MintReply = self.rendezvous.call(
            Route::Mint,
            &MintRequest {
                issuer,
                nonce: challenge.nonce,
                signature: sign(
                    key,
                    mint_message(self.rendezvous.origin(), &challenge.nonce.0),
                ),
            },
        )?;
        Ok(PairLink {
            origin: self.rendezvous.origin().to_owned(),
            issuer,
            ceremony: reply.ceremony,
            secret: reply.secret,
        })
    }

    /// Present `link` as `key`, proving possession of it.
    pub fn claim(&self, link: &PairLink, key: &SigningKey) -> Result<(), CallError> {
        let presenter = public_key(key);
        self.rendezvous
            .call(
                Route::Claim,
                &ClaimRequest {
                    ceremony: link.ceremony,
                    secret: link.secret,
                    presenter,
                    signature: sign(
                        key,
                        claim_message(&link.ceremony, &link_digest(&link.secret.0), &presenter),
                    ),
                },
            )
            .map(nothing)
    }

    /// Publish `role`'s signed commitment to `contribution`.
    pub fn commit(
        &self,
        ceremony: &CeremonyId,
        role: Role,
        key: &SigningKey,
        contribution: &[u8; 32],
    ) -> Result<(), CallError> {
        let commitment = commitment_of(ceremony, role, &public_key(key), contribution);
        self.rendezvous
            .call(
                Route::Commit,
                &CommitRequest {
                    ceremony: *ceremony,
                    role,
                    commitment: SignedCommitment {
                        commitment: Hex(commitment),
                        signature: sign(key, commitment_message(ceremony, role, &commitment)),
                    },
                },
            )
            .map(nothing)
    }

    /// Open `role`'s contribution (only after both commitments are published).
    pub fn reveal(
        &self,
        ceremony: &CeremonyId,
        role: Role,
        contribution: &[u8; 32],
    ) -> Result<(), CallError> {
        self.rendezvous
            .call(
                Route::Reveal,
                &RevealRequest {
                    ceremony: *ceremony,
                    role,
                    contribution: Hex(*contribution),
                },
            )
            .map(nothing)
    }

    /// Say *the words match* for exactly this transcript.
    pub fn vote(
        &self,
        ceremony: &CeremonyId,
        role: Role,
        key: &SigningKey,
        transcript: &[u8; 32],
    ) -> Result<(), CallError> {
        self.rendezvous
            .call(
                Route::Vote,
                &VoteRequest {
                    ceremony: *ceremony,
                    role,
                    vote: Vote {
                        role,
                        transcript: Hex(*transcript),
                        signature: sign(key, vote_message(role, transcript)),
                    },
                },
            )
            .map(nothing)
    }

    /// The ceremony's public state.
    pub fn status(&self, ceremony: &CeremonyId) -> Result<StatusReply, CallError> {
        self.rendezvous.call(
            Route::Status,
            &StatusRequest {
                ceremony: *ceremony,
            },
        )
    }

    /// End the ceremony: the words differ, or the person declined.
    pub fn cancel(
        &self,
        ceremony: &CeremonyId,
        role: Role,
        key: &SigningKey,
    ) -> Result<(), CallError> {
        self.rendezvous
            .call(
                Route::Cancel,
                &CancelRequest {
                    ceremony: *ceremony,
                    role,
                    signature: sign(key, cancel_message(ceremony, role)),
                },
            )
            .map(nothing)
    }
}

/// Drives both ends of one ceremony in-process, for the witnesses that need a
/// real registrar, publisher and TLS in the loop.
#[cfg(test)]
pub(crate) mod testing {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::adapters::pair_wire::Publication;

    /// What a driven ceremony ended with.
    pub struct Outcome {
        pub link: PairLink,
        pub issuer_words: [&'static str; 3],
        pub presenter_words: [&'static str; 3],
        pub status: StatusReply,
    }

    /// Mint, claim, exchange commitments and openings, derive both word triples,
    /// vote with every side in `voters`, and wait for the registrar to report an
    /// end state (publication settled) or give up after five seconds.
    pub fn drive(
        issuer_api: &PairApi,
        presenter_api: &PairApi,
        issuer: &SigningKey,
        presenter: &SigningKey,
        voters: &[Role],
    ) -> Result<Outcome, CallError> {
        let link = issuer_api.mint(issuer)?;
        presenter_api.claim(&link, presenter)?;
        let id = link.ceremony;
        let (a, b) = (
            fresh_contribution().expect("entropy"),
            fresh_contribution().expect("entropy"),
        );
        issuer_api.commit(&id, Role::Issuer, issuer, &a)?;
        presenter_api.commit(&id, Role::Presenter, presenter, &b)?;
        issuer_api.reveal(&id, Role::Issuer, &a)?;
        presenter_api.reveal(&id, Role::Presenter, &b)?;
        let issuer_view = derive(&id, &issuer_api.status(&id)?).expect("issuer derives");
        let presenter_view = derive(&id, &presenter_api.status(&id)?).expect("presenter derives");
        assert_eq!(issuer_view.transcript, presenter_view.transcript);
        for role in voters {
            match role {
                Role::Issuer => {
                    issuer_api.vote(&id, Role::Issuer, issuer, &issuer_view.transcript)?
                }
                Role::Presenter => {
                    presenter_api.vote(
                        &id,
                        Role::Presenter,
                        presenter,
                        &presenter_view.transcript,
                    )?;
                }
            }
        }
        let started = Instant::now();
        let status = loop {
            let status = issuer_api.status(&id)?;
            let settled = matches!(
                status.publication,
                Publication::Published | Publication::Refused
            );
            if settled || voters.len() < 2 || started.elapsed() > Duration::from_secs(5) {
                break status;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        Ok(Outcome {
            link,
            issuer_words: issuer_view.words,
            presenter_words: presenter_view.words,
            status,
        })
    }
}
