//! The one-exchange pairing ceremony (Story 26.2, ADR-26-2-01 §§3 and 5).
//!
//! Pure decision logic and no I/O: the registrar and the publisher feed it
//! authenticated events and a clock reading, and persist what it returns. Nothing
//! here reads a file, a socket, the system clock or a random source, so every
//! ordering, expiry and replay rule below is a deterministic function of its
//! inputs.
//!
//! # What the ceremony decides
//!
//! * **One link, one presenter.** The first valid claim binds the link to one
//!   presenter key and consumes it; nobody else can start a comparison with it.
//! * **Commit before reveal.** Both endpoints sign a commitment to a fresh random
//!   contribution before either contribution is opened, so neither can steer the
//!   three words.
//! * **The words bind everything.** [`transcript_digest`] covers the version,
//!   ceremony, origin, expiry, both keys, both commitments and both openings; the
//!   words are its first 33 bits ([`words_of`]).
//! * **Two independent decisions.** Each side signs a role-specific *yes* for
//!   exactly that transcript. [`Ceremony::decide`] commits only with both, inside
//!   the deadline, on the registrar's own monotonic clock.
//! * **Bounded.** Mints per issuer per 600 s, active ceremonies, and the number of
//!   bad proofs one ceremony tolerates are all capped; a restart cannot refresh
//!   any budget or revive a link.
//!
//! The words are not credentials and an endpoint clock authorizes nothing.

use std::collections::BTreeMap;
use std::time::Duration;

use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest as _, Sha256};

use crate::domain::models::PeerId;

/// Wire/transcript version bound into every digest and signature.
pub const PROTOCOL_VERSION: u8 = 1;

/// How long an invitation lives on the registrar's monotonic clock.
pub const INVITATION_TTL: Duration = Duration::from_secs(600);

/// Invitations one issuer may mint in any rolling [`MINT_WINDOW`].
pub const MINTS_PER_WINDOW: usize = 6;

/// The rolling window the mint budget is counted in.
pub const MINT_WINDOW: Duration = Duration::from_secs(600);

/// Live ceremonies one issuer may hold.
pub const MAX_ACTIVE_PER_ISSUER: usize = 1;

/// Live ceremonies the registrar holds in total.
pub const MAX_ACTIVE_TOTAL: usize = 64;

/// Bad proofs one ceremony absorbs before it is burnt.
pub const MAX_BAD_PROOFS: u8 = 3;

/// Terminal ceremonies kept for status; older ones are dropped and can never
/// authorize anything (an unknown ID is refused, not trusted).
pub const MAX_TERMINAL_KEPT: usize = 256;

const WORDS_TEXT: &str = include_str!("pairing_words.txt");

/// SHA-256 of the pinned English BIP-39 list exactly as `pairing_words.txt`
/// carries it (2048 lowercase words, one per line, trailing newline).
pub const WORD_LIST_SHA256: &str =
    "2f5eed53a4727b4bf8880d8f3f199efc90e58503646d9ff8eff3a2ed3b24dbda";

// ─── byte newtypes ──────────────────────────────────────────────────────────

/// `N` bytes that serialize as lowercase hex.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hex<const N: usize>(pub [u8; N]);

impl<const N: usize> std::fmt::Debug for Hex<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", hex::encode(self.0))
    }
}

impl<const N: usize> Serialize for Hex<N> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(self.0))
    }
}

impl<'de, const N: usize> Deserialize<'de> for Hex<N> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        let bytes = hex::decode(&text).map_err(serde::de::Error::custom)?;
        <[u8; N]>::try_from(bytes)
            .map(Self)
            .map_err(|_| serde::de::Error::custom(format!("expected {N} bytes of hex")))
    }
}

/// An Ed25519 endpoint key.
pub type PublicKey = Hex<32>;
/// A non-reusable ceremony identifier.
pub type CeremonyId = Hex<16>;

/// Which end of the ceremony a message belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Role {
    /// The server that minted the link.
    Issuer,
    /// The endpoint that pasted it.
    Presenter,
}

impl Role {
    pub(crate) fn index(self) -> usize {
        match self {
            Self::Issuer => 0,
            Self::Presenter => 1,
        }
    }
    fn tag(self) -> [u8; 1] {
        [self.index() as u8 + 1]
    }
}

// ─── the registrar's clock ──────────────────────────────────────────────────

/// One reading of the registrar service's suspend-inclusive monotonic clock,
/// with the boot it belongs to. Readings from different boots are incomparable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClockReading {
    /// The kernel boot identifier.
    pub boot: Hex<16>,
    /// Nanoseconds on that boot's monotonic clock.
    pub nanos: u64,
}

/// The registrar's clock. The only expiry authority.
pub trait RegistrarClock {
    /// The current reading.
    fn now(&self) -> ClockReading;
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

/// When an invitation stops being usable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deadline {
    boot: Hex<16>,
    expires_nanos: u64,
}

impl Deadline {
    /// `ttl` after `issued`.
    #[must_use]
    pub fn after(issued: &ClockReading, ttl: Duration) -> Self {
        Self {
            boot: issued.boot,
            expires_nanos: issued.nanos.saturating_add(nanos(ttl)),
        }
    }

    /// Strictly before the deadline, on the same boot. At the deadline, after it,
    /// or on another boot the invitation is dead.
    #[must_use]
    pub fn is_live(&self, now: &ClockReading) -> bool {
        now.boot == self.boot && now.nanos < self.expires_nanos
    }

    /// How long is left, or `None` when it is dead (at or after the deadline, or
    /// another boot).
    #[must_use]
    pub fn remaining(&self, now: &ClockReading) -> Option<Duration> {
        self.is_live(now)
            .then(|| Duration::from_nanos(self.expires_nanos - now.nanos))
    }
}

// ─── digests, commitments, transcript, words ────────────────────────────────

/// SHA-256 over a domain tag and length-prefixed fields: no two different field
/// lists, and no two domains, can produce the same input.
fn digest(domain: &str, fields: &[&[u8]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"rustain-pair-v1/");
    hash.update(domain.as_bytes());
    hash.update([0]);
    hash.update([PROTOCOL_VERSION]);
    for field in fields {
        hash.update((field.len() as u32).to_be_bytes());
        hash.update(field);
    }
    hash.finalize().into()
}

/// The hash a link secret is stored as; the registrar never keeps the secret.
#[must_use]
pub fn link_digest(secret: &[u8; 32]) -> [u8; 32] {
    digest("link", &[secret])
}

/// The commitment to one endpoint's random contribution.
#[must_use]
pub fn commitment_of(
    ceremony: &CeremonyId,
    role: Role,
    key: &PublicKey,
    contribution: &[u8; 32],
) -> [u8; 32] {
    digest("commit", &[&ceremony.0, &role.tag(), &key.0, contribution])
}

/// What an endpoint signs to publish its commitment.
#[must_use]
pub fn commitment_message(ceremony: &CeremonyId, role: Role, commitment: &[u8; 32]) -> [u8; 32] {
    digest("commitment-sig", &[&ceremony.0, &role.tag(), commitment])
}

/// What an endpoint signs to say *yes, the words match*: this role, exactly this
/// transcript, nothing else.
#[must_use]
pub fn vote_message(role: Role, transcript: &[u8; 32]) -> [u8; 32] {
    digest("vote-yes", &[&role.tag(), transcript])
}

/// What the issuer signs to ask for one invitation: this origin, this
/// registrar-chosen nonce, nothing reusable.
#[must_use]
pub fn mint_message(origin: &str, nonce: &[u8; 32]) -> [u8; 32] {
    digest("mint", &[origin.as_bytes(), nonce])
}

/// What a presenter signs to prove it holds the key it presents: this ceremony,
/// this link (by digest), this key.
#[must_use]
pub fn claim_message(ceremony: &CeremonyId, link: &[u8; 32], presenter: &PublicKey) -> [u8; 32] {
    digest("claim", &[&ceremony.0, link, &presenter.0])
}

/// What a participant signs to end an undecided ceremony.
#[must_use]
pub fn cancel_message(ceremony: &CeremonyId, role: Role) -> [u8; 32] {
    digest("cancel", &[&ceremony.0, &role.tag()])
}

/// Everything the three words are derived from.
#[derive(Debug, Clone, Copy)]
pub struct TranscriptInputs<'a> {
    /// The ceremony.
    pub ceremony: &'a CeremonyId,
    /// The origin the link names.
    pub origin: &'a str,
    /// The registrar's deadline, so an extended lifetime changes the words.
    pub deadline: &'a Deadline,
    /// The issuer's key.
    pub issuer: &'a PublicKey,
    /// The presenter's key.
    pub presenter: &'a PublicKey,
    /// Both commitments, issuer then presenter.
    pub commitments: [&'a [u8; 32]; 2],
    /// Both openings, issuer then presenter.
    pub contributions: [&'a [u8; 32]; 2],
}

/// The canonical, domain-separated transcript digest.
#[must_use]
pub fn transcript_digest(inputs: &TranscriptInputs<'_>) -> [u8; 32] {
    digest(
        "transcript",
        &[
            &inputs.ceremony.0,
            inputs.origin.as_bytes(),
            &inputs.deadline.boot.0,
            &inputs.deadline.expires_nanos.to_be_bytes(),
            &inputs.issuer.0,
            &inputs.presenter.0,
            inputs.commitments[0],
            inputs.commitments[1],
            inputs.contributions[0],
            inputs.contributions[1],
        ],
    )
}

fn word_list() -> impl Iterator<Item = &'static str> {
    WORDS_TEXT.lines()
}

/// The three words for a transcript: its first 33 bits as three 11-bit indices.
///
/// For uniform honest randomness a fixed attempt to make both screens match
/// blindly succeeds with probability at most 2⁻³³.
#[must_use]
pub fn words_of(transcript: &[u8; 32]) -> [&'static str; 3] {
    let bits = transcript[..5]
        .iter()
        .fold(0_u64, |acc, byte| (acc << 8) | u64::from(*byte));
    let index = |slot: u32| ((bits >> (29 - 11 * slot)) & 0x7ff) as usize;
    [0, 1, 2].map(|slot| word_list().nth(index(slot)).unwrap_or("?"))
}

/// Whether `signature` is `key`'s strict Ed25519 signature over `message`.
#[must_use]
pub fn verify(key: &PublicKey, message: &[u8], signature: &Hex<64>) -> bool {
    VerifyingKey::from_bytes(&key.0)
        .and_then(|key| key.verify_strict(message, &Signature::from_bytes(&signature.0)))
        .is_ok()
}

// ─── the ceremony ───────────────────────────────────────────────────────────

/// A published commitment with the endpoint's signature over it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedCommitment {
    /// [`commitment_of`] the endpoint's contribution.
    pub commitment: Hex<32>,
    /// Signature over [`commitment_message`].
    pub signature: Hex<64>,
}

/// An endpoint's signed *yes* for one transcript.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vote {
    /// The role the voter claims.
    pub role: Role,
    /// The transcript voted on.
    pub transcript: Hex<32>,
    /// Signature over [`vote_message`].
    pub signature: Hex<64>,
}

/// Why a ceremony ended without trust.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AbortReason {
    /// A participant said the words differ.
    Rejected(Role),
    /// The deadline passed.
    Expired,
    /// Too many bad proofs.
    AttemptBudget,
    /// The registrar restarted before a decision.
    Restart,
    /// The session was lost or abandoned.
    Abandoned,
}

/// Where a ceremony stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    /// Minted, not yet claimed.
    Unclaimed,
    /// A presenter is bound; commitments and reveals are being exchanged.
    Claimed,
    /// Both openings verified; the words are fixed and votes are being collected.
    Comparing,
    /// Both votes counted inside the deadline: publication is authorized.
    Committed,
    /// Ended with no trust, for good.
    Aborted(AbortReason),
}

