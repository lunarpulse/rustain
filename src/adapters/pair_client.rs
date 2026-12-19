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
    CancelRequest, ClaimRequest, CommitRequest, ErrorCode, MintChallengeReply, MintReply,
    MintRequest, PairLink, RevealRequest, Route, StatusReply, StatusRequest, VoteRequest,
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

/// What this endpoint knows for itself before it shows any words: independent of
/// everything the registrar later reports about the ceremony.
pub struct Expectation<'a> {
    /// The ceremony this endpoint joined.
    pub ceremony: &'a CeremonyId,
    /// The role this endpoint plays.
    pub role: Role,
    /// This host's own identity key.
    pub key: PublicKey,
    /// The issuer named by the pasted link (the presenter's side only).
    pub link_issuer: Option<PublicKey>,
    /// The origin this endpoint actually contacted.
    pub origin: &'a str,
    /// This endpoint's own contribution.
    pub contribution: &'a [u8; 32],
}

/// Whether `status` describes **this host's own** ceremony: the local role's key
/// is this host's key, the issuer is the one the pasted link named, the origin is
/// the one contacted, and the commitment and opening of the local role are the ones
/// this host made. A registrar that presents two identities of its own choosing
/// fails here, before any words are shown or any pending grant is recorded.
#[must_use]
pub fn bound_to_this_host(expected: &Expectation<'_>, status: &StatusReply) -> bool {
    let index = match expected.role {
        Role::Issuer => 0,
        Role::Presenter => 1,
    };
    let local_key = match expected.role {
        Role::Issuer => status.issuer == expected.key,
        Role::Presenter => status.presenter == Some(expected.key),
    };
    let issuer = match expected.role {
        Role::Issuer => true,
        Role::Presenter => expected.link_issuer == Some(status.issuer),
    };
    let commitment = commitment_of(
        expected.ceremony,
        expected.role,
        &expected.key,
        expected.contribution,
    );
    local_key
        && issuer
        && status.origin == expected.origin
        && status.commitments[index]
            .as_ref()
            .is_some_and(|signed| signed.commitment.0 == commitment)
        && status.openings[index]
            .as_ref()
            .is_some_and(|opening| &opening.0 == expected.contribution)
}

/// The registrar's routes, typed.
pub struct PairApi {
    rendezvous: Rendezvous,
    /// Whether to ask status for the countdown. Cleared for a registrar that
    /// answers the extra request field as malformed (an older build).
    expiry: std::sync::atomic::AtomicBool,
}

fn nothing(_: serde_json::Value) {}

impl PairApi {
    /// Talk to `rendezvous`.
    #[must_use]
    pub fn new(rendezvous: Rendezvous) -> Self {
        Self {
            rendezvous,
            expiry: std::sync::atomic::AtomicBool::new(true),
        }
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
        use std::sync::atomic::Ordering::Relaxed;
        let ask = |expiry| {
            self.rendezvous.call(
                Route::Status,
                &StatusRequest {
                    ceremony: *ceremony,
                    expiry,
                },
            )
        };
        if !self.expiry.load(Relaxed) {
            return ask(false);
        }
        match ask(true) {
            // An older registrar denies the extra field: ask the old way, once, and
            // remember (the countdown is display only).
            Err(CallError::Refused { reply, .. }) if reply.error == ErrorCode::BadRequest => {
                self.expiry.store(false, Relaxed);
                ask(false)
            }
            other => other,
        }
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

    pub(crate) fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    /// A status a registrar of our choosing could present: its issuer and presenter
    /// are `issuer` and `presenter`, and both commitments and openings are valid
    /// under those keys.
    pub(crate) fn status(
        id: &CeremonyId,
        issuer: &SigningKey,
        presenter: &SigningKey,
    ) -> (StatusReply, [u8; 32], [u8; 32]) {
        let (a, b) = ([1_u8; 32], [2_u8; 32]);
        let commit = |role, signer: &SigningKey, c: &[u8; 32]| {
            let commitment = commitment_of(id, role, &public_key(signer), c);
            SignedCommitment {
                commitment: Hex(commitment),
                signature: sign(signer, commitment_message(id, role, &commitment)),
            }
        };
        let deadline: crate::domain::services::pairing::Deadline = serde_json::from_str(&format!(
            "{{\"boot\":\"{}\",\"expires_nanos\":5}}",
            "00".repeat(16)
        ))
        .expect("deadline");
        (
            StatusReply {
                phase: crate::domain::services::pairing::Phase::Comparing,
                origin: "https://relay.example".to_owned(),
                issuer: public_key(issuer),
                presenter: Some(public_key(presenter)),
                deadline,
                commitments: [
                    Some(commit(Role::Issuer, issuer, &a)),
                    Some(commit(Role::Presenter, presenter, &b)),
                ],
                openings: [Some(Hex(a)), Some(Hex(b))],
                transcript: None,
                voted: [false, false],
                votes: [None, None],
                publication: Publication::NotDecided,
                expires_in_secs: None,
            },
            a,
            b,
        )
    }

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

#[cfg(test)]
mod binding_tests {
    use super::testing::{key, status};
    use super::*;

    #[test]
    fn a_registrar_presenting_identities_of_its_own_choosing_is_not_this_hosts_ceremony() {
        let id = Hex([9; 16]);
        let (issuer, me, stranger) = (key(1), key(2), key(3));
        let (honest, _, mine) = status(&id, &issuer, &me);
        let expected =
            |role, own: &SigningKey, link_issuer, origin: &'static str, c: &'static [u8; 32]| {
                Expectation {
                    ceremony: Box::leak(Box::new(id)),
                    role,
                    key: public_key(own),
                    link_issuer,
                    origin,
                    contribution: c,
                }
            };
        let mine: &'static [u8; 32] = Box::leak(Box::new(mine));
        let link_issuer = Some(public_key(&issuer));
        let origin = "https://relay.example";
        assert!(bound_to_this_host(
            &expected(Role::Presenter, &me, link_issuer, origin, mine),
            &honest
        ));
        // The registrar swaps in a presenter that is not this host.
        let (other, _, _) = status(&id, &issuer, &stranger);
        assert!(!bound_to_this_host(
            &expected(Role::Presenter, &me, link_issuer, origin, mine),
            &other
        ));
        // The registrar presents an issuer the pasted link never named.
        let (impostor, _, _) = status(&id, &stranger, &me);
        assert!(!bound_to_this_host(
            &expected(Role::Presenter, &me, link_issuer, origin, mine),
            &impostor
        ));
        // Another origin than the one contacted.
        assert!(!bound_to_this_host(
            &expected(
                Role::Presenter,
                &me,
                link_issuer,
                "https://elsewhere.example",
                mine
            ),
            &honest
        ));
        // A commitment or opening that is not this host's own.
        let foreign: &'static [u8; 32] = Box::leak(Box::new([7_u8; 32]));
        assert!(!bound_to_this_host(
            &expected(Role::Presenter, &me, link_issuer, origin, foreign),
            &honest
        ));
        // The issuing side binds its own key the same way.
        let (server_view, theirs, _) = status(&id, &issuer, &me);
        let theirs: &'static [u8; 32] = Box::leak(Box::new(theirs));
        assert!(bound_to_this_host(
            &expected(Role::Issuer, &issuer, None, origin, theirs),
            &server_view
        ));
        assert!(!bound_to_this_host(
            &expected(Role::Issuer, &stranger, None, origin, theirs),
            &server_view
        ));
    }
}