/// Why an event was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Refusal {
    /// At or after the deadline (or on another boot).
    Expired,
    /// The link was already used, by the winner or anyone else.
    AlreadyUsed,
    /// The link secret does not match.
    BadLink,
    /// This event does not belong to the current phase.
    WrongPhase,
    /// A reveal before both commitments were published.
    OutOfOrder,
    /// The issuer cannot also present.
    SelfPairing,
    /// A signature does not verify under the key bound to that role.
    BadSignature,
    /// An opening does not match its commitment.
    BadOpening,
    /// A vote naming the other role.
    ReflectedRole,
    /// A vote for a different transcript (another ceremony, even with the same
    /// keys and roles).
    TranscriptMismatch,
    /// A different vote for a role that already voted.
    Duplicate,
    /// The decision needs both votes.
    Unconfirmed,
    /// The bad-proof budget is spent; the ceremony is burnt.
    BudgetSpent,
    /// The ceremony already ended.
    Terminal(AbortReason),
}

/// What [`Ceremony::decide`] authorizes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Publish this pair. The caller persists the irrevocable decision first.
    Commit(CommitRecord),
    /// Already committed: status only, never reapplied.
    AlreadyCommitted,
}

/// The facts a publisher binds a decision to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRecord {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// The exact transcript both sides voted on.
    pub transcript: Hex<32>,
    /// The issuer's key.
    pub issuer: PublicKey,
    /// The presenter's key.
    pub presenter: PublicKey,
}

/// One pairing attempt, as the registrar and publisher hold it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ceremony {
    id: CeremonyId,
    origin: String,
    issuer: PublicKey,
    deadline: Deadline,
    link: Hex<32>,
    phase: Phase,
    presenter: Option<PublicKey>,
    commitments: [Option<SignedCommitment>; 2],
    openings: [Option<Hex<32>>; 2],
    transcript: Option<Hex<32>>,
    votes: [Option<Vote>; 2],
    bad_proofs: u8,
}

impl Ceremony {
    /// A fresh, unclaimed invitation. Only the link's digest is kept.
    #[must_use]
    pub fn mint(
        id: CeremonyId,
        origin: String,
        issuer: PublicKey,
        link_secret: &[u8; 32],
        deadline: Deadline,
    ) -> Self {
        Self {
            id,
            origin,
            issuer,
            deadline,
            link: Hex(link_digest(link_secret)),
            phase: Phase::Unclaimed,
            presenter: None,
            commitments: [None; 2],
            openings: [None; 2],
            transcript: None,
            votes: [None; 2],
            bad_proofs: 0,
        }
    }

    /// The ceremony identifier.
    #[must_use]
    pub fn id(&self) -> &CeremonyId {
        &self.id
    }

    /// Where it stands.
    #[must_use]
    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// The issuer.
    #[must_use]
    pub fn issuer(&self) -> &PublicKey {
        &self.issuer
    }

    /// The origin the link names.
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    /// When the invitation dies, on the registrar's clock.
    #[must_use]
    pub fn deadline(&self) -> Deadline {
        self.deadline
    }

    /// The published commitments, issuer then presenter.
    #[must_use]
    pub fn commitments(&self) -> [Option<SignedCommitment>; 2] {
        self.commitments
    }

    /// The verified openings, issuer then presenter.
    #[must_use]
    pub fn openings(&self) -> [Option<Hex<32>>; 2] {
        self.openings
    }

    /// The counted votes, issuer then presenter.
    #[must_use]
    pub fn votes(&self) -> [Option<Vote>; 2] {
        self.votes
    }

    /// The presenter bound by the first valid claim.
    #[must_use]
    pub fn presenter(&self) -> Option<&PublicKey> {
        self.presenter.as_ref()
    }

    /// The transcript, once both openings are verified.
    #[must_use]
    pub fn transcript(&self) -> Option<&Hex<32>> {
        self.transcript.as_ref()
    }

    /// The words both screens show, once the transcript is fixed.
    #[must_use]
    pub fn words(&self) -> Option<[&'static str; 3]> {
        self.transcript.as_ref().map(|t| words_of(&t.0))
    }

    /// Still able to progress.
    #[must_use]
    pub fn is_active(&self, now: &ClockReading) -> bool {
        matches!(
            self.phase,
            Phase::Unclaimed | Phase::Claimed | Phase::Comparing
        ) && self.deadline.is_live(now)
    }

    fn key_of(&self, role: Role) -> Option<&PublicKey> {
        match role {
            Role::Issuer => Some(&self.issuer),
            Role::Presenter => self.presenter.as_ref(),
        }
    }

    fn abort(&mut self, reason: AbortReason) {
        if !matches!(self.phase, Phase::Committed | Phase::Aborted(_)) {
            self.phase = Phase::Aborted(reason);
        }
    }

    /// Refuse anything on an ended ceremony, and end one whose deadline passed.
    fn live(&mut self, now: &ClockReading) -> Result<(), Refusal> {
        match self.phase {
            Phase::Aborted(reason) => return Err(Refusal::Terminal(reason)),
            Phase::Committed => return Err(Refusal::WrongPhase),
            _ => {}
        }
        if !self.deadline.is_live(now) {
            self.abort(AbortReason::Expired);
            return Err(Refusal::Expired);
        }
        Ok(())
    }

    /// Count a bad proof; the last one the budget allows burns the ceremony.
    fn bad(&mut self, refusal: Refusal) -> Refusal {
        self.bad_proofs = self.bad_proofs.saturating_add(1);
        if self.bad_proofs >= MAX_BAD_PROOFS {
            self.abort(AbortReason::AttemptBudget);
            return Refusal::BudgetSpent;
        }
        refusal
    }

    /// The first valid presentation binds the link to `presenter` and consumes
    /// it. Anyone after, including the winner again, is refused.
    pub fn claim(
        &mut self,
        link_secret: &[u8; 32],
        presenter: PublicKey,
        now: &ClockReading,
    ) -> Result<(), Refusal> {
        if self.phase != Phase::Unclaimed {
            return match self.phase {
                Phase::Aborted(reason) => Err(Refusal::Terminal(reason)),
                _ => Err(Refusal::AlreadyUsed),
            };
        }
        self.live(now)?;
        if self.link.0 != link_digest(link_secret) {
            return Err(Refusal::BadLink);
        }
        if presenter == self.issuer {
            return Err(Refusal::SelfPairing);
        }
        self.presenter = Some(presenter);
        self.phase = Phase::Claimed;
        Ok(())
    }

    /// Publish `role`'s signed commitment.
    pub fn commit(
        &mut self,
        role: Role,
        signed: SignedCommitment,
        now: &ClockReading,
    ) -> Result<(), Refusal> {
        self.live(now)?;
        if self.phase != Phase::Claimed || self.commitments[role.index()].is_some() {
            return Err(Refusal::WrongPhase);
        }
        let key = *self.key_of(role).ok_or(Refusal::WrongPhase)?;
        let message = commitment_message(&self.id, role, &signed.commitment.0);
        if !verify(&key, &message, &signed.signature) {
            return Err(self.bad(Refusal::BadSignature));
        }
        self.commitments[role.index()] = Some(signed);
        Ok(())
    }

    /// Open `role`'s contribution. Neither side may reveal until both
    /// commitments are published, so neither can choose after seeing the other.
    pub fn reveal(
        &mut self,
        role: Role,
        contribution: [u8; 32],
        now: &ClockReading,
    ) -> Result<(), Refusal> {
        self.live(now)?;
        if self.phase != Phase::Claimed || self.openings[role.index()].is_some() {
            return Err(Refusal::WrongPhase);
        }
        let (Some(issuer), Some(presenter)) = (self.commitments[0], self.commitments[1]) else {
            return Err(Refusal::OutOfOrder);
        };
        let key = *self.key_of(role).ok_or(Refusal::WrongPhase)?;
        let expected = [issuer, presenter][role.index()].commitment;
        if commitment_of(&self.id, role, &key, &contribution) != expected.0 {
            return Err(self.bad(Refusal::BadOpening));
        }
        self.openings[role.index()] = Some(Hex(contribution));
        if let (Some(a), Some(b), Some(presenter_key)) =
            (self.openings[0], self.openings[1], self.presenter)
        {
            self.transcript = Some(Hex(transcript_digest(&TranscriptInputs {
                ceremony: &self.id,
                origin: &self.origin,
                deadline: &self.deadline,
                issuer: &self.issuer,
                presenter: &presenter_key,
                commitments: [&issuer.commitment.0, &presenter.commitment.0],
                contributions: [&a.0, &b.0],
            })));
            self.phase = Phase::Comparing;
        }
        Ok(())
    }

    /// Count `role`'s signed *yes*. It must name that role, this ceremony's
    /// transcript, and verify under the key bound to that role.
    pub fn vote(&mut self, role: Role, vote: Vote, now: &ClockReading) -> Result<(), Refusal> {
        self.live(now)?;
        if self.phase != Phase::Comparing {
            return Err(Refusal::WrongPhase);
        }
        if vote.role != role {
            return Err(self.bad(Refusal::ReflectedRole));
        }
        if self.transcript != Some(vote.transcript) {
            return Err(self.bad(Refusal::TranscriptMismatch));
        }
        let key = *self.key_of(role).ok_or(Refusal::WrongPhase)?;
        if !verify(
            &key,
            &vote_message(vote.role, &vote.transcript.0),
            &vote.signature,
        ) {
            return Err(self.bad(Refusal::BadSignature));
        }
        match self.votes[role.index()] {
            None => {
                self.votes[role.index()] = Some(vote);
                Ok(())
            }
            Some(existing) if existing == vote => Ok(()),
            Some(_) => Err(Refusal::Duplicate),
        }
    }

    /// A participant (authenticated by the caller's session) said the words
    /// differ. Nothing is trusted and the link is used up.
    pub fn reject(&mut self, role: Role) {
        if matches!(self.phase, Phase::Claimed | Phase::Comparing) {
            self.abort(AbortReason::Rejected(role));
        }
    }

    /// The session was lost or abandoned before a decision.
    pub fn abandon(&mut self) {
        if matches!(self.phase, Phase::Claimed | Phase::Comparing) {
            self.abort(AbortReason::Abandoned);
        }
    }

    /// The registrar restarted: nothing undecided survives, a decision does.
    pub fn restarted(&mut self) {
        if !matches!(self.phase, Phase::Committed | Phase::Aborted(_)) {
            self.abort(AbortReason::Restart);
        }
    }

    /// The irrevocable decision: both roles voted yes on this transcript and the
    /// deadline has not passed. Checked here, on the registrar's own clock, at
    /// the moment of decision.
    pub fn decide(&mut self, now: &ClockReading) -> Result<Decision, Refusal> {
        if self.phase == Phase::Committed {
            return Ok(Decision::AlreadyCommitted);
        }
        self.live(now)?;
        if self.phase != Phase::Comparing {
            return Err(Refusal::WrongPhase);
        }
        let (Some(transcript), Some(presenter)) = (self.transcript, self.presenter) else {
            return Err(Refusal::WrongPhase);
        };
        if self.votes[0].is_none() || self.votes[1].is_none() {
            return Err(Refusal::Unconfirmed);
        }
        self.phase = Phase::Committed;
        Ok(Decision::Commit(CommitRecord {
            ceremony: self.id,
            transcript,
            issuer: self.issuer,
            presenter,
        }))
    }
}

// ─── the mint budget ────────────────────────────────────────────────────────

/// Why a mint was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MintRefusal {
    /// The issuer already minted [`MINTS_PER_WINDOW`] in the rolling window.
    RateLimited {
        /// When the oldest charge ages out.
        retry_after: Duration,
    },
    /// After a restart on another boot, or with an unreadable ledger, no link is
    /// issued until a full quiet window has passed.
    Quiet {
        /// How long is left.
        retry_after: Duration,
    },
    /// The issuer already holds a live ceremony.
    IssuerBusy,
    /// The registrar holds [`MAX_ACTIVE_TOTAL`] live ceremonies.
    AtCapacity,
    /// This ceremony ID exists.
    DuplicateId,
}

/// Mints charged per issuer, restart-safe.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MintLedger {
    boot: Option<Hex<16>>,
    charges: Vec<(PublicKey, u64)>,
    quiet_until: Option<u64>,
}

impl MintLedger {
    /// Charge one mint to `issuer`. Claim, reconnect and Later never call this
    /// and nothing ever refunds it.
    pub fn charge(&mut self, issuer: &PublicKey, now: &ClockReading) -> Result<(), MintRefusal> {
        if self.boot != Some(now.boot) {
            // First use on this boot: nothing earlier can be aged.
            self.boot = Some(now.boot);
            self.charges.clear();
        }
        if let Some(until) = self.quiet_until {
            if now.nanos < until {
                return Err(MintRefusal::Quiet {
                    retry_after: Duration::from_nanos(until - now.nanos),
                });
            }
            self.quiet_until = None;
        }
        let window = nanos(MINT_WINDOW);
        self.charges
            .retain(|(_, at)| now.nanos < at.saturating_add(window));
        let mine: Vec<u64> = self
            .charges
            .iter()
            .filter(|(key, _)| key == issuer)
            .map(|(_, at)| *at)
            .collect();
        if mine.len() >= MINTS_PER_WINDOW {
            let oldest = mine.into_iter().min().unwrap_or(now.nanos);
            return Err(MintRefusal::RateLimited {
                retry_after: Duration::from_nanos(
                    oldest.saturating_add(window).saturating_sub(now.nanos),
                ),
            });
        }
        self.charges.push((*issuer, now.nanos));
        Ok(())
    }
}

/// What the store held when the registrar started.
#[derive(Debug)]
pub enum PreviousState {
    /// There was no state: a first start.
    Fresh,
    /// State existed but could not be read: continuity is uncertain.
    Unreadable,
    /// The last persisted state.
    Loaded(Registry),
}

/// The registrar's whole mutable state: the mint budget and every ceremony.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    ledger: MintLedger,
    ceremonies: BTreeMap<String, Ceremony>,
}

impl Registry {
    /// State for a (re)started registrar.
    ///
    /// Every undecided ceremony is burnt (a link cannot revive after a restart);
    /// a committed one stays as status. The mint budget survives a restart on the
    /// same boot. On another boot, or when the previous state is unreadable, the
    /// clock continuity is uncertain, so no link is issued for a full quiet
    /// window.
    #[must_use]
    pub fn recover(previous: PreviousState, now: &ClockReading) -> Self {
        let quiet = Some(now.nanos.saturating_add(nanos(MINT_WINDOW)));
        let mut registry = match previous {
            PreviousState::Fresh => return Self::default(),
            PreviousState::Unreadable => {
                return Self {
                    ledger: MintLedger {
                        boot: Some(now.boot),
                        charges: Vec::new(),
                        quiet_until: quiet,
                    },
                    ceremonies: BTreeMap::new(),
                };
            }
            PreviousState::Loaded(registry) => registry,
        };
        for ceremony in registry.ceremonies.values_mut() {
            ceremony.restarted();
        }
        if registry.ledger.boot != Some(now.boot) {
            registry.ledger = MintLedger {
                boot: Some(now.boot),
                charges: Vec::new(),
                quiet_until: quiet,
            };
        }
        registry.compact();
        registry
    }

    /// Drop ended ceremonies beyond the status the registrar keeps. A dropped ID
    /// is unknown, and unknown authorizes nothing.
    pub fn compact(&mut self) {
        self.ceremonies
            .retain(|_, c| !matches!(c.phase, Phase::Aborted(_)));
        let mut committed: Vec<(u64, String)> = self
            .ceremonies
            .iter()
            .filter(|(_, c)| c.phase == Phase::Committed)
            .map(|(key, c)| (c.deadline.expires_nanos, key.clone()))
            .collect();
        committed.sort();
        let excess = committed.len().saturating_sub(MAX_TERMINAL_KEPT);
        for (_, key) in committed.into_iter().take(excess) {
            self.ceremonies.remove(&key);
        }
    }

    /// Mint an invitation for `issuer`, charging its budget before the link
    /// exists.
    pub fn mint(
        &mut self,
        id: CeremonyId,
        origin: String,
        issuer: PublicKey,
        link_secret: &[u8; 32],
        now: &ClockReading,
    ) -> Result<&Ceremony, MintRefusal> {
        let key = hex::encode(id.0);
        if self.ceremonies.contains_key(&key) {
            return Err(MintRefusal::DuplicateId);
        }
        // Normal use keeps the registry bounded: what ended or expired without a
        // decision is dropped here, not only at a restart. A dropped ID is unknown,
        // and unknown authorizes nothing.
        self.ceremonies
            .retain(|_, c| c.phase == Phase::Committed || c.is_active(now));
        self.compact();
        let active: Vec<&Ceremony> = self
            .ceremonies
            .values()
            .filter(|c| c.is_active(now))
            .collect();
        if active.iter().filter(|c| c.issuer == issuer).count() >= MAX_ACTIVE_PER_ISSUER {
            return Err(MintRefusal::IssuerBusy);
        }
        if active.len() >= MAX_ACTIVE_TOTAL {
            return Err(MintRefusal::AtCapacity);
        }
        self.ledger.charge(&issuer, now)?;
        let deadline = Deadline::after(now, INVITATION_TTL);
        let ceremony = Ceremony::mint(id, origin, issuer, link_secret, deadline);
        Ok(self.ceremonies.entry(key).or_insert(ceremony))
    }

    /// The ceremony a link secret belongs to, if any.
    pub fn by_link(&mut self, link_secret: &[u8; 32]) -> Option<&mut Ceremony> {
        let wanted = link_digest(link_secret);
        self.ceremonies.values_mut().find(|c| c.link.0 == wanted)
    }

    /// A ceremony by ID.
    pub fn get_mut(&mut self, id: &CeremonyId) -> Option<&mut Ceremony> {
        self.ceremonies.get_mut(&hex::encode(id.0))
    }

    /// A ceremony by ID, read-only.
    #[must_use]
    pub fn peek(&self, id: &CeremonyId) -> Option<&Ceremony> {
        self.ceremonies.get(&hex::encode(id.0))
    }
}

// ─── the endpoint's durable ledger ──────────────────────────────────────────

/// Where one endpoint's grant for a ceremony stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GrantState {
    /// Recorded before the local *yes*; nothing is pinned and nothing is admitted.
    Pending,
    /// Both operators decided and this endpoint verified both signed votes, but the
    /// peer is **not** trusted yet: the grant is a durable, **probe-only** state
    /// outside ordinary admission. Only the liveness probe path consults it (a
    /// peer with a live `Proving` grant is answered a probe and nothing else);
    /// message admission, the pin set, the saved paired route and conversation
    /// eligibility never see it. It expires by itself ([`PROVING_WINDOW_SECS`]) and
    /// is ended by recovery when it is not proven in time.
    Proving,
    /// Matching evidence was bound to this grant and the promotion to ordinary
    /// trust (the paired route, then the committed marker) is being staged (durable
    /// intent, evidence-gated). Nothing is admitted by it.
    Committing,
    /// Promoted: the paired route is in place and the marker that records it is the
    /// commit point of the pairing's authority. The operator roster is never written.
    Committed,
    /// Ended: revoked (even after it was committed), superseded or refused.
    /// Terminal.
    Cancelled,
}

/// One endpoint's record of one ceremony.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grant {
    /// The non-reusable ceremony ID.
    pub ceremony: CeremonyId,
    /// The local alias the peer would get.
    pub alias: String,
    /// The remote endpoint's peer identity.
    pub remote: String,
    /// The remote endpoint's key, which the pin is made from.
    pub key: PublicKey,
    /// The generation counter when this was recorded.
    pub generation: u64,
    /// Where it stands.
    pub state: GrantState,
    /// The one relay this peer's route needs, when the pairing named one. The route
    /// is staged with the pin and belongs to this peer alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// When a `Proving` grant stops being answerable: a boot-bound deadline on this
    /// host's suspend-inclusive monotonic clock, so a backward or forward step of the
    /// wall clock changes nothing and another boot finds it dead. `None`, the value of
    /// a grant written before this state existed, is always expired.
    #[serde(default)]
    pub expires: Option<Deadline>,
    /// The digest of the saved route entry for this alias as it was when proving
    /// began. Promotion is refused if the route changed since (a newer independent
    /// route is never overwritten by this ceremony's).
    ///
    /// Empty means *unrecorded* (a grant an earlier build proved): it may be completed
    /// only while no saved route exists for the alias at all.
    #[serde(default)]
    pub route_rev: String,
    /// What an earlier build recorded as the digest of the exact route entry it meant to
    /// write. Read only to migrate that intent; this build records [`Self::route_new`].
    #[serde(default)]
    pub route_post: String,
    /// The identity of the saved route for this alias as proving began (a revision, a
    /// tombstone's, or absence), recorded durably with the `Proving` record. Promotion
    /// writes the route only while the entry still has exactly this identity.
    #[serde(default)]
    pub route_base: String,
    /// The route revision `R` this pairing **proposes** (R1): allocated, fresh, with the
    /// `Proving` record before any proof is issued, carried by the proof, the lease, the
    /// intent, the saved entry and the acknowledgement. The proof is a candidate for `R`,
    /// never evidence that `R` is already committed. Empty only in a record an earlier
    /// build wrote.
    #[serde(default)]
    pub route_new: String,
    /// The capture time of the entry the promotion recorded the intent to write (zero
    /// when none was recorded).
    #[serde(default)]
    pub route_stamp: i64,
    /// The operator said, with the `t` answer to this ceremony's words on this host, that
    /// their agent and this peer may talk. Part of the pairing record itself: it is set only
    /// by [`EndpointLedger::consent_talk`] on a grant that is still *pending*, it reaches
    /// authority only when this grant is promoted, and it ends with the grant (a revoke, a
    /// decline, a failure, a re-pair that supersedes it). A record from before this field
    /// reads as no consent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub talk: bool,
    /// Set only by [`EndpointLedger::begin_promote`], i.e. after matching evidence:
    /// recovery completes a `Committing` grant only when this is set, so no
    /// recovery ever turns an unproven grant into ordinary trust.
    #[serde(default)]
    proven: bool,
    seq: u64,
}

/// What one probe through a grant's agreed relay proved (the owner's answer), bound
/// to the exact grant it was made for. [`EndpointLedger::begin_promote`] promotes
/// only when every field matches the stored grant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Proof {
    /// The ceremony the probe was made for.
    pub ceremony: CeremonyId,
    /// The peer identity the signed answer verified against.
    pub peer: String,
    /// The canonical relay URL the answer actually travelled over.
    pub relay: String,
    /// The grant generation the probe was made under.
    pub generation: u64,
    /// The alias the grant gave the peer.
    pub alias: String,
    /// The route revision the probe was made for.
    pub route_rev: String,
}

/// The immutable authority tuple of one pairing (R1): the ceremony, the local grant
/// generation, the alias, the peer's identity, the canonical agreed relay (empty when
/// none was agreed) and the route revision. The proof request and evidence, the proof
/// lease, the `Committing` intent, the saved entry, the committed grant, the owner's
/// route and the acknowledgement all carry **this**, and a tuple is never adopted from a
/// later lookup by alias.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityTuple {
    /// The ceremony.
    pub ceremony: CeremonyId,
    /// The local grant generation.
    pub generation: u64,
    /// The alias.
    pub alias: String,
    /// The peer's identity.
    pub peer: String,
    /// The canonical agreed relay URL, or empty when the pairing named none.
    pub relay: String,
    /// The route revision.
    pub route_rev: String,
}

impl Grant {
    /// This grant's authority tuple.
    #[must_use]
    pub fn tuple(&self) -> AuthorityTuple {
        AuthorityTuple {
            ceremony: self.ceremony,
            generation: self.generation,
            alias: self.alias.clone(),
            peer: self.remote.clone(),
            relay: self
                .relay
                .as_deref()
                .and_then(crate::domain::services::peer_reach_filter::canonical_relay_url)
                .unwrap_or_default(),
            route_rev: self.route_new.clone(),
        }
    }

    /// Whether this record says **promoted**: committed, with evidence behind it, and
    /// (when it agreed a relay) carrying the route revision its saved entry must join.
    /// A record without the revision is a predecessor's: it is never a pairing here.
    pub fn is_promoted(&self) -> bool {
        self.state == GrantState::Committed
            && self.proven
            && (self.relay.is_none() || !self.route_new.is_empty())
    }
}

/// What promotion does to the saved route of the grant's alias, decided by the caller
/// under the roster lock from the entry as it is **now**.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoutePlan {
    /// The grant writes no route.
    None,
    /// The entry has exactly the identity proving began on, so this grant may write
    /// its recorded revision.
    Write {
        /// The capture time the entry will carry.
        stamp: i64,
    },
    /// The saved entry changed since proving began: this ceremony never overwrites it.
    Fenced,
}

/// How long a probe-only grant is answerable, in seconds: longer than the
/// finalizer's own proof budget, short enough that a finalizer that died leaves
/// nothing for long.
pub const PROVING_WINDOW_SECS: u64 = 90;

/// What a revoke fenced: every grant recorded earlier for this alias or peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fence {
    /// The alias revoked, if one was named or resolved.
    pub alias: Option<String>,
    /// The peer identity revoked, if one was named or resolved.
    pub peer: Option<String>,
    /// The generation this revoke advanced to.
    pub generation: u64,
}

impl Fence {
    fn covers(&self, grant: &Grant) -> bool {
        self.alias.as_deref() == Some(grant.alias.as_str())
            || self.peer.as_deref() == Some(grant.remote.as_str())
    }
}

/// Why the ledger refused a transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LedgerRefusal {
    /// No pending grant has this ID. An unknown or pruned ID never commits.
    Unknown,
    /// The ID is already recorded.
    Duplicate,
    /// A revoke fenced this grant's alias or peer after it was recorded.
    Superseded,
    /// The grant already ended.
    Terminal,
    /// The alias is empty.
    InvalidAlias,
    /// The key is not a 32-byte endpoint key.
    InvalidKey,
    /// The probe-only grant ran out of time before it was promoted.
    Expired,
    /// The saved route for the alias changed after proving began.
    RouteChanged,
    /// The evidence is not for this grant (another peer, relay or generation).
    ProofMismatch,
}

/// The ledger's on-disk format. A ledger without the field (`0`) was written while a
/// ceremony still wrote its pin on the shared roster; `1` is journal-owned pairing
/// authority (owner decision 46=A), reached only through the crash-safe migration.
pub const LEDGER_FORMAT: u32 = 1;

/// One endpoint's private pairing state: grants, the revoke fences that
/// supersede them, and revokes whose removal (the operator pin and the pairing's
/// route) may still be outstanding.
///
/// The adapter persists it under the same lock as `p2p.json`, so a finalizer and
/// a revoke are ordered by one serialization.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointLedger {
    #[serde(default)]
    format: u32,
    generation: u64,
    next_seq: u64,
    fences: Vec<Fence>,
    grants: BTreeMap<String, Grant>,
    revoking: Vec<Fence>,
}

impl EndpointLedger {
    /// A ledger created by this build: journal-owned authority from its first byte.
    #[must_use]
    pub fn fresh() -> Self {
        Self {
            format: LEDGER_FORMAT,
            ..Self::default()
        }
    }

    /// The on-disk format this ledger was written in (`0`: the shared-roster era).
    #[must_use]
    pub fn format(&self) -> u32 {
        self.format
    }

    /// The migration to journal-owned authority is complete for this ledger.
    pub fn mark_migrated(&mut self) {
        self.format = LEDGER_FORMAT;
    }

    /// End a grant that the migration holds for an operator's decision: a promoted or
    /// proven-committing grant becomes `Cancelled` and carries no authority. Live grants
    /// are not touched.
    pub fn end_authority(&mut self, ceremony: &CeremonyId) {
        if let Some(grant) = self.grants.get_mut(&hex::encode(ceremony.0))
            && matches!(grant.state, GrantState::Committed | GrantState::Committing)
        {
            grant.state = GrantState::Cancelled;
        }
    }

    fn superseded(&self, grant: &Grant) -> bool {
        self.fences
            .iter()
            .any(|f| f.generation > grant.generation && f.covers(grant))
    }

    fn live(grant: &Grant) -> bool {
        matches!(
            grant.state,
            GrantState::Pending | GrantState::Proving | GrantState::Committing
        )
    }

    /// Record a pending grant, before the local operator's *yes* is sent.
    pub fn begin_pending(
        &mut self,
        ceremony: CeremonyId,
        alias: &str,
        key: PublicKey,
    ) -> Result<(), LedgerRefusal> {
        self.begin_pending_routed(ceremony, alias, key, None)
    }

    /// [`Self::begin_pending`] for a pairing whose peer is reached through
    /// `relay`: the route is staged together with the pin (never before it, never
    /// without it).
    pub fn begin_pending_routed(
        &mut self,
        ceremony: CeremonyId,
        alias: &str,
        key: PublicKey,
        relay: Option<String>,
    ) -> Result<(), LedgerRefusal> {
        if alias.trim().is_empty() {
            return Err(LedgerRefusal::InvalidAlias);
        }
        let remote = PeerId::from_public_key(&key.0)
            .map_err(|_| LedgerRefusal::InvalidKey)?
            .as_str()
            .to_owned();
        let slot = hex::encode(ceremony.0);
        if self.grants.contains_key(&slot) {
            return Err(LedgerRefusal::Duplicate);
        }
        self.next_seq += 1;
        self.grants.insert(
            slot,
            Grant {
                ceremony,
                alias: alias.to_owned(),
                remote,
                key,
                generation: self.generation,
                state: GrantState::Pending,
                relay,
                expires: None,
                route_rev: String::new(),
                route_post: String::new(),
                route_base: String::new(),
                route_new: String::new(),
                route_stamp: 0,
                talk: false,
                proven: false,
                seq: self.next_seq,
            },
        );
        self.compact();
        Ok(())
    }

    /// Both decisions are verified: make the grant **probe-only**. Nothing is pinned
    /// and nothing is admitted; the peer may only be answered a liveness probe, and
    /// only until `now + `[`PROVING_WINDOW_SECS`]. Refused, and the grant ended, if a
    /// revoke fenced it since. Asking again for a grant that is already `Proving` and
    /// still live returns it unchanged (a resumed finalizer does not extend it).
    pub fn begin_proving(
        &mut self,
        ceremony: &CeremonyId,
        now: &ClockReading,
        route_base: String,
    ) -> Result<Grant, LedgerRefusal> {
        let key = hex::encode(ceremony.0);
        let grant = self.grants.get(&key).ok_or(LedgerRefusal::Unknown)?;
        match grant.state {
            GrantState::Pending => {}
            GrantState::Proving if Self::unexpired(grant, now) => return Ok(grant.clone()),
            GrantState::Proving => {
                self.end(&key);
                return Err(LedgerRefusal::Expired);
            }
            GrantState::Committing | GrantState::Committed | GrantState::Cancelled => {
                return Err(LedgerRefusal::Terminal);
            }
        }
        if self.superseded(grant) {
            self.end(&key);
            return Err(LedgerRefusal::Superseded);
        }
        let grant = self.grants.get_mut(&key).ok_or(LedgerRefusal::Unknown)?;
        grant.state = GrantState::Proving;
        grant.expires = Some(Deadline::after(
            now,
            Duration::from_secs(PROVING_WINDOW_SECS),
        ));
        grant.route_base = route_base;
        Ok(grant.clone())
    }

    /// Record the route revision `rev` a `Proving` grant proposes (R1), once: a resumed
    /// finalizer keeps the one the first proof was issued for. Returns the grant as it
    /// stands. Nothing is issued until this is durable (the caller saves it with the
    /// `Proving` record, in the same transition).
    pub fn propose_route(
        &mut self,
        ceremony: &CeremonyId,
        rev: &str,
    ) -> Result<Grant, LedgerRefusal> {
        let grant = self
            .grants
            .get_mut(&hex::encode(ceremony.0))
            .ok_or(LedgerRefusal::Unknown)?;
        if grant.state != GrantState::Proving {
            return Err(LedgerRefusal::Terminal);
        }
        if grant.route_new.is_empty() {
            grant.route_new = rev.to_owned();
        }
        Ok(grant.clone())
    }

    /// Migrate a predecessor's proven, interrupted `Committing` intent: give it the
    /// route revision `rev` and the base it was verified against, so the rest of
    /// recovery is the one path. Durable before the route is written (the caller saves).
    /// Refused for anything but a proven `Committing` grant that has no revision yet.
    pub fn adopt_route(
        &mut self,
        ceremony: &CeremonyId,
        base: &str,
        rev: &str,
        stamp: i64,
    ) -> Result<Grant, LedgerRefusal> {
        let grant = self
            .grants
            .get_mut(&hex::encode(ceremony.0))
            .ok_or(LedgerRefusal::Unknown)?;
        if grant.state != GrantState::Committing || !grant.proven || !grant.route_new.is_empty() {
            return Err(LedgerRefusal::Terminal);
        }
        grant.route_base = base.to_owned();
        grant.route_new = rev.to_owned();
        grant.route_stamp = stamp;
        Ok(grant.clone())
    }

    fn unexpired(grant: &Grant, now: &ClockReading) -> bool {
        grant.expires.is_some_and(|deadline| deadline.is_live(now))
    }

    /// Promote a `Proving` grant to ordinary trust **only** on `proof`: the exact
    /// ceremony, peer, relay and generation the grant records, before it expired and
    /// with no revoke fenced since. Durable intent only; the caller stages the route
    /// and then the pin. A proof for anything else changes nothing.
    pub fn begin_promote(
        &mut self,
        proof: &Proof,
        now: &ClockReading,
        route: RoutePlan,
    ) -> Result<Grant, LedgerRefusal> {
        let key = hex::encode(proof.ceremony.0);
        let grant = self.grants.get(&key).ok_or(LedgerRefusal::Unknown)?;
        match grant.state {
            GrantState::Proving => {}
            // A resumed promotion is the same promotion.
            GrantState::Committing if grant.proven => return Ok(grant.clone()),
            _ => return Err(LedgerRefusal::Terminal),
        }
        if !Self::unexpired(grant, now) {
            self.end(&key);
            return Err(LedgerRefusal::Expired);
        }
        if self.superseded(grant) {
            self.end(&key);
            return Err(LedgerRefusal::Superseded);
        }
        let expected_relay = match &grant.relay {
            Some(url) => crate::domain::services::peer_reach_filter::canonical_relay_url(url),
            None => Some(String::new()),
        };
        // The evidence is for **this** tuple: the proof is a candidate for the revision
        // the grant proposed, and a grant that proposed none (a predecessor's) cannot be
        // promoted on evidence at all.
        if proof.peer != grant.remote
            || proof.generation != grant.generation
            || proof.alias != grant.alias
            || grant.route_new.is_empty()
            || proof.route_rev != grant.route_new
            || expected_relay.as_deref() != Some(proof.relay.as_str())
        {
            return Err(LedgerRefusal::ProofMismatch);
        }
        let stamp = match route {
            RoutePlan::None => 0,
            RoutePlan::Write { stamp } => stamp,
            RoutePlan::Fenced => {
                self.end(&key);
                return Err(LedgerRefusal::RouteChanged);
            }
        };
        let grant = self.grants.get_mut(&key).ok_or(LedgerRefusal::Unknown)?;
        grant.state = GrantState::Committing;
        grant.proven = true;
        grant.route_stamp = stamp;
        Ok(grant.clone())
    }

    fn end(&mut self, key: &str) {
        if let Some(grant) = self.grants.get_mut(key) {
            grant.state = GrantState::Cancelled;
        }
    }

    /// End what ran out of time or was never proven: a `Proving` grant past its
    /// expiry, and a `Committing` grant that no evidence ever promoted. Recovery runs
    /// this first, so it can never complete a promotion nothing proved.
    pub fn expire(&mut self, now: &ClockReading) {
        for grant in self.grants.values_mut() {
            let lapsed = match grant.state {
                GrantState::Proving => !Self::unexpired(grant, now),
                GrantState::Committing => !grant.proven,
                _ => false,
            };
            if lapsed {
                grant.state = GrantState::Cancelled;
            }
        }
    }

    /// The live probe-only grant of `ceremony`, if it is still answerable at `now`.
    #[must_use]
    pub fn proving_grant(&self, ceremony: &CeremonyId, now: &ClockReading) -> Option<&Grant> {
        self.grants
            .get(&hex::encode(ceremony.0))
            .filter(|grant| self.answerable(grant, now))
    }

    /// Whether a probe from `remote` may be answered: some live probe-only grant
    /// names that peer. This is the **only** question the pending state answers.
    #[must_use]
    pub fn proving_peer(&self, remote: &str, now: &ClockReading) -> bool {
        self.grants
            .values()
            .any(|grant| grant.remote == remote && self.answerable(grant, now))
    }

    fn answerable(&self, grant: &Grant, now: &ClockReading) -> bool {
        grant.state == GrantState::Proving && Self::unexpired(grant, now) && !self.superseded(grant)
    }

    /// The route is in place: the **committed marker**, the commit point of the pairing's
    /// authority. The grant it replaces for the same alias or the same peer is retired
    /// here (a replacement retires its predecessor, and nothing else does).
    pub fn finish_commit(&mut self, ceremony: &CeremonyId) {
        let key = hex::encode(ceremony.0);
        let Some((alias, remote)) = self
            .grants
            .get_mut(&key)
            .filter(|grant| grant.state == GrantState::Committing)
            .map(|grant| {
                grant.state = GrantState::Committed;
                (grant.alias.clone(), grant.remote.clone())
            })
        else {
            return;
        };
        for (other_key, other) in &mut self.grants {
            if *other_key != key
                && other.state == GrantState::Committed
                && (other.alias == alias || other.remote == remote)
            {
                other.state = GrantState::Cancelled;
            }
        }
    }

    /// Record the operator's conversation consent on the pending grant of `ceremony`. Only a
    /// grant that is still *pending* (before the local yes) takes it: `true` when it did.
    pub fn consent_talk(&mut self, ceremony: &CeremonyId) -> bool {
        match self.grants.get_mut(&hex::encode(ceremony.0)) {
            Some(grant) if grant.state == GrantState::Pending => {
                grant.talk = true;
                true
            }
            _ => false,
        }
    }

    /// End a live grant without a pin (declined, aborted, refused). A committed
    /// grant is not touched: aborting never removes trust.
    pub fn cancel(&mut self, ceremony: &CeremonyId) {
        if let Some(grant) = self.grants.get_mut(&hex::encode(ceremony.0))
            && Self::live(grant)
        {
            grant.state = GrantState::Cancelled;
        }
    }

    /// A revoke by alias and/or peer: advance the generation, end **every**
    /// grant it covers (live or already committed, whether or not a pin exists:
    /// a committed pairing is a pairing no more), and note that the requested
    /// pin's removal is still owed until [`Self::revoke_done`].
    pub fn revoke(&mut self, alias: Option<&str>, peer: Option<&str>) -> u64 {
        self.generation += 1;
        let fence = Fence {
            alias: alias.map(str::to_owned),
            peer: peer.map(str::to_owned),
            generation: self.generation,
        };
        for grant in self.grants.values_mut() {
            if grant.state != GrantState::Cancelled && fence.covers(grant) {
                grant.state = GrantState::Cancelled;
            }
        }
        self.fences.push(fence.clone());
        self.revoking.push(fence);
        self.compact();
        self.generation
    }

    /// Revokes whose requested pin removal is not yet recorded as done.
    #[must_use]
    pub fn revoking(&self) -> &[Fence] {
        &self.revoking
    }

    /// The pin removal for `generation` happened.
    pub fn revoke_done(&mut self, generation: u64) {
        self.revoking.retain(|fence| fence.generation != generation);
    }

    /// Grants whose **proven** promotion was interrupted.
    #[must_use]
    pub fn committing(&self) -> Vec<Grant> {
        self.grants
            .values()
            .filter(|g| g.state == GrantState::Committing && g.proven)
            .cloned()
            .collect()
    }

    /// Whether `alias` has a **promoted** grant: committed with evidence behind it.
    /// A committed record that carries none (written by a build that pinned on the
    /// votes alone) is never grandfathered: see [`Self::legacy_unproven`].
    #[must_use]
    pub fn is_paired(&self, alias: &str) -> bool {
        self.committed().any(|g| g.alias == alias)
    }

    /// The promoted pairing with `remote`: its alias and the generation it was
    /// recorded under. The generation is this endpoint's own view; the other side
    /// holds its own, so it is never compared across hosts.
    #[must_use]
    pub fn committed_with(&self, remote: &str) -> Option<(&str, u64)> {
        self.committed()
            .filter(|g| g.remote == remote)
            .max_by_key(|g| g.generation)
            .map(|g| (g.alias.as_str(), g.generation))
    }

    /// Every promoted grant: committed, with evidence behind it, and carrying the route
    /// revision its saved entry must join.
    pub fn committed(&self) -> impl Iterator<Item = &Grant> {
        self.grants.values().filter(|g| g.is_promoted())
    }

    /// Committed records that are not pairings here: no evidence ever promoted them (a
    /// predecessor's pin-on-votes commit that survived a crash before its probe), or
    /// they promoted a route without recording its revision. They grant no relay
    /// exception and no owner routing; the roster pin they left is an ordinary operator
    /// pin, to keep or revoke, and the operator is told to pair again.
    pub fn legacy_unproven(&self) -> impl Iterator<Item = &Grant> {
        self.grants
            .values()
            .filter(|g| g.state == GrantState::Committed && !g.is_promoted())
    }

    /// Whether any promoted pairing exists.
    #[must_use]
    pub fn any_paired(&self) -> bool {
        self.committed().next().is_some()
    }

    /// Every recorded grant, in any state: what a reader that must know whether a
    /// ceremony claims a pin asks, whatever state the claim is in.
    pub fn grants(&self) -> impl Iterator<Item = &Grant> {
        self.grants.values()
    }

    /// One grant by ID.
    #[must_use]
    pub fn grant(&self, ceremony: &CeremonyId) -> Option<&Grant> {
        self.grants.get(&hex::encode(ceremony.0))
    }

    /// Bound the ledger: drop old ended grants and the fences no live grant can
    /// still be older than. Dropping either never authorizes anything.
    fn compact(&mut self) {
        // A **current** committed grant is authority, not history: only an ended one is
        // pruned. A replacement or a revoke retires the authority it replaces; an
        // unrelated ceremony cannot.
        let mut ended: Vec<(u64, String)> = self
            .grants
            .iter()
            .filter(|(_, g)| !Self::live(g) && g.state != GrantState::Committed)
            .map(|(key, g)| (g.seq, key.clone()))
            .collect();
        ended.sort();
        let excess = ended.len().saturating_sub(MAX_TERMINAL_KEPT);
        for (_, key) in ended.into_iter().take(excess) {
            self.grants.remove(&key);
        }
        let oldest_live = self
            .grants
            .values()
            .filter(|g| Self::live(g))
            .map(|g| g.generation)
            .min();
        let owed: Vec<u64> = self.revoking.iter().map(|f| f.generation).collect();
        self.fences.retain(|fence| {
            owed.contains(&fence.generation)
                || oldest_live.is_some_and(|gen_| gen_ < fence.generation)
        });
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer as _, SigningKey};

    use super::*;

    const BOOT: Hex<16> = Hex([7; 16]);

    fn at(secs: u64) -> ClockReading {
        ClockReading {
            boot: BOOT,
            nanos: secs * 1_000_000_000,
        }
    }

    fn signing(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn public(key: &SigningKey) -> PublicKey {
        Hex(key.verifying_key().to_bytes())
    }

    const LINK: [u8; 32] = [9; 32];

    /// A ceremony between `srv` (issuer, seed 1) and `hq` (presenter, seed 2),
    /// minted at t=0.
    fn ceremony(id: u8) -> Ceremony {
        Ceremony::mint(
            Hex([id; 16]),
            "https://relay.example".to_owned(),
            public(&signing(1)),
            &LINK,
            Deadline::after(&at(0), INVITATION_TTL),
        )
    }

    struct Side {
        key: SigningKey,
        role: Role,
        contribution: [u8; 32],
    }

    impl Side {
        fn new(seed: u8, role: Role) -> Self {
            Self {
                key: signing(seed),
                role,
                contribution: [seed.wrapping_mul(31).wrapping_add(5); 32],
            }
        }

        fn commitment(&self, ceremony: &CeremonyId) -> SignedCommitment {
            let commitment =
                commitment_of(ceremony, self.role, &public(&self.key), &self.contribution);
            SignedCommitment {
                commitment: Hex(commitment),
                signature: Hex(self
                    .key
                    .sign(&commitment_message(ceremony, self.role, &commitment))
                    .to_bytes()),
            }
        }

        fn vote(&self, transcript: &Hex<32>) -> Vote {
            Vote {
                role: self.role,
                transcript: *transcript,
                signature: Hex(self
                    .key
                    .sign(&vote_message(self.role, &transcript.0))
                    .to_bytes()),
            }
        }
    }

    /// Run a ceremony to the Comparing phase.
    fn compare(c: &mut Ceremony, srv: &Side, hq: &Side, now: &ClockReading) {
        c.claim(&LINK, public(&hq.key), now).unwrap();
        c.commit(Role::Issuer, srv.commitment(c.id()), now).unwrap();
        c.commit(Role::Presenter, hq.commitment(c.id()), now)
            .unwrap();
        c.reveal(Role::Issuer, srv.contribution, now).unwrap();
        c.reveal(Role::Presenter, hq.contribution, now).unwrap();
        assert_eq!(c.phase(), Phase::Comparing);
    }

    fn sides() -> (Side, Side) {
        (Side::new(1, Role::Issuer), Side::new(2, Role::Presenter))
    }

    // ── words ───────────────────────────────────────────────────────────────

    #[test]
    fn the_word_list_is_the_pinned_bip39_english_list() {
        assert_eq!(
            hex::encode(Sha256::digest(WORDS_TEXT.as_bytes())),
            WORD_LIST_SHA256
        );
        let words: Vec<&str> = word_list().collect();
        assert_eq!(words.len(), 2048);
        assert_eq!((words[0], words[2047]), ("abandon", "zoo"));
    }

    #[test]
    fn three_words_are_the_first_33_bits_in_three_11_bit_indices() {
        assert_eq!(words_of(&[0; 32]), ["abandon"; 3]);
        let mut ones = [0_u8; 32];
        ones[..5].copy_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x80]);
        assert_eq!(words_of(&ones), ["zoo"; 3]);
        // Bit 33 and beyond do not matter; bits 0..33 each do.
        ones[5] = 0xff;
        assert_eq!(words_of(&ones), ["zoo"; 3]);
        // Bit 10 is the lowest bit of the first index; bit 11 the highest of the
        // second; bit 22 the highest of the third.
        let mut low = [0_u8; 32];
        low[1] = 0x20;
        assert_eq!(words_of(&low), ["ability", "abandon", "abandon"]);
        let mut mid = [0_u8; 32];
        mid[1] = 0x10;
        assert_eq!(words_of(&mid)[1], word_list().nth(1024).unwrap());
        let mut high = [0_u8; 32];
        high[2] = 0x02;
        assert_eq!(words_of(&high)[2], word_list().nth(1024).unwrap());
    }

    #[test]
    fn both_endpoints_derive_the_same_words_independently() {
        let (srv, hq) = sides();
        let mut c = ceremony(1);
        compare(&mut c, &srv, &hq, &at(5));
        let id = *c.id();
        let theirs = transcript_digest(&TranscriptInputs {
            ceremony: &id,
            origin: "https://relay.example",
            deadline: &Deadline::after(&at(0), INVITATION_TTL),
            issuer: &public(&srv.key),
            presenter: &public(&hq.key),
            commitments: [
                &srv.commitment(&id).commitment.0,
                &hq.commitment(&id).commitment.0,
            ],
            contributions: [&srv.contribution, &hq.contribution],
        });
        assert_eq!(c.transcript().unwrap().0, theirs);
        assert_eq!(c.words().unwrap(), words_of(&theirs));
    }

    // ── single use, deadline ────────────────────────────────────────────────

    /// AC6, `single_presenter_and_bounded_deadline` (component form). Protects
    /// M1 (a consumed link re-claims) and M2a (expiry omitted at claim).
    #[test]
    fn the_first_valid_claim_binds_the_link_and_nobody_claims_it_again() {
        let mut c = ceremony(1);
        let (winner, loser) = (public(&signing(2)), public(&signing(3)));
        c.claim(&LINK, winner, &at(1)).unwrap();
        assert_eq!(c.presenter(), Some(&winner));
        assert_eq!(c.claim(&LINK, loser, &at(2)), Err(Refusal::AlreadyUsed));
        assert_eq!(
            c.claim(&LINK, winner, &at(2)),
            Err(Refusal::AlreadyUsed),
            "the winner cannot start a second comparison either"
        );
        assert_eq!(c.presenter(), Some(&winner));
    }

    #[test]
    fn a_wrong_secret_or_the_issuers_own_key_does_not_consume_the_link() {
        let mut c = ceremony(1);
        assert_eq!(
            c.claim(&[1; 32], public(&signing(2)), &at(1)),
            Err(Refusal::BadLink)
        );
        assert_eq!(
            c.claim(&LINK, public(&signing(1)), &at(1)),
            Err(Refusal::SelfPairing)
        );
        assert_eq!(c.phase(), Phase::Unclaimed);
        c.claim(&LINK, public(&signing(2)), &at(1)).unwrap();
    }

    #[test]
    fn a_claim_just_before_the_deadline_wins_and_at_the_deadline_is_refused() {
        let just_before = ClockReading {
            boot: BOOT,
            nanos: nanos(INVITATION_TTL) - 1,
        };
        let mut c = ceremony(1);
        c.claim(&LINK, public(&signing(2)), &just_before).unwrap();

        let mut late = ceremony(2);
        let at_deadline = at(600);
        assert_eq!(
            late.claim(&LINK, public(&signing(2)), &at_deadline),
            Err(Refusal::Expired)
        );
        assert_eq!(late.phase(), Phase::Aborted(AbortReason::Expired));
        // Another boot is never "before": the monotonic clock is incomparable.
        let mut other = ceremony(3);
        let rebooted = ClockReading {
            boot: Hex([8; 16]),
            nanos: 1,
        };
        assert_eq!(
            other.claim(&LINK, public(&signing(2)), &rebooted),
            Err(Refusal::Expired)
        );
    }

    // ── votes and decision ──────────────────────────────────────────────────

    /// Two matching decisions inside the deadline commit. Protects M3a (one vote
    /// counted twice) and M2b (expiry omitted at decision).
    #[test]
    fn both_votes_inside_the_deadline_commit_and_one_vote_never_does() {
        let (srv, hq) = sides();
        let mut c = ceremony(1);
        compare(&mut c, &srv, &hq, &at(5));
        let transcript = *c.transcript().unwrap();
        assert_eq!(c.decide(&at(6)), Err(Refusal::Unconfirmed));
        c.vote(Role::Issuer, srv.vote(&transcript), &at(7)).unwrap();
        // The same yes twice is still one yes.
        c.vote(Role::Issuer, srv.vote(&transcript), &at(7)).unwrap();
        assert_eq!(c.decide(&at(8)), Err(Refusal::Unconfirmed));
        assert_eq!(c.phase(), Phase::Comparing);
        c.vote(Role::Presenter, hq.vote(&transcript), &at(9))
            .unwrap();
        let Decision::Commit(record) = c.decide(&at(10)).unwrap() else {
            panic!("both votes commit");
        };
        assert_eq!(record.transcript, transcript);
        assert_eq!(
            (record.issuer, record.presenter),
            (public(&srv.key), public(&hq.key))
        );
        // A decision is final and never reapplied.
        assert_eq!(c.decide(&at(11)), Ok(Decision::AlreadyCommitted));
    }

    #[test]
    fn the_decision_at_the_deadline_is_refused_even_with_both_votes() {
        let (srv, hq) = sides();
        for (secs_before_end, expect_commit) in [(1_u64, true), (0, false)] {
            let mut c = ceremony(1);
            compare(&mut c, &srv, &hq, &at(5));
            let transcript = *c.transcript().unwrap();
            c.vote(Role::Issuer, srv.vote(&transcript), &at(6)).unwrap();
            c.vote(Role::Presenter, hq.vote(&transcript), &at(6))
                .unwrap();
            let decided = c.decide(&ClockReading {
                boot: BOOT,
                nanos: nanos(INVITATION_TTL) - secs_before_end,
            });
            assert_eq!(decided.is_ok(), expect_commit, "{secs_before_end}");
            if !expect_commit {
                assert_eq!(decided, Err(Refusal::Expired));
                assert_eq!(c.phase(), Phase::Aborted(AbortReason::Expired));
            }
        }
    }

    #[test]
    fn a_final_vote_at_the_deadline_is_refused() {
        let (srv, hq) = sides();
        let mut c = ceremony(1);
        compare(&mut c, &srv, &hq, &at(5));
        let transcript = *c.transcript().unwrap();
        c.vote(Role::Issuer, srv.vote(&transcript), &at(6)).unwrap();
        assert_eq!(
            c.vote(Role::Presenter, hq.vote(&transcript), &at(600)),
            Err(Refusal::Expired)
        );
    }

    /// Same keys and roles, two ceremonies: A's valid vote cannot authorize B.
    /// Protects M3b (the transcript check skipped).
    #[test]
    fn a_valid_vote_from_another_ceremony_with_the_same_keys_is_refused() {
        let (srv, hq) = sides();
        let mut a = ceremony(1);
        compare(&mut a, &srv, &hq, &at(5));
        // Ceremony B: same keys, same roles, different ID, so different words.
        let mut b = ceremony(2);
        compare(&mut b, &srv, &hq, &at(5));
        assert_ne!(a.transcript(), b.transcript());
        let vote_a = srv.vote(a.transcript().unwrap());
        assert_eq!(
            b.vote(Role::Issuer, vote_a, &at(6)),
            Err(Refusal::TranscriptMismatch)
        );
        assert_eq!(b.decide(&at(7)), Err(Refusal::Unconfirmed));
    }

    #[test]
    fn a_reflected_role_and_a_substituted_key_are_refused() {
        let (srv, hq) = sides();
        let mut c = ceremony(1);
        compare(&mut c, &srv, &hq, &at(5));
        let transcript = *c.transcript().unwrap();
        // The issuer's own vote offered as the presenter's.
        assert_eq!(
            c.vote(Role::Presenter, srv.vote(&transcript), &at(6)),
            Err(Refusal::ReflectedRole)
        );
        // A vote relabelled but signed by the wrong key.
        let mut relabelled = srv.vote(&transcript);
        relabelled.role = Role::Presenter;
        assert_eq!(
            c.vote(Role::Presenter, relabelled, &at(6)),
            Err(Refusal::BadSignature)
        );
        // Some third key votes as the presenter.
        let stranger = Side::new(3, Role::Presenter);
        assert_eq!(
            c.vote(Role::Presenter, stranger.vote(&transcript), &at(6)),
            Err(Refusal::BudgetSpent),
            "the third bad proof burns the ceremony"
        );
        assert_eq!(c.phase(), Phase::Aborted(AbortReason::AttemptBudget));
        assert_eq!(
            c.vote(Role::Issuer, srv.vote(&transcript), &at(6)),
            Err(Refusal::Terminal(AbortReason::AttemptBudget))
        );
    }

    #[test]
    fn a_commitment_from_a_key_that_is_not_the_bound_presenter_is_refused() {
        let (srv, _) = sides();
        let mut c = ceremony(1);
        c.claim(&LINK, public(&signing(2)), &at(1)).unwrap();
        let impostor = Side::new(3, Role::Presenter);
        assert_eq!(
            c.commit(Role::Presenter, impostor.commitment(c.id()), &at(2)),
            Err(Refusal::BadSignature)
        );
        c.commit(Role::Issuer, srv.commitment(c.id()), &at(2))
            .unwrap();
    }

    /// Commitments first: a reveal that arrives early cannot be used to choose a
    /// contribution after seeing the other side's.
    #[test]
    fn nobody_reveals_before_both_commitments_are_published() {
        let (srv, hq) = sides();
        let mut c = ceremony(1);
        c.claim(&LINK, public(&hq.key), &at(1)).unwrap();
        c.commit(Role::Issuer, srv.commitment(c.id()), &at(2))
            .unwrap();
        assert_eq!(
            c.reveal(Role::Issuer, srv.contribution, &at(3)),
            Err(Refusal::OutOfOrder)
        );
        assert_eq!(c.phase(), Phase::Claimed);
        c.commit(Role::Presenter, hq.commitment(c.id()), &at(3))
            .unwrap();
        // An opening that is not the committed contribution is a bad proof.
        assert_eq!(
            c.reveal(Role::Presenter, [0; 32], &at(4)),
            Err(Refusal::BadOpening)
        );
        c.reveal(Role::Presenter, hq.contribution, &at(4)).unwrap();
        c.reveal(Role::Issuer, srv.contribution, &at(4)).unwrap();
        assert_eq!(c.phase(), Phase::Comparing);
    }

    #[test]
    fn a_rejection_or_a_lost_session_ends_the_attempt_for_good() {
        let (srv, hq) = sides();
        let mut c = ceremony(1);
        compare(&mut c, &srv, &hq, &at(5));
        let transcript = *c.transcript().unwrap();
        c.vote(Role::Issuer, srv.vote(&transcript), &at(6)).unwrap();
        c.reject(Role::Presenter);
        assert_eq!(
            c.phase(),
            Phase::Aborted(AbortReason::Rejected(Role::Presenter))
        );
        assert_eq!(
            c.vote(Role::Presenter, hq.vote(&transcript), &at(7)),
            Err(Refusal::Terminal(AbortReason::Rejected(Role::Presenter)))
        );
        assert_eq!(
            c.decide(&at(8)),
            Err(Refusal::Terminal(AbortReason::Rejected(Role::Presenter)))
        );
        let mut lost = ceremony(2);
        lost.claim(&LINK, public(&hq.key), &at(1)).unwrap();
        lost.abandon();
        assert_eq!(lost.phase(), Phase::Aborted(AbortReason::Abandoned));
        // A committed decision is not undone by a late reject or a restart.
        let mut done = ceremony(3);
        compare(&mut done, &srv, &hq, &at(5));
        let t = *done.transcript().unwrap();
        done.vote(Role::Issuer, srv.vote(&t), &at(6)).unwrap();
        done.vote(Role::Presenter, hq.vote(&t), &at(6)).unwrap();
        done.decide(&at(7)).unwrap();
        done.reject(Role::Issuer);
        done.restarted();
        assert_eq!(done.phase(), Phase::Committed);
    }

    // ── mint budget and registry ────────────────────────────────────────────

    fn mint(registry: &mut Registry, id: u8, now: &ClockReading) -> Result<(), MintRefusal> {
        let secret = [id; 32];
        registry
            .mint(
                Hex([id; 16]),
                "https://relay.example".to_owned(),
                public(&signing(1)),
                &secret,
                now,
            )
            .map(drop)
    }

    /// AC6: six mints in a rolling 600 s succeed across aborts, the seventh is
    /// refused, and an aged-out one releases exactly one slot.
    #[test]
    fn six_mints_per_rolling_window_across_aborts_then_one_slot_per_ageing() {
        let mut registry = Registry::default();
        for id in 0..6_u8 {
            let now = at(u64::from(id) * 10);
            mint(&mut registry, id, &now).unwrap();
            // Ended without a decision: the budget is spent all the same.
            registry.get_mut(&Hex([id; 16])).unwrap().restarted();
        }
        match mint(&mut registry, 7, &at(100)) {
            Err(MintRefusal::RateLimited { retry_after }) => {
                assert_eq!(retry_after, Duration::from_secs(500), "oldest was at t=0");
            }
            other => panic!("{other:?}"),
        }
        // At t=600 the t=0 charge is out of the window: one slot, not two.
        mint(&mut registry, 8, &at(600)).unwrap();
        registry.get_mut(&Hex([8; 16])).unwrap().restarted();
        assert!(matches!(
            mint(&mut registry, 9, &at(601)),
            Err(MintRefusal::RateLimited { .. })
        ));
    }

    #[test]
    fn a_restart_on_the_same_boot_does_not_replenish_the_budget_or_revive_a_link() {
        let mut registry = Registry::default();
        for id in 0..6_u8 {
            mint(&mut registry, id, &at(u64::from(id))).unwrap();
            registry.get_mut(&Hex([id; 16])).unwrap().restarted();
        }
        let mut restarted = Registry::recover(PreviousState::Loaded(registry), &at(30));
        assert!(matches!(
            mint(&mut restarted, 20, &at(31)),
            Err(MintRefusal::RateLimited { .. })
        ));
        assert!(
            restarted.by_link(&[3; 32]).is_none(),
            "an aborted link is gone"
        );
    }

    #[test]
    fn unused_and_claimed_links_do_not_survive_a_restart_but_a_commit_does() {
        let (srv, hq) = sides();
        let mut registry = Registry::default();
        let secret = LINK;
        registry
            .mint(
                Hex([1; 16]),
                "https://relay.example".to_owned(),
                public(&srv.key),
                &secret,
                &at(0),
            )
            .unwrap();
        let committed_id = {
            let c = registry.by_link(&secret).unwrap();
            compare(c, &srv, &hq, &at(5));
            let t = *c.transcript().unwrap();
            c.vote(Role::Issuer, srv.vote(&t), &at(6)).unwrap();
            c.vote(Role::Presenter, hq.vote(&t), &at(6)).unwrap();
            c.decide(&at(7)).unwrap();
            *c.id()
        };
        let other_issuer = public(&signing(5));
        registry
            .mint(Hex([2; 16]), "o".to_owned(), other_issuer, &[2; 32], &at(8))
            .unwrap();
        let mut restarted = Registry::recover(PreviousState::Loaded(registry), &at(9));
        assert!(
            restarted.by_link(&[2; 32]).is_none(),
            "an unused link cannot revive"
        );
        let status = restarted.get_mut(&committed_id).unwrap();
        assert_eq!(status.phase(), Phase::Committed);
        assert_eq!(
            status.claim(&LINK, public(&hq.key), &at(10)),
            Err(Refusal::AlreadyUsed),
            "a committed ceremony can be inspected, not reissued"
        );
    }

    #[test]
    fn a_new_boot_or_an_unreadable_ledger_means_a_full_quiet_window() {
        let rebooted = ClockReading {
            boot: Hex([9; 16]),
            nanos: 5_000_000_000,
        };
        for previous in [
            PreviousState::Unreadable,
            PreviousState::Loaded(Registry::default()),
        ] {
            let mut registry = Registry::recover(previous, &rebooted);
            match registry.mint(
                Hex([1; 16]),
                "o".into(),
                public(&signing(1)),
                &[1; 32],
                &rebooted,
            ) {
                Err(MintRefusal::Quiet { retry_after }) => {
                    assert_eq!(retry_after, MINT_WINDOW);
                }
                other => panic!("{other:?}"),
            }
            let later = ClockReading {
                nanos: rebooted.nanos + nanos(MINT_WINDOW),
                ..rebooted
            };
            registry
                .mint(
                    Hex([1; 16]),
                    "o".into(),
                    public(&signing(1)),
                    &[1; 32],
                    &later,
                )
                .unwrap();
        }
        // A first start with no state at all is not uncertain.
        let mut fresh = Registry::recover(PreviousState::Fresh, &rebooted);
        fresh
            .mint(
                Hex([1; 16]),
                "o".into(),
                public(&signing(1)),
                &[1; 32],
                &rebooted,
            )
            .unwrap();
    }

    #[test]
    fn one_live_ceremony_per_issuer_and_sixty_four_in_total() {
        let mut registry = Registry::default();
        mint(&mut registry, 1, &at(0)).unwrap();
        assert_eq!(mint(&mut registry, 2, &at(1)), Err(MintRefusal::IssuerBusy));
        assert_eq!(
            mint(&mut registry, 1, &at(1)),
            Err(MintRefusal::DuplicateId)
        );
        // Expiry frees the slot (and the charge stays).
        mint(&mut registry, 3, &at(601)).unwrap();

        let mut full = Registry::default();
        for seed in 0..64_u8 {
            full.mint(
                Hex([seed; 16]),
                "o".into(),
                public(&signing(seed.wrapping_add(100))),
                &[seed; 32],
                &at(0),
            )
            .unwrap();
        }
        assert_eq!(
            full.mint(
                Hex([200; 16]),
                "o".into(),
                public(&signing(200)),
                &[200; 32],
                &at(1)
            )
            .map(drop),
            Err(MintRefusal::AtCapacity)
        );
    }

    // ── the endpoint ledger ─────────────────────────────────────────────────

    fn now() -> ClockReading {
        at(1_000)
    }

    /// The grant's own evidence: what a probe through its agreed relay would prove.
    fn proof_of(grant: &Grant) -> Proof {
        Proof {
            ceremony: grant.ceremony,
            peer: grant.remote.clone(),
            relay: grant
                .relay
                .as_deref()
                .and_then(crate::domain::services::peer_reach_filter::canonical_relay_url)
                .unwrap_or_default(),
            generation: grant.generation,
            alias: grant.alias.clone(),
            route_rev: grant.route_new.clone(),
        }
    }

    /// Probe-only with the route revision the grant proposes (the journal allocates it
    /// in the same durable record).
    fn proving(ledger: &mut EndpointLedger, ceremony: &CeremonyId) -> Result<Grant, LedgerRefusal> {
        ledger.begin_proving(ceremony, &now(), String::new())?;
        ledger.propose_route(ceremony, "rev-under-test")
    }

    /// Probe-only, then promoted on matching evidence (the only road to `Committing`).
    fn commit_proven(
        ledger: &mut EndpointLedger,
        ceremony: &CeremonyId,
    ) -> Result<Grant, LedgerRefusal> {
        let grant = proving(ledger, ceremony)?;
        ledger.begin_promote(&proof_of(&grant), &now(), RoutePlan::None)
    }

    fn id(byte: u8) -> CeremonyId {
        Hex([byte; 16])
    }

    fn key(seed: u8) -> PublicKey {
        Hex([seed; 32])
    }

    fn peer(seed: u8) -> String {
        PeerId::from_public_key(&[seed; 32])
            .unwrap()
            .as_str()
            .to_owned()
    }

    #[test]
    fn a_pending_grant_commits_once_and_an_unknown_id_never_does() {
        let mut ledger = EndpointLedger::default();
        assert_eq!(
            commit_proven(&mut ledger, &id(1)),
            Err(LedgerRefusal::Unknown)
        );
        ledger.begin_pending(id(1), "srv", key(3)).unwrap();
        assert_eq!(
            ledger.begin_pending(id(1), "srv", key(3)),
            Err(LedgerRefusal::Duplicate)
        );
        assert_eq!(
            ledger.begin_pending(id(2), " ", key(3)),
            Err(LedgerRefusal::InvalidAlias)
        );
        let grant = commit_proven(&mut ledger, &id(1)).unwrap();
        assert_eq!(grant.state, GrantState::Committing);
        ledger.finish_commit(&id(1));
        assert_eq!(ledger.grant(&id(1)).unwrap().state, GrantState::Committed);
        assert_eq!(
            commit_proven(&mut ledger, &id(1)),
            Err(LedgerRefusal::Terminal)
        );
    }

    /// AC8 `revoke_precedes_late_finalizer`, ledger form. Protects the stale
    /// regrant clause of RR-262-4.
    #[test]
    fn a_revoke_by_alias_supersedes_a_pending_grant_even_with_no_pin() {
        let srv = peer(3);
        for (alias, peer) in [
            (Some("srv"), None),
            (None, Some(srv.as_str())),
            (Some("srv"), Some(srv.as_str())),
        ] {
            let mut ledger = EndpointLedger::default();
            ledger.begin_pending(id(1), "srv", key(3)).unwrap();
            ledger.begin_pending(id(2), "other", key(4)).unwrap();
            ledger.revoke(alias, peer);
            assert_eq!(ledger.grant(&id(1)).unwrap().state, GrantState::Cancelled);
            assert_eq!(
                commit_proven(&mut ledger, &id(1)),
                Err(LedgerRefusal::Terminal),
                "the late finalizer of the revoked grant is refused"
            );
            assert_eq!(ledger.grant(&id(2)).unwrap().state, GrantState::Pending);
            // A ceremony begun after the revoke is a new, valid generation.
            ledger.begin_pending(id(3), "srv", key(3)).unwrap();
            commit_proven(&mut ledger, &id(3)).unwrap();
        }
    }

    #[test]
    fn a_commit_after_a_fence_is_refused_even_if_the_grant_still_reads_pending() {
        // A persisted state in which the cancel never landed (only the fence did).
        let mut ledger = EndpointLedger::default();
        ledger.begin_pending(id(1), "srv", key(3)).unwrap();
        let mut stale = ledger.clone();
        ledger.revoke(Some("srv"), None);
        stale.fences = ledger.fences.clone();
        stale.generation = ledger.generation;
        assert_eq!(
            commit_proven(&mut stale, &id(1)),
            Err(LedgerRefusal::Superseded)
        );
        assert_eq!(stale.grant(&id(1)).unwrap().state, GrantState::Cancelled);
    }

    #[test]
    fn aborting_never_touches_a_committed_grant() {
        let mut ledger = EndpointLedger::default();
        ledger.begin_pending(id(1), "srv", key(3)).unwrap();
        commit_proven(&mut ledger, &id(1)).unwrap();
        ledger.finish_commit(&id(1));
        ledger.cancel(&id(1));
        assert_eq!(ledger.grant(&id(1)).unwrap().state, GrantState::Committed);
    }

    /// RR-262-32: between both votes and the evidence the peer is answerable to a
    /// probe and to nothing else. It is no pairing, no committed grant, and it ends
    /// by itself.
    #[test]
    fn a_probing_grant_answers_only_a_probe_and_ends_by_itself() {
        let mut ledger = EndpointLedger::default();
        ledger
            .begin_pending_routed(id(1), "srv", key(3), Some("https://relay.example/".into()))
            .unwrap();
        assert!(
            !ledger.proving_peer(&peer(3), &now()),
            "pending is not answerable"
        );
        let grant = proving(&mut ledger, &id(1)).unwrap();
        assert_eq!(grant.state, GrantState::Proving);
        assert!(ledger.proving_peer(&peer(3), &now()));
        assert!(
            !ledger.proving_peer(&peer(4), &now()),
            "another peer is not"
        );
        assert!(
            !ledger.is_paired("srv") && !ledger.any_paired() && ledger.committed().next().is_none(),
            "probe-only is not a pairing"
        );
        assert!(
            ledger.committing().is_empty(),
            "nothing is staged for recovery"
        );
        // A resumed finalizer does not extend the window.
        let again = ledger
            .begin_proving(&id(1), &at(1_040), String::new())
            .unwrap();
        assert_eq!(again.expires, grant.expires);
        let end = 1_000 + PROVING_WINDOW_SECS;
        assert!(ledger.proving_peer(&peer(3), &at(end - 1)));
        assert!(
            !ledger.proving_peer(&peer(3), &at(end)),
            "expired grants answer nothing"
        );
        ledger.expire(&at(end));
        assert_eq!(ledger.grant(&id(1)).unwrap().state, GrantState::Cancelled);
        assert_eq!(
            ledger.begin_promote(&proof_of(&grant), &at(end), RoutePlan::None),
            Err(LedgerRefusal::Terminal),
            "an expired grant cannot be promoted by late evidence"
        );
    }

    /// RR-262-32/34: promotion needs evidence bound to this grant's ceremony, peer,
    /// relay and generation, inside the window and with no revoke fenced since.
    #[test]
    fn promotion_needs_the_exact_evidence_for_this_grant() {
        let relay = "https://relay.example/";
        let fresh = || {
            let mut ledger = EndpointLedger::default();
            ledger
                .begin_pending_routed(id(1), "srv", key(3), Some(relay.into()))
                .unwrap();
            let grant = proving(&mut ledger, &id(1)).unwrap();
            (ledger, grant)
        };
        let (mut ledger, grant) = fresh();
        let right = proof_of(&grant);
        for wrong in [
            Proof {
                peer: peer(4),
                ..right.clone()
            },
            Proof {
                relay: "https://other.example/".into(),
                ..right.clone()
            },
            Proof {
                relay: String::new(),
                ..right.clone()
            },
            Proof {
                generation: right.generation + 1,
                ..right.clone()
            },
        ] {
            assert_eq!(
                ledger.begin_promote(&wrong, &now(), RoutePlan::None),
                Err(LedgerRefusal::ProofMismatch),
                "{wrong:?}"
            );
            assert_eq!(
                ledger.grant(&id(1)).unwrap().state,
                GrantState::Proving,
                "a wrong proof changes nothing"
            );
        }
        assert_eq!(
            ledger.begin_promote(
                &Proof {
                    ceremony: id(9),
                    ..right.clone()
                },
                &now(),
                RoutePlan::None
            ),
            Err(LedgerRefusal::Unknown)
        );
        assert_eq!(
            ledger
                .begin_promote(&right, &now(), RoutePlan::None)
                .unwrap()
                .state,
            GrantState::Committing,
            "control: the exact evidence promotes"
        );
        // Too late.
        let (mut ledger, grant) = fresh();
        assert_eq!(
            ledger.begin_promote(
                &proof_of(&grant),
                &at(1_000 + PROVING_WINDOW_SECS),
                RoutePlan::None
            ),
            Err(LedgerRefusal::Expired)
        );
        assert_eq!(ledger.grant(&id(1)).unwrap().state, GrantState::Cancelled);
        // A revoke fenced the grant after the probe was sent.
        let (mut ledger, grant) = fresh();
        let mut stale = ledger.clone();
        ledger.revoke(Some("srv"), None);
        stale.fences = ledger.fences.clone();
        stale.generation = ledger.generation;
        assert_eq!(
            stale.begin_promote(&proof_of(&grant), &now(), RoutePlan::None),
            Err(LedgerRefusal::Superseded)
        );
    }

    /// RR-262-32: recovery never completes a promotion nothing proved (a grant
    /// written by a build that staged the pin on the votes alone is ended, not
    /// finished); a proven one is finished.
    #[test]
    fn recovery_ends_an_unproven_committing_grant_and_keeps_a_proven_one() {
        let mut ledger = EndpointLedger::default();
        ledger.begin_pending(id(1), "old", key(3)).unwrap();
        ledger.begin_pending(id(2), "new", key(4)).unwrap();
        // The older shape: Committing with no evidence behind it.
        ledger.grants.get_mut(&hex::encode(id(1).0)).unwrap().state = GrantState::Committing;
        commit_proven(&mut ledger, &id(2)).unwrap();
        assert_eq!(ledger.committing().len(), 1, "only the proven one is owed");
        ledger.expire(&now());
        assert_eq!(ledger.grant(&id(1)).unwrap().state, GrantState::Cancelled);
        assert_eq!(ledger.grant(&id(2)).unwrap().state, GrantState::Committing);
        assert_eq!(ledger.committing()[0].ceremony, id(2));
    }

    /// A grant stored before this state existed has no expiry: it is expired.
    #[test]
    fn a_grant_without_an_expiry_is_already_expired() {
        let mut ledger = EndpointLedger::default();
        ledger.begin_pending(id(1), "srv", key(3)).unwrap();
        let mut value = serde_json::to_value(&ledger).unwrap();
        let grants = value["grants"].as_object_mut().unwrap();
        let grant = grants.values_mut().next().unwrap().as_object_mut().unwrap();
        grant.remove("expires");
        grant.remove("proven");
        grant.insert("state".into(), "Proving".into());
        let old: EndpointLedger = serde_json::from_value(value).unwrap();
        assert!(
            !old.proving_peer(&peer(3), &now()),
            "no expiry means never answerable"
        );
    }

    /// RR-262-32 (monotonic): the window is a boot-bound deadline. Another boot finds
    /// the grant dead and recovery ends it; nothing a wall clock does can matter
    /// because no wall-clock value is stored or compared.
    #[test]
    fn a_probing_grant_is_dead_on_another_boot() {
        let mut ledger = EndpointLedger::default();
        ledger.begin_pending(id(1), "srv", key(3)).unwrap();
        ledger.begin_proving(&id(1), &now(), String::new()).unwrap();
        let later_boot = ClockReading {
            boot: Hex([8; 16]),
            nanos: 1,
        };
        assert!(ledger.proving_peer(&peer(3), &now()), "control: same boot");
        assert!(
            !ledger.proving_peer(&peer(3), &later_boot),
            "a reading from another boot (even an earlier nanos count) is incomparable"
        );
        ledger.expire(&later_boot);
        assert_eq!(ledger.grant(&id(1)).unwrap().state, GrantState::Cancelled);
    }

    /// RR-262-37: a committed record with no evidence behind it is not grandfathered.
    #[test]
    fn a_committed_record_without_evidence_is_not_a_pairing() {
        let mut ledger = EndpointLedger::default();
        ledger.begin_pending(id(1), "old", key(3)).unwrap();
        ledger.grants.get_mut(&hex::encode(id(1).0)).unwrap().state = GrantState::Committed;
        assert!(
            !ledger.is_paired("old")
                && !ledger.any_paired()
                && ledger.committed_with(&peer(3)).is_none()
                && ledger.committed().next().is_none(),
            "an unproven commit must not count as paired"
        );
        assert_eq!(ledger.legacy_unproven().count(), 1);
        ledger.begin_pending(id(2), "new", key(4)).unwrap();
        commit_proven(&mut ledger, &id(2)).unwrap();
        ledger.finish_commit(&id(2));
        assert!(ledger.is_paired("new") && ledger.any_paired());
        assert!(!ledger.is_paired("old"));
    }

    #[test]
    fn revokes_stay_owed_until_done_and_the_ledger_stays_bounded() {
        let mut ledger = EndpointLedger::default();
        let generation = ledger.revoke(Some("srv"), None);
        assert_eq!(ledger.revoking().len(), 1);
        ledger.revoke_done(generation);
        assert!(ledger.revoking().is_empty());
        for n in 0..=(MAX_TERMINAL_KEPT + 10) {
            let ceremony = Hex([(n % 251) as u8; 16]);
            let mut wide = ceremony;
            wide.0[..8].copy_from_slice(&(n as u64).to_be_bytes());
            ledger.begin_pending(wide, "x", key(3)).unwrap();
            ledger.cancel(&wide);
        }
        assert!(ledger.grants.len() <= MAX_TERMINAL_KEPT + 1);
        // A pruned ID is simply unknown: it can never commit.
        let mut first = Hex([0; 16]);
        first.0[..8].copy_from_slice(&0_u64.to_be_bytes());
        assert_eq!(
            commit_proven(&mut ledger, &first),
            Err(LedgerRefusal::Unknown)
        );
    }

    /// R3-262-03: the route a promotion writes is recorded with its intent, and a route
    /// the caller found changed ends the grant without recording anything to write.
    #[test]
    fn a_promotion_records_exactly_the_route_it_will_write_and_a_fenced_one_ends() {
        let mut ledger = EndpointLedger::default();
        ledger
            .begin_pending_routed(id(1), "srv", key(3), Some("https://relay.example/".into()))
            .unwrap();
        let grant = proving(&mut ledger, &id(1)).unwrap();
        let mut fenced = ledger.clone();
        assert_eq!(
            fenced.begin_promote(&proof_of(&grant), &now(), RoutePlan::Fenced),
            Err(LedgerRefusal::RouteChanged)
        );
        let ended = fenced.grant(&id(1)).unwrap();
        assert_eq!(ended.state, GrantState::Cancelled);
        assert_eq!(ended.route_stamp, 0, "nothing is recorded to write");
        let promoted = ledger
            .begin_promote(&proof_of(&grant), &now(), RoutePlan::Write { stamp: 77 })
            .unwrap();
        assert_eq!(
            (promoted.route_stamp, promoted.route_new.as_str()),
            (77, "rev-under-test")
        );
        // A resumed promotion is the same promotion: its recorded write is not replaced.
        let resumed = ledger
            .begin_promote(&proof_of(&grant), &now(), RoutePlan::Fenced)
            .unwrap();
        assert_eq!(resumed.route_stamp, 77);
    }

    #[test]
    fn ledgers_and_registries_survive_a_serde_round_trip() {
        let mut ledger = EndpointLedger::default();
        ledger.begin_pending(id(1), "srv", key(3)).unwrap();
        ledger.revoke(Some("old"), None);
        let text = serde_json::to_string(&ledger).unwrap();
        assert_eq!(
            serde_json::from_str::<EndpointLedger>(&text).unwrap(),
            ledger
        );
        let mut registry = Registry::default();
        mint(&mut registry, 1, &at(0)).unwrap();
        let text = serde_json::to_string(&registry).unwrap();
        assert!(
            !text.contains(&hex::encode([1_u8; 32])),
            "no link secret is stored"
        );
        assert_eq!(serde_json::from_str::<Registry>(&text).unwrap(), registry);
    }

    /// SEC-A14: ordinary minting drops what expired, so the registry (and the cost
    /// of every mint) does not grow with use.
    #[test]
    fn minting_prunes_what_expired_without_a_decision() {
        let mut registry = Registry::default();
        registry
            .mint(
                Hex([1; 16]),
                "o".into(),
                public(&signing(1)),
                &[1; 32],
                &at(0),
            )
            .expect("first");
        assert!(registry.peek(&Hex([1; 16])).is_some());
        // The first one expired unclaimed; the next mint drops it.
        registry
            .mint(
                Hex([2; 16]),
                "o".into(),
                public(&signing(1)),
                &[2; 32],
                &at(601),
            )
            .expect("second");
        assert!(
            registry.peek(&Hex([1; 16])).is_none(),
            "an expired ceremony was kept"
        );
        assert!(registry.peek(&Hex([2; 16])).is_some());
    }
}
